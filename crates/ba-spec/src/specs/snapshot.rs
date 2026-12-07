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
            "parent": {"type": ["string", "null"], "description": "Previous snapshot on the branch; null for the first."},
            "note": {"type": ["string", "null"]},
            "created_at": {"type": "string", "description": "Creation time as an ISO-8601 UTC string."},
            "bytes": {"type": "integer", "minimum": 0, "description": "Size of the snapshot .blend."},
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
        "description": "Every branch with its head snapshot, in name order.",
        "items": {
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "head": {"type": ["string", "null"], "description": "Head snapshot of the branch; null when the branch is empty."}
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
            summary: "Saves an in-memory .blend snapshot of the live scene plus a scene digest, for restore, diff and branching. Use session.save for a durable .blend.".into(),
            description: "Writes to the session's RAM-backed snapshot directory (/dev/shm on Linux, temp dir elsewhere); active filepath unchanged.\nBecomes the current branch head and current snapshot; previous head becomes its parent, which snapshot.restore steps back through.\nDigest covers objects, transforms, visibility, materials, modifiers, vertex counts, custom properties, drivers, fcurves.\nRe-using an existing name overwrites that snapshot in place and keeps its parent.".into(),
            side_effects: "Creates or overwrites a .blend in the snapshot directory, updates the current branch head, and consumes RAM.".into(),
            cost_hint: "Grows with scene size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Snapshot name; letters, digits, '.', '_' and '-' are kept, other characters become '_'. Auto-generated as snap-NNNN when omitted."},
                    "note": {"type": "string", "maxLength": 1024, "description": "Human-readable note stored with the snapshot."}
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
                    "elapsed_ms": {"type": "number", "description": "Wall time spent saving."}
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
            summary: "Restores the scene from a named snapshot or N steps back, resetting the current branch head to it. Use snapshot.branch to switch branches, session.open to load an unrelated file.".into(),
            description: "Opens the snapshot's .blend in the daemon; branch reset, not a branch switch.\nWith neither name nor steps, reloads the current snapshot; INVALID_STATE when there is none.\nNOT_FOUND when the target or a further undo step does not exist.".into(),
            side_effects: "Replaces all in-memory scene data, moves the current branch head, clears the dirty flag; unsaved changes since the snapshot are lost and snapshot files are untouched.".into(),
            cost_hint: "Reloads an in-memory .blend; grows with scene size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Snapshot name; '-1', 'undo' and 'previous' mean one step back, same as steps=-1."},
                    "steps": {"type": "integer", "minimum": -100, "maximum": -1, "description": "Walk back this many snapshots from the current one, along parents then creation order."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Snapshot that was restored."},
                    "branch": {"type": "string", "description": "Current branch; unchanged by a restore."},
                    "object_count": {"type": "integer", "minimum": 0},
                    "elapsed_ms": {"type": "number", "description": "Wall time spent loading."}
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
            summary: "Lists snapshots, branches, and the current branch and head. Use snapshot.diff for actual scene differences, session.info for a one-line snapshot summary.".into(),
            description: "Snapshots are listed in creation order.\nSource of exact names for snapshot.restore, snapshot.branch and snapshot.diff.".into(),
            side_effects: "".into(),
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
            description: "create: branches at from_snapshot, switches to it, makes it current.\nswitch: makes an existing branch current; restores its head snapshot when it differs from the live snapshot.\ndelete: removes the branch reference; with snapshot, deletes that snapshot's file and repoints branch heads and its child snapshots at its parent.\nThe current branch and 'main' cannot be deleted. Snapshots only referenced by a deleted branch become unreachable.".into(),
            side_effects: "May replace the live scene by restoring the target head and clear dirty; delete removes branch metadata or a snapshotted .blend file.".into(),
            cost_hint: "Cheap; switching restores a snapshot when the head differs.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["create", "switch", "delete"], "description": "Branch operation. Defaults to create for an unknown name, switch for an existing one."},
                    "name": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Branch name."},
                    "from_snapshot": {"type": "string", "minLength": 1, "description": "Snapshot to branch from with action=create. Defaults to the current snapshot."},
                    "snapshot": {"type": "string", "minLength": 1, "description": "With action=delete, delete this snapshot instead of the branch."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["create", "switch", "delete"]},
                    "branch": {"type": "string", "description": "Current branch after the operation."},
                    "snapshot": {"type": ["string", "null"], "description": "Current head after the operation."},
                    "object_count": {"type": "integer", "minimum": 0, "description": "Objects in the live scene after the operation."},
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
            summary: "Lists objects and materials added, removed, renamed or modified in the live scene since a snapshot, with before/after values. Use snapshot.restore to revert.".into(),
            description: "Compares the live scene against the snapshot's stored digest; no file is loaded.\nDigest fields: location, rotation, scale, parent, visibility, materials, modifier list, mesh vertex/polygon counts, custom properties, drivers (expressions/validity), fcurve/keyframe digests, material node/link changes. Bounding boxes and research-only data are excluded.\nRename pairing: exactly one removed and one added object sharing type, object data, parent and material slots; objects without data (empties) are never paired; ambiguous pairs stay in removed + added.\nMaterials are paired by identical node/link counts and node digest.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap; grows with objects, drivers, F-curves and materials.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Snapshot to compare against. Defaults to the current snapshot; INVALID_STATE when there is none."}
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
                        "description": "Objects present under a new name; never also listed in removed or added.",
                        "items": {
                            "type": "object",
                            "properties": {"before": {"type": "string"}, "after": {"type": "string"}},
                            "required": ["before", "after"]
                        }
                    },
                    "modified": modified_rows_schema("Changed objects in name order; a renamed object appears under its live name."),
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
