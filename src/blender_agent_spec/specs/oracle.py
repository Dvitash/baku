"""RNA, operator, and live node-socket search oracle command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

# Kinds returned by the oracle. "struct" covers plain bpy.types RNA structs.
KINDS = [
    "struct",
    "operator",
    "shader_node",
    "geometry_node",
    "compositor_node",
    "function_node",
    "modifier",
    "constraint",
]

_PROPERTY_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "type": {"type": "string", "description": "RNA property type (FLOAT, INT, ENUM, POINTER, ...)"},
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
        "fixed_type": {"type": ["string", "null"]},
    },
}

_FUNCTION_SCHEMA = {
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
                    "output": {"type": "boolean"},
                },
            },
        },
    },
}

_SOCKET_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "identifier": {"type": "string"},
        "type": {"type": "string"},
        "default_value": {},
        "is_multi_input": {"type": "boolean"},
        "enabled": {"type": "boolean"},
        "is_unavailable": {"type": "boolean"},
    },
}

_SEARCH_ITEM_SCHEMA = {
    "type": "object",
    "properties": {
        "kind": {"type": "string", "enum": KINDS},
        "id": {"type": "string", "description": "RNA identifier, operator id, or bpy.types node class name."},
        "name": {"type": "string", "description": "Human-readable label."},
        "description": {"type": "string"},
        "headless_safe": {
            "type": "boolean",
            "description": "Operator only: whether op.poll() succeeded in this headless session.",
        },
        "sockets_preview": {
            "type": "object",
            "properties": {
                "inputs": {"type": "array", "items": {"type": "string"}},
                "outputs": {"type": "array", "items": {"type": "string"}},
            },
        },
    },
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="schema.search",
        category="schema",
        summary="Search all RNA structs, operators, node types, modifiers and constraints.",
        description=(
            "Searches a lazily-built, per-session cached index of the live Blender API: every "
            "bpy.types RNA struct, every bpy.ops operator (tagged with headless_safe from "
            "op.poll()), every instantiable Shader/Geometry/Compositor/Function node type with "
            "its live socket names, plus all modifiers and constraints. Matches are ranked "
            "(exact id > id prefix > name prefix > substring > description) and returned "
            "compactly. The index is built once on the first call and reused for the rest of "
            "the daemon's life, so index_build_ms is 0 on cached calls and index_cached is true."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Case-insensitive search text. Multiple words must all match.",
                },
                "category": {
                    "type": "string",
                    "enum": ["all", *KINDS],
                    "default": "all",
                    "description": "Restrict results to one kind of API item.",
                },
                "headless_only": {
                    "type": "boolean",
                    "default": False,
                    "description": (
                        "Drop operators whose poll() fails in this headless session. "
                        "Non-operator items are unaffected because they have no poll()."
                    ),
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "default": 20,
                    "description": "Maximum number of ranked matches to return.",
                },
            },
            "required": ["query"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "total_matches": {"type": "integer", "description": "Matches before limit is applied."},
                "index_build_ms": {
                    "type": "number",
                    "description": "Milliseconds spent building the index during this call (0 when cached).",
                },
                "index_cached": {"type": "boolean"},
                "items": {"type": "array", "items": _SEARCH_ITEM_SCHEMA},
            },
            "required": ["query", "total_matches", "index_build_ms", "items"],
        },
        examples=[
            {
                "params": {"query": "Principled"},
                "note": "Find the Principled BSDF shader node",
            },
            {
                "params": {"query": "Displace", "category": "modifier"},
                "note": "Find the Displace modifier",
            },
            {
                "params": {"query": "cube", "category": "operator", "headless_only": True},
                "note": "Find headless-safe cube operators",
            },
            {
                "params": {"query": "subdivide", "category": "geometry_node", "limit": 5},
                "note": "Find geometry nodes that subdivide meshes",
            },
        ],
        mutating=False,
    ),
    CommandSpec(
        name="schema.describe",
        category="schema",
        summary="Describe one RNA struct, operator, node type, modifier or constraint in detail.",
        description=(
            "Returns the exact typed schema for one API item. Structs, modifiers and "
            "constraints return their full property list (type, subtype, readonly, animatable, "
            "min/max, enum values, fixed pointer type, whether inherited) and functions. "
            "Operators return every parameter with type, default, enum and min/max plus "
            "headless_safe/poll_error. Node types return dynamically instantiated input/output "
            "sockets with identifiers and default values. The kind is auto-detected from the id "
            "unless kind is given explicitly. Unknown ids return NOT_FOUND with close matches."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "RNA struct identifier, operator id ('mesh.primitive_cube_add'), node "
                        "class name ('ShaderNodeBsdfPrincipled') or modifier/constraint name."
                    ),
                },
                "kind": {
                    "type": "string",
                    "enum": KINDS,
                    "description": "Optional explicit kind; auto-detected when omitted.",
                },
            },
            "required": ["id"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": KINDS},
                "id": {"type": "string"},
                "name": {"type": "string"},
                "description": {"type": "string"},
                "blender_version": {"type": "string"},
                "base": {
                    "type": ["string", "null"],
                    "description": "Base RNA struct for structs/modifiers/constraints.",
                },
                "properties": {"type": "array", "items": _PROPERTY_SCHEMA},
                "functions": {"type": "array", "items": _FUNCTION_SCHEMA},
                "parameters": {
                    "type": "array",
                    "items": _PROPERTY_SCHEMA,
                    "description": "Operator parameters with defaults and enum choices.",
                },
                "headless_safe": {"type": "boolean"},
                "poll_error": {"type": ["string", "null"]},
                "inputs": {"type": "array", "items": _SOCKET_SCHEMA},
                "outputs": {"type": "array", "items": _SOCKET_SCHEMA},
            },
            "required": ["kind", "id", "name"],
        },
        examples=[
            {
                "params": {"id": "ShaderNodeBsdfPrincipled"},
                "note": "List Principled BSDF sockets and default values",
            },
            {
                "params": {"id": "DisplaceModifier", "kind": "modifier"},
                "note": "Show every Displace modifier property",
            },
            {
                "params": {"id": "mesh.primitive_cube_add"},
                "note": "Show operator parameters and headless safety",
            },
            {
                "params": {"id": "GeometryNodeSetPosition"},
                "note": "Show geometry node input sockets",
            },
        ],
        mutating=False,
    ),
]
