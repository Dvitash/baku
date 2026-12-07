//! Lazy depsgraph evaluation.
//!
//! A scene change only tags the depsgraph; evaluating it rebuilds the relations of the whole
//! scene when objects, drivers or actions were added, which grows with the scene. Commands
//! that used to evaluate their changes at once now record the evaluation as pending
//! (`mark`), and every command not listed in `PASSES` runs it first (`flush`). Each
//! command therefore starts from the same scene as when every change was evaluated at once,
//! while a script or CLI sequence of scene changes pays one evaluation instead of one per call.
//!
//! The evaluation also writes animated and driven values back into original properties. A
//! command in `PASSES` that reads or writes original properties of an ID with animation data
//! flushes first (`flush_if_animated`, `flush_if_path_animated`), so a postponed evaluation
//! never overwrites a value it wrote and it never reads one that evaluation would have changed.

use crate::SessionState;
use crate::handlers::scene::{rna_key, rna_opt};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;

/// Evaluation a flush has to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pending {
    /// Re-evaluate what was tagged (`BKE_scene_graph_update_tagged`).
    Tagged,
    /// Re-evaluate the current frame (`BKE_scene_graph_update_for_newframe`), as inserting
    /// keyframes did.
    NewFrame,
}

/// Commands that run without the pending evaluation: they neither read evaluated state nor
/// write what it would change (or flush themselves when they would).
const PASSES: &[&str] = &[
    "anim.keyframe",
    "material.assign",
    "mesh.bmesh_ops",
    "mesh.from_data",
    "modifier.add",
    "object.create",
    "object.delete",
    "object.duplicate",
    "object.set",
    "object.transform",
    "rig.drive",
    "rna.set",
];

pub fn passes(cmd: &str) -> bool {
    PASSES.contains(&cmd)
}

/// Record that `kind` of evaluation is pending (the stronger kind wins).
pub fn mark(state: &mut SessionState, kind: Pending) {
    state.eval_pending = state.eval_pending.max(Some(kind));
}

/// Mark `kind` when the shim reports it left the evaluation out (`"evaluated": false`);
/// a library without lazy evaluation evaluates and does not say so.
pub(crate) fn mark_if_deferred(state: &mut SessionState, reply: &serde_json::Value, kind: Pending) {
    if reply.get("evaluated").and_then(serde_json::Value::as_bool) == Some(false) {
        mark(state, kind);
    }
}
/// Run the pending evaluation, if any.
pub fn flush(engine: &BlenderEngine, state: &mut SessionState) -> Result<(), CommandError> {
    let Some(kind) = state.eval_pending.take() else {
        return Ok(());
    };
    let frame = (kind == Pending::NewFrame)
        .then(|| current_frame(engine))
        .flatten();
    match frame {
        Some(frame) => engine.scene_set_frame(frame),
        // A sub-frame position would be lost by re-setting the frame: evaluate the tags only.
        None => engine.depsgraph_update(),
    }
    .map_err(|e| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Depsgraph evaluation failed: {}", e.message),
        )
    })
}

/// The current frame when it is a whole frame.
fn current_frame(engine: &BlenderEngine) -> Option<i32> {
    let subframe = rna_opt(engine, "scene.frame_subframe").and_then(|v| v.as_f64());
    if subframe != Some(0.0) {
        return None;
    }
    rna_opt(engine, "scene.frame_current")
        .and_then(|v| v.as_i64())
        .map(|f| f as i32)
}

/// Flush when an evaluation is pending and one of `objects` has animation data, whose
/// evaluation writes into the object's original properties. Returns whether one has.
pub(crate) fn flush_if_animated(
    engine: &BlenderEngine,
    state: &mut SessionState,
    objects: &[String],
) -> Result<bool, CommandError> {
    let any = objects
        .iter()
        .any(|name| animated(engine, &format!("{}.animation_data", rna_key(name))));
    if any {
        flush(engine, state)?;
    }
    Ok(any)
}

/// Flush when an evaluation is pending and an ID on the way to the RNA `path` has animation
/// data. Every prefix that ends before a `.` is tried; only IDs have `animation_data`.
pub(crate) fn flush_if_path_animated(
    engine: &BlenderEngine,
    state: &mut SessionState,
    path: &str,
) -> Result<(), CommandError> {
    if state.eval_pending.is_none() {
        return Ok(());
    }
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let bytes = path.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if quoted {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => quoted = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => quoted = true,
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b'.' if depth == 0 && animated(engine, &format!("{}.animation_data", &path[..i])) => {
                return flush(engine, state);
            }
            _ => {}
        }
    }
    Ok(())
}

fn animated(engine: &BlenderEngine, animation_data_path: &str) -> bool {
    rna_opt(engine, animation_data_path).is_some_and(|v| !v.is_null())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passing_commands_are_known_mutating_commands() {
        let specs = ba_spec::SpecRegistry::load_all();
        for cmd in PASSES {
            let spec = specs.get(cmd).unwrap_or_else(|| panic!("{cmd} has a spec"));
            assert!(spec.mutating, "{cmd} is mutating");
        }
        assert!(!passes("scene.inspect"));
        assert!(!passes("rna.get"));
    }

    #[test]
    fn stronger_pending_kind_wins() {
        let mut state = SessionState::new("teartest-eval-mark");
        mark(&mut state, Pending::NewFrame);
        mark(&mut state, Pending::Tagged);
        assert_eq!(state.eval_pending, Some(Pending::NewFrame));
    }
}
