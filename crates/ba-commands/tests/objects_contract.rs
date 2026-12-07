//! Regression: object command contracts found by the tear authoring/snapshots MBTs.
//!
//! - object.delete leaves children unparented *in place*: their world transform is kept.
//! - object.set custom_props: a float value replaces an existing INT property with a float
//!   one (the JSON type decides) instead of truncating it.
//! - material.assign on an object type without material slots (EMPTY) is INVALID_STATE
//!   with a hint about object types, not the node-graph hint.
//! - a keyed object disabled in viewports (hide_viewport) is evaluated too, so
//!   scene.object_inspect reports its keyed value at each frame.
//!
//! `shim_contracts` covers the parts that need the C++ shim: object.join
//! appending source material slots, empty material slots reported as null, and a null
//! custom_props value deleting the property.
//!
//! Blender is initialised once without the GPU; nothing is rendered.

#[cfg(feature = "script")]
use ba_commands::handlers::script;
use ba_commands::handlers::{material, objects, scene};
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
            state: SessionState::new("objects-contract-test"),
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

    fn custom_prop(&mut self, object: &str, key: &str) -> Option<Value> {
        let row = self.ok(scene::handle_object_inspect, json!({"name": object}));
        row["custom_props"].get(key).cloned()
    }
}

#[test]
fn objects_contract() {
    let mut h = Harness::new();

    // --- object.delete keeps children in place ---------------------------------
    h.ok(
        objects::handle_create,
        json!({"type": "empty", "name": "P", "location": [1.0, 0.0, 0.0],
               "rotation_degrees": [0.0, 0.0, 90.0], "scale": [2.0, 2.0, 2.0]}),
    );
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "C", "parent": "P", "location": [0.0, 3.0, 0.0]}),
    );
    h.ok(
        objects::handle_transform,
        json!({"name": "P", "location": [-2.0, 1.0, 5.0]}),
    );
    let before = h.world_matrix("C");
    let deleted = h.ok(objects::handle_delete, json!({"name": "P"}));
    assert_eq!(deleted["deleted"], json!(["P"]));
    assert_eq!(h.rna("objects[\"C\"].parent"), Value::Null);
    let after = h.world_matrix("C");
    for (i, (a, b)) in after.iter().zip(&before).enumerate() {
        assert!(
            (a - b).abs() < 1e-4,
            "child world matrix[{i}] {after:?} != {before:?}"
        );
    }

    // --- custom_props: float replaces an INT property --------------------------
    h.ok(
        objects::handle_set,
        json!({"name": "C", "custom_props": {"p": 0}}),
    );
    assert_eq!(
        h.custom_prop("C", "p"),
        Some(json!({"type": "INT", "value": 0}))
    );
    h.ok(
        objects::handle_set,
        json!({"name": "C", "custom_props": {"p": 0.05}}),
    );
    let p = h.custom_prop("C", "p").expect("p kept");
    assert_eq!(p["type"], "FLOAT", "float on INT prop kept INT: {p}");
    assert!((p["value"].as_f64().unwrap() - 0.05).abs() < 1e-6, "{p}");

    // --- material.assign on an EMPTY: type hint --------------------------------
    h.ok(material::handle_create, json!({"name": "M1"}));
    h.ok(
        objects::handle_create,
        json!({"type": "empty", "name": "E"}),
    );
    let err = h
        .call(
            material::handle_assign,
            json!({"material": "M1", "object": "E"}),
        )
        .expect_err("assign on EMPTY must fail");
    assert_eq!(err.code, ErrorCode::InvalidState, "{}", err.message);
    let hint = err.fix_hint.unwrap_or_default();
    assert!(
        hint.contains("MESH") && !hint.contains("nodegraph"),
        "hint should name object types: {hint}"
    );

    // --- keys on a hidden object (written through the bpy binding) ---------------
    h.ok(objects::handle_create, json!({"type": "cube", "name": "H"}));
    h.ok(
        objects::handle_set,
        json!({"name": "H", "hide_viewport": true}),
    );
    #[cfg(feature = "script")]
    {
        h.ok(
            script::handle_run,
            key_two("H", "location", 2, [(1.0, 4.0), (11.0, 6.0)]),
        );
        // The viewport depsgraph skips a hidden object, so its evaluated value is read with
        // scene.object_inspect, which evaluates hidden objects too.
        let rows = h.ok(
            scene::handle_object_inspect,
            json!({"objects": ["H"], "frames": [1, 11]}),
        );
        let z = |frame: usize| -> f64 {
            rows["frames"][frame]["objects"][0]["local_location"][2]
                .as_f64()
                .unwrap_or_else(|| panic!("no evaluated z: {rows}"))
        };
        assert!(
            (z(0) - 4.0).abs() < 1e-5 && (z(1) - 6.0).abs() < 1e-5,
            "hidden object keys not evaluated: {rows}"
        );
    }
    assert_eq!(h.rna("objects[\"H\"].hide_viewport"), json!(true));

    shim_contracts(&mut h);
}

/// The C++ shim parts: join materials, null material slots, null deletes a custom property.
/// Runs on a fresh file inside `objects_contract` (Blender initialises once per process).
fn shim_contracts(h: &mut Harness) {
    h.eng
        .file_reset(320, 180, 4, 24)
        .expect("file_reset failed");

    // object.join appends the sources' material slots and remaps their faces.
    h.ok(material::handle_create, json!({"name": "M1"}));
    h.ok(material::handle_create, json!({"name": "M2"}));
    h.ok(
        objects::handle_create,
        json!({"type": "plane", "name": "T"}),
    );
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "S", "location": [3.0, 0.0, 0.0]}),
    );
    h.ok(
        material::handle_assign,
        json!({"material": "M1", "object": "S"}),
    );
    h.ok(
        material::handle_assign,
        json!({"material": "M2", "object": "S", "slot_index": 1, "face_indices": [0, 1]}),
    );
    h.ok(objects::handle_join, json!({"name": "T", "objects": ["S"]}));
    let row = h.ok(scene::handle_object_inspect, json!({"name": "T"}));
    assert_eq!(row["materials"], json!(["M1", "M2"]));
    // Plane face 0 keeps slot 0; the cube's faces 0/1 (now 1/2) use M2's slot.
    assert_eq!(
        h.rna("objects[\"T\"].data.polygons[1].material_index"),
        json!(1)
    );
    assert_eq!(
        h.rna("objects[\"T\"].data.polygons[3].material_index"),
        json!(0)
    );

    // Empty slots are reported as null, in slot order.
    h.ok(objects::handle_create, json!({"type": "cube", "name": "N"}));
    h.ok(
        material::handle_assign,
        json!({"material": "M1", "object": "N", "slot_index": 2}),
    );
    let row = h.ok(scene::handle_object_inspect, json!({"name": "N"}));
    assert_eq!(row["materials"], json!([null, null, "M1"]));
    let inspect = h.ok(scene::handle_inspect, json!({"detail": true}));
    let n = inspect["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == "N")
        .unwrap();
    assert_eq!(n["materials"], json!([null, null, "M1"]));

    // A null custom_props value deletes the property (object_inspect rows are {type, value}).
    h.ok(
        objects::handle_set,
        json!({"name": "N", "custom_props": {"f": 0.1}}),
    );
    h.ok(
        objects::handle_set,
        json!({"name": "N", "custom_props": {"f": null}}),
    );
    assert_eq!(h.custom_prop("N", "f"), None);
}
