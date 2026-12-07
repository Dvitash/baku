//! RS-06 integration test: scene/object/mesh handlers, single in-process Blender init.

use ba_commands::{CommandContext, HandlerFn, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::time::Instant;

struct Harness {
    eng: BlenderEngine,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl Harness {
    fn new() -> Self {
        // GPU-free init: these tests never render.
        let eng = BlenderEngine::init_default(false).expect("ba_init failed");
        eng.file_reset(320, 180, 4, 24).expect("file_reset failed");
        Self {
            eng,
            specs: SpecRegistry::load_all(),
            state: SessionState::new("test-rs06"),
            cfg: BaConfig::default(),
        }
    }

    fn call(&mut self, f: HandlerFn, params: Value) -> Result<Value, CommandError> {
        let mut ctx = CommandContext {
            engine: &self.eng,
            state: &mut self.state,
            config: &mut self.cfg,
            registry: &self.specs,
            registered_commands: &[],
        };
        let result = f(&mut ctx, &params);
        // Handlers are called and the scene read without dispatch: evaluate what they left
        // pending, as the next dispatched command would.
        ba_commands::eval::flush(&self.eng, &mut self.state)?;
        result
    }

    fn ok(&mut self, f: HandlerFn, params: Value) -> Value {
        self.call(f, params).expect("handler failed")
    }

    fn err(&mut self, f: HandlerFn, params: Value) -> CommandError {
        self.call(f, params)
            .expect_err("handler unexpectedly succeeded")
    }

    fn object_type(&self, name: &str) -> Option<String> {
        self.eng
            .rna_get_json(&format!("objects[\"{name}\"].type"))
            .ok()
            .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
    }

    fn matrix_world(&self, name: &str) -> [[f64; 4]; 4] {
        let raw = self
            .eng
            .rna_get_json(&format!("objects[\"{name}\"].matrix_world"))
            .expect("matrix_world");
        let vals: Vec<f64> = serde_json::from_str(&raw).unwrap();
        let mut m = [[0.0f64; 4]; 4];
        for r in 0..4 {
            for c in 0..4 {
                m[r][c] = vals[c * 4 + r];
            }
        }
        m
    }

    fn scene_frame(&mut self) -> i64 {
        self.ok(
            ba_commands::handlers::scene::handle_inspect,
            json!({"compact": true}),
        )["frame_current"]
            .as_i64()
            .unwrap()
    }
}

fn close(a: f64, b: f64, eps: f64) -> bool {
    (a - b).abs() <= eps
}

fn assert_vec3(value: &Value, expected: [f64; 3], eps: f64) {
    let arr = value.as_array().expect("expected array");
    assert_eq!(arr.len(), 3);
    for (i, e) in expected.iter().enumerate() {
        let got = arr[i].as_f64().unwrap();
        assert!(
            close(got, *e, eps),
            "component {i}: got {got}, want {e} ({value})"
        );
    }
}

fn issue_codes(value: &Value) -> Vec<String> {
    value["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["code"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn rs06_scene_objects_mesh() {
    use ba_commands::handlers::{mesh, objects, scene};

    let mut h = Harness::new();

    // Registered commands
    let names = HandlerRegistry::new().names();
    for expected in [
        "scene.inspect",
        "scene.object_inspect",
        "scene.validate",
        "object.create",
        "object.transform",
        "object.set",
        "object.delete",
        "object.duplicate",
        "object.join",
        "mesh.from_data",
        "mesh.bmesh_ops",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing handler {expected}"
        );
    }

    // Empty scene: no camera is an error.
    let v = h.ok(scene::handle_validate, json!({}));
    assert_eq!(v["ok"], false);
    assert!(issue_codes(&v).contains(&"missing_camera".to_string()));

    // --- object.create -----------------------------------------------------
    let cube = h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "C1"}),
    );
    assert_eq!(cube["name"], "C1");
    assert_eq!(cube["type"], "MESH");
    assert_eq!(cube["primitive"], "cube");
    assert_eq!(cube["vertices"], 8);
    assert_eq!(cube["polygons"], 6);
    assert_eq!(cube["smooth"], false);
    assert_eq!(cube["collection"], "Scene Collection");

    let conflict = h.err(
        objects::handle_create,
        json!({"type": "cube", "name": "C1"}),
    );
    assert_eq!(conflict.code, ErrorCode::InvalidState);
    assert!(conflict.fix_hint.is_some());

    let cam = h.ok(
        objects::handle_create,
        json!({"type": "camera", "name": "Cam", "location": [0, -6, 2],
               "params": {"lens": 85.0, "camera_type": "PERSP"}}),
    );
    assert_eq!(cam["type"], "CAMERA");
    assert_eq!(
        serde_json::from_str::<f64>(&h.eng.rna_get_json("objects[\"Cam\"].data.lens").unwrap())
            .unwrap(),
        85.0
    );
    assert_eq!(
        h.eng.rna_get_json("scene.camera").unwrap(),
        "\"Cam\"",
        "creating the first camera binds the scene camera"
    );

    let light = h.ok(
        objects::handle_create,
        json!({"type": "light", "name": "Key", "location": [3, -3, 4],
               "params": {"light_type": "AREA", "energy": 500.0, "size": 2.0,
                          "color": [1.0, 0.5, 0.25]}}),
    );
    assert_eq!(light["type"], "LIGHT");
    assert_eq!(
        h.eng.rna_get_json("objects[\"Key\"].data.type").unwrap(),
        "\"AREA\""
    );
    assert_eq!(
        serde_json::from_str::<f64>(&h.eng.rna_get_json("objects[\"Key\"].data.energy").unwrap())
            .unwrap(),
        500.0
    );

    let empty = h.ok(
        objects::handle_create,
        json!({"type": "empty", "name": "P", "location": [5.0, 0.0, 0.0],
               "params": {"empty_display_type": "SPHERE", "empty_display_size": 0.5}}),
    );
    assert_eq!(empty["type"], "EMPTY");

    let sphere = h.ok(
        objects::handle_create,
        json!({"type": "uv_sphere", "name": "S1", "smooth": true,
               "params": {"segments": 32, "rings": 16, "radius": 1.0}}),
    );
    assert_eq!(sphere["vertices"], 482);
    assert_eq!(sphere["polygons"], 512);
    assert_eq!(sphere["smooth"], true);

    let torus = h.ok(
        objects::handle_create,
        json!({"type": "torus", "name": "T1",
               "params": {"segments": 12, "rings": 6, "major_radius": 1.0, "minor_radius": 0.25}}),
    );
    assert_eq!(torus["vertices"], 72);
    assert_eq!(torus["polygons"], 72);

    let ico = h.ok(
        objects::handle_create,
        json!({"type": "ico_sphere", "name": "I1", "params": {"subdivisions": 2}}),
    );
    assert_eq!(ico["vertices"], 42);
    assert_eq!(ico["polygons"], 80);

    let text = h.ok(
        objects::handle_create,
        json!({"type": "text", "name": "Txt", "params": {"text": "hello", "size": 2.0, "align_x": "CENTER"}}),
    );
    assert_eq!(text["type"], "FONT");
    assert_eq!(
        h.eng.rna_get_json("objects[\"Txt\"].data.body").unwrap(),
        "\"hello\""
    );

    let curve = h.ok(
        objects::handle_create,
        json!({"type": "curve", "name": "Crv",
               "params": {"points": [[0, 0, 0], [1, 0, 0], [1, 1, 0]], "cyclic": false}}),
    );
    assert_eq!(curve["type"], "CURVE");

    let monkey = h.ok(
        objects::handle_create,
        json!({"type": "monkey", "name": "Suz", "params": {"size": 2.0}}),
    );
    assert_eq!(monkey["vertices"], 507);
    assert_eq!(monkey["polygons"], 500);

    // Parent compensation at creation: requested transform stays the world transform.
    let kid_at = h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "Kid0", "location": [1.0, 2.0, 3.0], "parent": "P"}),
    );
    assert_eq!(kid_at["parent"], "P");
    assert_vec3(&kid_at["location"], [1.0, 2.0, 3.0], 1e-5);

    // Empty vertex list is rejected by the handler (schema also enforces minItems).
    let empty_verts = h.err(
        objects::handle_create,
        json!({"type": "mesh", "name": "Ghost", "params": {"vertices": []}}),
    );
    assert_eq!(empty_verts.code, ErrorCode::ValidationError);

    // --- object.transform --------------------------------------------------
    let moved = h.ok(
        objects::handle_transform,
        json!({"name": "C1", "location": [1.0, 2.0, 3.0]}),
    );
    assert_vec3(&moved["location"], [1.0, 2.0, 3.0], 1e-5);

    let delta = h.ok(
        objects::handle_transform,
        json!({"name": "C1", "location": [1.0, 0.0, 0.0], "delta": true}),
    );
    assert_vec3(&delta["location"], [2.0, 2.0, 3.0], 1e-5);

    let rot = h.ok(
        objects::handle_transform,
        json!({"name": "C1", "rotation_degrees": [0.0, 0.0, 90.0]}),
    );
    assert_vec3(
        &rot["rotation_euler"],
        [0.0, 0.0, std::f64::consts::FRAC_PI_2],
        1e-5,
    );
    assert_eq!(rot["rotation_mode"], "XYZ");

    let both = h.err(
        objects::handle_transform,
        json!({"name": "C1", "rotation_euler": [0, 0, 0], "rotation_degrees": [0, 0, 0]}),
    );
    assert_eq!(both.code, ErrorCode::ValidationError);

    // look_at: local -Z points at the target (world matrix column 2 = -target dir).
    h.ok(
        objects::handle_transform,
        json!({"name": "Cam", "location": [0.0, 0.0, 0.0]}),
    );
    h.ok(
        objects::handle_transform,
        json!({"name": "Cam", "look_at": [0.0, 0.0, 1.0], "track_axis": "-Z", "up_axis": "Y"}),
    );
    let m = h.matrix_world("Cam");
    let local_z = [m[0][2], m[1][2], m[2][2]];
    assert_vec3(&json!(local_z), [0.0, 0.0, -1.0], 1e-5);
    let local_minus_z = [-local_z[0], -local_z[1], -local_z[2]];
    assert_vec3(&json!(local_minus_z), [0.0, 0.0, 1.0], 1e-5);

    // apply_transform bakes the transform into the mesh.
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "Bake", "location": [1.0, 2.0, 3.0]}),
    );
    let baked = h.ok(
        objects::handle_transform,
        json!({"name": "Bake", "rotation_degrees": [0.0, 0.0, 90.0], "apply_transform": true}),
    );
    assert_eq!(baked["applied"], true);
    assert_vec3(&baked["location"], [0.0, 0.0, 0.0], 1e-5);
    let inspected = h.ok(scene::handle_object_inspect, json!({"name": "Bake"}));
    assert_vec3(&inspected["world_bbox"]["center"], [1.0, 2.0, 3.0], 1e-4);
    assert_vec3(
        &inspected["world_bbox"]["dimensions"],
        [2.0, 2.0, 2.0],
        1e-4,
    );

    // --- object.set --------------------------------------------------------
    let renamed = h.ok(
        objects::handle_set,
        json!({"name": "C1", "new_name": "C1x", "hide_render": true}),
    );
    assert_eq!(renamed["name"], "C1x");
    assert_eq!(renamed["hide_render"], true);
    assert_eq!(
        h.eng.rna_get_json("objects[\"C1x\"].hide_render").unwrap(),
        "true"
    );

    let props = h.ok(
        objects::handle_set,
        json!({"name": "C1x", "custom_props": {
            "jaw_open": 0.5,
            "rig": {"value": 1.0, "min": 0.0, "max": 2.0, "description": "ctrl"},
            "label": "hero",
            "flag": true,
            "gone": null
        }}),
    );
    assert_eq!(props["name"], "C1x");
    let detail = h.ok(scene::handle_object_inspect, json!({"name": "C1x"}));
    let cps = &detail["custom_props"];
    assert_eq!(cps["jaw_open"]["value"], 0.5);
    assert_eq!(cps["rig"]["value"], 1.0);
    assert_eq!(cps["rig"]["min"], 0.0);
    assert_eq!(cps["rig"]["max"], 2.0);
    assert_eq!(cps["rig"]["description"], "ctrl");
    assert_eq!(cps["label"]["value"], "hero");
    assert_eq!(cps["flag"]["value"], true);
    assert!(cps.get("gone").is_none());

    let bad_meta = h.err(
        objects::handle_set,
        json!({"name": "C1x", "custom_props": {"x": {"value": 1.0, "bogus": 2.0}}}),
    );
    assert_eq!(bad_meta.code, ErrorCode::ValidationError);

    // Keep-transform parenting and unparenting.
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "Kid", "location": [1.0, 2.0, 3.0]}),
    );
    h.ok(objects::handle_set, json!({"name": "Kid", "parent": "P"}));
    let kid = h.ok(scene::handle_object_inspect, json!({"name": "Kid"}));
    assert_eq!(kid["parent"], "P");
    assert_vec3(&kid["world_bbox"]["center"], [1.0, 2.0, 3.0], 1e-4);
    h.ok(objects::handle_set, json!({"name": "Kid", "parent": null}));
    let kid = h.ok(scene::handle_object_inspect, json!({"name": "Kid"}));
    assert_eq!(kid["parent"], Value::Null);
    assert_vec3(&kid["world_bbox"]["center"], [1.0, 2.0, 3.0], 1e-4);

    // Cycle rejection.
    h.ok(
        objects::handle_create,
        json!({"type": "empty", "name": "A"}),
    );
    h.ok(
        objects::handle_create,
        json!({"type": "empty", "name": "B"}),
    );
    h.ok(objects::handle_set, json!({"name": "A", "parent": "B"}));
    let cycle = h.err(objects::handle_set, json!({"name": "B", "parent": "A"}));
    assert_eq!(cycle.code, ErrorCode::InvalidState);
    assert!(cycle.message.contains("cycle"));

    // --- object.duplicate --------------------------------------------------
    let deep = h.ok(
        objects::handle_duplicate,
        json!({"name": "S1", "new_name": "S1_deep", "offset": [2.0, 0.0, 0.0]}),
    );
    assert_eq!(deep["linked"], false);
    assert_eq!(deep["vertices"], 482);
    assert_vec3(&deep["location"], [2.0, 0.0, 0.0], 1e-5);
    let source_data = h.eng.rna_get_json("objects[\"S1\"].data.name").unwrap();
    let deep_data = h
        .eng
        .rna_get_json("objects[\"S1_deep\"].data.name")
        .unwrap();
    assert_ne!(source_data, deep_data);

    let linked = h.ok(
        objects::handle_duplicate,
        json!({"name": "S1", "new_name": "S1_link", "linked": true}),
    );
    assert_eq!(linked["linked"], true);
    let link_data = h
        .eng
        .rna_get_json("objects[\"S1_link\"].data.name")
        .unwrap();
    assert_eq!(source_data, link_data);
    let dup_conflict = h.err(
        objects::handle_duplicate,
        json!({"name": "S1", "new_name": "S1_deep"}),
    );
    assert_eq!(dup_conflict.code, ErrorCode::InvalidState);

    // --- object.join -------------------------------------------------------
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "Body"}),
    );
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "Arm", "location": [3.0, 0.0, 0.0]}),
    );
    let joined = h.ok(
        objects::handle_join,
        json!({"name": "Body", "objects": ["Arm"]}),
    );
    assert_eq!(joined["vertices"], 16);
    assert_eq!(joined["polygons"], 12);
    assert_eq!(joined["removed_sources"], true);
    assert!(h.object_type("Arm").is_none());
    let join_missing = h.err(
        objects::handle_join,
        json!({"name": "Body", "objects": ["Nope"]}),
    );
    assert_eq!(join_missing.code, ErrorCode::NotFound);
    let join_bad_target = h.err(
        objects::handle_join,
        json!({"name": "Key", "objects": ["Body"]}),
    );
    assert_eq!(join_bad_target.code, ErrorCode::InvalidState);

    // --- mesh.from_data ---------------------------------------------------
    let pyramid = h.ok(
        mesh::handle_from_data,
        json!({"name": "Pyr",
               "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0], [0, 0, 1.5]],
               "faces": [[0, 1, 2, 3], [0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]]}),
    );
    assert_eq!(pyramid["vertices"], 5);
    assert_eq!(pyramid["polygons"], 5);
    assert_eq!(pyramid["edges"], 8);
    assert_eq!(pyramid["created"], true);
    assert_vec3(&pyramid["bbox"]["dimensions"], [2.0, 2.0, 1.5], 1e-5);

    let quad = h.ok(
        mesh::handle_from_data,
        json!({"object": "Pyr",
               "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0]],
               "faces": [[0, 1, 2, 3]],
               "uvs": [[0, 0], [1, 0], [1, 1], [0, 1]]}),
    );
    assert_eq!(quad["vertices"], 4);
    assert_eq!(quad["polygons"], 1);
    assert_eq!(quad["uvs"], 4);
    assert_eq!(quad["created"], false);
    let quad_i = h.ok(scene::handle_object_inspect, json!({"name": "Pyr"}));
    assert_eq!(quad_i["mesh"]["has_uv"], true);

    let wire = h.ok(
        mesh::handle_from_data,
        json!({"name": "Wire", "vertices": [[0, 0, 0], [1, 0, 0]], "edges": [[0, 1]]}),
    );
    assert_eq!(wire["vertices"], 2);
    assert_eq!(wire["edges"], 1);
    assert_eq!(wire["created"], true);

    let bad_face = h.err(
        mesh::handle_from_data,
        json!({"name": "Bad", "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0]], "faces": [[0, 1, 9]]}),
    );
    assert_eq!(bad_face.code, ErrorCode::ValidationError);
    let bad_uv = h.err(
        mesh::handle_from_data,
        json!({"name": "Bad2", "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0]], "faces": [[0, 1, 2]], "uvs": [[0, 0]]}),
    );
    assert_eq!(bad_uv.code, ErrorCode::ValidationError);

    // --- mesh.bmesh_ops ---------------------------------------------------
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "BM"}),
    );
    let sub = h.ok(
        mesh::handle_bmesh_ops,
        json!({"object": "BM", "ops": [{"op": "subdivide", "cuts": 1}]}),
    );
    assert_eq!(sub["polygons"], 24);
    assert_eq!(sub["vertices"], 26);
    assert_eq!(sub["ops_applied"], json!(["subdivide"]));
    let tri = h.ok(
        mesh::handle_bmesh_ops,
        json!({"object": "BM", "ops": [{"op": "triangulate"}]}),
    );
    assert_eq!(tri["polygons"], 48);
    let smoothed = h.ok(
        mesh::handle_bmesh_ops,
        json!({"object": "BM", "ops": [{"op": "set_smooth_shading", "smooth": true}]}),
    );
    assert_eq!(smoothed["polygons"], 48);
    let noisy = h.ok(
        mesh::handle_bmesh_ops,
        json!({"object": "S1", "ops": [{"op": "noise_displace", "strength": 0.05, "scale": 2.0, "seed": 3}]}),
    );
    assert_eq!(noisy["vertices"], 482);
    let unknown = h.err(
        mesh::handle_bmesh_ops,
        json!({"object": "BM", "ops": [{"op": "explode"}]}),
    );
    assert_eq!(unknown.code, ErrorCode::ValidationError);
    assert!(unknown.message.contains("Unknown bmesh op"));

    // --- extra coverage: collections, quaternions, shared data, purge -----
    let moved = h.ok(
        objects::handle_set,
        json!({"name": "Kid", "collection": "CollA"}),
    );
    assert!(
        moved["collections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "CollA"),
        "expected CollA in {:?}",
        moved["collections"]
    );
    let inc = h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "InColl", "collection": "CollB"}),
    );
    assert_eq!(inc["collection"], "CollB");
    let with_collections = h.ok(scene::handle_inspect, json!({}));
    let roots = with_collections["collections"].as_array().unwrap();
    let scene_collection = roots
        .iter()
        .find(|c| c["name"] == "Scene Collection")
        .expect("master collection");
    let coll_a = scene_collection["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "CollA")
        .unwrap_or_else(|| panic!("CollA under the scene collection: {scene_collection}"));
    assert!(
        coll_a["names"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|names| names.as_array().unwrap())
            .any(|o| o == "Kid"),
        "{coll_a}"
    );

    // Quaternion-mode rotations are computed in Rust and written through RNA.
    h.ok(
        objects::handle_create,
        json!({"type": "empty", "name": "Q"}),
    );
    h.eng
        .rna_set_str("objects[\"Q\"].rotation_mode", "QUATERNION")
        .unwrap();
    h.eng
        .rna_set_f32_array("objects[\"Q\"].rotation_quaternion", &[1.0, 0.0, 0.0, 0.0])
        .unwrap();
    let qres = h.ok(
        objects::handle_transform,
        json!({"name": "Q", "rotation_degrees": [0.0, 0.0, 90.0]}),
    );
    assert_eq!(qres["rotation_mode"], "QUATERNION");
    let qraw = h
        .eng
        .rna_get_json("objects[\"Q\"].rotation_quaternion")
        .unwrap();
    let qv: Vec<f64> = serde_json::from_str(&qraw).unwrap();
    assert!(
        close(qv[0], std::f64::consts::FRAC_1_SQRT_2, 1e-5),
        "{qv:?}"
    );
    assert!(
        close(qv[3], std::f64::consts::FRAC_1_SQRT_2, 1e-5),
        "{qv:?}"
    );

    // Replacing one user of shared mesh data replaces the shared datablock in place, so
    // every linked user sees the new geometry (on a copy: S1 stays a sphere below).
    h.ok(
        objects::handle_duplicate,
        json!({"name": "S1_deep", "new_name": "S1_deep_link", "linked": true}),
    );
    let shared_before = h.ok(scene::handle_object_inspect, json!({"name": "S1_deep"}));
    assert_eq!(shared_before["mesh"]["vertices"], 482);
    h.ok(
        mesh::handle_from_data,
        json!({"object": "S1_deep_link",
               "vertices": [[0, 0, 0], [1, 0, 0], [1, 1, 0], [0, 1, 0]],
               "faces": [[0, 1, 2, 3]]}),
    );
    let shared_after = h.ok(scene::handle_object_inspect, json!({"name": "S1_deep"}));
    assert_eq!(shared_after["mesh"]["vertices"], 4);
    let link_after = h.ok(
        scene::handle_object_inspect,
        json!({"name": "S1_deep_link"}),
    );
    assert_eq!(link_after["mesh"]["vertices"], 4);
    assert_eq!(link_after["data"], shared_after["data"]);

    // Non-mesh guards.
    let smooth_light = h.err(objects::handle_set, json!({"name": "Key", "smooth": true}));
    assert_eq!(smooth_light.code, ErrorCode::InvalidState);
    let bake_light = h.err(
        objects::handle_transform,
        json!({"name": "Key", "apply_transform": true}),
    );
    assert_eq!(bake_light.code, ErrorCode::InvalidState);

    // Orphan purge path (adapter), after deleting an object with private mesh data.
    let purged = h.ok(
        objects::handle_delete,
        json!({"name": "S1_deep", "purge_orphans": true}),
    );
    assert_eq!(purged["count"], 1);
    assert!(purged["purged"].as_u64().is_some());

    // --- scene.inspect ----------------------------------------------------
    let full = h.ok(scene::handle_inspect, json!({"detail": true}));
    assert_eq!(full["camera"], "Cam");
    assert!(full["objects"].as_array().unwrap().len() >= 10);
    assert!(full["objects_total"].as_u64().unwrap() >= 10);
    let cam_row = full["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == "Cam")
        .unwrap();
    assert_eq!(cam_row["type"], "CAMERA");
    assert!(cam_row["materials"].is_array());

    let filtered = h.ok(scene::handle_inspect, json!({"type_filter": "light"}));
    let rows = filtered["objects"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["type"] == "LIGHT"));
    assert!(rows.iter().any(|r| r["name"] == "Key"));

    let prefixed = h.ok(
        scene::handle_inspect,
        json!({"name_prefix": "Bake", "limit": 1}),
    );
    assert_eq!(prefixed["objects"].as_array().unwrap().len(), 1);
    assert_eq!(prefixed["objects"][0]["name"], "Bake");

    let bounded = h.ok(
        scene::handle_inspect,
        json!({"include_bounds": true, "name_prefix": "Bake"}),
    );
    let bake_row = &bounded["objects"][0];
    assert_eq!(
        bake_row["world_bbox"]["corners"].as_array().unwrap().len(),
        8
    );
    assert_vec3(&bake_row["world_bbox"]["dimensions"], [2.0, 2.0, 2.0], 1e-4);

    h.eng
        .python_exec("import bpy\nbpy.data.materials.new('Matte Mat')\nresult = {'ok': True}")
        .unwrap();
    let compact = h.ok(scene::handle_inspect, json!({"compact": true}));
    assert_eq!(compact["compact"], true);
    let compact_row = &compact["objects"][0];
    assert!(compact_row.get("modifiers_count").is_some());
    assert!(compact_row.get("modifiers").is_none());
    assert!(
        compact["materials"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "Matte Mat"),
        "digest material scan failed: {:?}",
        compact["materials"]
    );
    let compact_bounds = h.ok(
        scene::handle_inspect,
        json!({"compact": true, "include_bounds": true, "name_prefix": "Bake"}),
    );
    assert_eq!(
        compact_bounds["objects"][0]["world_bbox"]["corners"]
            .as_array()
            .unwrap()
            .len(),
        8
    );

    // --- scene.object_inspect --------------------------------------------
    let sphere_info = h.ok(scene::handle_object_inspect, json!({"name": "S1"}));
    assert_eq!(sphere_info["mesh"]["vertices"], 482);
    assert_eq!(sphere_info["mesh"]["edges"], 992);
    assert_eq!(sphere_info["mesh"]["polygons"], 512);
    assert_eq!(sphere_info["transform"]["rotation_mode"], "XYZ");
    assert_eq!(sphere_info["world_matrix"].as_array().unwrap().len(), 4);
    assert_eq!(
        sphere_info["world_bbox"]["corners"]
            .as_array()
            .unwrap()
            .len(),
        8
    );
    assert!(sphere_info["drivers"].as_array().unwrap().is_empty());

    h.eng.scene_set_frame(7).unwrap();
    let at3 = h.ok(
        scene::handle_object_inspect,
        json!({"name": "S1", "frame": 3}),
    );
    assert_eq!(at3["frame"], 3);
    assert_eq!(
        h.scene_frame(),
        7,
        "object_inspect must restore the scene frame"
    );
    h.eng.scene_set_frame(1).unwrap();

    let missing = h.err(scene::handle_object_inspect, json!({"name": "Nope"}));
    assert_eq!(missing.code, ErrorCode::NotFound);

    // --- scene.validate ---------------------------------------------------
    // Zero-scale, zero-energy light, empty mesh and missing image checks.
    h.ok(
        objects::handle_transform,
        json!({"name": "Kid", "scale": [1.0, 0.0, 1.0]}),
    );
    let dead = h.ok(
        objects::handle_create,
        json!({"type": "light", "name": "Dead", "params": {"light_type": "POINT", "energy": 0.0}}),
    );
    assert_eq!(dead["type"], "LIGHT");
    h.eng
        .object_create("MESH", "NoGeo")
        .expect("empty mesh object");
    let no_geo = h.ok(scene::handle_object_inspect, json!({"name": "NoGeo"}));
    assert_eq!(no_geo["mesh"]["vertices"], 0);
    assert_eq!(no_geo["mesh"]["polygons"], 0);
    // Test-only setup of a missing image datablock.
    h.eng
        .python_exec(
            "import bpy\nimg = bpy.data.images.new('MissingImg', 8, 8)\nimg.filepath = '/nonexistent/rs06_missing.png'\nimg.source = 'FILE'\nresult = {'ok': True}",
        )
        .unwrap();
    let report = h.ok(scene::handle_validate, json!({}));
    assert_eq!(
        report["ok"], true,
        "warnings must not fail validation: {report}"
    );
    assert_eq!(report["error_count"], 0);
    // Zero scale is a note, not a warning: it is a common way to hide an object.
    let zero = report["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["code"] == "zero_scale")
        .expect("zero_scale note");
    assert_eq!(zero["severity"], "info", "{zero}");
    assert_eq!(zero["object"], "Kid");
    assert!(
        zero["message"].as_str().unwrap().contains("hide_render"),
        "{zero}"
    );
    // Info notes: the zero-scale object plus render-visible objects without a material.
    let infos: Vec<&Value> = report["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["severity"] == "info")
        .collect();
    assert_eq!(report["info_count"], infos.len(), "{report}");
    assert!(
        infos
            .iter()
            .all(|i| i["code"] == "zero_scale" || i["code"] == "no_material"),
        "{report}"
    );
    let codes = issue_codes(&report);
    for expected in [
        "zero_scale",
        "zero_energy_light",
        "empty_mesh",
        "missing_image",
    ] {
        assert!(
            codes.contains(&expected.to_string()),
            "missing {expected} in {codes:?}"
        );
    }

    // --- delete -----------------------------------------------------------
    let deleted = h.ok(
        objects::handle_delete,
        json!({"name": "Suz", "objects": ["Suz", "Txt"]}),
    );
    assert_eq!(deleted["count"], 2);
    assert_eq!(deleted["purged"], 0);
    assert!(h.object_type("Suz").is_none());
    let del_missing = h.err(objects::handle_delete, json!({"name": "Nope"}));
    assert_eq!(del_missing.code, ErrorCode::NotFound);

    // --- optional external scene performance (BA_TEST_SCENE; no render, GPU-free) ---
    if let Some(scene) = std::env::var_os("BA_TEST_SCENE")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
    {
        let t = Instant::now();
        let count = h.eng.file_open(&scene, false).expect("open BA_TEST_SCENE");
        let open_ms = t.elapsed().as_secs_f64() * 1000.0;
        assert!(count > 0, "BA_TEST_SCENE has no objects");
        let count = count as usize;

        // Warm up first-call JSON/bridge costs before measuring steady-state latency.
        let compact = h.ok(scene::handle_inspect, json!({"compact": true}));
        let first = compact["objects"][0]["name"]
            .as_str()
            .expect("first object name")
            .to_string();
        let _ = h.ok(scene::handle_inspect, json!({"detail": true}));
        let _ = h.ok(scene::handle_object_inspect, json!({"name": first}));
        let _ = h.ok(scene::handle_validate, json!({}));

        let t = Instant::now();
        let mut compact_objs = 0;
        for _ in 0..10 {
            let v = h.ok(scene::handle_inspect, json!({"compact": true}));
            compact_objs = v["objects"].as_array().unwrap().len();
        }
        let compact_ms = t.elapsed().as_secs_f64() * 1000.0 / 10.0;
        assert_eq!(compact_objs, count);

        let t = Instant::now();
        let mut full = Value::Null;
        for _ in 0..5 {
            full = h.ok(scene::handle_inspect, json!({"detail": true}));
        }
        let full_ms = t.elapsed().as_secs_f64() * 1000.0 / 5.0;
        assert_eq!(full["objects"].as_array().unwrap().len(), count);
        assert_eq!(full["objects_total"], count);
        assert!(!full["collections"].as_array().unwrap().is_empty());

        let t = Instant::now();
        let mut bounded = Value::Null;
        for _ in 0..3 {
            bounded = h.ok(
                scene::handle_inspect,
                json!({"include_bounds": true, "limit": 12}),
            );
        }
        let bounds_ms = t.elapsed().as_secs_f64() * 1000.0 / 3.0;
        assert_eq!(bounded["objects"].as_array().unwrap().len(), count.min(12));

        let t = Instant::now();
        let mut one = Value::Null;
        for _ in 0..5 {
            one = h.ok(scene::handle_object_inspect, json!({"name": first}));
        }
        let inspect_one_ms = t.elapsed().as_secs_f64() * 1000.0 / 5.0;
        assert!(one["drivers"].as_array().is_some());

        let t = Instant::now();
        let mut report = Value::Null;
        for _ in 0..3 {
            report = h.ok(scene::handle_validate, json!({}));
        }
        let validate_ms = t.elapsed().as_secs_f64() * 1000.0 / 3.0;
        assert!(report["error_count"].as_u64().is_some());

        eprintln!(
            "RS06_SCENE objects={count} open_ms={open_ms:.2} compact_inspect_ms={compact_ms:.3} full_inspect_ms={full_ms:.3} \
             bounds_12_ms={bounds_ms:.3} object_inspect_ms={inspect_one_ms:.3} validate_ms={validate_ms:.3}"
        );
    } else {
        eprintln!("RS06_SCENE BA_TEST_SCENE not set; skipped external-scene measurements");
    }

    // Explicit default bones: false with name keeps the single-object detail shape.
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "BonesDefaultCube"}),
    );
    let single_default = h.ok(
        scene::handle_object_inspect,
        json!({"name": "BonesDefaultCube", "bones": false}),
    );
    assert_eq!(single_default["name"], json!("BonesDefaultCube"));
    assert!(single_default.get("frames").is_none(), "{single_default}");

    let final_compact = h.ok(scene::handle_inspect, json!({"compact": true}));
    eprintln!(
        "RS06_TOY scene={} objects={}",
        final_compact["scene_name"].as_str().unwrap_or(""),
        final_compact["objects"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    );
}
