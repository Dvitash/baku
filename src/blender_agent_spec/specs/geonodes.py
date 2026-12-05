"""Geometry-node graph command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

# Shared JSON Schema fragments for declarative node/interface/link descriptions.
_SOCKET_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {"type": "string", "minLength": 1},
        "socket_type": {
            "type": "string",
            "description": (
                "Blender interface socket type, e.g. NodeSocketGeometry, NodeSocketFloat, "
                "NodeSocketInt, NodeSocketVector, NodeSocketColor, NodeSocketBool."
            ),
        },
        "description": {"type": "string"},
        "default": {"description": "Default value for this group socket."},
        "min": {"type": "number"},
        "max": {"type": "number"},
        "subtype": {
            "type": "string",
            "description": "Optional socket subtype such as DISTANCE, ANGLE, FACTOR or TRANSLATION.",
        },
    },
    "required": ["name"],
    "additionalProperties": False,
}

_NODE_SCHEMA = {
    "type": "object",
    "properties": {
        "id": {"type": "string", "minLength": 1},
        "name": {"type": "string", "minLength": 1},
        "type": {
            "type": "string",
            "minLength": 1,
            "description": "Blender node bl_idname, e.g. GeometryNodeSetPosition or ShaderNodeCombineXYZ.",
        },
        "label": {"type": "string"},
        "location": {
            "type": "array",
            "items": {"type": "number"},
            "minItems": 2,
            "maxItems": 2,
        },
        "props": {
            "type": "object",
            "description": "Node RNA properties such as operation/domain/mode/data_type.",
            "additionalProperties": True,
        },
        "inputs": {
            "type": "object",
            "description": "Input socket default values keyed by socket name or index.",
            "additionalProperties": True,
        },
    },
    "required": ["type"],
    "additionalProperties": False,
}

_ENDPOINT = {
    "anyOf": [
        {"type": "string", "minLength": 3},
        {
            "type": "array",
            "minItems": 2,
            "maxItems": 2,
            "items": {"anyOf": [{"type": "string"}, {"type": "integer"}]},
        },
    ]
}

_LINK_SCHEMA = {
    "type": "object",
    "properties": {
        "from": _ENDPOINT,
        "to": _ENDPOINT,
        "from_node": {"type": "string"},
        "from_socket": {"anyOf": [{"type": "string"}, {"type": "integer"}]},
        "to_node": {"type": "string"},
        "to_socket": {"anyOf": [{"type": "string"}, {"type": "integer"}]},
    },
    "additionalProperties": False,
}

_INTERFACE_INPUT_RESULT = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "identifier": {"type": "string"},
        "socket_type": {"type": "string"},
        "description": {"type": "string"},
        "default": {},
        "value": {},
        "min": {"type": ["number", "null"]},
        "max": {"type": ["number", "null"]},
        "subtype": {"type": "string"},
        "hide_in_modifier": {"type": "boolean"},
    },
}

_INTERFACE_OUTPUT_RESULT = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "identifier": {"type": "string"},
        "socket_type": {"type": "string"},
        "description": {"type": "string"},
        "default": {},
        "subtype": {"type": "string"},
    },
}

_SOCKET_INFO = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "identifier": {"type": "string"},
        "type": {"type": "string"},
        "socket_type": {"type": "string"},
        "default": {},
        "linked": {"type": "boolean"},
        "link_from": {
            "anyOf": [
                {"type": "null"},
                {
                    "type": "object",
                    "properties": {
                        "node": {"type": "string"},
                        "socket": {"type": "string"},
                    },
                },
            ]
        },
    },
}

_NODE_INFO = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "type": {"type": "string"},
        "label": {"type": "string"},
        "location": {"type": "array", "items": {"type": "number"}},
        "mute": {"type": "boolean"},
        "hide": {"type": "boolean"},
        "props": {"type": "object"},
        "inputs": {"type": "array", "items": _SOCKET_INFO},
        "outputs": {"type": "array", "items": _SOCKET_INFO},
    },
}

_LINK_INFO = {
    "type": "object",
    "properties": {
        "from_node": {"type": "string"},
        "from_socket": {"type": "string"},
        "from_identifier": {"type": "string"},
        "to_node": {"type": "string"},
        "to_socket": {"type": "string"},
        "to_identifier": {"type": "string"},
    },
}

_EVALUATED = {
    "type": ["object", "null"],
    "properties": {
        "vertex_count": {"type": "integer"},
        "face_count": {"type": "integer"},
        "world_bbox": {
            "type": ["object", "null"],
            "properties": {
                "min": {"type": "array", "items": {"type": "number"}},
                "max": {"type": "array", "items": {"type": "number"}},
                "center": {"type": "array", "items": {"type": "number"}},
                "dimensions": {"type": "array", "items": {"type": "number"}},
            },
        },
    },
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="geonodes.apply",
        category="geonodes",
        summary="Create or update a Geometry Nodes modifier and its node tree.",
        description=(
            "Builds a GeometryNodeTree declaratively and attaches it to an object through a "
            "NODES modifier. Interface sockets are created with nt.interface.new_socket(); "
            "nodes and links use the same compact format as nodegraph.apply. NodeGroupInput and "
            "NodeGroupOutput are created automatically (and a single unlinked geometry node is "
            "auto-wired when links are omitted). Modifier input values are addressed by "
            "human-readable interface socket name and resolved to the Blender identifier "
            "(Socket_N) automatically. In 'replace' mode a supplied nodes list rebuilds the "
            "graph; omitted sections are left untouched so a follow-up apply can change only "
            "input_values."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string", "minLength": 1},
                "group_name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "GeometryNodeTree name. Reuses an existing group of that name.",
                },
                "modifier": {
                    "type": "string",
                    "minLength": 1,
                    "description": "NODES modifier name. Defaults to the existing NODES modifier or 'GeometryNodes'.",
                },
                "mode": {
                    "type": "string",
                    "enum": ["replace", "patch"],
                    "description": "replace rebuilds supplied nodes/links; patch upserts them.",
                },
                "interface_inputs": {
                    "type": "array",
                    "items": _SOCKET_SCHEMA,
                    "description": "Declarative group input sockets (defaults/min/max included).",
                },
                "interface_outputs": {
                    "type": "array",
                    "items": _SOCKET_SCHEMA,
                    "description": "Declarative group output sockets.",
                },
                "nodes": {"type": "array", "items": _NODE_SCHEMA},
                "links": {"type": "array", "items": _LINK_SCHEMA},
                "input_values": {
                    "type": "object",
                    "description": "Modifier input values keyed by interface socket name or identifier.",
                    "additionalProperties": True,
                },
                "show_viewport": {"type": "boolean"},
                "show_render": {"type": "boolean"},
            },
            "required": ["object"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "object_type": {"type": "string"},
                "modifier": {"type": "string"},
                "node_group": {"type": "string"},
                "mode": {"type": "string"},
                "nodes": {"type": "integer"},
                "links": {"type": "integer"},
                "interface_inputs": {"type": "array", "items": _INTERFACE_INPUT_RESULT},
                "interface_outputs": {"type": "array", "items": _INTERFACE_OUTPUT_RESULT},
                "input_values": {"type": "object"},
            },
            "required": [
                "object",
                "modifier",
                "node_group",
                "nodes",
                "links",
                "interface_inputs",
                "interface_outputs",
                "input_values",
            ],
        },
        examples=[
            {
                "params": {
                    "object": "Cube",
                    "group_name": "Cube_GN",
                    "interface_inputs": [
                        {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
                        {
                            "name": "Z Offset",
                            "socket_type": "NodeSocketFloat",
                            "default": 0.0,
                            "min": -2.0,
                            "max": 2.0,
                        },
                    ],
                    "interface_outputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}],
                    "nodes": [
                        {"name": "Combine", "type": "ShaderNodeCombineXYZ"},
                        {"name": "Set Position", "type": "GeometryNodeSetPosition"},
                    ],
                    "links": [
                        {"from": "Group Input.Geometry", "to": "Set Position.Geometry"},
                        {"from": "Group Input.Z Offset", "to": "Combine.Z"},
                        {"from": "Combine.Vector", "to": "Set Position.Offset"},
                        {"from": "Set Position.Geometry", "to": "Group Output.Geometry"},
                    ],
                    "input_values": {"Z Offset": 0.4},
                },
                "note": "Lift incoming geometry by a modifier-controlled Z offset",
            },
            {
                "params": {"object": "Cube", "input_values": {"Z Offset": 1.2}},
                "note": "Update only a modifier input on the existing graph",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="geonodes.inspect",
        category="geonodes",
        summary="Inspect a Geometry Nodes modifier, its interface, nodes and links.",
        description=(
            "Returns the NODES modifier name/group, every group interface socket with its Blender "
            "identifier plus current modifier value, the full node list (type, props, socket "
            "defaults and links), all graph links, and optionally the evaluated vertex/face "
            "counts and world bounding box so geometry-node effects can be verified directly."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string", "minLength": 1},
                "modifier": {
                    "type": "string",
                    "minLength": 1,
                    "description": "NODES modifier name. Defaults to the first NODES modifier.",
                },
                "evaluate": {
                    "type": "boolean",
                    "description": "Evaluate the depsgraph and include evaluated geometry stats (default true).",
                },
            },
            "required": ["object"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "object_type": {"type": "string"},
                "modifier": {"type": "string"},
                "modifier_type": {"type": "string"},
                "node_group": {"type": "string"},
                "show_viewport": {"type": "boolean"},
                "show_render": {"type": "boolean"},
                "interface_inputs": {"type": "array", "items": _INTERFACE_INPUT_RESULT},
                "interface_outputs": {"type": "array", "items": _INTERFACE_OUTPUT_RESULT},
                "input_values": {"type": "object"},
                "nodes": {"type": "array", "items": _NODE_INFO},
                "links": {"type": "array", "items": _LINK_INFO},
                "evaluated": _EVALUATED,
            },
            "required": [
                "object",
                "modifier",
                "node_group",
                "interface_inputs",
                "interface_outputs",
                "nodes",
                "links",
            ],
        },
        examples=[
            {"params": {"object": "Cube"}, "note": "Dump the Cube's full geometry-node graph"},
            {
                "params": {"object": "Cube", "modifier": "GeometryNodes", "evaluate": False},
                "note": "Inspect structure without evaluating geometry",
            },
        ],
        mutating=False,
    ),
]
