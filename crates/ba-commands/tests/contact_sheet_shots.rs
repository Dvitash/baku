//! marker.* commands and per-shot contact sheets with the session tile cache. Cycles on the
//! CPU (preview_mode scene), so it runs without a GPU.
//!
//! The cache must never hand back a tile that differs from a fresh render: every reused sheet
//! is compared with a cache=false render of the same state.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;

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
sc.frame_start, sc.frame_end = 1, 30
"#;

const W: u32 = 32;
const H: u32 = 18;
const BORDER: u32 = 2;

fn rgb(path: &Path) -> image::RgbImage {
    image::open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()))
        .to_rgb8()
}

/// Dominant channel (0 = red, 1 = green, 2 = blue) at the centre of tile i of a one-row sheet.
fn tile_colour(img: &image::RgbImage, i: u32) -> usize {
    let px = img
        .get_pixel(BORDER + i * (W + BORDER) + W / 2, BORDER + H / 2)
        .0;
    (0..3).max_by_key(|c| px[*c]).unwrap()
}

fn reused(sheet: &Value) -> Vec<(String, usize, usize)> {
    sheet["shots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().to_string(),
                s["reused_frames"].as_array().unwrap().len(),
                s["rendered_frames"].as_array().unwrap().len(),
            )
        })
        .collect()
}

/// One Blender per process, so every case shares one test.
#[test]
fn markers_define_shots_and_shot_sheets_reuse_only_unchanged_tiles() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-r2-shots");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    // These tests check the sheet's full report.
    let mut call = |cmd: &str, mut params: Value| -> Result<Value, CommandError> {
        if cmd == "render.contact_sheet" && params.get("detail").is_none() {
            params["detail"] = json!(true);
        }
        let out = handlers.dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)?;
        let errors = ba_spec::validate_params(&out, &specs.get(cmd).unwrap().result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} result vs schema: {errors:?}\n{out}"
        );
        Ok(out)
    };
    macro_rules! ok {
        ($cmd:expr, $params:expr) => {
            call($cmd, $params).unwrap_or_else(|e| panic!("{} failed: {e:?}", $cmd))
        };
    }
    let dir = std::env::temp_dir().join(format!("ba_r2_shots_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    ok!("session.reset", json!({"width": W, "height": H}));
    let setup = eng.python_exec(SCENE).expect("scene setup");
    assert!(!setup.contains("Traceback"), "scene setup failed: {setup}");
    ok!(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 1, "view_transform": "Standard"})
    );

    // marker.* basics.
    ok!(
        "marker.add",
        json!({"name": "s1", "frame": 1, "camera": "CamR"})
    );
    ok!(
        "marker.add",
        json!({"name": "s3", "frame": 21, "camera": "CamB"})
    );
    let added = ok!("marker.add", json!({"name": "s2", "frame": 11}));
    assert_eq!(
        added["marker"],
        json!({"index": 2, "name": "s2", "frame": 11, "camera": null})
    );
    assert_eq!(added["count"], 3);
    let bound = ok!(
        "marker.bind_camera",
        json!({"name": "s2", "camera": "CamG"})
    );
    assert_eq!(bound["previous_camera"], Value::Null);
    assert_eq!(bound["marker"]["camera"], "CamG");
    ok!("marker.add", json!({"name": "note", "frame": 5}));
    ok!("marker.add", json!({"name": "dup", "frame": 7}));
    ok!("marker.add", json!({"name": "dup", "frame": 8}));
    let err = call("marker.move", json!({"name": "dup", "offset": 1})).unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
    let err = call(
        "marker.bind_camera",
        json!({"name": "s1", "camera": "Nope"}),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
    let err = call("marker.move", json!({"name": "s1"})).unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
    let removed = ok!("marker.remove", json!({"name": "dup", "index": 5}));
    assert_eq!(removed["removed"]["frame"], 8);
    ok!("marker.remove", json!({"name": "dup"}));
    let moved = ok!("marker.move", json!({"name": "note", "offset": 1}));
    assert_eq!(
        (
            moved["previous_frame"].clone(),
            moved["marker"]["frame"].clone()
        ),
        (json!(5), json!(6))
    );
    let list = ok!("marker.list", json!({}));
    let names: Vec<&str> = list["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["s1", "s3", "s2", "note"]);

    let shots = ok!("marker.shots", json!({}));
    let spans: Vec<(String, i64, i64, String)> = shots["shots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().into(),
                s["frame_start"].as_i64().unwrap(),
                s["frame_end"].as_i64().unwrap(),
                s["camera"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        spans,
        [
            ("s1".into(), 1, 10, "CamR".into()),
            ("s2".into(), 11, 20, "CamG".into()),
            ("s3".into(), 21, 30, "CamB".into())
        ]
    );
    assert_eq!(shots["skipped"][0]["name"], "note");
    assert_eq!(shots["skipped"][0]["reason"], "no camera bound");

    let sheet_args = |name: &str, cache: bool| {
        json!({"shots": true, "preview_mode": "scene", "tile_width": W, "tile_height": H,
               "cols": 3, "border": BORDER, "label_position": "none", "cache": cache,
               "path": dir.join(format!("{name}.png"))})
    };
    let fresh = |call: &mut dyn FnMut(&str, Value) -> Result<Value, CommandError>, name: &str| {
        let sheet = call("render.contact_sheet", sheet_args(name, false)).unwrap();
        assert_eq!(sheet["cache"]["enabled"], false, "{sheet}");
        rgb(&dir.join(format!("{name}.png")))
    };

    // Cold: every shot rendered from its own camera, middle frames, shot/camera labels.
    let cold = ok!("render.contact_sheet", sheet_args("cold", true));
    assert_eq!(cold["frames"], json!([6, 16, 26]), "{cold}");
    assert_eq!(
        cold["labels"],
        json!(["s1 / CamR", "s2 / CamG", "s3 / CamB"])
    );
    assert_eq!(cold["cache"]["tiles_rendered"], 3, "{cold}");
    assert_eq!(
        cold["cache"]["isolated_cameras"],
        json!(["CamB", "CamG", "CamR"]),
        "{cold}"
    );
    let img = rgb(&dir.join("cold.png"));
    assert_eq!(
        (0..3).map(|i| tile_colour(&img, i)).collect::<Vec<_>>(),
        [0, 1, 2]
    );

    // Warm: nothing changed, nothing rendered, same pixels.
    let warm = ok!("render.contact_sheet", sheet_args("warm", true));
    assert_eq!(warm["cache"]["tiles_reused"], 3, "{warm}");
    assert_eq!(warm["anim_frames_rendered"], 0, "{warm}");
    assert_eq!(rgb(&dir.join("warm.png")).as_raw(), img.as_raw());

    // Moving one shot camera re-renders only its shot.
    ok!(
        "object.transform",
        json!({"name": "CamG", "location": [103, 0, 10]})
    );
    let cam = ok!("render.contact_sheet", sheet_args("cam", true));
    assert_eq!(
        reused(&cam),
        [
            ("s1".into(), 1, 0),
            ("s2".into(), 0, 1),
            ("s3".into(), 1, 0)
        ],
        "{cam}"
    );
    assert_eq!(
        rgb(&dir.join("cam.png")).as_raw(),
        fresh(&mut call, "cam_fresh").as_raw()
    );

    // A material edit anywhere re-renders every shot.
    eng.python_exec("import bpy\nbpy.data.materials['B'].node_tree.nodes['Emission'].inputs['Color'].default_value = (0, 0, 0.5, 1)")
        .unwrap();
    let mat = ok!("render.contact_sheet", sheet_args("mat", true));
    assert_eq!(mat["cache"]["tiles_rendered"], 3, "{mat}");
    assert_eq!(
        rgb(&dir.join("mat.png")).as_raw(),
        fresh(&mut call, "mat_fresh").as_raw()
    );

    // Editing an image file on disk re-renders every shot.
    let tex = dir.join("texture.png");
    image::RgbImage::from_pixel(2, 2, image::Rgb([255, 0, 0]))
        .save(&tex)
        .unwrap();
    eng.python_exec(&format!(
        "import bpy\nbpy.data.images.load({:?})",
        tex.to_string_lossy()
    ))
    .unwrap();
    ok!("render.contact_sheet", sheet_args("tex", true));
    let tex_warm = ok!("render.contact_sheet", sheet_args("tex", true));
    assert_eq!(tex_warm["cache"]["tiles_reused"], 3, "{tex_warm}");
    std::thread::sleep(std::time::Duration::from_millis(20));
    image::RgbImage::from_pixel(2, 2, image::Rgb([0, 255, 0]))
        .save(&tex)
        .unwrap();
    let tex_edit = ok!("render.contact_sheet", sheet_args("tex", true));
    assert_eq!(tex_edit["cache"]["tiles_rendered"], 3, "{tex_edit}");

    // Retiming a cut changes the two shots around it.
    ok!("marker.move", json!({"name": "s3", "frame": 25}));
    let cut = ok!("render.contact_sheet", sheet_args("cut", true));
    assert_eq!(cut["frames"], json!([6, 18, 28]), "{cut}");
    assert_eq!(
        reused(&cut),
        [
            ("s1".into(), 1, 0),
            ("s2".into(), 0, 1),
            ("s3".into(), 0, 1)
        ],
        "{cut}"
    );

    // Rebinding a camera re-renders that shot from the new camera.
    ok!(
        "marker.bind_camera",
        json!({"name": "s1", "camera": "CamB"})
    );
    let rebind = ok!("render.contact_sheet", sheet_args("rebind", true));
    assert_eq!(reused(&rebind)[0], ("s1".into(), 0, 1), "{rebind}");
    let img = rgb(&dir.join("rebind.png"));
    assert_eq!(tile_colour(&img, 0), 2);
    assert_eq!(img.as_raw(), fresh(&mut call, "rebind_fresh").as_raw());

    // per_shot samples part centres, one row per shot.
    let multi = ok!(
        "render.contact_sheet",
        json!({"shots": true, "per_shot": 2, "preview_mode": "scene", "tile_width": W, "tile_height": H})
    );
    assert_eq!(multi["frames"], json!([3, 8, 14, 21, 26, 29]), "{multi}");
    assert_eq!(
        (multi["cols"].clone(), multi["rows"].clone()),
        (json!(2), json!(3))
    );
    assert_eq!(multi["labels"][1], "s1 / CamB / 8");

    // Misuse is reported.
    let err = call(
        "render.contact_sheet",
        json!({"shots": true, "frames": [1]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
    let err = call("render.contact_sheet", json!({"per_shot": 2})).unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
    for m in ["s1", "s2", "s3"] {
        ok!("marker.bind_camera", json!({"name": m, "camera": null}));
    }
    let err = call("render.contact_sheet", json!({"shots": true})).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidState, "{err:?}");

    let _ = std::fs::remove_dir_all(&dir);
}
