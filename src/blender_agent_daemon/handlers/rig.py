"""Rigging handlers: custom-property controls and guarded drivers (GPL-3.0-or-later)."""

from __future__ import annotations

import re
from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import get_object_or_raise, serialize_value
from ..registry import handler
from ..state import DaemonState

#: Custom properties / driver variables must survive as simple Python identifiers.
_CONTROL_NAME_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_RESERVED_PROP_NAMES = {"_RNA_UI", "_RNA_UI_"}
#: Values beyond this magnitude are Blender's "unset" sentinel for UI metadata.
_UI_UNSET_LIMIT = 1e38

_NUMERIC_UI_KEYS = ("min", "max", "soft_min", "soft_max", "step", "precision")

_DRIVER_UNSAFE_HINT = (
    "Rewrite the expression using only arithmetic (+ - * / % **), comparisons, if/else, "
    "math functions and declared driver variables (e.g. 'jaw_open * -0.45'), or pass "
    "allow_python_expr=true to opt in to unsafe Python expressions, which require Python "
    "auto-execution when the .blend is loaded."
)


def _empty_object(name: str) -> Any:
    """Create and link a plain-axes empty used as a rig control object."""
    obj = bpy.data.objects.new(name, None)
    obj.empty_display_type = "PLAIN_AXES"
    obj.empty_display_size = 0.5
    bpy.context.scene.collection.objects.link(obj)
    return obj


def _norm_ui_number(value: Any) -> float | None:
    """Normalize Blender's huge unset sentinels to None for readable JSON."""
    if not isinstance(value, (int, float)) or isinstance(value, bool):
        return None
    numeric = float(value)
    if abs(numeric) > _UI_UNSET_LIMIT:
        return None
    return numeric


def _control_snapshot(obj: Any, name: str) -> dict[str, Any]:
    ui = obj.id_properties_ui(name)
    data = ui.as_dict()
    return {
        "name": name,
        "value": serialize_value(obj.get(name)),
        "default": serialize_value(data.get("default")),
        "min": _norm_ui_number(data.get("min")),
        "max": _norm_ui_number(data.get("max")),
        "soft_min": _norm_ui_number(data.get("soft_min")),
        "soft_max": _norm_ui_number(data.get("soft_max")),
        "description": data.get("description"),
        "subtype": data.get("subtype"),
    }


def _validate_bounds(name: str, control: dict[str, Any], value: Any) -> None:
    """Validate min/max relations before touching Blender state."""
    numeric = isinstance(value, (int, float)) and not isinstance(value, bool)
    bounds_requested = [key for key in _NUMERIC_UI_KEYS if control.get(key) is not None]
    if not numeric:
        if bounds_requested:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                (
                    f"Control '{name}' has a non-numeric value; min/max/soft_min/soft_max/"
                    "step/precision only apply to numeric controls"
                ),
                {"control": name, "fields": bounds_requested},
            )
        return

    hard_min = control.get("min")
    hard_max = control.get("max")
    if hard_min is not None and hard_max is not None and hard_min > hard_max:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Control '{name}' has min > max ({hard_min} > {hard_max})",
            {"control": name, "min": hard_min, "max": hard_max},
        )
    soft_min = control.get("soft_min")
    soft_max = control.get("soft_max")
    if soft_min is not None and soft_max is not None and soft_min > soft_max:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Control '{name}' has soft_min > soft_max ({soft_min} > {soft_max})",
            {"control": name, "soft_min": soft_min, "soft_max": soft_max},
        )
    if control.get("default") is not None:
        if hard_min is not None and value < hard_min:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Control '{name}' default {value} is below min {hard_min}",
                {"control": name, "default": value, "min": hard_min},
            )
        if hard_max is not None and value > hard_max:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Control '{name}' default {value} is above max {hard_max}",
                {"control": name, "default": value, "max": hard_max},
            )


@handler("rig.define_controls")
def handle_define_controls(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    object_name = str(params["object"])
    obj = bpy.data.objects.get(object_name)
    created_object = False
    if obj is None:
        if not params.get("create_empty_if_missing"):
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Object '{object_name}' not found",
                {
                    "object": object_name,
                    "available": sorted(o.name for o in bpy.data.objects)[:50],
                    "hint": "Pass create_empty_if_missing=true to create a control empty.",
                },
            )
        obj = _empty_object(object_name)
        created_object = True

    created: list[str] = []
    updated: list[str] = []
    seen_controls: set[str] = set()

    for control in params["controls"]:
        name = str(control["name"]).strip()
        if name in seen_controls:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Duplicate control name '{name}' in one request",
                {"control": name},
            )
        seen_controls.add(name)
        if not _CONTROL_NAME_RE.match(name):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                (
                    f"Invalid control name '{name}': use a Python identifier "
                    "(letters, digits, underscore; cannot start with a digit)"
                ),
                {"control": name},
            )
        if name in _RESERVED_PROP_NAMES or name.startswith("_RNA_"):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Control name '{name}' is reserved by Blender",
                {"control": name},
            )

        is_new = name not in obj
        if is_new:
            value = control.get("default", 0.0)
        elif "default" in control:
            value = control["default"]
        else:
            value = obj.get(name)

        _validate_bounds(name, control, value)

        if is_new:
            obj[name] = value
            created.append(name)
        else:
            obj[name] = value
            updated.append(name)

        ui = obj.id_properties_ui(name)
        ui_kwargs: dict[str, Any] = {}
        if "description" in control:
            ui_kwargs["description"] = str(control["description"])
        if "subtype" in control:
            ui_kwargs["subtype"] = str(control["subtype"])
        if "default" in control or is_new:
            ui_kwargs["default"] = value
        for key in _NUMERIC_UI_KEYS:
            if control.get(key) is not None:
                ui_kwargs[key] = control[key]
        try:
            if ui_kwargs:
                ui.update(**ui_kwargs)
        except (TypeError, ValueError) as exc:
            if is_new:
                try:
                    del obj[name]
                except (KeyError, TypeError):
                    pass
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Invalid UI metadata for control '{name}': {exc}",
                {"control": name, "fields": sorted(ui_kwargs)},
            ) from exc

    obj.update_tag()
    controls = [
        _control_snapshot(obj, str(control["name"]).strip()) for control in params["controls"]
    ]
    return {
        "object": obj.name,
        "object_type": obj.type,
        "created_object": created_object,
        "created": created,
        "updated": updated,
        "controls": controls,
    }


def _remove_drivers_at(obj: Any, data_path: str, index: int) -> int:
    """Remove drivers matching data_path (and index when >= 0); return count removed."""
    ad = getattr(obj, "animation_data", None)
    if ad is None:
        return 0
    matches = [
        (fc.data_path, int(fc.array_index))
        for fc in ad.drivers
        if fc.data_path == data_path and (index < 0 or fc.array_index == index)
    ]
    for path, array_index in matches:
        obj.driver_remove(path, array_index)
    return len(matches)


def _configure_variable(driver: Any, spec: dict[str, Any], seen: set[str]) -> None:
    name = str(spec["name"])
    if name in seen:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Duplicate driver variable name '{name}'",
            {"variable": name},
        )
    seen.add(name)

    var = driver.variables.new()
    var.name = name
    if not var.is_name_valid:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid driver variable name '{name}'",
            {"variable": name},
        )

    var_type = str(spec.get("type", "SINGLE_PROP"))
    var.type = var_type
    target = get_object_or_raise(str(spec["target"]))
    first = var.targets[0]
    first.id = target
    if spec.get("bone_target"):
        first.bone_target = str(spec["bone_target"])

    if var_type == "SINGLE_PROP":
        data_path = spec.get("data_path")
        if not data_path:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"SINGLE_PROP variable '{name}' requires a data_path",
                {"variable": name},
            )
        first.data_path = str(data_path)
    elif var_type == "TRANSFORMS":
        first.transform_type = str(spec.get("transform_type", "LOC_X"))
        first.transform_space = str(spec.get("transform_space", "WORLD_SPACE"))
    else:
        target2_name = spec.get("target2")
        if not target2_name:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{var_type} variable '{name}' requires target2 (a second object)",
                {"variable": name, "type": var_type},
            )
        second = var.targets[1]
        second.id = get_object_or_raise(str(target2_name))
        if spec.get("bone_target2"):
            second.bone_target = str(spec["bone_target2"])
        space = str(spec.get("transform_space", "WORLD_SPACE"))
        first.transform_space = space
        second.transform_space = space
        if var_type == "ROTATION_DIFF" and spec.get("rotation_mode"):
            mode = str(spec["rotation_mode"])
            first.rotation_mode = mode
            second.rotation_mode = mode

    if spec.get("fallback") is not None:
        first.use_fallback_value = True
        first.fallback_value = float(spec["fallback"])


@handler("rig.drive")
def handle_drive(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(str(params["object"]))
    data_path = str(params["data_path"])
    index = int(params.get("index", -1))
    expression = str(params["expression"])
    allow_python_expr = bool(params.get("allow_python_expr", False))
    context = {"object": obj.name, "data_path": data_path, "index": index}

    # Replace semantics: any driver already living on this exact channel is removed first.
    _remove_drivers_at(obj, data_path, index)

    try:
        created = obj.driver_add(data_path, index) if index >= 0 else obj.driver_add(data_path)
    except (TypeError, ValueError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Cannot add a driver at '{data_path}' (index {index}): {exc}",
            context,
        ) from exc

    if isinstance(created, list):
        array_length = len(created)
        _remove_drivers_at(obj, data_path, -1)
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            (
                f"'{data_path}' is an array property; pass an explicit index from 0 to "
                f"{array_length - 1} (got index {index})"
            ),
            {**context, "array_length": array_length},
        )

    driver = created.driver
    try:
        driver.type = "SCRIPTED"
        driver.expression = expression
        seen: set[str] = set()
        for var_spec in params.get("variables") or []:
            _configure_variable(driver, var_spec, seen)

        is_simple = bool(driver.is_simple_expression)
        is_valid = bool(driver.is_valid)
        if not is_simple and not allow_python_expr:
            raise CommandError(
                ErrorCode.DRIVER_UNSAFE,
                (
                    f"Driver expression for '{obj.name}.{data_path}[{index}]' is not a "
                    "simple expression and was removed. " + _DRIVER_UNSAFE_HINT
                ),
                {
                    **context,
                    "expression": expression,
                    "is_simple_expression": is_simple,
                    "is_valid": is_valid,
                },
            )
    except CommandError:
        _remove_drivers_at(obj, data_path, index)
        raise
    except Exception as exc:
        _remove_drivers_at(obj, data_path, index)
        raise CommandError(
            ErrorCode.BLENDER_ERROR,
            f"Failed to configure driver on '{obj.name}.{data_path}[{index}]': {exc}",
            {**context, "expression": expression},
        ) from exc

    obj.update_tag()
    return {
        "object": obj.name,
        "data_path": data_path,
        "index": index,
        "expression": expression,
        "is_simple_expression": is_simple,
        "is_valid": is_valid,
        "variables_count": len(driver.variables),
    }


@handler("rig.undrive")
def handle_undrive(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(str(params["object"]))
    remove_all = bool(params.get("all", False))
    data_path = params.get("data_path")
    index = int(params.get("index", -1))

    if not remove_all and not data_path:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "Either data_path or all=true is required to remove drivers",
            {"object": obj.name},
        )

    ad = getattr(obj, "animation_data", None)
    fcurves = list(ad.drivers) if ad is not None else []
    if remove_all:
        matches = list(fcurves)
    else:
        matches = [
            fc
            for fc in fcurves
            if fc.data_path == data_path and (index < 0 or fc.array_index == index)
        ]

    removed = [
        {"data_path": fc.data_path, "index": int(fc.array_index)}
        for fc in matches
    ]
    for fc in matches:
        obj.driver_remove(fc.data_path, fc.array_index)

    obj.update_tag()
    remaining = len(obj.animation_data.drivers) if obj.animation_data is not None else 0
    return {
        "object": obj.name,
        "removed": removed,
        "removed_count": len(removed),
        "remaining_count": remaining,
    }
