use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn interface_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Human-readable interface socket name."},
            "identifier": {"type": "string", "description": "Blender's stable identifier, normally Socket_N."},
            "socket_type": {"type": "string", "description": "NodeSocket type, e.g. NodeSocketGeometry or NodeSocketFloat."},
            "description": {"type": "string"},
            "default": {"description": "Default value declared on the interface socket."},
            "value": {"description": "Current value on the modifier instance."},
            "min": {"type": ["number", "null"]},
            "max": {"type": ["number", "null"]},
            "subtype": {"type": "string", "description": "Optional subtype such as DISTANCE, ANGLE or FACTOR."},
            "hide_in_modifier": {"type": "boolean", "description": "True when the socket is hidden in the modifier UI."}
        }
    })
}

fn interface_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "identifier": {"type": "string"},
            "socket_type": {"type": "string"},
            "description": {"type": "string"},
            "default": {},
            "subtype": {"type": "string"}
        }
    })
}

fn socket_info_schema() -> Value {
    json!({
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
                            "socket": {"type": "string"}
                        },
                        "required": ["node", "socket"]
                    }
                ]
            }
        }
    })
}

fn node_info_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string", "description": "Node bl_idname, e.g. GeometryNodeSetPosition."},
            "label": {"type": "string"},
            "location": {"type": "array", "items": {"type": "number"}, "description": "Node canvas position [x, y]."},
            "mute": {"type": "boolean"},
            "hide": {"type": "boolean"},
            "props": {"type": "object", "description": "Non-UI RNA node properties."},
            "inputs": {"type": "array", "items": socket_info_schema()},
            "outputs": {"type": "array", "items": socket_info_schema()}
        }
    })
}

fn link_info_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "from_node": {"type": "string"},
            "from_socket": {"type": "string"},
            "from_identifier": {"type": "string"},
            "to_node": {"type": "string"},
            "to_socket": {"type": "string"},
            "to_identifier": {"type": "string"}
        }
    })
}

fn evaluated_schema() -> Value {
    json!({
        "type": ["object", "null"],
        "description": "Evaluated geometry statistics, or null when evaluate=false.",
        "properties": {
            "vertex_count": {"type": "integer", "minimum": 0},
            "face_count": {"type": "integer", "minimum": 0},
            "world_bbox": {
                "type": ["object", "null"],
                "properties": {
                    "min": {"type": "array", "items": {"type": "number"}},
                    "max": {"type": "array", "items": {"type": "number"}},
                    "center": {"type": "array", "items": {"type": "number"}},
                    "dimensions": {"type": "array", "items": {"type": "number"}}
                }
            }
        }
    })
}

fn apply_interface_socket_schema() -> Value {
    json!({
        "type": "object",
        "description": "One group interface socket to create or update on the geometry-nodes tree.",
        "properties": {
            "name": {"type": "string", "minLength": 1, "description": "Display name; also the key accepted by input_values."},
            "socket_type": {
                "type": "string",
                "description": "Blender interface socket type, e.g. NodeSocketGeometry, NodeSocketFloat, NodeSocketInt, NodeSocketVector, NodeSocketColor or NodeSocketBool. Defaults to NodeSocketFloat for inputs and NodeSocketGeometry for outputs."
            },
            "description": {"type": "string"},
            "default": {"description": "Default value for this group socket."},
            "min": {"type": "number"},
            "max": {"type": "number"},
            "subtype": {"type": "string", "description": "Optional socket subtype such as DISTANCE, ANGLE, FACTOR or TRANSLATION."}
        },
        "required": ["name"],
        "additionalProperties": false
    })
}

fn apply_node_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "minLength": 1, "description": "Optional stable id for later references."},
            "name": {"type": "string", "minLength": 1, "description": "Node name used by links and patch updates."},
            "type": {
                "type": "string",
                "minLength": 1,
                "description": "Blender node bl_idname, e.g. GeometryNodeSetPosition or ShaderNodeCombineXYZ."
            },
            "label": {"type": "string"},
            "location": {
                "type": "array",
                "items": {"type": "number"},
                "minItems": 2,
                "maxItems": 2,
                "description": "Canvas position [x, y] in node-editor units."
            },
            "props": {
                "type": "object",
                "description": "Node RNA properties such as operation, domain, mode or data_type."
            },
            "inputs": {
                "type": "object",
                "description": "Input socket default values keyed by socket name or index."
            }
        },
        "required": ["type"],
        "additionalProperties": false
    })
}

fn endpoint_schema(description: &str) -> Value {
    json!({
        "anyOf": [
            {"type": "string", "minLength": 3},
            {
                "type": "array",
                "minItems": 2,
                "maxItems": 2,
                "items": {"anyOf": [{"type": "string"}, {"type": "integer"}]}
            }
        ],
        "description": description
    })
}

fn apply_link_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "from": endpoint_schema("Source endpoint: 'NodeName.SocketName' string form or [node, socket]."),
            "to": endpoint_schema("Destination endpoint: 'NodeName.SocketName' string form or [node, socket]."),
            "from_node": {"type": "string", "description": "Source node name or id."},
            "from_socket": {"anyOf": [{"type": "string"}, {"type": "integer"}], "description": "Source socket name, identifier or index."},
            "to_node": {"type": "string", "description": "Destination node name or id."},
            "to_socket": {"anyOf": [{"type": "string"}, {"type": "integer"}], "description": "Destination socket name, identifier or index."}
        },
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "geonodes.apply".into(),
            category: "geonodes".into(),
            summary: "Create or update a Geometry Nodes modifier, its node tree and its exposed input values. Use nodegraph.apply for raw node-tree edits and modifier.add for built-in modifiers.".into(),
            description: (
                "Builds a GeometryNodeTree declaratively and attaches it to an object through a NODES \
                 modifier. Interface sockets are created with the group interface API; nodes and links use \
                 the same compact format as nodegraph.apply. NodeGroupInput and NodeGroupOutput are created \
                 automatically, and a single unlinked geometry node is auto-wired when links are omitted. \
                 Modifier input values are addressed by human-readable interface socket name and resolved to \
                 the Blender identifier (Socket_N) automatically. In 'replace' mode a supplied nodes list \
                 rebuilds the graph; omitted sections are left untouched, so a follow-up apply can change \
                 only input_values without rebuilding nodes."
            ).into(),
            when_to_use: (
                "Use for procedural, modifier-driven geometry with exposed inputs (scatter, displacement, \
                 parametric shapes). Use nodegraph.apply for geometry-nodes graphs addressed as raw node \
                 trees, and modifier.add when a built-in modifier is enough."
            ).into(),
            side_effects: (
                "Creates or mutates the NODES modifier, its node group and the object's evaluated geometry. \
                 replace mode discards the supplied tree's existing nodes and links. Changing interface \
                 sockets invalidates modifier inputs that referenced removed sockets."
            ).into(),
            cost_hint: "Cheap to build; the next evaluation can be heavy for scatter or simulation graphs.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Object that receives the geometry-nodes modifier."},
                    "group_name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "GeometryNodeTree name. Reuses an existing group with that name."
                    },
                    "modifier": {
                        "type": "string",
                        "minLength": 1,
                        "description": "NODES modifier name. Defaults to the existing NODES modifier or 'GeometryNodes'."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["replace", "patch"],
                        "description": "replace (default) rebuilds supplied nodes/links; patch creates or updates them and keeps the rest."
                    },
                    "interface_inputs": {
                        "type": "array",
                        "items": apply_interface_socket_schema(),
                        "description": "Declarative group input sockets, including defaults, min and max."
                    },
                    "interface_outputs": {
                        "type": "array",
                        "items": apply_interface_socket_schema(),
                        "description": "Declarative group output sockets."
                    },
                    "nodes": {
                        "type": "array",
                        "items": apply_node_schema(),
                        "description": "Nodes to create or update."
                    },
                    "links": {
                        "type": "array",
                        "items": apply_link_schema(),
                        "description": "Links to create after the nodes exist."
                    },
                    "input_values": {
                        "type": "object",
                        "description": "Modifier input values keyed by interface socket name or identifier; applied to the live modifier instance.",
                        "additionalProperties": true
                    },
                    "show_viewport": {"type": "boolean", "default": true, "description": "Evaluate the modifier in the viewport/depsgraph (default true)."},
                    "show_render": {"type": "boolean", "default": true, "description": "Evaluate the modifier when rendering (default true)."}
                },
                "required": ["object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "object_type": {"type": "string"},
                    "modifier": {"type": "string"},
                    "node_group": {"type": "string"},
                    "mode": {"type": "string", "enum": ["replace", "patch"]},
                    "nodes": {"type": "integer", "minimum": 0, "description": "Node count in the group after the apply."},
                    "links": {"type": "integer", "minimum": 0, "description": "Link count in the group after the apply."},
                    "interface_inputs": {"type": "array", "items": interface_input_schema()},
                    "interface_outputs": {"type": "array", "items": interface_output_schema()},
                    "input_values": {"type": "object", "description": "Current modifier input values keyed by socket name."}
                },
                "required": ["object", "modifier", "node_group", "nodes", "links", "interface_inputs", "interface_outputs", "input_values"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "object": "Cube",
                        "group_name": "Cube_GN",
                        "interface_inputs": [
                            {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
                            {"name": "Z Offset", "socket_type": "NodeSocketFloat", "default": 0.0, "min": -2.0, "max": 2.0}
                        ],
                        "interface_outputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}],
                        "nodes": [
                            {"name": "Combine", "type": "ShaderNodeCombineXYZ"},
                            {"name": "Set Position", "type": "GeometryNodeSetPosition"}
                        ],
                        "links": [
                            {"from": "Group Input.Geometry", "to": "Set Position.Geometry"},
                            {"from": "Group Input.Z Offset", "to": "Combine.Z"},
                            {"from": "Combine.Vector", "to": "Set Position.Offset"},
                            {"from": "Set Position.Geometry", "to": "Group Output.Geometry"}
                        ],
                        "input_values": {"Z Offset": 0.4}
                    }),
                    note: "Lift incoming geometry by a modifier-controlled Z offset".into()
                },
                CommandExample {
                    params: json!({"object": "Cube", "input_values": {"Z Offset": 1.2}}),
                    note: "Update only a modifier input on the existing graph".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "geonodes.inspect".into(),
            category: "geonodes".into(),
            summary: "Read a Geometry Nodes modifier: interface inputs with current values, nodes, links and optionally evaluated geometry stats. Use nodegraph.inspect for the raw tree.".into(),
            description: (
                "Returns the NODES modifier name and node group, every group interface socket with its Blender \
                 identifier plus the current modifier value, the full node list (type, props, socket defaults \
                 and links), all graph links, and optionally the evaluated vertex/face counts and world \
                 bounding box so geometry-node effects can be verified directly. evaluate=false skips the \
                 depsgraph evaluation for a cheaper structural dump."
            ).into(),
            when_to_use: (
                "Use to inspect a geometry-nodes setup from the modifier's point of view (interface names and \
                 current values) before changing input_values. Use nodegraph.inspect for the raw tree and \
                 scene.object_inspect for the object's transform and data."
            ).into(),
            side_effects: "None; read-only (evaluate=true triggers a depsgraph evaluation but no mutation).".into(),
            cost_hint: "Cheap; evaluate:true adds one evaluation of the graph.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Object whose geometry-nodes modifier should be inspected."},
                    "modifier": {
                        "type": "string",
                        "minLength": 1,
                        "description": "NODES modifier name. Defaults to the first NODES modifier on the object."
                    },
                    "evaluate": {
                        "type": "boolean",
                        "description": "Evaluate the depsgraph and include evaluated geometry stats (default true)."
                    }
                },
                "required": ["object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "object_type": {"type": "string"},
                    "modifier": {"type": "string"},
                    "modifier_type": {"type": "string", "description": "Modifier type identifier, normally NODES."},
                    "node_group": {"type": "string"},
                    "show_viewport": {"type": "boolean"},
                    "show_render": {"type": "boolean"},
                    "interface_inputs": {"type": "array", "items": interface_input_schema()},
                    "interface_outputs": {"type": "array", "items": interface_output_schema()},
                    "input_values": {"type": "object", "description": "Current modifier input values keyed by socket name."},
                    "nodes": {"type": "array", "items": node_info_schema()},
                    "links": {"type": "array", "items": link_info_schema()},
                    "evaluated": evaluated_schema()
                },
                "required": ["object", "modifier", "node_group", "interface_inputs", "interface_outputs", "nodes", "links"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"object": "Cube"}),
                    note: "Dump the Cube's full geometry-nodes graph and evaluated counts".into()
                },
                CommandExample {
                    params: json!({"object": "Cube", "modifier": "GeometryNodes", "evaluate": false}),
                    note: "Inspect structure without evaluating geometry".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene
        }
    ]
}
