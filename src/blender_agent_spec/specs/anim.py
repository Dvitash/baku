"""Animation command specifications: keyframes, F-curve modifiers, pose evaluation (MIT)."""

from __future__ import annotations

from typing import Any

from ..schema import CommandSpec

INTERPOLATIONS = [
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
]

EASINGS = ["AUTO", "EASE_IN", "EASE_OUT", "EASE_IN_OUT"]

KEY_ITEM: dict[str, Any] = {
    "type": "array",
    "minItems": 2,
    "maxItems": 4,
    "description": (
        "Keyframe tuple [frame, value, interpolation?, easing?]. 'value' may be a "
        "number for a scalar path/component or a list (e.g. 3 floats) for vector "
        "paths such as location, rotation_euler and scale."
    ),
}

_BATCH_KEYS: dict[str, Any] = {
    "anyOf": [
        {"type": "array", "minItems": 1, "items": KEY_ITEM},
        {
            "type": "object",
            "properties": {
                "keys": {"type": "array", "minItems": 1, "items": KEY_ITEM},
                "index": {"type": "integer"},
                "interpolation": {"type": "string", "enum": INTERPOLATIONS},
            },
            "required": ["keys"],
            "additionalProperties": False,
        },
    ]
}

_COMMON_KEYFRAME_PROPS: dict[str, Any] = {
    "interpolation": {
        "type": "string",
        "enum": INTERPOLATIONS,
        "description": "Default interpolation for keys that do not specify one (BEZIER).",
    },
    "stepped_on_2s": {
        "type": "boolean",
        "description": (
            "Attach a STEPPED F-curve modifier holding each pose for two frames "
            "(frame_step=2, frame_offset=1)."
        ),
    },
    "frame_step": {
        "type": "number",
        "minimum": 1,
        "description": "Explicit STEPPED modifier frame step; implies stepping even without stepped_on_2s.",
    },
    "frame_offset": {
        "type": "number",
        "description": "STEPPED modifier frame offset (default 1).",
    },
}

_KEYFRAME_VARIANTS: list[dict[str, Any]] = [
    {
        "type": "object",
        "properties": {
            "object": {"type": "string", "minLength": 1, "description": "Target object name."},
            "data_path": {
                "type": "string",
                "minLength": 1,
                "description": (
                    "Animatable RNA path relative to the object, e.g. 'location', "
                    "'rotation_euler', 'scale', or a custom property path like '[\"jaw_open\"]'."
                ),
            },
            "index": {
                "type": "integer",
                "description": "Array component index for scalar keys on vector paths (-1 = scalar/auto).",
            },
            "keys": {"type": "array", "minItems": 1, "items": KEY_ITEM},
            **_COMMON_KEYFRAME_PROPS,
        },
        "required": ["object", "data_path", "keys"],
        "additionalProperties": False,
    },
    {
        "type": "object",
        "properties": {
            "batch": {
                "type": "object",
                "description": (
                    "Declarative multi-object keyframing: {object_name: {data_path: keys}}. "
                    "Each data path may map to a key list or to {keys, index, interpolation}."
                ),
                "additionalProperties": {
                    "type": "object",
                    "additionalProperties": _BATCH_KEYS,
                },
            },
            **_COMMON_KEYFRAME_PROPS,
        },
        "required": ["batch"],
        "additionalProperties": False,
    },
]

_FMODIFIER_PROP_SCHEMA: dict[str, Any] = {
    "type": "object",
    "description": (
        "F-curve modifier properties to set by RNA name, e.g. "
        "{'frame_step': 2, 'frame_offset': 1} for STEPPED or "
        "{'strength': 0.4, 'scale': 12.0, 'phase': 3.0} for NOISE."
    ),
    "additionalProperties": True,
}

_FORMAT_HINT = (
    "[frame, value, interpolation?, easing?] where interpolation is one of "
    f"{', '.join(INTERPOLATIONS)} and easing is one of {', '.join(EASINGS)}."
)

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="anim.keyframe",
        category="animation",
        summary="Insert keyframes on objects, including Blender 5.x layered actions and stepped-on-2s timing.",
        description=(
            "Inserts keyframes for a single object/path or declaratively for many objects. "
            "Supports vector paths (location, rotation_euler, scale) with either a scalar "
            "value plus 'index' or a full 2/3/4-element value list, scalar RNA paths, and "
            "custom-property paths such as '[\"jaw_open\"]'. "
            "Writes through Blender 5.x layered actions/channelbags via the shared compat "
            "helpers. Per-key interpolation and easing may be supplied; a default "
            "interpolation applies otherwise. Set stepped_on_2s=True (or frame_step=N) to "
            "attach a STEPPED F-curve modifier so poses hold every N frames (default 2, "
            "offset 1) for classic on-twos animation. "
            f"Key format: {_FORMAT_HINT} Frame and value are required. Values may also be "
            "given as {frame, value, interpolation, easing} objects. Objects must be linked "
            "into the current scene. The scene's current frame is re-evaluated after "
            "insertion so no stale property values are left behind."
        ),
        params_schema={"anyOf": _KEYFRAME_VARIANTS},
        result_schema={
            "type": "object",
            "properties": {
                "keys_inserted": {"type": "integer", "description": "Total keyframes written (vector components counted individually)."},
                "objects": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "keys_inserted": {"type": "integer"},
                            "layered_action": {"type": "boolean"},
                            "fcurves": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "data_path": {"type": "string"},
                                        "index": {"type": "integer"},
                                        "keyframe_count": {"type": "integer"},
                                        "modifiers": {
                                            "type": "array",
                                            "items": {
                                                "type": "object",
                                                "properties": {
                                                    "name": {"type": "string"},
                                                    "type": {"type": "string"},
                                                    "mute": {"type": "boolean"},
                                                    "influence": {"type": "number"},
                                                    "props": {"type": "object"},
                                                },
                                                "required": ["name", "type"],
                                            },
                                        },
                                    },
                                    "required": ["data_path", "index", "keyframe_count"],
                                },
                            },
                        },
                        "required": ["name", "fcurves"],
                    },
                },
                "frame_range": {
                    "type": ["array", "null"],
                    "items": {"type": "number"},
                    "description": "Inclusive [first, last] keyed frame, or null when nothing was keyed.",
                },
                "stepped": {"type": "boolean"},
                "stepped_frame_step": {"type": ["number", "null"]},
                "previous_frame": {"type": "number"},
            },
            "required": ["keys_inserted", "objects", "frame_range", "stepped"],
        },
        examples=[
            {
                "params": {
                    "object": "HeroHead",
                    "data_path": "rotation_euler",
                    "index": 0,
                    "keys": [[1, 0.0], [12, 0.35, "BEZIER"], [24, 0.0]],
                    "stepped_on_2s": True,
                },
                "note": "Nod the head on twos across 24 frames",
            },
            {
                "params": {
                    "object": "HeroHead",
                    "data_path": "[\"jaw_open\"]",
                    "keys": [[1, 0.0, "LINEAR"], [9, 0.8], [17, 0.1]],
                },
                "note": "Animate a custom-property control",
            },
            {
                "params": {
                    "batch": {
                        "HeroHead": {
                            "location": [[1, [0, 0, 0]], [24, [0, 0, 0.5]]],
                            "rotation_euler": [[1, [0, 0, 0]], [24, [0, 0, 0.5]]],
                            "[\"jaw_open\"]": [[1, 0.0], [24, 1.0]],
                        },
                        "Camera": {"location": [[1, [0, -5, 1.5]], [24, [0, -4, 1.5]]]},
                    },
                    "interpolation": "LINEAR",
                },
                "note": "Batch-key several objects in one call",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="anim.fmodifier",
        category="animation",
        summary="Add, list, or clear F-curve modifiers on an object's animated channels.",
        description=(
            "Manages F-curve modifiers (STEPPED, NOISE, CYCLES, LIMITS, GENERATOR) on the "
            "fcurves of one object's active action, filtered by optional data_path and "
            "array index. action='add' creates a modifier of 'type' (or updates the "
            "modifier named 'name') on every matching fcurve and applies 'props' by RNA "
            "property name. action='list' reports matching fcurves and their modifiers, "
            "with the resolved modifier properties. action='clear' removes modifiers "
            "matching the optional name/type, or every modifier on matching fcurves when "
            "neither is supplied. Requires the object to already have keyframes; add "
            "raises NOT_FOUND when no fcurve matches."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string", "minLength": 1},
                "action": {"type": "string", "enum": ["add", "list", "clear"]},
                "type": {
                    "type": "string",
                    "enum": ["STEPPED", "NOISE", "CYCLES", "LIMITS", "GENERATOR"],
                    "description": "Modifier type; required for action='add'.",
                },
                "data_path": {"type": "string", "description": "Only affect fcurves with this exact data path."},
                "index": {"type": "integer", "description": "Only affect this array index (-1 or omitted = all)."},
                "name": {"type": "string", "description": "Modifier name to target (add/list/clear)."},
                "props": _FMODIFIER_PROP_SCHEMA,
            },
            "required": ["object"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "action": {"type": "string"},
                "count": {"type": "integer", "description": "Matching fcurves (add/list) or modifiers removed (clear)."},
                "removed": {"type": "integer"},
                "fcurves": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "data_path": {"type": "string"},
                            "index": {"type": "integer"},
                            "keyframe_count": {"type": "integer"},
                            "modifiers": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "name": {"type": "string"},
                                        "type": {"type": "string"},
                                        "mute": {"type": "boolean"},
                                        "influence": {"type": "number"},
                                        "props": {"type": "object"},
                                    },
                                    "required": ["name", "type"],
                                },
                            },
                        },
                        "required": ["data_path", "index", "keyframe_count", "modifiers"],
                    },
                },
            },
            "required": ["object", "action", "count", "fcurves"],
        },
        examples=[
            {
                "params": {
                    "object": "HeroHead",
                    "action": "add",
                    "type": "STEPPED",
                    "props": {"frame_step": 2, "frame_offset": 1},
                },
                "note": "Force every channel onto twos",
            },
            {
                "params": {
                    "object": "HeroHead",
                    "action": "add",
                    "type": "NOISE",
                    "data_path": "location",
                    "index": 2,
                    "props": {"strength": 0.15, "scale": 8.0},
                },
                "note": "Add subtle vertical noise to the Z-location fcurve",
            },
            {"params": {"object": "HeroHead", "action": "list"}, "note": "List all F-curve modifiers"},
            {"params": {"object": "HeroHead", "action": "clear", "type": "NOISE"}, "note": "Remove every NOISE modifier"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="anim.pose_eval",
        category="animation",
        summary="Evaluate the scene at a frame and return each object's world pose, bounds, and custom properties.",
        description=(
            "Temporarily sets the scene frame, evaluates the dependency graph, and returns "
            "the evaluated world location, world rotation (Euler), world scale, local "
            "transform, world-space bounding box, and custom properties for the requested "
            "objects (or every object in the scene when 'objects' is omitted). The previous "
            "frame is restored unless keep_frame=True, so this is safe for inspecting "
            "animation without disturbing the session. Use it to verify stepped timing, "
            "driver/constraint effects, or procedural deformation at any frame."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "frame": {"type": "number", "description": "Frame to evaluate (subframes allowed)."},
                "objects": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                    "description": "Object names to evaluate; omit for every object in the scene.",
                },
                "keep_frame": {
                    "type": "boolean",
                    "description": "Leave the scene on 'frame' instead of restoring the previous frame.",
                },
            },
            "required": ["frame"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "frame": {"type": "number"},
                "previous_frame": {"type": "number"},
                "restored_frame": {"type": ["number", "null"]},
                "keep_frame": {"type": "boolean"},
                "count": {"type": "integer"},
                "objects": {
                    "type": "object",
                    "additionalProperties": {
                        "type": "object",
                        "properties": {
                            "type": {"type": "string"},
                            "location": {"type": "array", "items": {"type": "number"}, "description": "World-space translation."},
                            "rotation_euler": {"type": "array", "items": {"type": "number"}, "description": "World-space rotation as Euler XYZ."},
                            "scale": {"type": "array", "items": {"type": "number"}, "description": "World-space scale."},
                            "local_location": {"type": "array", "items": {"type": "number"}},
                            "local_rotation_euler": {"type": "array", "items": {"type": "number"}},
                            "local_scale": {"type": "array", "items": {"type": "number"}},
                            "matrix_world": {"type": "array", "items": {"type": "array"}},
                            "world_bbox": {
                                "type": ["object", "null"],
                                "properties": {
                                    "min": {"type": "array", "items": {"type": "number"}},
                                    "max": {"type": "array", "items": {"type": "number"}},
                                    "center": {"type": "array", "items": {"type": "number"}},
                                    "dimensions": {"type": "array", "items": {"type": "number"}},
                                },
                            },
                            "custom_props": {"type": "object"},
                        },
                        "required": ["type", "location", "rotation_euler", "scale", "custom_props"],
                    },
                },
            },
            "required": ["frame", "previous_frame", "count", "objects"],
        },
        examples=[
            {"params": {"frame": 12}, "note": "Evaluate every object at frame 12 and restore the frame"},
            {
                "params": {"frame": 7, "objects": ["HeroHead"], "keep_frame": True},
                "note": "Inspect one object and stay on frame 7",
            },
        ],
        mutating=False,
    ),
]
