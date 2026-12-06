//! Live Blender API oracle specs: RNA structs, operators and node types.
//!
//! Handler contract (RS-13): the index is built once per daemon in Rust and cached; a
//! cached call must not rebuild it (index_build_ms = 0, index_cached = true). Matches are
//! ranked exact id > id prefix > name prefix > substring > description.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// Kinds returned by the oracle. "struct" covers plain bpy.types RNA structs.
const KINDS: &[&str] = &[
    "struct",
    "operator",
    "shader_node",
    "geometry_node",
    "compositor_node",
    "function_node",
    "modifier",
    "constraint",
];

fn property_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string", "description": "RNA property type (FLOAT, INT, ENUM, POINTER, ...)."},
            "subtype": {"type": "string"},
            "description": {"type": "string"},
            "readonly": {"type": "boolean"},
            "animatable": {"type": "boolean"},
            "required": {"type": "boolean"},
            "array_length": {"type": "integer"},
            "inherited_from": {"type": ["string", "null"]},
            "min": {"type": ["number", "null"]},
            "max": {"type": ["number", "null"]},
            "hard_min": {"type": ["number", "null"]},
            "hard_max": {"type": ["number", "null"]},
            "default": {},
            "enum": {"type": "array", "items": {"type": "string"}},
            "fixed_type": {"type": ["string", "null"]}
        },
        "required": ["name", "type"],
        "additionalProperties": false
    })
}

fn function_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "description": {"type": "string"},
            "parameters": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "type": {"type": "string"},
                        "required": {"type": "boolean"},
                        "output": {"type": "boolean"}
                    },
                    "required": ["name", "type"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["name"],
        "additionalProperties": false
    })
}

fn socket_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "identifier": {"type": "string"},
            "type": {"type": "string"},
            "default_value": {},
            "is_multi_input": {"type": "boolean"},
            "enabled": {"type": "boolean"},
            "is_unavailable": {"type": "boolean"}
        },
        "required": ["name", "type"],
        "additionalProperties": false
    })
}

fn search_item_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": {"type": "string", "enum": KINDS},
            "id": {"type": "string", "description": "RNA identifier, operator id, or bpy.types node class name."},
            "name": {"type": "string", "description": "Human-readable label."},
            "description": {"type": "string"},
            "headless_safe": {
                "type": "boolean",
                "description": "Operator only: whether op.poll() succeeded in this headless session."
            },
            "sockets_preview": {
                "type": "object",
                "properties": {
                    "inputs": {"type": "array", "items": {"type": "string"}},
                    "outputs": {"type": "array", "items": {"type": "string"}}
                },
                "additionalProperties": false
            }
        },
        "required": ["kind", "id", "name"],
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "schema.search".into(),
            category: "schema".into(),
            summary: "Search Blender's RNA structs, operators, node types, modifiers and constraints by keyword. Use schema.describe on a result for full detail.".into(),
            description: "Searches a lazily-built, per-session cached index of the live Blender API: every bpy.types RNA struct, every bpy.ops operator (tagged with headless_safe from op.poll()), every instantiable Shader/Geometry/Compositor/Function node type with its live socket names, plus all modifiers and constraints. Matches are ranked (exact id > id prefix > name prefix > substring > description) and returned compactly. The index is built once on the first call and reused for the rest of the daemon's life, so index_build_ms is 0 on cached calls and index_cached is true. Use schema.describe to expand one result into its full typed properties, parameters or sockets.".into(),
            when_to_use: "Use when you do not know the exact Blender identifier for a property, operator, node type, modifier or constraint. Use schema.describe once you have an id, and rna.get/rna.set for direct property access on known paths.".into(),
            side_effects: "None. The first call builds and caches the index in memory; later calls read it.".into(),
            cost_hint: "The first call builds an index; later calls are cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Case-insensitive search text. Multiple words must all match."
                    },
                    "category": {
                        "type": "string",
                        "enum": KINDS.iter().copied().chain(std::iter::once("all")).collect::<Vec<_>>(),
                        "default": "all",
                        "description": "Restrict results to one kind of API item."
                    },
                    "headless_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Drop operators whose poll() fails in this headless session. Non-operator items are unaffected because they have no poll()."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": 20,
                        "description": "Maximum number of ranked matches to return."
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "category": {"type": "string", "description": "Category filter used for this search ('all' when unrestricted)."},
                    "total_matches": {"type": "integer", "description": "Matches before limit is applied."},
                    "index_build_ms": {"type": "number", "description": "Milliseconds spent building the index during this call (0 when cached)."},
                    "index_cached": {"type": "boolean"},
                    "blender_version": {"type": "string", "description": "Blender version whose API was indexed."},
                    "items": {"type": "array", "items": search_item_schema()}
                },
                "required": ["query", "category", "total_matches", "index_build_ms", "index_cached", "blender_version", "items"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"query": "Principled"}),
                    note: "Find the Principled BSDF shader node".into()
                },
                CommandExample {
                    params: json!({"query": "Displace", "category": "modifier"}),
                    note: "Find the Displace modifier".into()
                },
                CommandExample {
                    params: json!({"query": "cube", "category": "operator", "headless_only": true}),
                    note: "Find headless-safe cube operators".into()
                },
                CommandExample {
                    params: json!({"query": "subdivide", "category": "geometry_node", "limit": 5}),
                    note: "Find geometry nodes that subdivide meshes".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "schema.describe".into(),
            category: "schema".into(),
            summary: "Describe one RNA struct, operator, node type, modifier or constraint: properties, types, enum values and ranges. Use schema.search first to find the id.".into(),
            description: "Returns the exact typed schema for one API item. Structs, modifiers and constraints return their full property list (type, subtype, readonly, animatable, min/max, enum values, fixed pointer type, whether inherited) and functions. Operators return every parameter with type, default, enum and min/max plus headless_safe/poll_error. Node types return dynamically instantiated input/output sockets with identifiers and default values. The kind is auto-detected from the id unless kind is given explicitly. Unknown ids return NOT_FOUND with close matches so an agent can recover without guessing.".into(),
            when_to_use: "Use after schema.search to learn exact property names, enum choices, ranges and socket names before rna.set, ops.call or nodegraph.apply. Prefer this over trial-and-error calls that fail validation.".into(),
            side_effects: "None; reads the cached oracle index and instantiates a temporary node for socket inspection.".into(),
            cost_hint: "Cheap once the index is built.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "RNA struct identifier, operator id ('mesh.primitive_cube_add'), node class name ('ShaderNodeBsdfPrincipled') or modifier/constraint name."
                    },
                    "kind": {
                        "type": "string",
                        "enum": KINDS,
                        "description": "Optional explicit kind; auto-detected when omitted."
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": KINDS},
                    "id": {"type": "string"},
                    "name": {"type": "string"},
                    "description": {"type": "string"},
                    "blender_version": {"type": "string"},
                    "base": {"type": ["string", "null"], "description": "Base RNA struct for structs/modifiers/constraints."},
                    "properties": {"type": "array", "items": property_schema()},
                    "functions": {"type": "array", "items": function_schema()},
                    "parameters": {"type": "array", "items": property_schema(), "description": "Operator parameters with defaults and enum choices."},
                    "headless_safe": {"type": "boolean"},
                    "poll_error": {"type": ["string", "null"]},
                    "inputs": {"type": "array", "items": socket_schema()},
                    "outputs": {"type": "array", "items": socket_schema()}
                },
                "required": ["kind", "id", "name"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"id": "ShaderNodeBsdfPrincipled"}),
                    note: "List Principled BSDF sockets and default values".into()
                },
                CommandExample {
                    params: json!({"id": "DisplaceModifier", "kind": "modifier"}),
                    note: "Show every Displace modifier property".into()
                },
                CommandExample {
                    params: json!({"id": "mesh.primitive_cube_add"}),
                    note: "Show operator parameters and headless safety".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
