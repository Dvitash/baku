//! props set datablock pointers of any kind by name (modifier, constraint, node-less data
//! props) with NOT_FOUND / wrong-type errors; modifier.add index; object.set keep_transform
//! parent inverse and parent_bone. GPU-free, on the process's shared engine.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

#[cfg(feature = "script")]
mod support;
#[cfg(feature = "script")]
use support::key_two;

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut s = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("teartest-props-pointers"),
            cfg: BaConfig::default(),
        };
        s.ok("session.reset", json!({}));
        s
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn get(&mut self, path: &str) -> Value {
        self.ok("rna.get", json!({"path": path}))["value"].clone()
    }
}

fn close(a: &Value, b: &[f64]) -> bool {
    a.as_array().is_some_and(|v| {
        v.len() == b.len()
            && v.iter()
                .zip(b)
                .all(|(x, y)| (x.as_f64().unwrap() - y).abs() < 1e-4)
    })
}

#[test]
fn pointers_by_name_in_props() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "cube", "name": "Box"}));
        s.ok("object.create", json!({"type": "empty", "name": "Aim"}));
        // A texture datablock, then a second modifier that points at it by name.
        s.ok(
            "modifier.add",
            json!({"object": "Box", "type": "DISPLACE", "name": "D1", "texture": {"name": "Rock", "type": "CLOUDS"}}),
        );
        let out = s.ok(
            "modifier.add",
            json!({"object": "Box", "type": "DISPLACE", "name": "D2", "props": {"texture": "Rock", "texture_coords": "OBJECT", "texture_coords_object": "Aim"}}),
        );
        assert_eq!(out["texture"], json!("Rock"), "{out}");
        // Wrong kind of datablock and a missing one.
        let err = s
            .call(
                "modifier.set",
                json!({"object": "Box", "name": "D2", "props": {"texture": "Box"}}),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
        assert!(
            err.message.contains("is a Object") || err.message.contains("Object"),
            "{err:?}"
        );
        let err = s
            .call(
                "modifier.set",
                json!({"object": "Box", "name": "D2", "props": {"texture": "Nope"}}),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
        // null clears.
        s.ok(
            "modifier.set",
            json!({"object": "Box", "name": "D2", "props": {"texture": null}}),
        );

        // A constraint's Object pointer inside props (COPY_LOCATION target) by name.
        let out = s.ok(
            "constraint.add",
            json!({"object": "Box", "type": "COPY_LOCATION", "name": "Follow Aim", "props": {"target": "Aim"}}),
        );
        assert_eq!(out["name"], json!("Follow Aim"), "{out}");
        assert_eq!(out["target"], json!("Aim"), "{out}");

        // A data prop: an ACTION constraint's Action pointer by name.
        // The action is written through the bpy binding, so this needs script.run.
        #[cfg(feature = "script")]
        {
            s.ok(
                "script.run",
                key_two("Aim", "location", 0, [(1.0, 0.0), (10.0, 1.0)]),
            );
            let action = s.get("objects[\"Aim\"].animation_data.action");
            let action = action.as_str().expect("action name").to_string();
            let out = s.ok(
            "constraint.add",
            json!({"object": "Box", "type": "ACTION", "name": "Act", "props": {"action": action}}),
        );
            let path = "objects[\"Box\"].constraints[\"Act\"].action";
            assert_eq!(s.get(path), json!(action), "{out}");
            let err = s
                .call(
                    "constraint.set",
                    json!({"object": "Box", "name": "Act", "props": {"action": "Rock"}}),
                )
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
            assert!(err.message.contains("Texture"), "{err:?}");
        }
    });
}

#[test]
fn modifier_add_index_puts_it_first() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "cube", "name": "Body"}));
        s.ok(
            "modifier.add",
            json!({"object": "Body", "type": "WEIGHTED_NORMAL"}),
        );
        s.ok("modifier.add", json!({"object": "Body", "type": "SUBSURF"}));
        let out = s.ok(
            "modifier.add",
            json!({"object": "Body", "type": "SMOOTH", "name": "First", "index": 0}),
        );
        assert_eq!(out["index"], json!(0), "{out}");
        assert_eq!(s.get("objects[\"Body\"].modifiers[0].name"), json!("First"));
        let err = s
            .call(
                "modifier.add",
                json!({"object": "Body", "type": "SMOOTH", "index": 9}),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
        // A refused index leaves no modifier behind.
        let count = s.call(
            "rna.get",
            json!({"path": "objects[\"Body\"].modifiers[3].name"}),
        );
        assert_eq!(count.unwrap_err().code, ErrorCode::NotFound);
    });
}

#[test]
fn keep_transform_parenting_and_parent_bone() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "empty", "name": "P", "location": [1, 2, 3], "rotation_degrees": [0, 0, 90], "scale": [2, 2, 2]}));
        s.ok(
            "object.create",
            json!({"type": "cube", "name": "C", "location": [4, 0, 0]}),
        );
        s.ok(
            "object.set",
            json!({"name": "C", "parent": "P", "keep_transform": true}),
        );
        // bpy keep-transform parenting: parent inverse = inverted parent world, basis unchanged.
        let inv = s.get("objects[\"C\"].matrix_parent_inverse");
        let flat: Vec<f64> = inv
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        // column-major; inverse of T(1,2,3) R_z(90) S(2): translation column = -(R^T t)/2.
        let expected = [
            0.0, -0.5, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.0, -1.0, 0.5, -1.5, 1.0,
        ];
        assert!(close(&inv, &expected), "{flat:?}");
        assert!(close(&s.get("objects[\"C\"].location"), &[4.0, 0.0, 0.0]));
        let world = s.ok("scene.object_inspect", json!({"name": "C"}));
        let m = &world["world_matrix"];
        let tx = m[0][3]
            .as_f64()
            .or_else(|| m[12].as_f64())
            .unwrap_or(f64::NAN);
        assert!((tx - 4.0).abs() < 1e-4, "{world}");

        // parent_bone: a rest-pose bind that keeps the world transform.
        s.ok(
            "ops.call",
            json!({"op": "object.armature_add", "args": {"location": [0, 0, 1]}}),
        );
        let arm = s.ok("scene.inspect", json!({"type_filter": ["ARMATURE"]}))["objects"][0]["name"]
            .as_str()
            .unwrap()
            .to_string();
        let out = s.ok(
            "object.set",
            json!({"name": "C", "parent": arm, "parent_bone": "Bone"}),
        );
        assert_eq!(out["parent_bone"], json!("Bone"), "{out}");
        assert_eq!(s.get("objects[\"C\"].parent_type"), json!("BONE"));
        let world = s.ok("scene.object_inspect", json!({"name": "C"}));
        let m = &world["world_matrix"];
        let tx = m[0][3]
            .as_f64()
            .or_else(|| m[12].as_f64())
            .unwrap_or(f64::NAN);
        assert!((tx - 4.0).abs() < 1e-4, "{world}");
        let err = s
            .call(
                "object.set",
                json!({"name": "C", "parent": arm, "parent_bone": "Nope"}),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
        let err = s
            .call(
                "object.set",
                json!({"name": "C", "parent": "P", "parent_bone": "Bone"}),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState, "{err:?}");
        let out = s.ok(
            "object.set",
            json!({"name": "C", "parent": arm, "parent_bone": null}),
        );
        assert_eq!(out["parent_bone"], Value::Null, "{out}");
    });
}
