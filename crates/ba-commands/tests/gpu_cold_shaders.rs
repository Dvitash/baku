//! GPU regression test: final renders never use incomplete EEVEE shaders.
//!
//! Cold daemon (fresh shader disk cache), cel-shaded materials (Diffuse -> Shader to RGB ->
//! constant ramp -> Emission, one per object so the patch's parallel shader-tree prep runs).
//! The first render.contact_sheet (warmup off) must match the same frames rendered one by one
//! once everything is compiled, and render.frame (scene and preview presets) / render.sequence right after
//! a material change (new shader code to compile) must match a second, warm render.
//!
//! Run with: `cargo test -p ba-commands --test gpu_cold_shaders -- --ignored`

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use image::RgbImage;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const SCENE: &str = r#"
import bpy, math
sc = bpy.context.scene
for o in list(bpy.data.objects):
    bpy.data.objects.remove(o, do_unlink=True)
def ramp_material(name, base, shadow):
    m = bpy.data.materials.new(name)
    nt = m.node_tree
    nt.nodes.clear()
    d = nt.nodes.new("ShaderNodeBsdfDiffuse")
    s2r = nt.nodes.new("ShaderNodeShaderToRGB")
    ramp = nt.nodes.new("ShaderNodeValToRGB")
    ramp.color_ramp.interpolation = "CONSTANT"
    ramp.color_ramp.elements[0].color = shadow
    ramp.color_ramp.elements[1].position = 0.35
    ramp.color_ramp.elements[1].color = base
    e = nt.nodes.new("ShaderNodeEmission")
    out = nt.nodes.new("ShaderNodeOutputMaterial")
    nt.links.new(d.outputs[0], s2r.inputs[0])
    nt.links.new(s2r.outputs[0], ramp.inputs[0])
    nt.links.new(ramp.outputs[0], e.inputs[0])
    nt.links.new(e.outputs[0], out.inputs[0])
    return m
cols = [(0.9, 0.2, 0.1, 1), (0.1, 0.7, 0.2, 1), (0.2, 0.3, 0.9, 1),
        (0.9, 0.8, 0.1, 1), (0.8, 0.2, 0.8, 1), (0.1, 0.8, 0.8, 1)]
for i, c in enumerate(cols):
    bpy.ops.mesh.primitive_uv_sphere_add(radius=0.8, location=((i % 3) * 2 - 2, 0, (i // 3) * 2 - 1))
    ob = bpy.context.active_object
    ob.name = "S%d" % i
    ob.data.materials.append(ramp_material("ramp%d" % i, c, (c[0] * 0.2, c[1] * 0.2, c[2] * 0.2, 1)))
bpy.ops.object.light_add(type="SUN")
sun = bpy.context.active_object
sun.data.energy = 6.0
for f, z in ((1, 0.0), (2, 1.2), (3, 2.4), (4, 3.6)):
    sun.rotation_euler = (0.9, 0.0, z)
    sun.keyframe_insert("rotation_euler", frame=f)
for fc in sun.animation_data.action.layers[0].strips[0].channelbags[0].fcurves:
    for kp in fc.keyframe_points:
        kp.interpolation = "CONSTANT"
bpy.ops.object.camera_add(location=(0, -9, 0), rotation=(math.pi / 2, 0, 0))
sc.camera = bpy.context.active_object
w = sc.world or bpy.data.worlds.new("W")
sc.world = w
w.use_nodes = True
w.node_tree.nodes["Background"].inputs[1].default_value = 0.2
sc.view_settings.view_transform = "Standard"
sc.render.engine = "BLENDER_EEVEE"
sc.frame_start, sc.frame_end = 1, 4
"#;

/// New shader code for every object (a noise-tinted band), so the next render compiles again.
fn restyle(step: u32) -> String {
    format!(
        r#"
import bpy
for i, ob in enumerate(o for o in bpy.data.objects if o.name.startswith("S")):
    m = ob.data.materials[0]
    nt = m.node_tree
    tex = nt.nodes.new("ShaderNodeTexNoise")
    tex.inputs["Scale"].default_value = {scale}
    mix = nt.nodes.new("ShaderNodeMix")
    mix.data_type = "RGBA"
    mix.inputs["Factor"].default_value = 0.5
    ramp = next(n for n in nt.nodes if n.type == "VALTORGB")
    em = next(n for n in nt.nodes if n.type == "EMISSION")
    nt.links.new(ramp.outputs[0], mix.inputs["A"])
    nt.links.new(tex.outputs["Color"], mix.inputs["B"])
    nt.links.new(mix.outputs["Result"], em.inputs[0])
    for _ in range({n}):
        g = nt.nodes.new("ShaderNodeGamma")
        nt.links.new(em.inputs[0].links[0].from_socket, g.inputs[0])
        nt.links.new(g.outputs[0], em.inputs[0])
"#,
        scale = 3 + step,
        n = step
    )
}

fn rgb(path: &Path) -> RgbImage {
    image::open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()))
        .to_rgb8()
}

/// Largest per-channel difference between two equally sized images.
fn max_diff(a: &RgbImage, b: &RgbImage) -> u8 {
    assert_eq!(a.dimensions(), b.dimensions());
    a.pixels()
        .zip(b.pixels())
        .flat_map(|(p, q)| (0..3).map(move |c| p.0[c].abs_diff(q.0[c])))
        .max()
        .unwrap_or(0)
}

#[test]
#[ignore = "needs GPU"]
fn cold_renders_wait_for_eevee_shaders() {
    let root = std::env::temp_dir().join(format!("ba_gpu_cold_{}", std::process::id()));
    let cache = root.join("cache");
    std::fs::create_dir_all(cache.join("nv")).unwrap();
    // A private, empty shader disk cache: every EEVEE shader compiles in this process.
    // SAFETY: single-threaded test setup before the engine (and any other thread) starts.
    unsafe {
        std::env::set_var("XDG_CACHE_HOME", &cache);
        std::env::set_var("__GL_SHADER_DISK_CACHE_PATH", cache.join("nv"));
    }
    let eng = BlenderEngine::init_default(true).expect("ba_init(gpu=true)");
    eng.file_reset(320, 180, 1, 24).expect("file_reset");
    eng.python_exec(SCENE).expect("build scene");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("gpu-cold-shaders");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        ..BaConfig::default()
    };
    let (w, h, b) = (160u32, 90u32, 2u32);
    let mut run = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let out = |name: &str| -> PathBuf { root.join(name) };
    let preview = |frame: i32, path: &Path| {
        json!({"frame": frame, "preset": "eevee_full", "width": w, "height": h,
               "samples": 4, "path": path.to_string_lossy()})
    };

    // 1. First render of the daemon: a contact sheet, warmup off.
    let sheet = run(
        "render.contact_sheet",
        // detail: first_render_in_session belongs to the full report, not the compact one.
        json!({"frames": [1, 2, 3, 4], "cols": 4, "tile_width": w, "tile_height": h,
               "gutter": b, "samples": 4, "preset": "eevee_full", "warmup": false, "detail": true,
               "label_position": "none", "path": out("sheet.png").to_string_lossy()}),
    );
    assert_eq!(sheet["first_render_in_session"], true);
    let sheet_img = rgb(&out("sheet.png"));
    let tile = |i: u32| image::imageops::crop_imm(&sheet_img, b + i * (w + b), b, w, h).to_image();
    // Not a trivially uniform sheet: the keyed sun moves the ramp band between tiles.
    assert!(
        max_diff(&tile(0), &tile(2)) > 40,
        "tiles 1 and 3 look identical"
    );
    for (i, frame) in (1..=4).enumerate() {
        let p = out(&format!("p{frame}.png"));
        run("render.frame", preview(frame, &p));
        let d = max_diff(&tile(i as u32), &rgb(&p));
        assert!(
            d <= 2,
            "cold contact-sheet tile {frame} differs from a warm render by {d}/255"
        );
    }

    // 2. render.frame right after a material change (new shader code), then warm again.
    eng.python_exec(&restyle(1)).expect("restyle 1");
    let frame_params = |frame: i32, path: &Path| {
        json!({"frame": frame, "width": w, "height": h, "percentage": 100, "samples": 4,
               "path": path.to_string_lossy()})
    };
    run("render.frame", frame_params(2, &out("f_cold.png")));
    run("render.frame", frame_params(2, &out("f_warm.png")));
    let d = max_diff(&rgb(&out("f_cold.png")), &rgb(&out("f_warm.png")));
    assert!(
        d <= 2,
        "render.frame after a material change differs from the warm frame by {d}/255"
    );

    // 3. a preview preset right after another change.
    eng.python_exec(&restyle(2)).expect("restyle 2");
    run("render.frame", preview(3, &out("pv_cold.png")));
    run("render.frame", preview(3, &out("pv_warm.png")));
    let d = max_diff(&rgb(&out("pv_cold.png")), &rgb(&out("pv_warm.png")));
    assert!(
        d <= 2,
        "preview preset after a material change differs by {d}/255"
    );

    // 4. render.sequence right after another change, against warm previews.
    eng.python_exec(&restyle(3)).expect("restyle 3");
    let seq_dir = out("seq");
    run(
        "render.sequence",
        json!({"out_dir": seq_dir.to_string_lossy(), "frame_start": 1, "frame_end": 2,
               "width": w, "height": h, "percentage": 100, "samples": 4}),
    );
    let mut seq_files: Vec<PathBuf> = std::fs::read_dir(&seq_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "png"))
        .collect();
    seq_files.sort();
    assert_eq!(seq_files.len(), 2, "sequence frames: {seq_files:?}");
    for (frame, file) in (1..=2).zip(&seq_files) {
        let p = out(&format!("seq_p{frame}.png"));
        run("render.frame", frame_params(frame, &p));
        let d = max_diff(&rgb(file), &rgb(&p));
        assert!(
            d <= 2,
            "render.sequence frame {frame} after a material change differs by {d}/255"
        );
    }
    if std::env::var_os("BA_KEEP_TEST_OUTPUT").is_none() {
        let _ = std::fs::remove_dir_all(&root);
    }
}
