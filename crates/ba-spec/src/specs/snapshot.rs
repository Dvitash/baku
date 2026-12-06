use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn snapshot_meta_schema() -> Value {
    json!({
        "type": "object",
        "description": "Metadata for one saved snapshot.",
        "properties": {
            "name": {"type": "string"},
            "path": {"type": "string", "description": "Absolute path of the .blend copy in the session's RAM-backed snapshot directory (/dev/shm on Linux, the temp dir elsewhere)."},
            "branch": {"type": "string", "description": "Branch the snapshot was saved on."},
            "parent": {"type": ["string", "null"], "description": "Previous snapshot on the branch, or null for the first snapshot."},
            "note": {"type": ["string", "null"]},
            "created_at": {"type": "string", "description": "Creation time as an ISO-8601 UTC string."},
            "bytes": {"type": "integer", "minimum": 0, "description": "Size of the snapshot .blend in bytes."},
            "object_count": {"type": "integer", "minimum": 0, "description": "Object count recorded when saved."},
            "objects": {"type": "array", "items": {"type": "string"}, "description": "Sorted object names recorded when saved."}
        },
        "required": ["name", "path", "branch", "parent", "note", "created_at", "bytes", "object_count", "objects"]
    })
}

/// Branch rows of snapshot.list and snapshot.branch.
fn branch_rows_schema() -> Value {
    json!({
        "type": "array",
        "description": "Every branch with its head snapshot (null for an empty branch), in name order.",
        "items": {
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "head": {"type": ["string", "null"]}
            },
            "required": ["name", "head"],
            "additionalProperties": false
        }
    })
}

/// snapshot.diff rows: one per changed object or material, its changed fields keyed by field.
fn modified_rows_schema(description: &str) -> Value {
    json!({
        "type": "array",
        "description": description,
        "items": {
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "changes": {
                    "type": "object",
                    "description": "Field name -> {before: snapshot value, after: live value}.",
                    "additionalProperties": diff_field_schema()
                }
            },
            "required": ["name", "changes"],
            "additionalProperties": false
        }
    })
}

fn diff_field_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "before": {"description": "Value recorded in the snapshot (any JSON value)."},
            "after": {"description": "Current value in the live scene (any JSON value)."}
        },
        "required": ["before", "after"]
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "snapshot.save".into(),
            category: "snapshot".into(),
            summary: "Save an in-memory snapshot of the scene for undo, diff and branching. Use it before risky edits; session.save writes a durable .blend.".into(),
            description: "Writes a copy of the live scene to a .blend file in the session's RAM-backed snapshot directory (/dev/shm on Linux, the temp dir elsewhere) without changing the active filepath, then records a compact scene digest (objects, transforms, visibility, materials, modifiers, vertex counts, custom properties, drivers, fcurves, materials). The snapshot becomes the current branch's head and the current snapshot; the previous head becomes its parent, which is what snapshot.restore steps back through. If name is omitted an auto-generated name such as 'snap-0001' is used. Re-using an existing name overwrites that snapshot in place, keeping its parent.".into(),
            when_to_use: "Use before any risky batch of edits, at the end of a good-looking stage, or whenever you want a cheap checkpoint to compare against or return to. Prefer this over session.save inside an exploratory session: it is RAM-backed, fast, and does not touch the working .blend. Use session.save for durable files and asset.export for interchange formats.".into(),
            side_effects: "Creates or overwrites a .blend file in the snapshot directory and updates the current branch head. Does not change the active scene or filepath. Consumes RAM roughly equal to the scene size. Re-using a name destroys the previous contents of that snapshot.".into(),
            cost_hint: "Writes an in-memory .blend; grows with scene size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Snapshot name (letters, digits, '.', '_' and '-' are kept; other characters become '_'). Auto-generated as snap-NNNN when omitted."},
                    "note": {"type": "string", "maxLength": 1024, "description": "Optional human-readable note stored with the snapshot."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "path": {"type": "string"},
                    "branch": {"type": "string"},
                    "parent": {"type": ["string", "null"]},
                    "created_at": {"type": "string"},
                    "bytes": {"type": "integer", "minimum": 0},
                    "object_count": {"type": "integer", "minimum": 0},
                    "elapsed_ms": {"type": "number", "description": "Wall time spent saving, in milliseconds."}
                },
                "required": ["name", "path", "branch", "parent", "created_at", "bytes", "object_count", "elapsed_ms"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Auto-named checkpoint (snap-0001) of the current scene.".into() },
                CommandExample { params: json!({"name": "base", "note": "Clean blockout before detail pass"}), note: "Named checkpoint with a note, later restorable via snapshot.restore name='base'.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "snapshot.restore".into(),
            category: "snapshot".into(),
            summary: "Restore the scene from a named snapshot, 'undo', or N steps back. Use snapshot.list to find names and session.open to load an unrelated file.".into(),
            description: "Opens the snapshot's .blend in the daemon and moves the current branch head to it (a branch reset, not a branch switch). Provide name for a specific snapshot, or name '-1'/'undo'/'previous' to move one step back, or steps=-1..-100 to walk N snapshots back along parents then creation order. With neither name nor steps, the current snapshot is reloaded (INVALID_STATE when there is none). Raises NOT_FOUND when the target (or a further undo step) does not exist.".into(),
            when_to_use: "Use to undo a batch of edits, A/B a look against a checkpoint, or return to a branch head. Use snapshot.list first if unsure what exists. Use snapshot.branch to switch branches without moving the current branch's head; use session.open to load an unrelated file.".into(),
            side_effects: "Replaces all in-memory scene data with the snapshot contents, moves the current branch head, clears the dirty flag. Unsaved changes made since the snapshot are lost. The snapshot files themselves are not modified.".into(),
            cost_hint: "Reloads an in-memory .blend; grows with scene size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Snapshot name. '-1', 'undo' and 'previous' mean one step back (same as steps=-1)."},
                    "steps": {"type": "integer", "minimum": -100, "maximum": -1, "description": "Walk back this many snapshots from the current one (negative integer, -1 = previous)."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Snapshot that was restored."},
                    "branch": {"type": "string", "description": "Current branch; unchanged by a restore."},
                    "object_count": {"type": "integer", "minimum": 0},
                    "elapsed_ms": {"type": "number", "description": "Wall time spent loading, in milliseconds."}
                },
                "required": ["name", "branch", "object_count", "elapsed_ms"]
            }),
            examples: vec![
                CommandExample { params: json!({"name": "base"}), note: "Return to the named 'base' checkpoint.".into() },
                CommandExample { params: json!({"steps": -1}), note: "Undo one snapshot.".into() },
                CommandExample { params: json!({"name": "-1"}), note: "Undo shorthand equivalent to steps=-1.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "snapshot.list".into(),
            category: "snapshot".into(),
            summary: "List snapshots, branches and the current branch and head. Use it to find names for snapshot.restore and snapshot.diff.".into(),
            description: "Returns the current branch and snapshot, every branch with its head, and every snapshot in creation order with path, parent, note, creation time, size, object count and sorted object names. Use it to understand the undo history before restoring, switching, diffing, or deleting.".into(),
            when_to_use: "Use before snapshot.restore, snapshot.branch, or snapshot.diff when the exact snapshot or branch name is unknown, and after crash recovery to see what history survived. Use session.info for a one-line snapshot summary; use snapshot.diff to see actual scene differences.".into(),
            side_effects: "None.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "current_branch": {"type": "string"},
                    "current_snapshot": {"type": ["string", "null"]},
                    "branches": branch_rows_schema(),
                    "snapshots": {"type": "array", "items": snapshot_meta_schema()},
                    "object_count": {"type": "integer", "minimum": 0, "description": "Objects in the live scene."}
                },
                "required": ["current_branch", "current_snapshot", "branches", "snapshots", "object_count"]
            }),
            examples: vec![CommandExample { params: json!({}), note: "Inspect undo history and branch heads.".into() }],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "snapshot.branch".into(),
            category: "snapshot".into(),
            summary: "Create, switch or delete a snapshot branch, or delete one snapshot. Use snapshot.save for linear checkpoints.".into(),
            description: "Manages named snapshot branches. action='create' creates the branch at from_snapshot (default: current snapshot), switches to it, and makes it current. action='switch' makes an existing branch current and restores its head snapshot when it differs from the live snapshot. action='delete' removes a branch reference, or, when snapshot is given, deletes that snapshot's file and repoints branch heads and its child snapshots at its parent. The default action is create for an unknown branch and switch for an existing one. The current branch and 'main' cannot be deleted.".into(),
            when_to_use: "Use to explore alternatives from a checkpoint without disturbing the main undo line, then switch back. Use snapshot.save for linear checkpoints, snapshot.restore for undo on the current branch, and snapshot.diff to compare a branch head against the live scene.".into(),
            side_effects: "create/switch may replace the live scene by restoring the target head and clear dirty. delete removes branch metadata or a snapshotted .blend file; snapshots only referenced by that branch become unreachable. The current branch and 'main' are protected from deletion.".into(),
            cost_hint: "Cheap; switching restores a snapshot when the head differs.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["create", "switch", "delete"], "description": "Branch operation. Defaults to create for an unknown branch, switch for an existing one."},
                    "name": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Branch name."},
                    "from_snapshot": {"type": "string", "minLength": 1, "description": "Snapshot to branch from for action=create (default: current snapshot)."},
                    "snapshot": {"type": "string", "minLength": 1, "description": "With action=delete, delete this snapshot instead of a branch."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["create", "switch", "delete"]},
                    "branch": {"type": "string", "description": "Current branch after the operation."},
                    "snapshot": {"type": ["string", "null"], "description": "Current snapshot/head after the operation."},
                    "object_count": {"type": "integer", "minimum": 0, "description": "Object count in the live scene after the operation."},
                    "restored": {"type": "boolean", "description": "True when the live scene was reloaded from a snapshot."},
                    "branches": branch_rows_schema()
                },
                "required": ["action", "branch", "snapshot", "object_count", "restored", "branches"]
            }),
            examples: vec![
                CommandExample { params: json!({"action": "create", "name": "detail-pass", "from_snapshot": "base"}), note: "Fork a new branch at 'base' and switch to it.".into() },
                CommandExample { params: json!({"action": "switch", "name": "main"}), note: "Return to main and restore its head.".into() },
                CommandExample { params: json!({"action": "delete", "name": "detail-pass"}), note: "Remove a branch reference.".into() },
                CommandExample { params: json!({"action": "delete", "snapshot": "snap-0007"}), note: "Delete one snapshot and repoint branches at its parent.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "snapshot.diff".into(),
            category: "snapshot".into(),
            summary: "List what changed in the live scene since a snapshot: added, removed, renamed and modified objects with before and after values. Use it to verify an edit; snapshot.restore reverts.".into(),
            description: "Compares the live scene against the digest stored when the snapshot was saved, without loading any file. Returns added object names (live only), removed object names (snapshot only), renamed objects as {before, after} names, per-object modified fields as {before, after}, and a count of unchanged objects. Compared fields include location, rotation, scale, parent, visibility, materials, modifier list, mesh vertex/polygon counts, custom properties, drivers (expressions/validity), fcurves/keyframe digests and material node/link changes. A rename is reported only in renamed (never as removed + added) when exactly one removed and one added object share type, object data, parent and material slots; objects without data (empties) are never paired. A renamed object's other changes appear in modified under its new name. Ambiguous pairs stay removed + added. materials uses the same shape, matching renamed materials by identical node/link counts and node digest.".into(),
            when_to_use: "Use to verify what an edit actually changed, to report a delta to a human, or to decide whether a checkpoint is still current. Use snapshot.list to inspect metadata only; use scene.inspect to read the live scene without a baseline; use snapshot.restore when you want to revert rather than inspect.".into(),
            side_effects: "None; the live scene and snapshots are untouched. Bounding boxes and research-only data are not part of the digest.".into(),
            cost_hint: "Cheap; grows with objects, drivers, F-curves and materials.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Snapshot to compare against (default: the current snapshot; INVALID_STATE when there is none)."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "snapshot": {"type": "string"},
                    "branch": {"type": ["string", "null"], "description": "Branch the snapshot belongs to."},
                    "added": {"type": "array", "items": {"type": "string"}, "description": "Objects present only in the live scene."},
                    "removed": {"type": "array", "items": {"type": "string"}, "description": "Objects present only in the snapshot."},
                    "renamed": {
                        "type": "array",
                        "description": "Objects present under a new name: before is the snapshot name, after the live name.",
                        "items": {
                            "type": "object",
                            "properties": {"before": {"type": "string"}, "after": {"type": "string"}},
                            "required": ["before", "after"]
                        }
                    },
                    "modified": modified_rows_schema("Changed objects in name order (a renamed object under its live name)."),
                    "materials": {
                        "type": "object",
                        "description": "The same comparison for materials.",
                        "properties": {
                            "added": {"type": "array", "items": {"type": "string"}},
                            "removed": {"type": "array", "items": {"type": "string"}},
                            "renamed": {"type": "array", "items": {"type": "object", "properties": {"before": {"type": "string"}, "after": {"type": "string"}}, "required": ["before", "after"]}},
                            "modified": modified_rows_schema("Changed materials in name order.")
                        }
                    },
                    "unchanged": {"type": "integer", "minimum": 0, "description": "Objects whose digest is identical."}
                },
                "required": ["snapshot", "branch", "added", "removed", "renamed", "modified", "unchanged"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Compare the live scene to the current snapshot.".into() },
                CommandExample { params: json!({"name": "base"}), note: "Compare against the named 'base' checkpoint.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
