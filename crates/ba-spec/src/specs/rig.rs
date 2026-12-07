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

/// Blender's ID type identifiers (DriverTarget.id_type) a driver owner or variable target takes.
const ID_TYPES: [&str; 22] = [
    "OBJECT",
    "MATERIAL",
    "NODETREE",
    "WORLD",
    "LIGHT",
    "CAMERA",
    "SCENE",
    "KEY",
    "MESH",
    "CURVE",
    "ARMATURE",
    "LATTICE",
    "TEXTURE",
    "IMAGE",
    "ACTION",
    "COLLECTION",
    "SPEAKER",
    "LIGHT_PROBE",
    "PARTICLE",
    "GREASEPENCIL_V3",
    "VOLUME",
    "LINESTYLE",
];

fn owner_schema(verb: &str) -> Value {
    json!({
        "type": "object",
        "description": format!("The datablock whose drivers are {verb} when it is not an object: {{id_type, name}}, e.g. {{id_type: 'MATERIAL', name: 'Skin'}} (also unassigned materials), NODETREE, WORLD, LIGHT, CAMERA, SCENE, KEY (shape keys). A path into an embedded node tree (a material's node_tree.nodes[...]) puts the driver on that node tree, as Blender does. Give object or owner."),
        "properties": {
            "id_type": {"type": "string", "enum": ID_TYPES, "description": "Blender ID type identifier."},
            "name": {"type": "string", "minLength": 1, "description": "Datablock name."}
        },
        "required": ["id_type", "name"],
        "additionalProperties": false
    })
}

fn owner_result() -> Value {
    json!({
        "type": "object",
        "description": "The datablock that owns the drivers (where an embedded node tree's driver went).",
        "properties": {"id_type": {"type": "string"}, "name": {"type": "string"}},
        "required": ["id_type", "name"]
    })
}

fn driver_variable_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "minLength": 1,
                "maxLength": 64,
                "description": "Variable name used by the expression (for example 'jaw_open')."
            },
            "type": {
                "type": "string",
                "enum": ["SINGLE_PROP", "TRANSFORMS", "LOC_DIFF", "ROTATION_DIFF"],
                "description": "Variable type. Defaults to SINGLE_PROP."
            },
            "target": {
                "type": "string",
                "minLength": 1,
                "description": "Target datablock name: an object unless id_type says otherwise (first target for LOC_DIFF / ROTATION_DIFF)."
            },
            "id_type": {
                "type": "string",
                "enum": ID_TYPES,
                "default": "OBJECT",
                "description": "ID type of target for SINGLE_PROP (MATERIAL, NODETREE, WORLD, SCENE, KEY, ...); TRANSFORMS and *_DIFF read objects."
            },
            "target2": {
                "type": "string",
                "minLength": 1,
                "description": "Second object for LOC_DIFF / ROTATION_DIFF variables."
            },
            "data_path": {
                "type": "string",
                "minLength": 1,
                "description": "SINGLE_PROP data path on the target object, for example '[\"jaw_open\"]', 'rotation_euler' or 'location'. It is text: a custom-property path is the JSON string \"[\\\"jaw_open\\\"]\", never an array."
            },
            "bone_target": {
                "type": "string",
                "description": "Optional bone name on the first target (armature objects only)."
            },
            "bone_target2": {
                "type": "string",
                "description": "Optional bone name on the second target (armature objects only)."
            },
            "transform_type": {
                "type": "string",
                "enum": [
                    "LOC_X", "LOC_Y", "LOC_Z",
                    "ROT_X", "ROT_Y", "ROT_Z", "ROT_W",
                    "SCALE_X", "SCALE_Y", "SCALE_Z", "SCALE_AVG"
                ],
                "description": "TRANSFORMS channel to read. Defaults to LOC_X."
            },
            "transform_space": {
                "type": "string",
                "enum": ["WORLD_SPACE", "LOCAL_SPACE"],
                "description": "Transform evaluation space for TRANSFORMS / LOC_DIFF / ROTATION_DIFF."
            },
            "rotation_mode": {
                "type": "string",
                "enum": ["AUTO", "XYZ", "XZY", "YXZ", "YZX", "ZXY", "ZYX", "QUATERNION"],
                "description": "Rotation mode for ROTATION_DIFF targets."
            },
            "fallback": {
                "type": "number",
                "description": "Fallback scalar used when the target cannot be evaluated."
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
                "description": "Initial (or updated) control value and UI default. On create defaults to 0.0; on update an omitted default keeps the current value."
            },
            "min": {"type": "number", "description": "Hard minimum (numeric controls only)."},
            "max": {"type": "number", "description": "Hard maximum (numeric controls only)."},
            "soft_min": {"type": "number", "description": "Soft UI minimum (numeric controls only)."},
            "soft_max": {"type": "number", "description": "Soft UI maximum (numeric controls only)."},
            "step": {"type": "number", "description": "UI drag step (numeric controls only)."},
            "precision": {
                "type": "integer",
                "minimum": 0,
                "maximum": 6,
                "description": "Decimal digits shown in the UI (float controls only)."
            },
            "description": {"type": "string", "description": "Tooltip text for the control."},
            "subtype": {
                "type": "string",
                "enum": PROPERTY_SUBTYPES,
                "description": "UI subtype such as FACTOR, PERCENTAGE, ANGLE or DISTANCE."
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
            summary: "Create or update typed custom-property controls (bounds, defaults, tooltips) on an object. Use rig.drive to wire them to other properties.".into(),
            description: "Bulk-defines rig controls as custom properties on one object and configures their UI metadata: hard/soft min and max, description, subtype, drag step and display precision through obj.id_properties_ui(). Existing properties are updated in place; when 'default' is supplied the current value is set to it. This is the canonical way for an agent to expose a minted control panel (for example on a plain-axes empty) that drivers or animation can target. Use anim.keyframe on '[\"control_name\"]' to animate the values and rig.drive to wire them into transforms.".into(),
            when_to_use: "Use to author or update agent-facing rig controls before driving or keying them. Prefer this over rna.set for custom properties because it also sets bounds, subtype and tooltips. Use object.create for real geometry and rig.drive for the wiring.".into(),
            side_effects: "Creates or modifies custom properties and their UI metadata on the target object; with create_empty_if_missing it may create a new empty object in the active collection. Marks the scene dirty.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Name of the object (empty, armature, mesh, ...) that holds the controls."
                    },
                    "create_empty_if_missing": {
                        "type": "boolean",
                        "default": false,
                        "description": "Create a plain-axes empty with this name when the object does not exist."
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
                            "required": ["name", "value"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["object", "object_type", "created_object", "created", "updated", "controls"],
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
            summary: "Add a driver so an object property follows a simple expression of controls or other objects' transforms. Use anim.keyframe for authored motion and constraint.add for standard relationships.".into(),
            description: "Adds or replaces a SCRIPTED driver on an object's RNA data_path, optionally on one array index. Driver variables may read a single property (SINGLE_PROP), one transform channel (TRANSFORMS), or the difference between two objects (LOC_DIFF / ROTATION_DIFF). Immediately after configuring the expression and variables, the driver's is_simple_expression flag is checked; unsafe Python expressions are removed and rejected with DRIVER_UNSAFE unless allow_python_expr=true is passed. Simple-expression drivers evaluate in saved .blend files without Python auto-execution, so they are the default and strongly preferred for rigs that must load safely elsewhere. Blender stores at most 255 characters of expression (ChannelDriver.expression is char[256]); longer expressions are rejected with VALIDATION_ERROR naming the driver (object.data_path[index]) instead of being silently truncated, and expressions that do not compile are rejected with VALIDATION_ERROR and the SyntaxError. The new driver is evaluated at once and its validity flag read back: a driver Blender marks invalid (a Python or math error at evaluation) is removed and reported as BLENDER_ERROR. Exception: with allow_python_expr and Python auto-execution disabled, Blender blocks any Python driver outside its restricted namespace; such a driver is kept and returned with is_valid=false, python_blocked=true.".into(),
            when_to_use: "Use to make one property follow a control property or another object's transform without keyframes. Use anim.keyframe when motion should be authored and baked into F-curves instead; use constraint.add for standard mechanical relationships (Copy Location, Track To) that do not need custom math.".into(),
            side_effects: "Creates or replaces a driver F-curve on the object and re-evaluates the dependency graph before any later command reads the scene. With allow_python_expr it installs an expression that requires Python auto-execution when the file is loaded.".into(),
            cost_hint: "Cheap per driver; drivers are evaluated on every scene update.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Object that owns the driven property. Give object or owner."
                    },
                    "owner": owner_schema("added"),
                    "data_path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "RNA path of the driven property, for example 'rotation_euler', 'location' or '[\"jaw_open\"]'."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": -1,
                        "default": -1,
                        "description": "Array index for vector properties. Use -1 (default) for scalar properties such as custom properties."
                    },
                    "expression": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Driver expression, for example 'jaw_open * -0.45'. At most 255 characters (Blender's limit). Must be a Blender simple expression unless allow_python_expr is true."
                    },
                    "variables": {
                        "type": "array",
                        "items": driver_variable_schema(),
                        "description": "Driver variables available to the expression. SINGLE_PROP reads a property on an object; TRANSFORMS reads one transform channel; LOC_DIFF and ROTATION_DIFF compare two objects (target + target2)."
                    },
                    "allow_python_expr": {
                        "type": "boolean",
                        "default": false,
                        "description": "Explicitly allow non-simple (Python) driver expressions. Such drivers require Python auto-execution when the .blend is loaded, so this is opt-in."
                    }
                },
                "required": ["data_path", "expression"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "description": "The owner when it is an object."},
                    "owner": owner_result(),
                    "data_path": {"type": "string", "description": "The driven path on owner (relative to an embedded node tree when the driver moved there)."},
                    "index": {"type": "integer"},
                    "expression": {"type": "string"},
                    "is_simple_expression": {"type": "boolean"},
                    "is_valid": {"type": "boolean", "description": "Driver validity after depsgraph evaluation (Blender's DRIVER_FLAG_INVALID cleared)."},
                    "python_blocked": {"type": "boolean", "description": "True when a Python driver (allow_python_expr) was kept although Blender blocked it because Python auto-execution is disabled."},
                    "variables_count": {"type": "integer"}
                },
                "required": ["owner", "data_path", "index", "expression", "is_simple_expression", "is_valid", "python_blocked", "variables_count"],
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
            summary: "Remove drivers from one object property, or every driver on the object. Use constraint.remove for constraints.".into(),
            description: "Removes driver F-curves from an object, filtered by data_path and optional array index, or removes all drivers with all=true. Removal is idempotent: requesting a missing driver returns removed_count=0 instead of an error. Use this before hand-keying a channel that was previously driven, because an existing driver overrides keyframes.".into(),
            when_to_use: "Use to detach procedural rig wiring and return a property to manual or keyframed control. Use anim.fmodifier with action='clear' for F-curve modifiers; use constraint.remove for constraints.".into(),
            side_effects: "Deletes driver F-curves and re-evaluates the dependency graph; the property keeps its last evaluated value until it is animated or set again.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Object whose drivers are removed. Give object or owner."
                    },
                    "owner": owner_schema("removed"),
                    "data_path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Property path to undrive. Required unless all=true."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": -1,
                        "default": -1,
                        "description": "Array index to undrive, or -1 (default) for all indices of data_path."
                    },
                    "all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Remove every driver on the object."
                    }
                },
                "required": [],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "owner": owner_result(),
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
                "required": ["owner", "removed", "removed_count", "remaining_count"],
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
