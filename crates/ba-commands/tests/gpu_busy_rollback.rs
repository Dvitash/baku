//! A render inside script.run that cannot get the GPU fails the run, and the run's earlier edits
//! go with it: the error says the scene was rolled back, that the edits before the render were
//! discarded, and how to split edits from renders (background: true is refused inside a run).
//!
//! No GPU: the session renders on the CPU with config.gpu_slots_for_cpu_renders, and the test
//! holds the only slot of its own prefix itself, so the wait times out before any rendering.
//! Run with --test-threads=1.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::json;

#[test]
fn a_busy_gpu_rolls_back_the_run_and_says_so() {
    shared_engine(false, main_test);
}

fn main_test(eng: &BlenderEngine) {
    let dir = std::env::temp_dir().join(format!("ba-gpu-busy-rollback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let prefix = dir.join("slot");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-gpu-busy-rollback");
    let mut cfg = BaConfig {
        gpu_slots: 1,
        gpu_slots_for_cpu_renders: true,
        gpu_slot_prefix: Some(prefix.clone()),
        gpu_wait_timeout_ms: 200,
        gpu_min_free_mib: 0,
        ..BaConfig::default()
    };
    let mut call = |cmd: &str, params: serde_json::Value| {
        handlers.dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
    };
    call("session.reset", json!({})).expect("reset");
    let held = ba_supervisor::gpu_slot::try_acquire(&prefix, 1)
        .expect("slot file")
        .expect("the test holds the only slot");

    let png = dir.join("frame.png");
    let error = call(
        "script.run",
        json!({"code": format!(
            "D.objects.new('EditBeforeRender', null);\nawait ba.render.frame({{path: {:?}, engine: 'CYCLES'}});",
            png.to_string_lossy()
        )}),
    )
    .expect_err("the render cannot get the GPU");
    let details = error.details.clone().expect("details");
    assert_eq!(details["rolled_back"], true, "{error:?}");
    assert_eq!(
        details["first_error"]["details"]["reason"], "GPU_BUSY",
        "{error:?}"
    );
    let hint = error.fix_hint.clone().unwrap_or_default();
    assert!(hint.contains("discarded"), "{hint}");
    assert!(!hint.contains("resend with background"), "{hint}");
    drop(held);

    let after = call(
        "script.run",
        json!({"code": "return D.objects.get('EditBeforeRender') === null;", "full_result": true}),
    )
    .expect("probe");
    assert_eq!(
        after["result"], true,
        "the edit before the render was rolled back: {after}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
