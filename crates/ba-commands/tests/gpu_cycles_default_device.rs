//! In a GPU process the session's Cycles compute device type is resolved up front (config
//! cycles_device, AUTO), so Blender's own `scene.cycles.device` decides where a Cycles render
//! runs: GPU uses that device, CPU uses the CPU. The type is a preference, not saved in the
//! .blend, so without it a file that opens on Cycles renders on the CPU. Also: the preview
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
    // This process resolves the compute device type like a daemon at session start.
    ba_commands::handlers::render::init_cycles_device(&eng, &cfg);
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_cycles_default_device_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let chosen = device(&eng)["compute_device_type"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        !matches!(chosen.as_str(), "" | "NONE"),
        "AUTO should pick this machine's GPU backend: {:?}",
        device(&eng)
    );

    // bpy's own view tells the truth: the add-on's device list holds this machine's devices of
    // the chosen type, switched on, as it would after the add-on's UI filled it. An agent
    // reading preferences.addons["cycles"].preferences.devices sees the card, not [].
    let raw = eng
        .python_exec(
            "import bpy\n\
             ap = bpy.context.preferences.addons[\"cycles\"].preferences\n\
             result = [[d.name, d.type, d.use] for d in ap.devices]",
        )
        .expect("read ap.devices");
    let listed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let rows = listed["result"].as_array().cloned().unwrap_or_default();
    assert!(
        rows.iter().any(|d| d[1] == chosen.as_str() && d[2] == true),
        "ap.devices must list an enabled {chosen} device: {listed}"
    );
    assert!(
        rows.iter().any(|d| d[1] == "CPU" && d[2] == false),
        "the CPU is listed and off, as the add-on lists it: {listed}"
    );

    // A .blend saved on Cycles with the scene asking for the GPU renders on that device.
    ok("session.reset", json!({}));
    let setup = eng.python_exec(SCENE).expect("scene setup");
    assert!(!setup.contains("Traceback"), "scene setup failed: {setup}");
    let blend = dir.join("cycles.blend");
    ok("session.save", json!({"path": blend}));
    ok("session.open", json!({"path": blend}));
    let opened = device(&eng);
    assert_eq!(opened["compute_device_type"], chosen.as_str(), "{opened}");
    assert_eq!(opened["scene_device"], "GPU", "{opened}");
    let on_gpu = ok("render.frame", json!({"path": dir.join("f1.png")}));
    assert_eq!(on_gpu["device"], chosen.as_str(), "{on_gpu}");

    // Blender's own property is the one spelling, and it is honoured: CPU renders on the CPU
    // and takes no GPU slot, without the compute device type changing.
    ok(
        "rna.set",
        json!({"path": "scene.cycles.device", "value": "CPU"}),
    );
    let on_cpu = ok("render.frame", json!({"path": dir.join("f2.png")}));
    assert_eq!(on_cpu["device"], "CPU", "{on_cpu}");
    assert!(on_cpu.get("gpu_slot").is_none(), "{on_cpu}");
    assert_eq!(device(&eng)["compute_device_type"], chosen.as_str());
    ok(
        "rna.set",
        json!({"path": "scene.cycles.device", "value": "GPU"}),
    );

    // The render follows the device list, as it does in Blender: switching the card off in the
    // add-on's preferences renders on the CPU and takes no slot, so an agent can pick devices
    // through bpy without ba offering a second mechanism.
    let toggle = |use_gpu: bool| {
        let code = format!(
            "import bpy\n\
             ap = bpy.context.preferences.addons[\"cycles\"].preferences\n\
             for d in ap.devices:\n    \
                 d.use = {} if d.type != 'CPU' else False\n\
             result = [d.use for d in ap.devices]",
            if use_gpu { "True" } else { "False" }
        );
        eng.python_exec(&code).expect("toggle ap.devices");
    };
    toggle(false);
    let unchecked = ok("render.frame", json!({"path": dir.join("f3.png")}));
    assert_eq!(
        unchecked["device"], "CPU",
        "with every device of the type switched off, Cycles renders on the CPU: {unchecked}"
    );
    assert!(unchecked.get("gpu_slot").is_none(), "{unchecked}");
    toggle(true);
    let rechecked = ok("render.frame", json!({"path": dir.join("f4.png")}));
    assert_eq!(rechecked["device"], chosen.as_str(), "{rechecked}");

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
