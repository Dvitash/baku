"""Object constraint command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import get_object_or_raise, serialize_value
from ..registry import handler
from ..state import DaemonState


def _constraint_types() -> list[str]:
    """Return the canonical list of constraint type identifiers from RNA."""
    return [item.identifier for item in bpy.types.Constraint.bl_rna.properties["type"].enum_items]


def _validate_constraint_type(value: str) -> str:
    types = _constraint_types()
    if value not in types:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Unknown constraint type '{value}'. Available: {', '.join(types)}",
            {"type": value, "available": types},
        )
    return value


def _constraint_or_raise(obj: Any, name: str) -> Any:
    con = obj.constraints.get(name)
    if con is None:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Constraint '{name}' not found on object '{obj.name}'",
            {
                "object": obj.name,
                "constraint": name,
                "available": [c.name for c in obj.constraints],
            },
        )
    return con


def _resolve_target(value: Any) -> Any:
    """Resolve a target object name (or null/empty) into an Object or None."""
    if value is None:
        return None
    if isinstance(value, str):
        if value == "":
            return None
        return get_object_or_raise(value)
    raise CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"target must be an object name or null, got {type(value).__name__}",
        {"target": value},
    )


def _resolve_pointer_value(value: Any, key: str) -> Any:
    """Resolve an object-valued constraint property, accepting name or {"object": name}."""
    if value is None:
        return None
    if isinstance(value, str):
        return get_object_or_raise(value) if value else None
    if isinstance(value, dict):
        name = value.get("object") or value.get("name")
        if not isinstance(name, str) or not name:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{key}' expects an object name or {{'object': name}}",
                {"property": key, "value": value},
            )
        return get_object_or_raise(name)
    raise CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"Property '{key}' expects an object name or null, got {type(value).__name__}",
        {"property": key, "value": value},
    )


def _coerce_scalar(prop: Any, value: Any, key: str) -> Any:
    if prop.type == "BOOLEAN":
        if isinstance(value, bool):
            return value
        if isinstance(value, int) and value in (0, 1):
            return bool(value)
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Property '{key}' expects a boolean, got {type(value).__name__}",
            {"property": key, "value": value},
        )
    if prop.type == "INT":
        if isinstance(value, bool) or not isinstance(value, int):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{key}' expects an integer, got {type(value).__name__}",
                {"property": key, "value": value},
            )
        return value
    if prop.type == "FLOAT":
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{key}' expects a number, got {type(value).__name__}",
                {"property": key, "value": value},
            )
        return float(value)
    if prop.type == "STRING":
        if not isinstance(value, str):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{key}' expects a string, got {type(value).__name__}",
                {"property": key, "value": value},
            )
        return value
    raise CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"Property '{key}' has unsupported type {prop.type}",
        {"property": key, "type": prop.type},
    )


def _apply_prop(con: Any, key: str, value: Any) -> None:
    """Apply one arbitrary RNA property to a constraint with clear errors."""
    prop = con.bl_rna.properties.get(key)
    writable = sorted(
        p.identifier
        for p in con.bl_rna.properties
        if not p.is_readonly and p.identifier != "rna_type"
    )
    if prop is None:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Unknown property '{key}' for constraint type {con.type}",
            {"property": key, "type": con.type, "available": writable},
        )
    if prop.is_readonly:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Property '{key}' on constraint type {con.type} is read-only",
            {"property": key, "type": con.type},
        )

    if prop.type == "POINTER":
        fixed = prop.fixed_type.identifier if prop.fixed_type else ""
        if fixed != "Object":
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                (
                    f"Property '{key}' expects a {fixed or 'datablock'} reference; "
                    "only Object references are supported in props"
                ),
                {"property": key, "fixed_type": fixed},
            )
        resolved = _resolve_pointer_value(value, key)
    elif prop.type == "ENUM":
        if not isinstance(value, str):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{key}' expects an enum string, got {type(value).__name__}",
                {"property": key, "value": value},
            )
        resolved = value
    elif prop.is_array:
        if not isinstance(value, (list, tuple)):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{key}' expects an array of length {prop.array_length}, got {type(value).__name__}",
                {"property": key, "array_length": prop.array_length},
            )
        if len(value) != prop.array_length:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{key}' expects an array of length {prop.array_length}, got {len(value)}",
                {"property": key, "array_length": prop.array_length, "value": list(value)},
            )
        resolved = [_coerce_scalar(prop, item, key) for item in value]
    else:
        resolved = _coerce_scalar(prop, value, key)

    try:
        setattr(con, key, resolved)
    except (TypeError, ValueError, RuntimeError) as exc:
        details: dict[str, Any] = {"property": key, "value": value, "type": con.type}
        if prop.type == "ENUM":
            details["available"] = [item.identifier for item in prop.enum_items]
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Cannot set property '{key}' on constraint type {con.type}: {exc}",
            details,
        ) from exc


def _require_property(con: Any, key: str) -> None:
    """Reject top-level fields that the chosen constraint type does not expose."""
    if con.bl_rna.properties.get(key) is None:
        available = sorted(
            p.identifier
            for p in con.bl_rna.properties
            if not p.is_readonly and p.identifier != "rna_type"
        )
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Constraint type {con.type} has no '{key}' property",
            {"property": key, "type": con.type, "available": available},
        )


def _apply_common(con: Any, params: dict[str, Any]) -> None:
    if "target" in params:
        _require_property(con, "target")
        con.target = _resolve_target(params["target"])
    if "subtarget" in params:
        _require_property(con, "subtarget")
        con.subtarget = str(params["subtarget"] or "")
    if "influence" in params:
        con.influence = float(params["influence"])
    if "mute" in params:
        con.mute = bool(params["mute"])
    for key, value in (params.get("props") or {}).items():
        _apply_prop(con, key, value)


def _evaluated_transform(obj: Any) -> dict[str, Any]:
    """Return the depsgraph-evaluated world transform of an object."""
    bpy.context.view_layer.update()
    depsgraph = bpy.context.evaluated_depsgraph_get()
    depsgraph.update()
    matrix = obj.evaluated_get(depsgraph).matrix_world.copy()
    location, _rotation, _scale = matrix.decompose()
    return {
        "location": serialize_value(location),
        "rotation_euler": serialize_value(matrix.to_euler()),
        "matrix_world": serialize_value(matrix),
    }


def _constraint_result(obj: Any, con: Any) -> dict[str, Any]:
    target = getattr(con, "target", None)
    return {
        "object": obj.name,
        "name": con.name,
        "type": con.type,
        "target": target.name if target is not None else None,
        "subtarget": getattr(con, "subtarget", "") or "",
        "influence": round(float(con.influence), 5),
        "mute": bool(con.mute),
        "index": obj.constraints.find(con.name),
        "count": len(obj.constraints),
        "evaluated": _evaluated_transform(obj),
    }


@handler("constraint.add")
def handle_add(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    ctype = _validate_constraint_type(params["type"])
    name = params.get("name")
    if name and obj.constraints.get(name) is not None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Constraint '{name}' already exists on object '{obj.name}'; use constraint.set to update it",
            {"object": obj.name, "constraint": name},
        )

    try:
        con = obj.constraints.new(type=ctype)
    except (TypeError, RuntimeError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Cannot add constraint type '{ctype}': {exc}",
            {"type": ctype, "available": _constraint_types()},
        ) from exc

    try:
        if name:
            con.name = name
        _apply_common(con, params)
    except Exception:
        # Never leave a half-configured constraint behind on failure.
        obj.constraints.remove(con)
        raise

    return _constraint_result(obj, con)


@handler("constraint.set")
def handle_set(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    con = _constraint_or_raise(obj, params["name"])
    _apply_common(con, params)
    return _constraint_result(obj, con)


@handler("constraint.remove")
def handle_remove(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    con = _constraint_or_raise(obj, params["name"])
    name = con.name
    obj.constraints.remove(con)
    return {
        "object": obj.name,
        "name": name,
        "removed": True,
        "remaining": len(obj.constraints),
    }
