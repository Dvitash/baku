"""Animation handlers: keyframes, F-curve modifiers, and evaluated poses (GPL-3.0-or-later)."""

from __future__ import annotations

import math
from typing import Any, Iterable

import bpy
from mathutils import Vector

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import get_object_fcurves, get_object_or_raise, serialize_value
from ..registry import handler
from ..state import DaemonState

_INTERPOLATIONS = {
    "CONSTANT",
    "LINEAR",
    "BEZIER",
    "SINE",
    "QUAD",
    "CUBIC",
    "QUART",
    "QUINT",
    "EXPO",
    "CIRC",
    "BACK",
    "BOUNCE",
    "ELASTIC",
}
_EASINGS = {"AUTO", "EASE_IN", "EASE_OUT", "EASE_IN_OUT"}
_FMODIFIER_TYPES = {"STEPPED", "NOISE", "CYCLES", "LIMITS", "GENERATOR"}

_MODIFIER_SKIP = {
    "rna_type",
    "name",
    "type",
    "mute",
    "influence",
    "active",
    "show_expanded",
    "is_valid",
    "bl_rna",
}

_CUSTOM_PROP_SKIP = {"_RNA_UI", "cycles", "cycles_visibility"}


# --------------------------------------------------------------------------- #
# Small animation helpers
# --------------------------------------------------------------------------- #


def _is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _custom_prop_key(path: str) -> str | None:
    """Return the custom-property name for a path like '[\"jaw_open\"]', else None."""
    if len(path) < 3 or not path.startswith("[") or not path.endswith("]"):
        return None
    inner = path[1:-1].strip()
    if len(inner) >= 2 and inner[0] == inner[-1] and inner[0] in "\"'":
        return inner[1:-1]
    return None


def _is_array_like(value: Any) -> bool:
    return hasattr(value, "__len__") and not isinstance(value, (str, bytes, dict))


def _resolve_path(obj: Any, path: str) -> Any:
    try:
        return obj.path_resolve(path)
    except Exception as exc:  # noqa: BLE001 - convert into a typed protocol error
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid animatable path '{path}' on object '{obj.name}': {exc}",
            {"object": obj.name, "data_path": path},
        ) from exc


def _set_path_value(obj: Any, path: str, index: int | None, value: Any) -> None:
    """Set one component (or the whole scalar) of an animatable object property."""
    key = _custom_prop_key(path)
    if key is not None:
        if index is not None and index >= 0:
            current = obj.get(key)
            if not _is_array_like(current):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Custom property '{key}' on '{obj.name}' is scalar; index {index} is invalid",
                    {"object": obj.name, "data_path": path, "index": index},
                )
            values = list(current)
            if index >= len(values):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Index {index} out of range for custom property '{key}' ({len(values)} components)",
                    {"object": obj.name, "data_path": path, "index": index},
                )
            values[index] = value
            obj[key] = values
        else:
            obj[key] = value
        return

    current = _resolve_path(obj, path)
    if _is_array_like(current):
        if index is None:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{path}' on '{obj.name}' is an array; an index or value list is required",
                {"object": obj.name, "data_path": path},
            )
        if index >= len(current) or index < 0:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Index {index} out of range for '{path}' on '{obj.name}' ({len(current)} components)",
                {"object": obj.name, "data_path": path, "index": index},
            )
        current[index] = value
        return

    parts = path.split(".")
    target = obj
    for part in parts[:-1]:
        target = getattr(target, part, None)
        if target is None:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Cannot resolve animatable path '{path}' on object '{obj.name}'",
                {"object": obj.name, "data_path": path},
            )
    try:
        setattr(target, parts[-1], value)
    except (TypeError, ValueError, AttributeError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Cannot set '{path}' on object '{obj.name}' to {value!r}: {exc}",
            {"object": obj.name, "data_path": path, "value": value},
        ) from exc


def _component_indices(
    obj: Any,
    path: str,
    value: Any,
    index: int | None,
    object_name: str,
) -> list[int | None]:
    """Resolve which array components a single keyframe value applies to."""
    if isinstance(value, (list, tuple)):
        if index is not None and index >= 0:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Provide either 'index' or a value list for '{path}', not both",
                {"object": object_name, "data_path": path, "index": index},
            )
        if not value:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Empty value list for '{path}' on '{object_name}'",
                {"object": object_name, "data_path": path},
            )
        return list(range(len(value)))

    key = _custom_prop_key(path)
    if key is not None:
        current = obj.get(key)
        is_array = _is_array_like(current)
        if index is not None and index >= 0:
            if not is_array:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Custom property '{key}' on '{object_name}' is scalar; index {index} is invalid",
                    {"object": object_name, "data_path": path, "index": index},
                )
            if index >= len(current):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Index {index} out of range for custom property '{key}' ({len(current)} components)",
                    {"object": object_name, "data_path": path, "index": index},
                )
            return [index]
        return [0] if is_array else [None]

    current = _resolve_path(obj, path)
    if _is_array_like(current):
        idx = index if index is not None and index >= 0 else 0
        if idx >= len(current):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Index {idx} out of range for '{path}' on '{object_name}' ({len(current)} components)",
                {"object": object_name, "data_path": path, "index": idx},
            )
        return [idx]

    if index is not None and index >= 0:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Property '{path}' on '{object_name}' is scalar; index {index} is invalid",
            {"object": object_name, "data_path": path, "index": index},
        )
    return [None]


def _normalize_keys(
    raw_keys: Any,
    default_interpolation: str,
    object_name: str,
    path: str,
) -> list[dict[str, Any]]:
    if not isinstance(raw_keys, (list, tuple)) or not raw_keys:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Keys for '{path}' on '{object_name}' must be a non-empty list",
            {"object": object_name, "data_path": path},
        )

    normalized: list[dict[str, Any]] = []
    for position, entry in enumerate(raw_keys):
        if isinstance(entry, dict):
            if "frame" not in entry or "value" not in entry:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Key #{position} for '{path}' on '{object_name}' needs 'frame' and 'value'",
                    {"object": object_name, "data_path": path, "key": entry},
                )
            frame = entry["frame"]
            value = entry["value"]
            interpolation = entry.get("interpolation")
            easing = entry.get("easing")
        elif isinstance(entry, (list, tuple)) and len(entry) >= 2:
            frame = entry[0]
            value = entry[1]
            interpolation = entry[2] if len(entry) > 2 else None
            easing = entry[3] if len(entry) > 3 else None
        else:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Key #{position} for '{path}' on '{object_name}' must be "
                "[frame, value, interpolation?, easing?] or {frame, value, ...}",
                {"object": object_name, "data_path": path, "key": entry},
            )

        if not _is_number(frame):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Key #{position} frame for '{path}' on '{object_name}' must be numeric",
                {"object": object_name, "data_path": path, "frame": frame},
            )
        if not math.isfinite(float(frame)):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Key #{position} frame for '{path}' on '{object_name}' must be finite",
                {"object": object_name, "data_path": path, "frame": frame},
            )

        if isinstance(value, (list, tuple)):
            if not value:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Key #{position} for '{path}' on '{object_name}' has an empty value list",
                    {"object": object_name, "data_path": path},
                )
            if not all(_is_number(v) for v in value):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Key #{position} for '{path}' on '{object_name}' must contain only numeric values",
                    {"object": object_name, "data_path": path, "value": list(value)},
                )
            value = list(value)
        elif not _is_number(value):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Key #{position} value for '{path}' on '{object_name}' must be numeric "
                "or a numeric list",
                {"object": object_name, "data_path": path, "value": value},
            )

        interp = None
        if interpolation is not None:
            interp = str(interpolation).upper()
            if interp not in _INTERPOLATIONS:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Invalid interpolation '{interpolation}'; expected one of "
                    f"{sorted(_INTERPOLATIONS)}",
                    {"object": object_name, "data_path": path, "interpolation": interpolation},
                )
        else:
            interp = default_interpolation

        ease = None
        if easing is not None:
            ease = str(easing).upper()
            if ease not in _EASINGS:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Invalid easing '{easing}'; expected one of {sorted(_EASINGS)}",
                    {"object": object_name, "data_path": path, "easing": easing},
                )

        normalized.append(
            {
                "frame": float(frame),
                "value": value,
                "interpolation": interp,
                "easing": ease,
            }
        )

    return normalized


def _ensure_stepped(fcurve: Any, frame_step: float, frame_offset: float) -> None:
    existing = [m for m in fcurve.modifiers if m.type == "STEPPED"]
    modifier = existing[0] if existing else fcurve.modifiers.new(type="STEPPED")
    modifier.frame_step = float(frame_step)
    modifier.frame_offset = float(frame_offset)
    modifier.mute = False
    modifier.influence = 1.0


def _configure_fcurves(
    obj: Any,
    path: str,
    keys: list[dict[str, Any]],
    indices: set[int],
    stepped: bool,
    frame_step: float,
    frame_offset: float,
) -> None:
    by_frame = {round(key["frame"], 6): key for key in keys}
    for fcurve in get_object_fcurves(obj):
        if fcurve.data_path != path or fcurve.array_index not in indices:
            continue
        for point in fcurve.keyframe_points:
            key = by_frame.get(round(float(point.co[0]), 6))
            if key is None:
                continue
            try:
                point.interpolation = key["interpolation"]
                if key["easing"]:
                    point.easing = key["easing"]
            except TypeError as exc:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Invalid interpolation/easing for '{path}' on '{obj.name}': {exc}",
                    {"object": obj.name, "data_path": path},
                ) from exc
        fcurve.update()
        if stepped:
            _ensure_stepped(fcurve, frame_step, frame_offset)


def _insert_keys(
    obj: Any,
    path: str,
    raw_keys: Any,
    index: int | None,
    default_interpolation: str,
    stepped: bool,
    frame_step: float,
    frame_offset: float,
) -> tuple[int, list[float]]:
    keys = _normalize_keys(raw_keys, default_interpolation, obj.name, path)
    inserted = 0
    frames: list[float] = []
    touched_indices: set[int] = set()
    for key in keys:
        value = key["value"]
        frame = key["frame"]
        for component in _component_indices(obj, path, value, index, obj.name):
            touched_indices.add(0 if component is None else int(component))
            if component is None or not isinstance(value, (list, tuple)):
                component_value = value
            else:
                component_value = value[component]
            _set_path_value(obj, path, component, component_value)
            kwargs: dict[str, Any] = {"data_path": path, "frame": frame}
            if component is not None:
                kwargs["index"] = component
            try:
                obj.keyframe_insert(**kwargs)
            except (TypeError, RuntimeError, ValueError) as exc:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Cannot keyframe '{path}' on '{obj.name}' at frame {frame}: {exc}",
                    {"object": obj.name, "data_path": path, "frame": frame, "index": component},
                ) from exc
            inserted += 1
        frames.append(frame)

    _configure_fcurves(obj, path, keys, touched_indices, stepped, frame_step, frame_offset)
    return inserted, frames


def _apply_modifier_props(modifier: Any, props: dict[str, Any]) -> None:
    for key, value in props.items():
        prop = modifier.bl_rna.properties.get(key)
        if prop is None:
            available = sorted(
                p.identifier
                for p in modifier.bl_rna.properties
                if not p.is_readonly and p.identifier not in {"rna_type"}
            )
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Unknown property '{key}' for {modifier.type} F-curve modifier",
                {"property": key, "type": modifier.type, "available": available},
            )
        if prop.is_readonly:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Property '{key}' on {modifier.type} F-curve modifier is read-only",
                {"property": key, "type": modifier.type},
            )

        coerced = value
        try:
            if prop.type == "BOOLEAN":
                coerced = bool(value)
            elif prop.type == "INT":
                coerced = int(value)
            elif prop.type == "FLOAT":
                coerced = float(value)
            elif prop.type == "STRING":
                coerced = str(value)
            setattr(modifier, key, coerced)
        except (TypeError, ValueError, AttributeError) as exc:
            details: dict[str, Any] = {"property": key, "type": modifier.type, "value": value}
            if prop.type == "ENUM":
                details["allowed"] = [item.identifier for item in prop.enum_items]
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Invalid value for '{key}' on {modifier.type} F-curve modifier: {exc}",
                details,
            ) from exc


def _modifier_info(modifier: Any) -> dict[str, Any]:
    props: dict[str, Any] = {}
    for prop in modifier.bl_rna.properties:
        if (
            prop.identifier in _MODIFIER_SKIP
            or prop.is_readonly
            or bool(getattr(prop, "is_array", False))
        ):
            continue
        if prop.type not in {"BOOLEAN", "INT", "FLOAT", "ENUM", "STRING"}:
            continue
        try:
            value = getattr(modifier, prop.identifier)
        except (AttributeError, TypeError):
            continue
        if prop.type == "ENUM":
            props[prop.identifier] = str(value)
        elif prop.type == "INT":
            props[prop.identifier] = int(value)
        elif prop.type == "FLOAT":
            number = float(value)
            props[prop.identifier] = round(number, 6) if math.isfinite(number) else None
        elif prop.type == "BOOLEAN":
            props[prop.identifier] = bool(value)
        else:
            props[prop.identifier] = str(value)
    return {
        "name": modifier.name,
        "type": modifier.type,
        "mute": bool(modifier.mute),
        "influence": round(float(modifier.influence), 6),
        "props": props,
    }


def _fcurve_info(
    fcurve: Any,
    modifiers: Iterable[Any] | None = None,
) -> dict[str, Any]:
    selected = list(fcurve.modifiers) if modifiers is None else list(modifiers)
    return {
        "data_path": fcurve.data_path,
        "index": int(fcurve.array_index),
        "keyframe_count": len(fcurve.keyframe_points),
        "modifiers": [_modifier_info(modifier) for modifier in selected],
    }


def _matching_fcurves(
    obj: Any,
    data_path: str | None = None,
    index: int | None = None,
) -> list[Any]:
    matches: list[Any] = []
    for fcurve in get_object_fcurves(obj):
        if data_path is not None and fcurve.data_path != data_path:
            continue
        if index is not None and index >= 0 and fcurve.array_index != index:
            continue
        matches.append(fcurve)
    return matches


def _custom_props(obj: Any) -> dict[str, Any]:
    props: dict[str, Any] = {}
    for key in obj.keys():
        if key in _CUSTOM_PROP_SKIP or key.startswith("_"):
            continue
        try:
            props[key] = serialize_value(obj[key])
        except Exception:  # noqa: BLE001 - a custom prop must never break pose_eval
            props[key] = str(obj[key])
    return props


def _world_bbox(obj: Any) -> dict[str, list[float]] | None:
    try:
        corners = [obj.matrix_world @ Vector(corner) for corner in obj.bound_box]
    except (AttributeError, TypeError, ValueError):
        return None
    if not corners:
        return None
    minimum = [min(float(corner[axis]) for corner in corners) for axis in range(3)]
    maximum = [max(float(corner[axis]) for corner in corners) for axis in range(3)]
    return {
        "min": [round(v, 5) for v in minimum],
        "max": [round(v, 5) for v in maximum],
        "center": [round((minimum[i] + maximum[i]) / 2.0, 5) for i in range(3)],
        "dimensions": [round(maximum[i] - minimum[i], 5) for i in range(3)],
    }


# --------------------------------------------------------------------------- #
# Handlers
# --------------------------------------------------------------------------- #


@handler("anim.keyframe")
def handle_keyframe(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    previous_frame = float(scene.frame_current) + float(getattr(scene, "frame_subframe", 0.0))
    default_interpolation = str(params.get("interpolation", "BEZIER")).upper()
    if default_interpolation not in _INTERPOLATIONS:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid interpolation '{params.get('interpolation')}'",
            {"allowed": sorted(_INTERPOLATIONS)},
        )

    stepped = bool(params.get("stepped_on_2s", False))
    frame_step = params.get("frame_step")
    if frame_step is not None:
        frame_step = float(frame_step)
        stepped = True
    else:
        frame_step = 2.0
    frame_offset = float(params.get("frame_offset", 1.0))
    if not math.isfinite(frame_step) or frame_step < 1.0:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"frame_step must be a finite number >= 1 (got {frame_step})",
            {"frame_step": frame_step},
        )
    if not math.isfinite(frame_offset):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"frame_offset must be finite (got {frame_offset})",
            {"frame_offset": frame_offset},
        )

    jobs: list[tuple[str, str, Any, int | None, Any]] = []
    if "batch" in params:
        batch = params.get("batch") or {}
        if not isinstance(batch, dict) or not batch:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                "'batch' must be a non-empty object of {object: {data_path: keys}}",
                {"batch": batch},
            )
        for object_name in sorted(batch):
            channels = batch[object_name]
            if not isinstance(channels, dict) or not channels:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Batch entry for '{object_name}' must be a non-empty object of data paths",
                    {"object": object_name},
                )
            for data_path in channels:
                spec = channels[data_path]
                if isinstance(spec, dict) and "keys" in spec:
                    raw_keys = spec["keys"]
                    index = spec.get("index")
                    interpolation = spec.get("interpolation")
                else:
                    raw_keys = spec
                    index = None
                    interpolation = None
                jobs.append(
                    (
                        object_name,
                        data_path,
                        raw_keys,
                        index,
                        interpolation,  # type: ignore[arg-type]
                    )
                )
    else:
        jobs.append(
            (
                params["object"],
                params["data_path"],
                params["keys"],
                params.get("index"),
                params.get("interpolation"),
            )
        )

    results_by_object: dict[str, dict[str, Any]] = {}
    total_inserted = 0
    all_frames: list[float] = []
    try:
        for job in jobs:
            object_name, data_path, raw_keys, index, job_interpolation = job[:5]
            obj = get_object_or_raise(object_name)
            if obj.name not in scene.objects:
                raise CommandError(
                    ErrorCode.INVALID_STATE,
                    f"Object '{object_name}' is not linked into scene '{scene.name}'",
                    {"object": object_name, "scene": scene.name},
                )
            interpolation = (
                str(job_interpolation).upper()
                if job_interpolation is not None
                else default_interpolation
            )
            if interpolation not in _INTERPOLATIONS:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Invalid interpolation '{job_interpolation}' for '{object_name}'",
                    {"object": object_name, "allowed": sorted(_INTERPOLATIONS)},
                )
            count, frames = _insert_keys(
                obj,
                data_path,
                raw_keys,
                index,
                interpolation,
                stepped,
                frame_step,
                frame_offset,
            )
            entry = results_by_object.setdefault(
                obj.name,
                {"name": obj.name, "keys_inserted": 0, "layered_action": False, "fcurves": []},
            )
            entry["keys_inserted"] += count
            total_inserted += count
            all_frames.extend(frames)
            action = getattr(getattr(obj, "animation_data", None), "action", None)
            entry["layered_action"] = bool(getattr(action, "is_action_layered", False))
    finally:
        # Re-evaluating the current frame restores animated property values.
        scene.frame_set(int(math.floor(previous_frame)), subframe=previous_frame - math.floor(previous_frame))

    for object_name, entry in results_by_object.items():
        obj = bpy.data.objects.get(object_name)
        if obj is None:
            continue
        paths = {job[1] for job in jobs if job[0] == object_name}
        entry["fcurves"] = [
            _fcurve_info(fcurve)
            for fcurve in get_object_fcurves(obj)
            if fcurve.data_path in paths
        ]

    frame_range: list[float] | None = None
    if all_frames:
        frame_range = [round(min(all_frames), 5), round(max(all_frames), 5)]

    return {
        "keys_inserted": total_inserted,
        "objects": [results_by_object[name] for name in sorted(results_by_object)],
        "frame_range": frame_range,
        "stepped": stepped,
        "stepped_frame_step": frame_step if stepped else None,
        "previous_frame": round(previous_frame, 5),
    }


@handler("anim.fmodifier")
def handle_fmodifier(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    action = str(params.get("action", "add")).lower()
    if action not in {"add", "list", "clear"}:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid action '{action}'; expected add, list, or clear",
            {"action": action},
        )

    data_path = params.get("data_path")
    index = params.get("index")
    name = params.get("name")
    modifier_type = params.get("type")
    props: dict[str, Any] = params.get("props") or {}

    if action == "add":
        if not modifier_type:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                "'type' is required when action='add'",
                {"available": sorted(_FMODIFIER_TYPES)},
            )
        if modifier_type not in _FMODIFIER_TYPES:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Invalid F-curve modifier type '{modifier_type}'",
                {"available": sorted(_FMODIFIER_TYPES)},
            )
        if not isinstance(props, dict):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                "'props' must be an object of modifier RNA properties",
                {"props": props},
            )

    fcurves = _matching_fcurves(obj, data_path, index)
    removed = 0

    if action == "add":
        if not fcurves:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"No fcurves on '{obj.name}' match the requested filter",
                {
                    "object": obj.name,
                    "data_path": data_path,
                    "index": index,
                    "fcurves": sorted(
                        f"{fc.data_path}[{fc.array_index}]" for fc in get_object_fcurves(obj)
                    ),
                },
            )
        for fcurve in fcurves:
            modifier = None
            if name:
                modifier = next((m for m in fcurve.modifiers if m.name == name), None)
                if modifier is not None and modifier.type != modifier_type:
                    fcurve.modifiers.remove(modifier)
                    modifier = None
            if modifier is None:
                modifier = fcurve.modifiers.new(type=modifier_type)
            if name:
                modifier.name = name
            _apply_modifier_props(modifier, props)
    elif action == "clear":
        for fcurve in fcurves:
            for modifier in list(fcurve.modifiers):
                if name and modifier.name != name:
                    continue
                if modifier_type and modifier.type != modifier_type:
                    continue
                fcurve.modifiers.remove(modifier)
                removed += 1

    reported: list[dict[str, Any]] = []
    for fcurve in fcurves:
        selected = [
            modifier
            for modifier in fcurve.modifiers
            if (not name or modifier.name == name)
            and (not modifier_type or modifier.type == modifier_type)
        ]
        reported.append(_fcurve_info(fcurve, selected))

    return {
        "object": obj.name,
        "action": action,
        "count": removed if action == "clear" else len(fcurves),
        "removed": removed,
        "fcurves": reported,
    }


@handler("anim.pose_eval")
def handle_pose_eval(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    frame = float(params["frame"])
    if not math.isfinite(frame):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "frame must be finite",
            {"frame": params["frame"]},
        )
    keep_frame = bool(params.get("keep_frame", False))

    names = params.get("objects")
    if names:
        objects = [get_object_or_raise(name) for name in names]
    else:
        objects = [bpy.data.objects[name] for name in sorted(o.name for o in scene.objects)]

    previous_frame = float(scene.frame_current) + float(getattr(scene, "frame_subframe", 0.0))
    whole = int(math.floor(frame))
    subframe = frame - whole

    evaluated: dict[str, Any] = {}
    try:
        scene.frame_set(whole, subframe=subframe)
        depsgraph = bpy.context.evaluated_depsgraph_get()
        for obj in objects:
            ev = obj.evaluated_get(depsgraph)
            matrix = ev.matrix_world
            evaluated[obj.name] = {
                "type": ev.type,
                "location": serialize_value(matrix.translation),
                "rotation_euler": serialize_value(matrix.to_euler()),
                "scale": serialize_value(matrix.to_scale()),
                "local_location": serialize_value(ev.location),
                "local_rotation_euler": serialize_value(ev.rotation_euler),
                "local_scale": serialize_value(ev.scale),
                "matrix_world": serialize_value(matrix),
                "world_bbox": _world_bbox(ev),
                "custom_props": _custom_props(ev),
            }
    finally:
        if not keep_frame:
            restored_whole = int(math.floor(previous_frame))
            scene.frame_set(restored_whole, subframe=previous_frame - restored_whole)

    return {
        "frame": params["frame"],
        "previous_frame": round(previous_frame, 5),
        "restored_frame": None if keep_frame else round(previous_frame, 5),
        "keep_frame": keep_frame,
        "count": len(evaluated),
        "objects": evaluated,
    }
