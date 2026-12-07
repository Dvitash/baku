//! Per-shot contact sheets in their default preview mode (eevee_fast): tiles reused from the
//! session cache equal a fresh render, and editing one shot camera re-renders only its shot.
//!
//! GPU-backed, so #[ignore]d like the RS-11 suite. Run with:
//!
//! cargo test -p ba-commands --test contact_sheet_shots_gpu -- --ignored --test-threads=1

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;

/// Three lit, differently coloured cubes far apart and a camera looking at each.
const SCENE: &str = r#"
import bpy
sc = bpy.context.scene
for o in list(bpy.data.objects):
    bpy.data.objects.remove(o, do_unlink=True)
for name, x, color in [("R", 0, (0.8, 0.1, 0.1, 1)), ("G", 100, (0.1, 0.8, 0.1, 1)), ("B", 200, (0.1, 0.1, 0.8, 1))]:
    bpy.ops.mesh.primitive_cube_add(location=(x, 0, 0))
    ob = bpy.context.object
    ob.name = name
    mat = bpy.data.materials.new(name)
    mat.diffuse_color = color
    mat.node_tree.nodes["Principled BSDF"].inputs["Base Color"].default_value = color
    ob.data.materials.append(mat)
    cam = bpy.data.objects.new("Cam" + name, bpy.data.cameras.new("Cam" + name))
    sc.collection.objects.link(cam)
    cam.location = (x + 4, -4, 3)
    cam.rotation_euler = (1.1, 0, 0.785)
    light = bpy.data.objects.new("Sun" + name, bpy.data.lights.new("Sun" + name, "SUN"))
    sc.collection.objects.link(light)
sc.camera = bpy.data.objects["CamR"]
sc.frame_start, sc.frame_end = 1, 30
sc.view_settings.view_transform = 'Standard'
"#;

fn rgb(path: &Path) -> image::RgbImage {
    image::open(path).unwrap().to_rgb8()
}

#[test]
#[ignore = "needs GPU"]
fn shot_sheet_defaults_to_eevee_fast_and_reuses_tiles_exactly() {
    let eng = BlenderEngine::init_default(true).expect("ba_init(GPU) failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("contact-sheet-shots-gpu");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        ..BaConfig::default()
    };
    // This test checks the sheet's full report (preset, engine and the shot report are left out
    // of the compact one), like the GPU-free contact-sheet tests.
    let mut ok = |cmd: &str, mut params: Value| -> Value {
        if cmd == "render.contact_sheet" && params.get("detail").is_none() {
            params["detail"] = json!(true);
        }
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_shots_gpu_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    ok("session.reset", json!({"width": 320, "height": 180}));
    let setup = eng.python_exec(SCENE).expect("scene setup");
    assert!(!setup.contains("Traceback"), "{setup}");
    for (name, frame, cam) in [
        ("wide", 1, "CamR"),
        ("mid", 11, "CamG"),
        ("close", 21, "CamB"),
    ] {
        ok(
            "marker.add",
            json!({"name": name, "frame": frame, "camera": cam}),
        );
    }
    let sheet = |ok: &mut dyn FnMut(&str, Value) -> Value, name: &str, cache: bool| {
        let out = dir.join(format!("{name}.png"));
        let result = ok(
            "render.contact_sheet",
            json!({"shots": true, "cols": 3, "tile_width": 160, "tile_height": 90, "cache": cache, "path": out}),
        );
        (result, rgb(&out))
    };

    let (cold, cold_img) = sheet(&mut ok, "cold", true);
    assert_eq!(cold["preset"], "eevee_fast", "{cold}");
    assert_eq!(cold["engine"], "BLENDER_EEVEE", "{cold}");
    assert_eq!(cold["cache"]["tiles_rendered"], 3, "{cold}");
    let (warm, warm_img) = sheet(&mut ok, "warm", true);
    assert_eq!(warm["cache"]["tiles_reused"], 3, "{warm}");
    assert_eq!(warm_img.as_raw(), cold_img.as_raw());

    ok(
        "object.transform",
        json!({"name": "CamG", "location": [103, -4.5, 3]}),
    );
    let (one, one_img) = sheet(&mut ok, "one", true);
    assert_eq!(one["cache"]["tiles_rendered"], 1, "{one}");
    assert_eq!(one["shots"][1]["rendered_frames"], json!([16]), "{one}");
    let (_, fresh_img) = sheet(&mut ok, "fresh", false);
    assert_eq!(
        one_img.as_raw(),
        fresh_img.as_raw(),
        "reused tiles differ from a fresh render"
    );
    eprintln!(
        "SHOTS_GPU cold {} ms, cached {} ms, one shot changed {} ms",
        cold["elapsed_ms"], warm["elapsed_ms"], one["elapsed_ms"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
