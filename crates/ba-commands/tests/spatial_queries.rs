//! Spatial queries against known geometry: camera.project / camera.fit,
//! scene.raycast, object.drop and scene.overlaps. Projection is checked against analytic values
//! and cross-checked with Blender's own bpy_extras.object_utils.world_to_camera_view (through
//! python.run_file in this test only). Prints per-query latency. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::time::Instant;

#[cfg(feature = "script")]
mod support;
#[cfg(feature = "script")]
use support::key_two;

fn close(a: &Value, b: f64, tol: f64, what: &str) {
    let v = a
        .as_f64()
        .unwrap_or_else(|| panic!("{what}: not a number: {a}"));
    assert!((v - b).abs() <= tol, "{what}: {v} != {b}");
}

fn close_rect(a: &Value, b: &Value, tol: f64, what: &str) {
    for i in 0..4 {
        close(&a[i], b[i].as_f64().unwrap(), tol, &format!("{what}[{i}]"));
    }
}

/// [u_min, v_min, u_max, v_max] of world_to_camera_view over the object's world bounding-box
/// corners (or evaluated mesh vertices with exact), computed by Blender's Python helper.
const W2CV: &str = r#"
import bpy, mathutils
from bpy_extras.object_utils import world_to_camera_view
sc = bpy.context.scene
dg = bpy.context.evaluated_depsgraph_get()
cam = bpy.data.objects[CAM]
result = {}
for n in NAMES:
    ev = bpy.data.objects[n].evaluated_get(dg)
    if EXACT:
        me = ev.to_mesh()
        pts = [ev.matrix_world @ v.co for v in me.vertices]
        ev.to_mesh_clear()
    else:
        pts = [ev.matrix_world @ mathutils.Vector(c) for c in ev.bound_box]
    co = [world_to_camera_view(sc, cam, p) for p in pts]
    result[n] = [min(c.x for c in co), min(c.y for c in co), max(c.x for c in co), max(c.y for c in co)]
"#;

struct T {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl T {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ba_protocol::CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            &self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    /// The independent oracle: Python through python.run_file, because it reads bpy_extras'
    /// world_to_camera_view and evaluated_get/to_mesh, which the RNA binding does not expose.
    fn py(&mut self, code: &str) -> Value {
        let path = std::env::temp_dir().join(format!("ba-w2cv-{}.py", std::process::id()));
        std::fs::write(&path, code).expect("write the oracle script");
        self.ok(
            "python.run_file",
            json!({"path": path.to_string_lossy(), "health": false}),
        )["result"]
            .clone()
    }

    fn w2cv(&mut self, cam: &str, names: &[&str], exact: bool) -> Value {
        let code = W2CV
            .replace("CAM", &format!("{cam:?}"))
            .replace("NAMES", &format!("{names:?}"))
            .replace("EXACT", if exact { "True" } else { "False" });
        self.py(&code)
    }

    /// Warm median of 25 runs, in milliseconds.
    fn lat(&mut self, cmd: &str, params: Value) -> f64 {
        let mut ms: Vec<f64> = (0..25)
            .map(|_| {
                let t = Instant::now();
                self.ok(cmd, params.clone());
                t.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        ms.sort_by(f64::total_cmp);
        let median = ms[ms.len() / 2];
        eprintln!("latency {cmd} {params}: {median:.3} ms");
        median
    }
}

#[test]
fn spatial_queries_match_analytic_geometry_and_blender() {
    let mut t = T {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-spatial"),
        cfg: BaConfig::default(),
    };

    t.ok("session.reset", json!({}));
    t.ok(
        "render.configure",
        json!({"width": 1920, "height": 1080, "percentage": 50}),
    );
    // Camera at y=-10 looking along +Y: camera x = world x, camera y = world z, depth = y + 10.
    t.ok(
        "camera.configure",
        json!({"name": "Cam", "location": [0.0, -10.0, 0.0], "look_at": [0.0, 0.0, 0.0], "lens": 50.0, "set_active": true})
    );
    t.ok("object.create", json!({"type": "cube", "name": "Box"}));
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "Edge", "location": [4.0, 0.0, 0.0]}),
    );
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "Far", "location": [50.0, 0.0, 0.0]}),
    );
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "Behind", "location": [0.0, -20.0, 0.0]}),
    );

    // --- camera.project, analytic: nearest face at depth 9, half view 0.36 x 0.2025 at depth 1.
    let p = t.ok(
        "camera.project",
        json!({"objects": ["Box", "Edge", "Far", "Behind"]}),
    );
    assert_eq!(p["camera"], "Cam");
    assert_eq!(p["resolution"], json!([960, 540]));
    let rows = p["objects"].as_array().unwrap();
    let (u, v) = ((1.0 / 9.0) / 0.72, (1.0 / 9.0) / 0.405);
    let b = &rows[0];
    close_rect(
        &b["bounds"],
        &json!([0.5 - u, 0.5 - v, 0.5 + u, 0.5 + v]),
        1e-5,
        "Box bounds",
    );
    close_rect(
        &b["pixels"],
        &json!([
            (0.5 - u) * 960.0,
            (0.5 - v) * 540.0,
            (0.5 + u) * 960.0,
            (0.5 + v) * 540.0
        ]),
        1e-3,
        "Box pixels",
    );
    close(&b["visible_fraction"], 1.0, 1e-9, "Box visible");
    close(&b["frame_coverage"], 4.0 * u * v, 1e-5, "Box coverage");
    close(&b["distance"], 10.0, 1e-5, "Box distance");
    assert_eq!(b["depth"], json!([9.0, 11.0]));
    assert_eq!(b["cropped"], json!([]));
    assert_eq!(b["in_frame"], true);
    let e = &rows[1];
    assert_eq!(e["cropped"], json!(["right"]));
    let e_u0 = 0.5 + (3.0 / 11.0) / 0.72;
    let e_u1 = 0.5 + (5.0 / 9.0) / 0.72;
    close(&e["bounds"][0], e_u0, 1e-5, "Edge u0");
    close(&e["bounds"][2], e_u1, 1e-5, "Edge u1");
    close(
        &e["visible_fraction"],
        (1.0 - e_u0) / (e_u1 - e_u0),
        1e-5,
        "Edge visible",
    );
    assert_eq!(rows[2]["in_frame"], false);
    assert_eq!(rows[2]["visible_fraction"], 0.0);
    assert_eq!(rows[3]["behind_camera"], true);
    assert_eq!(rows[3]["bounds"], Value::Null);

    // --- Cross-check with world_to_camera_view: pixel aspect, sensor fit, shift, rotation.
    t.ok(
        "rna.set",
        json!({"path": "scene.render.pixel_aspect_x", "value": 2.0}),
    );
    t.ok(
        "rna.set",
        json!({"path": "objects[\"Cam\"].data.sensor_fit", "value": "VERTICAL"}),
    );
    t.ok(
        "rna.set",
        json!({"path": "objects[\"Cam\"].data.shift_x", "value": 0.1}),
    );
    t.ok(
        "rna.set",
        json!({"path": "objects[\"Cam\"].data.shift_y", "value": -0.05}),
    );
    t.ok(
        "object.transform",
        json!({"name": "Box", "rotation_degrees": [10.0, 20.0, 30.0], "scale": [1.0, 0.5, 2.0]}),
    );
    for exact in [false, true] {
        let p = t.ok(
            "camera.project",
            json!({"objects": ["Box", "Edge"], "exact": exact}),
        );
        let expected = t.w2cv("Cam", &["Box", "Edge"], exact);
        for (i, n) in ["Box", "Edge"].iter().enumerate() {
            close_rect(
                &p["objects"][i]["bounds"],
                &expected[n],
                1e-4,
                &format!("{n} persp exact={exact}"),
            );
        }
        // Bounds projections point at exact=true; exact ones carry no hint.
        let hint = p["hint"].as_str().unwrap_or("");
        assert_eq!(hint.contains("exact=true"), !exact, "{p}");
    }
    t.ok(
        "camera.configure",
        json!({"name": "Cam", "type": "ORTHO", "ortho_scale": 8.0}),
    );
    t.ok(
        "rna.set",
        json!({"path": "objects[\"Cam\"].data.sensor_fit", "value": "AUTO"}),
    );
    for exact in [false, true] {
        let p = t.ok(
            "camera.project",
            json!({"objects": ["Box", "Edge"], "exact": exact}),
        );
        let expected = t.w2cv("Cam", &["Box", "Edge"], exact);
        for (i, n) in ["Box", "Edge"].iter().enumerate() {
            close_rect(
                &p["objects"][i]["bounds"],
                &expected[n],
                1e-4,
                &format!("{n} ortho exact={exact}"),
            );
        }
    }
    // Back to the analytic setup.
    t.ok(
        "camera.configure",
        json!({"name": "Cam", "type": "PERSP", "lens": 50.0, "shift_x": 0.0, "shift_y": 0.0}),
    );
    t.ok(
        "rna.set",
        json!({"path": "scene.render.pixel_aspect_x", "value": 1.0}),
    );
    t.ok(
        "object.transform",
        json!({"name": "Box", "rotation_degrees": [0.0, 0.0, 0.0], "scale": [1.0, 1.0, 1.0]}),
    );

    // --- Frame range: Box slides from x=0 (frame 1) to x=6 (frame 11) and leaves the frame.
    // Keys are written through the bpy binding, so the range needs script.run.
    #[cfg(feature = "script")]
    {
        t.ok(
            "script.run",
            key_two("Box", "location", 0, [(1.0, 0.0), (11.0, 6.0)]),
        );
        t.ok(
            "rna.set",
            json!({"path": "scene.frame_current", "value": 1}),
        );
        let p = t.ok(
            "camera.project",
            json!({"objects": ["Box"], "frame_start": 1, "frame_end": 11, "per_frame": true}),
        );
        assert_eq!(p["frame_count"], 11);
        let s = &p["objects"][0];
        close(
            &s["visible_fraction"]["max"],
            1.0,
            1e-9,
            "range visible max",
        );
        close(
            &s["visible_fraction"]["min"],
            0.0,
            1e-9,
            "range visible min",
        );
        close(&s["bounds"][0], 0.5 - u, 1e-5, "range union u0");
        let in_frame = s["frames_in_frame"].as_u64().unwrap();
        assert!((5..11).contains(&in_frame), "frames_in_frame {in_frame}");
        assert_eq!(s["cropped"], json!(["right"]));
        assert_eq!(p["per_frame"].as_array().unwrap().len(), 11);
        close(
            &p["per_frame"][10]["objects"][0]["bounds"][0],
            0.5 + (5.0 / 11.0) / 0.72,
            1e-5,
            "frame 11 u0",
        );
        let scene = t.ok("scene.inspect", json!({"compact": true}));
        assert_eq!(scene["frame_current"], 1, "frame restored");
    }

    // --- camera.project without objects: in-frame renderable objects, largest coverage first.
    let vis = t.ok("camera.project", json!({}));
    let names: Vec<&str> = vis["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Box", "Edge"]);
    assert_eq!(vis["candidates"], 4);
    // Over a range: in frame at any frame, by largest coverage; limit keeps the count.
    let range = t.ok(
        "camera.project",
        json!({"frame_start": 1, "frame_end": 3, "limit": 1}),
    );
    assert_eq!(range["visible_count"], 2);
    assert_eq!(range["objects"].as_array().unwrap().len(), 1);
    assert_eq!(range["objects"][0]["name"], "Box");
    t.ok("object.set", json!({"name": "Edge", "hide_render": true}));
    let vis = t.ok("camera.project", json!({}));
    assert_eq!(vis["visible_count"], 1);
    t.ok("object.set", json!({"name": "Edge", "hide_render": false}));

    // --- lookup errors name the param and how to fix it, like other object lookups.
    let e = t
        .call(
            "camera.project",
            json!({"camera": "Nope", "objects": ["Box"]}),
        )
        .unwrap_err();
    assert_eq!(e.code, ba_protocol::ErrorCode::NotFound);
    assert_eq!(e.message, "Camera 'Nope' not found");
    assert!(e.fix_hint.unwrap_or_default().contains("'camera'"));
    let e = t
        .call("scene.overlaps", json!({"objects": ["Box", "Ghost"]}))
        .unwrap_err();
    assert_eq!(e.message, "Object(s) not found: Ghost");

    // --- camera.fit: dry run leaves the camera alone; apply writes it; lens mode zooms.
    t.state.dirty = false;
    let fit = t.ok("camera.fit", json!({"objects": ["Box"], "fill": 0.5}));
    assert!(
        !t.state.dirty,
        "a dry-run camera.fit must not mark the session dirty"
    );
    assert_eq!(fit["converged"], true);
    close(&fit["after"]["fill"], 0.5, 1e-5, "fit fill");
    close(
        &fit["after"]["bounds"][0],
        0.5 - 0.5
            * (fit["after"]["bounds"][2].as_f64().unwrap()
                - fit["after"]["bounds"][0].as_f64().unwrap()),
        1e-5,
        "fit centred",
    );
    let cam = t.ok("scene.object_inspect", json!({"name": "Cam"}));
    close(
        &cam["world_matrix"][1][3],
        -10.0,
        1e-5,
        "dry run kept camera",
    );
    let fit = t.ok(
        "camera.fit",
        json!({"objects": ["Box"], "fill": 0.5, "apply": true}),
    );
    assert!(
        t.state.dirty,
        "an applied camera.fit marks the session dirty"
    );
    let cam = t.ok("scene.object_inspect", json!({"name": "Cam"}));
    for i in 0..3 {
        close(
            &cam["world_matrix"][i][3],
            fit["after"]["location"][i].as_f64().unwrap(),
            1e-4,
            "applied location",
        );
    }
    let p = t.ok("camera.project", json!({"objects": ["Box"]}));
    let bb = &p["objects"][0]["bounds"];
    let fill = (bb[2].as_f64().unwrap() - bb[0].as_f64().unwrap())
        .max(bb[3].as_f64().unwrap() - bb[1].as_f64().unwrap());
    assert!(
        (fill - 0.5).abs() < 1e-4,
        "projected fill after apply {fill}"
    );
    let fit = t.ok(
        "camera.fit",
        json!({"objects": ["Box"], "fill": 0.3, "mode": "lens", "apply": true}),
    );
    let lens = t.ok("rna.get", json!({"path": "objects[\"Cam\"].data.lens"}));
    close(
        &lens["value"],
        fit["after"]["lens"].as_f64().unwrap(),
        1e-3,
        "applied lens",
    );
    let p = t.ok("camera.project", json!({"objects": ["Box"]}));
    let bb = &p["objects"][0]["bounds"];
    let fill = (bb[2].as_f64().unwrap() - bb[0].as_f64().unwrap())
        .max(bb[3].as_f64().unwrap() - bb[1].as_f64().unwrap());
    assert!(
        (fill - 0.3).abs() < 1e-4,
        "projected fill after lens fit {fill}"
    );
    // fill_axis width: fill is the share of the frame width, in both modes.
    for mode in ["distance", "lens"] {
        let fit = t.ok(
            "camera.fit",
            json!({"objects": ["Box"], "fill": 0.6, "fill_axis": "width", "mode": mode}),
        );
        assert_eq!(fit["fill_axis"], "width");
        let b = &fit["after"]["bounds"];
        close(
            &json!(b[2].as_f64().unwrap() - b[0].as_f64().unwrap()),
            0.6,
            1e-4,
            "width share after a width fit",
        );
        close(
            &fit["after"]["fill"],
            0.6,
            1e-4,
            "fill reports the width share",
        );
    }
    let e = t
        .call(
            "camera.fit",
            json!({"objects": ["Box"], "fill_axis": "diagonal"}),
        )
        .unwrap_err();
    assert_eq!(e.code, ba_protocol::ErrorCode::ValidationError);

    // --- scene.raycast: Box top face at z=1, Ground plane at z=-3.
    t.ok("object.create", json!({"type": "plane", "name": "Ground", "location": [0.0, 0.0, -3.0], "scale": [20.0, 20.0, 1.0]}));
    let hit = t.ok(
        "scene.raycast",
        json!({"origin": [0.3, 0.2, 10.0], "direction": [0.0, 0.0, -2.0]}),
    );
    assert_eq!(hit["object"], "Box");
    close(&hit["distance"], 9.0, 1e-5, "Box hit distance");
    assert_eq!(hit["location"], json!([0.3, 0.2, 1.0]));
    assert_eq!(hit["normal"], json!([0.0, 0.0, 1.0]));
    let face = t.py("import bpy\nok, loc, no, idx = bpy.data.objects['Box'].ray_cast((0.3, 0.2, 10.0), (0, 0, -1))\nresult = idx");
    assert_eq!(
        hit["face_index"], face,
        "face index matches Object.ray_cast"
    );
    let hit = t.ok(
        "scene.raycast",
        json!({"origin": [0.3, 0.2, 10.0], "direction": [0.0, 0.0, -1.0], "exclude": ["Box"]}),
    );
    assert_eq!(hit["object"], "Ground");
    close(&hit["distance"], 13.0, 1e-5, "Ground hit distance");
    let hit = t.ok(
        "scene.raycast",
        json!({"origin": [0.3, 0.2, 10.0], "direction": [0.0, 0.0, -1.0], "max_distance": 5.0}),
    );
    assert_eq!(hit["hit"], false);
    let hit = t.ok(
        "scene.raycast",
        json!({"origin": [0.3, 0.2, 10.0], "direction": [0.0, 0.0, -1.0], "objects": ["Ground"]}),
    );
    assert_eq!(hit["object"], "Ground");
    assert!(
        t.call(
            "scene.raycast",
            json!({"origin": [0.0, 0.0, 0.0], "direction": [0.0, 0.0, 0.0]})
        )
        .is_err()
    );

    // --- object.drop: onto Ground; a child below the crate is not a surface.
    t.ok("object.create", json!({"type": "cube", "name": "Crate", "location": [5.0, 5.0, 10.0], "scale": [0.5, 0.5, 0.5]}));
    t.ok(
        "object.create",
        json!({"type": "empty", "name": "Peg", "location": [0.0, 0.0, -3.0], "parent": "Crate"}),
    );
    t.ok("object.create", json!({"type": "cube", "name": "PegMesh", "location": [5.0, 5.0, 8.0], "scale": [0.1, 0.1, 0.1], "parent": "Crate"}));
    let d = t.ok("object.drop", json!({"name": "Crate"}));
    assert_eq!(d["moved"], true);
    assert_eq!(d["hit"]["object"], "Ground");
    close(&d["location_after"][2], -2.5, 1e-4, "Crate rests on Ground");
    close(&d["delta"][2], -12.5, 1e-4, "Crate delta");
    let peg = t.ok("scene.object_inspect", json!({"name": "PegMesh"}));
    close(
        &peg["world_matrix"][2][3],
        8.0 - 12.5,
        1e-4,
        "child moved with Crate",
    );
    let d = t.ok("object.drop", json!({"name": "Crate", "offset": 0.25}));
    close(&d["location_after"][2], -2.25, 1e-4, "offset gap");
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "Lost", "location": [100.0, 0.0, 0.0]}),
    );
    let d = t.ok("object.drop", json!({"name": "Lost"}));
    assert_eq!(d["moved"], false);
    close(&d["location_after"][0], 100.0, 1e-9, "unmoved");
    // A 30-degree ramp: aligned drop tilts local +Z onto the ramp normal.
    t.ok("object.create", json!({"type": "plane", "name": "Ramp", "location": [-8.0, 0.0, 0.0], "rotation_degrees": [30.0, 0.0, 0.0], "scale": [3.0, 3.0, 1.0]}));
    t.ok("object.create", json!({"type": "cube", "name": "Tilt", "location": [-8.0, 0.0, 6.0], "scale": [0.2, 0.2, 0.2]}));
    let d = t.ok(
        "object.drop",
        json!({"name": "Tilt", "objects": ["Ramp"], "align_to_normal": true}),
    );
    assert_eq!(d["aligned"], true);
    let n = [0.0, -(30f64.to_radians().sin()), 30f64.to_radians().cos()];
    for i in 0..3 {
        close(&d["hit"]["normal"][i], n[i], 1e-4, "ramp normal");
    }
    let tilt = t.ok("scene.object_inspect", json!({"name": "Tilt"}));
    for i in 0..3 {
        close(
            &tilt["world_matrix"][i][2],
            n[i] * 0.2,
            1e-4,
            "tilted +Z axis",
        );
    }

    // --- scene.overlaps: Inner inside Box, Touch crossing Box, Diag only box-overlapping.
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "Inner", "scale": [0.2, 0.2, 0.2]}),
    );
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "Touch", "location": [1.5, 0.3, 0.2]}),
    );
    t.ok("object.create", json!({"type": "cube", "name": "Diag", "location": [1.9, 1.9, 0.0], "rotation_degrees": [0.0, 0.0, 45.0]}));
    let set = json!(["Box", "Inner", "Touch", "Diag"]);
    let o = t.ok("scene.overlaps", json!({"objects": set}));
    let pair_names = |o: &Value| -> Vec<(String, String)> {
        o["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let (a, b) = (
                    r["a"].as_str().unwrap().to_string(),
                    r["b"].as_str().unwrap().to_string(),
                );
                if a < b { (a, b) } else { (b, a) }
            })
            .collect()
    };
    let aabb = pair_names(&o);
    for want in [("Box", "Inner"), ("Box", "Touch"), ("Box", "Diag")] {
        assert!(
            aabb.contains(&(want.0.into(), want.1.into())),
            "aabb pairs {aabb:?} miss {want:?}"
        );
    }
    let bt = o["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["a"] == "Box" && r["b"] == "Touch")
        .unwrap();
    close(
        &bt["aabb_overlap_volume"],
        0.5 * 1.7 * 1.8,
        1e-5,
        "Box/Touch overlap volume",
    );
    close(
        &bt["aabb_overlap_fraction"],
        0.5 * 1.7 * 1.8 / 8.0,
        1e-5,
        "Box/Touch overlap fraction",
    );
    let o = t.ok("scene.overlaps", json!({"objects": set, "exact": true}));
    let exact = pair_names(&o);
    assert!(exact.contains(&("Box".into(), "Touch".into())), "{exact:?}");
    assert!(exact.contains(&("Box".into(), "Inner".into())), "{exact:?}");
    assert!(!exact.contains(&("Box".into(), "Diag".into())), "{exact:?}");
    for r in o["pairs"].as_array().unwrap() {
        if r["b"] == "Inner" {
            assert_eq!(r["contained"], "b_in_a");
            assert_eq!(r["intersecting_tris"], 0);
        }
        if r["b"] == "Touch" {
            assert!(r["intersecting_tris"].as_u64().unwrap() > 0);
            close(
                &r["intersection"]["min"][0],
                0.5,
                1e-4,
                "intersection x min",
            );
            close(
                &r["intersection"]["max"][0],
                1.0,
                1e-4,
                "intersection x max",
            );
        }
    }
    let o = t.ok(
        "scene.overlaps",
        json!({"objects": ["Touch"], "against": ["Box", "Diag"], "exact": true}),
    );
    let names = pair_names(&o);
    assert!(names.contains(&("Box".into(), "Touch".into())), "{names:?}");
    assert!(
        o["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["a"] == "Touch" || r["b"] == "Touch")
    );
    // Box is keyed to x=6 at frame 11, away from Touch (keys need script.run).
    #[cfg(feature = "script")]
    {
        let o = t.ok(
            "scene.overlaps",
            json!({"objects": ["Box", "Touch"], "frame": 11, "exact": true}),
        );
        assert_eq!(o["overlap_count"], 0);
        assert!(o.get("gaps").is_none());
    }
    // gap: non-overlapping checked pairs with their bounding-box distance, nearest first; in
    // exact mode a box-overlapping pair whose meshes do not intersect is at 0.
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "GapA", "location": [20.0, 0.0, 0.0]}),
    );
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "GapB", "location": [23.0, 4.0, 0.0]}),
    );
    let o = t.ok(
        "scene.overlaps",
        json!({"objects": ["GapA", "GapB", "Touch"], "gap": true}),
    );
    assert_eq!(o["overlap_count"], 0);
    let gaps = o["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 3, "{o}");
    assert_eq!(
        (gaps[0]["a"].as_str(), gaps[0]["b"].as_str()),
        (Some("GapA"), Some("GapB"))
    );
    close(
        &gaps[0]["distance"],
        5f64.sqrt(),
        1e-5,
        "GapA/GapB box distance",
    );
    assert!(gaps[1]["distance"].as_f64() <= gaps[2]["distance"].as_f64());
    let o = t.ok(
        "scene.overlaps",
        json!({"objects": ["Box", "Diag", "GapA"], "gap": true, "exact": true, "limit": 1}),
    );
    assert_eq!(o["overlap_count"], 0, "{o}");
    assert_eq!(
        o["gaps"],
        json!([{"a": "Box", "b": "Diag", "distance": 0.0}]),
        "{o}"
    );
    t.ok("object.delete", json!({"objects": ["GapA", "GapB"]}));

    // --- A floor crossing the near plane: camera 2 m above a 200 m plane, looking along it.
    // Bounds and exact agree (the near-plane crossings of the mesh edges count), the floor
    // covers the frame below its far edge, and visible_fraction is taken over view angles.
    t.ok(
        "camera.configure",
        json!({"name": "FloorCam", "location": [0.0, 0.0, 2.0], "look_at": [0.0, 100.0, 2.0], "lens": 50.0, "set_active": false})
    );
    t.ok(
        "object.create",
        json!({"type": "plane", "name": "Floor", "params": {"size": 200.0}}),
    );
    let hy = 0.36 * 540.0 / 960.0;
    let v1 = 0.5 - 0.02 / (2.0 * hy);
    let across = f64::atan(0.36) / f64::atan(1000.0);
    let up = (f64::atan(-0.02) - f64::atan(-hy)) / (f64::atan(-0.02) - f64::atan(-20.0));
    for exact in [false, true] {
        let p = t.ok(
            "camera.project",
            json!({"camera": "FloorCam", "objects": ["Floor"], "exact": exact}),
        );
        let f = &p["objects"][0];
        let what = if exact { "exact" } else { "bounds" };
        assert_eq!(f["clipped"], json!(["near"]), "{what}");
        assert!(
            f["note"]
                .as_str()
                .unwrap()
                .starts_with("Crosses the near plane"),
            "{what}: {f}"
        );
        assert_eq!(f["in_frame"], true, "{what}");
        close(&f["bounds"][3], v1, 1e-5, &format!("{what} far edge"));
        close(&f["frame_coverage"], v1, 1e-5, &format!("{what} coverage"));
        close(
            &f["visible_fraction"],
            across * up,
            1e-5,
            &format!("{what} visible"),
        );
    }
    // Range summaries carry the note too; rows in front of the camera do not.
    let p = t.ok(
        "camera.project",
        json!({"camera": "FloorCam", "objects": ["Floor"], "frame_start": 1, "frame_end": 2}),
    );
    assert!(p["objects"][0]["note"].is_string(), "{p}");
    for frames in [json!({}), json!({"frame_start": 1, "frame_end": 2})] {
        let mut params = json!({"camera": "Cam", "objects": ["Box"]});
        params
            .as_object_mut()
            .unwrap()
            .extend(frames.as_object().unwrap().clone());
        let p = t.ok("camera.project", params);
        assert_eq!(p["objects"][0]["clipped"], json!([]), "{p}");
        assert!(p["objects"][0].get("note").is_none(), "{p}");
    }
    t.ok("object.delete", json!({"objects": ["Floor", "FloorCam"]}));

    // --- Latency (warm, median of 25 runs).
    let objects = vis_names(&t.eng);
    t.lat("camera.project", json!({"objects": ["Box", "Edge"]}));
    t.lat("camera.project", json!({"objects": ["Box"], "exact": true}));
    t.lat(
        "camera.project",
        json!({"objects": ["Box"], "frame_start": 1, "frame_end": 11}),
    );
    t.lat("camera.project", json!({}));
    t.lat("camera.fit", json!({"objects": ["Box"]}));
    t.lat(
        "scene.raycast",
        json!({"origin": [0.3, 0.2, 10.0], "direction": [0.0, 0.0, -1.0]}),
    );
    t.lat("object.drop", json!({"name": "Crate"}));
    t.lat("scene.overlaps", json!({}));
    t.lat("scene.overlaps", json!({"objects": objects, "exact": true}));
}

fn vis_names(eng: &BlenderEngine) -> Vec<String> {
    let raw = eng.scene_inspect_json().unwrap();
    let v: Value = serde_json::from_str(&raw).unwrap();
    v["objects"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|o| o["name"].as_str().map(str::to_string))
                .filter(|n| n != "Cam" && n != "Peg")
                .collect()
        })
        .unwrap_or_default()
}
