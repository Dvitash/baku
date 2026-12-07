//! In a GPU process, a Cycles render with no compute device chosen yet applies the configured
//! default (config cycles_device, AUTO) instead of rendering on the CPU: the device is a
//! preference, not saved in the .blend, so a file that opens already on Cycles used to
//! render on the CPU. A device chosen through render.configure is kept. Also: the preview
//! modes still override the scene's Simplify per call (eevee_full turns it off).
//!
//! Run with the GPU free: cargo test -p ba-commands --test gpu_cycles_default_device -- --ignored

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;

const SCENE: &str = r#"
import bpy
sc = bpy.context.scene
for o in list(bpy.data.objects):
    bpy.data.objects.remove(o, do_unlink=True)
bpy.ops.mesh.primitive_cube_add(size=2)
bpy.context.active_object.modifiers.new("S", "SUBSURF").render_levels = 2
cam = bpy.data.objects.new("Cam", bpy.data.cameras.new("Cam"))
sc.collection.objects.link(cam)
cam.location = (4, -4, 3)
cam.rotation_euler = (1.1, 0, 0.785)
sc.camera = cam
light = bpy.data.objects.new("Key", bpy.data.lights.new("Key", "SUN"))
sc.collection.objects.link(light)
sc.render.engine = "CYCLES"
sc.cycles.device = "GPU"
sc.cycles.samples = 2
sc.render.resolution_x, sc.render.resolution_y = 64, 36
sc.render.use_simplify = True
sc.render.simplify_subdivision_render = 0
"#;

fn device(eng: &BlenderEngine) -> Value {
    serde_json::from_str(&eng.cycles_get_device().expect("cycles_get_device")).unwrap()
}

fn rgb(path: &Path) -> Vec<u8> {
    image::open(path).expect("open render").to_rgb8().into_raw()
}

#[test]
#[ignore = "needs the GPU; run through ~/work/gpu-slot.sh"]
fn cycles_renders_apply_the_default_device_and_previews_override_simplify() {
    let eng = BlenderEngine::init_default(true).expect("ba_init(gpu) failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-cycles-default-device");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        cycles_device: "AUTO".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_cycles_default_device_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // A .blend saved on Cycles, opened without render.configure: no device chosen yet.
    ok("session.reset", json!({}));
    let setup = eng.python_exec(SCENE).expect("scene setup");
    assert!(!setup.contains("Traceback"), "scene setup failed: {setup}");
    let blend = dir.join("cycles.blend");
    ok("session.save", json!({"path": blend}));
    ok("session.open", json!({"path": blend}));
    let before = device(&eng);
    assert_eq!(
        before,
        json!({"override": "", "compute_device_type": "NONE"})
    );

    ok("render.frame", json!({"path": dir.join("f1.png")}));
    let after = device(&eng);
    let chosen = after["override"].as_str().unwrap().to_string();
    assert!(
        !chosen.is_empty() && chosen != "CPU",
        "AUTO should pick this machine's GPU backend: {after}"
    );
    assert_eq!(after["compute_device_type"], chosen.as_str(), "{after}");

    // A device chosen explicitly is kept, CPU included.
    ok("render.configure", json!({"cycles_device": "CPU"}));
    ok("render.frame", json!({"path": dir.join("f2.png")}));
    assert_eq!(device(&eng)["override"], "CPU");

    // Preview modes override the scene's Simplify (on, max subdivision 0) per call:
    // eevee_full renders as if Simplify were off, eevee_fast at subdivision 0.
    let preview = |ok: &mut dyn FnMut(&str, Value) -> Value, mode: &str, name: &str| {
        let out = dir.join(name);
        ok(
            "render.frame",
            json!({"preset": mode, "width": 64, "height": 36, "samples": 4, "path": out}),
        );
        rgb(&out)
    };
    let full_on = preview(&mut ok, "eevee_full", "full_on.png");
    let fast_on = preview(&mut ok, "eevee_fast", "fast_on.png");
    ok(
        "rna.set",
        json!({"path": "scene.render.use_simplify", "value": false}),
    );
    let full_off = preview(&mut ok, "eevee_full", "full_off.png");
    assert!(full_on == full_off, "eevee_full did not turn Simplify off");
    assert!(
        full_on != fast_on,
        "eevee_fast did not simplify the subdivision"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
