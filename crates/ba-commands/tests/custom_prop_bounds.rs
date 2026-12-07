//! Custom-property UI bounds (min, max, soft_min, soft_max) survive whatever numbers they come
//! as: Blender keeps FLOAT bounds only as doubles and INT bounds only as integers, so whole
//! numbers (all a script's 0.0, 1.0, 10.0 are) used to drop FLOAT bounds and fractional bounds
//! were dropped on INT properties. object.set custom_props (typed FLOAT, INT and untyped),
//! rig.define_controls, and later rna.set / object.set value writes keep them. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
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
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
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

    /// [type, value, min, max, soft_min, soft_max] of E's property `key`.
    fn prop(&mut self, key: &str) -> Value {
        let p = self.ok("scene.object_inspect", json!({"name": "E"}))["custom_props"][key].clone();
        let n = |k: &str| json!(p[k].as_f64());
        json!([
            p["type"],
            n("value"),
            n("min"),
            n("max"),
            n("soft_min"),
            n("soft_max")
        ])
    }
}

#[test]
fn custom_prop_bounds_survive_whole_numbers() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-custom-prop-bounds"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({}));
    h.ok("object.create", json!({"type": "empty", "name": "E"}));
    // Integers as a script sends them (serde keeps 1 and 1.0 apart; JavaScript does not).
    let cases = [
        (
            "whole",
            json!({"value": 1, "min": 0, "max": 2}),
            json!(["INT", 1.0, 0.0, 2.0, 0.0, 2.0]),
        ),
        (
            "ten",
            json!({"value": 10, "min": 0, "max": 20, "soft_min": 2, "soft_max": 18}),
            json!(["INT", 10.0, 0.0, 20.0, 2.0, 18.0]),
        ),
        (
            "frac_bounds",
            json!({"value": 0, "min": -1, "max": 1, "soft_min": -0.5, "soft_max": 0.5}),
            json!(["FLOAT", 0.0, -1.0, 1.0, -0.5, 0.5]),
        ),
        (
            "frac_value",
            json!({"value": 1.5, "min": 0, "max": 2}),
            json!(["FLOAT", 1.5, 0.0, 2.0, 0.0, 2.0]),
        ),
        (
            "negative",
            json!({"value": -0.5, "min": -1, "max": 1}),
            json!(["FLOAT", -0.5, -1.0, 1.0, -1.0, 1.0]),
        ),
        (
            "typed_float",
            json!({"value": 1, "min": 0, "max": 2, "soft_min": 0, "soft_max": 1, "type": "FLOAT"}),
            json!(["FLOAT", 1.0, 0.0, 2.0, 0.0, 1.0]),
        ),
        (
            "typed_int",
            json!({"value": 1, "min": 0, "max": 2, "type": "INT"}),
            json!(["INT", 1.0, 0.0, 2.0, 0.0, 2.0]),
        ),
        (
            "default_form",
            json!({"default": 1, "min": 0, "max": 2}),
            json!(["INT", 1.0, 0.0, 2.0, 0.0, 2.0]),
        ),
    ];
    for (key, spec, want) in &cases {
        h.ok(
            "object.set",
            json!({"name": "E", "custom_props": {*key: spec}}),
        );
        assert_eq!(&h.prop(key), want, "{key}");
    }
    let err = h
        .call(
            "object.set",
            json!({"name": "E", "custom_props": {"bad": {"value": 1, "min": -0.5, "max": 2, "type": "INT"}}}),
        )
        .expect_err("fractional bounds on INT");
    assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");

    // Later value writes keep type and bounds.
    h.ok(
        "rna.set",
        json!({"path": "objects[\"E\"][\"frac_value\"]", "value": 2}),
    );
    assert_eq!(
        h.prop("frac_value"),
        json!(["FLOAT", 2.0, 0.0, 2.0, 0.0, 2.0])
    );
    h.ok(
        "object.set",
        json!({"name": "E", "custom_props": {"frac_value": 1}}),
    );
    assert_eq!(
        h.prop("frac_value"),
        json!(["FLOAT", 1.0, 0.0, 2.0, 0.0, 2.0])
    );
    h.ok(
        "rna.set",
        json!({"path": "objects[\"E\"][\"ten\"]", "value": 5}),
    );
    assert_eq!(h.prop("ten"), json!(["INT", 5.0, 0.0, 20.0, 2.0, 18.0]));

    // rig.define_controls: new controls, and new bounds on an existing one.
    h.ok(
        "rig.define_controls",
        json!({"object": "E", "controls": [
            {"name": "c0", "default": 0, "min": -1, "max": 1},
            {"name": "c1", "default": 1, "min": 0, "max": 1.5},
            {"name": "c2", "default": 0.5, "min": 0, "max": 1},
        ]}),
    );
    assert_eq!(h.prop("c0"), json!(["INT", 0.0, -1.0, 1.0, -1.0, 1.0]));
    assert_eq!(h.prop("c1"), json!(["FLOAT", 1.0, 0.0, 1.5, 0.0, 1.5]));
    assert_eq!(h.prop("c2"), json!(["FLOAT", 0.5, 0.0, 1.0, 0.0, 1.0]));
    h.ok(
        "rig.define_controls",
        json!({"object": "E", "controls": [{"name": "c2", "min": -1, "max": 2}]}),
    );
    assert_eq!(h.prop("c2"), json!(["FLOAT", 0.5, -1.0, 2.0, -1.0, 2.0]));
}
