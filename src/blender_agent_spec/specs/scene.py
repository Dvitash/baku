"""Scene inspection and validation command specifications (MIT)."""

from __future__ import annotations

from typing import Any

from ..schema import CommandSpec

_VEC3 = {
    "type": "array",
    "items": {"type": "number"},
    "minItems": 3,
    "maxItems": 3,
}

_MATERIAL_SLOTS = {
    "type": "array",
    "description": "Material name per slot (null for empty slots).",
    "items": {"type": ["string", "null"]},
}

_WORLD_BBOX: dict[str, Any] = {
    "type": "object",
    "description": "Evaluated world-space axis-aligned bounding box.",
    "properties": {
        "min": _VEC3,
        "max": _VEC3,
        "center": _VEC3,
        "dimensions": _VEC3,
        "corners": {
            "type": "array",
            "description": "The eight world-space bounding-box corners.",
            "items": _VEC3,
            "minItems": 8,
            "maxItems": 8,
        },
    },
    "required": ["min", "max", "center", "dimensions", "corners"],
}

_OBJECT_SUMMARY: dict[str, Any] = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "type": {"type": "string", "description": "Blender object type (MESH, LIGHT, CAMERA, EMPTY, ...)."},
        "location": _VEC3,
        "rotation_euler": _VEC3,
        "scale": _VEC3,
        "parent": {"type": ["string", "null"]},
        "hide_render": {"type": "boolean"},
        "modifiers": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "type": {"type": "string"},
                },
                "required": ["name", "type"],
            },
        },
        "constraints": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "type": {"type": "string"},
                },
                "required": ["name", "type"],
            },
        },
        "materials": _MATERIAL_SLOTS,
        "custom_props": {
            "type": "object",
            "description": "Custom ID properties as raw JSON-serializable values.",
            "additionalProperties": True,
        },
        "world_bbox": {
            "anyOf": [_WORLD_BBOX, {"type": "null"}],
            "description": "Present only when include_bounds is true.",
        },
    },
    "required": [
        "name",
        "type",
        "location",
        "rotation_euler",
        "scale",
        "parent",
        "hide_render",
        "modifiers",
        "constraints",
        "materials",
        "custom_props",
    ],
}

_CUSTOM_PROP_DETAIL = {
    "type": "object",
    "properties": {
        "value": {"description": "Current JSON-serializable value."},
        "min": {"type": ["number", "null"]},
        "max": {"type": ["number", "null"]},
        "soft_min": {"type": ["number", "null"]},
        "soft_max": {"type": ["number", "null"]},
        "default": {"description": "UI default value when one is registered."},
        "subtype": {"type": ["string", "null"]},
        "description": {"type": ["string", "null"]},
        "step": {"type": ["number", "null"]},
        "precision": {"type": ["integer", "null"]},
    },
    "required": ["value"],
}

_DRIVER_VARIABLE = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "type": {"type": "string", "description": "SINGLE_PROP, TRANSFORMS, LOC_DIFF, ROTATION_DIFF, CONTEXT_PROP."},
        "targets": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "id_type": {"type": ["string", "null"]},
                    "id": {"type": ["string", "null"]},
                    "data_path": {"type": ["string", "null"]},
                },
            },
        },
    },
    "required": ["name", "type", "targets"],
}

_DRIVER_SUMMARY = {
    "type": "object",
    "properties": {
        "source": {"type": "string", "description": "object, data, or shape_keys."},
        "data_path": {"type": "string"},
        "index": {"type": "integer"},
        "expression": {"type": "string"},
        "is_simple_expression": {"type": "boolean"},
        "is_valid": {"type": "boolean"},
        "variables": {"type": "array", "items": _DRIVER_VARIABLE},
    },
    "required": [
        "source",
        "data_path",
        "index",
        "expression",
        "is_simple_expression",
        "is_valid",
        "variables",
    ],
}

_FCURVE_SUMMARY = {
    "type": "object",
    "properties": {
        "data_path": {"type": "string"},
        "index": {"type": "integer"},
        "keyframe_count": {"type": "integer"},
        "modifiers": {
            "type": "array",
            "description": "F-curve modifiers such as STEPPED, NOISE, CYCLES or LIMITS.",
            "items": {
                "type": "object",
                "properties": {
                    "type": {"type": "string"},
                    "mute": {"type": "boolean"},
                    "frame_step": {"type": "number"},
                    "frame_offset": {"type": "number"},
                    "strength": {"type": "number"},
                    "scale": {"type": "number"},
                    "phase": {"type": "number"},
                },
                "required": ["type"],
            },
        },
    },
    "required": ["data_path", "index", "keyframe_count", "modifiers"],
}

_ISSUE = {
    "type": "object",
    "properties": {
        "severity": {"type": "string", "enum": ["error", "warning"]},
        "code": {
            "type": "string",
            "description": (
                "Machine-readable check code: missing_camera, non_simple_driver, "
                "invalid_driver, zero_energy_light, empty_mesh, missing_image, "
                "invalid_resolution, invalid_samples, zero_scale."
            ),
        },
        "object": {
            "type": ["string", "null"],
            "description": "Offending object or datablock name, null for scene-level issues.",
        },
        "message": {"type": "string"},
    },
    "required": ["severity", "code", "object", "message"],
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="scene.inspect",
        category="scene",
        summary="Return a compact, agent-friendly overview of the current scene.",
        description=(
            "Reads the scene directly from bpy.data without changing it. Returns render "
            "settings, active camera/world, collections, materials, and one summary row "
            "per object (transform, parent, visibility, modifiers, constraints, material "
            "slots and custom properties). Optional filters narrow the object list by type, "
            "name prefix and count. Pass include_bounds=true to add depsgraph-evaluated "
            "world-space bounding boxes for every returned object."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "type_filter": {
                    "anyOf": [
                        {"type": "string"},
                        {
                            "type": "array",
                            "items": {"type": "string"},
                            "minItems": 1,
                        },
                    ],
                    "description": (
                        "Only include objects of these Blender types (MESH, LIGHT, CAMERA, "
                        "EMPTY, CURVE, ...). Case-insensitive; accepts one type or a list."
                    ),
                },
                "name_prefix": {
                    "type": "string",
                    "description": "Only include objects whose name starts with this prefix.",
                },
                "limit": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Maximum number of objects to return after filtering.",
                },
                "include_bounds": {
                    "type": "boolean",
                    "description": (
                        "Evaluate the depsgraph and include world_bbox (min/max/center/"
                        "dimensions plus eight corners) for each object."
                    ),
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "scene_name": {"type": "string"},
                "frame_current": {"type": "integer"},
                "frame_start": {"type": "integer"},
                "frame_end": {"type": "integer"},
                "fps": {"type": "integer"},
                "engine": {"type": "string"},
                "resolution": {
                    "type": "array",
                    "description": "[width, height, percentage].",
                    "items": {"type": "integer"},
                    "minItems": 3,
                    "maxItems": 3,
                },
                "samples": {"type": "integer", "description": "Render samples for the active engine."},
                "camera": {"type": ["string", "null"], "description": "Active camera object name."},
                "world": {"type": ["string", "null"], "description": "Active world datablock name."},
                "collections": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "parent": {"type": ["string", "null"]},
                            "objects": {"type": "array", "items": {"type": "string"}},
                        },
                        "required": ["name", "parent", "objects"],
                    },
                },
                "materials": {"type": "array", "items": {"type": "string"}},
                "objects": {"type": "array", "items": _OBJECT_SUMMARY},
                "objects_total": {
                    "type": "integer",
                    "description": "Number of objects in the scene before filters.",
                },
            },
            "required": [
                "scene_name",
                "frame_current",
                "frame_start",
                "frame_end",
                "fps",
                "engine",
                "resolution",
                "samples",
                "camera",
                "world",
                "collections",
                "materials",
                "objects",
            ],
        },
        examples=[
            {"params": {}, "note": "Overview of the whole scene"},
            {
                "params": {"type_filter": ["MESH"], "name_prefix": "Hero", "limit": 20},
                "note": "Only the first 20 hero meshes",
            },
            {
                "params": {"include_bounds": True},
                "note": "Include evaluated world bounding boxes for layout checks",
            },
        ],
        mutating=False,
    ),
    CommandSpec(
        name="scene.object_inspect",
        category="scene",
        summary="Deep-inspect one object: transform, bounds, mesh stats, drivers and animation.",
        description=(
            "Returns the object's raw local transform, evaluated world matrix, depsgraph "
            "world-space bounding box, mesh statistics, custom properties with their UI "
            "metadata (min/max/description), modifiers, constraints, material slots, "
            "drivers and fcurves. Pass frame to evaluate the object at another frame; the "
            "scene's current frame is restored before returning."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Object name."},
                "frame": {
                    "type": "integer",
                    "description": "Evaluate at this frame, then restore the scene frame.",
                },
            },
            "required": ["name"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "type": {"type": "string"},
                "frame": {"type": "integer", "description": "Frame the values were evaluated at."},
                "parent": {"type": ["string", "null"]},
                "hide_render": {"type": "boolean"},
                "hide_viewport": {"type": "boolean"},
                "transform": {
                    "type": "object",
                    "properties": {
                        "location": _VEC3,
                        "rotation_euler": _VEC3,
                        "rotation_degrees": _VEC3,
                        "rotation_mode": {"type": "string"},
                        "scale": _VEC3,
                    },
                    "required": [
                        "location",
                        "rotation_euler",
                        "rotation_degrees",
                        "rotation_mode",
                        "scale",
                    ],
                },
                "world_matrix": {
                    "type": "array",
                    "description": "4x4 evaluated world matrix, row-major.",
                    "items": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4},
                    "minItems": 4,
                    "maxItems": 4,
                },
                "world_bbox": _WORLD_BBOX,
                "mesh": {
                    "anyOf": [
                        {
                            "type": "object",
                            "properties": {
                                "verts": {"type": "integer"},
                                "edges": {"type": "integer"},
                                "polys": {"type": "integer"},
                                "has_uv": {"type": "boolean"},
                            },
                            "required": ["verts", "edges", "polys", "has_uv"],
                        },
                        {"type": "null"},
                    ],
                    "description": "Mesh statistics, or null for non-mesh objects.",
                },
                "custom_props": {
                    "type": "object",
                    "description": "Custom properties with UI metadata, keyed by property name.",
                    "additionalProperties": _CUSTOM_PROP_DETAIL,
                },
                "modifiers": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "type": {"type": "string"},
                            "show_viewport": {"type": "boolean"},
                            "show_render": {"type": "boolean"},
                        },
                        "required": ["name", "type", "show_viewport", "show_render"],
                    },
                },
                "constraints": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "type": {"type": "string"},
                            "target": {"type": ["string", "null"]},
                            "subtarget": {"type": ["string", "null"]},
                            "influence": {"type": "number"},
                            "mute": {"type": "boolean"},
                        },
                        "required": ["name", "type", "target", "influence", "mute"],
                    },
                },
                "materials": _MATERIAL_SLOTS,
                "drivers": {"type": "array", "items": _DRIVER_SUMMARY},
                "fcurves": {"type": "array", "items": _FCURVE_SUMMARY},
            },
            "required": [
                "name",
                "type",
                "frame",
                "parent",
                "transform",
                "world_matrix",
                "world_bbox",
                "mesh",
                "custom_props",
                "modifiers",
                "constraints",
                "materials",
                "drivers",
                "fcurves",
            ],
        },
        examples=[
            {"params": {"name": "HeroHead"}, "note": "Inspect an object in the current frame"},
            {
                "params": {"name": "HeroHead", "frame": 48},
                "note": "Inspect evaluated geometry at frame 48 without moving the scene",
            },
        ],
        mutating=False,
    ),
    CommandSpec(
        name="scene.validate",
        category="scene",
        summary="Check scene health and report structured errors and warnings.",
        description=(
            "Runs deterministic, non-destructive health checks: missing active camera, "
            "non-simple and invalid drivers, zero-energy lights, empty meshes, missing "
            "image files, invalid render resolution/samples, and zero-scale objects. "
            "ok is true when there are no errors; warnings do not fail validation. "
            "Every issue carries severity, code, object and a human-readable message."
        ),
        params_schema={
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "ok": {"type": "boolean"},
                "error_count": {"type": "integer"},
                "warning_count": {"type": "integer"},
                "issues": {"type": "array", "items": _ISSUE},
            },
            "required": ["ok", "error_count", "warning_count", "issues"],
        },
        examples=[
            {"params": {}, "note": "Validate the current scene before rendering"},
        ],
        mutating=False,
    ),
]
