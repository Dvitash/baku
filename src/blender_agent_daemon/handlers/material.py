"""Material & shader shorthand command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import enable_nodes
from ..registry import handler
from ..state import DaemonState

# Warm, matte clay defaults (linear scene-referred RGBA).
CLAY_BASE_COLOR = (0.72, 0.58, 0.48, 1.0)
CLAY_ROUGHNESS = 0.65
CLAY_SUBSURFACE_WEIGHT = 0.06
CLAY_SUBSURFACE_SCALE = 0.05
CLAY_BUMP_STRENGTH = 0.18
CLAY_NOISE_SCALE = 9.0
CLAY_NOISE_DETAIL = 3.0
CLAY_VORONOI_SCALE = 6.0

BUMP_STRENGTH_DEFAULT = 0.2
BUMP_DISTANCE = 0.1
NOISE_SCALE_DEFAULT = 8.0
NOISE_DETAIL_DEFAULT = 2.0

_PRINCIPLED_SOCKETS = {
    "base_color": "Base Color",
    "metallic": "Metallic",
    "roughness": "Roughness",
    "ior": "IOR",
    "alpha": "Alpha",
    "subsurface_weight": "Subsurface Weight",
    "subsurface_scale": "Subsurface Scale",
    "coat_weight": "Coat Weight",
    "emission_color": "Emission Color",
    "emission_strength": "Emission Strength",
}


def _srgb_to_linear(channel: float) -> float:
    if channel <= 0.04045:
        return channel / 12.92
    return ((channel + 0.055) / 1.055) ** 2.4


def _parse_color(value: Any, field: str) -> tuple[float, float, float, float]:
    """Parse a linear RGBA array or an sRGB hex string into linear RGBA."""
    if isinstance(value, str):
        text = value.strip()
        digits = text[1:] if text.startswith("#") else ""
        if len(digits) not in (6, 8):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{field} must be an sRGB hex color like '#ff8800' or '#ff8800ff'",
                {"field": field, "value": value},
            )
        try:
            channels = [int(digits[i : i + 2], 16) / 255.0 for i in range(0, len(digits), 2)]
        except ValueError:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{field} is not valid hexadecimal: {value!r}",
                {"field": field, "value": value},
            )
        rgb = [_srgb_to_linear(c) for c in channels[:3]]
        alpha = channels[3] if len(channels) == 4 else 1.0
        return (rgb[0], rgb[1], rgb[2], alpha)

    if isinstance(value, (list, tuple)):
        if len(value) not in (3, 4):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{field} must have 3 (RGB) or 4 (RGBA) numeric channels",
                {"field": field, "value": list(value)},
            )
        try:
            channels = [float(c) for c in value]
        except (TypeError, ValueError):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{field} channels must be numbers",
                {"field": field, "value": list(value)},
            )
        alpha = channels[3] if len(channels) == 4 else 1.0
        return (channels[0], channels[1], channels[2], alpha)

    raise CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"{field} must be a numeric RGBA array or an sRGB hex string",
        {"field": field, "value": value},
    )


def _round(value: float) -> float:
    return round(float(value), 5)


def _remove_node(nt: Any, node: Any) -> None:
    for link in list(nt.links):
        if link.from_node == node or link.to_node == node:
            nt.links.remove(link)
    nt.nodes.remove(node)


def _get_or_create_node(
    nt: Any,
    name: str,
    bl_idname: str,
    location: tuple[float, float],
) -> tuple[Any, bool]:
    """Return a stable named node, replacing a same-named node of the wrong type."""
    node = nt.nodes.get(name)
    if node is not None and node.bl_idname == bl_idname:
        return node, False
    if node is not None:
        _remove_node(nt, node)
    node = nt.nodes.new(bl_idname)
    node.name = name
    node.label = name
    node.location = location
    return node, True


def _ensure_principled(nt: Any) -> Any:
    node = nt.nodes.get("BA_Principled")
    if node is not None and node.bl_idname == "ShaderNodeBsdfPrincipled":
        return node
    for candidate in nt.nodes:
        if candidate.bl_idname == "ShaderNodeBsdfPrincipled":
            return candidate
    node = nt.nodes.new("ShaderNodeBsdfPrincipled")
    node.name = "BA_Principled"
    node.label = "Principled BSDF"
    node.location = (-200.0, 100.0)
    return node


def _ensure_output(nt: Any) -> Any:
    node = nt.nodes.get("BA_Output")
    if node is not None and node.bl_idname == "ShaderNodeOutputMaterial":
        return node
    for candidate in nt.nodes:
        if candidate.bl_idname == "ShaderNodeOutputMaterial":
            return candidate
    node = nt.nodes.new("ShaderNodeOutputMaterial")
    node.name = "BA_Output"
    node.label = "Material Output"
    node.location = (200.0, 100.0)
    return node


def _set_input(node: Any, socket_name: str, value: Any) -> None:
    socket = node.inputs.get(socket_name)
    if socket is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Node '{node.name}' has no input socket '{socket_name}'",
            {"node": node.name, "socket": socket_name},
        )
    socket.default_value = value


def _link_replace(nt: Any, from_socket: Any, to_socket: Any) -> None:
    for link in list(nt.links):
        if link.to_socket == to_socket:
            nt.links.remove(link)
    nt.links.new(from_socket, to_socket)


def _set_enum(datablock: Any, attr: str, value: str) -> None:
    try:
        setattr(datablock, attr, value)
    except (AttributeError, TypeError):
        pass


def _socket_number(node: Any, socket_name: str) -> float | None:
    socket = node.inputs.get(socket_name)
    if socket is None:
        return None
    return _round(socket.default_value)


def _socket_rgba(node: Any, socket_name: str) -> list[float]:
    socket = node.inputs.get(socket_name)
    values = list(socket.default_value) if socket is not None else [0.0, 0.0, 0.0, 1.0]
    return [_round(c) for c in values]


def _principled_state(principled: Any) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for key, socket_name in _PRINCIPLED_SOCKETS.items():
        if socket_name in ("Base Color", "Emission Color"):
            out[key] = _socket_rgba(principled, socket_name)
        else:
            value = _socket_number(principled, socket_name)
            out[key] = 0.0 if value is None else value
    return out


def _bump_state(nt: Any, principled: Any) -> dict[str, Any]:
    bump = nt.nodes.get("BA_Bump")
    normal = principled.inputs.get("Normal")
    linked = (
        bump is not None
        and normal is not None
        and any(link.from_node == bump and link.to_socket == normal for link in nt.links)
    )
    if not linked:
        return {"enabled": False, "strength": None, "source": None, "scale": None, "detail": None}

    voronoi = nt.nodes.get("BA_Voronoi")
    noise = nt.nodes.get("BA_Noise")
    source = "voronoi" if voronoi is not None else ("noise" if noise is not None else None)
    texture = voronoi if source == "voronoi" else noise
    scale = _socket_number(texture, "Scale") if texture is not None else None
    detail = _socket_number(texture, "Detail") if source == "noise" and texture is not None else None
    return {
        "enabled": True,
        "strength": _socket_number(bump, "Strength"),
        "source": source,
        "scale": scale,
        "detail": detail,
    }


def _build_bump(
    nt: Any,
    principled: Any,
    params: dict[str, Any],
    strength: float,
    preset: bool,
) -> None:
    if "voronoi_scale" in params:
        source = "voronoi"
    elif "noise_scale" in params or "noise_detail" in params:
        source = "noise"
    elif nt.nodes.get("BA_Voronoi") is not None and nt.nodes.get("BA_Noise") is None:
        source = "voronoi"
    else:
        source = "noise"

    base_x = float(principled.location[0])
    base_y = float(principled.location[1])

    if source == "voronoi":
        stale = nt.nodes.get("BA_Noise")
        if stale is not None:
            _remove_node(nt, stale)
        texture, created = _get_or_create_node(
            nt,
            "BA_Voronoi",
            "ShaderNodeTexVoronoi",
            (base_x - 600.0, base_y - 200.0),
        )
        if "voronoi_scale" in params:
            scale = float(params["voronoi_scale"])
        elif preset:
            scale = CLAY_VORONOI_SCALE
        else:
            scale = float(texture.inputs["Scale"].default_value) if not created else 5.0
        _set_input(texture, "Scale", scale)
        height_socket = texture.outputs["Distance"]
    else:
        stale = nt.nodes.get("BA_Voronoi")
        if stale is not None:
            _remove_node(nt, stale)
        texture, created = _get_or_create_node(
            nt,
            "BA_Noise",
            "ShaderNodeTexNoise",
            (base_x - 600.0, base_y - 200.0),
        )
        if "noise_scale" in params:
            scale = float(params["noise_scale"])
        elif preset:
            scale = CLAY_NOISE_SCALE
        else:
            scale = (
                float(texture.inputs["Scale"].default_value)
                if not created
                else NOISE_SCALE_DEFAULT
            )
        if "noise_detail" in params:
            detail = float(params["noise_detail"])
        elif preset:
            detail = CLAY_NOISE_DETAIL
        else:
            detail = (
                float(texture.inputs["Detail"].default_value)
                if not created
                else NOISE_DETAIL_DEFAULT
            )
        _set_input(texture, "Scale", scale)
        _set_input(texture, "Detail", detail)
        height_socket = texture.outputs["Factor"]

    bump, bump_created = _get_or_create_node(
        nt,
        "BA_Bump",
        "ShaderNodeBump",
        (base_x - 300.0, base_y - 200.0),
    )
    _set_input(bump, "Strength", strength)
    if bump_created:
        _set_input(bump, "Distance", BUMP_DISTANCE)

    normal = principled.inputs.get("Normal")
    if normal is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            "Principled BSDF node has no Normal input socket",
            {"node": principled.name},
        )
    _link_replace(nt, height_socket, bump.inputs["Height"])
    _link_replace(nt, bump.outputs["Normal"], normal)


def _clear_bump(nt: Any) -> None:
    for name in ("BA_Bump", "BA_Noise", "BA_Voronoi"):
        node = nt.nodes.get(name)
        if node is not None:
            _remove_node(nt, node)


def _object_materials(obj: Any) -> Any:
    data = getattr(obj, "data", None)
    materials = getattr(data, "materials", None)
    if materials is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Object '{obj.name}' ({obj.type}) does not support material slots",
            {"object": obj.name, "type": getattr(obj, "type", "UNKNOWN")},
        )
    return materials


def _assign_slot(obj: Any, material: Any, slot_index: int) -> int:
    materials = _object_materials(obj)
    while len(materials) < slot_index:
        materials.append(None)
    if slot_index < len(materials):
        materials[slot_index] = material
    else:
        materials.append(material)
    return len(materials)


@handler("material.create")
def handle_material_create(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    name = str(params["name"])
    preset = bool(params.get("clay_preset", False))

    # Validate colors and assignment targets before mutating anything.
    base_color = _parse_color(params["base_color"], "base_color") if "base_color" in params else None
    emission_color = (
        _parse_color(params["emission_color"], "emission_color")
        if "emission_color" in params
        else None
    )
    targets: list[Any] = []
    for obj_name in params.get("assign_to") or []:
        obj = bpy.data.objects.get(obj_name)
        if obj is None:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Object '{obj_name}' not found for assignment",
                {
                    "object": obj_name,
                    "available": sorted(o.name for o in bpy.data.objects)[:50],
                },
            )
        _object_materials(obj)
        targets.append(obj)

    if preset:
        if base_color is None:
            base_color = CLAY_BASE_COLOR
        roughness = float(params["roughness"]) if "roughness" in params else CLAY_ROUGHNESS
        metallic = float(params["metallic"]) if "metallic" in params else 0.0
        subsurface_weight = (
            float(params["subsurface_weight"])
            if "subsurface_weight" in params
            else CLAY_SUBSURFACE_WEIGHT
        )
        subsurface_scale = (
            float(params["subsurface_scale"])
            if "subsurface_scale" in params
            else CLAY_SUBSURFACE_SCALE
        )
        emission_strength = (
            float(params["emission_strength"]) if "emission_strength" in params else 0.0
        )
    else:
        roughness = float(params["roughness"]) if "roughness" in params else None
        metallic = float(params["metallic"]) if "metallic" in params else None
        subsurface_weight = (
            float(params["subsurface_weight"]) if "subsurface_weight" in params else None
        )
        subsurface_scale = (
            float(params["subsurface_scale"]) if "subsurface_scale" in params else None
        )
        emission_strength = (
            float(params["emission_strength"]) if "emission_strength" in params else None
        )

    ior = float(params["ior"]) if "ior" in params else None
    alpha = float(params["alpha"]) if "alpha" in params else None
    coat_weight = float(params["coat_weight"]) if "coat_weight" in params else None

    material = bpy.data.materials.get(name)
    created = material is None
    if material is None:
        material = bpy.data.materials.new(name)

    nt = enable_nodes(material)
    if nt is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Could not enable a node tree on material '{material.name}'",
            {"material": material.name},
        )

    principled = _ensure_principled(nt)
    output = _ensure_output(nt)
    surface = output.inputs.get("Surface")
    if surface is not None and not any(link.to_socket == surface for link in nt.links):
        nt.links.new(principled.outputs["BSDF"], surface)

    if base_color is not None:
        _set_input(principled, "Base Color", base_color)
        material.diffuse_color = base_color
    if roughness is not None:
        _set_input(principled, "Roughness", roughness)
        material.roughness = roughness
    if metallic is not None:
        _set_input(principled, "Metallic", metallic)
        material.metallic = metallic
    if ior is not None:
        _set_input(principled, "IOR", ior)
    if alpha is not None:
        _set_input(principled, "Alpha", alpha)
        if alpha < 1.0:
            _set_enum(material, "blend_method", "BLEND")
            _set_enum(material, "surface_render_method", "BLENDED")
        else:
            _set_enum(material, "blend_method", "OPAQUE")
            _set_enum(material, "surface_render_method", "DITHERED")
    if subsurface_weight is not None:
        _set_input(principled, "Subsurface Weight", subsurface_weight)
    if subsurface_scale is not None:
        _set_input(principled, "Subsurface Scale", subsurface_scale)
    if coat_weight is not None:
        _set_input(principled, "Coat Weight", coat_weight)
    if emission_color is not None:
        _set_input(principled, "Emission Color", emission_color)
    if emission_strength is not None:
        _set_input(principled, "Emission Strength", emission_strength)

    texture_requested = any(k in params for k in ("noise_scale", "noise_detail", "voronoi_scale"))
    if "bump_strength" in params:
        bump_strength = float(params["bump_strength"])
    elif preset:
        bump_strength = CLAY_BUMP_STRENGTH
    elif texture_requested:
        bump_strength = BUMP_STRENGTH_DEFAULT
    else:
        bump_strength = None

    if bump_strength is not None:
        if bump_strength > 0.0:
            _build_bump(nt, principled, params, bump_strength, preset)
        else:
            _clear_bump(nt)

    assigned: list[str] = []
    for obj in targets:
        _assign_slot(obj, material, 0)
        assigned.append(obj.name)

    return {
        "name": material.name,
        "created": created,
        "clay_preset": preset,
        "node_count": len(nt.nodes),
        "assigned_to": assigned,
        "principled": _principled_state(principled),
        "bump": _bump_state(nt, principled),
    }


@handler("material.assign")
def handle_material_assign(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    material_name = str(params["material"])
    object_name = str(params["object"])
    slot_index = int(params.get("slot_index", 0))
    face_indices = params.get("face_indices")

    material = bpy.data.materials.get(material_name)
    if material is None:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Material '{material_name}' not found",
            {
                "material": material_name,
                "available": sorted(m.name for m in bpy.data.materials)[:50],
            },
        )
    obj = bpy.data.objects.get(object_name)
    if obj is None:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Object '{object_name}' not found",
            {
                "object": object_name,
                "available": sorted(o.name for o in bpy.data.objects)[:50],
            },
        )

    mesh = None
    if face_indices is not None:
        if obj.type != "MESH" or getattr(obj.data, "polygons", None) is None:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"face_indices requires a mesh object; '{obj.name}' is {obj.type}",
                {"object": obj.name, "type": obj.type},
            )
        mesh = obj.data
        invalid = [idx for idx in face_indices if idx < 0 or idx >= len(mesh.polygons)]
        if invalid:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"face_indices out of range for '{obj.name}' ({len(mesh.polygons)} polygons)",
                {
                    "object": obj.name,
                    "invalid_indices": invalid,
                    "polygon_count": len(mesh.polygons),
                },
            )

    slots = _assign_slot(obj, material, slot_index)

    assigned_faces = 0
    if mesh is not None:
        for idx in face_indices:
            mesh.polygons[idx].material_index = slot_index
        mesh.update()
        assigned_faces = len(face_indices)

    materials = list(obj.data.materials)
    return {
        "object": obj.name,
        "material": material.name,
        "slot_index": slot_index,
        "slots": slots,
        "materials": [m.name if m is not None else None for m in materials],
        "assigned_faces": assigned_faces,
        "face_indices": list(face_indices) if face_indices is not None else [],
    }


@handler("material.list")
def handle_material_list(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    assigned: dict[str, dict[str, Any]] = {}
    for obj in sorted(bpy.data.objects, key=lambda o: o.name):
        data = getattr(obj, "data", None)
        materials = getattr(data, "materials", None)
        if materials is None:
            continue
        for slot_idx, material in enumerate(materials):
            if material is None:
                continue
            info = assigned.setdefault(material.name, {"objects": [], "slots": []})
            if obj.name not in info["objects"]:
                info["objects"].append(obj.name)
            info["slots"].append({"object": obj.name, "slot": slot_idx})

    items: list[dict[str, Any]] = []
    for material in sorted(bpy.data.materials, key=lambda m: m.name):
        info = assigned.get(material.name, {"objects": [], "slots": []})
        nt = getattr(material, "node_tree", None)
        items.append(
            {
                "name": material.name,
                "users": int(material.users),
                "node_count": len(nt.nodes) if nt is not None else 0,
                "assigned_objects": info["objects"],
                "assigned_slots": info["slots"],
            }
        )
    return {"count": len(items), "materials": items}
