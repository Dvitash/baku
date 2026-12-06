//! Snapshot tree invariants: deleting a snapshot re-parents its children so a
//! later save reusing the deleted name cannot form a parent cycle (undo must
//! always reach a root), and defaulting to a missing current snapshot is a
//! state error, not a params error.

use ba_commands::SessionState;
use ba_commands::handlers::snapshot as snap;
use ba_protocol::ErrorCode;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

fn parents(engine: &BlenderEngine, state: &SessionState) -> Vec<(String, Value)> {
    snap::list(engine, state, &json!({})).unwrap()["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap().to_string(), s["parent"].clone()))
        .collect()
}

#[test]
fn snapshot_tree_delete_reparents_and_no_current_is_state_error() {
    let engine = BlenderEngine::init_default(false).expect("ba_init failed");
    let mut state = SessionState::new("test-snapshot-tree");
    engine.file_reset(64, 64, 1, 24).unwrap();

    // No current snapshot: schema-valid params, so INVALID_STATE with a hint.
    for err in [
        snap::restore(&engine, &mut state, &json!({})).unwrap_err(),
        snap::diff(&engine, &state, &json!({})).unwrap_err(),
    ] {
        assert_eq!(err.code, ErrorCode::InvalidState, "{}", err.message);
        assert!(
            err.fix_hint.as_deref().unwrap().contains("snapshot.save"),
            "{:?}",
            err.fix_hint
        );
    }
    // Genuinely missing params stay VALIDATION_ERROR and name the path.
    let err = snap::branch(&engine, &mut state, &json!({})).unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError);
    assert!(err.message.starts_with("params.name:"), "{}", err.message);

    // save s1; save (snap-0001, parent s1); delete s1; save s1.
    engine.object_create("EMPTY", "Alpha").unwrap();
    snap::save(&engine, &mut state, &json!({"name": "s1"})).unwrap();
    let auto = snap::save(&engine, &mut state, &json!({})).unwrap();
    assert_eq!(auto["name"], "snap-0001");
    assert_eq!(auto["parent"], "s1");
    let s1_path = state.snapshots["s1"].path.clone();
    snap::branch(
        &engine,
        &mut state,
        &json!({"action": "delete", "snapshot": "s1"}),
    )
    .unwrap();
    assert!(!s1_path.exists(), "deleted snapshot's file left behind");
    assert_eq!(
        parents(&engine, &state),
        vec![("snap-0001".to_string(), Value::Null)],
        "child of a deleted root must become a root"
    );

    let resaved = snap::save(&engine, &mut state, &json!({"name": "s1"})).unwrap();
    assert_eq!(resaved["parent"], "snap-0001");
    assert_eq!(
        parents(&engine, &state),
        vec![
            ("snap-0001".to_string(), Value::Null),
            ("s1".to_string(), json!("snap-0001")),
        ]
    );

    // Undo from the re-saved s1 walks to the root, then NOT_FOUND.
    let undone = snap::restore(&engine, &mut state, &json!({"name": "-1"})).unwrap();
    assert_eq!(undone["name"], "snap-0001");
    let err = snap::restore(&engine, &mut state, &json!({"name": "-1"})).unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    snap::restore(&engine, &mut state, &json!({"name": "s1"})).unwrap();
    let err = snap::restore(&engine, &mut state, &json!({"steps": -2})).unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    // Deleting a middle snapshot links its child to its own parent.
    snap::save(&engine, &mut state, &json!({"name": "s2"})).unwrap();
    snap::save(&engine, &mut state, &json!({"name": "s3"})).unwrap();
    snap::branch(
        &engine,
        &mut state,
        &json!({"action": "delete", "snapshot": "s2"}),
    )
    .unwrap();
    assert_eq!(state.snapshots["s3"].parent.as_deref(), Some("s1"));
    snap::save(&engine, &mut state, &json!({"name": "s2"})).unwrap();
    assert_eq!(state.snapshots["s2"].parent.as_deref(), Some("s3"));
    // Every parent chain terminates.
    for start in state.snapshots.keys() {
        let mut cur = Some(start.clone());
        let mut hops = 0;
        while let Some(c) = cur {
            hops += 1;
            assert!(hops <= state.snapshots.len(), "parent cycle from {start}");
            cur = state.snapshots.get(&c).and_then(|m| m.parent.clone());
        }
    }
    let undone = snap::restore(&engine, &mut state, &json!({"steps": -3})).unwrap();
    assert_eq!(undone["name"], "snap-0001");

    state.clear_snapshots();
}
