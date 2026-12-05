"""Escape-hatch handlers: safe RNA paths, operators, and audited scripts (GPL-3.0-or-later)."""

from __future__ import annotations

import ast
import contextlib
import io
import json
import math
import re
import signal
import time
import traceback
from typing import Any

import bmesh
import bpy
import mathutils

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import serialize_value
from ..registry import handler
from ..state import DaemonState

_ATTR_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
_MAX_PATH = 2048
_MAX_HINT_NAMES = 40

# RNA data-block type identifiers mapped to their bpy.data collection.
_ID_COLLECTIONS = {
    "Action": "actions",
    "Armature": "armatures",
    "Camera": "cameras",
    "Collection": "collections",
    "Curve": "curves",
    "Image": "images",
    "Lattice": "lattices",
    "Light": "lights",
    "LightProbe": "lightprobes",
    "Material": "materials",
    "Mesh": "meshes",
    "NodeTree": "node_groups",
    "Object": "objects",
    "Scene": "scenes",
    "Sound": "sounds",
    "Speaker": "speakers",
    "Text": "texts",
    "Texture": "textures",
    "World": "worlds",
}


class _ScriptTimeout(Exception):
    """Raised by the SIGALRM handler when script.exec exceeds its deadline."""


def _raise_script_timeout(_signum: int, _frame: Any) -> None:
    raise _ScriptTimeout("script execution timed out")


# --------------------------------------------------------------------------- #
# RNA path parsing & resolution
# --------------------------------------------------------------------------- #


def _path_error(path: str, message: str, offset: int) -> CommandError:
    return CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"Invalid RNA path {path!r}: {message}",
        {"path": path, "offset": offset},
    )


def _parse_path(path: str) -> list[tuple[str, Any]]:
    """Parse a dot/bracket RNA path into ('attr', name) / ('index', key) tokens."""
    if not isinstance(path, str) or not path.strip():
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "RNA path must be a non-empty string",
            {"path": path},
        )
    source = path.strip()
    if len(source) > _MAX_PATH:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"RNA path exceeds {_MAX_PATH} characters",
            {"path_length": len(source)},
        )

    tokens: list[tuple[str, Any]] = []
    length = len(source)

    def parse_attr(pos: int) -> int:
        match = _ATTR_RE.match(source, pos)
        if match is None:
            raise _path_error(path, f"expected an attribute name at offset {pos}", pos)
        tokens.append(("attr", match.group(0)))
        return match.end()

    pos = parse_attr(0)
    while pos < length:
        char = source[pos]
        if char == ".":
            pos = parse_attr(pos + 1)
            continue
        if char != "[":
            raise _path_error(
                path,
                f"expected '.' or '[' at offset {pos}, found {char!r}",
                pos,
            )
        pos += 1
        while pos < length and source[pos].isspace():
            pos += 1
        if pos >= length:
            raise _path_error(path, "unterminated '[' at end of path", pos)
        if source[pos] in ("'", '"'):
            quote = source[pos]
            start = pos
            pos += 1
            escaped = False
            while pos < length:
                char = source[pos]
                if escaped:
                    escaped = False
                elif char == "\\":
                    escaped = True
                elif char == quote:
                    break
                pos += 1
            if pos >= length:
                raise _path_error(path, "unterminated string key", start)
            literal = source[start : pos + 1]
            pos += 1
            try:
                key = ast.literal_eval(literal)
            except (SyntaxError, ValueError) as exc:
                raise _path_error(path, f"invalid string key {literal!r}: {exc}", start) from exc
            if not isinstance(key, str):
                raise _path_error(path, "bracket keys must be strings or integers", start)
        else:
            start = pos
            while pos < length and source[pos] not in "]":
                pos += 1
            raw = source[start:pos].strip()
            try:
                key = int(raw)
            except ValueError as exc:
                raise _path_error(
                    path,
                    f"invalid array index {raw!r}; quote string keys",
                    start,
                ) from exc
        while pos < length and source[pos].isspace():
            pos += 1
        if pos >= length or source[pos] != "]":
            raise _path_error(path, "missing closing ']'", pos)
        pos += 1
        tokens.append(("index", key))
    return tokens


def _hint_names(target: Any) -> list[str]:
    """Return a bounded list of attribute/key names to help the caller."""
    try:
        bl_rna = getattr(target, "bl_rna", None)
        if bl_rna is not None:
            return sorted(prop.identifier for prop in bl_rna.properties)[:_MAX_HINT_NAMES]
        keys = getattr(target, "keys", None)
        if callable(keys):
            return sorted(str(key) for key in keys())[:_MAX_HINT_NAMES]
    except Exception:
        pass
    return []


def _root_for(tokens: list[tuple[str, Any]], path: str) -> tuple[Any, list[tuple[str, Any]]]:
    kind, first = tokens[0]
    if kind != "attr":
        raise _path_error(path, "path must start with an attribute name", 0)
    scene = bpy.context.scene
    if first == "scene":
        return scene, tokens[1:]
    if first == "data":
        return bpy.data, tokens[1:]
    if hasattr(bpy.data, first):
        return bpy.data, tokens
    if scene is not None and hasattr(scene, first):
        return scene, tokens
    raise CommandError(
        ErrorCode.NOT_FOUND,
        f"RNA path root '{first}' not found on bpy.data or bpy.context.scene",
        {
            "path": path,
            "root": first,
            "hint": "Prefix with 'data.' or 'scene.' or start from a bpy.data collection.",
            "available": _hint_names(bpy.data)[:_MAX_HINT_NAMES],
        },
    )


def _resolve_from(current: Any, tokens: list[tuple[str, Any]], path: str) -> Any:
    for position, (kind, key) in enumerate(tokens):
        if kind == "attr":
            try:
                current = getattr(current, key)
            except Exception as exc:
                raise CommandError(
                    ErrorCode.NOT_FOUND,
                    f"Attribute '{key}' not found at segment {position + 1} of {path!r}",
                    {
                        "path": path,
                        "segment": key,
                        "segment_index": position + 1,
                        "available": _hint_names(current),
                        "reason": str(exc),
                    },
                ) from exc
        else:
            try:
                current = current[key]
            except (KeyError, IndexError, TypeError) as exc:
                raise CommandError(
                    ErrorCode.NOT_FOUND,
                    f"Key {key!r} not found at segment {position + 1} of {path!r}",
                    {
                        "path": path,
                        "key": key,
                        "segment_index": position + 1,
                        "available": _hint_names(current),
                        "reason": str(exc),
                    },
                ) from exc
    return current


def _property_of(target: Any, name: str) -> Any:
    bl_rna = getattr(target, "bl_rna", None)
    if bl_rna is None:
        return None
    try:
        return bl_rna.properties.get(name)
    except Exception:
        return None


def _find_datablock(name: str, rna_type: str | None) -> Any:
    """Resolve an ID name to a bpy.data data-block for pointer assignment."""
    collection_name = _ID_COLLECTIONS.get(rna_type or "")
    if collection_name is not None:
        collection = getattr(bpy.data, collection_name, None)
        if collection is not None:
            item = collection.get(name)
            if item is not None:
                return item
    fallback = None
    bl_rna = getattr(bpy.data, "bl_rna", None)
    if bl_rna is None:
        return fallback
    for prop in bl_rna.properties:
        if prop.type != "COLLECTION":
            continue
        try:
            collection = getattr(bpy.data, prop.identifier)
            item = collection.get(name)
        except Exception:
            continue
        if item is None:
            continue
        if rna_type is None or type(item).__name__ == rna_type:
            return item
        if fallback is None:
            fallback = item
    return fallback


def _type_name(value: Any) -> str:
    return type(value).__name__


def _validate_scalar(prop: Any, value: Any, path: str) -> Any:
    ptype = getattr(prop, "type", None)
    array_length = int(getattr(prop, "array_length", 0) or 0)

    if array_length > 0:
        if not isinstance(value, (list, tuple)):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"'{path}' expects an array of {array_length} values, got {_type_name(value)}",
                {"path": path, "expected": f"array[{array_length}]", "got": _type_name(value)},
            )
        if len(value) != array_length:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"'{path}' expects {array_length} values, got {len(value)}",
                {"path": path, "expected": array_length, "got": len(value)},
            )
        if ptype in ("INT", "FLOAT"):
            for item in value:
                if isinstance(item, bool) or not isinstance(item, (int, float)):
                    raise CommandError(
                        ErrorCode.VALIDATION_ERROR,
                        f"'{path}' expects numeric values, got {_type_name(item)}",
                        {"path": path, "expected": "number", "got": _type_name(item)},
                    )
            return [float(item) for item in value] if ptype == "FLOAT" else [int(item) for item in value]
        if ptype == "BOOLEAN":
            for item in value:
                if not isinstance(item, bool):
                    raise CommandError(
                        ErrorCode.VALIDATION_ERROR,
                        f"'{path}' expects boolean values, got {_type_name(item)}",
                        {"path": path, "expected": "boolean", "got": _type_name(item)},
                    )
            return list(value)
        return list(value)

    if ptype == "INT":
        if isinstance(value, bool) or not isinstance(value, int):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"'{path}' expects an integer, got {_type_name(value)}",
                {"path": path, "expected": "integer", "got": _type_name(value)},
            )
        return value
    if ptype == "FLOAT":
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"'{path}' expects a number, got {_type_name(value)}",
                {"path": path, "expected": "number", "got": _type_name(value)},
            )
        return float(value)
    if ptype == "BOOLEAN":
        if not isinstance(value, bool):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"'{path}' expects a boolean, got {_type_name(value)}",
                {"path": path, "expected": "boolean", "got": _type_name(value)},
            )
        return value
    if ptype == "STRING":
        if not isinstance(value, str):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"'{path}' expects a string, got {_type_name(value)}",
                {"path": path, "expected": "string", "got": _type_name(value)},
            )
        return value
    if ptype == "ENUM":
        try:
            identifiers = [item.identifier for item in prop.enum_items]
            names = [item.name for item in prop.enum_items]
        except Exception:
            identifiers, names = [], []
        if isinstance(value, str):
            if value in identifiers:
                return value
            if value in names:
                return identifiers[names.index(value)]
        elif isinstance(value, int) and not isinstance(value, bool):
            if 0 <= value < len(identifiers):
                return identifiers[value]
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"'{path}' value {value!r} is not a valid enum item",
            {"path": path, "available": identifiers or names, "got": value},
        )
    if ptype == "POINTER":
        if value is None:
            return None
        if isinstance(value, str):
            fixed_type = getattr(getattr(prop, "fixed_type", None), "identifier", None)
            item = _find_datablock(value, fixed_type)
            if item is None:
                raise CommandError(
                    ErrorCode.NOT_FOUND,
                    f"Data-block '{value}' for pointer property '{path}' not found",
                    {"path": path, "name": value, "expected_type": fixed_type},
                )
            return item
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"'{path}' expects a data-block name or null, got {_type_name(value)}",
            {"path": path, "expected": "string|null", "got": _type_name(value)},
        )
    if ptype == "COLLECTION":
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Collection property '{path}' cannot be assigned directly",
            {"path": path, "hint": "Use the collection's own add/new/remove methods via script.exec."},
        )
    return value


def _metadata(prop: Any) -> dict[str, Any]:
    if prop is None:
        return {"rna_type": None, "readonly": None, "array_length": 0}
    info: dict[str, Any] = {
        "rna_type": getattr(prop, "type", None),
        "readonly": bool(getattr(prop, "is_readonly", False)),
        "array_length": int(getattr(prop, "array_length", 0) or 0),
    }
    if getattr(prop, "type", None) == "ENUM":
        try:
            info["enum"] = [item.identifier for item in prop.enum_items]
        except Exception:
            info["enum"] = []
    for bound in ("hard_min", "hard_max"):
        try:
            number = float(getattr(prop, bound))
        except Exception:
            continue
        if math.isfinite(number):
            info["min" if bound == "hard_min" else "max"] = number
    return info


@handler("rna.get")
def handle_rna_get(params: dict[str, Any], _state: DaemonState) -> dict[str, Any]:
    path = str(params["path"])
    tokens = _parse_path(path)

    root, remaining = _root_for(tokens, path)
    prop = None
    if tokens[-1][0] == "attr":
        parent = _resolve_from(root, remaining[:-1], path)
        prop = _property_of(parent, tokens[-1][1])

    value = _resolve_from(root, remaining, path)
    metadata = _metadata(prop)
    result: dict[str, Any] = {
        "path": path,
        "value": serialize_value(value),
        "type": _type_name(value),
        "rna_type": metadata["rna_type"],
        "readonly": metadata["readonly"],
        "array_length": metadata["array_length"],
    }
    for key in ("enum", "min", "max"):
        if key in metadata:
            result[key] = metadata[key]
    return result


@handler("rna.set")
def handle_rna_set(params: dict[str, Any], _state: DaemonState) -> dict[str, Any]:
    path = str(params["path"])
    tokens = _parse_path(path)
    root, remaining = _root_for(tokens, path)
    parent = _resolve_from(root, remaining[:-1], path)
    kind, key = tokens[-1]

    if kind == "attr":
        if not hasattr(parent, key):
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Attribute '{key}' not found on {path!r}",
                {"path": path, "available": _hint_names(parent)},
            )
        prop = _property_of(parent, key)
        if prop is not None and bool(getattr(prop, "is_readonly", False)):
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Property '{path}' is readonly",
                {"path": path, "rna_type": getattr(prop, "type", None)},
            )
        previous = serialize_value(getattr(parent, key))
        value = _validate_scalar(prop, params.get("value"), path)
        try:
            setattr(parent, key, value)
        except (TypeError, ValueError, AttributeError, RuntimeError) as exc:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Could not set '{path}': {exc}",
                {"path": path, "reason": str(exc)},
            ) from exc
        new_raw = getattr(parent, key)
    else:
        if not isinstance(key, int):
            # String keys address custom properties on ID data-blocks; a missing key
            # is created below, while collections reject item assignment.
            try:
                previous_raw = parent[key]
                existed = True
            except (KeyError, IndexError):
                previous_raw = None
                existed = False
            except TypeError as exc:
                raise CommandError(
                    ErrorCode.INVALID_STATE,
                    f"Cannot assign string key {key!r} at {path!r}: {exc}",
                    {"path": path, "key": key, "reason": str(exc)},
                ) from exc
            raw_value = params.get("value")
            value = _validate_scalar(None, raw_value, path)
            try:
                parent[key] = value
            except (TypeError, ValueError, KeyError, AttributeError) as exc:
                raise CommandError(
                    ErrorCode.INVALID_STATE,
                    f"Could not set '{path}': {exc}",
                    {"path": path, "key": key, "reason": str(exc)},
                ) from exc
            new_raw = parent[key]
            previous = serialize_value(previous_raw)
            new_value = serialize_value(new_raw)
            return {
                "path": path,
                "previous": previous,
                "value": new_value,
                "type": _type_name(new_raw),
                "rna_type": None,
                "changed": (not existed) or previous != new_value,
            }
        try:
            previous_raw = parent[key]
        except (KeyError, IndexError, TypeError) as exc:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Index {key} not found at {path!r}",
                {"path": path, "key": key, "reason": str(exc)},
            ) from exc
        raw_value = params.get("value")
        if isinstance(previous_raw, bool):
            if not isinstance(raw_value, bool):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"'{path}' expects a boolean, got {_type_name(raw_value)}",
                    {"path": path, "expected": "boolean", "got": _type_name(raw_value)},
                )
            value = raw_value
        elif isinstance(previous_raw, int):
            if isinstance(raw_value, bool) or not isinstance(raw_value, int):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"'{path}' expects an integer, got {_type_name(raw_value)}",
                    {"path": path, "expected": "integer", "got": _type_name(raw_value)},
                )
            value = raw_value
        elif isinstance(previous_raw, float):
            if isinstance(raw_value, bool) or not isinstance(raw_value, (int, float)):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"'{path}' expects a number, got {_type_name(raw_value)}",
                    {"path": path, "expected": "number", "got": _type_name(raw_value)},
                )
            value = float(raw_value)
        elif isinstance(previous_raw, str):
            if not isinstance(raw_value, str):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"'{path}' expects a string, got {_type_name(raw_value)}",
                    {"path": path, "expected": "string", "got": _type_name(raw_value)},
                )
            value = raw_value
        else:
            value = raw_value
        previous = serialize_value(previous_raw)
        try:
            parent[key] = value
        except (TypeError, ValueError, IndexError, AttributeError) as exc:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Could not set '{path}': {exc}",
                {"path": path, "reason": str(exc)},
            ) from exc
        new_raw = parent[key]
        prop = None

    new_value = serialize_value(new_raw)
    return {
        "path": path,
        "previous": previous,
        "value": new_value,
        "type": getattr(prop, "type", None) or _type_name(new_raw),
        "rna_type": getattr(prop, "type", None),
        "changed": previous != new_value,
    }


# --------------------------------------------------------------------------- #
# bpy.ops escape hatch
# --------------------------------------------------------------------------- #


def _lookup_operator(op_path: str) -> Any:
    if "." not in op_path:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Operator must be 'category.name', got {op_path!r}",
            {"op": op_path},
        )
    category_name, operator_name = op_path.rsplit(".", 1)
    if category_name not in dir(bpy.ops):
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Operator category '{category_name}' not found",
            {"op": op_path, "category": category_name},
        )
    category = getattr(bpy.ops, category_name)
    if operator_name not in dir(category):
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Operator '{op_path}' not found",
            {"op": op_path, "category": category_name},
        )
    return getattr(category, operator_name)


def _build_override(override: dict[str, Any]) -> dict[str, Any]:
    kwargs: dict[str, Any] = {}
    active_name = override.get("active_object")
    if active_name is not None:
        active = bpy.data.objects.get(active_name)
        if active is None:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"active_object '{active_name}' not found",
                {"active_object": active_name},
            )
        kwargs["active_object"] = active
        kwargs["object"] = active
    selected_names = override.get("selected_objects") or []
    if selected_names:
        selected = []
        for name in selected_names:
            obj = bpy.data.objects.get(name)
            if obj is None:
                raise CommandError(
                    ErrorCode.NOT_FOUND,
                    f"selected_objects entry '{name}' not found",
                    {"selected_objects": selected_names, "missing": name},
                )
            selected.append(obj)
        kwargs["selected_objects"] = selected
        kwargs["selected_editable_objects"] = selected
    if override.get("mode") is not None:
        kwargs["mode"] = str(override["mode"])
    return kwargs


@handler("ops.call")
def handle_ops_call(params: dict[str, Any], _state: DaemonState) -> dict[str, Any]:
    op_path = str(params["op"]).strip()
    operator = _lookup_operator(op_path)
    args = params.get("args") or {}
    override = _build_override(params.get("context_override") or {})

    context_manager = bpy.context.temp_override(**override) if override else contextlib.nullcontext()
    with context_manager:
        poll_error: str | None = None
        try:
            polled = bool(operator.poll())
        except Exception as exc:
            polled = False
            poll_error = f"{type(exc).__name__}: {exc}"
        if not polled:
            details: dict[str, Any] = {
                "op": op_path,
                "context_override": params.get("context_override") or {},
                "hint": (
                    "This operator cannot run in the current headless context. Prefer a "
                    "curated command or bpy.data/bmesh via script.exec, or supply a "
                    "context_override with active_object/selected_objects/mode."
                ),
            }
            if poll_error:
                details["poll_error"] = poll_error
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Operator '{op_path}' poll() is False in this context",
                details,
            )

        started = time.perf_counter()
        try:
            status = operator(**args)
        except Exception as exc:
            elapsed_ms = round((time.perf_counter() - started) * 1000.0, 3)
            raise CommandError(
                ErrorCode.BLENDER_ERROR,
                f"Operator '{op_path}' failed: {exc}",
                {
                    "op": op_path,
                    "ms": elapsed_ms,
                    "traceback": traceback.format_exc()[-1500:],
                },
            ) from exc
        elapsed_ms = round((time.perf_counter() - started) * 1000.0, 3)

    active = bpy.context.active_object
    return {
        "op": op_path,
        "polled": True,
        "status": sorted(str(item) for item in (status or [])),
        "ms": elapsed_ms,
        "active_object": active.name if active is not None else None,
    }


# --------------------------------------------------------------------------- #
# Audited Python execution
# --------------------------------------------------------------------------- #


@handler("script.exec")
def handle_script_exec(params: dict[str, Any], _state: DaemonState) -> dict[str, Any]:
    code = str(params["code"])
    script_params = params.get("params") or {}
    timeout_ms = int(params.get("timeout_ms", 10000))

    scope: dict[str, Any] = {
        "__name__": "__blender_agent_script__",
        "bpy": bpy,
        "bmesh": bmesh,
        "mathutils": mathutils,
        "math": math,
        "params": script_params,
        "result": None,
    }
    stdout_buffer = io.StringIO()
    stderr_buffer = io.StringIO()
    started = time.perf_counter()
    use_alarm = hasattr(signal, "SIGALRM")

    try:
        with contextlib.redirect_stdout(stdout_buffer), contextlib.redirect_stderr(stderr_buffer):
            if use_alarm:
                previous_handler = signal.getsignal(signal.SIGALRM)
                signal.signal(signal.SIGALRM, _raise_script_timeout)
                signal.setitimer(signal.ITIMER_REAL, timeout_ms / 1000.0)
            try:
                exec(compile(code, "<blender-agent-script>", "exec"), scope, scope)
            finally:
                if use_alarm:
                    signal.setitimer(signal.ITIMER_REAL, 0.0)
                    signal.signal(signal.SIGALRM, previous_handler)
    except _ScriptTimeout:
        elapsed_ms = round((time.perf_counter() - started) * 1000.0, 3)
        raise CommandError(
            ErrorCode.BLENDER_ERROR,
            f"script.exec timed out after {timeout_ms} ms",
            {
                "stdout": stdout_buffer.getvalue(),
                "stderr": stderr_buffer.getvalue(),
                "exec_ms": elapsed_ms,
                "timeout_ms": timeout_ms,
            },
        )
    except BaseException as exc:
        elapsed_ms = round((time.perf_counter() - started) * 1000.0, 3)
        raise CommandError(
            ErrorCode.BLENDER_ERROR,
            f"script.exec failed: {type(exc).__name__}: {exc}",
            {
                "stdout": stdout_buffer.getvalue(),
                "stderr": stderr_buffer.getvalue(),
                "traceback": traceback.format_exc()[-2000:],
                "exec_ms": elapsed_ms,
            },
        ) from exc

    elapsed_ms = round((time.perf_counter() - started) * 1000.0, 3)
    raw_result = scope.get("result")
    serializable = True
    try:
        serialized_result = serialize_value(raw_result)
        json.dumps(serialized_result, allow_nan=False)
    except (TypeError, ValueError):
        serializable = False
        serialized_result = repr(raw_result)[:4000]
    return {
        "stdout": stdout_buffer.getvalue(),
        "stderr": stderr_buffer.getvalue(),
        "result": serialized_result,
        "serializable": serializable,
        "exec_ms": elapsed_ms,
    }
