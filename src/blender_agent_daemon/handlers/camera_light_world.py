"""Camera, light, and World configuration command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

import math
import os
from typing import Any

import bpy
from mathutils import Vector

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import enable_nodes, serialize_value
from ..registry import handler
from ..state import DaemonState

# Parameters that only make sense for particular light types.
_LIGHT_TYPE_PARAMS: dict[str, set[str]] = {
    "AREA": {"size", "size_y", "shape"},
    "SPOT": {"spot_size_degrees", "spot_blend"},
    "SUN": {"angle_degrees"},
}


def _vec3(value: Any, field: str) -> Vector:
    try:
        values = [float(v) for v in value]
    except (TypeError, ValueError):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"'{field}' must be an array of three numbers",
            {"field": field, "value": value},
        ) from None
    if len(values) != 3:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"'{field}' must contain exactly three numbers",
            {"field": field, "length": len(values)},
        )
    return Vector(values)


def _look_at(obj: Any, target: Vector, location: Vector) -> None:
    direction = target - location
    if direction.length < 1e-9:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "look_at must differ from the object location",
            {"location": list(location), "look_at": list(target)},
        )
    obj.rotation_mode = "XYZ"
    obj.rotation_euler = direction.to_track_quat("-Z", "Y").to_euler()


def _new_object(name: str, data: Any) -> Any:
    obj = bpy.data.objects.new(name, data)
    bpy.context.scene.collection.objects.link(obj)
    return obj


def _resolve_camera_object(params: dict[str, Any]) -> tuple[Any, str]:
    """Return (existing object or None, requested name)."""
    name = params.get("name")
    if name:
        return bpy.data.objects.get(str(name)), str(name)
    scene = bpy.context.scene
    if scene.camera is not None:
        return scene.camera, scene.camera.name
    cameras = [obj for obj in bpy.data.objects if obj.type == "CAMERA"]
    if len(cameras) == 1:
        return cameras[0], cameras[0].name
    return bpy.data.objects.get("Camera"), "Camera"


def _resolve_light_object(params: dict[str, Any]) -> tuple[Any, str]:
    """Return (existing object or None, requested name)."""
    name = params.get("name")
    if name:
        return bpy.data.objects.get(str(name)), str(name)
    lights = [obj for obj in bpy.data.objects if obj.type == "LIGHT"]
    if len(lights) == 1:
        return lights[0], lights[0].name
    return bpy.data.objects.get("Light"), "Light"


@handler("camera.configure")
def handle_camera_configure(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    obj, name = _resolve_camera_object(params)
    created = False

    if obj is not None and obj.type != "CAMERA":
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Object '{obj.name}' is a {obj.type} object, not a camera",
            {"object": obj.name, "type": obj.type},
        )

    existing = obj.data if obj is not None else None
    create_if_missing = bool(params.get("create_if_missing", True))

    # Validate everything that can be validated before mutating the scene.
    clip_start = float(params.get("clip_start", existing.clip_start if existing else 0.1))
    clip_end = float(params.get("clip_end", existing.clip_end if existing else 100.0))
    if clip_start <= 0.0 or clip_end <= 0.0 or clip_start >= clip_end:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "clip_start must be > 0 and less than clip_end",
            {"clip_start": clip_start, "clip_end": clip_end},
        )

    final_location = (
        _vec3(params["location"], "location")
        if "location" in params
        else (Vector(obj.location) if obj is not None else Vector((0.0, 0.0, 0.0)))
    )
    target = _vec3(params["look_at"], "look_at") if "look_at" in params else None
    if target is not None and (target - final_location).length < 1e-9:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "look_at must differ from the camera location",
            {"location": list(final_location), "look_at": list(target)},
        )

    dof_params = params.get("dof") or {}
    focus_object = None
    if "focus_object" in dof_params and dof_params.get("focus_object") is not None:
        focus_object = bpy.data.objects.get(str(dof_params["focus_object"]))
        if focus_object is None:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Focus object '{dof_params['focus_object']}' not found",
                {
                    "object": dof_params["focus_object"],
                    "available": sorted(o.name for o in bpy.data.objects)[:50],
                },
            )

    if obj is None:
        if not create_if_missing:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Camera '{name}' not found",
                {"name": name, "available": sorted(o.name for o in bpy.data.objects if o.type == "CAMERA")},
            )
        cam_data = bpy.data.cameras.new(name)
        obj = _new_object(name, cam_data)
        created = True
    else:
        cam_data = obj.data

    if "type" in params:
        cam_data.type = str(params["type"])
    if "lens" in params:
        cam_data.lens = float(params["lens"])
    if "ortho_scale" in params:
        cam_data.ortho_scale = float(params["ortho_scale"])
    if "sensor_width" in params:
        cam_data.sensor_width = float(params["sensor_width"])
    if "clip_start" in params:
        cam_data.clip_start = clip_start
    if "clip_end" in params:
        cam_data.clip_end = clip_end
    if "shift_x" in params:
        cam_data.shift_x = float(params["shift_x"])
    if "shift_y" in params:
        cam_data.shift_y = float(params["shift_y"])

    if "location" in params:
        obj.location = final_location
    if target is not None:
        _look_at(obj, target, final_location)

    if dof_params:
        dof = cam_data.dof
        if "enabled" in dof_params:
            dof.use_dof = bool(dof_params["enabled"])
        if "focus_distance" in dof_params:
            dof.focus_distance = float(dof_params["focus_distance"])
        if "focus_object" in dof_params:
            dof.focus_object = focus_object
        if "aperture_fstop" in dof_params:
            dof.aperture_fstop = float(dof_params["aperture_fstop"])

    set_active = params.get("set_active")
    if set_active is True or (set_active is None and scene.camera is None):
        scene.camera = obj

    bpy.context.view_layer.update()
    dof = cam_data.dof
    return {
        "name": obj.name,
        "camera": cam_data.name,
        "created": created,
        "active": scene.camera == obj,
        "type": cam_data.type,
        "location": serialize_value(obj.location),
        "rotation_euler": serialize_value(obj.rotation_euler),
        "lens": serialize_value(cam_data.lens),
        "ortho_scale": serialize_value(cam_data.ortho_scale),
        "sensor_width": serialize_value(cam_data.sensor_width),
        "clip_start": serialize_value(cam_data.clip_start),
        "clip_end": serialize_value(cam_data.clip_end),
        "shift_x": serialize_value(cam_data.shift_x),
        "shift_y": serialize_value(cam_data.shift_y),
        "dof": {
            "enabled": bool(dof.use_dof),
            "focus_distance": serialize_value(dof.focus_distance),
            "focus_object": dof.focus_object.name if dof.focus_object is not None else None,
            "aperture_fstop": serialize_value(dof.aperture_fstop),
        },
    }


@handler("light.configure")
def handle_light_configure(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj, name = _resolve_light_object(params)
    created = False

    if obj is not None and obj.type != "LIGHT":
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Object '{obj.name}' is a {obj.type} object, not a light",
            {"object": obj.name, "type": obj.type},
        )

    existing = obj.data if obj is not None else None
    create_if_missing = bool(params.get("create_if_missing", True))
    final_type = str(params.get("light_type") or (existing.type if existing else "POINT"))

    # Reject type-specific parameters that cannot apply to the resulting light.
    provided = set(params)
    invalid: list[str] = []
    for light_type, keys in _LIGHT_TYPE_PARAMS.items():
        if final_type != light_type:
            invalid.extend(sorted(keys & provided))
    if final_type == "AREA" and "shadow_soft_size" in provided:
        invalid.append("shadow_soft_size")
    if invalid:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Parameter(s) {', '.join(sorted(set(invalid)))} do not apply to {final_type} lights",
            {
                "light_type": final_type,
                "invalid_params": sorted(set(invalid)),
                "area_params": sorted(_LIGHT_TYPE_PARAMS["AREA"]),
                "spot_params": sorted(_LIGHT_TYPE_PARAMS["SPOT"]),
                "sun_params": sorted(_LIGHT_TYPE_PARAMS["SUN"]),
            },
        )

    final_location = (
        _vec3(params["location"], "location")
        if "location" in params
        else (Vector(obj.location) if obj is not None else Vector((0.0, 0.0, 0.0)))
    )
    target = _vec3(params["look_at"], "look_at") if "look_at" in params else None
    if target is not None and (target - final_location).length < 1e-9:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "look_at must differ from the light location",
            {"location": list(final_location), "look_at": list(target)},
        )

    if obj is None:
        if not create_if_missing:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Light '{name}' not found",
                {"name": name, "available": sorted(o.name for o in bpy.data.objects if o.type == "LIGHT")},
            )
        light_data = bpy.data.lights.new(name, final_type)
        obj = _new_object(name, light_data)
        created = True
    else:
        light_data = obj.data

    if light_data.type != final_type:
        light_data.type = final_type
        # RNA subclasses are type-specific (PointLight, AreaLight, ...): refresh
        # the wrapper after switching types so type-specific properties exist.
        light_data = bpy.data.lights[light_data.name]

    if "location" in params:
        obj.location = final_location
    if target is not None:
        _look_at(obj, target, final_location)

    if "energy" in params:
        light_data.energy = float(params["energy"])
    if "color" in params:
        color = [float(v) for v in params["color"]]
        light_data.color = (color[0], color[1], color[2])
    if "use_shadow" in params:
        light_data.use_shadow = bool(params["use_shadow"])
    if "shadow_soft_size" in params:
        light_data.shadow_soft_size = float(params["shadow_soft_size"])

    if final_type == "AREA":
        if "shape" in params:
            light_data.shape = str(params["shape"])
        elif "size_y" in params and light_data.shape != "RECTANGLE":
            light_data.shape = "RECTANGLE"
        if "size" in params:
            light_data.size = float(params["size"])
        if "size_y" in params:
            light_data.size_y = float(params["size_y"])
    elif final_type == "SPOT":
        if "spot_size_degrees" in params:
            light_data.spot_size = math.radians(float(params["spot_size_degrees"]))
        if "spot_blend" in params:
            light_data.spot_blend = float(params["spot_blend"])
    elif final_type == "SUN":
        if "angle_degrees" in params:
            light_data.angle = math.radians(float(params["angle_degrees"]))

    bpy.context.view_layer.update()
    return {
        "name": obj.name,
        "light": light_data.name,
        "created": created,
        "light_type": light_data.type,
        "location": serialize_value(obj.location),
        "rotation_euler": serialize_value(obj.rotation_euler),
        "energy": serialize_value(light_data.energy),
        "color": serialize_value(light_data.color),
        "use_shadow": bool(light_data.use_shadow),
        "shadow_soft_size": (
            serialize_value(light_data.shadow_soft_size)
            if light_data.type in ("POINT", "SPOT", "SUN")
            else None
        ),
        "size": serialize_value(light_data.size) if light_data.type == "AREA" else None,
        "size_y": serialize_value(light_data.size_y) if light_data.type == "AREA" else None,
        "shape": light_data.shape if light_data.type == "AREA" else None,
        "spot_size_degrees": (
            serialize_value(math.degrees(light_data.spot_size)) if light_data.type == "SPOT" else None
        ),
        "spot_blend": serialize_value(light_data.spot_blend) if light_data.type == "SPOT" else None,
        "angle_degrees": (
            serialize_value(math.degrees(light_data.angle)) if light_data.type == "SUN" else None
        ),
    }


def _set_input(node_tree: Any, to_socket: Any, from_socket: Any) -> Any:
    """Replace any existing link into to_socket and connect from_socket."""
    for link in list(node_tree.links):
        if link.to_socket == to_socket:
            node_tree.links.remove(link)
    return node_tree.links.new(from_socket, to_socket)


def _find_or_create_node(
    node_tree: Any,
    name: str,
    bl_idname: str,
    *,
    reuse_first: bool = False,
    location: tuple[float, float] | None = None,
) -> tuple[Any, bool]:
    node = node_tree.nodes.get(name)
    if node is not None and node.bl_idname == bl_idname:
        return node, False
    if reuse_first:
        for candidate in node_tree.nodes:
            if candidate.bl_idname == bl_idname:
                return candidate, False
    node = node_tree.nodes.new(bl_idname)
    node.name = name
    node.label = name
    if location is not None:
        node.location = location
    return node, True


def _ensure_world_output(node_tree: Any) -> Any:
    for candidate in node_tree.nodes:
        if candidate.bl_idname == "ShaderNodeOutputWorld":
            return candidate
    node = node_tree.nodes.new("ShaderNodeOutputWorld")
    node.name = "World Output"
    node.location = (0.0, 300.0)
    return node


def _ensure_hdri_nodes(node_tree: Any, background: Any) -> tuple[Any, Any, Any]:
    """Ensure TextureCoordinate -> Mapping -> EnvironmentTexture nodes exist and are linked."""
    texcoord, _ = _find_or_create_node(
        node_tree,
        "BA HDRI Coordinates",
        "ShaderNodeTexCoord",
        location=(-900.0, 300.0),
    )
    mapping, _ = _find_or_create_node(
        node_tree,
        "BA HDRI Mapping",
        "ShaderNodeMapping",
        location=(-700.0, 300.0),
    )
    environment, _ = _find_or_create_node(
        node_tree,
        "BA HDRI Environment",
        "ShaderNodeTexEnvironment",
        reuse_first=True,
        location=(-450.0, 300.0),
    )
    _set_input(node_tree, mapping.inputs["Vector"], texcoord.outputs["Generated"])
    _set_input(node_tree, environment.inputs["Vector"], mapping.outputs["Vector"])
    _set_input(node_tree, background.inputs["Color"], environment.outputs["Color"])
    return texcoord, mapping, environment


def _hdri_rotation(node: Any) -> list[float] | None:
    if node is None:
        return None
    rotation = node.inputs["Rotation"].default_value
    return [round(math.degrees(float(value)), 5) for value in rotation]


@handler("world.configure")
def handle_world_configure(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene

    # Preflight optional features before mutating the scene.
    hdri_path = params.get("hdri_path")
    resolved_path: str | None = None
    if hdri_path is not None:
        resolved_path = os.path.abspath(os.path.expanduser(str(hdri_path)))
        if not os.path.isfile(resolved_path):
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"HDRI file not found: {resolved_path}",
                {"path": resolved_path},
            )

    eevee = getattr(scene, "eevee", None)
    if "use_ambient_occlusion" in params and (
        eevee is None or not hasattr(eevee, "use_fast_gi")
    ):
        raise CommandError(
            ErrorCode.INVALID_STATE,
            "This Blender build has no EEVEE fast-GI setting for ambient occlusion",
            {"blender_version": bpy.app.version_string},
        )

    world = scene.world
    created = False
    if world is None:
        world = bpy.data.worlds.new("World")
        scene.world = world
        created = True

    node_tree = enable_nodes(world)
    if node_tree is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"World '{world.name}' has no node tree",
            {"world": world.name},
        )

    if resolved_path is None and "hdri_rotation_degrees" in params:
        if not any(node.bl_idname == "ShaderNodeTexEnvironment" for node in node_tree.nodes):
            raise CommandError(
                ErrorCode.INVALID_STATE,
                "No HDRI environment texture is configured on this world",
                {"world": world.name},
            )

    background, _ = _find_or_create_node(
        node_tree,
        "Background",
        "ShaderNodeBackground",
        reuse_first=True,
        location=(-200.0, 300.0),
    )
    output = _ensure_world_output(node_tree)
    _set_input(node_tree, output.inputs["Surface"], background.outputs["Background"])

    if "color" in params:
        color = [float(v) for v in params["color"]]
        background.inputs["Color"].default_value = (color[0], color[1], color[2], 1.0)
        world.color = (color[0], color[1], color[2])

    if "strength" in params:
        background.inputs["Strength"].default_value = float(params["strength"])
    if "hdri_strength" in params:
        background.inputs["Strength"].default_value = float(params["hdri_strength"])

    mapping_node = None
    environment_node = None
    if resolved_path is not None:
        image = bpy.data.images.load(resolved_path, check_existing=True)
        _, mapping_node, environment_node = _ensure_hdri_nodes(node_tree, background)
        environment_node.image = image
    elif "hdri_rotation_degrees" in params:
        _, mapping_node, environment_node = _ensure_hdri_nodes(node_tree, background)

    if "hdri_rotation_degrees" in params:
        rotation = params["hdri_rotation_degrees"]
        if isinstance(rotation, (int, float)) and not isinstance(rotation, bool):
            radians = (0.0, 0.0, math.radians(float(rotation)))
        else:
            radians = tuple(math.radians(float(value)) for value in rotation)
        if mapping_node is not None:
            mapping_node.inputs["Rotation"].default_value = radians

    if "use_ambient_occlusion" in params:
        enabled = bool(params["use_ambient_occlusion"])
        eevee.use_fast_gi = enabled
        if enabled and hasattr(eevee, "fast_gi_method"):
            eevee.fast_gi_method = "AMBIENT_OCCLUSION_ONLY"

    if environment_node is None:
        environment_node = next(
            (node for node in node_tree.nodes if node.bl_idname == "ShaderNodeTexEnvironment"),
            None,
        )
    if mapping_node is None and environment_node is not None:
        mapping_node = next(
            (
                link.from_node
                for link in node_tree.links
                if link.to_socket == environment_node.inputs["Vector"]
                and link.from_node.bl_idname == "ShaderNodeMapping"
            ),
            None,
        )

    hdri = None
    if environment_node is not None and environment_node.image is not None:
        image = environment_node.image
        image_path = bpy.path.abspath(image.filepath) if image.filepath else ""
        hdri = {
            "path": os.path.abspath(image_path) if image_path else "",
            "image": image.name,
            "rotation_degrees": _hdri_rotation(mapping_node) or [0.0, 0.0, 0.0],
        }

    color_value = background.inputs["Color"].default_value
    return {
        "world": world.name,
        "created": created,
        "color": [
            round(float(color_value[0]), 5),
            round(float(color_value[1]), 5),
            round(float(color_value[2]), 5),
        ],
        "strength": round(float(background.inputs["Strength"].default_value), 5),
        "hdri": hdri,
        "use_ambient_occlusion": bool(getattr(eevee, "use_fast_gi", False)),
        "fast_gi_method": str(getattr(eevee, "fast_gi_method", "")) if eevee is not None else "",
    }
