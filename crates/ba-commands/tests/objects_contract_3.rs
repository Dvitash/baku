//! Regression: object authoring contracts found by the tear authoring MBT (third batch).
//!
//! - object.join leaves the removed sources' children unparented in place, like
//!   object.delete, and bakes hidden sources at their current transform.
//! - object.transform look_at on a viewport-hidden object aims from its current origin, also
//!   when a constraint makes the world matrix come from the evaluated depsgraph; constraint
//!   results report the current evaluated transform of hidden objects.
//! - mesh.from_data replacing a mesh that a linked duplicate shares rewrites the shared
//!   datablock in place.
//!
//! `shim_contracts` covers the shim part: the same in-place replace when UVs or
//! wire edges send mesh.from_data through ba_mesh_build_json.
//!
//! Blender is initialised once without the GPU; nothing is rendered.

use ba_commands::handlers::{constraint, material, mesh, objects};
use ba_commands::{CommandContext, HandlerFn, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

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
            state: SessionState::new("objects-contract-3-test"),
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

fn vec3(v: &Value) -> Vec<f64> {
    serde_json::from_value(v.clone()).unwrap()
}

#[test]
fn objects_contract_3() {
    let mut h = Harness::new();

    // --- object.join keeps the sources' children in place ----------------------
    h.ok(objects::handle_create, json!({"type": "cube", "name": "T"}));
    h.ok(objects::handle_create, json!({"type": "cube", "name": "S"}));
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "Child", "parent": "S", "location": [1.0, 2.0, 0.0]}),
    );
    // Move the parent after parenting so the child's world differs from its local.
    h.ok(
        objects::handle_transform,
        json!({"name": "S", "location": [0.0, 0.0, 0.1],
               "rotation_euler": [0.2, 0.0, 0.3], "scale": [0.5, 0.5, 0.5]}),
    );
    // A hidden source is baked at its current transform too.
    h.ok(
        objects::handle_create,
        json!({"type": "cube", "name": "Hid"}),
    );
    h.ok(
        objects::handle_set,
        json!({"name": "Hid", "hide_viewport": true}),
    );
    h.ok(
        objects::handle_transform,
        json!({"name": "Hid", "location": [0.0, 0.0, 5.0]}),
    );
    let before = h.world_matrix("Child");
    h.ok(
        objects::handle_join,
        json!({"name": "T", "objects": ["S", "Hid"]}),
    );
    assert_eq!(h.rna("objects[\"Child\"].parent"), Value::Null);
    h.assert_matrix_eq("Child", &before, "join child");
    let zmax = (0..24)
        .map(|i| vec3(&h.rna(&format!("objects[\"T\"].data.vertices[{i}].co")))[2])
        .fold(f64::MIN, f64::max);
    assert!(
        (zmax - 6.0).abs() < 1e-4,
        "hidden source baked stale: z max {zmax}"
    );

    // --- look_at on a hidden object, with and without a constraint -------------
    for (name, constrained) in [("L0", false), ("L1", true)] {
        h.ok(
            objects::handle_create,
            json!({"type": "cube", "name": name}),
        );
        if constrained {
            h.ok(
                constraint::handle_add,
                json!({"object": name, "type": "COPY_LOCATION", "influence": 0.0}),
            );
        }
        h.ok(
            objects::handle_set,
            json!({"name": name, "hide_viewport": true}),
        );
        h.ok(
            objects::handle_transform,
            json!({"name": name, "location": [0.0, 0.0, 0.1]}),
        );
        h.ok(
            objects::handle_transform,
            json!({"name": name, "look_at": [0.0, 0.1, 0.0]}),
        );
        // -Z towards (0, 0.1, -0.1): a 45 degree turn about X.
        let rot = vec3(&h.rna(&format!("objects[\"{name}\"].rotation_euler")));
        assert!(
            (rot[0] - std::f64::consts::FRAC_PI_4).abs() < 1e-4 && rot[1].abs() < 1e-4,
            "{name}: aimed from a stale origin: {rot:?}"
        );
        h.ok(
            objects::handle_transform,
            json!({"name": name, "location": [0.0, 0.1, 0.0]}),
        );
        h.ok(
            objects::handle_transform,
            json!({"name": name, "look_at": [0.0, 0.0, 0.0]}),
        );
        assert_eq!(
            h.rna(&format!("objects[\"{name}\"].hide_viewport")),
            json!(true)
        );
    }
    // constraint results evaluate hidden objects at their current transform.
    let added = h.ok(
        constraint::handle_add,
        json!({"object": "L1", "type": "LIMIT_ROTATION", "influence": 0.0}),
    );
    assert_eq!(
        added["evaluated"]["location"],
        json!([0.0, 0.1, 0.0]),
        "{added}"
    );

    // --- mesh.from_data replaces linked mesh data in place ---------------------
    h.ok(objects::handle_create, json!({"type": "cube", "name": "A"}));
    h.ok(
        objects::handle_duplicate,
        json!({"name": "A", "new_name": "B", "linked": true}),
    );
    let quad = json!([
        [-1.0, -1.0, 0.0],
        [1.0, -1.0, 0.0],
        [1.0, 1.0, 0.0],
        [-1.0, 1.0, 0.0]
    ]);
    h.ok(
        mesh::handle_from_data,
        json!({"object": "A", "vertices": quad, "faces": [[0, 1, 2, 3]]}),
    );
    assert_eq!(
        h.rna("objects[\"A\"].data.name"),
        h.rna("objects[\"B\"].data.name")
    );
    assert!(
        h.eng
            .rna_get_json("objects[\"B\"].data.polygons[0]")
            .is_ok()
    );
    assert!(
        h.eng
            .rna_get_json("objects[\"B\"].data.polygons[1]")
            .is_err(),
        "linked copy kept the cube"
    );

    shim_contracts(&mut h);
}

/// The C++ shim part (ba_mesh_build_json keeps a shared mesh instead of giving the object a
/// fresh one). Runs on a fresh file inside `objects_contract_3` (Blender initialises once per
/// process).
fn shim_contracts(h: &mut Harness) {
    h.eng
        .file_reset(320, 180, 4, 24)
        .expect("file_reset failed");
    h.ok(objects::handle_create, json!({"type": "cube", "name": "A"}));
    h.ok(material::handle_create, json!({"name": "SharedMat"}));
    h.ok(
        material::handle_assign,
        json!({"material": "SharedMat", "object": "A"}),
    );
    h.ok(
        objects::handle_duplicate,
        json!({"name": "A", "new_name": "B", "linked": true}),
    );
    h.ok(
        mesh::handle_from_data,
        json!({"object": "A", "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0], [1, 1, 1]],
               "faces": [[0, 1, 2]], "edges": [[2, 3]], "uvs": [[0, 0], [1, 0], [0, 1], [1, 1]]}),
    );
    assert_eq!(
        h.rna("objects[\"A\"].data.name"),
        h.rna("objects[\"B\"].data.name")
    );
    assert!(h.eng.rna_get_json("objects[\"B\"].data.edges[3]").is_ok());
    assert!(
        h.eng
            .rna_get_json("objects[\"B\"].data.vertices[4]")
            .is_err()
    );
    // The shared mesh keeps its material slots.
    for obj in ["A", "B"] {
        assert_eq!(
            h.rna(&format!("objects[\"{obj}\"].data.materials[0].name")),
            json!("SharedMat"),
            "{obj} lost its material slot"
        );
    }
}
