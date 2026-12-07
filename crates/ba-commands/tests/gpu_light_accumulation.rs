//! GPU regression test: Light Accumulation materials are lit on every render.
//!
//! Seven spheres under one sun, each with its own Light Accumulation material
//! (Light Evaluation -> step -> Light Accumulation "Diffuse Light"), so the patch's parallel
//! shader-tree prep runs (>= 4 new materials). Building the GPU node graphs on worker threads
//! raced on G.main's node-tree update guard and left a random 2-5 of 7 materials with an empty
//! graph (unlit, a different subset on every render). Every render path must match the same
//! scene with one shared material (a single new material never takes the parallel path).
//!
//! Run with: `cargo test -p ba-commands --test gpu_light_accumulation -- --ignored`

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use image::RgbImage;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const BALLS: u32 = 7;
const W: u32 = 560;
const H: u32 = 96;

/// Fresh scene; `distinct` gives every sphere its own (identical) material.
fn scene(distinct: bool) -> String {
    format!(
        r#"
import bpy, math
sc = bpy.context.scene
for o in list(bpy.data.objects):
    bpy.data.objects.remove(o, do_unlink=True)
for m in list(bpy.data.materials):
    bpy.data.materials.remove(m)
def light_mat(name):
    m = bpy.data.materials.new(name)
    nt = m.node_tree
    nt.nodes.clear()
    le = nt.nodes.new("ShaderNodeLightEvaluation")
    le.mode = "DIFFUSE"
    mul = nt.nodes.new("ShaderNodeMath")
    mul.operation = "MULTIPLY"
    mul.inputs[1].default_value = math.pi
    gt = nt.nodes.new("ShaderNodeMath")
    gt.operation = "GREATER_THAN"
    gt.inputs[1].default_value = 0.25
    cc = nt.nodes.new("ShaderNodeCombineColor")
    acc = nt.nodes.new("ShaderNodeLightAccumulation")
    acc.inputs["Diffuse Color"].default_value = (0.8, 0.2, 0.05, 1)
    out = nt.nodes.new("ShaderNodeOutputMaterial")
    nt.links.new(le.outputs["Factor"], mul.inputs[0])
    nt.links.new(mul.outputs[0], gt.inputs[0])
    for i in range(3):
        nt.links.new(gt.outputs[0], cc.inputs[i])
    nt.links.new(cc.outputs[0], acc.inputs["Diffuse Light"])
    nt.links.new(acc.outputs[0], out.inputs[0])
    return m
shared = light_mat("la_shared")
for i in range({balls}):
    bpy.ops.mesh.primitive_uv_sphere_add(radius=0.5, location=((i - 3) * 1.2, 0, 0))
    ob = bpy.context.active_object
    ob.name = "B%d" % i
    ob.data.materials.append(light_mat("la%d" % i) if {distinct} else shared)
bpy.ops.object.light_add(type="SUN", rotation=(0.9, 0.0, 0.7))
sun = bpy.context.active_object
sun.data.energy = math.pi
sun.data.angle = 0.01
bpy.ops.object.camera_add(location=(0, -12, 0), rotation=(math.pi / 2, 0, 0))
sc.camera = bpy.context.active_object
sc.camera.data.type = "ORTHO"
sc.camera.data.ortho_scale = 8.6
w = sc.world or bpy.data.worlds.new("W")
sc.world = w
w.use_nodes = True
w.node_tree.nodes["Background"].inputs[1].default_value = 0.3
sc.view_settings.view_transform = "Standard"
sc.eevee.light_threshold = 0.0
sc.render.engine = "BLENDER_EEVEE"
sc.render.resolution_x, sc.render.resolution_y, sc.render.resolution_percentage = {w}, {h}, 100
sc.eevee.taa_render_samples = 4
"#,
        balls = BALLS,
        distinct = if distinct { "True" } else { "False" },
        w = W,
        h = H
    )
}

fn rgb(path: &Path) -> RgbImage {
    image::open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()))
        .to_rgb8()
}

/// Largest per-channel difference inside each of the seven ball columns.
fn ball_diffs(a: &RgbImage, b: &RgbImage) -> Vec<u8> {
    assert_eq!(a.dimensions(), b.dimensions());
    let (w, h) = a.dimensions();
    (0..BALLS)
        .map(|i| {
            let (x0, x1) = (w * i / BALLS, w * (i + 1) / BALLS);
            let mut d = 0u8;
            for y in 0..h {
                for x in x0..x1 {
                    let (p, q) = (a.get_pixel(x, y), b.get_pixel(x, y));
                    for c in 0..3 {
                        d = d.max(p.0[c].abs_diff(q.0[c]));
                    }
                }
            }
            d
        })
        .collect()
}

#[test]
#[ignore = "needs GPU"]
fn light_accumulation_materials_lit_on_every_render() {
    let root = std::env::temp_dir().join(format!("ba_gpu_light_acc_{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let eng = BlenderEngine::init_default(true).expect("ba_init(gpu=true)");
    eng.file_reset(320, 180, 1, 24).expect("file_reset");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("gpu-light-accumulation");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        ..BaConfig::default()
    };
    let mut run = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let out = |name: &str| -> PathBuf { root.join(name) };
    let frame = |path: &Path| json!({"path": path.to_string_lossy()});

    // Reference: one shared material, so no parallel prep.
    eng.python_exec(&scene(false)).expect("shared scene");
    run("render.frame", frame(&out("ref.png")));
    let reference = rgb(&out("ref.png"));
    // The sun lights the balls: the lit band is brighter than the unlit base.
    let lit = reference
        .pixels()
        .filter(|p| p.0[0] > 150 && p.0[1] > 30)
        .count();
    assert!(lit > 500, "reference has only {lit} lit pixels");

    // Rebuild with seven new materials each round (fresh parallel prep), every render path.
    for round in 0..3 {
        eng.python_exec(&scene(true)).expect("distinct scene");
        let ops = out(&format!("ops{round}.png"));
        eng.python_exec(&format!(
            "import bpy\nsc = bpy.context.scene\nsc.render.filepath = {:?}\n\
             bpy.ops.render.render(write_still=True)\n",
            ops.to_string_lossy()
        ))
        .expect("bpy.ops.render.render");
        let fr = out(&format!("frame{round}.png"));
        run("render.frame", frame(&fr));
        let pv = out(&format!("preview{round}.png"));
        run(
            "render.frame",
            json!({"preset": "eevee_full", "width": W, "height": H, "samples": 4,
                   "path": pv.to_string_lossy()}),
        );
        for (what, path) in [
            ("bpy.ops.render.render", &ops),
            ("render.frame", &fr),
            ("render.frame", &pv),
        ] {
            let d = ball_diffs(&rgb(path), &reference);
            assert!(
                d.iter().all(|&x| x <= 2),
                "round {round} {what}: per-ball max diff vs shared material {d:?} \
                 (unlit Light Accumulation materials)"
            );
        }
    }
    if std::env::var_os("BA_KEEP_TEST_OUTPUT").is_none() {
        let _ = std::fs::remove_dir_all(&root);
    }
}
