"""Rigging command specifications: controls, guarded drivers, undrive (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

#: Property subtypes accepted by IDPropertyUIManager.update(subtype=...) in Blender 5.x.
PROPERTY_SUBTYPES = [
    "NONE",
    "FILE_PATH",
    "DIR_PATH",
    "FILE_NAME",
    "BYTE_STRING",
    "PASSWORD",
    "PIXEL",
    "PIXEL_DIAMETER",
    "UNSIGNED",
    "PERCENTAGE",
    "FACTOR",
    "MASS",
    "ANGLE",
    "TIME",
    "TIME_ABSOLUTE",
    "DISTANCE",
    "DISTANCE_DIAMETER",
    "DISTANCE_CAMERA",
    "POWER",
    "TEMPERATURE",
    "WAVELENGTH",
    "COLOR_TEMPERATURE",
    "FREQUENCY",
    "COLOR",
    "TRANSLATION",
    "DIRECTION",
    "VELOCITY",
    "ACCELERATION",
    "MATRIX",
    "EULER",
    "QUATERNION",
    "AXISANGLE",
    "XYZ",
    "XYZ_LENGTH",
    "COLOR_GAMMA",
    "COORDINATES",
    "LAYER",
    "LAYER_MEMBER",
]

_DRIVER_VARIABLE_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {
            "type": "string",
            "minLength": 1,
            "maxLength": 64,
            "description": "Driver variable name referenced by the expression (e.g. 'jaw_open').",
        },
        "type": {
            "type": "string",
            "enum": ["SINGLE_PROP", "TRANSFORMS", "LOC_DIFF", "ROTATION_DIFF"],
            "description": "Driver variable type. Defaults to SINGLE_PROP.",
        },
        "target": {
            "type": "string",
            "minLength": 1,
            "description": "Name of the target object (first target for LOC_DIFF / ROTATION_DIFF).",
        },
        "target2": {
            "type": "string",
            "minLength": 1,
            "description": "Second object for LOC_DIFF / ROTATION_DIFF variables.",
        },
        "data_path": {
            "type": "string",
            "minLength": 1,
            "description": (
                "SINGLE_PROP data path on the target object, e.g. '[\"jaw_open\"]', "
                "'rotation_euler' or 'location'."
            ),
        },
        "bone_target": {
            "type": "string",
            "description": "Optional bone name for the first target (armature objects only).",
        },
        "bone_target2": {
            "type": "string",
            "description": "Optional bone name for the second target (armature objects only).",
        },
        "transform_type": {
            "type": "string",
            "enum": [
                "LOC_X",
                "LOC_Y",
                "LOC_Z",
                "ROT_X",
                "ROT_Y",
                "ROT_Z",
                "ROT_W",
                "SCALE_X",
                "SCALE_Y",
                "SCALE_Z",
                "SCALE_AVG",
            ],
            "description": "TRANSFORMS channel to read. Defaults to LOC_X.",
        },
        "transform_space": {
            "type": "string",
            "enum": ["WORLD_SPACE", "LOCAL_SPACE"],
            "description": "Transform evaluation space for TRANSFORMS / LOC_DIFF / ROTATION_DIFF.",
        },
        "rotation_mode": {
            "type": "string",
            "enum": ["AUTO", "XYZ", "XZY", "YXZ", "YZX", "ZXY", "ZYX", "QUATERNION"],
            "description": "Rotation mode for ROTATION_DIFF targets.",
        },
        "fallback": {
            "type": "number",
            "description": "Fallback scalar value used when the target cannot be evaluated.",
        },
    },
    "required": ["name", "target"],
    "additionalProperties": False,
}

_DRIVER_VARIABLES_SCHEMA = {
    "type": "array",
    "items": _DRIVER_VARIABLE_SCHEMA,
    "description": (
        "Driver variables available to the expression. SINGLE_PROP reads a property on "
        "an object; TRANSFORMS reads one transform channel; LOC_DIFF and ROTATION_DIFF "
        "compare two objects (target + target2)."
    ),
}

_CONTROL_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {
            "type": "string",
            "minLength": 1,
            "maxLength": 64,
            "description": "Custom property name, e.g. 'jaw_open'.",
        },
        "default": {
            "type": ["number", "boolean", "string"],
            "description": (
                "Initial (or updated) control value and UI default. On create defaults to 0.0; "
                "on update an omitted default keeps the current value."
            ),
        },
        "min": {"type": "number", "description": "Hard minimum (numeric controls only)."},
        "max": {"type": "number", "description": "Hard maximum (numeric controls only)."},
        "soft_min": {"type": "number", "description": "Soft UI minimum (numeric controls only)."},
        "soft_max": {"type": "number", "description": "Soft UI maximum (numeric controls only)."},
        "step": {
            "type": "number",
            "description": "UI drag step (numeric controls only).",
        },
        "precision": {
            "type": "integer",
            "minimum": 0,
            "maximum": 6,
            "description": "Decimal digits shown in the UI (float controls only).",
        },
        "description": {"type": "string", "description": "Tooltip text for the control."},
        "subtype": {
            "type": "string",
            "enum": PROPERTY_SUBTYPES,
            "description": "UI subtype such as FACTOR, PERCENTAGE, ANGLE or DISTANCE.",
        },
    },
    "required": ["name"],
    "additionalProperties": False,
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="rig.define_controls",
        category="rig",
        summary="Create or update typed custom-property controls on an object.",
        description=(
            "Bulk-defines rig controls as custom properties on an object, configuring "
            "min/max/soft bounds, description, subtype, step and precision through "
            "obj.id_properties_ui(). Existing properties are updated in place and their "
            "current value is set to 'default' when provided, which makes this the canonical "
            "way to drive a rig from an agent. With create_empty_if_missing=true, a plain "
            "axes empty is created when the object does not exist."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "Name of the object (empty, armature, mesh, ...) holding the controls."
                    ),
                },
                "create_empty_if_missing": {
                    "type": "boolean",
                    "description": "Create a plain-axes empty with this object name when missing.",
                },
                "controls": {
                    "type": "array",
                    "items": _CONTROL_SCHEMA,
                    "minItems": 1,
                    "description": "Control definitions to create or update.",
                },
            },
            "required": ["object", "controls"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "object_type": {"type": "string"},
                "created_object": {"type": "boolean"},
                "created": {"type": "array", "items": {"type": "string"}},
                "updated": {"type": "array", "items": {"type": "string"}},
                "controls": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "value": {},
                            "default": {},
                            "min": {"type": ["number", "null"]},
                            "max": {"type": ["number", "null"]},
                            "soft_min": {"type": ["number", "null"]},
                            "soft_max": {"type": ["number", "null"]},
                            "description": {"type": ["string", "null"]},
                            "subtype": {"type": ["string", "null"]},
                        },
                        "required": ["name", "value"],
                    },
                },
            },
            "required": [
                "object",
                "object_type",
                "created_object",
                "created",
                "updated",
                "controls",
            ],
        },
        examples=[
            {
                "params": {
                    "object": "CTRL_Hero",
                    "create_empty_if_missing": True,
                    "controls": [
                        {
                            "name": "jaw_open",
                            "default": 0.0,
                            "min": -1.0,
                            "max": 1.0,
                            "soft_min": -0.5,
                            "soft_max": 0.5,
                            "description": "Jaw opening amount",
                            "subtype": "FACTOR",
                        },
                        {
                            "name": "brow_raise",
                            "default": 0.0,
                            "min": 0.0,
                            "max": 2.0,
                            "description": "Eyebrow raise amount",
                        },
                    ],
                },
                "note": "Create a hero control empty with two typed sliders",
            },
            {
                "params": {
                    "object": "CTRL_Hero",
                    "controls": [{"name": "jaw_open", "default": 0.25}],
                },
                "note": "Update the jaw control's current value in place",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="rig.drive",
        category="rig",
        summary="Attach a guarded driver (simple-expression enforced) to an object property.",
        description=(
            "Adds or replaces a SCRIPTED driver on an object's RNA data_path (optionally a "
            "specific array index). Supports SINGLE_PROP, TRANSFORMS, LOC_DIFF and "
            "ROTATION_DIFF variables. Immediately after the expression and variables are "
            "configured the driver's is_simple_expression flag is checked; unsafe Python "
            "expressions are removed and rejected with DRIVER_UNSAFE unless "
            "allow_python_expr=true is passed. Simple-expression drivers evaluate in saved "
            ".blend files without Python auto-execution."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Object that owns the driven property.",
                },
                "data_path": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "RNA path of the driven property, e.g. 'rotation_euler', "
                        "'location' or '[\"jaw_open\"]'."
                    ),
                },
                "index": {
                    "type": "integer",
                    "minimum": -1,
                    "description": (
                        "Array index for vector properties. Use -1 (default) for scalar "
                        "properties such as custom properties."
                    ),
                },
                "expression": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Driver expression, e.g. 'jaw_open * -0.45'.",
                },
                "variables": _DRIVER_VARIABLES_SCHEMA,
                "allow_python_expr": {
                    "type": "boolean",
                    "description": (
                        "Explicitly allow non-simple (Python) driver expressions. Such drivers "
                        "require Python auto-execution when the .blend is loaded."
                    ),
                },
            },
            "required": ["object", "data_path", "expression"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "data_path": {"type": "string"},
                "index": {"type": "integer"},
                "expression": {"type": "string"},
                "is_simple_expression": {"type": "boolean"},
                "is_valid": {"type": "boolean"},
                "variables_count": {"type": "integer"},
            },
            "required": [
                "object",
                "data_path",
                "index",
                "expression",
                "is_simple_expression",
                "is_valid",
                "variables_count",
            ],
        },
        examples=[
            {
                "params": {
                    "object": "Hero_Jaw",
                    "data_path": "rotation_euler",
                    "index": 0,
                    "expression": "jaw_open * -0.45",
                    "variables": [
                        {
                            "name": "jaw_open",
                            "type": "SINGLE_PROP",
                            "target": "CTRL_Hero",
                            "data_path": "[\"jaw_open\"]",
                        }
                    ],
                },
                "note": "Drive jaw rotation from a control custom property",
            },
            {
                "params": {
                    "object": "Hero_Eye",
                    "data_path": "location",
                    "index": 2,
                    "expression": "column_height * 0.5",
                    "variables": [
                        {
                            "name": "column_height",
                            "type": "TRANSFORMS",
                            "target": "CTRL_Column",
                            "transform_type": "SCALE_Z",
                            "transform_space": "WORLD_SPACE",
                        }
                    ],
                },
                "note": "Read a transform channel as a driver variable",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="rig.undrive",
        category="rig",
        summary="Remove drivers from an object property or remove all of its drivers.",
        description=(
            "Removes driver F-curves from an object. Filter by data_path and optional "
            "index, or pass all=true to remove every driver on the object. Removal is "
            "idempotent: requesting a missing driver returns removed_count=0."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Object whose drivers are removed.",
                },
                "data_path": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Property path to undrive. Required unless all=true.",
                },
                "index": {
                    "type": "integer",
                    "minimum": -1,
                    "description": (
                        "Array index to undrive, or -1 (default) for all indices of data_path."
                    ),
                },
                "all": {
                    "type": "boolean",
                    "description": "Remove every driver on the object.",
                },
            },
            "required": ["object"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "removed": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "data_path": {"type": "string"},
                            "index": {"type": "integer"},
                        },
                        "required": ["data_path", "index"],
                    },
                },
                "removed_count": {"type": "integer"},
                "remaining_count": {"type": "integer"},
            },
            "required": ["object", "removed", "removed_count", "remaining_count"],
        },
        examples=[
            {
                "params": {"object": "Hero_Jaw", "data_path": "rotation_euler", "index": 0},
                "note": "Remove one axis driver",
            },
            {
                "params": {"object": "Hero_Jaw", "all": True},
                "note": "Remove every driver on the object",
            },
        ],
        mutating=True,
    ),
]
