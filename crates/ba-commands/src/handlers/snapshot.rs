//! snapshot.* handlers: RAM-backed (/dev/shm on Linux) checkpoints, undo, branches and
//! rich scene-state diff (owned by RS-10).
//!
//! Snapshots are plain .blend copies written with the direct C ABI
//! (ba_file_save/ba_file_open), so every snapshot is a complete scene that can
//! also be recovered after a daemon restart. The compact JSON digest from
//! ba_scene_state_digest_json is stored alongside each snapshot so
//! snapshot.diff never has to load a file or run Blender's dependency graph.
//!
//! SHIM_TODO(ba_scene_state_digest_json): include drivers/fcurves attached to
//! shape keys, node trees and the scene (today only object-level animation data
//! is covered).
//! SHIM_TODO(ba_scene_state_digest_json): a node's `storage` struct is not in the
//! material fingerprint, so colour-ramp stops and curve widgets are still invisible;
//! Object.color and pass_index, object data (light energy, camera lens, mesh
//! attributes), modifier settings, the world and the scene's render settings are not
//! in the digest at all.

use crate::diff::compute_digest_diff;
use crate::handlers::session::map_shim_err;
use crate::state::SnapshotMeta;
use crate::{CommandContext, HandlerRegistry, SessionState};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const UNDO_NAMES: [&str; 4] = ["-1", "undo", "previous", "prev"];

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// RFC 3339 UTC timestamp without pulling in a date-time crate.
fn iso_utc(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

/// Howard Hinnant's civil_from_days (days since 1970-01-01 -> Y/M/D).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

/// Filesystem-safe file stem: keeps ASCII alphanumerics, '.', '_', '-' and
/// collapses everything else into single underscores (old M1 behaviour).
fn safe_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_was_sep = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
            last_was_sep = false;
        } else if !last_was_sep {
            out.push('_');
            last_was_sep = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == '_');
    if trimmed.is_empty() {
        "snap".to_string()
    } else {
        trimmed.to_string()
    }
}

fn next_auto_name(state: &mut SessionState) -> String {
    loop {
        state.snapshot_seq += 1;
        let candidate = format!("snap-{:04}", state.snapshot_seq);
        if !state.snapshots.contains_key(&candidate) {
            return candidate;
        }
    }
}

fn snapshot_not_found(state: &SessionState, name: &str) -> CommandError {
    let available: Vec<&String> = state
        .snapshot_order
        .iter()
        .rev()
        .take(50)
        .filter(|n| state.snapshots.contains_key(*n))
        .collect();
    CommandError::new(
        ErrorCode::NotFound,
        format!("Snapshot '{}' not found", name),
    )
    .with_hint("Run snapshot.list to see available snapshots, or snapshot.save to create one.")
    .with_details(json!({"name": name, "available": available}))
}

/// The params are valid but the session has no current snapshot to default to:
/// a state error, not a params error.
fn no_current_snapshot(state: &SessionState, message: &str) -> CommandError {
    CommandError::new(ErrorCode::InvalidState, message)
        .with_hint("Save a snapshot first with snapshot.save, or pass name.")
        .with_details(json!({
            "current_branch": state.current_branch,
            "current_snapshot": Value::Null,
            "snapshots": state.snapshot_order,
        }))
}

fn require_snapshot<'a>(
    state: &'a SessionState,
    name: &str,
) -> Result<&'a SnapshotMeta, CommandError> {
    state
        .snapshots
        .get(name)
        .ok_or_else(|| snapshot_not_found(state, name))
}

fn parse_digest(raw: &str, context: &str) -> Result<Value, CommandError> {
    serde_json::from_str(raw).map_err(|e| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Invalid scene-state digest while {}: {}", context, e),
        )
        .with_hint("This is an internal shim/JSON bug; report it with the scene loaded.")
    })
}

fn live_digest(engine: &BlenderEngine, context: &str) -> Result<Value, CommandError> {
    let raw = engine.scene_state_digest_json().map_err(|e| {
        map_shim_err(e).with_hint("Ensure a .blend is open (session.reset or session.open).")
    })?;
    parse_digest(&raw, context)
}

fn object_count(digest: &Value) -> usize {
    digest
        .get("objects")
        .and_then(Value::as_object)
        .map(|m| m.len())
        .unwrap_or(0)
}

fn object_names(digest: &Value) -> Vec<String> {
    digest
        .get("objects")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

fn live_object_count(engine: &BlenderEngine) -> Result<usize, CommandError> {
    Ok(object_count(&live_digest(engine, "counting objects")?))
}

fn find_previous(state: &SessionState, current: Option<&str>) -> Option<String> {
    if let Some(current) = current
        && let Some(meta) = state.snapshots.get(current)
        && let Some(parent) = meta.parent.as_deref()
        && state.snapshots.contains_key(parent)
    {
        return Some(parent.to_string());
    }
    let order = &state.snapshot_order;
    let start = current.and_then(|c| order.iter().position(|n| n == c));
    let candidates: Box<dyn Iterator<Item = &String>> = match start {
        Some(idx) => Box::new(order[..idx].iter().rev()),
        None => Box::new(order.iter().rev()),
    };
    for candidate in candidates {
        if Some(candidate.as_str()) != current && state.snapshots.contains_key(candidate) {
            return Some(candidate.clone());
        }
    }
    None
}

fn walk_back(state: &SessionState, steps: i64) -> Result<String, CommandError> {
    let steps = steps.max(1);
    let mut cursor = match state.current_snapshot.as_ref() {
        Some(current) => current.clone(),
        None => {
            let newest = state.snapshot_order.last().cloned().ok_or_else(|| {
                CommandError::new(ErrorCode::NotFound, "No previous snapshot to undo to")
                    .with_hint("Create a checkpoint with snapshot.save before making changes.")
            })?;
            if steps == 1 {
                return Ok(newest);
            }
            newest
        }
    };

    let remaining = if state.current_snapshot.is_some() {
        steps
    } else {
        steps - 1
    };
    for _ in 0..remaining {
        cursor = find_previous(state, Some(&cursor)).ok_or_else(|| {
            CommandError::new(ErrorCode::NotFound, "No previous snapshot to undo to")
                .with_hint("Create more checkpoints with snapshot.save.")
                .with_details(json!({"current_snapshot": state.current_snapshot, "steps": steps}))
        })?;
    }
    Ok(cursor)
}

// ---------------------------------------------------------------------------
// Core operations (public so integration tests can drive them without the
// spec registry; the registered handlers below are thin wrappers).
// ---------------------------------------------------------------------------

pub fn save(
    engine: &BlenderEngine,
    state: &mut SessionState,
    params: &Value,
) -> Result<Value, CommandError> {
    let requested = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if params.get("name").and_then(Value::as_str).is_some() && requested.is_none() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "Snapshot name must not be empty",
        )
        .with_hint("Omit 'name' for an auto-generated snap-NNNN, or pass a non-empty name."));
    }
    let auto_named = requested.is_none();
    let name = match requested {
        Some(name) => name.to_string(),
        None => next_auto_name(state),
    };
    let note = params
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let path = state
        .shm_dir
        .join(format!("{}.blend", safe_filename(&name)));
    if let Some((other, _)) = state
        .snapshots
        .iter()
        .find(|(other_name, meta)| *other_name != &name && meta.path == path)
    {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!(
                "Snapshot name '{}' maps to the same file as existing snapshot '{}'",
                name, other
            ),
        )
        .with_hint(
            "Choose a more distinct name (ASCII letters, digits, '.', '_' and '-' are kept).",
        )
        .with_details(json!({"name": name, "conflict": other, "path": path.to_string_lossy()})));
    }

    let parent = match state.snapshots.get(&name) {
        Some(existing) => existing.parent.clone(),
        None => state
            .branches
            .get(&state.current_branch)
            .cloned()
            .flatten()
            .or_else(|| state.current_snapshot.clone()),
    };

    let t0 = Instant::now();
    let bytes = engine.file_save(&path, true, false).map_err(|e| {
        map_shim_err(e).with_hint(format!(
            "Snapshots are written to {}. Check free space and permissions there (RAM-backed: /dev/shm on Linux; set BLENDER_AGENT_SHM_DIR to move it).",
            state.shm_dir.display()
        ))
    })?;
    let save_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let digest = live_digest(engine, "recording a snapshot")?;
    let objects = object_count(&digest);
    let created_at = now_epoch();
    let branch = state.current_branch.clone();

    state.snapshots.insert(
        name.clone(),
        SnapshotMeta {
            name: name.clone(),
            path: path.clone(),
            branch: branch.clone(),
            parent: parent.clone(),
            note: note.clone(),
            created_at,
            bytes,
            objects,
            digest,
        },
    );
    if !state.snapshot_order.contains(&name) {
        state.snapshot_order.push(name.clone());
    }
    state.branches.insert(branch.clone(), Some(name.clone()));
    state.current_snapshot = Some(name.clone());

    if auto_named
        && let Some((_, suffix)) = name.rsplit_once('-')
        && let Ok(seq) = suffix.parse::<u64>()
    {
        state.snapshot_seq = state.snapshot_seq.max(seq);
    }

    Ok(json!({
        "name": name,
        "path": path.to_string_lossy(),
        "branch": branch,
        "parent": parent,
        "note": if note.is_empty() { Value::Null } else { json!(note) },
        "created_at": iso_utc(created_at),
        "bytes": bytes,
        "object_count": objects,
        "elapsed_ms": (save_ms * 100.0).round() / 100.0,
    }))
}

fn restore_to(
    engine: &BlenderEngine,
    state: &mut SessionState,
    name: &str,
) -> Result<Value, CommandError> {
    let (path, exists) = {
        let meta = require_snapshot(state, name)?;
        (meta.path.clone(), meta.path.is_file())
    };
    if !exists {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Snapshot file for '{}' is missing on disk", name),
        )
        .with_hint("Delete the stale entry with snapshot.branch action=delete snapshot=..., then save again.")
        .with_details(json!({"name": name, "path": path.to_string_lossy()})));
    }

    let t0 = Instant::now();
    let objects = engine.file_open(&path, false).map_err(|e| {
        map_shim_err(e).with_hint("The snapshot .blend may be corrupt; save a fresh checkpoint.")
    })?;
    let restore_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Restoring is a branch reset: the current branch head moves to the
    // restored snapshot; the branch itself stays current.
    let branch = state.current_branch.clone();
    state
        .branches
        .insert(branch.clone(), Some(name.to_string()));
    state.current_snapshot = Some(name.to_string());
    state.filepath = path.to_string_lossy().to_string();
    state.dirty = false;

    Ok(json!({
        "name": name,
        "branch": branch,
        "object_count": objects,
        "elapsed_ms": (restore_ms * 100.0).round() / 100.0,
    }))
}

pub fn restore(
    engine: &BlenderEngine,
    state: &mut SessionState,
    params: &Value,
) -> Result<Value, CommandError> {
    let name_param = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let steps = params.get("steps").and_then(Value::as_i64);

    let target = if let Some(raw) = name_param {
        if UNDO_NAMES.contains(&raw.to_ascii_lowercase().as_str()) {
            walk_back(state, steps.map(|s| -s).unwrap_or(1))?
        } else {
            if !state.snapshots.contains_key(raw) {
                return Err(snapshot_not_found(state, raw));
            }
            raw.to_string()
        }
    } else if let Some(steps) = steps {
        walk_back(state, -steps)?
    } else {
        state.current_snapshot.clone().ok_or_else(|| {
            no_current_snapshot(
                state,
                "No 'name' or 'steps' given and there is no current snapshot to restore",
            )
        })?
    };

    restore_to(engine, state, &target)
}

pub fn list(
    engine: &BlenderEngine,
    state: &SessionState,
    _params: &Value,
) -> Result<Value, CommandError> {
    let mut seen = BTreeSet::new();
    let mut snapshots = Vec::new();
    for name in &state.snapshot_order {
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(meta) = state.snapshots.get(name) {
            snapshots.push(public_meta(meta));
        }
    }
    for (name, meta) in &state.snapshots {
        if seen.insert(name.clone()) {
            snapshots.push(public_meta(meta));
        }
    }
    Ok(json!({
        "current_branch": state.current_branch,
        "current_snapshot": state.current_snapshot,
        "branches": branch_rows(&state.branches),
        "snapshots": snapshots,
        "object_count": live_object_count(engine)?,
    }))
}

/// Branches as [{name, head}] rows (head: the branch's head snapshot, null when empty).
fn branch_rows(branches: &BTreeMap<String, Option<String>>) -> Value {
    branches
        .iter()
        .map(|(name, head)| json!({"name": name, "head": head}))
        .collect()
}

/// Turn a name -> changed fields map into [{name, changes}] rows, in name order.
fn modified_rows(modified: &mut Value) {
    if let Value::Object(map) = modified.take() {
        *modified = map
            .into_iter()
            .map(|(name, changes)| json!({"name": name, "changes": changes}))
            .collect();
    }
}

fn public_meta(meta: &SnapshotMeta) -> Value {
    let names = object_names(&meta.digest);
    let objects = if meta.objects == 0 {
        names.len()
    } else {
        meta.objects
    };
    json!({
        "name": meta.name,
        "path": meta.path.to_string_lossy(),
        "branch": if meta.branch.is_empty() { "main".to_string() } else { meta.branch.clone() },
        "parent": meta.parent,
        "note": if meta.note.is_empty() { Value::Null } else { json!(meta.note) },
        "created_at": iso_utc(meta.created_at),
        "bytes": meta.bytes,
        "object_count": objects,
        "objects": names,
    })
}

fn switch_branch(
    engine: &BlenderEngine,
    state: &mut SessionState,
    branch: &str,
    action: &str,
) -> Result<Value, CommandError> {
    if !state.branches.contains_key(branch) {
        let available: Vec<&String> = state.branches.keys().collect();
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Branch '{}' not found", branch),
        )
        .with_hint("Use snapshot.list to see branches, or action=create to make one.")
        .with_details(json!({"branch": branch, "available": available})));
    }
    let head = state.branches.get(branch).cloned().flatten();
    if let Some(head_name) = head.as_deref()
        && !state.snapshots.contains_key(head_name)
    {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!(
                "Branch '{}' points at missing snapshot '{}'",
                branch, head_name
            ),
        )
        .with_hint("Delete the broken branch or create a new snapshot on it.")
        .with_details(json!({"branch": branch, "snapshot": head_name})));
    }

    state.current_branch = branch.to_string();
    let mut restored = false;
    if let Some(head_name) = head {
        if state.current_snapshot.as_deref() != Some(head_name.as_str()) {
            restore_to(engine, state, &head_name)?;
            restored = true;
        } else {
            state.current_snapshot = Some(head_name);
        }
    } else {
        state.current_snapshot = None;
    }

    Ok(json!({
        "action": action,
        "branch": state.current_branch,
        "snapshot": state.current_snapshot,
        "object_count": live_object_count(engine)?,
        "restored": restored,
        "branches": branch_rows(&state.branches),
    }))
}

pub fn branch(
    engine: &BlenderEngine,
    state: &mut SessionState,
    params: &Value,
) -> Result<Value, CommandError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let snapshot_name = params
        .get("snapshot")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if name.is_none() && snapshot_name.is_none() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "params.name: missing required parameter (snapshot.branch requires a branch 'name' or a 'snapshot' to delete)",
        )
        .with_hint(
            "Example: {\"action\":\"create\",\"name\":\"detail\",\"from_snapshot\":\"base\"}",
        )
        .with_details(json!({"branches": state.branches.keys().collect::<Vec<_>>()})));
    }

    let action = match params.get("action").and_then(Value::as_str) {
        Some(action) => action.to_string(),
        None => {
            if name.is_some_and(|n| !state.branches.contains_key(n))
                || params.get("from_snapshot").is_some()
            {
                "create".to_string()
            } else {
                "switch".to_string()
            }
        }
    };

    match action.as_str() {
        "delete" => {
            if let Some(snapshot_name) = snapshot_name {
                let (path, parent, was_current) = {
                    let meta = require_snapshot(state, snapshot_name)?;
                    (
                        meta.path.clone(),
                        meta.parent.clone(),
                        state.current_snapshot.as_deref() == Some(snapshot_name),
                    )
                };
                if path.is_file() {
                    std::fs::remove_file(&path).map_err(|e| {
                        CommandError::new(
                            ErrorCode::InvalidState,
                            format!("Could not delete snapshot file: {}", e),
                        )
                        .with_hint(
                            "Check filesystem permissions for the session snapshot directory (BLENDER_AGENT_SHM_DIR moves it).",
                        )
                        .with_details(
                            json!({"name": snapshot_name, "path": path.to_string_lossy()}),
                        )
                    })?;
                }
                state.snapshots.remove(snapshot_name);
                state.snapshot_order.retain(|n| n.as_str() != snapshot_name);
                let parent = parent.filter(|p| state.snapshots.contains_key(p));
                // Children move up to the deleted snapshot's parent so the
                // parent graph stays a forest: a later save reusing the
                // deleted name must not close a cycle through them.
                for meta in state.snapshots.values_mut() {
                    if meta.parent.as_deref() == Some(snapshot_name) {
                        meta.parent = parent.clone();
                    }
                }
                for head in state.branches.values_mut() {
                    if head.as_deref() == Some(snapshot_name) {
                        *head = parent.clone();
                    }
                }
                let mut restored = false;
                if was_current {
                    state.current_snapshot =
                        state.branches.get(&state.current_branch).cloned().flatten();
                    if let Some(head) = state.current_snapshot.clone()
                        && state.snapshots.contains_key(&head)
                    {
                        restore_to(engine, state, &head)?;
                        restored = true;
                    }
                }
                return Ok(json!({
                    "action": "delete",
                    "branch": state.current_branch,
                    "snapshot": snapshot_name,
                    "object_count": live_object_count(engine)?,
                    "restored": restored,
                    "branches": branch_rows(&state.branches),
                }));
            }

            let Some(branch_name) = name else {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "snapshot.branch action=delete requires a branch name or a snapshot name",
                )
                .with_hint("Pass {\"action\":\"delete\",\"name\":\"branch\"} or {\"action\":\"delete\",\"snapshot\":\"snap-0001\"}."));
            };
            if !state.branches.contains_key(branch_name) {
                let available: Vec<&String> = state.branches.keys().collect();
                return Err(CommandError::new(
                    ErrorCode::NotFound,
                    format!("Branch '{}' not found", branch_name),
                )
                .with_hint("Run snapshot.list to see branch names.")
                .with_details(json!({"branch": branch_name, "available": available})));
            }
            if branch_name == state.current_branch {
                return Err(CommandError::new(
                    ErrorCode::InvalidState,
                    format!(
                        "Cannot delete the current branch '{}'; switch to another branch first",
                        branch_name
                    ),
                )
                .with_hint("Switch with snapshot.branch action=switch before deleting.")
                .with_details(
                    json!({"branch": branch_name, "current_branch": state.current_branch}),
                ));
            }
            if branch_name == "main" {
                return Err(CommandError::new(
                    ErrorCode::InvalidState,
                    "Cannot delete the root 'main' branch",
                )
                .with_hint("'main' is the root branch; delete the snapshots on it instead."));
            }
            state.branches.remove(branch_name);
            Ok(json!({
                "action": "delete",
                "branch": branch_name,
                "snapshot": Value::Null,
                "object_count": live_object_count(engine)?,
                "restored": false,
                "branches": branch_rows(&state.branches),
            }))
        }
        "create" => {
            let Some(branch_name) = name else {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "params.name: missing required parameter (snapshot.branch action=create requires a branch name)",
                )
                .with_hint("Example: {\"action\":\"create\",\"name\":\"detail\"}"));
            };
            let from_snapshot = params.get("from_snapshot").and_then(Value::as_str);
            if let Some(from) = from_snapshot {
                if !state.snapshots.contains_key(from) {
                    return Err(snapshot_not_found(state, from));
                }
            } else if state.branches.contains_key(branch_name) {
                // Creating an existing branch without a new base is an
                // idempotent switch.
                return switch_branch(engine, state, branch_name, "create");
            }

            let head = from_snapshot
                .map(str::to_string)
                .or_else(|| state.current_snapshot.clone())
                .or_else(|| state.branches.get(&state.current_branch).cloned().flatten());
            state.branches.insert(branch_name.to_string(), head.clone());
            if head.is_none() {
                state.current_branch = branch_name.to_string();
                state.current_snapshot = None;
                return Ok(json!({
                    "action": "create",
                    "branch": branch_name,
                    "snapshot": Value::Null,
                    "object_count": live_object_count(engine)?,
                    "restored": false,
                    "branches": branch_rows(&state.branches),
                }));
            }
            switch_branch(engine, state, branch_name, "create")
        }
        "switch" => {
            let Some(branch_name) = name else {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "params.name: missing required parameter (snapshot.branch action=switch requires a branch name)",
                )
                .with_hint("Example: {\"action\":\"switch\",\"name\":\"main\"}"));
            };
            switch_branch(engine, state, branch_name, "switch")
        }
        other => Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("Unknown snapshot.branch action '{}'", other),
        )
        .with_hint("action must be 'create', 'switch' or 'delete'.")),
    }
}

pub fn diff(
    engine: &BlenderEngine,
    state: &SessionState,
    params: &Value,
) -> Result<Value, CommandError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| state.current_snapshot.clone())
        .ok_or_else(|| {
            no_current_snapshot(
                state,
                "No snapshot specified and there is no current snapshot to diff against",
            )
        })?;
    let meta = require_snapshot(state, &name)?;
    if meta.digest.is_null() {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Snapshot '{}' has no recorded scene-state digest", name),
        )
        .with_hint("Re-create it with snapshot.save (older snapshots only stored file copies)."));
    }
    let after = live_digest(engine, "diffing the live scene")?;
    let mut result = compute_digest_diff(&meta.digest, &after);
    modified_rows(&mut result["modified"]);
    if let Some(materials) = result.get_mut("materials") {
        modified_rows(&mut materials["modified"]);
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert("snapshot".to_string(), json!(name));
        obj.insert(
            "branch".to_string(),
            json!(if meta.branch.is_empty() {
                state.current_branch.clone()
            } else {
                meta.branch.clone()
            }),
        );
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Command handlers
// ---------------------------------------------------------------------------

fn handle_save(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    save(ctx.engine, ctx.state, params)
}

fn handle_restore(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    restore(ctx.engine, ctx.state, params)
}

fn handle_list(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    list(ctx.engine, ctx.state, params)
}

fn handle_branch(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    branch(ctx.engine, ctx.state, params)
}

fn handle_diff(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    diff(ctx.engine, ctx.state, params)
}

pub fn register(reg: &mut HandlerRegistry) {
    // Handler names are independent of the CommandSpec registry owned by
    // RS-03; dispatch validates params against those specs.
    reg.register("snapshot.save", handle_save);
    reg.register("snapshot.restore", handle_restore);
    reg.register("snapshot.list", handle_list);
    reg.register("snapshot.branch", handle_branch);
    reg.register("snapshot.diff", handle_diff);
}
