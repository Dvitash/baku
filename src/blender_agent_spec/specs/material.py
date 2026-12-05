"""Material and shader-shorthand command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

_COLOR_SCHEMA = {
    "anyOf": [
        {
            "type": "array",
            "items": {"type": "number"},
            "minItems": 3,
            "maxItems": 4,
        },
        {
            "type": "string",
            "pattern": r"^#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$",
        },
    ]
}

_PRINCIPLED_RESULT_SCHEMA = {
    "type": "object",
    "properties": {
        "base_color": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4},
        "metallic": {"type": "number"},
        "roughness": {"type": "number"},
        "ior": {"type": "number"},
        "alpha": {"type": "number"},
        "subsurface_weight": {"type": "number"},
        "subsurface_scale": {"type": "number"},
        "coat_weight": {"type": "number"},
        "emission_color": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4},
        "emission_strength": {"type": "number"},
    },
    "required": [
        "base_color",
        "metallic",
        "roughness",
        "ior",
        "alpha",
        "subsurface_weight",
        "subsurface_scale",
        "coat_weight",
        "emission_color",
        "emission_strength",
    ],
}

_BUMP_RESULT_SCHEMA = {
    "type": "object",
    "properties": {
        "enabled": {"type": "boolean"},
        "strength": {"type": ["number", "null"]},
        "source": {"type": ["string", "null"], "enum": ["noise", "voronoi", None]},
        "scale": {"type": ["number", "null"]},
        "detail": {"type": ["number", "null"]},
    },
    "required": ["enabled", "strength", "source", "scale", "detail"],
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="material.create",
        category="material",
        summary="Create or update an idempotent Principled BSDF material from shader shorthand.",
        description=(
            "Creates a material (or updates an existing one with the same name) and drives a "
            "Principled BSDF node directly through the node tree. Only explicitly supplied "
            "parameters are changed on an existing material, so repeated calls are idempotent. "
            "Procedural bump shorthand builds a Noise Texture -> Bump (or Voronoi Texture -> "
            "Bump) chain into the Principled Normal input; supplying noise_scale, noise_detail "
            "or voronoi_scale enables it with a default strength of 0.2. clay_preset=True "
            "applies matte warm-clay defaults (base_color, roughness 0.65, light subsurface, "
            "noise bump) which explicit parameters override. Numeric colors are linear "
            "scene-referred RGBA triples/quads; hex strings are sRGB and converted to linear. "
            "When alpha < 1 the material switches to blended transparency. Optional assign_to "
            "names assign the material to slot 0 of those objects."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Material datablock name."},
                "base_color": {
                    **_COLOR_SCHEMA,
                    "description": "Base color as linear [r, g, b] / [r, g, b, a] or an sRGB hex string.",
                },
                "roughness": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                "metallic": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                "ior": {"type": "number", "minimum": 0.0, "maximum": 5.0},
                "alpha": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                "subsurface_weight": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                "subsurface_scale": {"type": "number", "minimum": 0.0, "description": "Subsurface radius scale in meters."},
                "coat_weight": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                "emission_color": {
                    **_COLOR_SCHEMA,
                    "description": "Emission color as linear RGBA or an sRGB hex string.",
                },
                "emission_strength": {"type": "number", "minimum": 0.0},
                "bump_strength": {
                    "type": "number",
                    "minimum": 0.0,
                    "maximum": 10.0,
                    "description": "Procedural bump strength; 0 removes the bump chain, omitted preserves it.",
                },
                "noise_scale": {"type": "number", "exclusiveMinimum": 0.0, "description": "Noise texture scale (implies noise bump)."},
                "noise_detail": {"type": "number", "minimum": 0.0, "maximum": 16.0, "description": "Noise texture detail (implies noise bump)."},
                "voronoi_scale": {
                    "type": "number",
                    "exclusiveMinimum": 0.0,
                    "description": "Voronoi cellular bump scale (takes precedence over noise bump).",
                },
                "clay_preset": {"type": "boolean", "description": "Apply matte procedural clay defaults."},
                "assign_to": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                    "description": "Object names that should use this material in slot 0.",
                },
            },
            "required": ["name"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "created": {"type": "boolean"},
                "clay_preset": {"type": "boolean"},
                "node_count": {"type": "integer"},
                "assigned_to": {"type": "array", "items": {"type": "string"}},
                "principled": _PRINCIPLED_RESULT_SCHEMA,
                "bump": _BUMP_RESULT_SCHEMA,
            },
            "required": ["name", "created", "clay_preset", "node_count", "assigned_to", "principled", "bump"],
        },
        examples=[
            {
                "params": {
                    "name": "BrushedCopper",
                    "base_color": [0.95, 0.55, 0.35],
                    "metallic": 1.0,
                    "roughness": 0.28,
                },
                "note": "Metallic material from shorthand",
            },
            {
                "params": {"name": "Clay", "clay_preset": True},
                "note": "Warm matte clay with a procedural noise bump",
            },
            {
                "params": {
                    "name": "Coral",
                    "base_color": "#ff6600",
                    "roughness": 0.55,
                    "bump_strength": 0.35,
                    "noise_scale": 14.0,
                    "noise_detail": 4.0,
                    "assign_to": ["Suzanne"],
                },
                "note": "Hex sRGB color, procedural bump, assigned on creation",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="material.assign",
        category="material",
        summary="Assign a material to an object slot, optionally only on specific faces.",
        description=(
            "Assigns an existing material datablock to an object's material slot. Slots are "
            "created/appended as needed when slot_index is beyond the current slots. When "
            "face_indices is supplied the object must be a mesh and each polygon's "
            "material_index is set to slot_index, giving per-face material control. All "
            "indices are validated before anything is mutated."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "material": {"type": "string", "minLength": 1},
                "object": {"type": "string", "minLength": 1},
                "slot_index": {"type": "integer", "minimum": 0, "maximum": 127},
                "face_indices": {
                    "type": "array",
                    "items": {"type": "integer", "minimum": 0},
                    "minItems": 1,
                    "description": "Mesh polygon indices that should use slot_index.",
                },
            },
            "required": ["material", "object"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "material": {"type": "string"},
                "slot_index": {"type": "integer"},
                "slots": {"type": "integer"},
                "materials": {"type": "array", "items": {"type": ["string", "null"]}},
                "assigned_faces": {"type": "integer"},
                "face_indices": {"type": "array", "items": {"type": "integer"}},
            },
            "required": ["object", "material", "slot_index", "slots", "materials", "assigned_faces"],
        },
        examples=[
            {"params": {"material": "Clay", "object": "Suzanne"}, "note": "Assign to slot 0"},
            {
                "params": {"material": "Eyes", "object": "Suzanne", "slot_index": 1, "face_indices": [12, 13]},
                "note": "Assign slot 1 to two faces",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="material.list",
        category="material",
        summary="List materials with user counts, node counts, and assigned objects.",
        description=(
            "Returns every material datablock in the current file with its real user count, "
            "node count (0 when the material has no node tree), and the objects/slots that "
            "reference it. Materials are sorted by name for stable diffs."
        ),
        params_schema={
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "count": {"type": "integer"},
                "materials": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "users": {"type": "integer"},
                            "node_count": {"type": "integer"},
                            "assigned_objects": {"type": "array", "items": {"type": "string"}},
                            "assigned_slots": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "object": {"type": "string"},
                                        "slot": {"type": "integer"},
                                    },
                                    "required": ["object", "slot"],
                                },
                            },
                        },
                        "required": ["name", "users", "node_count", "assigned_objects", "assigned_slots"],
                    },
                },
            },
            "required": ["count", "materials"],
        },
        examples=[{"params": {}, "note": "List all materials in the file"}],
        mutating=False,
    ),
]
