"""Snapshot, undo and branching command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

_SNAPSHOT_META_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "path": {"type": "string"},
        "branch": {"type": "string"},
        "parent": {"type": ["string", "null"]},
        "note": {"type": ["string", "null"]},
        "created_at": {"type": "string"},
        "bytes": {"type": "integer"},
        "objects": {"type": "integer"},
        "object_names": {"type": "array", "items": {"type": "string"}},
    },
    "required": ["name", "path", "branch", "bytes"],
}

_DIFF_FIELD_SCHEMA = {
    "type": "object",
    "properties": {
        "before": {},
        "after": {},
    },
    "required": ["before", "after"],
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="snapshot.save",
        category="snapshot",
        summary="Save the current scene to a RAM-backed /dev/shm snapshot.",
        description=(
            "Writes a copy of the live scene to a .blend file inside the session's "
            "RAM-backed snapshot directory (~3-6 ms) without changing the active "
            "filepath. Registers the snapshot on the current branch, making it the "
            "branch head and the current snapshot; the previous branch head becomes "
            "its parent for undo. A compact object summary (type, transform, parent, "
            "visibility, materials, modifiers, vertex counts) is recorded so "
            "snapshot.diff can compare scenes without loading files. If 'name' is "
            "omitted an auto-generated name such as 'snap-0001' is used. Re-using an "
            "existing snapshot name overwrites that snapshot in place."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 128,
                    "description": "Snapshot name. Auto-generated as snap-NNNN when omitted.",
                },
                "note": {
                    "type": "string",
                    "maxLength": 1024,
                    "description": "Optional human-readable note stored with the snapshot.",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "path": {"type": "string"},
                "branch": {"type": "string"},
                "parent": {"type": ["string", "null"]},
                "created_at": {"type": "string"},
                "bytes": {"type": "integer"},
                "objects": {"type": "integer"},
                "ms": {"type": "number"},
            },
            "required": ["name", "path", "branch", "bytes", "objects"],
        },
        examples=[
            {"params": {}, "note": "Auto-named snapshot (snap-0001) of the current scene"},
            {
                "params": {"name": "base", "note": "Clean blockout before detail pass"},
                "note": "Named checkpoint with a note",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="snapshot.restore",
        category="snapshot",
        summary="Restore the live scene from a snapshot, previous snapshot, or undo step.",
        description=(
            "Opens the .blend file of a saved snapshot in the warm daemon and moves "
            "the current branch's head to it (a branch reset; the branch itself does "
            "not change, so undo stays on the branch it was invoked from). Accepts "
            "an explicit 'name', the special names "
            "'-1'/'undo' (equivalent to steps=-1), or 'steps' to walk back N snapshots "
            "along the parent chain, falling back to snapshot_order. With neither "
            "'name' nor 'steps' the current snapshot is reloaded. Raises NOT_FOUND if "
            "the snapshot (or previous snapshot) does not exist."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "Snapshot name to restore. '-1', 'undo' or 'previous' restore the "
                        "previous snapshot (same as steps=-1)."
                    ),
                },
                "steps": {
                    "type": "integer",
                    "minimum": -100,
                    "maximum": -1,
                    "description": "Walk back this many snapshots from the current one.",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "branch": {"type": "string"},
                "objects": {"type": "integer"},
                "restore_ms": {"type": "number"},
            },
            "required": ["name", "branch", "objects", "restore_ms"],
        },
        examples=[
            {"params": {"name": "base"}, "note": "Restore a named snapshot"},
            {"params": {"steps": -1}, "note": "Undo to the previous snapshot"},
            {"params": {"name": "-1"}, "note": "Undo shorthand"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="snapshot.list",
        category="snapshot",
        summary="List snapshots, branches, and the current branch/snapshot.",
        description=(
            "Returns the branch map (branch name -> head snapshot or null), the "
            "current branch and snapshot, and all snapshots in creation order with "
            "their metadata and object-name list. Use this to inspect undo history "
            "and available branch heads before restoring."
        ),
        params_schema={
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "current_branch": {"type": "string"},
                "current_snapshot": {"type": ["string", "null"]},
                "branches": {
                    "type": "object",
                    "additionalProperties": {"type": ["string", "null"]},
                },
                "snapshots": {
                    "type": "array",
                    "items": _SNAPSHOT_META_SCHEMA,
                },
            },
            "required": ["current_branch", "current_snapshot", "branches", "snapshots"],
        },
        examples=[{"params": {}, "note": "Inspect undo history and branches"}],
        mutating=False,
    ),
    CommandSpec(
        name="snapshot.branch",
        category="snapshot",
        summary="Create, switch, or delete snapshot branches.",
        description=(
            "Manages named snapshot branches. 'create' (the default when the branch "
            "does not exist) creates the branch from 'from_snapshot' or the current "
            "snapshot and switches to it; 'switch' (the default when the branch "
            "exists) makes the branch current and restores its head snapshot; 'delete' "
            "removes the branch reference, or deletes a snapshot when 'snapshot' is "
            "given (updating branch heads that referenced it to its parent). The "
            "current branch and 'main' cannot be deleted."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "switch", "delete"],
                    "description": "Branch operation; defaults to create for new branches, switch otherwise.",
                },
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 128,
                    "description": "Branch name.",
                },
                "branch": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 128,
                    "description": "Alias for 'name'.",
                },
                "from_snapshot": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Snapshot to branch from (defaults to the current snapshot).",
                },
                "snapshot": {
                    "type": "string",
                    "minLength": 1,
                    "description": "With action=delete, delete this snapshot instead of a branch.",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "switch", "delete"]},
                "branch": {"type": "string"},
                "snapshot": {"type": ["string", "null"]},
                "objects": {"type": "integer"},
                "restored": {"type": "boolean"},
                "branches": {
                    "type": "object",
                    "additionalProperties": {"type": ["string", "null"]},
                },
            },
            "required": ["action", "branch", "snapshot", "objects"],
        },
        examples=[
            {
                "params": {"action": "create", "name": "detail-pass", "from_snapshot": "base"},
                "note": "Branch from a checkpoint and switch to it",
            },
            {"params": {"action": "switch", "name": "main"}, "note": "Switch back to main"},
            {"params": {"action": "delete", "name": "detail-pass"}, "note": "Delete a branch reference"},
            {"params": {"action": "delete", "snapshot": "snap-0007"}, "note": "Delete a snapshot"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="snapshot.diff",
        category="snapshot",
        summary="Diff the live scene against a snapshot's recorded object summary.",
        description=(
            "Compares the live scene's compact object map against the summary stored "
            "when 'name' was saved (default: the current snapshot) without loading any "
            ".blend file. Returns added object names (live only), removed object names "
            "(snapshot only), and per-object field changes such as location, "
            "rotation_euler, scale, parent, visibility, materials, modifiers and "
            "vertex counts, each as {before, after}. Raises NOT_FOUND for unknown "
            "snapshots."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Snapshot to compare against (defaults to current snapshot).",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "snapshot": {"type": "string"},
                "branch": {"type": "string"},
                "added": {"type": "array", "items": {"type": "string"}},
                "removed": {"type": "array", "items": {"type": "string"}},
                "modified": {
                    "type": "object",
                    "additionalProperties": {
                        "type": "object",
                        "additionalProperties": _DIFF_FIELD_SCHEMA,
                    },
                },
                "unchanged": {"type": "integer"},
            },
            "required": ["snapshot", "added", "removed", "modified"],
        },
        examples=[
            {"params": {}, "note": "Diff live scene against current snapshot"},
            {"params": {"name": "base"}, "note": "Diff against a named checkpoint"},
        ],
        mutating=False,
    ),
]
