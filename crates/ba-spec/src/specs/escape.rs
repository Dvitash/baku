//! Escape-hatch specs: generic RNA get/set and operator invocation with a poll pre-flight.
//!
//! Handler contract (RS-13): rna.get/set use the direct `ba_rna_*` C ABI for scalar and
//! array values and resolve dot/bracket paths without eval. ops.call must poll first and
//! reject non-runnable operators with InvalidState plus the poll error.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::json;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "rna.get".into(),
            category: "escape".into(),
            summary: "Read any Blender RNA value by path, with its RNA metadata. Use scene.inspect or scene.object_inspect for structured overviews, schema.describe to learn property names.".into(),
            description: "Resolves paths without eval; never executes Python. No 'bpy.' or 'context.' prefix exists.\nCollections return item names and length; index the path to read an item.\nNOT_FOUND details name the first failing segment, the longest resolved prefix (resolved, rna_type) and the property identifiers or collection keys available there.\nEscape hatch: prefer a curated command when one covers the value; use script.run with D and C when no path-based read expresses the query.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "RNA path: attribute segments separated by dots, collections indexed as ['Name'] or [index]. Root by first segment: 'scene.' = bpy.context.scene, 'data.' = bpy.data, no prefix = bpy.data then the active scene if that fails."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "value": {},
                    "type": {"type": "string", "description": "JSON-visible type name of the value."},
                    "rna_type": {"type": ["string", "null"], "description": "RNA property type (INT, FLOAT, ENUM, ...) when known."},
                    "readonly": {"type": ["boolean", "null"]},
                    "array_length": {"type": "integer"},
                    "enum": {"type": "array", "items": {"type": "string"}},
                    "min": {"type": ["number", "null"]},
                    "max": {"type": ["number", "null"]},
                    "fixed_type": {"type": "string", "description": "POINTER and COLLECTION: the struct they hold (Object, Material, ...)."},
                    "length": {"type": "integer", "description": "COLLECTION: item count; value lists the first 1000 item names (the index for unnamed items)."}
                },
                "required": ["path", "value", "type"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"path": "scene.render.fps"}),
                    note: "Read the scene frame rate".into()
                },
                CommandExample {
                    params: json!({"path": "objects[\"Cube\"].location"}),
                    note: "Read an object's location vector".into()
                },
                CommandExample {
                    params: json!({"path": "materials[\"Mat\"].node_tree.nodes[0].name"}),
                    note: "Read a shader node's name".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "rna.set".into(),
            category: "escape".into(),
            summary: "Sets a writable Blender RNA property by path, validating the value against the property. Use object.transform, camera.configure, light.configure or render.configure where one covers the property.".into(),
            description: "Path prefixes: `scene.` = bpy.context.scene, `data.` = bpy.data; no prefix resolves against bpy.data, then the active scene.\nReadonly properties raise INVALID_STATE; primitive type, vector length and enum identifier are validated before assignment.\nIndexed assignment: `objects[\"Cube\"].location[2]`.\nA driver expression write (animation_data.drivers[N].driver.expression) is checked before it lands: the driver must be SCRIPTED (animation_data.drivers.new makes an AVERAGE one, which ignores its expression), the text at most 255 bytes (Blender truncates longer ones) and compiling, and a non-simple expression is refused with the previous one restored, since Python auto-execution is off; rig.drive allow_python_expr installs one deliberately.\nBypasses curated-command invariants: unit conversion, dependency updates, related settings.".into(),
            side_effects: "Writes the targeted Blender datablock, may trigger a dependency-graph or UI update, and marks the scene dirty; dependent settings are not adjusted.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "RNA path to write: attribute, collection index, or custom-property key (['prop_name'])."
                    },
                    "value": {
                        "description": "Value of the property's type, or an existing datablock name for a POINTER; a STRING property takes a JSON string (\"[\\\"prop\\\"]\" for the text [\"prop\"]), and numeric strings for INT/FLOAT plus \"true\"/\"false\" for BOOLEAN are coerced with a warning."
                    }
                },
                "required": ["path", "value"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "previous": {},
                    "value": {},
                    "type": {"type": "string"},
                    "rna_type": {"type": ["string", "null"]},
                    "fixed_type": {"type": "string", "description": "POINTER properties: the struct pointed to (Object, Material, ...)."},
                    "changed": {"type": "boolean"},
                    "driver": {
                        "type": "object",
                        "description": "Present when the path is inside animation_data.drivers[N]: that driver re-evaluated after the write.",
                        "properties": {
                            "rna_path": {"type": "string"},
                            "is_valid": {"type": "boolean"},
                            "issues": {"type": "array", "items": {"type": "object"}, "description": "scene.validate's invalid_driver issues for that driver (message, fix_hint, fix)."}
                        },
                        "required": ["rna_path", "is_valid", "issues"],
                        "additionalProperties": false
                    },
                    "warnings": {"type": "array", "items": {"type": "string"}, "description": "Non-fatal notes: the written driver still does not resolve (with the params that repair it), a string value was JSON-encoded twice (with the decoded params), or a string was read as a number or boolean."},
                    "camera": {"type": ["string", "null"], "description": "Scene camera at the new frame; present after a write to scene.frame_current, which evaluates animation for that frame and lets camera-bound timeline markers switch the scene camera."}
                },
                "required": ["path", "previous", "value", "type", "changed"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"path": "scene.render.fps", "value": 24}),
                    note: "Set the scene frame rate".into()
                },
                CommandExample {
                    params: json!({"path": "objects[\"Cube\"].location", "value": [0, 0, 2]}),
                    note: "Move an object (meters)".into()
                },
                CommandExample {
                    params: json!({"path": "scene.render.engine", "value": "BLENDER_EEVEE"}),
                    note: "Set a render engine enum".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "ops.call".into(),
            category: "escape".into(),
            summary: "Calls any bpy.ops operator with optional kwargs and a temporary context override, running Operator.poll() first. Use script.run for multi-step logic and rna.set for property writes.".into(),
            description: "Operator escape hatch; prefer curated commands and rna.get/rna.set when one covers the operation.\nschema.search with headless_only=true finds runnable operator ids.\nPoll failure returns INVALID_STATE with the poll explanation instead of running the operator.\nPartial failures are not rolled back; snapshot.save first for risky operators.".into(),
            side_effects: "Whatever the operator does (objects, mode, mesh data, files); marks the scene dirty.".into(),
            cost_hint: "Depends on the operator; mesh and boolean operators grow with data size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "op": {
                        "type": "string",
                        "minLength": 3,
                        "description": "Operator path '<category>.<operator>', for example 'mesh.primitive_cube_add'."
                    },
                    "args": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "Keyword arguments passed to the operator."
                    },
                    "context_override": {
                        "type": "object",
                        "description": "Context override applied around both poll and call, then reverted.",
                        "properties": {
                            "active_object": {"type": "string", "description": "Object name to set as active."},
                            "selected_objects": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "Object names to select for the call: exactly these are selected while it runs (NOT_FOUND for an unknown name), and the previous selection and active object are restored afterwards."
                            },
                            "mode": {"type": "string", "description": "Context mode string, for example 'EDIT' or 'OBJECT'."}
                        },
                        "additionalProperties": false
                    }
                },
                "required": ["op"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "op": {"type": "string"},
                    "polled": {"type": "boolean"},
                    "status": {"type": "array", "items": {"type": "string"}},
                    "elapsed_ms": {"type": "number"},
                    "active_object": {"type": ["string", "null"]}
                },
                "required": ["op", "polled", "status", "elapsed_ms"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"op": "mesh.primitive_cube_add", "args": {"size": 2.0}}),
                    note: "Add a cube via a headless-safe operator".into()
                },
                CommandExample {
                    params: json!({
                        "op": "object.mode_set",
                        "args": {"mode": "EDIT"},
                        "context_override": {"active_object": "Cube", "selected_objects": ["Cube"]}
                    }),
                    note: "Enter edit mode with an explicit context".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
