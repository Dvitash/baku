"""Snapshot, undo and branching command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

import re
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..registry import handler
from ..state import DaemonState

_UNDO_NAMES = {"-1", "undo", "previous", "prev"}
_SAFE_NAME_RE = re.compile(r"[^A-Za-z0-9._-]+")
_ROUND_DIGITS = 5


def _vec(values: Any) -> list[float]:
    return [round(float(v), _ROUND_DIGITS) for v in values]


def _object_entry(obj: Any) -> dict[str, Any]:
    """Compact, JSON-safe description of one object used for fast diffs."""
    entry: dict[str, Any] = {
        "type": obj.type,
        "location": _vec(obj.location),
        "rotation_euler": _vec(obj.rotation_euler),
        "scale": _vec(obj.scale),
        "parent": obj.parent.name if obj.parent is not None else None,
        "hide_render": bool(obj.hide_render),
        "hide_viewport": bool(obj.hide_viewport),
        "materials": [
            slot.material.name if slot.material is not None else None
            for slot in obj.material_slots
        ],
        "modifiers": [mod.name for mod in obj.modifiers],
        "data": obj.data.name if obj.data is not None else None,
    }
    if obj.type == "MESH" and obj.data is not None:
        entry["vertices"] = len(obj.data.vertices)
        entry["polygons"] = len(obj.data.polygons)
    return entry


def _scene_summary() -> dict[str, dict[str, Any]]:
    return {obj.name: _object_entry(obj) for obj in bpy.data.objects}


def _safe_filename(name: str) -> str:
    safe = _SAFE_NAME_RE.sub("_", name).strip("._")
    return safe or "snap"


def _timestamp() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def _get_snapshot(state: DaemonState, name: str) -> dict[str, Any]:
    meta = state.snapshots.get(name)
    if meta is None:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Snapshot '{name}' not found",
            {"name": name, "available": state.snapshot_order[-50:]},
        )
    return meta


def _next_auto_name(state: DaemonState) -> str:
    while True:
        state.snapshot_seq += 1
        candidate = f"snap-{state.snapshot_seq:04d}"
        if candidate not in state.snapshots:
            return candidate


def _find_previous(state: DaemonState, current: str | None) -> str | None:
    """Resolve one undo step: follow the parent chain, then snapshot_order."""
    if current is not None:
        meta = state.snapshots.get(current)
        if meta is not None:
            parent = meta.get("parent")
            if parent and parent in state.snapshots:
                return parent
    order = state.snapshot_order
    if current in order:
        idx = order.index(current)
        candidates = reversed(order[:idx])
    else:
        candidates = reversed(order)
    for candidate in candidates:
        if candidate != current and candidate in state.snapshots:
            return candidate
    return None


def _walk_back(state: DaemonState, steps: int) -> str:
    cursor = state.current_snapshot
    if cursor is None:
        if not state.snapshot_order:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                "No previous snapshot to undo to",
                {"current_snapshot": None},
            )
        # Without a current snapshot the newest snapshot is the natural undo target.
        cursor = state.snapshot_order[-1]
        remaining = max(0, steps - 1)
    else:
        remaining = max(1, steps)
    for _ in range(remaining):
        previous = _find_previous(state, cursor)
        if previous is None:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                "No previous snapshot to undo to",
                {"current_snapshot": state.current_snapshot, "steps": steps},
            )
        cursor = previous
    return cursor


def _restore(state: DaemonState, name: str) -> dict[str, Any]:
    meta = _get_snapshot(state, name)
    path = Path(meta["path"])
    if not path.is_file():
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Snapshot file for '{name}' is missing on disk",
            {"name": name, "path": str(path)},
        )
    t0 = time.perf_counter()
    bpy.ops.wm.open_mainfile(filepath=str(path), load_ui=False)
    restore_ms = (time.perf_counter() - t0) * 1000.0

    # Restoring behaves like a branch reset: the current branch's head moves to
    # the restored snapshot (undo stays on the branch it was invoked from).
    branch = state.current_branch
    state.branches[branch] = name
    state.current_snapshot = name
    state.dirty = False
    return {
        "name": name,
        "branch": branch,
        "objects": len(bpy.data.objects),
        "restore_ms": round(restore_ms, 2),
    }


def _switch_branch(state: DaemonState, branch: str, action: str = "switch") -> dict[str, Any]:
    if branch not in state.branches:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Branch '{branch}' not found",
            {"branch": branch, "available": sorted(state.branches)},
        )
    head = state.branches.get(branch)
    if head is not None and head not in state.snapshots:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Branch '{branch}' points at missing snapshot '{head}'",
            {"branch": branch, "snapshot": head},
        )
    state.current_branch = branch
    restored = False
    if head is not None:
        if head != state.current_snapshot:
            _restore(state, head)
            restored = True
        else:
            state.current_snapshot = head
    else:
        state.current_snapshot = None
    return {
        "action": action,
        "branch": state.current_branch,
        "snapshot": state.current_snapshot,
        "objects": len(bpy.data.objects),
        "restored": restored,
        "branches": dict(state.branches),
    }


def _public_meta(name: str, meta: dict[str, Any]) -> dict[str, Any]:
    summary = meta.get("summary") or {}
    return {
        "name": name,
        "path": meta.get("path", ""),
        "branch": meta.get("branch") or "main",
        "parent": meta.get("parent"),
        "note": meta.get("note"),
        "created_at": meta.get("created_at", ""),
        "bytes": int(meta.get("bytes", 0)),
        "objects": len(summary),
        "object_names": sorted(summary),
    }


@handler("snapshot.save")
def handle_save(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    name = (params.get("name") or "").strip() or None
    auto_named = name is None
    if name is None:
        name = _next_auto_name(state)

    safe = _safe_filename(name)
    path = Path(state.shm_dir) / f"{safe}.blend"
    for other_name, other in state.snapshots.items():
        if other_name != name and Path(other.get("path", "")) == path:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                (
                    f"Snapshot name '{name}' maps to the same file as existing "
                    f"snapshot '{other_name}'; choose a more distinct name"
                ),
                {"name": name, "conflict": other_name, "path": str(path)},
            )

    existing = state.snapshots.get(name)
    if existing is not None:
        parent = existing.get("parent")
    else:
        parent = state.branches.get(state.current_branch) or state.current_snapshot

    t0 = time.perf_counter()
    bpy.ops.wm.save_as_mainfile(filepath=str(path), copy=True)
    save_ms = (time.perf_counter() - t0) * 1000.0

    summary = _scene_summary()
    bytes_written = path.stat().st_size if path.is_file() else 0
    meta: dict[str, Any] = {
        "name": name,
        "path": str(path),
        "branch": state.current_branch,
        "parent": parent,
        "note": params.get("note"),
        "created_at": _timestamp(),
        "bytes": bytes_written,
        "summary": summary,
    }
    state.snapshots[name] = meta
    if name not in state.snapshot_order:
        state.snapshot_order.append(name)
    state.branches[state.current_branch] = name
    state.current_snapshot = name

    if auto_named:
        suffix = name.rsplit("-", 1)[-1]
        if suffix.isdigit():
            state.snapshot_seq = max(state.snapshot_seq, int(suffix))

    return {
        "name": name,
        "path": str(path),
        "branch": state.current_branch,
        "parent": parent,
        "created_at": meta["created_at"],
        "bytes": bytes_written,
        "objects": len(summary),
        "ms": round(save_ms, 2),
    }


@handler("snapshot.restore")
def handle_restore(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    name = params.get("name")
    steps = params.get("steps")
    if name is not None:
        normalized = name.strip()
        if normalized.lower() in _UNDO_NAMES:
            target = _walk_back(state, 1 if steps is None else -int(steps))
        else:
            _get_snapshot(state, normalized)
            target = normalized
    elif steps is not None:
        target = _walk_back(state, -int(steps))
    else:
        if state.current_snapshot is None:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                "No 'name' or 'steps' given and there is no current snapshot to restore",
                {"current_snapshot": None},
            )
        target = state.current_snapshot
    return _restore(state, target)


@handler("snapshot.list")
def handle_list(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    snapshots: list[dict[str, Any]] = []
    seen: set[str] = set()
    for name in state.snapshot_order:
        meta = state.snapshots.get(name)
        if meta is None or name in seen:
            continue
        seen.add(name)
        snapshots.append(_public_meta(name, meta))
    for name, meta in state.snapshots.items():
        if name not in seen:
            snapshots.append(_public_meta(name, meta))
    return {
        "current_branch": state.current_branch,
        "current_snapshot": state.current_snapshot,
        "branches": dict(state.branches),
        "snapshots": snapshots,
    }


@handler("snapshot.branch")
def handle_branch(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    branch = params.get("branch") or params.get("name")
    snapshot_name = params.get("snapshot")
    action = params.get("action")

    if branch is None and snapshot_name is None:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "snapshot.branch requires a branch 'name' (or 'branch') or a 'snapshot' to delete",
            {"branches": sorted(state.branches)},
        )

    if action is None:
        if branch not in state.branches or params.get("from_snapshot"):
            action = "create"
        else:
            action = "switch"

    if action == "delete":
        if snapshot_name is not None:
            meta = _get_snapshot(state, snapshot_name)
            path = Path(meta["path"])
            if path.is_file():
                try:
                    path.unlink()
                except OSError as exc:
                    raise CommandError(
                        ErrorCode.INVALID_STATE,
                        f"Could not delete snapshot file: {exc}",
                        {"name": snapshot_name, "path": str(path)},
                    ) from exc
            del state.snapshots[snapshot_name]
            if snapshot_name in state.snapshot_order:
                state.snapshot_order.remove(snapshot_name)
            parent = meta.get("parent")
            was_current = state.current_snapshot == snapshot_name
            for other_branch, head in list(state.branches.items()):
                if head == snapshot_name:
                    state.branches[other_branch] = parent if parent in state.snapshots else None
            if was_current:
                state.current_snapshot = state.branches.get(state.current_branch)
                if state.current_snapshot in state.snapshots:
                    _restore(state, state.current_snapshot)
            return {
                "action": "delete",
                "branch": state.current_branch,
                "snapshot": snapshot_name,
                "objects": len(bpy.data.objects),
                "restored": False,
                "branches": dict(state.branches),
            }

        if branch not in state.branches:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Branch '{branch}' not found",
                {"branch": branch, "available": sorted(state.branches)},
            )
        if branch == state.current_branch:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Cannot delete the current branch '{branch}'; switch to another branch first",
                {"branch": branch, "current_branch": state.current_branch},
            )
        if branch == "main":
            raise CommandError(
                ErrorCode.INVALID_STATE,
                "Cannot delete the root 'main' branch",
                {"branch": branch},
            )
        del state.branches[branch]
        return {
            "action": "delete",
            "branch": branch,
            "snapshot": None,
            "objects": len(bpy.data.objects),
            "restored": False,
            "branches": dict(state.branches),
        }

    if action == "create":
        if branch is None:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                "snapshot.branch action='create' requires a branch name",
                {},
            )
        from_snapshot = params.get("from_snapshot")
        if from_snapshot is not None:
            _get_snapshot(state, from_snapshot)
        elif branch in state.branches and not params.get("from_snapshot"):
            # Creating an existing branch without a new base is an idempotent switch.
            return _switch_branch(state, branch, action="create")

        head = from_snapshot or state.current_snapshot or state.branches.get(state.current_branch)
        state.branches[branch] = head
        if head is None:
            state.current_branch = branch
            state.current_snapshot = None
            return {
                "action": "create",
                "branch": branch,
                "snapshot": None,
                "objects": len(bpy.data.objects),
                "restored": False,
                "branches": dict(state.branches),
            }
        return _switch_branch(state, branch, action="create")

    # action == "switch"
    if branch is None:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "snapshot.branch action='switch' requires a branch name",
            {},
        )
    return _switch_branch(state, branch, action="switch")


@handler("snapshot.diff")
def handle_diff(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    name = params.get("name") or state.current_snapshot
    if name is None:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "No snapshot specified and there is no current snapshot to diff against",
            {"current_snapshot": None},
        )
    meta = _get_snapshot(state, name)
    before = meta.get("summary") or {}
    after = _scene_summary()
    added = sorted(set(after) - set(before))
    removed = sorted(set(before) - set(after))
    modified: dict[str, dict[str, dict[str, Any]]] = {}
    unchanged = 0
    for obj_name in sorted(set(before) & set(after)):
        old_entry = before[obj_name]
        new_entry = after[obj_name]
        fields: dict[str, dict[str, Any]] = {}
        for field in sorted(set(old_entry) | set(new_entry)):
            if field not in old_entry or field not in new_entry:
                continue
            if old_entry[field] != new_entry[field]:
                fields[field] = {"before": old_entry[field], "after": new_entry[field]}
        if fields:
            modified[obj_name] = fields
        else:
            unchanged += 1
    return {
        "snapshot": name,
        "branch": meta.get("branch") or state.current_branch,
        "added": added,
        "removed": removed,
        "modified": modified,
        "unchanged": unchanged,
    }
