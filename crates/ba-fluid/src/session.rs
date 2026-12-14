//! Per-domain persistent Psychoscript fluid solver session.

use crate::ffi::{self, BA_OK, BaFluidPointers};
use crate::host::{HandleTracker, build_fs_host, build_manta_host};
use psychoscript::{Compiled, Data, Limits, ProgramOptions, Runtime, Session};
use serde_json::Value;
use std::sync::{Arc, OnceLock};

/// Element type a native fluid storage must expose before Rust may hand its address to C++.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ElemKind {
    /// `Grid<Real>` / `MeshDataImpl<Real>` scalar float storage.
    Real,
    /// `Grid<int>` flag storage.
    Int,
    /// A sized `std::vector<T>` object handed over as an opaque handle.
    Vector,
}

impl ElemKind {
    const fn code(self) -> i32 {
        match self {
            ElemKind::Real => 0,
            ElemKind::Int => 2,
            ElemKind::Vector => 100,
        }
    }

    const fn stride(self) -> u64 {
        match self {
            ElemKind::Real => 4,
            ElemKind::Int => 4,
            ElemKind::Vector => 0,
        }
    }
}

/// Which solver a published grid must belong to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DimsClass {
    /// Allocated on the base solver: dimensions must match the domain resolution exactly.
    Base,
    /// Allocated on the wavelet noise solver: bounded by the upres cell budget.
    Noise,
    /// An opaque `std::vector<T>` object: dimensions carry the element count.
    Vector,
}

fn cfg_i64(cfg: &Value, key: &str) -> i64 {
    cfg.get(key).and_then(Value::as_i64).unwrap_or(0)
}

const MANTA_JS: &str = include_str!("../js/manta.js");
const COMMON_JS: &str = include_str!("../js/common.js");
const SMOKE_JS: &str = include_str!("../js/smoke.js");
const LIQUID_JS: &str = include_str!("../js/liquid.js");
const ENTRY_JS: &str = include_str!("../js/entry.js");

fn bundled_source() -> String {
    let mut s = String::with_capacity(
        MANTA_JS.len() + COMMON_JS.len() + SMOKE_JS.len() + LIQUID_JS.len() + ENTRY_JS.len() + 16,
    );
    s.push_str(MANTA_JS);
    s.push('\n');
    s.push_str(COMMON_JS);
    s.push('\n');
    s.push_str(SMOKE_JS);
    s.push('\n');
    s.push_str(LIQUID_JS);
    s.push('\n');
    s.push_str(ENTRY_JS);
    s
}

fn compiled_solver() -> &'static Compiled {
    static COMPILED: OnceLock<Compiled> = OnceLock::new();
    COMPILED.get_or_init(|| {
        let rt = Runtime::make().limits(solver_limits()).offload(false);
        rt.compile(&bundled_source())
            .expect("bundled Psychoscript fluid solver failed to compile")
    })
}

fn solver_limits() -> Limits {
    Limits {
        max_steps: Some(100_000_000),
        max_heap_bytes: Some(256 << 20),
        max_value_depth: Some(128),
        max_result_bytes: Some(1 << 20),
        max_output_bytes: Some(1 << 20),
        timeout_ms: Some(600_000),
        names: psychoscript::LimitNames {
            max_objects: Some("fluid.max_objects"),
            max_strings: Some("fluid.max_strings"),
            max_heap_bytes: Some("fluid.max_heap_bytes"),
            max_result_bytes: Some("fluid.max_result_bytes"),
        },
        ..Limits::default()
    }
}

pub struct FluidSession {
    session: Session,
    tracker: Arc<HandleTracker>,
    failed: Option<String>,
}

impl FluidSession {
    fn check_failed(&self) -> Result<(), String> {
        match &self.failed {
            Some(e) => Err(format!("fluid solver session is poisoned: {e}")),
            None => Ok(()),
        }
    }

    fn poison(&mut self, error: String) -> String {
        if self.failed.is_none() {
            self.failed = Some(error.clone());
        }
        error
    }

    pub fn new(solver_id: i32, cfg_json: &str, debug_level: i32) -> Result<Self, String> {
        let tracker = Arc::new(HandleTracker::default());
        let manta = build_manta_host(Arc::clone(&tracker));
        let cache_dir = serde_json::from_str::<Value>(cfg_json)
            .ok()
            .and_then(|v| {
                v.get("cache_dir")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let fs = build_fs_host(&cache_dir)?;
        let rt = Runtime::make()
            .globals(move |_| [("__manta", manta.clone()), ("__fs", fs.clone())])
            .limits(solver_limits())
            .offload(false);
        let compiled = compiled_solver();
        let (mut session, boot) = rt.session(compiled, &ProgramOptions::new());
        if let Err(diag) = boot.result {
            return Err(format!("Psychoscript fluid boot failed: {diag:?}"));
        }
        let outcome = session.call(
            "create",
            &[
                Data::from_json(&Value::from(solver_id)),
                Data::from(cfg_json),
                Data::from_json(&Value::from(debug_level)),
            ],
        );
        if let Err(diag) = outcome.result {
            return Err(format!("Psychoscript fluid create failed: {diag:?}"));
        }
        Ok(Self {
            session,
            tracker,
            failed: None,
        })
    }

    #[cfg(test)]
    pub fn new_with_hosts(
        solver_id: i32,
        cfg_json: &str,
        debug_level: i32,
        manta: psychoscript::HostValue,
        fs: psychoscript::HostValue,
    ) -> Result<Self, String> {
        let tracker = Arc::new(HandleTracker::mock());
        let rt = Runtime::make()
            .globals(move |_| [("__manta", manta.clone()), ("__fs", fs.clone())])
            .limits(solver_limits())
            .offload(false);
        let compiled = compiled_solver();
        let (mut session, boot) = rt.session(compiled, &ProgramOptions::new());
        if let Err(diag) = boot.result {
            return Err(format!("Psychoscript fluid boot failed: {diag:?}"));
        }
        let outcome = session.call(
            "create",
            &[
                Data::from_json(&Value::from(solver_id)),
                Data::from(cfg_json),
                Data::from_json(&Value::from(debug_level)),
            ],
        );
        if let Err(diag) = outcome.result {
            return Err(format!("Psychoscript fluid create failed: {diag:?}"));
        }
        Ok(Self {
            session,
            tracker,
            failed: None,
        })
    }

    pub fn init_component(&mut self, comp: i32, cfg_json: &str) -> Result<(), String> {
        self.check_failed()?;
        let out = self.session.call(
            "initComponent",
            &[Data::from_json(&Value::from(comp)), Data::from(cfg_json)],
        );
        match out.result {
            Ok(_) => Ok(()),
            Err(d) => Err(self.poison(format!("initComponent({comp}): {d:?}"))),
        }
    }

    pub fn update_variables(&mut self, cfg_json: &str) -> Result<(), String> {
        self.check_failed()?;
        let out = self
            .session
            .call("updateVariables", &[Data::from(cfg_json)]);
        match out.result {
            Ok(_) => Ok(()),
            Err(d) => Err(self.poison(format!("updateVariables: {d:?}"))),
        }
    }

    pub fn adapt_timestep(&mut self) -> Result<(), String> {
        self.check_failed()?;
        let out = self.session.call("adaptTimestep", &[]);
        match out.result {
            Ok(_) => Ok(()),
            Err(d) => Err(self.poison(format!("adaptTimestep: {d:?}"))),
        }
    }

    pub fn get_frame(&mut self) -> Result<i32, String> {
        self.check_failed()?;
        let out = self.session.call("getFrame", &[]);
        let val = out.json().map_err(|d| format!("getFrame: {d:?}"))?;
        let frame = val
            .as_i64()
            .ok_or_else(|| "getFrame returned a non-integer".to_string())?;
        i32::try_from(frame).map_err(|_| format!("getFrame returned an out-of-range frame {frame}"))
    }

    pub fn get_timestep(&mut self) -> Result<f32, String> {
        self.check_failed()?;
        let out = self.session.call("getTimestep", &[]);
        let val = out.json().map_err(|d| format!("getTimestep: {d:?}"))?;
        let dt =
            val.as_f64()
                .ok_or_else(|| "getTimestep returned a non-number".to_string())? as f32;
        if !dt.is_finite() || dt <= 0.0 {
            return Err(self.poison(format!("getTimestep returned an invalid timestep {dt}")));
        }
        Ok(dt)
    }

    pub fn bake(
        &mut self,
        op_kind: i32,
        dir: &str,
        frame: i32,
        vol_fmt: &str,
        mesh_fmt: &str,
        resumable: bool,
    ) -> Result<(), String> {
        self.check_failed()?;
        let out = self.session.call(
            "bake",
            &[
                Data::from_json(&Value::from(op_kind)),
                Data::from(dir),
                Data::from_json(&Value::from(frame)),
                Data::from(vol_fmt),
                Data::from(mesh_fmt),
                Data::from_json(&Value::from(resumable)),
            ],
        );
        match out.result {
            Ok(_) => Ok(()),
            Err(d) => Err(self.poison(format!("bake(op={op_kind}, frame={frame}): {d:?}"))),
        }
    }

    pub fn write_cache(
        &mut self,
        op_kind: i32,
        dir: &str,
        frame: i32,
        vol_fmt: &str,
        resumable: bool,
    ) -> Result<(), String> {
        self.check_failed()?;
        let out = self.session.call(
            "writeCache",
            &[
                Data::from_json(&Value::from(op_kind)),
                Data::from(dir),
                Data::from_json(&Value::from(frame)),
                Data::from(vol_fmt),
                Data::from_json(&Value::from(resumable)),
            ],
        );
        match out.result {
            Ok(_) => Ok(()),
            Err(d) => Err(self.poison(format!("writeCache(op={op_kind}, frame={frame}): {d:?}"))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn read_cache(
        &mut self,
        op_kind: i32,
        dir: &str,
        frame: i32,
        vol_fmt: &str,
        mesh_fmt: &str,
        resumable: bool,
        source_domain: bool,
    ) -> Result<(), String> {
        self.check_failed()?;
        let out = self.session.call(
            "readCache",
            &[
                Data::from_json(&Value::from(op_kind)),
                Data::from(dir),
                Data::from_json(&Value::from(frame)),
                Data::from(vol_fmt),
                Data::from(mesh_fmt),
                Data::from_json(&Value::from(resumable)),
                Data::from_json(&Value::from(source_domain)),
            ],
        );
        match out.result {
            Ok(_) => Ok(()),
            Err(d) => Err(self.poison(format!("readCache(op={op_kind}, frame={frame}): {d:?}"))),
        }
    }

    pub fn resolve_pointers(&mut self, cfg_json: &str) -> Result<BaFluidPointers, String> {
        self.check_failed()?;
        let out = self
            .session
            .call("getPointerHandles", &[Data::from(cfg_json)]);
        let val = out
            .json()
            .map_err(|d| format!("getPointerHandles: {d:?}"))?;

        let cfg: Value = serde_json::from_str(cfg_json)
            .map_err(|e| self.poison(format!("fluid config JSON is malformed: {e}")))?;
        let smoke = cfg
            .get("using_smoke")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let liquid = cfg
            .get("using_liquid")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // Authoritative domain resolution: every grid the solver publishes is allocated on one of
        // its solvers, so its dimensions must match the base resolution (or the noise upres
        // resolution for the *_high grids). Taken from the same config the solver was built from.
        let res = [
            cfg_i64(&cfg, "res_x"),
            cfg_i64(&cfg, "res_y"),
            cfg_i64(&cfg, "res_z"),
        ];
        if res.iter().any(|&d| d <= 0) {
            return Err(self.poison(format!(
                "fluid config JSON has an invalid domain resolution {res:?}"
            )));
        }
        let base_cells = res[0].saturating_mul(res[1]).saturating_mul(res[2]);
        let noise_scale = cfg_i64(&cfg, "noise_scale").max(1);
        /* The wavelet solver derives its resolution from grid spacing with truncation, so its cell
         * count is bounded rather than exact. */
        let noise_cells = base_cells
            .saturating_mul(noise_scale)
            .saturating_mul(noise_scale)
            .saturating_mul(noise_scale);
        const MAX_VECTOR_BYTES: u64 = 4 * 1024 * 1024 * 1024;

        // A failed lookup for a non-zero handle, or a null address, is an error - never a silent
        // zero that lets C++ dereference a null density/velocity array. Every field also declares
        // the element type, the dimension class and (for vector objects) the element stride, so a
        // wrong grid kind, a grid from the wrong solver or a truncated buffer is rejected here
        // instead of being reinterpreted by C++.
        let ptr = |key: &str,
                   kind: i32,
                   elem: ElemKind,
                   dims_class: DimsClass,
                   vec_stride: u64|
         -> Result<u64, String> {
            let h = val.get(key).and_then(Value::as_u64).unwrap_or(0);
            if h == 0 {
                return Ok(0);
            }
            let mut addr: u64 = 0;
            let mut elem_kind: i32 = -1;
            let mut dims = [0i64; 3];
            let mut generation: u64 = 0;
            let rc = unsafe {
                ffi::ba_manta_data_ptr_typed(
                    h,
                    kind,
                    &mut addr,
                    &mut elem_kind,
                    dims.as_mut_ptr(),
                    &mut generation,
                )
            };
            if rc != BA_OK {
                return Err(format!(
                    "data pointer '{key}' (handle {h}, kind {kind}) failed: {}",
                    ffi::last_error()
                ));
            }
            if addr == 0 || generation == 0 {
                return Err(format!(
                    "data pointer '{key}' (handle {h}, kind {kind}) resolved to null"
                ));
            }
            if elem_kind != elem.code() {
                return Err(format!(
                    "data pointer '{key}' has element kind {elem_kind}, expected {}",
                    elem.code()
                ));
            }
            let byte_capacity = match dims_class {
                DimsClass::Base => {
                    if dims != res {
                        return Err(format!(
                            "data pointer '{key}' has dimensions {dims:?}, expected {res:?}"
                        ));
                    }
                    let cells = base_cells as u64;
                    cells.saturating_mul(elem.stride())
                }
                DimsClass::Noise => {
                    if dims.iter().any(|&d| d <= 0) {
                        return Err(format!(
                            "data pointer '{key}' has invalid noise dimensions {dims:?}"
                        ));
                    }
                    let cells = dims[0] as u64 * dims[1] as u64 * dims[2] as u64;
                    if cells == 0 || cells > noise_cells as u64 {
                        return Err(format!(
                            "data pointer '{key}' has noise dimensions {dims:?} outside the {noise_cells}-cell upres budget"
                        ));
                    }
                    cells.saturating_mul(elem.stride())
                }
                DimsClass::Vector => {
                    if dims[1] != 1 || dims[2] != 1 || dims[0] < 0 {
                        return Err(format!(
                            "data pointer '{key}' has invalid vector dimensions {dims:?}"
                        ));
                    }
                    let bytes = (dims[0] as u64).saturating_mul(vec_stride);
                    if bytes > MAX_VECTOR_BYTES {
                        return Err(format!(
                            "data pointer '{key}' declares {bytes} bytes, above the {MAX_VECTOR_BYTES}-byte budget"
                        ));
                    }
                    bytes
                }
            };
            if (byte_capacity == 0 && !matches!(dims_class, DimsClass::Vector))
                || byte_capacity > MAX_VECTOR_BYTES
            {
                return Err(format!(
                    "data pointer '{key}' has an invalid byte capacity {byte_capacity}"
                ));
            }
            Ok(addr)
        };
        macro_rules! p {
            ($key:literal, $kind:expr, $elem:expr, $dims:expr) => {
                ptr($key, $kind, $elem, $dims, 0)?
            };
            ($key:literal, $kind:expr, $elem:expr, $dims:expr, $stride:expr) => {
                ptr($key, $kind, $elem, $dims, $stride)?
            };
        }

        let pointers = BaFluidPointers {
            flags: p!("flags", 0, ElemKind::Int, DimsClass::Base),
            phi_in: p!("phi_in", 0, ElemKind::Real, DimsClass::Base),
            phi_static_in: p!("phi_static_in", 0, ElemKind::Real, DimsClass::Base),
            velocity_x: p!("velocity_x", 0, ElemKind::Real, DimsClass::Base),
            velocity_y: p!("velocity_y", 0, ElemKind::Real, DimsClass::Base),
            velocity_z: p!("velocity_z", 0, ElemKind::Real, DimsClass::Base),
            force_x: p!("force_x", 0, ElemKind::Real, DimsClass::Base),
            force_y: p!("force_y", 0, ElemKind::Real, DimsClass::Base),
            force_z: p!("force_z", 0, ElemKind::Real, DimsClass::Base),
            pressure: p!("pressure", 0, ElemKind::Real, DimsClass::Base),

            phi_out_in: p!("phi_out_in", 0, ElemKind::Real, DimsClass::Base),
            phi_out_static_in: p!("phi_out_static_in", 0, ElemKind::Real, DimsClass::Base),

            phi_obs_in: p!("phi_obs_in", 0, ElemKind::Real, DimsClass::Base),
            phi_obs_static_in: p!("phi_obs_static_in", 0, ElemKind::Real, DimsClass::Base),
            ob_velocity_x: p!("ob_velocity_x", 0, ElemKind::Real, DimsClass::Base),
            ob_velocity_y: p!("ob_velocity_y", 0, ElemKind::Real, DimsClass::Base),
            ob_velocity_z: p!("ob_velocity_z", 0, ElemKind::Real, DimsClass::Base),
            num_obstacle: p!("num_obstacle", 0, ElemKind::Real, DimsClass::Base),

            phi_guide_in: p!("phi_guide_in", 0, ElemKind::Real, DimsClass::Base),
            guide_velocity_x: p!("guide_velocity_x", 0, ElemKind::Real, DimsClass::Base),
            guide_velocity_y: p!("guide_velocity_y", 0, ElemKind::Real, DimsClass::Base),
            guide_velocity_z: p!("guide_velocity_z", 0, ElemKind::Real, DimsClass::Base),
            num_guide: p!("num_guide", 0, ElemKind::Real, DimsClass::Base),

            in_velocity_x: p!("in_velocity_x", 0, ElemKind::Real, DimsClass::Base),
            in_velocity_y: p!("in_velocity_y", 0, ElemKind::Real, DimsClass::Base),
            in_velocity_z: p!("in_velocity_z", 0, ElemKind::Real, DimsClass::Base),

            density: p!("density", 0, ElemKind::Real, DimsClass::Base),
            density_in: p!("density_in", 0, ElemKind::Real, DimsClass::Base),
            shadow: p!("shadow", 0, ElemKind::Real, DimsClass::Base),
            emission_in: p!("emission_in", 0, ElemKind::Real, DimsClass::Base),
            heat: p!("heat", 0, ElemKind::Real, DimsClass::Base),
            heat_in: p!("heat_in", 0, ElemKind::Real, DimsClass::Base),
            flame: p!("flame", 0, ElemKind::Real, DimsClass::Base),
            fuel: p!("fuel", 0, ElemKind::Real, DimsClass::Base),
            react: p!("react", 0, ElemKind::Real, DimsClass::Base),
            fuel_in: p!("fuel_in", 0, ElemKind::Real, DimsClass::Base),
            react_in: p!("react_in", 0, ElemKind::Real, DimsClass::Base),
            color_r: p!("color_r", 0, ElemKind::Real, DimsClass::Base),
            color_g: p!("color_g", 0, ElemKind::Real, DimsClass::Base),
            color_b: p!("color_b", 0, ElemKind::Real, DimsClass::Base),
            color_r_in: p!("color_r_in", 0, ElemKind::Real, DimsClass::Base),
            color_g_in: p!("color_g_in", 0, ElemKind::Real, DimsClass::Base),
            color_b_in: p!("color_b_in", 0, ElemKind::Real, DimsClass::Base),

            density_high: p!("density_high", 0, ElemKind::Real, DimsClass::Noise),
            texture_u: p!("texture_u", 0, ElemKind::Real, DimsClass::Noise),
            texture_v: p!("texture_v", 0, ElemKind::Real, DimsClass::Noise),
            texture_w: p!("texture_w", 0, ElemKind::Real, DimsClass::Noise),
            texture_u2: p!("texture_u2", 0, ElemKind::Real, DimsClass::Noise),
            texture_v2: p!("texture_v2", 0, ElemKind::Real, DimsClass::Noise),
            texture_w2: p!("texture_w2", 0, ElemKind::Real, DimsClass::Noise),
            flame_high: p!("flame_high", 0, ElemKind::Real, DimsClass::Noise),
            fuel_high: p!("fuel_high", 0, ElemKind::Real, DimsClass::Noise),
            react_high: p!("react_high", 0, ElemKind::Real, DimsClass::Noise),
            color_r_high: p!("color_r_high", 0, ElemKind::Real, DimsClass::Noise),
            color_g_high: p!("color_g_high", 0, ElemKind::Real, DimsClass::Noise),
            color_b_high: p!("color_b_high", 0, ElemKind::Real, DimsClass::Noise),

            phi: p!("phi", 0, ElemKind::Real, DimsClass::Base),
            flip_particle_data: p!(
                "flip_particle_data",
                0,
                ElemKind::Vector,
                DimsClass::Vector,
                16
            ),
            flip_particle_velocity: p!(
                "flip_particle_velocity",
                0,
                ElemKind::Vector,
                DimsClass::Vector,
                12
            ),

            mesh_nodes: p!("mesh_nodes", 1, ElemKind::Vector, DimsClass::Vector, 28),
            mesh_triangles: p!("mesh_triangles", 2, ElemKind::Vector, DimsClass::Vector, 16),
            mesh_velocities: p!(
                "mesh_velocities",
                0,
                ElemKind::Vector,
                DimsClass::Vector,
                12
            ),

            particle_data: p!("particle_data", 0, ElemKind::Vector, DimsClass::Vector, 16),
            particle_velocity: p!(
                "particle_velocity",
                0,
                ElemKind::Vector,
                DimsClass::Vector,
                12
            ),
            particle_life: p!("particle_life", 0, ElemKind::Vector, DimsClass::Vector, 4),
        };

        // Mandatory grids: a solver that publishes no flag/velocity (and no density for smoke or
        // phi for liquid) must fail here, before fluid.cc dereferences anything.
        let mut missing = Vec::new();
        if pointers.flags == 0 {
            missing.push("flags");
        }
        if pointers.velocity_x == 0 || pointers.velocity_y == 0 || pointers.velocity_z == 0 {
            missing.push("velocity");
        }
        if smoke && pointers.density == 0 {
            missing.push("density");
        }
        if liquid && pointers.phi == 0 {
            missing.push("phi");
        }
        if !missing.is_empty() {
            return Err(self.poison(format!(
                "mandatory fluid grid pointer(s) missing: {}",
                missing.join(", ")
            )));
        }
        Ok(pointers)
    }

    pub fn destroy(&mut self) {
        let res = self.session.call("destroy", &[]);
        if let Err(e) = &res.result {
            eprintln!("[ba-fluid] JS destroy() error: {e:?}");
        }
        self.tracker.release_all_remaining();
    }
}

impl Drop for FluidSession {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use psychoscript::{Args, HostCtx, HostFunction, HostValue, Val};
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn mock_cfg(is_liquid: bool) -> String {
        let smoke = !is_liquid;
        format!(
            r#"{{"using_smoke":{smoke},"using_liquid":{is_liquid},"using_colors":{smoke},"using_heat":{smoke},"using_fire":{smoke},"using_noise":{smoke},"using_obstacle":true,"using_guiding":true,"using_invel":true,"using_outflow":true,"using_log_dissolve":false,"using_dissolve":{smoke},"domain_closed":true,"bound_conditions":"","boundary_width":1,"delete_in_obstacle":true,"cache_resumable":true,"using_adaptive_time":true,"using_speedvectors":{is_liquid},"using_fractions":{is_liquid},"using_diffusion":{is_liquid},"using_mesh":{is_liquid},"using_improved_mesh":{is_liquid},"using_sndparts":{is_liquid},"sndparticle_boundary_delete":false,"sndparticle_boundary_pushout":true,"using_apic":{is_liquid},"using_viscosity":{is_liquid},"solver_dim":3,"res":16,"res_x":16,"res_y":16,"res_z":16,"guiding_res_x":16,"guiding_res_y":16,"guiding_res_z":16,"min_res_x":0,"min_res_y":0,"min_res_z":0,"base_res_x":16,"base_res_y":16,"base_res_z":16,"time_scale":1.0,"frame_length":0.1,"cfl":4.0,"dt":0.1,"timesteps_min":1,"timesteps_max":4,"time_total":0.0,"time_per_frame":0.0,"vorticity":0.5,"flame_vorticity":0.5,"noise_scale":2,"mesh_scale":2,"particle_scale":1,"wlt_str":1.0,"noise_pos_scale":2.0,"noise_time_anim":0.1,"color_r":0.7,"color_g":0.7,"color_b":0.7,"buoyancy_alpha":-0.001,"buoyancy_beta":0.1,"dissolve_speed":5,"burning_rate":0.75,"flame_smoke":1.0,"ignition_temp":1.5,"max_temp":3.0,"flame_smoke_color_x":0.7,"flame_smoke_color_y":0.7,"flame_smoke_color_z":0.7,"current_frame":1,"start_frame":1,"end_frame":5,"cache_data_format":".vdb","cache_mesh_format":".bobj.gz","cache_noise_format":".vdb","cache_particle_format":".vdb","cache_dir":"/tmp/mock","flip_ratio":0.97,"particle_randomness":0.1,"particle_number":2,"particle_minimum":8,"particle_maximum":16,"particle_radius":1.0,"fractions_threshold":0.05,"fractions_distance":0.5,"mesh_concave_upper":3.5,"mesh_concave_lower":0.4,"mesh_particle_radius":2.0,"mesh_smoothen_pos":1,"mesh_smoothen_neg":1,"particle_band_width":3.0,"sndparticle_tau_min_wc":2.0,"sndparticle_tau_max_wc":8.0,"sndparticle_tau_min_ta":5.0,"sndparticle_tau_max_ta":20.0,"sndparticle_tau_min_k":1.0,"sndparticle_tau_max_k":5.0,"sndparticle_k_wc":200.0,"sndparticle_k_ta":40.0,"sndparticle_k_b":0.5,"sndparticle_k_d":0.6,"sndparticle_l_min":10.0,"sndparticle_l_max":25.0,"sndparticle_potential_radius":2,"sndparticle_update_radius":1,"sndparticle_types":2,"surface_tension":0.1,"fluid_viscosity":0.000001,"domain_size":2.0,"guide_alpha":2.0,"guide_beta":5,"guide_factor":1.0,"gravity_x":0.0,"gravity_y":0.0,"gravity_z":-9.81,"vdb_compression":1,"vdb_precision":1,"vdb_clip":0.0001,"pp_particle_maximum":0,"viscosity_value":0.05,"active_drops":{is_liquid},"active_bubbles":false,"active_floats":false,"active_tracers":false,"is_break":false,"name_data":"fluid_data","name_noise":"fluid_noise","name_mesh":"fluid_mesh","name_particles":"fluid_particles","name_guiding":"fluid_guiding"}}"#
        )
    }

    type MockHosts = (
        HostValue,
        HostValue,
        Arc<Mutex<HashSet<u64>>>,
        Arc<Mutex<Vec<String>>>,
    );

    fn make_mock_hosts() -> MockHosts {
        let next_id = Arc::new(AtomicU64::new(1));
        let live = Arc::new(Mutex::new(HashSet::<u64>::new()));
        let log = Arc::new(Mutex::new(Vec::<String>::new()));

        let log1 = Arc::clone(&log);
        let call_fn = HostFunction::direct(move |ctx: &mut HostCtx<'_>, args: Args<'_>| {
            let name = ctx.text(args.get(0)).unwrap().into_owned();
            log1.lock().unwrap().push(format!("fn:{name}"));
            match name.as_str() {
                "getUvWeight" => Ok(Val::num(0.5)),
                "save" | "load" => Ok(Val::num(1.0)),
                _ => Ok(Val::null()),
            }
        });

        let next2 = Arc::clone(&next_id);
        let live2 = Arc::clone(&live);
        let log2 = Arc::clone(&log);
        let construct = HostFunction::direct(move |ctx: &mut HostCtx<'_>, args: Args<'_>| {
            let cls = ctx.text(args.get(0)).unwrap().into_owned();
            let id = next2.fetch_add(1, Ordering::Relaxed);
            live2.lock().unwrap().insert(id);
            log2.lock().unwrap().push(format!("new:{cls}#{id}"));
            Ok(Val::num(id as f64))
        });

        let next3 = Arc::clone(&next_id);
        let live3 = Arc::clone(&live);
        let log3 = Arc::clone(&log);
        let call_method = HostFunction::direct(move |ctx: &mut HostCtx<'_>, args: Args<'_>| {
            let h = args.get(0).as_f64().unwrap() as u64;
            assert!(
                live3.lock().unwrap().contains(&h),
                "use-after-free handle {h}"
            );
            let method = ctx.text(args.get(1)).unwrap().into_owned();
            log3.lock().unwrap().push(format!("m:{method}"));
            if method == "create" {
                let id = next3.fetch_add(1, Ordering::Relaxed);
                live3.lock().unwrap().insert(id);
                let obj = ctx.object();
                ctx.set(obj, "__manta_handle", Val::num(id as f64))?;
                return Ok(obj);
            }
            if method == "getMax" {
                return Ok(Val::num(1.0));
            }
            if method == "save" || method == "load" {
                return Ok(Val::num(1.0));
            }
            Ok(Val::null())
        });

        let live4 = Arc::clone(&live);
        let get_prop = HostFunction::direct(move |ctx: &mut HostCtx<'_>, args: Args<'_>| {
            let h = args.get(0).as_f64().unwrap() as u64;
            assert!(live4.lock().unwrap().contains(&h), "getProp UAF {h}");
            let prop = ctx.text(args.get(1)).unwrap().into_owned();
            match prop.as_str() {
                "timestep" => Ok(Val::num(0.1)),
                "frame" => Ok(Val::num(1.0)),
                "timePerFrame" => Ok(Val::num(0.0)),
                _ => Ok(Val::num(0.0)),
            }
        });

        let live5 = Arc::clone(&live);
        let set_prop = HostFunction::direct(move |_ctx: &mut HostCtx<'_>, args: Args<'_>| {
            let h = args.get(0).as_f64().unwrap() as u64;
            assert!(live5.lock().unwrap().contains(&h), "setProp UAF {h}");
            Ok(Val::undefined())
        });

        let live6 = Arc::clone(&live);
        let release = HostFunction::direct(move |_ctx: &mut HostCtx<'_>, args: Args<'_>| {
            let h = args.get(0).as_f64().unwrap() as u64;
            live6.lock().unwrap().remove(&h);
            Ok(Val::undefined())
        });

        let manta = HostValue::Object(vec![
            ("callFn".into(), HostValue::Function(call_fn)),
            ("construct".into(), HostValue::Function(construct)),
            ("callMethod".into(), HostValue::Function(call_method)),
            ("getProp".into(), HostValue::Function(get_prop)),
            ("setProp".into(), HostValue::Function(set_prop)),
            ("release".into(), HostValue::Function(release)),
        ]);

        let exists =
            HostFunction::direct(|_ctx: &mut HostCtx<'_>, _args: Args<'_>| Ok(Val::bool(true)));
        let mkdir_all =
            HostFunction::direct(|_ctx: &mut HostCtx<'_>, _args: Args<'_>| Ok(Val::bool(true)));
        let fs = HostValue::Object(vec![
            ("exists".into(), HostValue::Function(exists)),
            ("mkdirAll".into(), HostValue::Function(mkdir_all)),
        ]);

        (manta, fs, live, log)
    }

    #[test]
    fn bundled_psychoscript_solver_compiles_cleanly() {
        let _compiled = compiled_solver();
    }

    #[test]
    fn smoke_and_liquid_full_pipeline_zero_handle_leaks() {
        // Full smoke + fire + heat + colors + noise + obstacle + guiding + invel + outflow
        {
            let cfg = mock_cfg(false);
            let (manta, fs, live, log) = make_mock_hosts();
            let mut s = FluidSession::new_with_hosts(1, &cfg, 0, manta, fs).unwrap();
            for comp in [0, 2, 4, 5, 7, 14, 17, 18, 15, 1, 3, 6, 8] {
                s.init_component(comp, &cfg).unwrap();
            }
            assert!(live.lock().unwrap().len() > 40);
            s.update_variables(&cfg).unwrap();
            s.adapt_timestep().unwrap();
            s.bake(0, "/tmp/mock/data", 1, ".vdb", "", false).unwrap();
            s.bake(1, "/tmp/mock/noise", 1, ".vdb", "", false).unwrap();
            s.bake(4, "/tmp/mock/guiding", 1, ".vdb", "", true).unwrap();
            s.write_cache(0, "/tmp/mock/data", 1, ".vdb", true).unwrap();
            s.write_cache(1, "/tmp/mock/noise", 1, ".vdb", true)
                .unwrap();
            s.read_cache(0, "/tmp/mock/data", 1, ".vdb", "", true, false)
                .unwrap();
            s.read_cache(1, "/tmp/mock/noise", 1, ".vdb", "", true, false)
                .unwrap();
            s.read_cache(4, "/tmp/mock/guiding", 1, ".vdb", "", false, false)
                .unwrap();
            s.read_cache(4, "/tmp/mock/data", 1, ".vdb", "", false, true)
                .unwrap();
            s.destroy();
            assert_eq!(live.lock().unwrap().len(), 0, "smoke leaked mock handles");
            assert!(log.lock().unwrap().iter().any(|x| x == "fn:applyNoiseVec3"));
            assert!(
                log.lock()
                    .unwrap()
                    .iter()
                    .any(|x| x == "fn:PD_fluid_guiding")
            );
        }

        // Full liquid APIC + viscosity + curvature + fractions + mesh + speedvec + secondary particles
        {
            let cfg = mock_cfg(true);
            let (manta, fs, live, log) = make_mock_hosts();
            let mut s = FluidSession::new_with_hosts(2, &cfg, 0, manta, fs).unwrap();
            for comp in [0, 9, 14, 17, 18, 19, 20, 10, 11, 12, 13, 15, 16] {
                s.init_component(comp, &cfg).unwrap();
            }
            assert!(live.lock().unwrap().len() > 50);
            s.update_variables(&cfg).unwrap();
            s.adapt_timestep().unwrap();
            s.bake(0, "/tmp/mock/data", 1, ".vdb", "", false).unwrap();
            s.bake(2, "/tmp/mock/mesh", 1, ".vdb", ".bobj.gz", false)
                .unwrap();
            s.bake(3, "/tmp/mock/particles", 1, ".vdb", "", true)
                .unwrap();
            s.write_cache(0, "/tmp/mock/data", 1, ".vdb", true).unwrap();
            s.read_cache(0, "/tmp/mock/data", 1, ".vdb", "", true, false)
                .unwrap();
            s.read_cache(2, "/tmp/mock/mesh", 1, ".vdb", ".bobj.gz", false, false)
                .unwrap();
            s.read_cache(3, "/tmp/mock/particles", 1, ".vdb", "", true, false)
                .unwrap();
            s.destroy();
            assert_eq!(live.lock().unwrap().len(), 0, "liquid leaked mock handles");
            assert!(
                log.lock()
                    .unwrap()
                    .iter()
                    .any(|x| x == "fn:apicMapPartsToMAC")
            );
            assert!(
                log.lock()
                    .unwrap()
                    .iter()
                    .any(|x| x == "fn:improvedParticleLevelset")
            );
            assert!(
                log.lock()
                    .unwrap()
                    .iter()
                    .any(|x| x == "fn:flipUpdateSecondaryParticles")
            );
        }
    }

    #[test]
    fn flip_union_mesh_and_negative_frames() {
        let cfg = mock_cfg(true)
            .replace("\"using_apic\":true", "\"using_apic\":false")
            .replace(
                "\"using_improved_mesh\":true",
                "\"using_improved_mesh\":false",
            )
            .replace("\"using_guiding\":true", "\"using_guiding\":false")
            .replace("\"using_fractions\":true", "\"using_fractions\":false")
            .replace("\"using_diffusion\":true", "\"using_diffusion\":false")
            .replace("\"using_viscosity\":true", "\"using_viscosity\":false")
            .replace("\"using_sndparts\":true", "\"using_sndparts\":false")
            .replace(
                "\"cache_data_format\":\".vdb\"",
                "\"cache_data_format\":\".uni\"",
            );
        let (manta, fs, live, log) = make_mock_hosts();
        let mut s = FluidSession::new_with_hosts(3, &cfg, 0, manta, fs).unwrap();
        for comp in [0, 9, 14, 17, 18, 10, 11] {
            s.init_component(comp, &cfg).unwrap();
        }
        s.update_variables(&cfg).unwrap();
        s.adapt_timestep().unwrap();
        s.bake(0, "/tmp/mock/data", -1, ".uni", "", false).unwrap();
        s.bake(2, "/tmp/mock/mesh", -1, ".uni", ".obj", false)
            .unwrap();
        s.write_cache(0, "/tmp/mock/data", -1, ".uni", false)
            .unwrap();
        s.read_cache(0, "/tmp/mock/data", -1, ".uni", "", false, false)
            .unwrap();
        s.destroy();
        assert_eq!(live.lock().unwrap().len(), 0, "FLIP leaked mock handles");
        let calls = log.lock().unwrap();
        assert!(calls.iter().any(|x| x == "fn:flipVelocityUpdate"));
        assert!(calls.iter().any(|x| x == "fn:unionParticleLevelset"));
        assert!(calls.iter().any(|x| x == "fn:solvePressure"));
    }
}
