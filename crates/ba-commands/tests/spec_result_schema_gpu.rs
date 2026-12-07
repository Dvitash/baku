//! GPU half of the pool.prewarm result-schema contract (the GPU-free refusal is
//! checked in `spec_result_schema_effects.rs`): a real warm-up, the already-warm
//! answer and a forced re-warm must each validate against the published
//! `result_schema`. Frames are tiny (Workbench, 160x90). render.frame's preview presets (GPU
//! only) are validated here too, in every preset, with and without inline_thumbnail.
//!
//! Run with the GPU free (through the shared GPU slot wrapper):
//! cargo test -p ba-commands --test spec_result_schema_gpu -- --ignored

use ba_commands::handlers::pool::set_gpu_enabled;
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

#[test]
#[ignore = "needs GPU"]
fn gpu_prewarm_results_match_their_result_schema() {
    let eng = BlenderEngine::init_default(true).expect("ba_init(gpu) failed");
    set_gpu_enabled(true);
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-result-schema-drift-gpu");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        ..BaConfig::default()
    };
    let mut checked = |cmd: &str, params: Value| -> Value {
        let result = handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"));
        if matches!(cmd, "pool.prewarm" | "render.frame") {
            let schema = &specs.get(cmd).unwrap().result_schema;
            let errors = ba_spec::validator::validate_params(&result, schema);
            assert!(
                errors.is_empty(),
                "{cmd} {params} does not match its result_schema: {}\nresult: {result}",
                errors.join("; ")
            );
        }
        result
    };

    checked("session.reset", json!({"width": 160, "height": 90}));
    // No camera yet: refused with a reason instead of an error.
    let no_camera = checked("pool.prewarm", json!({"frames": 1}));
    assert_eq!(no_camera["prewarmed"], false, "{no_camera}");
    assert_eq!(no_camera["reason"], "no_active_camera");

    checked(
        "python.exec",
        json!({"code": "import bpy\nbpy.ops.mesh.primitive_cube_add()\nbpy.ops.object.camera_add(location=(0, -6, 2), rotation=(1.3, 0, 0))\nbpy.context.scene.camera = bpy.context.active_object\nresult = True"}),
    );
    let warmed = checked("pool.prewarm", json!({"frames": 1}));
    assert_eq!(warmed["prewarmed"], true, "{warmed}");
    assert_eq!(warmed["frames"], 1);

    let again = checked("pool.prewarm", json!({"frames": 1}));
    assert_eq!(again["skipped"], true, "{again}");
    assert_eq!(again["reason"], "already_warm");

    let forced = checked("pool.prewarm", json!({"frames": 1, "force": true}));
    assert_eq!(forced["prewarmed"], true, "{forced}");
    assert!(forced.get("skipped").is_none(), "{forced}");

    let out = std::env::temp_dir().join(format!("ba_preview_schema_{}.png", std::process::id()));
    for mode in ["workbench", "eevee_fast", "eevee_full"] {
        for thumbnail in [false, true] {
            let preview = checked(
                "render.frame",
                json!({"preset": mode, "width": 64, "height": 36, "inline_thumbnail": thumbnail, "path": out}),
            );
            assert_eq!(
                preview["inline_thumbnail"].is_object(),
                thumbnail,
                "{preview}"
            );
        }
    }
    let _ = std::fs::remove_file(&out);
}
