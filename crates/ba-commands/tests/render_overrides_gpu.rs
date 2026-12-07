//! render.frame's camera param with a preview preset renders through that camera for one call and restores
//! scene.camera; the CPU-only cases (render.frame, markers) live in render_overrides.rs.
//!
//! GPU-backed, so #[ignore]d like the RS-11 suite. Run with:
//!
//! cargo test -p ba-commands --test render_overrides_gpu -- --ignored --test-threads=1

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::json;

/// Three emissive planes far apart (red, green, blue), a camera above each, black world.
const SCENE: &str = r#"
import bpy
sc = bpy.context.scene
for o in list(bpy.data.objects):
    bpy.data.objects.remove(o, do_unlink=True)
sc.world = sc.world or bpy.data.worlds.new("World")
sc.world.use_nodes = True
sc.world.node_tree.nodes["Background"].inputs["Strength"].default_value = 0.0
for name, x, color in [("R", 0, (1, 0, 0, 1)), ("G", 100, (0, 1, 0, 1)), ("B", 200, (0, 0, 1, 1))]:
    me = bpy.data.meshes.new(name)
    me.from_pydata([(-6, -6, 0), (6, -6, 0), (6, 6, 0), (-6, 6, 0)], [], [(0, 1, 2, 3)])
    ob = bpy.data.objects.new(name, me)
    sc.collection.objects.link(ob)
    ob.location.x = x
    mat = bpy.data.materials.new(name)
    nt = mat.node_tree
    nt.nodes.clear()
    em = nt.nodes.new("ShaderNodeEmission")
    em.inputs["Color"].default_value = color
    out = nt.nodes.new("ShaderNodeOutputMaterial")
    nt.links.new(em.outputs[0], out.inputs[0])
    me.materials.append(mat)
    cam = bpy.data.objects.new("Cam" + name, bpy.data.cameras.new("Cam" + name))
    sc.collection.objects.link(cam)
    cam.location = (x, 0, 10)
sc.camera = bpy.data.objects["CamR"]
"#;

/// Dominant channel (0 = red, 1 = green, 2 = blue) at the image centre.
fn centre_colour(path: &str) -> usize {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("open {path}: {e}"))
        .to_rgb8();
    let px = img.get_pixel(img.width() / 2, img.height() / 2).0;
    (0..3).max_by_key(|c| px[*c]).unwrap()
}

#[test]
#[ignore = "needs GPU"]
fn preview_camera_override_is_per_call() {
    let eng = BlenderEngine::init_default(true).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-r2-preview-camera");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        ..BaConfig::default()
    };
    let out = std::env::temp_dir()
        .join(format!("ba_r2_preview_camera_{}.png", std::process::id()))
        .to_string_lossy()
        .into_owned();
    let mut ok = |cmd: &str, params: serde_json::Value| {
        let res = handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"));
        let errors = ba_spec::validate_params(&res, &specs.get(cmd).unwrap().result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} result vs schema: {errors:?}\n{res}"
        );
        res
    };

    ok("session.reset", json!({}));
    let setup = eng.python_exec(SCENE).expect("scene setup");
    assert!(!setup.contains("Traceback"), "scene setup failed: {setup}");
    let preview = ok(
        "render.frame",
        json!({"preset": "eevee_fast", "path": out, "camera": "CamB", "width": 32, "height": 18}),
    );
    assert_eq!(
        (&preview["camera"], &preview["camera_source"]),
        (&json!("CamB"), &json!("override"))
    );
    assert_eq!(centre_colour(&out), 2, "rendered through CamB");
    assert_eq!(
        ok("rna.get", json!({"path": "scene.camera"}))["value"],
        "CamR"
    );
    let preview = ok(
        "render.frame",
        json!({"preset": "eevee_fast", "path": out, "width": 32, "height": 18}),
    );
    assert_eq!(
        (&preview["camera"], &preview["camera_source"]),
        (&json!("CamR"), &json!("scene"))
    );
    assert_eq!(centre_colour(&out), 0, "back to the scene camera");
    let _ = std::fs::remove_file(&out);
}
