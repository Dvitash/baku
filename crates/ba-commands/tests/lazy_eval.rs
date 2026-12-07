//! Lazy depsgraph evaluation (ba_commands::eval): scene changes leave their evaluation to the
//! next command that needs it. Each sequence runs twice in a fresh scene, lazily and with a
//! read after every command (which evaluates at once, as before), and every command result
//! and the final state of every object must match. Covers parenting (matrix_world), hidden
//! objects, drivers and keyframes, writes to animated and driven objects, and script.run.
//! GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

struct Harness {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl Harness {
    fn call(&mut self, cmd: &str, params: &Value) -> Value {
        match self.handlers.dispatch(
            cmd,
            params,
            &self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        ) {
            Ok(value) => value,
            Err(e) => json!({"error": e.code, "message": e.message}),
        }
    }

    fn get(&mut self, path: &str) -> Value {
        self.call("rna.get", &json!({"path": path}))["value"].clone()
    }

    /// Run `steps` in a fresh scene; `eager` reads after every step. Returns every step's
    /// result and the final state of `objects`.
    fn run(&mut self, steps: &[Step], objects: &[&str], eager: bool) -> Vec<Value> {
        self.call("session.reset", &json!({}));
        let mut out = Vec::new();
        for (cmd, params) in steps {
            // Calls inside script.run get full results; so do these.
            let mut params = params.clone();
            if self.specs.get(cmd).is_some_and(ba_spec::accepts_detail) {
                params["detail"] = json!(true);
            }
            out.push(json!({"cmd": cmd, "result": self.call(cmd, &params)}));
            if eager {
                self.get("scene.frame_current");
            }
        }
        for name in objects {
            let key = format!("objects[{}]", json!(name));
            let detail = self.call("scene.object_inspect", &json!({"name": name}));
            out.push(json!({
                "object": name,
                "location": self.get(&format!("{key}.location")),
                "rotation_euler": self.get(&format!("{key}.rotation_euler")),
                "scale": self.get(&format!("{key}.scale")),
                "matrix_world": self.get(&format!("{key}.matrix_world")),
                "world_matrix": detail["world_matrix"],
                "drivers": detail["drivers"],
            }));
        }
        out
    }
}

fn harness() -> Harness {
    Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-lazy-eval"),
        cfg: BaConfig::default(),
    }
}

fn drive(object: &str, index: i64, expression: &str) -> Step {
    (
        "rig.drive",
        json!({"object": object, "data_path": "location", "index": index, "expression": expression,
               "variables": [{"name": "lift", "type": "SINGLE_PROP", "target": "Ctl", "data_path": "[\"lift\"]"}]}),
    )
}

/// Keys on the custom property "lift".
fn prop_keys(object: &str, values: [f64; 2]) -> Step {
    (
        "anim.keyframe",
        json!({"object": object, "data_path": "[\"lift\"]",
               "keys": [[1, values[0], "LINEAR"], [11, values[1], "LINEAR"]]}),
    )
}

fn keys(object: &str, index: i64, values: [f64; 2]) -> Step {
    (
        "anim.keyframe",
        json!({"object": object, "data_path": "location", "index": index,
               "keys": [[1, values[0], "LINEAR"], [11, values[1], "LINEAR"]]}),
    )
}

/// A command and its params.
type Step = (&'static str, Value);
/// A label, its steps and the objects whose final state is compared.
type Sequence = (&'static str, Vec<Step>, Vec<&'static str>);

fn sequences() -> Vec<Sequence> {
    vec![
        (
            "parenting and matrix_world",
            vec![
                (
                    "object.create",
                    json!({"type": "empty", "name": "P", "location": [1.0, 2.0, 3.0]}),
                ),
                (
                    "object.create",
                    json!({"type": "cube", "name": "C", "parent": "P", "location": [0.0, 1.0, 0.0]}),
                ),
                (
                    "object.transform",
                    json!({"name": "P", "location": [5.0, 0.0, 0.0], "rotation_degrees": [0.0, 0.0, 90.0]}),
                ),
                (
                    "object.create",
                    json!({"type": "cube", "name": "G", "parent": "C", "location": [2.0, 2.0, 2.0]}),
                ),
                (
                    "object.transform",
                    json!({"name": "C", "scale": [2.0, 2.0, 2.0]}),
                ),
                (
                    "rna.set",
                    json!({"path": "objects[\"P\"].location", "value": [0.0, 0.0, 4.0]}),
                ),
                (
                    "object.transform",
                    json!({"name": "G", "look_at": [0.0, 0.0, 0.0]}),
                ),
            ],
            vec!["P", "C", "G"],
        ),
        (
            "hidden objects",
            vec![
                ("object.create", json!({"type": "cube", "name": "H"})),
                ("object.create", json!({"type": "empty", "name": "Ctl"})),
                (
                    "object.set",
                    json!({"name": "Ctl", "custom_props": {"lift": 1.5}}),
                ),
                ("object.set", json!({"name": "H", "hide_viewport": true})),
                (
                    "object.transform",
                    json!({"name": "H", "location": [3.0, 0.0, 0.0]}),
                ),
                keys("H", 1, [4.0, 8.0]),
                drive("H", 2, "lift * 2"),
                (
                    "object.create",
                    json!({"type": "cube", "name": "K", "parent": "H", "location": [0.0, 0.0, 1.0]}),
                ),
            ],
            vec!["H", "K"],
        ),
        (
            "drivers and keyframes",
            vec![
                ("object.create", json!({"type": "empty", "name": "Ctl"})),
                (
                    "object.set",
                    json!({"name": "Ctl", "custom_props": {"lift": 0.5}}),
                ),
                (
                    "object.create",
                    json!({"type": "cube", "name": "A", "location": [0.0, 0.0, 9.0]}),
                ),
                drive("A", 2, "lift * 2"),
                (
                    "rna.set",
                    json!({"path": "objects[\"Ctl\"][\"lift\"]", "value": 3.5}),
                ),
                ("object.create", json!({"type": "cube", "name": "B"})),
                keys("B", 0, [5.0, 15.0]),
                drive("B", 1, "lift + 1"),
                (
                    "object.transform",
                    json!({"name": "Ctl", "location": [1.0, 1.0, 1.0]}),
                ),
                (
                    "rig.drive",
                    json!({"object": "B", "data_path": "location", "index": 2, "expression": "1 / (zero - 1)",
                    "variables": [{"name": "zero", "type": "TRANSFORMS", "target": "Ctl", "transform_type": "LOC_X"}]}),
                ),
            ],
            vec!["Ctl", "A", "B"],
        ),
        (
            "object.set, delete, duplicate and mesh edits; drivers on keyed controls",
            vec![
                ("object.create", json!({"type": "empty", "name": "Ctl"})),
                (
                    "object.set",
                    json!({"name": "Ctl", "custom_props": {"lift": 0.5}}),
                ),
                prop_keys("Ctl", [0.5, 2.5]),
                (
                    "object.create",
                    json!({"type": "empty", "name": "P", "location": [0.0, 0.0, 2.0]}),
                ),
                keys("P", 0, [1.0, 5.0]),
                (
                    "object.create",
                    json!({"type": "cube", "name": "C", "location": [1.0, 0.0, 0.0]}),
                ),
                (
                    "object.set",
                    json!({"name": "C", "parent": "P", "keep_transform": false}),
                ),
                (
                    "object.set",
                    json!({"name": "C", "custom_props": {"w": 1.5}}),
                ),
                drive("C", 2, "lift * 2"),
                prop_keys("Ctl", [1.5, 3.5]),
                // Divides by zero only with the re-keyed value (1.0 at frame 1).
                prop_keys("Ctl", [1.0, 3.0]),
                drive("C", 0, "1 / (lift - 1)"),
                ("object.create", json!({"type": "cube", "name": "D"})),
                drive("D", 1, "lift + 1"),
                (
                    "object.set",
                    json!({"name": "D", "hide_render": true, "new_name": "D2"}),
                ),
                ("object.set", json!({"name": "D2", "parent": "P"})),
                (
                    "object.duplicate",
                    json!({"name": "D2", "new_name": "Dup", "offset": [0.0, 3.0, 0.0]}),
                ),
                ("object.duplicate", json!({"name": "C", "new_name": "CDup"})),
                (
                    "object.create",
                    json!({"type": "cube", "name": "E", "parent": "D2", "location": [2.0, 2.0, 0.0]}),
                ),
                ("object.delete", json!({"name": "D2"})),
                (
                    "mesh.from_data",
                    json!({"name": "M", "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0]], "faces": [[0, 1, 2]], "location": [0.0, 0.0, 4.0]}),
                ),
                (
                    "mesh.bmesh_ops",
                    json!({"object": "C", "ops": [{"op": "subdivide", "cuts": 1}]}),
                ),
                (
                    "modifier.add",
                    json!({"object": "C", "type": "BEVEL", "name": "Bev"}),
                ),
                (
                    "modifier.set",
                    json!({"object": "C", "name": "Bev", "props": {"width": 0.1}}),
                ),
                (
                    "constraint.add",
                    json!({"object": "E", "type": "COPY_LOCATION", "target": "P"}),
                ),
                ("modifier.remove", json!({"object": "C", "name": "Bev"})),
            ],
            vec!["Ctl", "P", "C", "Dup", "CDup", "E", "M"],
        ),
        (
            "object.set on keyed and driven objects",
            vec![
                ("object.create", json!({"type": "empty", "name": "Ctl"})),
                (
                    "object.set",
                    json!({"name": "Ctl", "custom_props": {"lift": 0.5}}),
                ),
                ("object.create", json!({"type": "cube", "name": "K"})),
                keys("K", 0, [2.0, 6.0]),
                ("object.create", json!({"type": "cube", "name": "N1"})),
                (
                    "object.set",
                    json!({"name": "K", "collection": "Group", "custom_props": {"w": 1.5}}),
                ),
                // Location written by hand is overwritten by the keys when evaluated.
                (
                    "rna.set",
                    json!({"path": "objects[\"K\"].location", "value": [9.0, 9.0, 9.0]}),
                ),
                ("object.set", json!({"name": "K", "hide_render": true})),
                ("object.create", json!({"type": "cube", "name": "D"})),
                drive("D", 2, "lift * 2"),
                keys("D", 0, [1.0, 3.0]),
                (
                    "rna.set",
                    json!({"path": "objects[\"Ctl\"][\"lift\"]", "value": 1.5}),
                ),
                ("object.set", json!({"name": "D", "collection": "Group"})),
                // A keyed control re-keyed since the last evaluation: D's driver input is stale.
                prop_keys("Ctl", [0.5, 2.5]),
                (
                    "object.set",
                    json!({"name": "D", "custom_props": {"q": 2.5}}),
                ),
                prop_keys("Ctl", [3.5, 4.5]),
                ("object.set", json!({"name": "D", "hide_viewport": false})),
                // A TRANSFORMS variable: evaluated with the whole scene.
                ("object.create", json!({"type": "cube", "name": "T"})),
                (
                    "rig.drive",
                    json!({"object": "T", "data_path": "location", "index": 1, "expression": "z + 1",
                    "variables": [{"name": "z", "type": "TRANSFORMS", "target": "K", "transform_type": "LOC_Z"}]}),
                ),
                // Moves K's unkeyed Z, which T's variable reads.
                (
                    "object.transform",
                    json!({"name": "K", "location": [2.0, 0.0, 3.0]}),
                ),
                ("object.set", json!({"name": "T", "new_name": "T2"})),
            ],
            vec!["Ctl", "K", "D", "T2"],
        ),
        (
            "writes to animated and driven objects",
            vec![
                ("object.create", json!({"type": "empty", "name": "Ctl"})),
                (
                    "object.set",
                    json!({"name": "Ctl", "custom_props": {"lift": 2.5}}),
                ),
                ("object.create", json!({"type": "cube", "name": "K"})),
                keys("K", 0, [5.0, 15.0]),
                (
                    "object.transform",
                    json!({"name": "K", "location": [1.0, 1.0, 1.0]}),
                ),
                ("object.create", json!({"type": "cube", "name": "D"})),
                drive("D", 2, "lift * 2"),
                (
                    "rna.set",
                    json!({"path": "objects[\"Ctl\"][\"lift\"]", "value": 4.5}),
                ),
                (
                    "object.transform",
                    json!({"name": "D", "location": [0.0, 0.0, 7.0]}),
                ),
                (
                    "rna.set",
                    json!({"path": "objects[\"D\"].location", "value": [1.0, 2.0, 3.0]}),
                ),
                (
                    "modifier.add",
                    json!({"object": "K", "type": "BEVEL", "props": {"width": 0.1}}),
                ),
                ("material.create", json!({"name": "M"})),
                ("material.assign", json!({"object": "D", "material": "M"})),
                (
                    "object.create",
                    json!({"type": "cube", "name": "Child", "parent": "K", "location": [0.0, 0.0, 2.0]}),
                ),
            ],
            vec!["Ctl", "K", "D", "Child"],
        ),
    ]
}

/// One Blender per process: the checks share it.
#[test]
fn lazy_evaluation_matches_eager_and_scripts_match_single_commands() {
    let mut h = harness();
    lazy_matches_eager(&mut h);
    #[cfg(feature = "script")]
    script_run_matches_single_commands(&mut h);
    later_writes_are_evaluated_with_pending_changes(&mut h);
}

/// A write that never evaluated by itself (rna.set) after a deferred change is evaluated
/// together with it: a driver reading the written value shows its new result, where
/// evaluating at once left it stale until the next evaluation.
fn later_writes_are_evaluated_with_pending_changes(h: &mut Harness) {
    let steps = [
        ("object.create", json!({"type": "empty", "name": "Ctl"})),
        (
            "object.set",
            json!({"name": "Ctl", "custom_props": {"lift": 2.0}}),
        ),
        ("object.create", json!({"type": "cube", "name": "D"})),
        drive("D", 2, "lift * 2"),
        (
            "object.transform",
            json!({"name": "D", "location": [0.0, 0.0, 7.0]}),
        ),
        (
            "rna.set",
            json!({"path": "objects[\"Ctl\"][\"lift\"]", "value": 4.0}),
        ),
    ];
    let lazy = h.run(&steps, &[], false);
    let read = h.get("objects[\"D\"].location");
    assert!(
        lazy.iter().all(|row| row["result"]["error"].is_null()),
        "{lazy:#?}"
    );
    assert_eq!(read, json!([0.0, 0.0, 8.0]), "lift 4 drives z to 8");
    h.run(&steps, &[], true);
    assert_eq!(
        h.get("objects[\"D\"].location"),
        json!([0.0, 0.0, 4.0]),
        "eager: still lift 2"
    );
}

fn lazy_matches_eager(h: &mut Harness) {
    for (label, steps, objects) in sequences() {
        let lazy = h.run(&steps, &objects, false);
        let eager = h.run(&steps, &objects, true);
        for (l, e) in lazy.iter().zip(&eager) {
            assert_eq!(l, e, "{label}: lazy and eager differ");
        }
        // Every step ran, except the driver that divides by zero, which it only does with Ctl's
        // new location.
        let failed: Vec<&Value> = lazy
            .iter()
            .filter(|row| !row["result"]["error"].is_null())
            .collect();
        let expected =
            usize::from(label.starts_with("drivers") || label.ends_with("keyed controls"));
        assert_eq!(failed.len(), expected, "{label}: {failed:#?}");
    }
}

/// Equal JSON, numbers compared by value (the script's JSON writes 1.0 as 1).
#[cfg(feature = "script")]
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

#[cfg(feature = "script")]
fn script_run_matches_single_commands(h: &mut Harness) {
    for (label, steps, objects) in sequences() {
        let single = h.run(&steps, &objects, false);
        let calls: Vec<Value> = steps
            .iter()
            .map(|(cmd, params)| json!([cmd, params]))
            .collect();
        let code = "const out = [];\nfor (const [cmd, p] of params.calls) {\n  const [ns, name] = cmd.split('.');\n  try { out.push(await ba[ns][name](p)); } catch (e) { out.push({error: e.code, message: e.message.slice(cmd.length + 2)}); }\n}\nreturn out;";
        h.call("session.reset", &json!({}));
        let script = h.call(
            "script.run",
            &json!({"code": code, "params": {"calls": calls}}),
        );
        let results = script["result"]
            .as_array()
            .unwrap_or_else(|| panic!("{label}: {script}"));
        for (i, result) in results.iter().enumerate() {
            assert!(
                same(result, &single[i]["result"]),
                "{label}: step {i} ({}): {result} != {}",
                steps[i].0,
                single[i]["result"]
            );
        }
    }
}
