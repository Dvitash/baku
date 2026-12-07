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
            summary: "Read any Blender RNA value by path. Use scene.inspect or scene.object_inspect for structured overviews and schema.describe to learn property names.".into(),
            description: "Resolves a dot/bracket path without using eval. The root is chosen by the first segment: 'scene.' means the active scene (bpy.context.scene), 'data.' means bpy.data, and a path with neither prefix resolves against bpy.data first and, if that fails, against the active scene. There is no 'bpy.' or 'context.' prefix. Examples: 'scene.render.fps' reads bpy.context.scene.render.fps; 'objects[\"Cube\"].location' (same as 'data.objects[\"Cube\"].location') reads bpy.data.objects['Cube'].location; 'render.fps' is not on bpy.data, so it falls back to bpy.context.scene.render.fps; 'materials[\"Mat\"].node_tree.nodes[0].inputs[0].default_value' reads a material from bpy.data. Returns the value as JSON plus RNA metadata such as the property type, readonly flag, enum choices, array length and numeric range. A collection (objects, bones[\"Arm\"].children, ...) returns its item names (the index for unnamed items) and length; index it to read an item. Use it to inspect a property precisely before rna.set, or to read values that no curated command exposes. This is an escape hatch: prefer a curated command whenever one covers the value. Path resolution never executes Python. A NOT_FOUND error's details name the first failing segment, the longest prefix that resolved (resolved, rna_type) and what is available there (property identifiers or collection keys).".into(),
            when_to_use: "Use for one-off property reads on known paths, especially after schema.describe. Use scene.inspect or scene.object_inspect for broad structural views; use python.exec only when no path-based read can express the query.".into(),
            side_effects: "None; this is a read-only query and does not modify Blender data.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "RNA path. Segments are attributes separated by dots; collections use ['Name'] or [index]. Root: 'scene.' = bpy.context.scene, 'data.' = bpy.data, no prefix = bpy.data, then the active scene if that fails."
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
                    "fixed_type": {"type": "string", "description": "POINTER and COLLECTION properties: the struct they hold (Object, Material, ...)."},
                    "length": {"type": "integer", "description": "COLLECTION: item count. value lists the first 1000 item names (the index for unnamed items)."}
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
            summary: "Set any writable Blender RNA property by path, with type validation. Use a dedicated command (object.transform, render.configure, ...) where one exists.".into(),
            description: "Resolves a dot/bracket path exactly as rna.get does ('scene.' = bpy.context.scene, 'data.' = bpy.data, no prefix = bpy.data, then the active scene) and assigns value. Readonly properties are rejected with INVALID_STATE; primitive types, vector lengths and enum identifiers are validated before assignment. Supports indexed assignment for arrays/vectors (for example 'objects[\"Cube\"].location[2]') and custom properties via ['prop_name']. Returns the previous and new values plus the changed flag. Writing scene.frame_current is a frame change (animation evaluated, marker-bound camera switched; see camera in the result). This is a low-level escape hatch: prefer curated commands for anything they cover, because it bypasses command-specific invariants (unit conversion, dependency updates, related settings).".into(),
            when_to_use: "Use for direct property edits that no curated command exposes, ideally right after rna.get or schema.describe confirmed writability, type and enum choices. Use object.transform, camera.configure, light.configure or render.configure for their covered properties.".into(),
            side_effects: "Mutates the targeted Blender data block; dependent settings are not automatically adjusted. May trigger a dependency-graph or UI update and marks the scene dirty.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "anyOf": [
                    {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Writable RNA path (attribute, collection index, or custom-property key)."
                    },
                    "value": {
                        "description": "Any JSON value of the property's type. A number, string, boolean, null, vector/array, or an existing datablock name; a STRING property takes a JSON string (\"[\\\"prop\\\"]\" for the text [\"prop\"]). Numeric strings for INT/FLOAT and \"true\"/\"false\" for BOOLEAN are read as such, with a warning."
                    }
                },
                "required": ["path", "value"],
                "additionalProperties": false
            },
                    {
                        "type": "object",
                        "properties": {
                            "batch": {
                                "type": "array",
                                "minItems": 1,
                                "items": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Writable RNA path (attribute, collection index, or custom-property key)."
                    },
                    "value": {
                        "description": "Any JSON value of the property's type. A number, string, boolean, null, vector/array, or an existing datablock name; a STRING property takes a JSON string (\"[\\\"prop\\\"]\" for the text [\"prop\"]). Numeric strings for INT/FLOAT and \"true\"/\"false\" for BOOLEAN are read as such, with a warning."
                    }
                },
                "required": ["path", "value"],
                "additionalProperties": false
            },
                                "description": "Many writes in one call, each {path, value} as in the single form, applied in order, all or nothing: paths are checked first, and when a write fails the earlier ones are undone and the error names batch[i]."
                            }
                        },
                        "required": ["batch"],
                        "additionalProperties": false
                    }
                ]
            }),
            result_schema: json!({
                "type": "object",
                "anyOf": [
                    {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "previous": {},
                    "value": {},
                    "type": {"type": "string"},
                    "rna_type": {"type": ["string", "null"]},
                    "fixed_type": {"type": "string", "description": "POINTER properties: the struct they point to (Object, Material, ...)."},
                    "changed": {"type": "boolean"},
                    "driver": {
                        "type": "object",
                        "description": "Present when the path is inside animation_data.drivers[N]: that driver re-evaluated after the write. issues are scene.validate's invalid_driver issues for it (message, fix_hint, fix).",
                        "properties": {
                            "rna_path": {"type": "string"},
                            "is_valid": {"type": "boolean"},
                            "issues": {"type": "array", "items": {"type": "object"}}
                        },
                        "required": ["rna_path", "is_valid", "issues"],
                        "additionalProperties": false
                    },
                    "warnings": {"type": "array", "items": {"type": "string"}, "description": "Non-fatal notes: the written driver still does not resolve (with the params that repair it), a string value was JSON-encoded twice (with the decoded params), or a string was read as a number or boolean."},
                    "camera": {"type": ["string", "null"], "description": "Present after a write to scene.frame_current: the scene camera at the new frame. The write is a frame change: animation is evaluated for the frame and camera-bound timeline markers switch the scene camera, as playback and renders do."}
                },
                "required": ["path", "previous", "value", "type", "changed"],
                "additionalProperties": false
            },
                    {
                        "type": "object",
                        "properties": {
                            "count": {"type": "integer", "minimum": 1},
                            "results": {"type": "array", "items": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "previous": {},
                    "value": {},
                    "type": {"type": "string"},
                    "rna_type": {"type": ["string", "null"]},
                    "fixed_type": {"type": "string", "description": "POINTER properties: the struct they point to (Object, Material, ...)."},
                    "changed": {"type": "boolean"},
                    "driver": {
                        "type": "object",
                        "description": "Present when the path is inside animation_data.drivers[N]: that driver re-evaluated after the write. issues are scene.validate's invalid_driver issues for it (message, fix_hint, fix).",
                        "properties": {
                            "rna_path": {"type": "string"},
                            "is_valid": {"type": "boolean"},
                            "issues": {"type": "array", "items": {"type": "object"}}
                        },
                        "required": ["rna_path", "is_valid", "issues"],
                        "additionalProperties": false
                    },
                    "warnings": {"type": "array", "items": {"type": "string"}, "description": "Non-fatal notes: the written driver still does not resolve (with the params that repair it), a string value was JSON-encoded twice (with the decoded params), or a string was read as a number or boolean."},
                    "camera": {"type": ["string", "null"], "description": "Present after a write to scene.frame_current: the scene camera at the new frame. The write is a frame change: animation is evaluated for the frame and camera-bound timeline markers switch the scene camera, as playback and renders do."}
                },
                "required": ["path", "previous", "value", "type", "changed"],
                "additionalProperties": false
            }, "description": "One single-form result per batch entry, in order."}
                        },
                        "required": ["count", "results"],
                        "additionalProperties": false
                    }
                ]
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
            summary: "Call any Blender operator, with a poll check first and an optional context override. Use it when no dedicated command covers the operation; schema.search finds operator ids.".into(),
            description: "Calls bpy.ops.<category>.<operator> with optional keyword arguments and an optional temporary context override (active_object, selected_objects, mode). Operator.poll() runs first in the same context; when it fails the call returns INVALID_STATE with the poll explanation instead of an opaque runtime error. The result reports reported status strings, elapsed milliseconds and the active object after the call. This is the operator escape hatch. Prefer curated commands and direct RNA APIs; it exists for operators that have no typed wrapper (for example mesh.primitive_cube_add or object.mode_set).".into(),
            when_to_use: "Use for a specific Blender operator that no curated command models, especially after schema.search with headless_only=true confirmed it can run. Use python.exec only for multi-step logic that operators alone cannot express, and rna.set for simple property writes.".into(),
            side_effects: "Whatever the operator does: it may add/remove objects, enter edit mode, modify meshes, or write files. Changes are not rolled back on partial failure; snapshot.save first for risky operators. Marks the scene dirty.".into(),
            cost_hint: "Depends on the operator; mesh and boolean operators grow with data size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "op": {
                        "type": "string",
                        "minLength": 3,
                        "description": "Operator path such as 'mesh.primitive_cube_add'."
                    },
                    "args": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "Keyword arguments passed to the operator."
                    },
                    "context_override": {
                        "type": "object",
                        "description": "Optional temporary context override applied around poll and call.",
                        "properties": {
                            "active_object": {"type": "string", "description": "Object name."},
                            "selected_objects": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "Object names to place in selected_objects."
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
