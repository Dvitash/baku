//! render.sequence's suspect-frame check on real renders (Cycles CPU, so it runs without a GPU):
//! a camera cut to a darker shot is not suspect; one frame, or a run of frames, darkened by a
//! keyed emission is.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

/// Two emissive planes far apart, one camera above each. `strength` holds (frame, bright
/// plane strength) from that frame on; `markers` are (frame, camera) camera-bound timeline
/// markers.
fn scene(strength: &[(i32, f32)], markers: &[(i32, &str)]) -> String {
    format!(
        r#"
import bpy
sc = bpy.context.scene
for o in list(bpy.data.objects):
    bpy.data.objects.remove(o, do_unlink=True)
sc.world = sc.world or bpy.data.worlds.new("World")
sc.world.use_nodes = True
sc.world.node_tree.nodes["Background"].inputs["Strength"].default_value = 0.0
def plane(name, x, value):
    me = bpy.data.meshes.new(name)
    me.from_pydata([(-6, -6, 0), (6, -6, 0), (6, 6, 0), (-6, 6, 0)], [], [(0, 1, 2, 3)])
    ob = bpy.data.objects.new(name, me)
    sc.collection.objects.link(ob)
    ob.location = (x, 0, 0)
    mat = bpy.data.materials.new(name)
    mat.use_nodes = True
    nt = mat.node_tree
    nt.nodes.clear()
    em = nt.nodes.new("ShaderNodeEmission")
    em.inputs["Color"].default_value = (value, value, value, 1)
    out = nt.nodes.new("ShaderNodeOutputMaterial")
    nt.links.new(em.outputs[0], out.inputs[0])
    me.materials.append(mat)
    return em
def cam(name, x):
    ob = bpy.data.objects.new(name, bpy.data.cameras.new(name))
    sc.collection.objects.link(ob)
    ob.location = (x, 0, 10)
    return ob
bright = plane("Bright", 0, 0.8)
plane("Dark", 100, 0.1)
cams = {{"Bright": cam("CamBright", 0), "Dark": cam("CamDark", 100)}}
sc.camera = cams["Bright"]
for frame, value in {strength}:
    bright.inputs["Strength"].default_value = value
    bright.inputs["Strength"].keyframe_insert("default_value", frame=frame)
for frame, name in {markers}:
    sc.timeline_markers.new(name, frame=frame).camera = cams[name]
sc.frame_start, sc.frame_end = 1, 8
"#,
        strength = py_list((1..=8).map(|frame| {
            // Key every frame, holding the last given value, so frames see exact strengths.
            let v = strength
                .iter()
                .rev()
                .find(|k| k.0 <= frame)
                .map_or(1.0, |k| k.1);
            format!("({frame}, {v})")
        })),
        markers = py_list(markers.iter().map(|(f, c)| format!("({f}, {c:?})"))),
    )
}

fn py_list(items: impl Iterator<Item = String>) -> String {
    format!("[{}]", items.collect::<Vec<_>>().join(", "))
}

/// Render frames 1-8 in chunks of 3 (1-3, 4-6, 7-8) after `setup` and return the result.
fn render_sequence(
    ok: &mut impl FnMut(&str, Value) -> Value,
    eng: &BlenderEngine,
    name: &str,
    setup: &str,
) -> Value {
    ok("session.reset", json!({"width": 32, "height": 18}));
    let out = eng.python_exec(setup).expect("scene setup");
    assert!(!out.contains("Traceback"), "scene setup failed: {out}");
    ok(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 1, "view_transform": "Standard"}),
    );
    let dir =
        std::env::temp_dir().join(format!("ba_sequence_suspect_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let seq = ok(
        "render.sequence",
        json!({"frame_start": 1, "frame_end": 8, "chunk_size": 3, "out_dir": dir.to_string_lossy()}),
    );
    let _ = std::fs::remove_dir_all(&dir);
    seq
}

fn lumas(seq: &Value) -> Vec<f64> {
    seq["frame_stats"]
        .as_array()
        .expect("frame_stats")
        .iter()
        .map(|s| s["mean_luma"].as_f64().unwrap())
        .collect()
}

/// One Blender per process, so both cases share one test.
#[test]
fn sequence_suspects_ignore_camera_cuts_and_flag_dark_frames() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-sequence-suspect-frames");
    let mut cfg = BaConfig {
        gpu: false,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };

    // A camera cut to a darker shot is not suspect. The bright shot runs 1-4, the dark one
    // 5-8; the cut is inside chunk 4-6.
    let setup = scene(&[(1, 1.0)], &[(1, "Bright"), (5, "Dark")]);
    let seq = render_sequence(&mut ok, &eng, "cut", &setup);
    let l = lumas(&seq);
    assert_eq!(l.len(), 8, "{seq}");
    // The shots really differ: the old chunk check (below 0.6x the chunk's first frame)
    // flagged frames 5 and 6.
    assert!(l[4] < 0.6 * l[3], "the dark shot is not dark enough: {l:?}");
    assert_eq!(seq["suspect_frames"], json!([]), "{seq}");
    assert!(
        !seq["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("darker")),
        "{seq}"
    );

    // One camera; the plane's emission drops for frame 4 only (the first frame of chunk
    // 4-6), which is suspect.
    let setup = scene(&[(1, 1.0), (4, 0.3), (5, 1.0)], &[(1, "Bright")]);
    let seq = render_sequence(&mut ok, &eng, "dip", &setup);
    let l = lumas(&seq);
    assert!(l[3] < 0.85 * l[2] && l[3] < 0.85 * l[4], "{l:?}");
    assert_eq!(seq["suspect_frames"], json!([4]), "{seq}");
    assert_dark_warning(&seq);

    // Cases 02 and 09: frame 1 is fine, then the emission drops at frame 2 and stays low
    // to the end of chunk 1-3. Every frame of the run is suspect.
    let setup = scene(&[(1, 1.0), (2, 0.3), (4, 1.0)], &[(1, "Bright")]);
    let seq = render_sequence(&mut ok, &eng, "run", &setup);
    assert_eq!(seq["suspect_frames"], json!([2, 3]), "{seq}");
    assert_dark_warning(&seq);

    // The same run to the end of the sequence, across chunks, with no bright frame after it.
    let setup = scene(&[(1, 1.0), (2, 0.3)], &[(1, "Bright")]);
    let seq = render_sequence(&mut ok, &eng, "tail", &setup);
    assert_eq!(seq["suspect_frames"], json!([2, 3, 4, 5, 6, 7, 8]), "{seq}");
}

fn assert_dark_warning(seq: &Value) {
    assert!(
        seq["warnings"].as_array().unwrap().iter().any(|w| w
            .as_str()
            .unwrap()
            .contains("far darker than the frame before them")),
        "{seq}"
    );
}
