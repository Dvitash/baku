//! render.frame's real results match its published result_schema: PNG (pixels re-encoded
//! here) and another format (written by Blender, thumbnail rendered separately), each with and
//! without inline_thumbnail. Cycles CPU, so it runs without a GPU. The preview presets
//! need a GPU; their results are checked in spec_result_schema_gpu.rs.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

const SCENE: &str = r#"
import bpy
sc = bpy.context.scene
bpy.ops.mesh.primitive_cube_add()
cam = bpy.data.objects.new("Cam", bpy.data.cameras.new("Cam"))
sc.collection.objects.link(cam)
cam.location = (4, -4, 3)
cam.rotation_euler = (1.1, 0, 0.785)
sc.camera = cam
"#;

#[test]
fn render_frame_results_match_their_result_schema() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-render-result-schemas");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let schema = specs.get("render.frame").unwrap().result_schema.clone();
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_render_result_schemas_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    ok("session.reset", json!({"width": 32, "height": 18}));
    let setup = eng.python_exec(SCENE).expect("scene setup");
    assert!(!setup.contains("Traceback"), "scene setup failed: {setup}");
    ok(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 1}),
    );
    for format in ["PNG", "JPEG"] {
        for thumbnail in [false, true] {
            let out = dir.join(format!("f_{thumbnail}.{}", format.to_lowercase()));
            let result = ok(
                "render.frame",
                json!({"file_format": format, "inline_thumbnail": thumbnail, "path": out}),
            );
            let errors = ba_spec::validate_params(&result, &schema);
            assert!(
                errors.is_empty(),
                "render.frame {format} thumbnail={thumbnail} does not match its schema: {errors:?}\n{result}"
            );
            assert_eq!(result["file_format"], format);
            assert!(result["elapsed_ms"].as_f64().is_some(), "{result}");
            assert_eq!(
                result["inline_thumbnail"].is_object(),
                thumbnail,
                "{result}"
            );
            assert_eq!(
                result["inline_thumbnail"]["width"].is_u64(),
                thumbnail,
                "{result}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
