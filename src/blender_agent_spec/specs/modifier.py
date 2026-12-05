"""Modifier command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

_OBJECT_PROP = {
    "type": "string",
    "minLength": 1,
    "description": "Name of the target object.",
}

_MODIFIER_PROPS = {
    "type": "object",
    "description": (
        "Modifier RNA properties to set, keyed by Blender property identifier "
        "(e.g. {\"levels\": 2} for SUBSURF, {\"width\": 0.02, \"segments\": 3} for BEVEL). "
        "Lists are coerced to vectors; enum values are validated; object references "
        "(e.g. mirror_object, offset_object) accept an object name or null."
    ),
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="modifier.add",
        category="modifier",
        summary="Add a modifier to an object and configure its properties.",
        description=(
            "Adds any Blender modifier type (SUBSURF, DISPLACE, SOLIDIFY, BEVEL, MIRROR, "
            "ARRAY, SIMPLE_DEFORM, SMOOTH, NODES, ...) to an object and sets arbitrary "
            "RNA properties from the props dict. Vector properties accept lists, enum "
            "properties are validated against the live RNA enum, and pointer properties "
            "such as mirror_object accept an object name. For DISPLACE, the optional "
            "texture dict creates a procedural texture (CLOUDS, VORONOI, MARBLE, STUCCI, "
            "WOOD) with noise_scale/noise_depth/noise_basis and assigns it to the "
            "modifier. The modifier is appended to the end of the stack; use modifier.set "
            "with index to reorder it."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": _OBJECT_PROP,
                "type": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Blender modifier type identifier, e.g. SUBSURF, DISPLACE, BEVEL.",
                },
                "name": {
                    "type": "string",
                    "description": "Modifier name. Defaults to a humanized form of the type (e.g. 'Subsurf').",
                },
                "props": _MODIFIER_PROPS,
                "texture": {
                    "type": "object",
                    "description": (
                        "Procedural texture to create and assign (DISPLACE and other "
                        "modifiers with a texture pointer)."
                    ),
                    "properties": {
                        "name": {"type": "string", "description": "Texture name. Defaults to '<modifier>_tex'."},
                        "type": {
                            "type": "string",
                            "enum": ["CLOUDS", "VORONOI", "MARBLE", "STUCCI", "WOOD"],
                            "default": "CLOUDS",
                        },
                        "noise_scale": {"type": "number", "description": "Texture noise scale."},
                        "noise_depth": {"type": "integer", "minimum": 0, "description": "Texture noise depth."},
                        "noise_basis": {
                            "type": "string",
                            "description": "Texture noise basis (e.g. BLENDER_ORIGINAL, IMPROVED_PERLIN).",
                        },
                        "noise_type": {
                            "type": "string",
                            "enum": ["SOFT_NOISE", "HARD_NOISE"],
                            "description": "Texture noise type.",
                        },
                        "intensity": {"type": "number", "description": "Texture intensity."},
                        "contrast": {"type": "number", "description": "Texture contrast."},
                    },
                    "additionalProperties": False,
                },
                "show_viewport": {
                    "type": "boolean",
                    "default": True,
                    "description": "Enable the modifier in the viewport/depsgraph evaluation.",
                },
                "show_render": {
                    "type": "boolean",
                    "default": True,
                    "description": "Enable the modifier when rendering.",
                },
            },
            "required": ["object", "type"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "modifier": {"type": "string"},
                "type": {"type": "string"},
                "index": {"type": "integer"},
                "show_viewport": {"type": "boolean"},
                "show_render": {"type": "boolean"},
                "texture": {"type": ["string", "null"]},
            },
            "required": ["object", "modifier", "type", "index", "show_viewport", "show_render"],
        },
        examples=[
            {
                "params": {"object": "Head", "type": "SUBSURF", "props": {"levels": 2, "render_levels": 2}},
                "note": "Smooth a head mesh with a level-2 subdivision surface",
            },
            {
                "params": {
                    "object": "Terrain",
                    "type": "DISPLACE",
                    "name": "Rocky",
                    "props": {"strength": 0.35, "mid_level": 0.4, "texture_coords": "LOCAL"},
                    "texture": {
                        "type": "CLOUDS",
                        "noise_scale": 0.3,
                        "noise_depth": 2,
                        "noise_basis": "BLENDER_ORIGINAL",
                    },
                },
                "note": "Add procedural rocky displacement with a clouds texture",
            },
            {
                "params": {"object": "Wing", "type": "MIRROR", "props": {"use_axis": "X", "use_clip": True}},
                "note": "Mirror geometry across the X axis",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="modifier.set",
        category="modifier",
        summary="Update, toggle, or reorder an existing modifier.",
        description=(
            "Updates RNA properties of an existing modifier on an object, toggles its "
            "show_viewport/show_render flags, and optionally moves it to a new index in "
            "the stack. Reordering uses the modifier collection move and reports both the "
            "previous and resulting index. Properties are coerced and validated exactly "
            "like modifier.add."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": _OBJECT_PROP,
                "name": {"type": "string", "minLength": 1, "description": "Existing modifier name."},
                "props": _MODIFIER_PROPS,
                "show_viewport": {"type": "boolean", "description": "Enable/disable in viewport evaluation."},
                "show_render": {"type": "boolean", "description": "Enable/disable at render time."},
                "index": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "New index in the modifier stack (0 = first/evaluated first).",
                },
            },
            "required": ["object", "name"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "modifier": {"type": "string"},
                "index": {"type": "integer"},
                "previous_index": {"type": "integer"},
                "show_viewport": {"type": "boolean"},
                "show_render": {"type": "boolean"},
            },
            "required": ["object", "modifier", "index", "previous_index", "show_viewport", "show_render"],
        },
        examples=[
            {
                "params": {"object": "Head", "name": "Subdivision", "props": {"levels": 3}},
                "note": "Raise subdivision levels",
            },
            {
                "params": {"object": "Head", "name": "Bevel", "index": 0, "show_render": False},
                "note": "Move bevel first and exclude it from renders",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="modifier.remove",
        category="modifier",
        summary="Remove a modifier from an object.",
        description=(
            "Removes one named modifier from an object's stack. Returns the removed name "
            "and the remaining modifier names. Unused textures created by modifier.add are "
            "left in bpy.data.textures for explicit reuse or purging."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": _OBJECT_PROP,
                "name": {"type": "string", "minLength": 1, "description": "Modifier name to remove."},
            },
            "required": ["object", "name"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "removed": {"type": "string"},
                "remaining": {"type": "integer"},
                "modifiers": {"type": "array", "items": {"type": "string"}},
            },
            "required": ["object", "removed", "remaining", "modifiers"],
        },
        examples=[
            {"params": {"object": "Head", "name": "Bevel"}, "note": "Remove the bevel modifier"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="modifier.apply",
        category="modifier",
        summary="Bake a modifier (and everything before it) into the mesh, headlessly.",
        description=(
            "Applies modifiers without bpy.ops by evaluating the object through the "
            "depsgraph and replacing obj.data with the evaluated mesh. With name, the "
            "named modifier and every enabled modifier before it are baked and removed, "
            "while later modifiers are temporarily disabled so their effect is not baked "
            "and are restored afterwards. With all=true the whole enabled stack is baked. "
            "Disabled modifiers are left in place because they do not contribute to the "
            "evaluated mesh. Materials and custom data layers are preserved. Only works on "
            "MESH objects."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": _OBJECT_PROP,
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Modifier to apply; every enabled modifier before it is baked too.",
                },
                "all": {
                    "type": "boolean",
                    "default": False,
                    "description": "Apply the entire enabled modifier stack.",
                },
            },
            "required": ["object"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "applied": {"type": "array", "items": {"type": "string"}},
                "remaining": {"type": "array", "items": {"type": "string"}},
                "verts": {"type": "integer"},
                "edges": {"type": "integer"},
                "polys": {"type": "integer"},
            },
            "required": ["object", "applied", "remaining", "verts", "edges", "polys"],
        },
        examples=[
            {"params": {"object": "Head", "name": "Subdivision"}, "note": "Bake subdivision into the mesh"},
            {"params": {"object": "Terrain", "all": True}, "note": "Bake the whole modifier stack"},
        ],
        mutating=True,
    ),
]
