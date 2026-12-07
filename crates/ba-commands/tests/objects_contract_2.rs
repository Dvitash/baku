//! Regression: object authoring contracts found by the tear authoring MBT (second batch).
//!
//! - object.set parent with keep_transform keeps the world rotation for rotations on
//!   several axes (Euler decomposition matches Blender's XYZ = Rz * Ry * Rx), for every
//!   Euler rotation_mode.
//! - keep_transform on a viewport-hidden object uses its current transform, not the stale
//!   matrix_world the depsgraph leaves on hidden objects.
//! - object.transform apply_transform un-shares the mesh first, so linked duplicates keep
//!   their geometry.
//! - constraint.add works for target-less types (LIMIT_LOCATION).
//! - mesh.from_data replacing an existing mesh keeps the object transform ('location' only
//!   places a newly created object).
//!
//! `shim_contracts` covers the parts that need the C++ shim: deep duplicates copy
//! camera data and the action, and mesh.from_data keeps wire edges next to faces.
//!
//! Blender is initialised once without the GPU; nothing is rendered.

#[cfg(feature = "script")]
use ba_commands::handlers::script;
use ba_commands::handlers::{constraint, mesh, objects};
use ba_commands::{CommandContext, HandlerFn, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

#[cfg(feature = "script")]
mod support;
#[cfg(feature = "script")]
use support::key_two;

struct Harness {
    eng: BlenderEngine,
    state: SessionState,
    cfg: BaConfig,
    specs: SpecRegistry,
}

impl Harness {
    fn new() -> Self {
        let eng = BlenderEngine::init_default(false).expect("ba_init failed");
        eng.file_reset(320, 180, 4, 24).expect("file_reset failed");
        Self {
            eng,
            state: SessionState::new("objects-contract-2-test"),
            cfg: BaConfig::default(),
            specs: SpecRegistry::load_all(),
        }
    }

    fn call(&mut self, handler: HandlerFn, params: Value) -> Result<Value, CommandError> {
        let mut ctx = CommandContext {
            engine: &self.eng,
            state: &mut self.state,
            config: &mut self.cfg,
            registry: &self.specs,
            registered_commands: &[],
        };
        let result = handler(&mut ctx, &params);
        // Handlers are called and the scene read without dispatch: evaluate what they left
        // pending, as the next dispatched command would.
        ba_commands::eval::flush(&self.eng, &mut self.state)?;
        result
    }

    fn ok(&mut self, handler: HandlerFn, params: Value) -> Value {
        let shown = params.to_string();
        self.call(handler, params)
            .unwrap_or_else(|e| panic!("{shown} failed: {} ({:?})", e.message, e.fix_hint))
    }

    fn rna(&self, path: &str) -> Value {
        let raw = self.eng.rna_get_json(path).expect(path);
        serde_json::from_str(&raw).unwrap()
    }

    fn world_matrix(&self, name: &str) -> Vec<f64> {
        serde_json::from_value(self.rna(&format!("objects[\"{name}\"].matrix_world"))).unwrap()
    }

    fn assert_matrix_eq(&self, name: &str, expected: &[f64], what: &str) {
        let actual = self.world_matrix(name);
        for (i, (a, b)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (a - b).abs() < 1e-4,
                "{what}: world matrix[{i}] of {name} {actual:?} != {expected:?}"
            );
        }
    }
}

#[test]
fn objects_contract_2() {
    let mut h = Harness::new();

    // --- keep_transform keeps multi-axis rotations, every Euler order ----------
    for (i, mode) in ["XYZ", "XZY", "YXZ", "YZX", "ZXY", "ZYX"]
        .iter()
        .enumerate()
    {
        let parent = format!("P{i}");
        let child = format!("C{i}");
        h.ok(
            objects::handle_create,
            json!({"type": "empty", "name": parent, "location": [1.0, -2.0, 0.5],
                   "rotation_euler": [0.4, -0.3, 1.1], "scale": [1.5, 1.5, 1.5]}),
        );
        h.ok(
            objects::handle_create,
            json!({"type": "cube", "name": child, "location": [0.3, 0.2, 0.1]}),
        );
        h.eng
            .rna_set_str(&format!("objects[\"{child}\"].rotation_mode"), mode)
            .unwrap();
        h.ok(
            objects::handle_transform,
            json!({"name": child, "rotation_euler": [0.0, 0.1, 0.1]}),
        );
        let before = h.world_matrix(&child);
        h.ok(
            objects::handle_set,
            json!({"name": child, "parent": parent, "keep_transform": true}),
        );
        h.assert_matrix_eq(&child, &before, &format!("parent ({mode})"));
        h.ok(
            objects::handle_set,
            json!({"name": child, "parent": null, "keep_transform": true}),
        );
        h.assert_matrix_eq(&child, &before, &format!("unparent ({mode})"));
    }

    // --- keep_transform on a hidden object -------------------------------------
    h.ok(objects::handle_create, json!({"type": "cube", "name": "H"}));
    h.ok(
        objects::handle_set,
        json!({"name": "H", "hide_viewport": true}),
    );
    h.ok(
        objects::handle_transform,
        json!({"name": "H", "location": [0.0, 0.0, 0.1], "rotation_euler": [0.2, 0.3, 0.0]}),
    );
    h.ok(
        objects::handle_set,
        json!({"name": "H", "parent": "P0", "keep_transform": true}),
    );
    h.ok(
        objects::handle_set,
        json!({"name": "H", "parent": null, "keep_transform": true}),
    );
    let loc: Vec<f64> = serde_json::from_value(h.rna("objects[\"H\"].location")).unwrap();
    let rot: Vec<f64> = serde_json::from_value(h.rna("objects[\"H\"].rotation_euler")).unwrap();
    for (got, want) in loc.iter().chain(&rot).zip([0.0, 0.0, 0.1, 0.2, 0.3, 0.0]) {
        assert!(
            (got - want).abs() < 1e-4,
            "hidden object snapped back: loc {loc:?} rot {rot:?}"
        );
    }

    // --- apply_transform un-shares linked mesh data ----------------------------
    h.ok(objects::handle_create, json!({"type": "cube", "name": "A"}));
    h.ok(
        objects::handle_duplicate,
        json!({"name": "A", "new_name": "B", "linked": true}),
    );
    let b_vert = h.rna("objects[\"B\"].data.vertices[0].co");
    let applied = h.ok(
        objects::handle_transform,
        json!({"name": "A", "location": [1.0, 0.0, 0.0], "scale": [2.0, 2.0, 2.0],
               "apply_transform": true}),
    );
    assert_eq!(applied["applied"], json!(true));
    assert_eq!(h.rna("objects[\"B\"].data.vertices[0].co"), b_vert);
    assert_ne!(
        h.rna("objects[\"A\"].data.name"),
        h.rna("objects[\"B\"].data.name"),
        "A still shares B's mesh"
    );
    assert_eq!(h.rna("objects[\"A\"].data.users"), json!(1));
    let a_vert: Vec<f64> =
        serde_json::from_value(h.rna("objects[\"A\"].data.vertices[0].co")).unwrap();
    let b_vert: Vec<f64> = serde_json::from_value(b_vert).unwrap();
    for (i, (a, b)) in a_vert.iter().zip(&b_vert).enumerate() {
        let offset = if i == 0 { 1.0 } else { 0.0 };
        assert!(
            (a - (2.0 * b + offset)).abs() < 1e-4,
            "A not baked: {a_vert:?} vs {b_vert:?}"
        );
    }
    assert!(
        h.eng.rna_get_json("objects[\"A.001\"]").is_err(),
        "temporary copy left behind"
    );

    // --- constraint.add for a target-less type ---------------------------------
    let added = h.ok(
        constraint::handle_add,
        json!({"object": "A", "type": "LIMIT_LOCATION"}),
    );
    assert_eq!(added["type"], "LIMIT_LOCATION");
    assert_eq!(added["target"], Value::Null);
    assert_eq!(added["subtarget"], "");
    let err = h
        .call(
            constraint::handle_add,
            json!({"object": "A", "type": "LIMIT_ROTATION", "target": "B"}),
        )
        .expect_err("target on a target-less type");
    assert_eq!(err.code, ErrorCode::ValidationError, "{}", err.message);

    // --- mesh.from_data replace keeps the transform ----------------------------
    let tri = json!([[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
    h.ok(
        mesh::handle_from_data,
        json!({"name": "M", "vertices": tri, "faces": [[0, 1, 2]], "location": [0.0, 0.0, 0.5]}),
    );
    let replaced = h.ok(
        mesh::handle_from_data,
        json!({"object": "M", "vertices": tri, "faces": [[0, 1, 2]], "location": [0.0, 0.0, 0.1]}),
    );
    assert_eq!(replaced["created"], json!(false));
    assert_eq!(h.rna("objects[\"M\"].location"), json!([0.0, 0.0, 0.5]));
    h.ok(
        objects::handle_transform,
        json!({"name": "M", "location": [2.0, 0.0, 0.0]}),
    );
    h.ok(
        mesh::handle_from_data,
        json!({"name": "M", "vertices": tri, "faces": [[0, 1, 2]], "uvs": [[0, 0], [1, 0], [0, 1]]}),
    );
    assert_eq!(h.rna("objects[\"M\"].location"), json!([2.0, 0.0, 0.0]));

    shim_contracts(&mut h);
}

/// The C++ shim parts (deep duplicate copies every data type and the action; mesh build
/// keeps explicit wire edges next to faces). Runs on a fresh file inside
/// `objects_contract_2` (Blender initialises once per process).
fn shim_contracts(h: &mut Harness) {
    h.eng
        .file_reset(320, 180, 4, 24)
        .expect("file_reset failed");

    // Deep duplicates copy every object-data type, linked ones share it.
    for (kind, name) in [
        ("camera", "Cam"),
        ("light", "Li"),
        ("curve", "Cu"),
        ("text", "Tx"),
        ("cube", "Me"),
    ] {
        h.ok(objects::handle_create, json!({"type": kind, "name": name}));
        let deep = h.ok(objects::handle_duplicate, json!({"name": name}));
        let deep = deep["name"].as_str().unwrap().to_string();
        assert_ne!(
            h.rna(&format!("objects[\"{deep}\"].data.name")),
            h.rna(&format!("objects[\"{name}\"].data.name")),
            "deep duplicate of {kind} shares its data"
        );
        let linked = h.ok(
            objects::handle_duplicate,
            json!({"name": name, "linked": true}),
        );
        let linked = linked["name"].as_str().unwrap().to_string();
        assert_eq!(
            h.rna(&format!("objects[\"{linked}\"].data.name")),
            h.rna(&format!("objects[\"{name}\"].data.name")),
        );
    }

    // Object types object.create can't make: built through bpy, duplicated through the shim.
    let out = h
        .eng
        .python_exec(
            r"import bpy
col = bpy.context.scene.collection
for name, data in [
    ('La', bpy.data.lattices.new('La')),
    ('Mb', bpy.data.metaballs.new('Mb')),
    ('Sp', bpy.data.speakers.new('Sp')),
    ('Lp', bpy.data.lightprobes.new('Lp', 'SPHERE')),
    ('Gp', bpy.data.grease_pencils.new('Gp')),
    ('Hc', bpy.data.hair_curves.new('Hc')),
    ('Pc', bpy.data.pointclouds.new('Pc')),
    ('Sf', bpy.data.curves.new('Sf', 'SURFACE')),
]:
    col.objects.link(bpy.data.objects.new(name, data))
",
        )
        .expect("python setup");
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["ok"], json!(true), "python setup: {out}");
    for name in ["La", "Mb", "Sp", "Lp", "Gp", "Hc", "Pc", "Sf"] {
        let deep = h.ok(objects::handle_duplicate, json!({"name": name}));
        let deep = deep["name"].as_str().unwrap().to_string();
        assert_ne!(
            h.rna(&format!("objects[\"{deep}\"].data.name")),
            h.rna(&format!("objects[\"{name}\"].data.name")),
            "deep duplicate of {name} shares its data"
        );
        let linked = h.ok(
            objects::handle_duplicate,
            json!({"name": name, "linked": true}),
        );
        let linked = linked["name"].as_str().unwrap().to_string();
        assert_eq!(
            h.rna(&format!("objects[\"{linked}\"].data.name")),
            h.rna(&format!("objects[\"{name}\"].data.name")),
            "linked duplicate of {name} must share its data"
        );
    }

    // Deep duplicates own their action (keys written through the bpy binding).
    h.ok(objects::handle_create, json!({"type": "cube", "name": "K"}));
    #[cfg(feature = "script")]
    {
        h.ok(
            script::handle_run,
            key_two("K", "location", 0, [(1.0, 0.0), (10.0, 1.0)]),
        );
        let copy = h.ok(objects::handle_duplicate, json!({"name": "K"}));
        let copy = copy["name"].as_str().unwrap().to_string();
        assert_ne!(
            h.rna(&format!("objects[\"{copy}\"].animation_data.action.name")),
            h.rna("objects[\"K\"].animation_data.action.name"),
            "deep duplicate shares the action"
        );
    }

    // Wire edges next to faces are kept.
    let built = h.ok(
        mesh::handle_from_data,
        json!({"name": "W", "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0], [1, 1, 1]],
               "faces": [[0, 1, 2]], "edges": [[2, 3]]}),
    );
    assert_eq!(built["edges"], json!(4), "{built}");
    let edges: Vec<Vec<i64>> = (0..4)
        .map(|i| {
            let mut e: Vec<i64> =
                serde_json::from_value(h.rna(&format!("objects[\"W\"].data.edges[{i}].vertices")))
                    .unwrap();
            e.sort();
            e
        })
        .collect();
    assert!(edges.contains(&vec![2, 3]), "wire edge missing: {edges:?}");

    // An explicit edge that a face also has (and a repeated one) is not duplicated.
    let built = h.ok(
        mesh::handle_from_data,
        json!({"name": "W2", "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0], [1, 1, 1]],
               "faces": [[0, 1, 2]], "edges": [[1, 0], [2, 3], [3, 2]]}),
    );
    assert_eq!(built["edges"], json!(4), "{built}");
    assert_eq!(built["polygons"], json!(1), "{built}");
}
