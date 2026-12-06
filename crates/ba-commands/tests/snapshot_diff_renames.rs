//! snapshot.diff reports a renamed object or material once, in `renamed`, instead of as
//! removed + added, also across snapshot.restore's file reload; ambiguous pairs, empties and a
//! delete plus a fresh create stay removed + added. GPU-free.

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

    fn diff(&mut self, snapshot: &str) -> Value {
        self.ok("snapshot.diff", json!({"name": snapshot}))
    }
}

#[test]
fn snapshot_diff_reports_renames_once() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-snapshot-diff-renames"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({}));
    h.ok("object.create", json!({"type": "cube", "name": "Box"}));
    h.ok("object.create", json!({"type": "empty", "name": "Marker"}));
    h.ok(
        "python.exec",
        json!({"code": "import bpy\nm = bpy.data.materials.new('Wood')\nbpy.data.objects['Box'].data.materials.append(m)", "health": false}),
    );
    h.ok("snapshot.save", json!({"name": "base"}));

    // Rename only.
    h.ok("object.set", json!({"name": "Box", "new_name": "Crate"}));
    let diff = h.diff("base");
    assert_eq!(
        diff["renamed"],
        json!([{"before": "Box", "after": "Crate"}]),
        "{diff}"
    );
    assert_eq!(diff["added"], json!([]), "{diff}");
    assert_eq!(diff["removed"], json!([]), "{diff}");
    assert_eq!(diff["modified"], json!([]), "{diff}");

    // Rename + move: the move is listed under the new name.
    h.ok(
        "object.transform",
        json!({"name": "Crate", "location": [2, 0, 0]}),
    );
    let diff = h.diff("base");
    assert_eq!(
        diff["renamed"],
        json!([{"before": "Box", "after": "Crate"}]),
        "{diff}"
    );
    let moved = changes(&diff["modified"], "Crate");
    assert_eq!(moved.keys().collect::<Vec<_>>(), ["location"], "{diff}");

    // Material rename, and the slot that now names it.
    h.ok(
        "python.exec",
        json!({"code": "import bpy\nbpy.data.materials['Wood'].name = 'Oak'", "health": false}),
    );
    let diff = h.diff("base");
    assert_eq!(
        diff["materials"]["renamed"],
        json!([{"before": "Wood", "after": "Oak"}]),
        "{diff}"
    );
    assert_eq!(diff["materials"]["added"], json!([]), "{diff}");

    // Identity holds across snapshot.restore's reload: rename after restoring.
    h.ok("snapshot.restore", json!({"name": "base"}));
    h.ok("object.set", json!({"name": "Box", "new_name": "Crate"}));
    let diff = h.diff("base");
    assert_eq!(
        diff["renamed"],
        json!([{"before": "Box", "after": "Crate"}]),
        "{diff}"
    );
    assert_eq!(diff["summary"]["total_changes"], 1, "{diff}");

    // An empty has no data to identify it, so its rename stays removed + added.
    h.ok("object.set", json!({"name": "Marker", "new_name": "Pivot"}));
    let diff = h.diff("base");
    assert_eq!(diff["removed"], json!(["Marker"]), "{diff}");
    assert_eq!(diff["added"], json!(["Pivot"]), "{diff}");

    // Delete + create of a different object under the new name is not a rename.
    h.ok("snapshot.restore", json!({"name": "base"}));
    h.ok("object.delete", json!({"name": "Box"}));
    h.ok("object.create", json!({"type": "cube", "name": "Crate"}));
    let diff = h.diff("base");
    assert_eq!(diff["renamed"], json!([]), "{diff}");
    assert_eq!(diff["removed"], json!(["Box"]), "{diff}");
    assert_eq!(diff["added"], json!(["Crate"]), "{diff}");

    // Two linked duplicates renamed at once cannot be told apart.
    h.ok("snapshot.restore", json!({"name": "base"}));
    h.ok(
        "object.duplicate",
        json!({"name": "Box", "new_name": "Twin", "linked": true}),
    );
    h.ok("snapshot.save", json!({"name": "twins"}));
    h.ok("object.set", json!({"name": "Box", "new_name": "Left"}));
    h.ok("object.set", json!({"name": "Twin", "new_name": "Right"}));
    let diff = h.diff("twins");
    assert_eq!(diff["renamed"], json!([]), "{diff}");
    assert_eq!(diff["removed"], json!(["Box", "Twin"]), "{diff}");
    assert_eq!(diff["added"], json!(["Left", "Right"]), "{diff}");
}
