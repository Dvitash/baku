//! render.frame's per-call `device` in a GPU session: CPU renders on the CPU without taking a
//! GPU slot or waiting for admission, and the session's and the scene's own Cycles device are
//! restored afterwards. Its own slot prefix, so it never takes the machine's slots.
//!
//! GPU-backed, so #[ignore]d like the RS-11 suite. Run with:
//!
//! cargo test -p ba-commands --test render_device_gpu -- --ignored --test-threads=1

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::json;
use std::time::{Duration, Instant};

/// One emissive plane in front of a camera, black world: any render of it is bright.
const SCENE: &str = r#"
import bpy
sc = bpy.context.scene
for o in list(bpy.data.objects):
    bpy.data.objects.remove(o, do_unlink=True)
sc.world = sc.world or bpy.data.worlds.new("World")
sc.world.use_nodes = True
sc.world.node_tree.nodes["Background"].inputs["Strength"].default_value = 0.0
me = bpy.data.meshes.new("Plane")
me.from_pydata([(-6, -6, 0), (6, -6, 0), (6, 6, 0), (-6, 6, 0)], [], [(0, 1, 2, 3)])
ob = bpy.data.objects.new("Plane", me)
sc.collection.objects.link(ob)
mat = bpy.data.materials.new("Emit")
nt = mat.node_tree
nt.nodes.clear()
em = nt.nodes.new("ShaderNodeEmission")
em.inputs["Strength"].default_value = 5.0
out = nt.nodes.new("ShaderNodeOutputMaterial")
nt.links.new(em.outputs[0], out.inputs[0])
me.materials.append(mat)
cam = bpy.data.objects.new("Cam", bpy.data.cameras.new("Cam"))
sc.collection.objects.link(cam)
cam.location = (0, 0, 10)
sc.camera = cam
"#;

/// With every GPU slot held, device CPU renders at once (no slot, no admission wait) where the
/// same call without it gives up with GPU_BUSY, and both devices are restored afterwards.
#[test]
#[ignore = "needs GPU"]
fn a_cpu_render_in_a_gpu_session_needs_no_admission() {
    let eng = BlenderEngine::init_default(true).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-r2-device-cpu");
    let dir = std::env::temp_dir().join(format!("ba_r2_device_cpu_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        gpu_slots: 2,
        gpu_min_free_mib: 0,
        gpu_slot_prefix: Some(dir.join("gpu-slot")),
        gpu_wait_timeout_ms: 800,
        ..BaConfig::default()
    };
    // Resolve the compute device type like a daemon at session start (standing ruling / Bug #3).
    ba_commands::handlers::render::init_cycles_device(&eng, &cfg);
    let out = dir.join("frame.png").to_string_lossy().into_owned();
    let mut call = |cmd: &str, params: serde_json::Value| {
        handlers.dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
    };
    macro_rules! ok {
        ($cmd:expr, $params:expr) => {
            call($cmd, $params).unwrap_or_else(|e| panic!("{} failed: {e:?}", $cmd))
        };
    }

    ok!("session.reset", json!({"width": 64, "height": 36}));
    let setup = eng.python_exec(SCENE).expect("scene setup");
    assert!(!setup.contains("Traceback"), "scene setup failed: {setup}");
    ok!(
        "render.configure",
        json!({"engine": "CYCLES", "samples": 1, "width": 64, "height": 36})
    );
    ok!(
        "rna.set",
        json!({"path": "scene.cycles.device", "value": "GPU"})
    );
    let before = eng.cycles_get_device().expect("cycles device");
    let scene_device = ok!("rna.get", json!({"path": "scene.cycles.device"}))["value"].clone();

    let prefix = dir.join("gpu-slot");
    let _one = ba_supervisor::gpu_slot::try_acquire(&prefix, 2)
        .unwrap()
        .expect("slot 1");
    let _two = ba_supervisor::gpu_slot::try_acquire(&prefix, 2)
        .unwrap()
        .expect("slot 2");

    let started = Instant::now();
    let cpu = ok!("render.frame", json!({"path": out, "device": "CPU"}));
    let took = started.elapsed();
    assert_eq!(cpu["device"], "CPU", "{cpu}");
    assert!(cpu.get("gpu_slot").is_none(), "no slot taken: {cpu}");
    assert!(
        took < Duration::from_millis(800),
        "a CPU render must not wait for admission: {took:?}"
    );
    assert_eq!(cpu["stats"]["is_blank"], false, "{cpu}");

    // Without the override the same render queues for the held slots and gives up.
    let busy = call("render.frame", json!({"path": out})).unwrap_err();
    assert_eq!(busy.code, ba_protocol::ErrorCode::Timeout, "{busy:?}");
    assert!(busy.message.starts_with("GPU busy"), "{}", busy.message);

    // The override is per call: the session's device and the scene's own are back.
    assert_eq!(
        eng.cycles_get_device().expect("cycles device"),
        before,
        "the session's Cycles device is restored"
    );
    assert_eq!(
        ok!("rna.get", json!({"path": "scene.cycles.device"}))["value"],
        scene_device
    );
    let _ = std::fs::remove_dir_all(&dir);
}
