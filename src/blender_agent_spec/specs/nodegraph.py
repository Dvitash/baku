"""Declarative node-graph command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

_TARGET_TYPES = ["material", "world", "node_group", "compositor", "geometry_nodes"]

_SOCKET_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "identifier": {"type": "string"},
        "type": {"type": "string"},
        "linked": {"type": "boolean"},
        "enabled": {"type": "boolean"},
        "is_multi_input": {"type": "boolean"},
        "default_value": {},
    },
    "required": ["name", "identifier", "type", "linked", "enabled"],
}

_INTERFACE_SOCKET_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "identifier": {"type": "string"},
        "in_out": {"type": "string", "enum": ["INPUT", "OUTPUT"]},
        "socket_type": {"type": "string"},
        "default_value": {},
        "min_value": {},
        "max_value": {},
        "description": {"type": "string"},
    },
    "required": ["name", "identifier", "in_out", "socket_type"],
}

_NODE_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {"type": "string"},
        "type": {"type": "string"},
        "label": {"type": "string"},
        "location": {
            "type": "array",
            "items": {"type": "number"},
            "minItems": 2,
            "maxItems": 2,
        },
        "mute": {"type": "boolean"},
        "props": {"type": "object"},
        "inputs": {"type": "array", "items": _SOCKET_SCHEMA},
        "outputs": {"type": "array", "items": _SOCKET_SCHEMA},
    },
    "required": ["name", "type", "label", "location", "mute", "props", "inputs", "outputs"],
}

_LINK_SCHEMA = {
    "type": "object",
    "properties": {
        "from": {},
        "to": {},
        "from_node": {"type": "string"},
        "from_socket": {},
        "to_node": {"type": "string"},
        "to_socket": {},
    },
}

_GRAPH_NODE_SCHEMA = {
    "type": "object",
    "properties": {
        "id": {"type": "string"},
        "name": {"type": "string"},
        "type": {"type": "string"},
        "label": {"type": "string"},
        "location": {
            "type": "array",
            "items": {"type": "number"},
            "minItems": 2,
            "maxItems": 2,
        },
        "mute": {"type": "boolean"},
        "props": {"type": "object"},
        "inputs": {"type": "object"},
    },
}

_GRAPH_INTERFACE_SCHEMA = {
    "type": "object",
    "properties": {
        "name": {"type": "string", "minLength": 1},
        "in_out": {"type": "string", "enum": ["INPUT", "OUTPUT"]},
        "socket_type": {"type": "string", "minLength": 1},
        "default": {},
        "min": {},
        "max": {},
        "description": {"type": "string"},
    },
    "required": ["name", "in_out", "socket_type"],
}

_TARGET_PROPERTIES = {
    "target_type": {
        "type": "string",
        "enum": _TARGET_TYPES,
        "description": (
            "Node tree to inspect/apply: 'material' (bpy.data.materials), 'world' "
            "(bpy.data.worlds or the active scene world), 'node_group' "
            "(bpy.data.node_groups), 'compositor' (the scene compositing node group), "
            "or 'geometry_nodes' (the NODES modifier on an object)."
        ),
    },
    "target": {
        "type": "string",
        "minLength": 1,
        "description": (
            "Datablock name: material name, world name, node-group name, compositor "
            "node-group name, or object name for geometry_nodes. Optional for 'world' "
            "(defaults to the active scene world) and 'compositor' (defaults to the "
            "scene compositing node group)."
        ),
    },
    "modifier": {
        "type": "string",
        "minLength": 1,
        "description": (
            "geometry_nodes only: name of the NODES modifier. When omitted, the first "
            "NODES modifier on the object is used."
        ),
    },
}

_GRAPH_RESULT_PROPERTIES = {
    "target_type": {"type": "string"},
    "target": {"type": "string"},
    "node_tree": {"type": "string"},
    "node_tree_type": {"type": "string"},
    "object": {"type": "string"},
    "modifier": {"type": "string"},
    "nodes": {"type": "array", "items": _NODE_SCHEMA},
    "links": {"type": "array", "items": _LINK_SCHEMA},
    "interface": {"type": "array", "items": _INTERFACE_SOCKET_SCHEMA},
    "node_count": {"type": "integer"},
    "link_count": {"type": "integer"},
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="nodegraph.inspect",
        category="nodegraph",
        summary="Dump nodes, sockets, properties, and links of a node tree.",
        description=(
            "Reads a shader, world, reusable node-group, compositor, or geometry-nodes "
            "node tree and returns a compact JSON snapshot. Every node reports its "
            "bl_idname (type), label, canvas location, non-UI RNA properties, and its "
            "input/output sockets with identifiers, linked state, enabled state, and "
            "serialized default values. Links are reported as "
            "{from_node, from_socket, to_node, to_socket} (identifiers are included "
            "too). The tree interface (group input/output sockets) is included for "
            "node groups. Use the returned names and socket identifiers to drive "
            "nodegraph.apply without guessing."
        ),
        params_schema={
            "type": "object",
            "properties": dict(_TARGET_PROPERTIES),
            "required": ["target_type"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": dict(_GRAPH_RESULT_PROPERTIES),
            "required": [
                "target_type",
                "target",
                "node_tree",
                "node_tree_type",
                "nodes",
                "links",
                "interface",
                "node_count",
                "link_count",
            ],
        },
        examples=[
            {
                "params": {"target_type": "material", "target": "ClayMat"},
                "note": "Inspect the ClayMat shader graph",
            },
            {
                "params": {
                    "target_type": "geometry_nodes",
                    "target": "HeroHead",
                    "modifier": "GeoNodes",
                },
                "note": "Inspect the geometry-nodes graph on one object",
            },
            {
                "params": {"target_type": "compositor"},
                "note": "Inspect the active scene compositor graph",
            },
        ],
        mutating=False,
    ),
    CommandSpec(
        name="nodegraph.apply",
        category="nodegraph",
        summary="Declaratively build or patch a shader, world, group, compositor, or GeoNodes graph.",
        description=(
            "Applies a declarative graph spec to one of five targets. In 'replace' "
            "mode (default) the existing nodes are cleared and rebuilt; in 'patch' "
            "mode named nodes are created or updated in place and existing nodes and "
            "links are kept. Each node spec is {name|id, type, label?, location?, "
            "mute?, props?, inputs?}. props are non-UI RNA settings such as "
            "operation, blend_type, data_type, noise_dimensions, etc. inputs maps a "
            "socket name, identifier, or index to a scalar/array default value; "
            "{\"value\": 0.5, \"index\": 1} sets one component of an array socket. "
            "Links accept {from: \"Node.Socket\", to: \"Node.Socket\"} string form "
            "(the node name is matched as the longest prefix, so names containing "
            "dots such as \"Math.001\" work), [node, socket] pairs, or explicit "
            "{from_node, from_socket, to_node, to_socket}. Socket names are resolved "
            "against the live instantiated node; typos raise VALIDATION_ERROR with "
            "the valid socket names. Creating a missing material/world, node_group "
            "(with node_group_type) or compositor group is supported; geometry_nodes "
            "requires an existing NODES modifier (its node group is created if unset). "
            "For node_group, geometry_nodes, and compositor targets an optional "
            "interface list creates or updates group input/output sockets before "
            "nodes are built, so NodeGroupInput/Output nodes expose them immediately."
        ),
        params_schema={
            "type": "object",
            "properties": {
                **_TARGET_PROPERTIES,
                "node_group_type": {
                    "type": "string",
                    "description": (
                        "node_group only: NodeTree bl_idname used when creating a "
                        "missing node group (ShaderNodeTree, GeometryNodeTree, "
                        "CompositorNodeTree, or TextureNodeTree). Default ShaderNodeTree."
                    ),
                },
                "mode": {
                    "type": "string",
                    "enum": ["replace", "patch"],
                    "description": (
                        "replace (default) clears all existing nodes and rebuilds; "
                        "patch creates/updates named nodes and keeps unrelated nodes/links."
                    ),
                },
                "nodes": {
                    "type": "array",
                    "items": _GRAPH_NODE_SCHEMA,
                    "description": "Nodes to create or update, in order.",
                },
                "links": {
                    "type": "array",
                    "items": _LINK_SCHEMA,
                    "description": "Links to create after all nodes exist.",
                },
                "interface": {
                    "type": "array",
                    "items": _GRAPH_INTERFACE_SCHEMA,
                    "description": (
                        "Group interface sockets for node_group, geometry_nodes, and "
                        "compositor trees. With mode=replace the interface is rebuilt; "
                        "with mode=patch missing sockets are added and matches updated."
                    ),
                },
            },
            "required": ["target_type"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                **_GRAPH_RESULT_PROPERTIES,
                "mode": {"type": "string"},
                "created_nodes": {"type": "array", "items": {"type": "string"}},
                "updated_nodes": {"type": "array", "items": {"type": "string"}},
                "removed_nodes": {"type": "integer"},
            },
            "required": [
                "target_type",
                "target",
                "node_tree",
                "node_tree_type",
                "mode",
                "nodes",
                "links",
                "interface",
                "node_count",
                "link_count",
                "created_nodes",
                "updated_nodes",
                "removed_nodes",
            ],
        },
        examples=[
            {
                "params": {
                    "target_type": "material",
                    "target": "ClayMat",
                    "mode": "replace",
                    "nodes": [
                        {"name": "TexCoord", "type": "ShaderNodeTexCoord"},
                        {
                            "name": "Noise",
                            "type": "ShaderNodeTexNoise",
                            "inputs": {"Scale": 12.0, "Detail": 6.0},
                        },
                        {
                            "name": "Principled",
                            "type": "ShaderNodeBsdfPrincipled",
                            "inputs": {"Roughness": 0.7},
                        },
                        {"name": "Output", "type": "ShaderNodeOutputMaterial"},
                    ],
                    "links": [
                        {"from": "TexCoord.Generated", "to": "Noise.Vector"},
                        {"from": "Principled.BSDF", "to": "Output.Surface"},
                    ],
                },
                "note": "Rebuild a simple shader graph",
            },
            {
                "params": {
                    "target_type": "material",
                    "target": "ClayMat",
                    "mode": "patch",
                    "nodes": [
                        {
                            "name": "Noise",
                            "type": "ShaderNodeTexNoise",
                            "inputs": {"Scale": 28.0},
                        }
                    ],
                },
                "note": "Patch one socket value without disturbing links",
            },
            {
                "params": {
                    "target_type": "node_group",
                    "target": "ClaySurface",
                    "node_group_type": "ShaderNodeTree",
                    "interface": [
                        {"name": "Scale", "in_out": "INPUT", "socket_type": "NodeSocketFloat"}
                    ],
                    "nodes": [
                        {"name": "Group Input", "type": "NodeGroupInput"},
                        {"name": "Group Output", "type": "NodeGroupOutput"},
                    ],
                    "links": [],
                },
                "note": "Create a reusable shader group with a typed interface",
            },
        ],
        mutating=True,
    ),
]
