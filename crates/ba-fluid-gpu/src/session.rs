//! High-level, stateful GPU fluid session.
//!
//! [`FluidSession`] is the unified entry point for Baku (`bake.physics`, Psychoscript
//! `ba.fluid`, standalone CLI `ba fluid`, and Tear MBT/PBT tests):
//! - **Lazy GPU initialization:** [`FluidSession::new`] and [`FluidSession::init_domain`]
//!   never initialize `wgpu` or allocate VRAM. GPU resources are acquired only on the first
//!   call to [`FluidSession::step_frame`], [`FluidSession::extract_mesh`], or
//!   [`FluidSession::extract_gas_frame`].
//! - **Unified delegation:** delegates directly to [`GpuLiquidSolver`], [`GpuGasSolver`],
//!   [`GpuMesher`], and [`crate::vdb_writer::write_vdb_file`] with zero shader shims.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::collider::Collider;
use crate::config::{DomainConfig, SolverMode};
use crate::emitter::{GasEmitter, LiquidEmitter};
use crate::error::{FluidError, FluidResult};
use crate::gas_solver::{GasVolumeFrame, GpuGasSolver};
use crate::gpu_context::{GpuAdapterSummary, GpuContext};
use crate::liquid_solver::GpuLiquidSolver;
use crate::mesher::{FluidMesh, GpuMesher};
use crate::types::{GpuParticle, GpuWhitewater};
use crate::vdb_writer;

/// Maximum number of liquid emitters a session accepts.
pub const MAX_LIQUID_EMITTERS: usize = 64;
/// Maximum number of gas/smoke emitters a session accepts.
pub const MAX_GAS_EMITTERS: usize = 64;
/// Maximum number of colliders a session accepts.
pub const MAX_COLLIDERS: usize = 64;

/// Per-frame telemetry for the liquid solver.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiquidTelemetry {
    pub substeps: u32,
    pub particle_count: u32,
    pub whitewater_count: u32,
    pub stuck_particles: u32,
    pub max_speed: f32,
    pub step_ms: f64,
    pub overflow_flags: u32,
}

/// Per-frame telemetry for the gas/smoke/fire solver.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GasTelemetry {
    pub substeps: u32,
    pub active_bricks: u32,
    pub max_temp_k: f32,
    pub step_ms: f64,
}

/// Combined per-frame telemetry returned by [`FluidSession::step_frame`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrameTelemetry {
    pub frame: u32,
    pub time_s: f32,
    pub liquid: Option<LiquidTelemetry>,
    pub gas: Option<GasTelemetry>,
}

/// Stateful, lazily-initialized 3D GPU fluid simulation session.
pub struct FluidSession {
    domain: Option<DomainConfig>,
    liquid_emitters: Vec<LiquidEmitter>,
    gas_emitters: Vec<GasEmitter>,
    colliders: Vec<Collider>,
    colliders_dirty: bool,
    frame: u32,
    time_s: f32,
    cancelled: Arc<AtomicBool>,
    ctx: Option<Arc<GpuContext>>,
    liquid: Option<GpuLiquidSolver>,
    gas: Option<GpuGasSolver>,
    mesher: Option<GpuMesher>,
    last_telemetry: Option<FrameTelemetry>,
}

impl Default for FluidSession {
    fn default() -> Self {
        Self::new()
    }
}

impl FluidSession {
    /// Create a brand-new, completely lazy session (zero GPU work, zero VRAM allocated).
    pub fn new() -> Self {
        Self {
            domain: None,
            liquid_emitters: Vec::new(),
            gas_emitters: Vec::new(),
            colliders: Vec::new(),
            colliders_dirty: true,
            frame: 0,
            time_s: 0.0,
            cancelled: Arc::new(AtomicBool::new(false)),
            ctx: None,
            liquid: None,
            gas: None,
            mesher: None,
            last_telemetry: None,
        }
    }

    /// Validate and store the simulation domain without touching the GPU.
    /// Re-initializing a domain drops any previously allocated GPU solver buffers.
    pub fn init_domain(&mut self, config: DomainConfig) -> FluidResult<()> {
        config.validate()?;
        self.domain = Some(config);
        self.frame = 0;
        self.time_s = 0.0;
        self.cancelled.store(false, Ordering::SeqCst);
        self.liquid = None;
        self.gas = None;
        self.mesher = None;
        self.colliders_dirty = true;
        self.last_telemetry = None;
        Ok(())
    }

    /// Add a validated liquid particle emitter.
    pub fn add_emitter(&mut self, emitter: LiquidEmitter) -> FluidResult<()> {
        emitter.validate()?;
        if self.liquid_emitters.len() >= MAX_LIQUID_EMITTERS {
            return Err(FluidError::InvalidConfig(format!(
                "liquid emitter limit ({MAX_LIQUID_EMITTERS}) reached"
            )));
        }
        self.liquid_emitters.push(emitter);
        Ok(())
    }

    /// Add a validated gas/smoke/fire emitter.
    pub fn add_gas_emitter(&mut self, emitter: GasEmitter) -> FluidResult<()> {
        emitter.validate()?;
        if self.gas_emitters.len() >= MAX_GAS_EMITTERS {
            return Err(FluidError::InvalidConfig(format!(
                "gas emitter limit ({MAX_GAS_EMITTERS}) reached"
            )));
        }
        self.gas_emitters.push(emitter);
        Ok(())
    }

    /// Add a validated analytic or triangle-mesh collider obstacle.
    pub fn add_obstacle(&mut self, collider: Collider) -> FluidResult<()> {
        collider.validate()?;
        if self.colliders.len() >= MAX_COLLIDERS {
            return Err(FluidError::InvalidConfig(format!(
                "collider limit ({MAX_COLLIDERS}) reached"
            )));
        }
        self.colliders.push(collider);
        self.colliders_dirty = true;
        Ok(())
    }

    pub fn clear_emitters(&mut self) {
        self.liquid_emitters.clear();
        self.gas_emitters.clear();
    }

    pub fn clear_obstacles(&mut self) {
        self.colliders.clear();
        self.colliders_dirty = true;
    }

    /// Request cooperative cancellation of the session.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn current_frame(&self) -> u32 {
        self.frame
    }

    pub fn current_time_s(&self) -> f32 {
        self.time_s
    }

    pub fn domain(&self) -> Option<&DomainConfig> {
        self.domain.as_ref()
    }

    pub fn is_initialized(&self) -> bool {
        self.domain.is_some()
    }

    pub fn liquid_emitters(&self) -> &[LiquidEmitter] {
        &self.liquid_emitters
    }

    pub fn gas_emitters(&self) -> &[GasEmitter] {
        &self.gas_emitters
    }

    pub fn obstacles(&self) -> &[Collider] {
        &self.colliders
    }

    pub fn last_telemetry(&self) -> Option<&FrameTelemetry> {
        self.last_telemetry.as_ref()
    }

    pub fn adapter_summary(&self) -> Option<GpuAdapterSummary> {
        self.ctx.as_ref().map(|c| c.summary.clone())
    }

    fn require_domain(&self) -> FluidResult<&DomainConfig> {
        self.domain
            .as_ref()
            .ok_or_else(|| FluidError::InvalidState("domain is not initialized".into()))
    }

    fn ensure_gpu(&mut self) -> FluidResult<Arc<GpuContext>> {
        if let Some(ctx) = &self.ctx {
            return Ok(Arc::clone(ctx));
        }
        let ctx = GpuContext::acquire()?;
        self.ctx = Some(Arc::clone(&ctx));
        Ok(ctx)
    }

    fn ensure_solvers(&mut self) -> FluidResult<()> {
        let domain = self.require_domain()?.clone();
        let ctx = self.ensure_gpu()?;

        if matches!(domain.mode, SolverMode::Liquid | SolverMode::Coupled) && self.liquid.is_none()
        {
            let solver = GpuLiquidSolver::new(Arc::clone(&ctx), domain.clone())?;
            self.liquid = Some(solver);
            self.colliders_dirty = true;
        }
        if matches!(domain.mode, SolverMode::Gas | SolverMode::Coupled) && self.gas.is_none() {
            let solver = GpuGasSolver::new(Arc::clone(&ctx), domain)?;
            self.gas = Some(solver);
            self.colliders_dirty = true;
        }
        Ok(())
    }

    fn sync_colliders_if_needed(&mut self) -> FluidResult<()> {
        let has_moving = self.colliders.iter().any(Collider::is_moving);
        if !self.colliders_dirty && !has_moving {
            return Ok(());
        }
        if let Some(liquid) = self.liquid.as_mut() {
            liquid.upload_colliders(&self.colliders)?;
        }
        if let Some(gas) = self.gas.as_mut() {
            gas.upload_colliders(&self.colliders)?;
        }
        self.colliders_dirty = false;
        Ok(())
    }

    /// Advance the simulation by one frame (`frame_dt = time_scale / fps`).
    ///
    /// A frame is committed all-or-nothing: cancellation is only observed at the top of
    /// the call, before any particle or grid buffer is mutated. Once emission has begun
    /// the liquid and gas phases always run to completion, so a cancelled session never
    /// leaves partial particles behind or a desynced `Coupled` liquid/gas frame.
    pub fn step_frame(&mut self) -> FluidResult<FrameTelemetry> {
        if self.is_cancelled() {
            return Err(FluidError::Cancelled);
        }
        let domain = self.require_domain()?.clone();
        self.ensure_solvers()?;
        self.sync_colliders_if_needed()?;

        let frame_idx = self.frame;
        let time_s = self.time_s;
        let mut liquid_tel = None;
        let mut gas_tel = None;

        if matches!(domain.mode, SolverMode::Liquid | SolverMode::Coupled) {
            if self.is_cancelled() {
                return Err(FluidError::Cancelled);
            }
            let solver = self
                .liquid
                .as_mut()
                .ok_or_else(|| FluidError::InvalidState("liquid solver missing".into()))?;
            let current_count = solver.particle_count() as usize;
            let max_particles = domain.liquid.max_particles as usize;
            let mut remaining = max_particles.saturating_sub(current_count);
            for (ei, emitter) in self.liquid_emitters.iter().enumerate() {
                if remaining == 0 {
                    break;
                }
                let seed = domain
                    .seed
                    .wrapping_add((ei as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                let batch = emitter.emit_particles(&domain, frame_idx, seed, remaining)?;
                if !batch.is_empty() {
                    // `append_particles` returns the **new total** particle
                    // count, not the number it appended. Subtracting that total
                    // from the current remainder emptied the budget on the first
                    // emitter of the second frame (0 particles left), which is
                    // what silently dropped every later crown emitter.
                    let new_total = solver.append_particles(&batch)?;
                    remaining = max_particles.saturating_sub(new_total as usize);
                }
            }
            // No cancellation check between the emitter append above and the liquid
            // step below: a frame is all-or-nothing, so once particles have been
            // appended the step must run to completion to avoid committing a partial
            // particle set (and desyncing a Coupled liquid/gas frame).
            let stats = solver.step_frame(frame_idx, time_s, &self.colliders)?;
            liquid_tel = Some(LiquidTelemetry {
                substeps: stats.substeps,
                particle_count: stats.particle_count,
                whitewater_count: stats.whitewater_count,
                stuck_particles: stats.stuck_particles,
                max_speed: stats.max_speed,
                step_ms: stats.step_ms,
                overflow_flags: stats.overflow_flags,
            });
        }

        if matches!(domain.mode, SolverMode::Gas | SolverMode::Coupled) {
            // Likewise, the gas phase always completes once the liquid phase has
            // advanced: bailing out here would advance liquid without gas and
            // desync the coupled frame.
            let solver = self
                .gas
                .as_mut()
                .ok_or_else(|| FluidError::InvalidState("gas solver missing".into()))?;
            let stats =
                solver.step_frame(frame_idx, time_s, &self.gas_emitters, &self.colliders)?;
            gas_tel = Some(GasTelemetry {
                substeps: stats.substeps,
                active_bricks: stats.active_bricks,
                max_temp_k: stats.max_temp_k,
                step_ms: stats.step_ms,
            });
        }

        self.frame = self.frame.saturating_add(1);
        self.time_s += domain.frame_dt();
        let telemetry = FrameTelemetry {
            frame: self.frame,
            time_s: self.time_s,
            liquid: liquid_tel,
            gas: gas_tel,
        };
        self.last_telemetry = Some(telemetry.clone());
        Ok(telemetry)
    }

    /// Extract a smooth liquid surface mesh via GPU anisotropic SDF + Marching Cubes.
    pub fn extract_mesh(&mut self) -> FluidResult<FluidMesh> {
        if self.is_cancelled() {
            return Err(FluidError::Cancelled);
        }
        let domain = self.require_domain()?.clone();
        if !matches!(domain.mode, SolverMode::Liquid | SolverMode::Coupled) {
            return Err(FluidError::InvalidState(
                "extract_mesh requires Liquid or Coupled solver mode".into(),
            ));
        }
        if !domain.meshing.enabled {
            return Ok(FluidMesh::default());
        }
        let Some(liquid) = self.liquid.as_ref() else {
            return Ok(FluidMesh::default());
        };
        let count = liquid.particle_count();
        if count == 0 {
            return Ok(FluidMesh::default());
        }
        if self.mesher.is_none() {
            let ctx = self.ensure_gpu()?;
            self.mesher = Some(GpuMesher::new(ctx, domain)?);
        }
        let liquid = self.liquid.as_ref().expect("liquid checked above");
        let mesher = self.mesher.as_mut().expect("mesher initialized above");
        mesher.extract(liquid.particle_buffer(), count)
    }

    /// Read active 8^3 sparse gas/smoke/fire bricks from GPU.
    pub fn extract_gas_frame(&mut self, threshold: f32) -> FluidResult<GasVolumeFrame> {
        if self.is_cancelled() {
            return Err(FluidError::Cancelled);
        }
        let domain = self.require_domain()?.clone();
        if !matches!(domain.mode, SolverMode::Gas | SolverMode::Coupled) {
            return Err(FluidError::InvalidState(
                "extract_gas_frame requires Gas or Coupled solver mode".into(),
            ));
        }
        self.ensure_solvers()?;
        let gas = self
            .gas
            .as_ref()
            .ok_or_else(|| FluidError::InvalidState("gas solver missing".into()))?;
        gas.extract_volume_frame(self.frame, threshold)
    }

    /// Export the current gas/smoke/fire frame directly as an OpenVDB 224 `.vdb` file
    /// readable natively by Blender 5.3 `Volume` objects.
    pub fn export_vdb(&mut self, path: &Path, include_velocity: bool) -> FluidResult<usize> {
        let frame = self.extract_gas_frame(1e-3)?;
        vdb_writer::write_vdb_file(path, &frame, include_velocity)
    }

    /// Read current liquid particles back to host memory.
    pub fn read_particles(&self) -> FluidResult<Vec<GpuParticle>> {
        let domain = self.require_domain()?;
        if !matches!(domain.mode, SolverMode::Liquid | SolverMode::Coupled) {
            return Err(FluidError::InvalidState(
                "read_particles requires Liquid or Coupled mode".into(),
            ));
        }
        match self.liquid.as_ref() {
            Some(solver) => solver.read_particles(),
            None => Ok(Vec::new()),
        }
    }

    /// Read current secondary whitewater (spray/foam/bubble) particles back to host memory.
    pub fn read_whitewater(&self) -> FluidResult<Vec<GpuWhitewater>> {
        let domain = self.require_domain()?;
        if !matches!(domain.mode, SolverMode::Liquid | SolverMode::Coupled) {
            return Err(FluidError::InvalidState(
                "read_whitewater requires Liquid or Coupled mode".into(),
            ));
        }
        match self.liquid.as_ref() {
            Some(solver) => solver.read_whitewater(),
            None => Ok(Vec::new()),
        }
    }

    /// Reset simulation state (frame=0, time=0, clear cancellation, clear GPU particle & grid buffers).
    pub fn reset(&mut self) -> FluidResult<()> {
        let _ = self.require_domain()?;
        self.frame = 0;
        self.time_s = 0.0;
        self.cancelled.store(false, Ordering::SeqCst);
        self.last_telemetry = None;
        if let Some(liquid) = self.liquid.as_mut() {
            liquid.reset()?;
        }
        if let Some(gas) = self.gas.as_mut() {
            gas.reset()?;
        }
        self.colliders_dirty = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collider::ColliderShape;
    use crate::emitter::{GasEmitterShape, LiquidEmitterShape};

    #[test]
    fn new_session_is_lazy_and_uninitialized() {
        let s = FluidSession::new();
        assert!(!s.is_initialized());
        assert_eq!(s.current_frame(), 0);
        assert!(s.adapter_summary().is_none());
    }

    #[test]
    fn step_and_extract_before_init_fail_cleanly() {
        let mut s = FluidSession::new();
        assert!(matches!(s.step_frame(), Err(FluidError::InvalidState(_))));
        assert!(matches!(s.extract_mesh(), Err(FluidError::InvalidState(_))));
        assert!(matches!(
            s.extract_gas_frame(1e-3),
            Err(FluidError::InvalidState(_))
        ));
        assert!(matches!(s.reset(), Err(FluidError::InvalidState(_))));
    }

    #[test]
    fn init_domain_rejects_invalid_config_without_gpu() {
        let mut s = FluidSession::new();
        let mut bad = DomainConfig::default();
        bad.gravity[2] = f32::NAN;
        assert!(matches!(
            s.init_domain(bad),
            Err(FluidError::InvalidConfig(_))
        ));
        assert!(!s.is_initialized());
    }

    #[test]
    fn cancel_short_circuits_and_reset_clears_cancel() {
        let mut s = FluidSession::new();
        s.init_domain(DomainConfig {
            resolution: [16, 16, 16],
            ..DomainConfig::default()
        })
        .unwrap();
        let handle = s.cancel_handle();
        handle.store(true, Ordering::SeqCst);
        assert!(s.is_cancelled());
        assert!(matches!(s.step_frame(), Err(FluidError::Cancelled)));
        assert!(matches!(s.extract_mesh(), Err(FluidError::Cancelled)));
        s.reset().unwrap();
        assert!(!s.is_cancelled());
    }

    #[test]
    fn mode_guards_reject_wrong_extract() {
        let mut s = FluidSession::new();
        s.init_domain(DomainConfig {
            mode: SolverMode::Gas,
            resolution: [16, 16, 16],
            ..DomainConfig::default()
        })
        .unwrap();
        assert!(matches!(s.extract_mesh(), Err(FluidError::InvalidState(_))));
        assert!(matches!(
            s.read_particles(),
            Err(FluidError::InvalidState(_))
        ));
    }

    #[test]
    fn emitters_and_obstacles_register_and_clear() {
        let mut s = FluidSession::new();
        s.init_domain(DomainConfig {
            resolution: [16, 16, 16],
            ..DomainConfig::default()
        })
        .unwrap();
        s.add_emitter(LiquidEmitter {
            id: "drop".into(),
            shape: LiquidEmitterShape::Sphere {
                center: [0.0, 0.0, 1.0],
                radius: 0.2,
            },
            initial_velocity: [0.0, 0.0, 0.0],
            continuous: false,
            particles_per_cell: 2,
            start_frame: 0,
            end_frame: Some(0),
            jitter: 0.25,
            enabled: true,
        })
        .unwrap();
        s.add_gas_emitter(GasEmitter {
            id: "fire".into(),
            shape: GasEmitterShape::Sphere {
                center: [0.0, 0.0, 0.3],
                radius: 0.2,
            },
            density: 1.0,
            temperature_k: 1800.0,
            fuel: 1.0,
            speed: 2.0,
            emission_rate: 1.0,
            start_frame: 0,
            end_frame: None,
            enabled: true,
        })
        .unwrap();
        s.add_obstacle(Collider {
            id: "wall".into(),
            shape: ColliderShape::Plane {
                normal: [-1.0, 0.0, 0.0],
                offset: -0.5,
            },
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
            sticky: true,
            friction_override: None,
            adhesion_override: None,
            enabled: true,
        })
        .unwrap();
        assert_eq!(s.liquid_emitters().len(), 1);
        assert_eq!(s.gas_emitters().len(), 1);
        assert_eq!(s.obstacles().len(), 1);
        s.clear_emitters();
        s.clear_obstacles();
        assert!(s.liquid_emitters().is_empty());
        assert!(s.gas_emitters().is_empty());
        assert!(s.obstacles().is_empty());
    }
}
