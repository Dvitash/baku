//! Rigging command specs: typed controls, guarded drivers, driver removal.
//!
//! Handler contract (RS-09): `rig.define_controls` writes custom properties through
//! `obj.id_properties_ui()`; `rig.drive` must reject non-simple expressions with
//! `DriverUnsafe` unless `allow_python_expr: true`; `rig.undrive` is idempotent.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// Property subtypes accepted by `IDPropertyUIManager.update(subtype=...)` in Blender 5.x.
const PROPERTY_SUBTYPES: &[&str] = &[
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
];

fn driver_variable_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "minLength": 1,
                "maxLength": 64,
                "description": "Variable name referenced by the expression."
            },
            "type": {
                "type": "string",
                "enum": ["SINGLE_PROP", "TRANSFORMS", "LOC_DIFF", "ROTATION_DIFF"],
                "default": "SINGLE_PROP", "description": "Variable kind."
            },
            "target": {
                "type": "string",
                "minLength": 1,
                "description": "Target object name; first target for LOC_DIFF/ROTATION_DIFF."
            },
            "target2": {
                "type": "string",
                "minLength": 1,
                "description": "Second object for LOC_DIFF/ROTATION_DIFF."
            },
            "data_path": {
                "type": "string",
                "minLength": 1,
                "description": "SINGLE_PROP path on the target; a custom property is the text \"[\\\"jaw_open\\\"]\", never an array."
            },
            "bone_target": {
                "type": "string",
                "description": "Bone name on target; armature objects only."
            },
            "bone_target2": {
                "type": "string",
                "description": "Bone name on target2; armature objects only."
            },
            "transform_type": {
                "type": "string",
                "enum": [
                    "LOC_X", "LOC_Y", "LOC_Z",
                    "ROT_X", "ROT_Y", "ROT_Z", "ROT_W",
                    "SCALE_X", "SCALE_Y", "SCALE_Z", "SCALE_AVG"
                ],
                "default": "LOC_X", "description": "TRANSFORMS channel to read."
            },
            "transform_space": {
                "type": "string",
                "enum": ["WORLD_SPACE", "LOCAL_SPACE"],
                "description": "Evaluation space for TRANSFORMS, LOC_DIFF and ROTATION_DIFF."
            },
            "rotation_mode": {
                "type": "string",
                "enum": ["AUTO", "XYZ", "XZY", "YXZ", "YZX", "ZXY", "ZYX", "QUATERNION"],
                "description": "Rotation mode for ROTATION_DIFF."
            },
            "fallback": {
                "type": "number",
                "description": "Scalar used when the target cannot be evaluated."
            }
        },
        "required": ["name", "target"],
        "additionalProperties": false
    })
}

fn control_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "minLength": 1,
                "maxLength": 64,
                "description": "Custom-property name, for example 'jaw_open'."
            },
            "default": {
                "type": ["number", "boolean", "string"],
                "description": "Control value and UI default; on create an omitted default gives 0.0, on update it keeps the current value."
            },
            "min": {"type": "number", "description": "Hard minimum; numeric controls only."},
            "max": {"type": "number", "description": "Hard maximum; numeric controls only."},
            "soft_min": {"type": "number", "description": "Soft UI minimum; numeric controls only."},
            "soft_max": {"type": "number", "description": "Soft UI maximum; numeric controls only."},
            "step": {"type": "number", "description": "UI drag step; numeric controls only."},
            "precision": {
                "type": "integer",
                "minimum": 0,
                "maximum": 6,
                "description": "Decimal digits shown in the UI; float controls only."
            },
            "description": {"type": "string", "description": "Tooltip text."},
            "subtype": {
                "type": "string",
                "enum": PROPERTY_SUBTYPES,
                "description": "UI subtype of the control value."
            }
        },
        "required": ["name"],
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "rig.define_controls".into(),
            category: "rig".into(),
            summary: "Create or update typed custom-property controls with UI metadata (bounds, defaults, tooltips) on an object. Use rig.drive to wire them to other properties.".into(),
            description: "UI metadata is written through obj.id_properties_ui().\nExisting properties are updated in place.\nAnimate a control by keying '[\"control_name\"]' in script.run.\nPrefer this over rna.set for custom properties: it also sets bounds, subtype and tooltip.".into(),
            side_effects: "Creates or modifies custom properties and their UI metadata on the target object, may create an empty, and marks the scene dirty.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "detail": crate::detail_param("control UI metadata at its default (step 1, subtype NONE, precision 3, soft limits equal to min and max, a value equal to the default), empty lists, created_object: false, and the echoed object."),
                    "object": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Name of the object (empty, armature, mesh, ...) holding the controls."
                    },
                    "create_empty_if_missing": {
                        "type": "boolean",
                        "default": false,
                        "description": "Create a plain-axes empty with this name in the active collection when the object does not exist."
                    },
                    "controls": {
                        "type": "array",
                        "items": control_schema(),
                        "minItems": 1,
                        "description": "Control definitions to create or update."
                    }
                },
                "required": ["object", "controls"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "object_type": {"type": "string"},
                    "created_object": {"type": "boolean"},
                    "created": {"type": "array", "items": {"type": "string"}, "description": "Control names newly created."},
                    "updated": {"type": "array", "items": {"type": "string"}, "description": "Control names updated in place."},
                    "controls": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "value": {},
                                "type": {"type": "string", "enum": ["FLOAT", "INT", "BOOL", "STRING", "FLOAT_ARRAY", "INT_ARRAY"], "description": "Blender custom-property storage type."},
                                "default": {},
                                "min": {"type": ["number", "null"]},
                                "max": {"type": ["number", "null"]},
                                "soft_min": {"type": ["number", "null"]},
                                "soft_max": {"type": ["number", "null"]},
                                "step": {"type": "number", "description": "UI drag step."},
                                "precision": {"type": "integer", "minimum": 0, "maximum": 6, "description": "Decimal digits shown in the UI for float controls."},
                                "description": {"type": ["string", "null"]},
                                "subtype": {"type": ["string", "null"]}
                            },
                            "required": ["name"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["object_type", "controls"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "object": "Controls_Hero",
                        "create_empty_if_missing": true,
                        "controls": [
                            {
                                "name": "jaw_open",
                                "default": 0.0,
                                "min": -1.0,
                                "max": 1.0,
                                "soft_min": -0.5,
                                "soft_max": 0.5,
                                "description": "Jaw opening amount",
                                "subtype": "FACTOR"
                            },
                            {
                                "name": "brow_raise",
                                "default": 0.0,
                                "min": 0.0,
                                "max": 2.0,
                                "description": "Eyebrow raise amount"
                            }
                        ]
                    }),
                    note: "Create a hero control empty with two typed sliders".into()
                },
                CommandExample {
                    params: json!({
                        "object": "Controls_Hero",
                        "controls": [{"name": "jaw_open", "default": 0.25}]
                    }),
                    note: "Update the jaw control's current value in place".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "rig.drive".into(),
            category: "rig".into(),
            summary: "Adds or replaces a scripted driver so an object property follows an expression of controls or other objects' transforms. Use keys written in script.run for authored motion, constraint.add for standard relationships.".into(),
            description: "Expression that does not compile: VALIDATION_ERROR with the SyntaxError. Over 255 characters: VALIDATION_ERROR naming object.data_path[index], never truncated.\nThe driver is evaluated at once; one Blender marks invalid is removed and reported as BLENDER_ERROR.\nException: with allow_python_expr and Python auto-execution disabled, the driver is kept and returned with is_valid=false, python_blocked=true.".into(),
            side_effects: "Creates or replaces a driver F-curve on the object and re-evaluates the dependency graph.".into(),
            cost_hint: "Cheap per driver; drivers re-evaluate on every scene update.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Object that owns the driven property."
                    },
                    "data_path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "RNA path of the driven property, e.g. 'rotation_euler', 'location', '[\"jaw_open\"]'."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": -1,
                        "default": -1,
                        "description": "Array index of the driven property; -1 for scalars such as custom properties."
                    },
                    "expression": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Driver expression, e.g. 'jaw_open * -0.45'; at most 255 characters, and a Blender simple expression unless allow_python_expr is set."
                    },
                    "variables": {
                        "type": "array",
                        "items": driver_variable_schema(),
                        "description": "Driver variables the expression may read: SINGLE_PROP reads one property on target, TRANSFORMS one transform channel, LOC_DIFF/ROTATION_DIFF the difference between target and target2."
                    },
                    "allow_python_expr": {
                        "type": "boolean",
                        "default": false,
                        "description": "Permit non-simple (Python) expressions; otherwise such a driver is removed and rejected with DRIVER_UNSAFE. The saved .blend then requires Python auto-execution to evaluate."
                    }
                },
                "required": ["object", "data_path", "expression"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "data_path": {"type": "string"},
                    "index": {"type": "integer"},
                    "expression": {"type": "string"},
                    "is_simple_expression": {"type": "boolean"},
                    "is_valid": {"type": "boolean", "description": "Driver validity after depsgraph evaluation."},
                    "python_blocked": {"type": "boolean", "description": "A Python driver was kept although Blender blocked it with auto-execution disabled."},
                    "variables_count": {"type": "integer"}
                },
                "required": ["object", "data_path", "index", "expression", "is_simple_expression", "is_valid", "python_blocked", "variables_count"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "object": "Hero_Jaw",
                        "data_path": "rotation_euler",
                        "index": 0,
                        "expression": "jaw_open * -0.45",
                        "variables": [
                            {
                                "name": "jaw_open",
                                "type": "SINGLE_PROP",
                                "target": "Controls_Hero",
                                "data_path": "[\"jaw_open\"]"
                            }
                        ]
                    }),
                    note: "Drive jaw rotation from a control custom property".into()
                },
                CommandExample {
                    params: json!({
                        "object": "Hero_Eye",
                        "data_path": "location",
                        "index": 2,
                        "expression": "column_height * 0.5",
                        "variables": [
                            {
                                "name": "column_height",
                                "type": "TRANSFORMS",
                                "target": "Controls_Column",
                                "transform_type": "SCALE_Z",
                                "transform_space": "WORLD_SPACE"
                            }
                        ]
                    }),
                    note: "Read a transform channel as a driver variable".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "rig.undrive".into(),
            category: "rig".into(),
            summary: "Removes driver F-curves from an object property, or all drivers on the object. Use constraint.remove for constraints, and fcurve.modifiers in script.run for F-curve modifiers.".into(),
            description: "Idempotent: a missing driver yields removed_count=0, not an error.\nAn existing driver overrides keyframes; undrive before hand-keying a channel.".into(),
            side_effects: "Deletes driver F-curves and re-evaluates the dependency graph; the property holds its last evaluated value.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Object whose drivers are removed."
                    },
                    "data_path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "RNA property path to undrive. Required unless all=true."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": -1,
                        "default": -1,
                        "description": "Array index to undrive; -1 covers all indices of data_path."
                    },
                    "all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Remove every driver on the object."
                    }
                },
                "required": ["object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "removed": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "data_path": {"type": "string"},
                                "index": {"type": "integer"}
                            },
                            "required": ["data_path", "index"],
                            "additionalProperties": false
                        }
                    },
                    "removed_count": {"type": "integer"},
                    "remaining_count": {"type": "integer"}
                },
                "required": ["object", "removed", "removed_count", "remaining_count"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"object": "Hero_Jaw", "data_path": "rotation_euler", "index": 0}),
                    note: "Remove one axis driver".into()
                },
                CommandExample {
                    params: json!({"object": "Hero_Jaw", "all": true}),
                    note: "Remove every driver on the object".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
