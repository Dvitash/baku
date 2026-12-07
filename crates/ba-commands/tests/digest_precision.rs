//! The scene-state digest writes numbers at round-trip precision, so snapshot.diff sees real edits
//! that the old 6-significant-digit output rounded away, while whole floats still compare equal to
//! integers. GPU-free.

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

    /// Diff after moving A from `before` to `after` (x of location).
    fn diff_location(&mut self, before: f64, after: f64) -> Value {
        self.ok(
            "object.transform",
            json!({"name": "A", "location": [before, 0.0, 0.0]}),
        );
        self.ok("snapshot.save", json!({"name": "s"}));
        self.ok(
            "object.transform",
            json!({"name": "A", "location": [after, 0.0, 0.0]}),
        );
        self.ok("snapshot.diff", json!({"name": "s"}))
    }
}

#[test]
fn digest_reports_edits_below_six_significant_digits() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-digestprec"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({}));
    h.ok("object.create", json!({"type": "cube", "name": "A"}));

    // Both print as 1234.56 / 1.23457 with 6 significant digits; both edits exceed the diff's
    // 1e-6 relative tolerance.
    for (before, after) in [(1234.561, 1234.564), (1.234567, 1.234575)] {
        let diff = h.diff_location(before, after);
        let row = diff["modified"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "A")
            .unwrap_or_else(|| panic!("{before} -> {after} not reported: {diff}"));
        let x = row["changes"]["location"]["after"][0].as_f64().unwrap();
        assert!((x - after).abs() < 1e-4, "{before} -> {after}: {diff}");
    }

    // A whole float is written as an integer and stays equal to it.
    let diff = h.diff_location(3.0, 3.0);
    assert_eq!(diff["summary"]["total_changes"], 0, "{diff}");
    h.ok("object.set", json!({"name": "A", "custom_props": {"n": 3}}));
    h.ok("snapshot.save", json!({"name": "s"}));
    h.ok(
        "object.set",
        json!({"name": "A", "custom_props": {"n": 3.0}}),
    );
    let diff = h.ok("snapshot.diff", json!({"name": "s"}));
    assert_eq!(diff["summary"]["total_changes"], 0, "{diff}");
}
