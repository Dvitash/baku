//! A driver expression that cannot evaluate fails at the moment it is set, instead of leaving a
//! driver that silently does nothing: rig.drive guards its own expression, and rna.set on
//! animation_data.drivers[N].driver.expression guards the same way (driver type, Blender's
//! 255-byte limit, compilation, simple-expression-only while Python auto-execution is off).
//! GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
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

const EXPR: &str = "objects[\"Box\"].animation_data.drivers[0].driver.expression";
const TYPE: &str = "objects[\"Box\"].animation_data.drivers[0].driver.type";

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

    fn err(&mut self, cmd: &str, params: Value) -> CommandError {
        match self.call(cmd, params.clone()) {
            Ok(out) => panic!("{cmd} {params} unexpectedly succeeded: {out}"),
            Err(e) => e,
        }
    }

    /// The driven value: Box's world Z at frame 1.
    fn driven_z(&mut self) -> f64 {
        let row = self.ok("scene.object_inspect", json!({"name": "Box", "frame": 1}));
        row["world_matrix"][2][3].as_f64().unwrap()
    }

    fn expression(&mut self) -> String {
        self.ok("rna.get", json!({"path": EXPR}))["value"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

#[test]
fn a_driver_expression_that_cannot_evaluate_is_refused_where_it_is_set() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-driver-expression"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({}));
    h.ok("object.create", json!({"type": "empty", "name": "Ctrl"}));
    h.ok(
        "rig.define_controls",
        json!({"object": "Ctrl", "controls": [{"name": "lift", "default": 0.5, "min": 0.0, "max": 1.0}]}),
    );
    h.ok("object.create", json!({"type": "cube", "name": "Box"}));
    let variables = json!([{"name": "lift", "type": "SINGLE_PROP", "target": "Ctrl", "data_path": "[\"lift\"]"}]);

    // A valid simple expression drives.
    let driven = h.ok(
        "rig.drive",
        json!({"object": "Box", "data_path": "location", "index": 2,
               "expression": "lift * 2", "variables": variables}),
    );
    assert_eq!(driven["is_simple_expression"], true, "{driven}");
    assert_eq!(driven["is_valid"], true, "{driven}");
    assert_eq!(h.driven_z(), 1.0);

    // rig.drive: over Blender's limit, naming it.
    let long = "lift + ".repeat(40) + "0";
    assert!(long.len() > 255);
    let over = h.err(
        "rig.drive",
        json!({"object": "Box", "data_path": "location", "index": 1,
               "expression": long, "variables": variables}),
    );
    assert_eq!(over.code, ErrorCode::ValidationError);
    assert!(
        over.message.contains(&format!("{} characters", long.len()))
            && over.message.contains("255"),
        "{over:?}"
    );

    // rig.drive: not a simple expression, so it would never evaluate here.
    let unsafe_expr = h.err(
        "rig.drive",
        json!({"object": "Box", "data_path": "location", "index": 1,
               "expression": "__import__(\"os\").getcwd()"}),
    );
    assert!(
        unsafe_expr
            .message
            .contains("not a Blender simple expression"),
        "{unsafe_expr:?}"
    );

    // rna.set on the expression: a simple one is stored and drives.
    h.ok("rna.set", json!({"path": EXPR, "value": "lift * 4"}));
    assert_eq!(h.driven_z(), 2.0);

    // rna.set: over the limit, nothing stored.
    let over = h.err("rna.set", json!({"path": EXPR, "value": long}));
    assert_eq!(over.code, ErrorCode::ValidationError);
    assert!(over.message.contains("255"), "{over:?}");
    assert_eq!(h.expression(), "lift * 4");

    // rna.set: does not compile, nothing stored.
    let broken = h.err("rna.set", json!({"path": EXPR, "value": "lift *"}));
    assert_eq!(broken.code, ErrorCode::ValidationError);
    assert!(broken.message.contains("does not compile"), "{broken:?}");
    assert_eq!(h.expression(), "lift * 4");

    // rna.set: a non-simple expression is refused and the previous one restored.
    let python = h.err(
        "rna.set",
        json!({"path": EXPR, "value": "__import__(\"os\").getcwd()"}),
    );
    assert_eq!(python.code, ErrorCode::DriverUnsafe);
    assert!(
        python.message.contains("not a Blender simple expression"),
        "{python:?}"
    );
    assert_eq!(python.details.as_ref().unwrap()["restored"], true);
    assert_eq!(h.expression(), "lift * 4");
    assert_eq!(h.driven_z(), 2.0);

    // A driver that is not SCRIPTED ignores its expression (animation_data.drivers.new makes an
    // AVERAGE one): the write names the type and the fix instead of storing dead text.
    h.ok("rna.set", json!({"path": TYPE, "value": "AVERAGE"}));
    let ignored = h.err("rna.set", json!({"path": EXPR, "value": "lift * 8"}));
    assert_eq!(ignored.code, ErrorCode::ValidationError);
    assert!(
        ignored
            .message
            .contains("AVERAGE driver, which ignores its expression"),
        "{ignored:?}"
    );
    assert_eq!(
        ignored.details.as_ref().unwrap()["fix"],
        json!({"cmd": "rna.set", "params": {"path": TYPE, "value": "SCRIPTED"}})
    );
    assert_eq!(h.expression(), "lift * 4");
}
