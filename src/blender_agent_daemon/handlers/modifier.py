"""Modifier command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import get_object_or_raise
from ..registry import handler
from ..state import DaemonState

_TEXTURE_TYPES = ("CLOUDS", "VORONOI", "MARBLE", "STUCCI", "WOOD")
_AXIS_PROPS = {"use_axis", "use_bisect_axis", "use_bisect_flip_axis"}

_ID_COLLECTIONS: dict[str, str] | None = None


def _id_collection_names() -> dict[str, str]:
    """Map RNA ID type identifiers (Object, Texture, ...) to bpy.data collection names."""
    global _ID_COLLECTIONS
    if _ID_COLLECTIONS is not None:
        return _ID_COLLECTIONS
    mapping: dict[str, str] = {
        "Object": "objects",
        "Texture": "textures",
        "NodeTree": "node_groups",
        "Collection": "collections",
        "Material": "materials",
        "Image": "images",
        "Mesh": "meshes",
        "Curve": "curves",
        "Scene": "scenes",
        "World": "worlds",
        "Camera": "cameras",
        "Light": "lights",
        "Action": "actions",
        "Text": "texts",
        "Armature": "armatures",
        "Lattice": "lattices",
        "VectorFont": "fonts",
        "Speaker": "speakers",
        "Sound": "sounds",
        "MovieClip": "movieclips",
        "Mask": "masks",
        "Paint": "paints",
        "ParticleSettings": "particles",
        "LineStyle": "linestyles",
        "FreestyleLineStyle": "linestyles",
        "WorkSpace": "workspaces",
        "Screen": "screens",
    }
    try:
        for prop in bpy.data.bl_rna.properties:
            if prop.type != "COLLECTION":
                continue
            try:
                ident = getattr(prop.fixed_type, "identifier", None)
            except Exception:
                ident = None
            if ident:
                mapping[ident] = prop.identifier
    except Exception:
        pass
    _ID_COLLECTIONS = mapping
    return mapping


def _modifier_types() -> list[str]:
    try:
        prop = bpy.types.Modifier.bl_rna.properties.get("type")
    except Exception:
        prop = None
    if prop is None:
        return []
    return sorted(item.identifier for item in prop.enum_items)


def _writable_props(target: Any) -> list[str]:
    return sorted(
        p.identifier
        for p in target.bl_rna.properties
        if not p.is_readonly and p.identifier != "rna_type"
    )


def _enum_values(prop: Any) -> list[str]:
    return [item.identifier for item in prop.enum_items]


def _is_axis_shorthand(value: Any) -> bool:
    if isinstance(value, str):
        return True
    return isinstance(value, (list, tuple)) and bool(value) and all(isinstance(v, str) for v in value)


def _axis_vector(value: Any) -> list[bool]:
    if isinstance(value, str):
        chars = value.lower()
    else:
        chars = "".join(str(v).lower() for v in value)
    return ["x" in chars, "y" in chars, "z" in chars]


def _coerce_value(prop: Any, value: Any, label: str) -> Any:
    """Coerce a JSON value to the type expected by an RNA property."""
    if prop.type == "POINTER":
        if value is None:
            return None
        if not isinstance(value, str):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{label}: expected a datablock name string or null",
                {"property": prop.identifier, "got": type(value).__name__},
            )
        try:
            id_type = prop.fixed_type.identifier
        except Exception:
            id_type = ""
        collection_name = _id_collection_names().get(id_type)
        collection = getattr(bpy.data, collection_name, None) if collection_name else None
        if collection is None:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{label}: unsupported pointer target type '{id_type}'",
                {"property": prop.identifier, "id_type": id_type},
            )
        idblock = collection.get(value)
        if idblock is None:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"{label}: {id_type} '{value}' not found",
                {"property": prop.identifier, "name": value, "available": sorted(collection.keys())[:50]},
            )
        return idblock

    if prop.type == "ENUM":
        allowed = _enum_values(prop)
        if not isinstance(value, str) or value not in allowed:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{label}: invalid enum value {value!r}; expected one of {allowed}",
                {"property": prop.identifier, "value": value, "allowed": allowed},
            )
        return value

    if prop.is_array:
        if not isinstance(value, (list, tuple)):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{label}: expected an array of {prop.array_length or 'N'} values",
                {"property": prop.identifier, "value": value},
            )
        if prop.type == "BOOLEAN":
            return tuple(bool(v) for v in value)
        if prop.type == "INT":
            return tuple(int(v) for v in value)
        if prop.type == "FLOAT":
            return tuple(float(v) for v in value)
        return tuple(value)

    if prop.type == "BOOLEAN":
        return bool(value)
    if prop.type == "INT":
        return int(value)
    if prop.type == "FLOAT":
        return float(value)
    if prop.type == "STRING":
        return str(value)
    return value


def _set_rna_props(target: Any, props: dict[str, Any], kind: str, forbidden: set[str]) -> None:
    """Assign a props dict onto a modifier or texture with validation and coercion."""
    for key, value in props.items():
        if key in forbidden:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Cannot set {kind} property '{key}' through props; use the dedicated parameter",
                {"property": key, "forbidden": sorted(forbidden)},
            )
        prop = target.bl_rna.properties.get(key)
        if prop is None:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Unknown {kind} property '{key}'",
                {"property": key, "available": _writable_props(target)},
            )
        if prop.is_readonly:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{kind.capitalize()} property '{key}' is read-only",
                {"property": key, "available": _writable_props(target)},
            )
        label = f"{kind} property '{key}'"
        if key in _AXIS_PROPS and _is_axis_shorthand(value):
            value = _axis_vector(value)
        coerced = _coerce_value(prop, value, label)
        try:
            setattr(target, key, coerced)
        except (TypeError, ValueError, AttributeError) as exc:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Invalid value for {label}: {exc}",
                {"property": key, "value": value, "allowed": _enum_values(prop) if prop.type == "ENUM" else None},
            ) from exc


def _modifier_index(obj: Any, name: str) -> int:
    try:
        return obj.modifiers.find(name)
    except Exception:
        return -1


def _get_modifier(obj: Any, name: str) -> tuple[Any, int]:
    index = _modifier_index(obj, name)
    if index < 0:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Modifier '{name}' not found on object '{obj.name}'",
            {"object": obj.name, "modifier": name, "available": [m.name for m in obj.modifiers]},
        )
    return obj.modifiers[index], index


def _create_texture(modifier_name: str, spec: dict[str, Any]) -> Any:
    tex_type = spec.get("type", "CLOUDS")
    if tex_type not in _TEXTURE_TYPES:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid texture type '{tex_type}'; expected one of {list(_TEXTURE_TYPES)}",
            {"texture_type": tex_type, "allowed": list(_TEXTURE_TYPES)},
        )
    name = spec.get("name") or f"{modifier_name}_tex"
    texture = bpy.data.textures.new(name=name, type=tex_type)
    try:
        _set_rna_props(
            texture,
            {k: v for k, v in spec.items() if k not in ("name", "type")},
            "texture",
            {"name", "type", "rna_type"},
        )
    except Exception:
        if texture.users == 0:
            bpy.data.textures.remove(texture)
        raise
    return texture


@handler("modifier.add")
def handle_add(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    mod_type = str(params["type"]).strip()
    available_types = _modifier_types()
    if mod_type not in available_types:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Unknown modifier type '{mod_type}'",
            {"modifier_type": mod_type, "available": available_types},
        )

    name = params.get("name") or mod_type.replace("_", " ").title()
    try:
        modifier = obj.modifiers.new(name=name, type=mod_type)
    except (TypeError, RuntimeError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Could not add modifier type '{mod_type}' to {obj.type.lower()} object '{obj.name}': {exc}",
            {"object": obj.name, "modifier_type": mod_type, "object_type": obj.type},
        ) from exc

    created_texture = None
    try:
        _set_rna_props(modifier, params.get("props") or {}, "modifier", {"name", "type", "rna_type"})
        texture_spec = params.get("texture")
        if texture_spec is not None:
            if not hasattr(modifier, "texture"):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Modifier '{modifier.name}' ({modifier.type}) has no texture slot",
                    {"object": obj.name, "modifier": modifier.name, "modifier_type": modifier.type},
                )
            created_texture = _create_texture(modifier.name, dict(texture_spec))
            modifier.texture = created_texture
        if "show_viewport" in params:
            modifier.show_viewport = bool(params["show_viewport"])
        if "show_render" in params:
            modifier.show_render = bool(params["show_render"])
    except Exception:
        if created_texture is not None and created_texture.users == 0:
            bpy.data.textures.remove(created_texture)
        if _modifier_index(obj, modifier.name) >= 0:
            obj.modifiers.remove(modifier)
        raise

    texture = getattr(modifier, "texture", None)
    return {
        "object": obj.name,
        "modifier": modifier.name,
        "type": modifier.type,
        "index": _modifier_index(obj, modifier.name),
        "show_viewport": modifier.show_viewport,
        "show_render": modifier.show_render,
        "texture": texture.name if texture is not None else None,
    }


@handler("modifier.set")
def handle_set(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    modifier, previous_index = _get_modifier(obj, params["name"])

    _set_rna_props(modifier, params.get("props") or {}, "modifier", {"name", "type", "rna_type"})
    if "show_viewport" in params:
        modifier.show_viewport = bool(params["show_viewport"])
    if "show_render" in params:
        modifier.show_render = bool(params["show_render"])
    if "index" in params:
        new_index = int(params["index"])
        count = len(obj.modifiers)
        if new_index >= count:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"index {new_index} is out of range for {count} modifier(s)",
                {"index": new_index, "count": count},
            )
        if new_index != previous_index:
            obj.modifiers.move(previous_index, new_index)
            bpy.context.view_layer.update()

    return {
        "object": obj.name,
        "modifier": modifier.name,
        "index": _modifier_index(obj, modifier.name),
        "previous_index": previous_index,
        "show_viewport": modifier.show_viewport,
        "show_render": modifier.show_render,
    }


@handler("modifier.remove")
def handle_remove(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    modifier, _ = _get_modifier(obj, params["name"])
    removed = modifier.name
    obj.modifiers.remove(modifier)
    bpy.context.view_layer.update()
    remaining = [m.name for m in obj.modifiers]
    return {
        "object": obj.name,
        "removed": removed,
        "remaining": len(remaining),
        "modifiers": remaining,
    }


@handler("modifier.apply")
def handle_apply(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    if obj.type != "MESH":
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"modifier.apply requires a MESH object; '{obj.name}' is {obj.type}",
            {"object": obj.name, "type": obj.type},
        )

    modifiers = obj.modifiers
    apply_all = bool(params.get("all", False))
    if not apply_all and not params.get("name"):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "Provide 'name' (apply one modifier) or 'all': true (apply the whole stack)",
            {"object": obj.name},
        )

    if apply_all:
        cutoff = len(modifiers) - 1
        if cutoff < 0:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Object '{obj.name}' has no modifiers to apply",
                {"object": obj.name},
            )
        target = modifiers[cutoff]
    else:
        target, cutoff = _get_modifier(obj, params["name"])
        if not target.show_viewport:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Modifier '{target.name}' is disabled (show_viewport=False); enable it before applying",
                {"object": obj.name, "modifier": target.name},
            )

    up_to = list(modifiers)[: cutoff + 1]
    applied_modifiers = [m for m in up_to if m.show_viewport]
    applied_names = [m.name for m in applied_modifiers]

    later = list(modifiers)[cutoff + 1 :]
    saved_flags = [(m, m.show_viewport) for m in later]
    for m, _flag in saved_flags:
        m.show_viewport = False

    try:
        bpy.context.view_layer.update()
        depsgraph = bpy.context.evaluated_depsgraph_get()
        depsgraph.update()
        evaluated = obj.evaluated_get(depsgraph)
        new_mesh = bpy.data.meshes.new_from_object(
            evaluated,
            preserve_all_data_layers=True,
            depsgraph=depsgraph,
        )
    finally:
        for m, flag in saved_flags:
            m.show_viewport = flag
        bpy.context.view_layer.update()

    old_mesh = obj.data
    old_name = old_mesh.name
    new_mesh.name = f"{old_name}_applied"
    obj.data = new_mesh
    new_mesh.update()

    for modifier in applied_modifiers:
        obj.modifiers.remove(modifier)

    if old_mesh.users == 0:
        bpy.data.meshes.remove(old_mesh)
        new_mesh.name = old_name

    bpy.context.view_layer.update()
    return {
        "object": obj.name,
        "applied": applied_names,
        "remaining": [m.name for m in obj.modifiers],
        "verts": len(new_mesh.vertices),
        "edges": len(new_mesh.edges),
        "polys": len(new_mesh.polygons),
    }
