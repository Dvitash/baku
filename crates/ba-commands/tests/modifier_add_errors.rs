//! Regression: modifier.add error codes and name uniqueness.
//!
//! - Adding a modifier to an object whose type does not accept it (an EMPTY) is a
//!   scene-state problem, so it must be INVALID_STATE with a hint naming the object
//!   types that do accept modifiers (ba describe --errors: INVALID_STATE = wrong object type).
//! - An omitted name is derived from the type and auto-suffixed for uniqueness
//!   ("Subsurf", "Subsurf.001"). An explicit duplicate name must be rejected with
//!   INVALID_STATE instead of being silently renamed.
//! - constraint.add follows the same explicit-duplicate rule.
//!
//! Blender is initialised once without the GPU; nothing is rendered.

use ba_commands::handlers::{constraint, modifier};
use ba_commands::{CommandContext, HandlerFn, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

struct Harness<'a> {
    eng: &'a BlenderEngine,
    state: SessionState,
    cfg: BaConfig,
    specs: SpecRegistry,
    names: Vec<String>,
}

impl<'a> Harness<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut state = SessionState::new("modifier-add-errors-test");
        state.dirty = false;
        Self {
            eng,
            state,
            cfg: BaConfig::default(),
            specs: SpecRegistry::load_all(),
            names: Vec::new(),
        }
    }

    fn call(&mut self, handler: HandlerFn, params: Value) -> Result<Value, CommandError> {
        let mut ctx = CommandContext {
            engine: self.eng,
            state: &mut self.state,
            config: &mut self.cfg,
            registry: &self.specs,
            registered_commands: &self.names,
        };
        handler(&mut ctx, &params)
    }
}

fn expect_err(result: Result<Value, CommandError>, code: ErrorCode) -> CommandError {
    match result {
        Ok(value) => panic!("expected {code:?}, got Ok({value})"),
        Err(err) => {
            assert_eq!(err.code, code, "unexpected error: {}", err.message);
            assert!(
                err.fix_hint.is_some(),
                "every CommandError must carry a hint: {}",
                err.message
            );
            err
        }
    }
}

fn modifier_names(eng: &BlenderEngine, object: &str) -> Vec<String> {
    let digest: Value = serde_json::from_str(&eng.scene_state_digest_json().unwrap()).unwrap();
    digest["objects"][object]["modifiers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn constraint_names(eng: &BlenderEngine, object: &str) -> Vec<String> {
    let raw = eng
        .constraint_op_json("list", &json!({"object": object}).to_string())
        .unwrap();
    let list: Value = serde_json::from_str(&raw).unwrap();
    list.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn modifier_add_rejects_wrong_object_type_and_duplicate_names() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    eng.file_reset(320, 180, 4, 24).expect("file_reset");
    let mut h = Harness::new(&eng);

    eng.object_create("MESH", "Body").expect("mesh object");
    eng.object_create("EMPTY", "Rig").expect("empty object");

    // ---- wrong object type is INVALID_STATE, not VALIDATION_ERROR ----
    let wrong_type = expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "Rig", "type": "SUBSURF"}),
        ),
        ErrorCode::InvalidState,
    );
    let hint = wrong_type.fix_hint.as_deref().unwrap_or_default();
    assert!(
        hint.contains("MESH") && hint.contains("NODES"),
        "hint should name supported object types: {hint}"
    );
    assert_eq!(wrong_type.details.as_ref().unwrap()["object_type"], "EMPTY");
    assert!(
        modifier_names(&eng, "Rig").is_empty(),
        "a failed modifier.add must leave the stack untouched"
    );

    // An empty still accepts the NODES modifier it does support.
    h.call(
        modifier::handle_add,
        json!({"object": "Rig", "type": "NODES"}),
    )
    .expect("modifier.add NODES on EMPTY");

    // ---- omitted names derive from the type and auto-suffix ----
    let first = h
        .call(
            modifier::handle_add,
            json!({"object": "Body", "type": "SUBSURF"}),
        )
        .expect("first unnamed modifier");
    let second = h
        .call(
            modifier::handle_add,
            json!({"object": "Body", "type": "SUBSURF"}),
        )
        .expect("second unnamed modifier");
    assert_eq!(first["name"], "Subsurf");
    assert_eq!(second["name"], "Subsurf.001");
    assert_eq!(
        modifier_names(&eng, "Body"),
        vec!["Subsurf".to_string(), "Subsurf.001".to_string()]
    );

    // ---- an explicit duplicate is rejected, not silently renamed ----
    h.call(
        modifier::handle_add,
        json!({"object": "Body", "type": "BEVEL", "name": "Chamfer"}),
    )
    .expect("explicitly named modifier");
    let duplicate = expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "Body", "type": "BEVEL", "name": "Chamfer"}),
        ),
        ErrorCode::InvalidState,
    );
    let hint = duplicate.fix_hint.as_deref().unwrap_or_default();
    assert!(
        hint.contains("modifier.set"),
        "hint should point at modifier.set: {hint}"
    );
    assert_eq!(
        modifier_names(&eng, "Body"),
        vec![
            "Subsurf".to_string(),
            "Subsurf.001".to_string(),
            "Chamfer".to_string()
        ],
        "rejected duplicate must not add or rename anything"
    );

    // ---- constraint.add rejects explicit duplicates the same way ----
    h.call(
        constraint::handle_add,
        json!({"object": "Rig", "type": "COPY_LOCATION", "name": "Follow"}),
    )
    .expect("explicitly named constraint");
    let duplicate = expect_err(
        h.call(
            constraint::handle_add,
            json!({"object": "Rig", "type": "COPY_LOCATION", "name": "Follow"}),
        ),
        ErrorCode::InvalidState,
    );
    assert!(
        duplicate
            .fix_hint
            .unwrap_or_default()
            .contains("constraint.set")
    );
    assert_eq!(constraint_names(&eng, "Rig"), vec!["Follow".to_string()]);
}
