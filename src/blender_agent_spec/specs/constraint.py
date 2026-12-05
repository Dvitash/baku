"""Object constraint command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

_EVALUATED_SCHEMA = {
    "type": "object",
    "description": "Depsgraph-evaluated world transform of the constrained object after the change.",
    "properties": {
        "location": {
            "type": "array",
            "items": {"type": "number"},
            "description": "Evaluated world-space translation [x, y, z].",
        },
        "rotation_euler": {
            "type": "array",
            "items": {"type": "number"},
            "description": "Evaluated world-space rotation as XYZ Euler radians.",
        },
        "matrix_world": {
            "type": "array",
            "items": {"type": "array", "items": {"type": "number"}},
            "description": "Evaluated 4x4 world matrix as nested rows.",
        },
    },
    "required": ["location", "rotation_euler", "matrix_world"],
}

_CONSTRAINT_RESULT_SCHEMA = {
    "type": "object",
    "properties": {
        "object": {"type": "string", "description": "Constrained object name."},
        "name": {"type": "string", "description": "Constraint name after creation or update."},
        "type": {"type": "string", "description": "Constraint type identifier, e.g. TRACK_TO."},
        "target": {
            "type": ["string", "null"],
            "description": "Target object name, or null when the constraint has no target.",
        },
        "subtarget": {
            "type": "string",
            "description": "Target bone / sub-data name (empty when unused).",
        },
        "influence": {"type": "number", "description": "Constraint influence in 0..1."},
        "mute": {"type": "boolean", "description": "Whether the constraint is muted."},
        "index": {"type": "integer", "description": "Position of the constraint in the object's stack."},
        "count": {"type": "integer", "description": "Total number of constraints on the object."},
        "evaluated": _EVALUATED_SCHEMA,
    },
    "required": [
        "object",
        "name",
        "type",
        "target",
        "subtarget",
        "influence",
        "mute",
        "index",
        "count",
        "evaluated",
    ],
}

_COMMON_PROPERTIES = {
    "target": {
        "type": ["string", "null"],
        "description": "Target object name. Pass null or an empty string to clear the target.",
    },
    "subtarget": {
        "type": "string",
        "description": "Target bone or sub-data name (armatures, curves). Empty string clears it.",
    },
    "influence": {
        "type": "number",
        "minimum": 0,
        "maximum": 1,
        "description": "Constraint influence blend factor (0 = off, 1 = full).",
    },
    "mute": {
        "type": "boolean",
        "description": "Temporarily disable the constraint without removing it.",
    },
    "props": {
        "type": "object",
        "description": (
            "Arbitrary constraint RNA properties keyed by name, e.g. "
            "{'track_axis': 'TRACK_NEGATIVE_Z', 'up_axis': 'UP_Y'} for TRACK_TO or "
            "{'use_min_x': true, 'min_x': 1.5} for LIMIT_LOCATION. Object-valued "
            "properties accept an object name or {'object': name}."
        ),
    },
}

_ADD_EXAMPLE = {
    "params": {
        "object": "CameraRig",
        "type": "TRACK_TO",
        "name": "AimAtHero",
        "target": "HeroHead",
        "influence": 1.0,
        "props": {"track_axis": "TRACK_NEGATIVE_Z", "up_axis": "UP_Y"},
    },
    "note": "Aim the rig at the hero's head with a full-strength Track To constraint",
}

SET_EXAMPLE = {
    "params": {
        "object": "CameraRig",
        "name": "AimAtHero",
        "target": "HeroBody",
        "influence": 0.5,
        "mute": False,
    },
    "note": "Retarget the constraint and soften it to 50% influence",
}

REMOVE_EXAMPLE = {
    "params": {"object": "CameraRig", "name": "AimAtHero"},
    "note": "Remove a constraint from the object's stack",
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="constraint.add",
        category="constraint",
        summary="Add an object constraint and optionally point it at a target.",
        description=(
            "Creates any Blender object constraint (TRACK_TO, DAMPED_TRACK, LOCKED_TRACK, "
            "COPY_LOCATION, COPY_ROTATION, COPY_SCALE, COPY_TRANSFORMS, STRETCH_TO, "
            "LIMIT_LOCATION, LIMIT_ROTATION, LIMIT_DISTANCE, CHILD_OF, FLOOR, "
            "SHRINKWRAP, etc.) on an object, resolving target and subtarget names, "
            "setting influence/mute, and applying arbitrary type-specific RNA "
            "properties via props. Returns the constraint metadata plus the "
            "depsgraph-evaluated world transform so the caller can verify the effect "
            "immediately. Invalid constraint types and property names raise "
            "VALIDATION_ERROR with the available choices; missing objects or targets "
            "raise NOT_FOUND. A name collision leaves the stack untouched and raises "
            "INVALID_STATE (use constraint.set to update instead)."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Object that receives the constraint.",
                },
                "type": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "Constraint type identifier such as TRACK_TO, DAMPED_TRACK, "
                        "COPY_LOCATION, COPY_ROTATION, COPY_SCALE, COPY_TRANSFORMS, "
                        "STRETCH_TO, LIMIT_LOCATION, LIMIT_ROTATION, CHILD_OF, "
                        "FOLLOW_PATH, SHRINKWRAP, FLOOR, or PIVOT."
                    ),
                },
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Optional constraint name; defaults to Blender's generated name.",
                },
                **_COMMON_PROPERTIES,
            },
            "required": ["object", "type"],
            "additionalProperties": False,
        },
        result_schema=_CONSTRAINT_RESULT_SCHEMA,
        examples=[_ADD_EXAMPLE],
        mutating=True,
    ),
    CommandSpec(
        name="constraint.set",
        category="constraint",
        summary="Update an existing constraint's target, influence, mute, or properties.",
        description=(
            "Updates a named constraint already on an object. target resolves an "
            "object name and can be null/empty to clear the target; subtarget sets "
            "the target bone; influence and mute control blending; props applies "
            "arbitrary constraint RNA properties (enums, numbers, booleans, object "
            "references). Only the supplied keys change. Returns the updated "
            "constraint metadata plus the depsgraph-evaluated world transform of the "
            "constrained object. Missing objects, targets, or constraint names raise "
            "NOT_FOUND; unknown or invalid properties raise VALIDATION_ERROR."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Object that owns the constraint.",
                },
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Name of the existing constraint to update.",
                },
                **_COMMON_PROPERTIES,
            },
            "required": ["object", "name"],
            "additionalProperties": False,
        },
        result_schema=_CONSTRAINT_RESULT_SCHEMA,
        examples=[SET_EXAMPLE],
        mutating=True,
    ),
    CommandSpec(
        name="constraint.remove",
        category="constraint",
        summary="Remove a named constraint from an object's constraint stack.",
        description=(
            "Removes a constraint by name from an object. The remaining constraints "
            "keep their order. Returns the object name, the removed constraint name, "
            "removed=true, and how many constraints remain. A missing object or "
            "constraint name raises NOT_FOUND."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Object that owns the constraint.",
                },
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Name of the constraint to remove.",
                },
            },
            "required": ["object", "name"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "name": {"type": "string"},
                "removed": {"type": "boolean"},
                "remaining": {"type": "integer"},
            },
            "required": ["object", "name", "removed", "remaining"],
        },
        examples=[REMOVE_EXAMPLE],
        mutating=True,
    ),
]
