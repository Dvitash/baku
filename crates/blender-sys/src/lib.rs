//! Safe + raw FFI bindings to `libblender_agent.so` (Blender 5.3.0 in-process C ABI shim).
//!
//! All calls must occur on Blender's main thread (the thread that called `ba_init`).

#![allow(non_camel_case_types)]

use libc::{c_char, c_double, c_float, c_int, c_void};
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};

pub const BA_OK: i32 = 0;
pub const BA_ERR_NOT_INIT: i32 = 1;
pub const BA_ERR_INVALID_ARG: i32 = 2;
pub const BA_ERR_NOT_FOUND: i32 = 3;
pub const BA_ERR_INVALID_STATE: i32 = 4;
pub const BA_ERR_BLENDER: i32 = 5;
pub const BA_ERR_DRIVER_UNSAFE: i32 = 6;
pub const BA_ERR_IO: i32 = 7;
pub const BA_ERR_INTERNAL: i32 = 8;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BaRenderOpts {
    pub filepath: *const c_char,
    pub engine: *const c_char,
    pub frame: i32,
    pub use_frame: i32,
    pub width: i32,
    pub height: i32,
    pub percentage: i32,
    pub samples: i32,
    pub simplify_subdiv: i32,
    pub png_compression: i32,
    pub write_still: i32,
}

impl Default for BaRenderOpts {
    fn default() -> Self {
        Self {
            filepath: std::ptr::null(),
            engine: std::ptr::null(),
            frame: 1,
            use_frame: 0,
            width: 0,
            height: 0,
            percentage: 0,
            samples: 0,
            simplify_subdiv: -1,
            png_compression: -1,
            write_still: 1,
        }
    }
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct BaRenderResult {
    pub frame: i32,
    pub width: i32,
    pub height: i32,
    pub render_ms: c_double,
    pub bytes: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BaAnimOpts {
    pub filepath_pattern: *const c_char,
    pub engine: *const c_char,
    pub frame_start: i32,
    pub frame_end: i32,
    pub frame_step: i32,
    pub width: i32,
    pub height: i32,
    pub percentage: i32,
    pub samples: i32,
    pub simplify_subdiv: i32,
    pub png_compression: i32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct BaAnimResult {
    pub frame_start: i32,
    pub frame_end: i32,
    pub frame_step: i32,
    pub frames_rendered: i32,
    pub total_ms: c_double,
}

pub type BaProgressCb = Option<
    unsafe extern "C" fn(
        frame: i32,
        frames_done: i32,
        total_frames: i32,
        progress: c_float,
        user_data: *mut c_void,
    ),
>;

unsafe extern "C" {
    pub fn ba_init(program_path: *const c_char, init_gpu: i32) -> c_int;
    pub fn ba_shutdown();
    pub fn ba_version() -> *const c_char;
    pub fn ba_last_error() -> *const c_char;
    pub fn ba_free_string(s: *mut c_char);
    pub fn ba_free_bytes(buf: *mut u8);
    pub fn ba_gpu_info_json(out_json: *mut *mut c_char) -> c_int;

    pub fn ba_file_reset(width: i32, height: i32, samples: i32, fps: i32) -> c_int;
    pub fn ba_file_open(
        filepath: *const c_char,
        allow_scripts: i32,
        out_object_count: *mut i32,
    ) -> c_int;
    pub fn ba_file_save(
        filepath: *const c_char,
        copy: i32,
        compress: i32,
        out_bytes: *mut u64,
    ) -> c_int;

    pub fn ba_custom_prop_get_f64(
        obj_name: *const c_char,
        prop_name: *const c_char,
        out_value: *mut c_double,
    ) -> c_int;
    pub fn ba_custom_prop_set_f64(
        obj_name: *const c_char,
        prop_name: *const c_char,
        value: c_double,
    ) -> c_int;

    pub fn ba_object_create(
        type_name: *const c_char,
        name: *const c_char,
        out_name: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_object_delete(name: *const c_char, purge_orphans: i32) -> c_int;
    pub fn ba_object_transform(
        name: *const c_char,
        loc3: *const c_float,
        rot3: *const c_float,
        scale3: *const c_float,
        delta: i32,
    ) -> c_int;
    pub fn ba_object_set_parent(child_name: *const c_char, parent_name: *const c_char) -> c_int;
    pub fn ba_mesh_upload(
        obj_name: *const c_char,
        verts_xyz: *const c_float,
        num_verts: u32,
        face_verts: *const i32,
        num_face_verts: u32,
        face_sizes: *const i32,
        num_faces: u32,
        smooth: i32,
    ) -> c_int;

    pub fn ba_rna_get_json(path: *const c_char, out_json: *mut *mut c_char) -> c_int;
    pub fn ba_rna_set_f64(path: *const c_char, value: c_double) -> c_int;
    pub fn ba_rna_set_i32(path: *const c_char, value: i32) -> c_int;
    pub fn ba_rna_set_bool(path: *const c_char, value: i32) -> c_int;
    pub fn ba_rna_set_str(path: *const c_char, value: *const c_char) -> c_int;
    pub fn ba_rna_set_f32_array(path: *const c_char, values: *const c_float, len: u32) -> c_int;

    pub fn ba_scene_set_frame(frame: i32) -> c_int;
    pub fn ba_depsgraph_update() -> c_int;
    pub fn ba_scene_inspect_json(out_json: *mut *mut c_char) -> c_int;
    pub fn ba_scene_state_digest_json(out_json: *mut *mut c_char) -> c_int;

    pub fn ba_render_frame(opts: *const BaRenderOpts, out_res: *mut BaRenderResult) -> c_int;
    pub fn ba_render_anim(
        opts: *const BaAnimOpts,
        cb: BaProgressCb,
        user_data: *mut c_void,
        out_res: *mut BaAnimResult,
    ) -> c_int;
    pub fn ba_render_cancel();

    pub fn ba_cycles_set_device(device_type: *const c_char, out_json: *mut *mut c_char) -> c_int;
    pub fn ba_cycles_get_device(out_json: *mut *mut c_char) -> c_int;
    pub fn ba_op_poll(op_idname: *const c_char, out_can_run: *mut i32) -> c_int;
    pub fn ba_python_exec(code: *const c_char, out_json: *mut *mut c_char) -> c_int;
    pub fn ba_python_run_file(filepath: *const c_char, out_json: *mut *mut c_char) -> c_int;

    pub fn ba_custom_props_op_json(
        op: *const c_char,
        obj_name: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_rna_prop_info_json(path: *const c_char, out_json: *mut *mut c_char) -> c_int;
    pub fn ba_rna_set_any_json(
        path: *const c_char,
        value_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_object_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_mesh_build_json(
        obj_name: *const c_char,
        data_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_mesh_set_smooth(obj_name: *const c_char, smooth: i32) -> c_int;
    pub fn ba_bmesh_ops_json(
        obj_name: *const c_char,
        ops_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_modifier_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_constraint_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_rig_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_vertex_group_assign(
        obj_name: *const c_char,
        group: *const c_char,
        indices: *const i32,
        num_indices: u32,
        weights: *const c_float,
        num_weights: u32,
        mode: i32,
        out_assigned: *mut i32,
    ) -> c_int;
    pub fn ba_vertex_group_weights(
        obj_name: *const c_char,
        group: *const c_char,
        out_weights: *mut c_float,
        num_verts: u32,
    ) -> c_int;
    pub fn ba_datablock_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_node_tree_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_driver_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_anim_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_inspect_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_oracle_introspect_json(
        request_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_render_frames(
        opts: *const BaAnimOpts,
        frames: *const i32,
        frames_len: u32,
        cb: BaProgressCb,
        user_data: *mut c_void,
        out_res: *mut BaAnimResult,
    ) -> c_int;
    pub fn ba_render_result_pixels(
        opts: *const BaRenderOpts,
        out_rgba: *mut *mut u8,
        out_len: *mut u32,
        out_res: *mut BaRenderResult,
    ) -> c_int;
    pub fn ba_op_call_json(
        op_idname: *const c_char,
        args_json: *const c_char,
        override_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_bake_op_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
    pub fn ba_asset_io_json(
        op: *const c_char,
        payload_json: *const c_char,
        out_json: *mut *mut c_char,
    ) -> c_int;
}

#[derive(Debug, Clone)]
pub struct ShimError {
    pub code: i32,
    pub message: String,
}

impl std::fmt::Display for ShimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[ba_status={}] {}", self.code, self.message)
    }
}

impl std::error::Error for ShimError {}

pub type Result<T> = std::result::Result<T, ShimError>;

/// File name of the in-process Blender library on this platform
/// (`libblender_agent.so`, `libblender_agent.dylib` or `blender_agent.dll`).
pub fn lib_file_name() -> String {
    format!(
        "{}blender_agent{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

/// Where the library is looked for: `$BLENDER_AGENT_LIB_DIR`, then the directory the build
/// linked against (also from `BLENDER_AGENT_LIB_DIR` or `~/opt/blender-agent-lib` at build time).
pub fn default_lib_path() -> PathBuf {
    if let Ok(dir) = std::env::var("BLENDER_AGENT_LIB_DIR") {
        return PathBuf::from(dir).join(lib_file_name());
    }
    PathBuf::from(env!("BA_LINKED_LIB_DIR")).join(lib_file_name())
}

fn cstr(s: &str) -> Result<CString> {
    CString::new(s).map_err(|e| ShimError {
        code: BA_ERR_INVALID_ARG,
        message: e.to_string(),
    })
}

fn last_error_msg() -> String {
    unsafe {
        let p = ba_last_error();
        if p.is_null() {
            "unknown error".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

fn check(rc: i32) -> Result<()> {
    if rc == BA_OK {
        Ok(())
    } else {
        Err(ShimError {
            code: rc,
            message: last_error_msg(),
        })
    }
}

unsafe fn take_owned_string(ptr: *mut c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
    unsafe { ba_free_string(ptr) };
    s
}

/// Whether `ba_init` was asked to bring up the GPU backend (Vulkan/Cycles GPU devices).
static GPU_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Where this process is in Blender's one life: `ba_init` is not reentrant, and Blender
/// cannot be brought up again after `ba_shutdown`.
#[derive(Clone, Copy, PartialEq)]
enum EngineLife {
    Fresh,
    Live,
    ShutDown,
}

static ENGINE_LIFE: std::sync::Mutex<EngineLife> = std::sync::Mutex::new(EngineLife::Fresh);

fn engine_life() -> std::sync::MutexGuard<'static, EngineLife> {
    ENGINE_LIFE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Safe RAII handle to the in-process Blender engine: one per process, used and dropped on
/// the thread that created it (neither `Send` nor `Sync`).
pub struct BlenderEngine {
    _thread_bound: std::marker::PhantomData<*const ()>,
}

impl BlenderEngine {
    /// Bring Blender up on this thread. Concurrent calls are serialised; a second engine while
    /// one is live, or any engine after one was dropped, is refused with BA_ERR_INVALID_STATE.
    pub fn init(program_path: impl AsRef<Path>, init_gpu: bool) -> Result<Self> {
        let mut life = engine_life();
        let refused = |message: &str| ShimError {
            code: BA_ERR_INVALID_STATE,
            message: message.to_string(),
        };
        match *life {
            EngineLife::Live => {
                return Err(refused(
                    "a BlenderEngine is already live in this process; Blender runs once per process, so share that engine (blender_sys::shared_engine in tests)",
                ));
            }
            EngineLife::ShutDown => {
                return Err(refused(
                    "this process already shut Blender down; it cannot be initialised again in the same process",
                ));
            }
            EngineLife::Fresh => {}
        }
        let c_prog = cstr(&program_path.as_ref().to_string_lossy())?;
        check(unsafe { ba_init(c_prog.as_ptr(), if init_gpu { 1 } else { 0 }) })?;
        *life = EngineLife::Live;
        GPU_ENABLED.store(init_gpu, std::sync::atomic::Ordering::Relaxed);
        Ok(Self {
            _thread_bound: std::marker::PhantomData,
        })
    }

    /// Whether this process was initialised with the GPU (`init(.., true)`).
    ///
    /// A GPU-free process (`false`, the daemon default) must never open a GPU device:
    /// the shim would otherwise bring Vulkan/CUDA up lazily on the first EEVEE/Workbench
    /// render or GPU Cycles device query and hold VRAM until exit.
    pub fn gpu_enabled(&self) -> bool {
        GPU_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn init_default(init_gpu: bool) -> Result<Self> {
        Self::init(default_lib_path(), init_gpu)
    }

    pub fn version(&self) -> String {
        unsafe { CStr::from_ptr(ba_version()).to_string_lossy().into_owned() }
    }

    pub fn gpu_info_json(&self) -> Result<String> {
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_gpu_info_json(&mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn file_reset(&self, width: i32, height: i32, samples: i32, fps: i32) -> Result<()> {
        check(unsafe { ba_file_reset(width, height, samples, fps) })
    }

    pub fn file_open(&self, path: impl AsRef<Path>, allow_scripts: bool) -> Result<i32> {
        let c_path = cstr(&path.as_ref().to_string_lossy())?;
        let mut count: i32 = 0;
        check(unsafe {
            ba_file_open(
                c_path.as_ptr(),
                if allow_scripts { 1 } else { 0 },
                &mut count,
            )
        })?;
        Ok(count)
    }

    pub fn file_save(&self, path: impl AsRef<Path>, copy: bool, compress: bool) -> Result<u64> {
        let c_path = cstr(&path.as_ref().to_string_lossy())?;
        let mut bytes: u64 = 0;
        check(unsafe {
            ba_file_save(
                c_path.as_ptr(),
                if copy { 1 } else { 0 },
                if compress { 1 } else { 0 },
                &mut bytes,
            )
        })?;
        Ok(bytes)
    }

    pub fn custom_prop_get_f64(&self, obj: &str, prop: &str) -> Result<f64> {
        let c_obj = cstr(obj)?;
        let c_prop = cstr(prop)?;
        let mut val: f64 = 0.0;
        check(unsafe { ba_custom_prop_get_f64(c_obj.as_ptr(), c_prop.as_ptr(), &mut val) })?;
        Ok(val)
    }

    pub fn custom_prop_set_f64(&self, obj: &str, prop: &str, value: f64) -> Result<()> {
        let c_obj = cstr(obj)?;
        let c_prop = cstr(prop)?;
        check(unsafe { ba_custom_prop_set_f64(c_obj.as_ptr(), c_prop.as_ptr(), value) })
    }

    pub fn object_create(&self, type_name: &str, name: &str) -> Result<String> {
        let c_ty = cstr(type_name)?;
        let c_name = cstr(name)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_object_create(c_ty.as_ptr(), c_name.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn object_delete(&self, name: &str, purge_orphans: bool) -> Result<()> {
        let c_name = cstr(name)?;
        check(unsafe { ba_object_delete(c_name.as_ptr(), if purge_orphans { 1 } else { 0 }) })
    }

    pub fn object_transform(
        &self,
        name: &str,
        loc: Option<[f32; 3]>,
        rot: Option<[f32; 3]>,
        scale: Option<[f32; 3]>,
        delta: bool,
    ) -> Result<()> {
        let c_name = cstr(name)?;
        let p_loc = loc.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
        let p_rot = rot.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
        let p_scale = scale.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
        check(unsafe {
            ba_object_transform(
                c_name.as_ptr(),
                p_loc,
                p_rot,
                p_scale,
                if delta { 1 } else { 0 },
            )
        })
    }

    pub fn object_set_parent(&self, child: &str, parent: Option<&str>) -> Result<()> {
        let c_child = cstr(child)?;
        let c_parent = match parent {
            Some(p) => Some(cstr(p)?),
            None => None,
        };
        check(unsafe {
            ba_object_set_parent(
                c_child.as_ptr(),
                c_parent.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            )
        })
    }

    pub fn mesh_upload(
        &self,
        obj_name: &str,
        verts_xyz: &[f32],
        face_verts: &[i32],
        face_sizes: &[i32],
        smooth: bool,
    ) -> Result<()> {
        if !verts_xyz.len().is_multiple_of(3) {
            return Err(ShimError {
                code: BA_ERR_INVALID_ARG,
                message: "verts_xyz length must be a multiple of 3".to_string(),
            });
        }
        let c_name = cstr(obj_name)?;
        check(unsafe {
            ba_mesh_upload(
                c_name.as_ptr(),
                verts_xyz.as_ptr(),
                (verts_xyz.len() / 3) as u32,
                face_verts.as_ptr(),
                face_verts.len() as u32,
                face_sizes.as_ptr(),
                face_sizes.len() as u32,
                if smooth { 1 } else { 0 },
            )
        })
    }

    pub fn rna_get_json(&self, path: &str) -> Result<String> {
        let c_path = cstr(path)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_rna_get_json(c_path.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn rna_set_f64(&self, path: &str, value: f64) -> Result<()> {
        let c_path = cstr(path)?;
        check(unsafe { ba_rna_set_f64(c_path.as_ptr(), value) })
    }

    pub fn rna_set_i32(&self, path: &str, value: i32) -> Result<()> {
        let c_path = cstr(path)?;
        check(unsafe { ba_rna_set_i32(c_path.as_ptr(), value) })
    }

    pub fn rna_set_bool(&self, path: &str, value: bool) -> Result<()> {
        let c_path = cstr(path)?;
        check(unsafe { ba_rna_set_bool(c_path.as_ptr(), if value { 1 } else { 0 }) })
    }

    pub fn rna_set_str(&self, path: &str, value: &str) -> Result<()> {
        let c_path = cstr(path)?;
        let c_val = cstr(value)?;
        check(unsafe { ba_rna_set_str(c_path.as_ptr(), c_val.as_ptr()) })
    }

    pub fn rna_set_f32_array(&self, path: &str, values: &[f32]) -> Result<()> {
        let c_path = cstr(path)?;
        check(unsafe {
            ba_rna_set_f32_array(c_path.as_ptr(), values.as_ptr(), values.len() as u32)
        })
    }

    pub fn scene_set_frame(&self, frame: i32) -> Result<()> {
        check(unsafe { ba_scene_set_frame(frame) })
    }

    pub fn depsgraph_update(&self) -> Result<()> {
        check(unsafe { ba_depsgraph_update() })
    }

    pub fn scene_inspect_json(&self) -> Result<String> {
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_scene_inspect_json(&mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn scene_state_digest_json(&self) -> Result<String> {
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_scene_state_digest_json(&mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_frame(
        &self,
        filepath: &str,
        engine: Option<&str>,
        frame: Option<i32>,
        width: i32,
        height: i32,
        samples: i32,
        simplify_subdiv: i32,
    ) -> Result<BaRenderResult> {
        let c_fp = cstr(filepath)?;
        let c_eng = match engine {
            Some(e) => Some(cstr(e)?),
            None => None,
        };
        let opts = BaRenderOpts {
            filepath: c_fp.as_ptr(),
            engine: c_eng.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            frame: frame.unwrap_or(1),
            use_frame: if frame.is_some() { 1 } else { 0 },
            width,
            height,
            percentage: 100,
            samples,
            simplify_subdiv,
            png_compression: 15,
            write_still: 1,
        };
        let mut res = BaRenderResult::default();
        check(unsafe { ba_render_frame(&opts, &mut res) })?;
        Ok(res)
    }

    /// # Safety
    /// `user_data` must remain valid for the duration of the render if `cb` is `Some`.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn render_anim(
        &self,
        filepath_pattern: &str,
        engine: Option<&str>,
        frame_start: i32,
        frame_end: i32,
        frame_step: i32,
        width: i32,
        height: i32,
        samples: i32,
        simplify_subdiv: i32,
        cb: BaProgressCb,
        user_data: *mut c_void,
    ) -> Result<BaAnimResult> {
        let c_fp = cstr(filepath_pattern)?;
        let c_eng = match engine {
            Some(e) => Some(cstr(e)?),
            None => None,
        };
        let opts = BaAnimOpts {
            filepath_pattern: c_fp.as_ptr(),
            engine: c_eng.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            frame_start,
            frame_end,
            frame_step,
            width,
            height,
            percentage: 100,
            samples,
            simplify_subdiv,
            png_compression: 15,
        };
        let mut res = BaAnimResult::default();
        check(unsafe { ba_render_anim(&opts, cb, user_data, &mut res) })?;
        Ok(res)
    }

    pub fn render_cancel() {
        unsafe { ba_render_cancel() };
    }

    pub fn cycles_set_device(&self, device_type: &str) -> Result<String> {
        let c_dev = cstr(device_type)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_cycles_set_device(c_dev.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    /// The Cycles device chosen in this process as JSON: `override` (set by
    /// [`Self::cycles_set_device`], "" when none) and the add-on preference
    /// `compute_device_type` ("NONE" = CPU).
    pub fn cycles_get_device(&self) -> Result<String> {
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_cycles_get_device(&mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn op_poll(&self, op_idname: &str) -> Result<bool> {
        let c_op = cstr(op_idname)?;
        let mut can_run: i32 = 0;
        check(unsafe { ba_op_poll(c_op.as_ptr(), &mut can_run) })?;
        Ok(can_run != 0)
    }

    pub fn python_exec(&self, code: &str) -> Result<String> {
        let c_code = cstr(code)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_python_exec(c_code.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn python_run_file(&self, path: impl AsRef<Path>) -> Result<String> {
        let c_path = cstr(&path.as_ref().to_string_lossy())?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_python_run_file(c_path.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn custom_props_op_json(&self, op: &str, obj: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_obj = cstr(obj)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe {
            ba_custom_props_op_json(c_op.as_ptr(), c_obj.as_ptr(), c_p.as_ptr(), &mut out)
        })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn rna_prop_info_json(&self, path: &str) -> Result<String> {
        let c_path = cstr(path)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_rna_prop_info_json(c_path.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn rna_set_any_json(&self, path: &str, value_json: &str) -> Result<String> {
        let c_path = cstr(path)?;
        let c_val = cstr(value_json)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_rna_set_any_json(c_path.as_ptr(), c_val.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn object_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_object_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn mesh_build_json(&self, obj: &str, data_json: &str) -> Result<String> {
        let c_obj = cstr(obj)?;
        let c_d = cstr(data_json)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_mesh_build_json(c_obj.as_ptr(), c_d.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn mesh_set_smooth(&self, obj: &str, smooth: bool) -> Result<()> {
        let c_obj = cstr(obj)?;
        check(unsafe { ba_mesh_set_smooth(c_obj.as_ptr(), if smooth { 1 } else { 0 }) })
    }

    pub fn bmesh_ops_json(&self, obj: &str, ops_json: &str) -> Result<String> {
        let c_obj = cstr(obj)?;
        let c_ops = cstr(ops_json)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_bmesh_ops_json(c_obj.as_ptr(), c_ops.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn modifier_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_modifier_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn constraint_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_constraint_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    /// Rig ops: armature_create, bones (one edit pass), bones_inspect, vgroup_list/remove/clear.
    pub fn rig_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_rig_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    /// Assign weights to a vertex group (created when missing); returns how many vertices hold
    /// the group afterwards among those given. Empty `indices`: one weight per vertex, 0
    /// unassigns. `mode`: 0 replace, 1 add, 2 subtract.
    pub fn vertex_group_assign(
        &self,
        object: &str,
        group: &str,
        indices: &[i32],
        weights: &[f32],
        mode: i32,
    ) -> Result<i32> {
        let c_obj = cstr(object)?;
        let c_group = cstr(group)?;
        let mut assigned = 0;
        check(unsafe {
            ba_vertex_group_assign(
                c_obj.as_ptr(),
                c_group.as_ptr(),
                indices.as_ptr(),
                indices.len() as u32,
                weights.as_ptr(),
                weights.len() as u32,
                mode,
                &mut assigned,
            )
        })?;
        Ok(assigned)
    }

    /// One weight per vertex of a vertex group, 0 where unassigned.
    pub fn vertex_group_weights(
        &self,
        object: &str,
        group: &str,
        vertices: usize,
    ) -> Result<Vec<f32>> {
        let c_obj = cstr(object)?;
        let c_group = cstr(group)?;
        let mut out = vec![0.0f32; vertices];
        check(unsafe {
            ba_vertex_group_weights(
                c_obj.as_ptr(),
                c_group.as_ptr(),
                out.as_mut_ptr(),
                vertices as u32,
            )
        })?;
        Ok(out)
    }

    pub fn datablock_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_datablock_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn node_tree_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_node_tree_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn driver_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_driver_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn anim_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_anim_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn inspect_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_inspect_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn oracle_introspect_json(&self, request: &str) -> Result<String> {
        let c_req = cstr(request)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_oracle_introspect_json(c_req.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    /// # Safety
    /// `user_data` must remain valid for the duration of the render if `cb` is `Some`.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn render_frames(
        &self,
        filepath_pattern: &str,
        engine: Option<&str>,
        frames: &[i32],
        width: i32,
        height: i32,
        samples: i32,
        simplify_subdiv: i32,
        cb: BaProgressCb,
        user_data: *mut c_void,
    ) -> Result<BaAnimResult> {
        let c_fp = cstr(filepath_pattern)?;
        let c_eng = match engine {
            Some(e) => Some(cstr(e)?),
            None => None,
        };
        let opts = BaAnimOpts {
            filepath_pattern: c_fp.as_ptr(),
            engine: c_eng.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            frame_start: *frames.first().unwrap_or(&1),
            frame_end: *frames.last().unwrap_or(&1),
            frame_step: 1,
            width,
            height,
            percentage: 100,
            samples,
            simplify_subdiv,
            png_compression: 15,
        };
        let mut res = BaAnimResult::default();
        check(unsafe {
            ba_render_frames(
                &opts,
                frames.as_ptr(),
                frames.len() as u32,
                cb,
                user_data,
                &mut res,
            )
        })?;
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_result_pixels(
        &self,
        engine: Option<&str>,
        frame: Option<i32>,
        width: i32,
        height: i32,
        samples: i32,
        simplify_subdiv: i32,
    ) -> Result<(Vec<u8>, BaRenderResult)> {
        let c_eng = match engine {
            Some(e) => Some(cstr(e)?),
            None => None,
        };
        let opts = BaRenderOpts {
            filepath: std::ptr::null(),
            engine: c_eng.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            frame: frame.unwrap_or(1),
            use_frame: if frame.is_some() { 1 } else { 0 },
            width,
            height,
            percentage: 100,
            samples,
            simplify_subdiv,
            png_compression: 0,
            write_still: 0,
        };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: u32 = 0;
        let mut res = BaRenderResult::default();
        check(unsafe { ba_render_result_pixels(&opts, &mut ptr, &mut len, &mut res) })?;
        let data = if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            let vec = slice.to_vec();
            unsafe { ba_free_bytes(ptr) };
            vec
        };
        Ok((data, res))
    }

    pub fn op_call_json(
        &self,
        op: &str,
        args: &str,
        override_json: Option<&str>,
    ) -> Result<String> {
        let c_op = cstr(op)?;
        let c_args = cstr(args)?;
        let c_ov = match override_json {
            Some(s) => Some(cstr(s)?),
            None => None,
        };
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe {
            ba_op_call_json(
                c_op.as_ptr(),
                c_args.as_ptr(),
                c_ov.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                &mut out,
            )
        })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn bake_op_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_bake_op_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }

    pub fn asset_io_json(&self, op: &str, payload: &str) -> Result<String> {
        let c_op = cstr(op)?;
        let c_p = cstr(payload)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        check(unsafe { ba_asset_io_json(c_op.as_ptr(), c_p.as_ptr(), &mut out) })?;
        Ok(unsafe { take_owned_string(out) })
    }
}

impl Drop for BlenderEngine {
    fn drop(&mut self) {
        let mut life = engine_life();
        unsafe { ba_shutdown() };
        *life = EngineLife::ShutDown;
    }
}

/// Run `f` with this process's shared engine, for test binaries whose tests run in parallel:
/// one engine, created by the first call and kept by one thread for the rest of the process,
/// so Blender keeps the thread it was initialised on and calls run one at a time. A panic in
/// `f` resumes on the caller. Every call must ask for the same `init_gpu`. The engine shuts
/// down on its thread when the process exits.
pub fn shared_engine<R, F>(init_gpu: bool, f: F) -> R
where
    R: Send + 'static,
    F: FnOnce(&BlenderEngine) -> R + Send + 'static,
{
    use std::sync::OnceLock;
    use std::sync::mpsc::{self, Sender};
    use std::time::Duration;
    enum Msg {
        Run(Box<dyn FnOnce(&BlenderEngine) + Send>),
        Exit(Sender<()>),
    }
    type Shared = std::result::Result<(Sender<Msg>, bool), String>;
    static SHARED: OnceLock<Shared> = OnceLock::new();

    extern "C" fn shut_down_at_exit() {
        if let Some(Ok((tasks, _))) = SHARED.get() {
            let (done, exited) = mpsc::channel();
            if tasks.send(Msg::Exit(done)).is_ok() {
                let _ = exited.recv_timeout(Duration::from_secs(30));
            }
        }
    }

    let shared = SHARED.get_or_init(|| {
        let (tasks, queue) = mpsc::channel::<Msg>();
        let (ready, started) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("blender".into())
            .spawn(move || match BlenderEngine::init_default(init_gpu) {
                Ok(engine) => {
                    let _ = ready.send(Ok(()));
                    for msg in queue {
                        match msg {
                            Msg::Run(task) => task(&engine),
                            Msg::Exit(done) => {
                                drop(engine);
                                let _ = done.send(());
                                // Never end this thread: its thread-local destructors would
                                // race the exiting process's static ones.
                                loop {
                                    std::thread::park();
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error.to_string()));
                }
            });
        match spawned.map_err(|e| e.to_string()).and_then(|_| {
            started
                .recv()
                .unwrap_or_else(|_| Err("the engine thread ended".into()))
        }) {
            Ok(()) => {
                // Registered after ba_init, so it runs before Blender's own exit handlers.
                unsafe { libc::atexit(shut_down_at_exit) };
                Ok((tasks, init_gpu))
            }
            Err(error) => Err(format!("shared engine: ba_init failed: {error}")),
        }
    });
    let (tasks, shared_gpu) = match shared {
        Ok(shared) => shared,
        Err(error) => panic!("{error}"),
    };
    assert_eq!(
        *shared_gpu, init_gpu,
        "the shared engine was initialised with init_gpu = {shared_gpu}; run tests that need the other setting in their own process (GPU tests with --ignored)"
    );
    let (reply, answer) = mpsc::channel();
    tasks
        .send(Msg::Run(Box::new(move |engine: &BlenderEngine| {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(engine)));
            let _ = reply.send(outcome);
        })))
        .expect("the shared engine thread is gone");
    match answer.recv().expect("the shared engine thread is gone") {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
