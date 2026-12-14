//! Native Rust registration of the Cycles render engine, all its RNA property groups,
//! device preferences, render passes, session lifecycle, and blend-file version migrations.
//!
//! Replaces `intern/cycles/blender/addon/{__init__,engine,properties,version_update}.py`
//! with zero embedded Python involvement.

mod engine;
pub(crate) mod ffi;
mod properties;
mod version_update;

use std::ffi::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Install the startup and exit hooks so Blender registers Cycles from Rust inside
/// `WM_init` (at the exact point stock loads `addons_core/cycles`) and tears Cycles
/// down during `ba_shutdown`.
///
/// Both hooks are C ABI entry points: a Rust panic must not unwind into Blender's C++, so each
/// runs inside `catch_unwind` and a panic is logged (and, on startup, leaves Cycles unregistered
/// rather than aborting the process).
pub(crate) fn install_hooks() {
    unsafe {
        ffi::ba_set_startup_hook(Some(on_startup));
        ffi::ba_set_exit_hook(Some(on_exit));
    }
}

/// Take the hooks back out: the init path calls this when `ba_init` failed after
/// `install_hooks`, so a process that did not come up holds no callback into this crate.
pub(crate) fn uninstall_hooks() {
    unsafe {
        ffi::ba_set_startup_hook(None);
        ffi::ba_set_exit_hook(None);
    }
}

fn hook_guard(what: &str, body: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(body)) {
        let detail = payload
            .downcast_ref::<&str>()
            .map(|text| (*text).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        eprintln!("ba: Cycles {what} panicked: {detail}");
    }
}

extern "C" fn on_startup() {
    hook_guard("startup", || {
        let mut cycles_dir = [0 as c_char; 4096];
        let mut user_dir = [0 as c_char; 4096];
        unsafe {
            ffi::ba_resource_paths(
                cycles_dir.as_mut_ptr(),
                cycles_dir.len() as i32,
                user_dir.as_mut_ptr(),
                user_dir.len() as i32,
            );
            ffi::ba_ccl_init(
                cycles_dir.as_ptr(),
                user_dir.as_ptr(),
                ffi::ba_is_background(),
            );
        }

        properties::register();
        /* The stock PropertyGroups Baku's operator ports store in the file (selection sets,
         * glTF material variants), so a saved file has the layout stock Blender reads. */
        crate::rna_reg::register();
        engine::register();
        version_update::register();
    });
}

extern "C" fn on_exit() {
    hook_guard("exit", || {
        engine::free_all_sessions();
        unsafe {
            ffi::ba_ccl_exit();
        }
    });
}
