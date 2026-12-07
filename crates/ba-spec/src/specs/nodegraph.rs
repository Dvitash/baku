use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Map, Value, json};

fn vec2(description: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "number"},
        "minItems": 2,
        "maxItems": 2,
        "description": description
    })
}

fn target_type_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["material", "world", "node_group", "compositor", "geometry_nodes"],
        "description": "Which node tree to address. 'material': a material's shader tree. 'world': a world's environment tree. 'node_group': a reusable node group. 'compositor': the scene compositing tree. 'geometry_nodes': the node group used by a NODES modifier on 'target'."
    })
}

fn target_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "description": "Datablock name: material, world, node-group or compositor node-group name, or object name for geometry_nodes. Defaults to the active scene world for 'world' and to the scene's compositing node group for 'compositor'."
    })
}

fn modifier_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "description": "geometry_nodes only: NODES modifier name. Defaults to the first NODES modifier on the object."
    })
}

fn result_socket_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "identifier": {"type": "string", "description": "Stable socket identifier used for links; numeric for dynamic sockets."},
            "type": {"type": "string", "description": "Socket data type, e.g. NodeSocketFloat or NodeSocketShader."},
            "linked": {"type": "boolean", "description": "True when an incoming or outgoing link is attached."},
            "enabled": {"type": "boolean", "description": "False for sockets disabled by node settings."},
            "is_multi_input": {"type": "boolean"},
            "default": {"description": "Current value used while the socket is unlinked (scalar, array or null)."},
            "link_from": {
                "type": ["object", "null"],
                "description": "Source endpoint when this socket is linked.",
                "properties": {
                    "node": {"type": "string"},
                    "socket": {"type": "string"}
                },
                "required": ["node", "socket"],
                "additionalProperties": false
            }
        },
        "required": ["name", "identifier", "type", "linked", "enabled"],
        "additionalProperties": false
    })
}

fn result_node_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string", "description": "Blender node bl_idname, e.g. ShaderNodeTexNoise."},
            "label": {"type": "string"},
            "location": vec2("Canvas position in node-editor units."),
            "mute": {"type": "boolean"},
            "props": {"type": "object", "additionalProperties": true, "description": "Non-UI RNA properties that define node behaviour (operation, blend_type, data_type, ...)."},
            "inputs": {"type": "array", "items": result_socket_schema()},
            "outputs": {"type": "array", "items": result_socket_schema()}
        },
        "required": ["name", "type", "label", "location", "mute", "props", "inputs", "outputs"],
        "additionalProperties": false
    })
}

fn result_link_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "from": {"type": "string", "description": "Convenience form 'NodeName.SocketName'."},
            "to": {"type": "string", "description": "Convenience form 'NodeName.SocketName'."},
            "from_node": {"type": "string"},
            "from_socket": {"type": "string", "description": "Source socket name."},
            "from_identifier": {"type": "string", "description": "Source socket identifier."},
            "to_node": {"type": "string"},
            "to_socket": {"type": "string", "description": "Destination socket name."},
            "to_identifier": {"type": "string", "description": "Destination socket identifier."}
        },
        "required": ["from_node", "from_socket", "to_node", "to_socket"],
        "additionalProperties": false
    })
}

fn interface_socket_schema() -> Value {
    json!({
        "type": "object",
        "description": "One group interface socket, as exposed by NodeGroupInput/NodeGroupOutput.",
        "properties": {
            "name": {"type": "string", "description": "Display name; also the key used by input_values."},
            "identifier": {"type": "string", "description": "Stable Blender identifier, usually Socket_N."},
            "in_out": {"type": "string", "enum": ["INPUT", "OUTPUT"], "description": "Interface socket direction."},
            "socket_type": {"type": "string", "description": "NodeSocket type, e.g. NodeSocketFloat or NodeSocketGeometry."},
            "default": {"description": ""},
            "min": {"type": "number", "description": "Minimum value; numeric sockets only."},
            "max": {"type": "number", "description": "Maximum value; numeric sockets only."},
            "description": {"type": "string"}
        },
        "required": ["name", "identifier", "in_out", "socket_type"],
        "additionalProperties": false
    })
}

fn apply_node_schema() -> Value {
    json!({
        "type": "object",
        "description": "One node to create or update. Address nodes by 'name' (matched case-sensitively) or 'id'.",
        "properties": {
            "id": {"type": "string", "description": "Stable id usable in link endpoints instead of the node name."},
            "name": {"type": "string", "description": "Node name; an existing node with this name is updated in patch mode."},
            "type": {"type": "string", "minLength": 1, "description": "Blender node bl_idname, e.g. ShaderNodeBsdfPrincipled or GeometryNodeSetPosition; required when the node does not exist yet."},
            "label": {"type": "string", "description": "UI label shown in the editor instead of the node name."},
            "location": vec2("Canvas position in node-editor units; auto-placed when omitted."),
            "mute": {"type": "boolean", "description": "Muted node passes its inputs through unchanged."},
            "props": {"type": "object", "description": "Non-UI RNA settings that define behaviour, e.g. operation, blend_type, data_type, noise_dimensions."},
            "inputs": {"type": "object", "description": "Input socket default values keyed by socket name, identifier or index; {\"value\": 0.5, \"index\": 1} sets one component of an array socket."}
        },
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
        "description": (
            "One link to create. Prefer the shorthand {from: \"Node.Socket\", to: \"Node.Socket\"} string \
             form; [node, socket] index pairs and the explicit from_node/from_socket/to_node/to_socket \
             form are also accepted."
        ),
        "properties": {
            "from": endpoint_schema("Source endpoint as 'NodeName.SocketName' (longest node-name prefix is matched, so names containing dots work) or [node, socket]; alternative to from_node/from_socket."),
            "to": endpoint_schema("Destination endpoint as 'NodeName.SocketName' or [node, socket]; alternative to to_node/to_socket."),
            "from_node": {"type": "string", "description": "Source node name or id."},
            "from_socket": {"anyOf": [{"type": "string"}, {"type": "integer"}], "description": "Source socket name, identifier or index."},
            "to_node": {"type": "string", "description": "Destination node name or id."},
            "to_socket": {"anyOf": [{"type": "string"}, {"type": "integer"}], "description": "Destination socket name, identifier or index."}
        },
        "additionalProperties": false
    })
}

fn apply_interface_schema() -> Value {
    json!({
        "type": "object",
        "description": (
            "One group interface socket to create or update. With mode=replace the interface is rebuilt; \
             with mode=patch matching sockets are updated and missing ones appended. Interface sockets \
             drive the NodeGroupInput/NodeGroupOutput nodes and geometry-nodes modifier inputs."
        ),
        "properties": {
            "name": {"type": "string", "minLength": 1, "description": "Display name; also the key used by geonodes modifier input_values."},
            "in_out": {"type": "string", "enum": ["INPUT", "OUTPUT"], "description": "Interface socket direction."},
            "socket_type": {"type": "string", "minLength": 1, "description": "NodeSocket bl_idname, e.g. NodeSocketFloat, NodeSocketVector, NodeSocketColor, NodeSocketBool, NodeSocketGeometry."},
            "default": {"description": "Default value for a new socket."},
            "min": {"type": "number", "description": "Minimum for numeric sockets."},
            "max": {"type": "number", "description": "Maximum for numeric sockets."},
            "description": {"type": "string", "description": "Tooltip shown on the modifier or group input."}
        },
        "required": ["name", "in_out", "socket_type"],
        "additionalProperties": false
    })
}

fn graph_result_props() -> Value {
    json!({
        "target_type": {"type": "string", "enum": ["material", "world", "node_group", "compositor", "geometry_nodes"]},
        "target": {"type": "string", "description": "Resolved datablock or object name."},
        "node_tree": {"type": "string", "description": "Name of the node tree inspected or edited."},
        "node_tree_type": {"type": "string", "description": "NodeTree bl_idname, e.g. ShaderNodeTree or GeometryNodeTree."},
        "object": {"type": "string", "description": "Object name for geometry_nodes targets; empty otherwise."},
        "modifier": {"type": "string", "description": "NODES modifier name for geometry_nodes targets; empty otherwise."},
        "nodes": {"type": "array", "items": result_node_schema()},
        "links": {"type": "array", "items": result_link_schema()},
        "interface": {"type": "array", "items": interface_socket_schema()},
        "node_count": {"type": "integer", "minimum": 0},
        "link_count": {"type": "integer", "minimum": 0}
    })
}

fn graph_result_schema() -> Value {
    json!({
        "type": "object",
        "properties": graph_result_props(),
        "required": [
            "target_type", "target", "node_tree", "node_tree_type",
            "nodes", "links", "interface", "node_count", "link_count"
        ],
        "additionalProperties": false
    })
}

pub(crate) fn apply_result_schema() -> Value {
    let mut props = match graph_result_props() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    props.insert(
        "mode".into(),
        json!({"type": "string", "enum": ["replace", "patch"]}),
    );
    props.insert(
        "created_nodes".into(),
        json!({"type": "array", "items": {"type": "string"}}),
    );
    props.insert("updated_nodes".into(), json!({"type": "array", "items": {"type": "string"}, "description": "Existing nodes updated by this call."}));
    props.insert(
        "removed_nodes".into(),
        json!({"type": "integer", "minimum": 0, "description": "Nodes removed in replace mode."}),
    );
    props.insert(
        "enabled".into(),
        json!({"type": "boolean", "description": "Compositor apply: render-time compositing state after the call."}),
    );
    props.insert("more".into(), crate::more_schema());
    json!({
        "type": "object",
        "properties": Value::Object(props),
        "required": ["node_tree", "node_count", "link_count"],
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "nodegraph.inspect".into(),
            category: "nodegraph".into(),
            summary: "Dump a node tree's nodes, sockets, properties, interface and links. Use nodegraph.apply to edit a tree.".into(),
            description: "Returned node names and socket identifiers are the handles nodegraph.apply takes.\nmaterial.list for material-level metadata; geonodes.inspect for the modifier-facing view of a geometry-nodes setup.".into(),
            side_effects: "".into(),
            cost_hint: "Grows with tree size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "target_type": target_type_schema(),
                    "target": target_schema(),
                    "modifier": modifier_schema()
                },
                "required": ["target_type"],
                "additionalProperties": false
            }),
            result_schema: graph_result_schema(),
            examples: vec![
                CommandExample {
                    params: json!({"target_type": "material", "target": "SurfaceMat"}),
                    note: "Inspect the SurfaceMat shader graph".into()
                },
                CommandExample {
                    params: json!({"target_type": "geometry_nodes", "target": "HeroHead", "modifier": "GeoNodes"}),
                    note: "Inspect a geometry-nodes graph on one object".into()
                },
                CommandExample {
                    params: json!({"target_type": "compositor"}),
                    note: "Inspect the active scene's compositor graph".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "nodegraph.apply".into(),
            category: "nodegraph".into(),
            summary: "Build or patch a shader, world, node group, compositor or geometry-nodes tree from a declarative node and link list. Use material.create for plain Principled materials.".into(),
            description: "A missing material, world, node_group or compositor group is created.\ngeometry_nodes requires an existing NODES modifier on the object; its node group is created when unset.\ninterface sockets are applied before nodes, so NodeGroupInput/NodeGroupOutput expose them immediately.\nSocket names resolve against the live instantiated node; unknown names raise VALIDATION_ERROR listing the valid socket names. Use geonodes.apply for the modifier-centric geometry-nodes workflow.".into(),
            side_effects: "Mutates the target node tree, may create the target datablock, node group or compositor group, and for geometry_nodes changes the modifier's node group and evaluated geometry.".into(),
            cost_hint: "Grows with nodes and links, plus one evaluation.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "target_type": target_type_schema(),
                    "target": target_schema(),
                    "modifier": modifier_schema(),
                    "node_group_type": {
                        "type": "string",
                        "default": "ShaderNodeTree", "description": "node_group only: NodeTree bl_idname used when the group must be created (ShaderNodeTree, GeometryNodeTree, CompositorNodeTree, TextureNodeTree)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["replace", "patch"],
                        "default": "replace", "description": "replace clears every existing node and link, then rebuilds; patch creates or updates the named nodes in place and keeps unrelated nodes and links."
                    },
                    "nodes": {
                        "type": "array",
                        "items": apply_node_schema(),
                        "description": "Nodes to create or update, applied in order."
                    },
                    "links": {
                        "type": "array",
                        "items": apply_link_schema(),
                        "description": "Links created after all nodes exist."
                    },
                    "interface": {
                        "type": "array",
                        "items": apply_interface_schema(),
                        "description": "Group interface sockets to create or update, for node_group, geometry_nodes and compositor trees."
                    },
                    "detail": crate::detail_param("the node, link and interface listings (nodegraph.inspect reads them) and anything that repeats the request; the tree name, node and link counts and what the call created, updated or removed stay.")
                },
                "required": ["target_type"],
                "additionalProperties": false
            }),
            result_schema: apply_result_schema(),
            examples: vec![
                CommandExample {
                    params: json!({
                        "target_type": "material",
                        "target": "SurfaceMat",
                        "mode": "replace",
                        "nodes": [
                            {"name": "TexCoord", "type": "ShaderNodeTexCoord"},
                            {"name": "Noise", "type": "ShaderNodeTexNoise", "inputs": {"Scale": 12.0, "Detail": 6.0}},
                            {"name": "Principled", "type": "ShaderNodeBsdfPrincipled", "inputs": {"Roughness": 0.7}},
                            {"name": "Output", "type": "ShaderNodeOutputMaterial"}
                        ],
                        "links": [
                            {"from": "TexCoord.Generated", "to": "Noise.Vector"},
                            {"from": "Principled.BSDF", "to": "Output.Surface"}
                        ]
                    }),
                    note: "Rebuild a simple shader graph".into()
                },
                CommandExample {
                    params: json!({
                        "target_type": "material",
                        "target": "SurfaceMat",
                        "mode": "patch",
                        "nodes": [{"name": "Noise", "type": "ShaderNodeTexNoise", "inputs": {"Scale": 28.0}}]
                    }),
                    note: "Patch one socket value without disturbing links".into()
                },
                CommandExample {
                    params: json!({
                        "target_type": "node_group",
                        "target": "SurfaceGroup",
                        "node_group_type": "ShaderNodeTree",
                        "interface": [{"name": "Scale", "in_out": "INPUT", "socket_type": "NodeSocketFloat"}],
                        "nodes": [
                            {"name": "Group Input", "type": "NodeGroupInput"},
                            {"name": "Group Output", "type": "NodeGroupOutput"}
                        ],
                        "links": []
                    }),
                    note: "Create a reusable shader group with a typed interface".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        }
    ]
}
