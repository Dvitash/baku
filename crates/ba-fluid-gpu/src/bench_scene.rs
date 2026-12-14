//! Canonical pure-Rust simulation scenes and reproducible GPU benchmarks.
//!
//! All benchmarks drive [`FluidSession`] (which uses the exact shipped WGSL compute shaders,
//! [`crate::liquid_solver::GpuLiquidSolver`], [`crate::gas_solver::GpuGasSolver`], and
//! [`crate::mesher::GpuMesher`]).

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::collider::{Collider, ColliderShape};
use crate::config::{
    AdhesionConfig, BoundaryMask, DomainConfig, GasConfig, GasPreset, LiquidConfig, LiquidPreset,
    MeshingConfig, SolverMode,
};
use crate::emitter::{GasEmitter, GasEmitterShape, LiquidEmitter, LiquidEmitterShape};
use crate::error::FluidResult;
use crate::session::FluidSession;

/// Mantaflow CPU reference wall-clock baseline (100 frames = 20 minutes = 1,200 s).
pub const MANTAFLOW_REFERENCE_SECONDS: f64 = 1200.0;

/// Structured benchmark report comparing against the 1,200 s Mantaflow baseline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub scene: String,
    pub adapter: String,
    pub backend: String,
    pub resolution: [u32; 3],
    pub frames: u32,
    pub total_s: f64,
    pub avg_solve_ms: f64,
    pub avg_mesh_ms: f64,
    pub avg_total_ms: f64,
    pub peak_particles: u32,
    pub peak_triangles: usize,
    pub peak_active_bricks: u32,
    pub stuck_particles_final: u32,
    pub speedup_vs_mantaflow_1200s: f64,
}

/// Canonical Scene 1: 3D arterial blood wall-splat + crown splash (200k–500k particles, 128³–192³).
///
/// - A high-velocity arterial blood burst slams horizontally into a sticky vertical glass/parchment
///   wall at `x = 0.55`, clinging and creeping downward in rivulets under gravity.
/// - A falling central blood sphere impacts a shallow floor pool to form a 3D crown splash.
pub fn blood_wall_splat_and_crown_splash(
    resolution: [u32; 3],
    max_particles: u32,
) -> (DomainConfig, Vec<LiquidEmitter>, Vec<Collider>) {
    let mut liquid = LiquidConfig::from_preset(LiquidPreset::ArterialBlood);
    liquid.max_particles = max_particles;
    // Perf Pass 2: 16 Jacobi/Red-Black pressure sweeps are enough once empty
    // air cells early-exit before any integer div/mod or neighbour traffic.
    liquid.pressure_iters = 16;
    liquid.viscosity_iters = 4;
    // Cohesive crimson film: high surface tension plus viscous blood and a strong
    // wetting band keep the impact a glossy connected sheet with thick rivulets.
    liquid.surface_tension = 0.16;
    liquid.viscosity = 0.055;
    liquid.adhesion.strength = 26.0;
    liquid.adhesion.yield_stress = 8.0;

    let domain = DomainConfig {
        mode: SolverMode::Liquid,
        resolution,
        domain_min: [-1.0, -1.0, 0.0],
        domain_max: [1.0, 1.0, 2.0],
        gravity: [0.0, 0.0, -9.81],
        fps: 24.0,
        // Perf Pass 2: 0.65 / 6 substeps trims substep count on the splash peak
        // while keeping the same frame-rate CFL stability envelope.
        cfl: 0.65,
        min_substeps: 1,
        max_substeps: 6,
        max_speed: 35.0,
        boundaries: BoundaryMask::all_closed(),
        liquid,
        meshing: MeshingConfig {
            enabled: true,
            anisotropic: true,
            anisotropic_kr: 4.0,
            particle_radius_voxels: 2.2,
            iso_level: 0.16,
            // Perf Pass 2: the GPU narrow-band SDF smoothing already yields
            // smooth normals, so the CPU-side Taubin pass is disabled.
            sdf_smoothing_iters: 3,
            taubin_iters: 0,
            max_vertices: 3_000_000,
            max_triangles: 2_000_000,
            smooth_normals: true,
        },
        ..DomainConfig::default()
    };

    let emitters = vec![
        // 1. Shallow floor blood basin for crown splash
        LiquidEmitter {
            id: "floor_pool".into(),
            shape: LiquidEmitterShape::Box {
                min: [-0.72, -0.72, 0.05],
                max: [0.48, 0.72, 0.19],
            },
            initial_velocity: [0.0, 0.0, 0.0],
            continuous: false,
            particles_per_cell: 3,
            start_frame: 0,
            end_frame: Some(0),
            jitter: 0.35,
            enabled: true,
        },
        // 2. Dense arterial blood jet slamming cohesively into the backlit vertical
        //    glass wall at x = 0.55: one solid sheet across the impact window
        //    instead of a hollow spread ring, so it drips as connected rivulets.
        LiquidEmitter {
            id: "wall_splat_burst".into(),
            shape: LiquidEmitterShape::Jet {
                origin: [0.05, 0.0, 1.25],
                direction: [1.0, 0.0, 0.06],
                radius: 0.24,
            },
            initial_velocity: [6.8, 0.0, 0.5],
            continuous: true,
            particles_per_cell: 3,
            start_frame: 0,
            end_frame: Some(12),
            jitter: 0.4,
            enabled: true,
        },
        // 3. Falling blood sphere generating a 3D crown splash in the floor pool
        LiquidEmitter {
            id: "crown_drop".into(),
            shape: LiquidEmitterShape::Sphere {
                center: [-0.25, 0.0, 0.95],
                radius: 0.24,
            },
            initial_velocity: [0.3, 0.0, -4.5],
            continuous: false,
            particles_per_cell: 3,
            start_frame: 2,
            end_frame: Some(2),
            jitter: 0.3,
            enabled: true,
        },
    ];

    let colliders = vec![
        // Sticky vertical glass/parchment wall at x = 0.55 (outward normal points -X toward fluid)
        Collider {
            id: "vertical_glass_wall".into(),
            shape: ColliderShape::Box {
                center: [0.70, 0.0, 1.0],
                half_extents: [0.15, 0.95, 1.0],
            },
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
            sticky: true,
            friction_override: None,
            adhesion_override: None,
            enabled: true,
        },
    ];

    (domain, emitters, colliders)
}

/// Canonical Scene 2: Compact 48³ deterministic vertical wall adhesion probe.
///
/// Fires arterial blood directly into a vertical wall at `x = 0.25`. Toggling `adhesion_enabled`
/// directly proves wall-adhesion clinging & slow dripping retention versus Mantaflow's free-slip detachment.
pub fn vertical_wall_adhesion_probe(
    adhesion_enabled: bool,
) -> (DomainConfig, Vec<LiquidEmitter>, Vec<Collider>) {
    let mut liquid = LiquidConfig::from_preset(LiquidPreset::ThickBlood);
    liquid.max_particles = 40_000;
    liquid.pressure_iters = 16;
    liquid.viscosity_iters = 4;
    if !adhesion_enabled {
        liquid.adhesion = AdhesionConfig {
            enabled: false,
            strength: 0.0,
            wall_friction: 0.0,
            yield_stress: 0.0,
            ..AdhesionConfig::water()
        };
    }

    let domain = DomainConfig {
        mode: SolverMode::Liquid,
        resolution: [48, 48, 48],
        domain_min: [-0.6, -0.6, 0.0],
        domain_max: [0.6, 0.6, 1.2],
        gravity: [0.0, 0.0, -9.81],
        fps: 24.0,
        cfl: 0.5,
        min_substeps: 2,
        max_substeps: 6,
        max_speed: 25.0,
        boundaries: BoundaryMask::all_closed(),
        liquid,
        meshing: MeshingConfig {
            enabled: true,
            anisotropic: true,
            sdf_smoothing_iters: 1,
            taubin_iters: 1,
            max_vertices: 500_000,
            max_triangles: 500_000,
            ..MeshingConfig::default()
        },
        ..DomainConfig::default()
    };

    let emitters = vec![LiquidEmitter {
        id: "adhesion_burst".into(),
        shape: LiquidEmitterShape::Sphere {
            center: [0.02, 0.0, 0.78],
            radius: 0.14,
        },
        initial_velocity: [4.2, 0.0, 0.4],
        continuous: false,
        particles_per_cell: 2,
        start_frame: 0,
        end_frame: Some(0),
        jitter: 0.25,
        enabled: true,
    }];

    let colliders = vec![Collider {
        id: "sticky_vertical_wall".into(),
        shape: ColliderShape::Box {
            center: [0.40, 0.0, 0.6],
            half_extents: [0.15, 0.55, 0.6],
        },
        linear_velocity: [0.0; 3],
        angular_velocity: [0.0; 3],
        sticky: adhesion_enabled,
        friction_override: None,
        adhesion_override: None,
        enabled: true,
    }];

    (domain, emitters, colliders)
}

/// Canonical Scene 3: EmberGen-class fireball explosion + billowing smoke around an obstacle sphere.
pub fn fireball_explosion_smoke(
    resolution: [u32; 3],
) -> (DomainConfig, Vec<GasEmitter>, Vec<Collider>) {
    let mut gas = GasConfig::from_preset(GasPreset::Explosion);
    gas.pressure_iters = 20;
    // EmberGen-class blast: tighter vorticity confinement, longer-lived soot and a
    // hotter, faster-burning core that erupts into a turbulent mushroom plume.
    gas.vorticity = 18.0;
    gas.buoyancy_beta = 0.011;
    gas.buoyancy_alpha = 0.06;
    gas.burn_rate = 3.8;
    gas.heat_release_k = 2100.0;
    gas.soot_rate = 2.4;
    gas.expansion_rate = 0.55;
    gas.density_dissipation = 0.16;
    gas.flame_dissipation = 2.6;
    gas.temp_cooling = 0.72;

    let domain = DomainConfig {
        mode: SolverMode::Gas,
        resolution,
        domain_min: [-1.2, -1.2, 0.0],
        domain_max: [1.2, 1.2, 2.8],
        gravity: [0.0, 0.0, -9.81],
        wind: [0.35, 0.0, 0.0],
        fps: 24.0,
        cfl: 0.8,
        min_substeps: 1,
        max_substeps: 4,
        max_speed: 40.0,
        boundaries: BoundaryMask::open_sides_and_top(),
        gas,
        meshing: MeshingConfig {
            enabled: false,
            ..MeshingConfig::default()
        },
        ..DomainConfig::default()
    };

    let emitters = vec![GasEmitter {
        id: "fireball_core".into(),
        shape: GasEmitterShape::Sphere {
            center: [0.0, 0.0, 0.44],
            radius: 0.32,
        },
        density: 1.4,
        temperature_k: 2400.0,
        fuel: 1.4,
        speed: 3.2,
        emission_rate: 5.0,
        start_frame: 0,
        end_frame: Some(12),
        enabled: true,
    }];

    let colliders = vec![Collider {
        id: "deflector_sphere".into(),
        shape: ColliderShape::Sphere {
            center: [0.08, 0.0, 1.35],
            radius: 0.28,
        },
        linear_velocity: [0.0; 3],
        angular_velocity: [0.0; 3],
        sticky: false,
        friction_override: None,
        adhesion_override: None,
        enabled: true,
    }];

    (domain, emitters, colliders)
}

/// Execute the canonical 3D blood wall-splat + crown splash GPU benchmark.
pub fn run_liquid_benchmark(
    resolution: [u32; 3],
    frames: u32,
    max_particles: u32,
    extract_mesh: bool,
) -> FluidResult<BenchReport> {
    let (domain, emitters, colliders) =
        blood_wall_splat_and_crown_splash(resolution, max_particles);
    let mut session = FluidSession::new();
    session.init_domain(domain)?;
    for e in emitters {
        session.add_emitter(e)?;
    }
    for c in colliders {
        session.add_obstacle(c)?;
    }

    let started = Instant::now();
    let mut solve_ms_sum = 0.0f64;
    let mut mesh_ms_sum = 0.0f64;
    let mut peak_particles = 0u32;
    let mut peak_triangles = 0usize;
    let mut stuck_final = 0u32;

    for _ in 0..frames {
        let tel = session.step_frame()?;
        if let Some(l) = tel.liquid {
            solve_ms_sum += l.step_ms;
            peak_particles = peak_particles.max(l.particle_count);
            stuck_final = l.stuck_particles;
        }
        if extract_mesh {
            let mesh = session.extract_mesh()?;
            mesh_ms_sum += mesh.extract_ms;
            peak_triangles = peak_triangles.max(mesh.triangle_count());
        }
    }

    let total_s = started.elapsed().as_secs_f64();
    let n = f64::from(frames.max(1));
    let summary = session.adapter_summary();
    let scaled_100_s = if frames > 0 {
        total_s * (100.0 / f64::from(frames))
    } else {
        0.0
    };

    Ok(BenchReport {
        scene: "blood_wall_splat_and_crown_splash".into(),
        adapter: summary
            .as_ref()
            .map_or_else(|| "unknown".into(), |s| s.name.clone()),
        backend: summary
            .as_ref()
            .map_or_else(|| "unknown".into(), |s| s.backend.clone()),
        resolution,
        frames,
        total_s,
        avg_solve_ms: solve_ms_sum / n,
        avg_mesh_ms: mesh_ms_sum / n,
        avg_total_ms: (total_s * 1000.0) / n,
        peak_particles,
        peak_triangles,
        peak_active_bricks: 0,
        stuck_particles_final: stuck_final,
        speedup_vs_mantaflow_1200s: if scaled_100_s > 1e-6 {
            MANTAFLOW_REFERENCE_SECONDS / scaled_100_s
        } else {
            0.0
        },
    })
}

/// Execute the canonical EmberGen-class fireball & smoke GPU benchmark.
pub fn run_gas_benchmark(resolution: [u32; 3], frames: u32) -> FluidResult<BenchReport> {
    let (domain, emitters, colliders) = fireball_explosion_smoke(resolution);
    let mut session = FluidSession::new();
    session.init_domain(domain)?;
    for e in emitters {
        session.add_gas_emitter(e)?;
    }
    for c in colliders {
        session.add_obstacle(c)?;
    }

    let started = Instant::now();
    let mut solve_ms_sum = 0.0f64;
    let mut peak_bricks = 0u32;

    for _ in 0..frames {
        let tel = session.step_frame()?;
        if let Some(g) = tel.gas {
            solve_ms_sum += g.step_ms;
            peak_bricks = peak_bricks.max(g.active_bricks);
        }
    }

    let total_s = started.elapsed().as_secs_f64();
    let n = f64::from(frames.max(1));
    let summary = session.adapter_summary();
    let scaled_100_s = if frames > 0 {
        total_s * (100.0 / f64::from(frames))
    } else {
        0.0
    };

    Ok(BenchReport {
        scene: "fireball_explosion_smoke".into(),
        adapter: summary
            .as_ref()
            .map_or_else(|| "unknown".into(), |s| s.name.clone()),
        backend: summary
            .as_ref()
            .map_or_else(|| "unknown".into(), |s| s.backend.clone()),
        resolution,
        frames,
        total_s,
        avg_solve_ms: solve_ms_sum / n,
        avg_mesh_ms: 0.0,
        avg_total_ms: (total_s * 1000.0) / n,
        peak_particles: 0,
        peak_triangles: 0,
        peak_active_bricks: peak_bricks,
        stuck_particles_final: 0,
        speedup_vs_mantaflow_1200s: if scaled_100_s > 1e-6 {
            MANTAFLOW_REFERENCE_SECONDS / scaled_100_s
        } else {
            0.0
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_scenes_validate_cleanly() {
        let (d1, e1, c1) = blood_wall_splat_and_crown_splash([128, 128, 128], 300_000);
        assert!(d1.validate().is_ok());
        assert!(e1.iter().all(|e| e.validate().is_ok()));
        assert!(c1.iter().all(|c| c.validate().is_ok()));

        let (d2, e2, c2) = vertical_wall_adhesion_probe(true);
        assert!(d2.validate().is_ok());
        assert!(e2.iter().all(|e| e.validate().is_ok()));
        assert!(c2.iter().all(|c| c.validate().is_ok()));

        let (d3, e3, c3) = fireball_explosion_smoke([96, 96, 96]);
        assert!(d3.validate().is_ok());
        assert!(e3.iter().all(|e| e.validate().is_ok()));
        assert!(c3.iter().all(|c| c.validate().is_ok()));
    }
}
