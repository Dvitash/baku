"""Object CRUD, transform, duplicate, and join handlers (GPL-3.0-or-later).

All geometry is created and merged with bmesh / bpy.data; no bpy.ops calls are used, so
every command works in stock headless blender -b with no UI context.
"""

from __future__ import annotations

import math
from typing import Any

import bmesh
import bpy
from mathutils import Euler, Matrix, Vector

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import get_object_or_raise, serialize_value, set_smooth_shading
from ..registry import handler
from ..state import DaemonState

DEFAULT_NAMES = {
    "cube": "Cube",
    "ico_sphere": "Icosphere",
    "uv_sphere": "Sphere",
    "cylinder": "Cylinder",
    "cone": "Cone",
    "torus": "Torus",
    "plane": "Plane",
    "grid": "Grid",
    "monkey": "Monkey",
    "empty": "Empty",
    "camera": "Camera",
    "light": "Light",
    "curve": "Curve",
    "text": "Text",
    "mesh": "Mesh",
}

MESH_PRIMITIVES = {
    "cube",
    "ico_sphere",
    "uv_sphere",
    "cylinder",
    "cone",
    "torus",
    "plane",
    "grid",
    "monkey",
    "mesh",
}

_CUSTOM_PROP_META = {
    "description",
    "min",
    "max",
    "soft_min",
    "soft_max",
    "default",
    "step",
    "precision",
    "subtype",
}


# --------------------------------------------------------------------------- helpers


def _vec(value: Any, size: int = 3, label: str = "value") -> list[float]:
    if not isinstance(value, (list, tuple)) or len(value) != size:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"{label} must be a list of {size} numbers",
            {"value": value},
        )
    out: list[float] = []
    for item in value:
        if isinstance(item, bool) or not isinstance(item, (int, float)):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{label} must contain only numbers",
                {"value": value},
            )
        out.append(float(item))
    return out


def _rotation_from_params(params: dict[str, Any]) -> list[float] | None:
    euler = params.get("rotation_euler")
    degrees = params.get("rotation_degrees")
    if euler is not None and degrees is not None:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "Provide either rotation_euler or rotation_degrees, not both",
            {"rotation_euler": euler, "rotation_degrees": degrees},
        )
    if degrees is not None:
        return [math.radians(v) for v in _vec(degrees, label="rotation_degrees")]
    if euler is not None:
        return _vec(euler, label="rotation_euler")
    return None


def _resolve_collection(name: str | None) -> Any:
    scene = bpy.context.scene
    if not name:
        return scene.collection
    coll = bpy.data.collections.get(name)
    if coll is None:
        coll = bpy.data.collections.new(name)
        scene.collection.children.link(coll)
    return coll


def _custom_props(obj: Any) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for key in obj.keys():
        if key.startswith("_"):
            continue
        try:
            out[key] = serialize_value(obj[key])
        except Exception:
            out[key] = str(obj[key])
    return out


def _is_smooth(obj: Any) -> bool:
    if obj.type != "MESH" or not obj.data.polygons:
        return False
    return all(p.use_smooth for p in obj.data.polygons)


def _world_matrix(obj: Any) -> Matrix:
    """World matrix that also works for objects hidden from the depsgraph.

    A visible object's evaluated matrix is authoritative (constraints included).
    hide_viewport removes an object from evaluation, leaving a stale/identity
    matrix_world cache, so hidden objects fall back to their local transform chain.
    """
    if not obj.hide_viewport:
        return obj.matrix_world.copy()
    world = obj.matrix_basis.copy()
    node = obj
    while node.parent is not None:
        world = node.parent.matrix_basis @ node.matrix_parent_inverse @ world
        node = node.parent
    return world


def _object_summary(obj: Any, **extra: Any) -> dict[str, Any]:
    collections = [c.name for c in obj.users_collection]
    summary: dict[str, Any] = {
        "name": obj.name,
        "type": obj.type,
        "data": obj.data.name if obj.data is not None else None,
        "location": serialize_value(obj.location),
        "rotation_euler": serialize_value(obj.rotation_euler),
        "rotation_degrees": [round(math.degrees(a), 5) for a in obj.rotation_euler],
        "rotation_mode": obj.rotation_mode,
        "scale": serialize_value(obj.scale),
        "parent": obj.parent.name if obj.parent is not None else None,
        "collections": collections,
        "collection": collections[0] if collections else "",
        "hide_viewport": bool(obj.hide_viewport),
        "hide_render": bool(obj.hide_render),
        "custom_props": _custom_props(obj),
    }
    if obj.type == "MESH":
        mesh = obj.data
        summary.update(
            vertices=len(mesh.vertices),
            edges=len(mesh.edges),
            polygons=len(mesh.polygons),
            materials=[m.name for m in mesh.materials if m is not None],
            smooth=_is_smooth(obj),
        )
    summary.update(extra)
    return summary


def _new_mesh_object(name: str, mesh: Any) -> Any:
    return bpy.data.objects.new(name, mesh)


def _torus_mesh(name: str, params: dict[str, Any]) -> Any:
    major = float(params.get("major_radius", 1.0))
    minor = float(params.get("minor_radius", 0.25))
    useg = max(3, int(params.get("segments", 48)))
    vseg = max(3, int(params.get("rings", 12)))
    verts: list[tuple[float, float, float]] = []
    faces: list[tuple[int, int, int, int]] = []
    for i in range(useg):
        theta = 2.0 * math.pi * i / useg
        ct, st = math.cos(theta), math.sin(theta)
        for j in range(vseg):
            phi = 2.0 * math.pi * j / vseg
            ring = major + minor * math.cos(phi)
            verts.append((ring * ct, ring * st, minor * math.sin(phi)))
    for i in range(useg):
        ni = (i + 1) % useg
        for j in range(vseg):
            nj = (j + 1) % vseg
            faces.append((i * vseg + j, ni * vseg + j, ni * vseg + nj, i * vseg + nj))
    mesh = bpy.data.meshes.new(name)
    mesh.from_pydata(verts, [], faces)
    mesh.validate()
    mesh.update()
    bm = bmesh.new()
    try:
        bm.from_mesh(mesh)
        bmesh.ops.recalc_face_normals(bm, faces=list(bm.faces))
        bm.to_mesh(mesh)
    finally:
        bm.free()
    mesh.update()
    return mesh


def _explicit_mesh(name: str, params: dict[str, Any]) -> Any:
    verts = params.get("vertices") or []
    edges = params.get("edges") or []
    faces = params.get("faces") or []
    if not verts:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "object.create type='mesh' requires params.vertices",
            {"type": "mesh"},
        )
    try:
        clean_verts = [tuple(_vec(v, size=3, label="params.vertices")) for v in verts]
        clean_edges = [tuple(int(i) for i in edge) for edge in edges]
        clean_faces = [tuple(int(i) for i in face) for face in faces]
    except (TypeError, ValueError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid mesh data: {exc}",
            {"type": "mesh"},
        ) from exc
    mesh = bpy.data.meshes.new(name)
    try:
        mesh.from_pydata(clean_verts, clean_edges, clean_faces)
    except (TypeError, ValueError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid mesh topology: {exc}",
            {"type": "mesh"},
        ) from exc
    mesh.validate(verbose=False)
    mesh.update()
    return mesh


def _build_mesh_primitive(name: str, kind: str, params: dict[str, Any]) -> Any:
    """Build a mesh datablock using bmesh (or explicit from_pydata for torus/mesh)."""
    if kind == "mesh":
        return _explicit_mesh(name, params)
    if kind == "torus":
        return _torus_mesh(name, params)

    mesh = bpy.data.meshes.new(name)
    bm = bmesh.new()
    try:
        if kind == "cube":
            bmesh.ops.create_cube(bm, size=float(params.get("size", 2.0)))
        elif kind == "ico_sphere":
            bmesh.ops.create_icosphere(
                bm,
                subdivisions=max(1, int(params.get("subdivisions", 2))),
                radius=float(params.get("radius", 1.0)),
            )
        elif kind == "uv_sphere":
            bmesh.ops.create_uvsphere(
                bm,
                u_segments=max(3, int(params.get("segments", 32))),
                v_segments=max(3, int(params.get("rings", 16))),
                radius=float(params.get("radius", 1.0)),
            )
        elif kind == "cylinder":
            radius = float(params.get("radius", 1.0))
            bmesh.ops.create_cone(
                bm,
                cap_ends=True,
                cap_tris=False,
                segments=max(3, int(params.get("segments", 32))),
                radius1=radius,
                radius2=radius,
                depth=float(params.get("depth", 2.0)),
            )
        elif kind == "cone":
            bmesh.ops.create_cone(
                bm,
                cap_ends=True,
                cap_tris=False,
                segments=max(3, int(params.get("segments", 32))),
                radius1=float(params.get("radius", 1.0)),
                radius2=float(params.get("radius2", 0.0)),
                depth=float(params.get("depth", 2.0)),
            )
        elif kind == "plane":
            bmesh.ops.create_grid(
                bm,
                x_segments=1,
                y_segments=1,
                size=float(params.get("size", 2.0)) / 2.0,
            )
        elif kind == "grid":
            x_seg = max(1, int(params.get("segments", 10)))
            y_seg = max(1, int(params.get("rings", params.get("segments", 10))))
            bmesh.ops.create_grid(
                bm,
                x_segments=x_seg,
                y_segments=y_seg,
                size=float(params.get("size", 2.0)) / 2.0,
            )
        elif kind == "monkey":
            bmesh.ops.create_monkey(bm)
            size = float(params.get("size", 1.0))
            if size != 1.0:
                bmesh.ops.scale(bm, vec=Vector((size, size, size)), verts=list(bm.verts))
        else:  # pragma: no cover - guarded by schema/global check
            raise CommandError(ErrorCode.VALIDATION_ERROR, f"Unknown primitive '{kind}'")
        bm.to_mesh(mesh)
    finally:
        bm.free()
    mesh.update()
    return mesh


def _create_curve(name: str, params: dict[str, Any]) -> Any:
    curve = bpy.data.curves.new(name, type="CURVE")
    curve.dimensions = "3D"
    points = params.get("points")
    if points:
        spline = curve.splines.new("POLY")
        spline.points.add(len(points) - 1)
        for point, co in zip(spline.points, points):
            x, y, z = _vec(co, size=3, label="params.points")
            point.co = (x, y, z, 1.0)
        spline.use_cyclic_u = bool(params.get("cyclic", False))
    else:
        radius = float(params.get("radius", 1.0))
        spline = curve.splines.new("BEZIER")
        spline.bezier_points.add(3)
        for idx, point in enumerate(spline.bezier_points):
            angle = 2.0 * math.pi * idx / 4.0
            point.co = (radius * math.cos(angle), radius * math.sin(angle), 0.0)
            point.handle_left_type = "AUTO"
            point.handle_right_type = "AUTO"
        spline.use_cyclic_u = True
    if params.get("extrude"):
        curve.bevel_depth = float(params["extrude"])
    return curve


def _create_text(name: str, params: dict[str, Any]) -> Any:
    curve = bpy.data.curves.new(name, type="FONT")
    curve.body = str(params.get("text", "Text"))
    if "size" in params:
        curve.size = float(params["size"])
    curve.extrude = float(params.get("extrude", 0.0))
    curve.align_x = str(params.get("align_x", "LEFT"))
    return curve


def _configure_camera(camera: Any, params: dict[str, Any]) -> None:
    camera.type = str(params.get("camera_type", "PERSP"))
    camera.lens = float(params.get("lens", 50.0))
    camera.sensor_width = float(params.get("sensor_width", 36.0))
    camera.clip_start = float(params.get("clip_start", 0.1))
    camera.clip_end = float(params.get("clip_end", 1000.0))
    if params.get("ortho_scale") is not None:
        camera.ortho_scale = float(params["ortho_scale"])


def _configure_light(light: Any, params: dict[str, Any]) -> None:
    light_type = str(params.get("light_type", "POINT"))
    light.type = light_type
    color = params.get("color")
    if color is not None:
        rgb = _vec(color, size=len(color), label="params.color")
        light.color = tuple(rgb[:3])
    energy = params.get("energy")
    if energy is None:
        energy = 3.0 if light_type == "SUN" else 1000.0
    light.energy = float(energy)
    if light_type in {"POINT", "SPOT"}:
        light.shadow_soft_size = float(
            params.get(
                "shadow_soft_size",
                params.get("size", params.get("radius", 0.25)),
            )
        )
    if light_type == "SPOT":
        light.spot_size = math.radians(float(params.get("spot_size_degrees", 45.0)))
        light.spot_blend = float(params.get("spot_blend", 0.15))
    if light_type == "AREA":
        light.size = float(params.get("size", 1.0))
        if params.get("size_y") is not None:
            light.shape = "RECTANGLE"
            light.size_y = float(params["size_y"])


def _validate_parent(parent_name: str) -> Any:
    return get_object_or_raise(parent_name)


# --------------------------------------------------------------------------- handlers


@handler("object.create")
def handle_create(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    kind = str(params["type"])
    p = params.get("params") or {}
    requested_name = params.get("name")
    name = requested_name or DEFAULT_NAMES.get(kind, "Object")

    if requested_name and bpy.data.objects.get(requested_name) is not None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Object '{requested_name}' already exists; choose another name or delete it first",
            {"object": requested_name},
        )

    parent = None
    if params.get("parent"):
        parent = _validate_parent(str(params["parent"]))

    rotation = _rotation_from_params(params)
    location = _vec(params["location"], label="location") if params.get("location") is not None else [0.0, 0.0, 0.0]
    scale = _vec(params["scale"], label="scale") if params.get("scale") is not None else [1.0, 1.0, 1.0]
    smooth = bool(params.get("smooth", False))

    data: Any = None
    if kind in MESH_PRIMITIVES:
        data = _build_mesh_primitive(name, kind, p)
        obj = _new_mesh_object(name, data)
    elif kind == "empty":
        obj = bpy.data.objects.new(name, None)
        obj.empty_display_type = str(p.get("empty_display_type", "PLAIN_AXES"))
        obj.empty_display_size = float(p.get("empty_display_size", 1.0))
    elif kind == "camera":
        data = bpy.data.cameras.new(name)
        _configure_camera(data, p)
        obj = bpy.data.objects.new(name, data)
    elif kind == "light":
        data = bpy.data.lights.new(name, type=str(p.get("light_type", "POINT")))
        _configure_light(data, p)
        obj = bpy.data.objects.new(name, data)
    elif kind == "curve":
        data = _create_curve(name, p)
        obj = bpy.data.objects.new(name, data)
    elif kind == "text":
        data = _create_text(name, p)
        obj = bpy.data.objects.new(name, data)
    else:  # pragma: no cover - schema enum protects this
        raise CommandError(ErrorCode.VALIDATION_ERROR, f"Unknown object type '{kind}'", {"type": kind})

    obj.location = location
    if rotation is not None:
        if obj.rotation_mode == "QUATERNION":
            obj.rotation_quaternion = Euler(rotation, "XYZ").to_quaternion()
        else:
            obj.rotation_euler = rotation
    obj.scale = scale

    if smooth and obj.type == "MESH":
        set_smooth_shading(obj.data, True)

    collection = _resolve_collection(params.get("collection"))
    collection.objects.link(obj)

    if parent is not None:
        obj.parent = parent
        # Compensate the parent so the requested location/rotation/scale stay world-space.
        obj.matrix_parent_inverse = _world_matrix(parent).inverted()

    bpy.context.view_layer.update()
    return _object_summary(obj, primitive=kind)


@handler("object.transform")
def handle_transform(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(str(params["name"]))
    delta = bool(params.get("delta", False))
    rotation = _rotation_from_params(params)

    if params.get("location") is not None:
        loc = _vec(params["location"], label="location")
        if delta:
            obj.location = Vector(obj.location) + Vector(loc)
        else:
            obj.location = loc

    if rotation is not None:
        if obj.rotation_mode == "QUATERNION":
            if delta:
                current = Euler(obj.rotation_quaternion.to_euler("XYZ"), "XYZ")
                obj.rotation_quaternion = Euler(
                    [a + b for a, b in zip(current, rotation)], "XYZ"
                ).to_quaternion()
            else:
                obj.rotation_quaternion = Euler(rotation, "XYZ").to_quaternion()
        else:
            current_euler = obj.rotation_euler
            if delta:
                obj.rotation_euler = [a + b for a, b in zip(current_euler, rotation)]
            else:
                obj.rotation_euler = rotation

    if params.get("scale") is not None:
        scale = _vec(params["scale"], label="scale")
        if delta:
            obj.scale = [a * b for a, b in zip(obj.scale, scale)]
        else:
            obj.scale = scale

    if params.get("look_at") is not None:
        bpy.context.view_layer.update()
        target = Vector(_vec(params["look_at"], label="look_at"))
        direction = target - _world_matrix(obj).translation
        if direction.length < 1e-9:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                "look_at target coincides with the object's origin",
                {"object": obj.name, "look_at": list(target)},
            )
        track_axis = str(params.get("track_axis", "-Z"))
        up_axis = str(params.get("up_axis", "Y"))
        world_quat = direction.to_track_quat(track_axis, up_axis)
        if obj.parent is not None:
            base = (_world_matrix(obj.parent) @ obj.matrix_parent_inverse).to_quaternion()
            local_quat = base.inverted() @ world_quat
        else:
            local_quat = world_quat
        if obj.rotation_mode == "QUATERNION":
            obj.rotation_quaternion = local_quat
        else:
            obj.rotation_euler = local_quat.to_euler(obj.rotation_mode)

    applied = False
    if params.get("apply_transform"):
        if obj.type != "MESH":
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"apply_transform requires a MESH object, '{obj.name}' is {obj.type}",
                {"object": obj.name, "type": obj.type},
            )
        mesh = obj.data
        if mesh.users > 1:
            obj.data = mesh.copy()
            mesh = obj.data
        matrix = obj.matrix_basis.copy()
        mesh.transform(matrix)
        mesh.update()
        obj.matrix_basis = Matrix.Identity(4)
        obj.delta_location = (0.0, 0.0, 0.0)
        obj.delta_rotation_euler = (0.0, 0.0, 0.0)
        obj.delta_rotation_quaternion = (1.0, 0.0, 0.0, 0.0)
        obj.delta_scale = (1.0, 1.0, 1.0)
        applied = True

    bpy.context.view_layer.update()
    return {
        "name": obj.name,
        "type": obj.type,
        "location": serialize_value(obj.location),
        "rotation_euler": serialize_value(obj.rotation_euler),
        "rotation_degrees": [round(math.degrees(a), 5) for a in obj.rotation_euler],
        "rotation_mode": obj.rotation_mode,
        "scale": serialize_value(obj.scale),
        "matrix_world": serialize_value(obj.matrix_world),
        "applied": applied,
    }


@handler("object.set")
def handle_set(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(str(params["name"]))

    new_name = params.get("new_name")
    if new_name and new_name != obj.name:
        if bpy.data.objects.get(new_name) is not None:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Object '{new_name}' already exists",
                {"object": new_name},
            )
        obj.name = str(new_name)

    if "parent" in params:
        parent_name = params["parent"]
        keep_transform = bool(params.get("keep_transform", True))
        world = _world_matrix(obj)
        if parent_name is None:
            obj.parent = None
            obj.matrix_parent_inverse = Matrix.Identity(4)
            if keep_transform:
                obj.matrix_basis = world
        else:
            parent = _validate_parent(str(parent_name))
            if parent is obj:
                raise CommandError(
                    ErrorCode.INVALID_STATE,
                    "An object cannot be parented to itself",
                    {"object": obj.name},
                )
            ancestor = parent
            while ancestor is not None:
                if ancestor is obj:
                    raise CommandError(
                        ErrorCode.INVALID_STATE,
                        f"Parenting '{obj.name}' to '{parent.name}' would create a cycle",
                        {"object": obj.name, "parent": parent.name},
                    )
                ancestor = ancestor.parent
            obj.parent = parent
            if keep_transform:
                obj.matrix_parent_inverse = _world_matrix(parent).inverted()
                obj.matrix_basis = world
            else:
                obj.matrix_parent_inverse = Matrix.Identity(4)

    if params.get("collection"):
        target = _resolve_collection(str(params["collection"]))
        for coll in list(obj.users_collection):
            coll.objects.unlink(obj)
        target.objects.link(obj)

    if "hide_viewport" in params:
        obj.hide_viewport = bool(params["hide_viewport"])
    if "hide_render" in params:
        obj.hide_render = bool(params["hide_render"])

    if params.get("smooth") is not None:
        if obj.type != "MESH":
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"smooth requires a MESH object, '{obj.name}' is {obj.type}",
                {"object": obj.name, "type": obj.type},
            )
        set_smooth_shading(obj.data, bool(params["smooth"]))

    if params.get("custom_props"):
        _apply_custom_props(obj, params["custom_props"])

    bpy.context.view_layer.update()
    return _object_summary(obj)


def _apply_custom_props(obj: Any, props: dict[str, Any]) -> None:
    # Validate the whole batch first so a bad entry never leaves a partial mutation.
    planned: list[tuple[str, Any, dict[str, Any]]] = []
    for key, raw in props.items():
        if not isinstance(key, str) or not key:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Invalid custom property name: {key!r}",
                {"key": key},
            )
        value = raw
        meta: dict[str, Any] = {}
        if isinstance(raw, dict) and ("value" in raw or "default" in raw):
            value = raw.get("value", raw.get("default"))
            meta = {k: v for k, v in raw.items() if k != "value"}
        if meta:
            unknown = set(meta) - _CUSTOM_PROP_META
            if unknown:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Unknown custom property metadata keys: {sorted(unknown)}",
                    {"key": key, "allowed": sorted(_CUSTOM_PROP_META)},
                )
        planned.append((key, value, meta))

    for key, value, meta in planned:
        if value is None:
            if key in obj:
                del obj[key]
            continue
        obj[key] = value
        if meta:
            try:
                obj.id_properties_ui(key).update(**meta)
            except (TypeError, ValueError) as exc:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Invalid metadata for custom property '{key}': {exc}",
                    {"key": key, "metadata": meta},
                ) from exc


@handler("object.delete")
def handle_delete(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    names: list[str] = []
    if params.get("name") is not None:
        names.append(str(params["name"]))
    if params.get("names") is not None:
        names.extend(str(n) for n in params["names"])
    if not names:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "object.delete requires 'name' or 'names'",
            {"params": params},
        )

    unique: list[str] = []
    seen: set[str] = set()
    for name in names:
        if name not in seen:
            seen.add(name)
            unique.append(name)

    missing = [name for name in unique if bpy.data.objects.get(name) is None]
    if missing:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Object(s) not found: {', '.join(missing)}",
            {
                "missing": missing,
                "available": sorted(o.name for o in bpy.data.objects)[:50],
            },
        )

    for name in unique:
        bpy.data.objects.remove(bpy.data.objects[name], do_unlink=True)

    purged = 0
    if params.get("purge_orphans"):
        purged = int(
            bpy.data.orphans_purge(do_local_ids=True, do_linked_ids=True, do_recursive=True)
            or 0
        )
    bpy.context.view_layer.update()
    return {"deleted": unique, "count": len(unique), "purged": purged}


@handler("object.duplicate")
def handle_duplicate(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    source = get_object_or_raise(str(params["name"]))
    new_name = params.get("new_name")
    if new_name and bpy.data.objects.get(new_name) is not None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Object '{new_name}' already exists",
            {"object": new_name},
        )

    linked = bool(params.get("linked", False))
    duplicate = source.copy()
    if not linked and duplicate.data is not None:
        duplicate.data = duplicate.data.copy()

    if new_name:
        duplicate.name = str(new_name)
    if params.get("location") is not None:
        duplicate.location = _vec(params["location"], label="location")
    if params.get("offset") is not None:
        duplicate.location = Vector(duplicate.location) + Vector(
            _vec(params["offset"], label="offset")
        )

    collections = list(source.users_collection)
    if not collections:
        collections = [bpy.context.scene.collection]
    for coll in collections:
        coll.objects.link(duplicate)

    bpy.context.view_layer.update()
    result: dict[str, Any] = {
        "name": duplicate.name,
        "source": source.name,
        "type": duplicate.type,
        "linked": linked,
        "data": duplicate.data.name if duplicate.data is not None else None,
        "location": serialize_value(duplicate.location),
    }
    if duplicate.type == "MESH":
        result["vertices"] = len(duplicate.data.vertices)
        result["polygons"] = len(duplicate.data.polygons)
    return result


@handler("object.join")
def handle_join(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    bpy.context.view_layer.update()
    target = get_object_or_raise(str(params["target"]))
    if target.type != "MESH":
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"object.join target must be a MESH object, '{target.name}' is {target.type}",
            {"target": target.name, "type": target.type},
        )

    source_names: list[str] = []
    seen: set[str] = set()
    for name in params["sources"]:
        name = str(name)
        if name in seen:
            continue
        seen.add(name)
        source_names.append(name)

    sources = []
    for name in source_names:
        src = get_object_or_raise(name)
        if src is target:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                "object.join sources must not include the target",
                {"target": target.name, "sources": source_names},
            )
        if src.type != "MESH":
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"object.join sources must be MESH objects, '{src.name}' is {src.type}",
                {"source": src.name, "type": src.type},
            )
        if getattr(src.data, "shape_keys", None):
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Cannot join '{src.name}': shape keys are not supported",
                {"source": src.name},
            )
        sources.append(src)

    if getattr(target.data, "shape_keys", None):
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Cannot join into '{target.name}': shape keys are not supported",
            {"target": target.name},
        )

    if target.data.users > 1:
        target.data = target.data.copy()

    material_slots: dict[int, int] = {}
    for idx, material in enumerate(target.data.materials):
        if material is not None:
            material_slots.setdefault(material.as_pointer(), idx)

    combined = bmesh.new()
    try:
        combined.from_mesh(target.data)
        for src in sources:
            slot_map: dict[int, int] = {}
            for idx, material in enumerate(src.data.materials):
                if material is None:
                    slot_map[idx] = 0
                    continue
                key = material.as_pointer()
                if key not in material_slots:
                    target.data.materials.append(material)
                    material_slots[key] = len(target.data.materials) - 1
                slot_map[idx] = material_slots[key]

            relative = _world_matrix(target).inverted() @ _world_matrix(src)
            src_bm = bmesh.new()
            tmp_mesh = bpy.data.meshes.new("_ba_join_tmp")
            try:
                src_bm.from_mesh(src.data)
                src_bm.transform(relative)
                for face in src_bm.faces:
                    face.material_index = slot_map.get(face.material_index, 0)
                src_bm.to_mesh(tmp_mesh)
            finally:
                src_bm.free()
            try:
                combined.from_mesh(tmp_mesh)
            finally:
                bpy.data.meshes.remove(tmp_mesh)

        combined.to_mesh(target.data)
    finally:
        combined.free()

    target.data.update()

    remove_sources = bool(params.get("remove_sources", True))
    if remove_sources:
        for src in sources:
            bpy.data.objects.remove(src, do_unlink=True)

    bpy.context.view_layer.update()
    return {
        "target": target.name,
        "joined": source_names,
        "removed_sources": remove_sources,
        "vertices": len(target.data.vertices),
        "edges": len(target.data.edges),
        "polygons": len(target.data.polygons),
        "materials": [m.name for m in target.data.materials if m is not None],
    }
