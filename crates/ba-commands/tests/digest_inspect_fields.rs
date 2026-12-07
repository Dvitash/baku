//! The scene-state digest and the inspect results carry everything snapshot.save / snapshot.diff
//! and scene.inspect document: visibility, mesh vertex/polygon counts and array-valued custom
//! properties. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

/// The changed fields of `name` in a snapshot.diff modified list.
fn changes<'a>(rows: &'a Value, name: &str) -> &'a serde_json::Map<String, Value> {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not modified: {rows}"))["changes"]
        .as_object()
        .unwrap()
}

struct Harness {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl Harness {
    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.handlers
            .dispatch(
                cmd,
                &params,
                &self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    }
}

fn inspect_object<'a>(inspect: &'a Value, name: &str) -> &'a Value {
    inspect["objects"]
        .as_array()
        .and_then(|objs| objs.iter().find(|o| o["name"] == name))
        .unwrap_or_else(|| panic!("object {name} missing from scene.inspect: {inspect}"))
}

#[test]
fn digest_and_inspect_report_visibility_mesh_counts_and_array_props() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-fix-shim-digest-render-digest"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({}));
    h.ok("object.create", json!({"type": "cube", "name": "A"}));
    h.ok("snapshot.save", json!({"name": "s1"}));

    let set = h.ok(
        "object.set",
        json!({"name": "A", "hide_render": true, "custom_props": {"v": [1, 2, 3], "w": [0.5, 1.5]}}),
    );
    assert_eq!(
        set["custom_props"]["v"],
        json!([1, 2, 3]),
        "object.set: {set}"
    );
    assert_eq!(
        set["custom_props"]["w"],
        json!([0.5, 1.5]),
        "object.set: {set}"
    );

    let inspect = h.ok("scene.inspect", json!({"detail": true}));
    let a = inspect_object(&inspect, "A");
    assert_eq!(
        a["custom_props"]["v"],
        json!([1, 2, 3]),
        "scene.inspect: {a}"
    );
    assert_eq!(
        a["custom_props"]["w"],
        json!([0.5, 1.5]),
        "scene.inspect: {a}"
    );

    h.ok(
        "mesh.from_data",
        json!({"name": "A", "vertices": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], "faces": [[0, 1, 2]]}),
    );

    let diff = h.ok("snapshot.diff", json!({"name": "s1"}));
    let m = changes(&diff["modified"], "A");
    assert_eq!(
        m["hide_render"],
        json!({"before": false, "after": true}),
        "diff: {diff}"
    );
    assert_eq!(
        m["vertex_count"],
        json!({"before": 8, "after": 3}),
        "diff: {diff}"
    );
    assert_eq!(
        m["polygon_count"],
        json!({"before": 6, "after": 1}),
        "diff: {diff}"
    );
    assert_eq!(
        m["custom_props.v"],
        json!({"before": null, "after": [1, 2, 3]}),
        "diff: {diff}"
    );
    assert!(
        m.get("hide_viewport").is_none(),
        "hide_viewport did not change: {diff}"
    );

    h.ok("object.set", json!({"name": "A", "hide_viewport": true}));
    h.ok("snapshot.save", json!({"name": "s2"}));
    h.ok(
        "object.set",
        json!({"name": "A", "hide_viewport": false, "custom_props": {"v": [1, 2, 4]}}),
    );
    let diff = h.ok("snapshot.diff", json!({"name": "s2"}));
    let m = changes(&diff["modified"], "A");
    assert_eq!(
        m["hide_viewport"],
        json!({"before": true, "after": false}),
        "diff: {diff}"
    );
    assert_eq!(
        m["custom_props.v"],
        json!({"before": [1, 2, 3], "after": [1, 2, 4]}),
        "diff: {diff}"
    );
    assert_eq!(diff["summary"]["field_changes"], 2, "diff: {diff}");
}
