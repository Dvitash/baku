"""Scene inspection and validation command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

import math
import os
from typing import Any, Iterator

import bpy
from mathutils import Vector

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import get_object_fcurves, get_object_or_raise, serialize_value
from ..registry import handler
from ..state import DaemonState

_MAX_ROUND = 5
_ZERO_EPS = 1e-8


def _engine_samples(scene: Any) -> int:
    """Return the render sample count for the scene's active engine."""
    engine = scene.render.engine
    if engine == "CYCLES":
        return int(getattr(scene.cycles, "samples", 0))
    eevee = getattr(scene, "eevee", None)
    if eevee is not None:
        return int(getattr(eevee, "taa_render_samples", 0))
    return 0


def _iter_custom_props(obj: Any) -> Iterator[tuple[str, Any]]:
    """Yield user custom properties, skipping Blender's private _RNA_UI keys."""
    for key in list(obj.keys()):
        if key.startswith("_"):
            continue
        yield key, obj[key]


def _vec3(values: Any) -> list[float]:
    return [round(float(v), _MAX_ROUND) for v in values]


def _bbox_payload(corners: list[Vector]) -> dict[str, Any]:
    mins = [min(float(c[i]) for c in corners) for i in range(3)]
    maxs = [max(float(c[i]) for c in corners) for i in range(3)]
    center = [(mins[i] + maxs[i]) / 2.0 for i in range(3)]
    dims = [maxs[i] - mins[i] for i in range(3)]
    return {
        "min": _vec3(mins),
        "max": _vec3(maxs),
        "center": _vec3(center),
        "dimensions": _vec3(dims),
        "corners": [_vec3(c) for c in corners],
    }


def _world_bbox(obj: Any, depsgraph: Any) -> dict[str, Any]:
    """Compute an evaluated world-space bounding box from the object's bound_box."""
    try:
        evaluated = obj.evaluated_get(depsgraph)
        matrix = evaluated.matrix_world.copy()
        local_corners = [Vector(c) for c in evaluated.bound_box]
    except Exception:
        matrix = obj.matrix_world.copy()
        local_corners = [Vector(c) for c in obj.bound_box]
    if len(local_corners) != 8:
        local_corners = [Vector((0.0, 0.0, 0.0))] * 8
    return _bbox_payload([matrix @ corner for corner in local_corners])


def _collection_tree(scene: Any) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []

    def walk(collection: Any, parent: str | None) -> None:
        out.append(
            {
                "name": collection.name,
                "parent": parent,
                "objects": [child.name for child in collection.objects],
            }
        )
        for child in collection.children:
            walk(child, collection.name)

    walk(scene.collection, None)
    return out


def _slot_names(obj: Any) -> list[str | None]:
    return [slot.material.name if slot.material else None for slot in obj.material_slots]


def _modifier_rows(obj: Any, detailed: bool = False) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for mod in obj.modifiers:
        row: dict[str, Any] = {"name": mod.name, "type": mod.type}
        if detailed:
            row["show_viewport"] = bool(mod.show_viewport)
            row["show_render"] = bool(mod.show_render)
        rows.append(row)
    return rows


def _constraint_rows(obj: Any, detailed: bool = False) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for con in obj.constraints:
        row: dict[str, Any] = {"name": con.name, "type": con.type}
        if detailed:
            target = getattr(con, "target", None)
            subtarget = getattr(con, "subtarget", "") or ""
            row.update(
                {
                    "target": target.name if target else None,
                    "subtarget": subtarget or None,
                    "influence": round(float(getattr(con, "influence", 1.0)), _MAX_ROUND),
                    "mute": bool(getattr(con, "mute", False)),
                }
            )
        rows.append(row)
    return rows


def _object_summary(obj: Any, depsgraph: Any = None, include_bounds: bool = False) -> dict[str, Any]:
    row: dict[str, Any] = {
        "name": obj.name,
        "type": obj.type,
        "location": serialize_value(obj.location),
        "rotation_euler": serialize_value(obj.rotation_euler),
        "scale": serialize_value(obj.scale),
        "parent": obj.parent.name if obj.parent else None,
        "hide_render": bool(obj.hide_render),
        "modifiers": _modifier_rows(obj),
        "constraints": _constraint_rows(obj),
        "materials": _slot_names(obj),
        "custom_props": {key: serialize_value(value) for key, value in _iter_custom_props(obj)},
    }
    if include_bounds and depsgraph is not None:
        row["world_bbox"] = _world_bbox(obj, depsgraph)
    return row


def _custom_prop_details(obj: Any) -> dict[str, dict[str, Any]]:
    out: dict[str, dict[str, Any]] = {}
    for key, value in _iter_custom_props(obj):
        entry: dict[str, Any] = {"value": serialize_value(value)}
        try:
            ui = obj.id_properties_ui(key).as_dict()
        except Exception:
            ui = {}
        for field in ("min", "max", "soft_min", "soft_max", "description", "subtype", "step", "precision"):
            if field in ui and ui[field] is not None:
                entry[field] = ui[field]
        if "default" in ui and ui["default"] is not None:
            entry["default"] = serialize_value(ui["default"])
        out[key] = entry
    return out


def _driver_sources(obj: Any) -> list[tuple[Any, str]]:
    """Return (ID datablock, source label) pairs that can own drivers."""
    sources: list[tuple[Any, str]] = [(obj, "object")]
    data = getattr(obj, "data", None)
    if data is not None:
        sources.append((data, "data"))
        shape_keys = getattr(data, "shape_keys", None)
        if shape_keys is not None:
            sources.append((shape_keys, "shape_keys"))
    return sources


def _driver_rows(obj: Any) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for id_data, source in _driver_sources(obj):
        animation_data = getattr(id_data, "animation_data", None)
        if animation_data is None:
            continue
        for fcurve in animation_data.drivers:
            drv = fcurve.driver
            variables: list[dict[str, Any]] = []
            for var in drv.variables:
                targets: list[dict[str, Any]] = []
                for target in var.targets:
                    target_id = getattr(target, "id", None)
                    targets.append(
                        {
                            "id_type": getattr(target, "id_type", None),
                            "id": target_id.name if target_id is not None else None,
                            "data_path": getattr(target, "data_path", None),
                        }
                    )
                variables.append({"name": var.name, "type": var.type, "targets": targets})
            try:
                is_simple = bool(drv.is_simple_expression)
            except Exception:
                is_simple = False
            try:
                is_valid = bool(drv.is_valid)
            except Exception:
                is_valid = False
            rows.append(
                {
                    "source": source,
                    "data_path": fcurve.data_path or drv.data_path,
                    "index": int(fcurve.array_index),
                    "expression": drv.expression or "",
                    "is_simple_expression": is_simple,
                    "is_valid": is_valid,
                    "variables": variables,
                }
            )
    return rows


def _fcurve_rows(obj: Any) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for fcurve in get_object_fcurves(obj):
        modifiers: list[dict[str, Any]] = []
        for mod in fcurve.modifiers:
            entry: dict[str, Any] = {"type": mod.type, "mute": bool(getattr(mod, "mute", False))}
            for attr in ("frame_step", "frame_offset", "strength", "scale", "phase"):
                if hasattr(mod, attr):
                    entry[attr] = round(float(getattr(mod, attr)), _MAX_ROUND)
            modifiers.append(entry)
        rows.append(
            {
                "data_path": fcurve.data_path,
                "index": int(fcurve.array_index),
                "keyframe_count": len(fcurve.keyframe_points),
                "modifiers": modifiers,
            }
        )
    return rows


def _mesh_stats(obj: Any) -> dict[str, Any] | None:
    if obj.type != "MESH" or obj.data is None:
        return None
    mesh = obj.data
    return {
        "verts": len(mesh.vertices),
        "edges": len(mesh.edges),
        "polys": len(mesh.polygons),
        "has_uv": len(mesh.uv_layers) > 0,
    }


@handler("scene.inspect")
def handle_scene_inspect(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    if scene is None:
        raise CommandError(ErrorCode.INVALID_STATE, "No active scene")

    raw_filter = params.get("type_filter")
    if raw_filter is None:
        type_filter: set[str] | None = None
    elif isinstance(raw_filter, str):
        type_filter = {raw_filter.upper()}
    else:
        type_filter = {str(item).upper() for item in raw_filter}

    prefix = params.get("name_prefix")
    limit = params.get("limit")
    include_bounds = bool(params.get("include_bounds", False))

    all_objects = list(scene.objects)
    selected = all_objects
    if type_filter is not None:
        selected = [obj for obj in selected if obj.type.upper() in type_filter]
    if prefix is not None:
        selected = [obj for obj in selected if obj.name.startswith(prefix)]
    if limit is not None:
        selected = selected[: max(0, int(limit))]

    depsgraph = bpy.context.evaluated_depsgraph_get() if include_bounds else None

    return {
        "scene_name": scene.name,
        "frame_current": int(scene.frame_current),
        "frame_start": int(scene.frame_start),
        "frame_end": int(scene.frame_end),
        "fps": int(scene.render.fps),
        "engine": scene.render.engine,
        "resolution": [
            int(scene.render.resolution_x),
            int(scene.render.resolution_y),
            int(scene.render.resolution_percentage),
        ],
        "samples": _engine_samples(scene),
        "camera": scene.camera.name if scene.camera else None,
        "world": scene.world.name if scene.world else None,
        "collections": _collection_tree(scene),
        "materials": [material.name for material in bpy.data.materials],
        "objects": [
            _object_summary(obj, depsgraph=depsgraph, include_bounds=include_bounds)
            for obj in selected
        ],
        "objects_total": len(all_objects),
    }


@handler("scene.object_inspect")
def handle_scene_object_inspect(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    if scene is None:
        raise CommandError(ErrorCode.INVALID_STATE, "No active scene")
    obj = get_object_or_raise(str(params["name"]))

    requested_frame = params.get("frame")
    previous_frame = int(scene.frame_current)
    changed_frame = requested_frame is not None and int(requested_frame) != previous_frame
    result: dict[str, Any] = {}
    try:
        if requested_frame is not None:
            scene.frame_set(int(requested_frame))
        depsgraph = bpy.context.evaluated_depsgraph_get()
        try:
            depsgraph.update()
        except Exception:
            pass
        try:
            evaluated = obj.evaluated_get(depsgraph)
            world_matrix = serialize_value(evaluated.matrix_world)
        except Exception:
            world_matrix = serialize_value(obj.matrix_world)

        rotation_degrees = [round(math.degrees(float(angle)), _MAX_ROUND) for angle in obj.rotation_euler]
        result = {
            "name": obj.name,
            "type": obj.type,
            "frame": int(scene.frame_current),
            "parent": obj.parent.name if obj.parent else None,
            "hide_render": bool(obj.hide_render),
            "hide_viewport": bool(obj.hide_viewport),
            "transform": {
                "location": serialize_value(obj.location),
                "rotation_euler": serialize_value(obj.rotation_euler),
                "rotation_degrees": rotation_degrees,
                "rotation_mode": obj.rotation_mode,
                "scale": serialize_value(obj.scale),
            },
            "world_matrix": world_matrix,
            "world_bbox": _world_bbox(obj, depsgraph),
            "mesh": _mesh_stats(obj),
            "custom_props": _custom_prop_details(obj),
            "modifiers": _modifier_rows(obj, detailed=True),
            "constraints": _constraint_rows(obj, detailed=True),
            "materials": _slot_names(obj),
            "drivers": _driver_rows(obj),
            "fcurves": _fcurve_rows(obj),
        }
    finally:
        if changed_frame:
            scene.frame_set(previous_frame)
    return result


@handler("scene.validate")
def handle_scene_validate(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    if scene is None:
        raise CommandError(ErrorCode.INVALID_STATE, "No active scene")

    issues: list[dict[str, Any]] = []

    def add(severity: str, code: str, obj_name: str | None, message: str) -> None:
        issues.append(
            {
                "severity": severity,
                "code": code,
                "object": obj_name,
                "message": message,
            }
        )

    # Evaluate the depsgraph so driver validity flags are up to date.
    try:
        bpy.context.view_layer.update()
    except Exception:
        pass

    if scene.camera is None:
        add("error", "missing_camera", None, "Scene has no active camera; rendering will fail")
    elif scene.camera.type != "CAMERA":
        add(
            "error",
            "missing_camera",
            scene.camera.name,
            f"Active camera '{scene.camera.name}' is a {scene.camera.type}, not a CAMERA object",
        )

    for obj in scene.objects:
        for row in _driver_rows(obj):
            label = f"{row['source']}:{row['data_path']}[{row['index']}]"
            if not row["is_simple_expression"]:
                add(
                    "warning",
                    "non_simple_driver",
                    obj.name,
                    f"Driver {label} uses a Python expression; it evaluates only with auto-exec enabled",
                )
            if not row["is_valid"]:
                add(
                    "error",
                    "invalid_driver",
                    obj.name,
                    f"Driver {label} is invalid: {row['expression']!r}",
                )

        if obj.type == "LIGHT" and obj.data is not None:
            energy = float(getattr(obj.data, "energy", 0.0))
            if energy <= 0.0:
                add(
                    "warning",
                    "zero_energy_light",
                    obj.name,
                    f"Light '{obj.name}' has energy {energy:g} and contributes no light",
                )

        if obj.type == "MESH" and obj.data is not None:
            mesh = obj.data
            if len(mesh.vertices) == 0 and len(mesh.polygons) == 0:
                add("warning", "empty_mesh", obj.name, f"Mesh object '{obj.name}' has no geometry")

        scale = obj.scale
        zero_axes = [axis for axis, value in zip("XYZ", scale) if abs(float(value)) <= _ZERO_EPS]
        if zero_axes:
            add(
                "warning",
                "zero_scale",
                obj.name,
                f"Object '{obj.name}' has zero scale on axis {','.join(zero_axes)}",
            )

    for image in bpy.data.images:
        if getattr(image, "packed_file", None) is not None:
            continue
        if image.source not in {"FILE", "MOVIE", "SEQUENCE", "TILED"}:
            continue
        filepath = getattr(image, "filepath", "") or ""
        if not filepath:
            continue
        absolute = os.path.abspath(bpy.path.abspath(filepath))
        if not os.path.isfile(absolute):
            add(
                "warning",
                "missing_image",
                image.name,
                f"Image '{image.name}' points to a missing file: {absolute}",
            )

    render = scene.render
    if render.resolution_x <= 0 or render.resolution_y <= 0 or render.resolution_percentage <= 0:
        add(
            "error",
            "invalid_resolution",
            None,
            (
                "Render resolution must be positive, got "
                f"{render.resolution_x}x{render.resolution_y} at {render.resolution_percentage}%"
            ),
        )
    samples = _engine_samples(scene)
    if samples <= 0:
        add(
            "error",
            "invalid_samples",
            None,
            f"Render samples for engine '{render.engine}' must be positive, got {samples}",
        )

    error_count = sum(1 for issue in issues if issue["severity"] == "error")
    warning_count = len(issues) - error_count
    return {
        "ok": error_count == 0,
        "error_count": error_count,
        "warning_count": warning_count,
        "issues": issues,
    }
