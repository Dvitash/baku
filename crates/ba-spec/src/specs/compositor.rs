//! Compositor command specs: scene compositor switches and declarative node graphs.
//!
//! Handler contract (RS-07): `compositor.apply` builds `scene.node_tree` nodes and links
//! and returns the resolved node names; `compositor.configure` only flips scene flags and
//! ensures the node tree exists. Temporary in-process Python shims are acceptable until
//! `ba_compositor_*` C ABI helpers are promoted; logic and validation stay in Rust.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn node_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {
                "type": "string",
                "minLength": 1,
                "description": "Caller-chosen identifier used by links; defaults to type plus an index suffix."
            },
            "type": {
                "type": "string",
                "minLength": 1,
                "description": "Blender compositor node idname, e.g. CompositorNodeRLayers, CompositorNodeGlare, CompositorNodeViewer, or NodeGroupOutput for the 5.x composite output."
            },
            "name": {"type": "string", "description": "Node name shown in Blender."},
            "location": {
                "type": "array",
                "items": {"type": "number"},
                "minItems": 2,
                "maxItems": 2,
                "description": "Editor [x, y] position; cosmetic."
            },
            "inputs": {
                "type": "object",
                "additionalProperties": true,
                "description": "Input socket values by socket name or identifier; sets default_value, and selects enum items for menu sockets."
            },
            "props": {
                "type": "object",
                "additionalProperties": true,
                "description": "Node RNA properties by name, e.g. {'mute': true}; settings Blender 5.x exposes as sockets (Glare Type, Quality) belong in inputs."
            }
        },
        "required": ["type"],
        "additionalProperties": false
    })
}

fn endpoint_schema(role: &str) -> Value {
    json!({
        "anyOf": [
            {"type": "string", "minLength": 3, "description": format!("{role} endpoint as 'Node.Socket'.")},
            {"type": "array", "minItems": 2, "maxItems": 2, "items": [{"type": "string"}, {"type": ["string", "integer"]}]},
            {
                "type": "object",
                "properties": {
                    "node": {"type": "string", "minLength": 1},
                    "socket": {"type": ["string", "integer"]}
                },
                "required": ["node", "socket"],
                "additionalProperties": false
            }
        ]
    })
}

fn link_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "from": endpoint_schema("Source"),
            "to": endpoint_schema("Destination"),
            "from_node": {"type": "string", "minLength": 1},
            "from_socket": {"type": ["string", "integer"]},
            "to_node": {"type": "string", "minLength": 1},
            "to_socket": {"type": ["string", "integer"]}
        },
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "compositor.configure".into(),
            category: "compositor".into(),
            summary: "Toggles the scene compositor and sets its device, precision and node group, creating the compositor node tree if missing. Use compositor.apply to author nodes and links.".into(),
            description: "Only supplied flags change.\nEnabling compositing with no Composite output node renders black; pair with compositor.apply.\nnodegraph.apply with target 'COMPOSITOR' handles generic node-graph edits.".into(),
            side_effects: "Sets scene.render.use_compositing, scene.use_nodes, compositor device/precision/node group and film_transparent, may create an empty compositor node tree, and marks the scene dirty.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "enabled": {"type": "boolean", "description": "Run the compositor after rendering (scene.render.use_compositing)."},
                    "film_transparent": {"type": "boolean", "description": "Transparent film background (render.film_transparent)."},
                    "device": {"type": "string", "enum": ["CPU", "GPU"], "description": "Compositor execution device."},
                    "precision": {"type": "string", "enum": ["AUTO", "FULL"], "description": "Compositor precision."},
                    "node_group": {"type": "string", "minLength": 1, "description": "Compositor node-group name to bind to the scene."},
                    "create": {"type": "boolean", "default": true, "description": "Turn on scene.use_nodes and create an empty compositor node tree when missing so compositor.apply can populate it."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "enabled": {"type": "boolean"},
                    "film_transparent": {"type": "boolean"},
                    "device": {"type": "string", "enum": ["CPU", "GPU"]},
                    "precision": {"type": "string", "enum": ["AUTO", "FULL"]},
                    "node_group": {"type": ["string", "null"], "description": "Null when no node group is bound."}
                },
                "required": ["enabled", "film_transparent", "device", "precision", "node_group"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"enabled": true, "create": true}),
                    note: "Turn the compositor on and ensure a node tree exists".into()
                },
                CommandExample {
                    params: json!({"enabled": false}),
                    note: "Bypass compositing for raw render output".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "compositor.apply".into(),
            category: "compositor".into(),
            summary: "Builds or patches the scene compositor node graph declaratively (glare, grading, lens effects, passes). Use nodegraph.apply for shader, world or geometry-nodes graphs.".into(),
            description: "Nodes, links, socket values and node props apply in one atomic call.\nLink endpoints reference node ids or names plus socket names or identifiers.\nEnables scene.use_nodes and scene.render.use_compositing.\nAn unknown socket raises an error naming the node and its available sockets.".into(),
            side_effects: "Deletes the existing compositor nodes and links in replace mode, adds/updates nodes and links, enables scene.use_nodes and scene.render.use_compositing, marks the scene dirty.".into(),
            cost_hint: "Cheap to build; compositing adds cost to every render.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "minLength": 1, "description": "Compositor node-group name. Defaults to the active scene compositor group."},
                    "enabled": {"type": "boolean", "description": "Render-time compositing state to set while applying."},
                    "mode": {
                        "type": "string",
                        "enum": ["replace", "patch"],
                        "default": "replace",
                        "description": "replace clears the existing compositor graph; patch adds to and rewires the current graph."
                    },
                    "nodes": {
                        "type": "array",
                        "items": node_schema(),
                        "description": "Nodes to create or update."
                    },
                    "links": {
                        "type": "array",
                        "items": link_schema(),
                        "description": "Socket connections to create."
                    },
                    "interface": {
                        "type": "array",
                        "description": "Node-group interface sockets to define on the compositor group."
                    },
                    "detail": crate::detail_param("the node, link and interface listings (nodegraph.inspect reads them) and anything that repeats the request; the tree name, node and link counts and what the call created, updated or removed stay.")
                },
                "additionalProperties": false
            }),
            result_schema: crate::specs::nodegraph::apply_result_schema(),
            examples: vec![
                CommandExample {
                    params: json!({
                        "mode": "replace",
                        "interface": [
                            {"name": "Image", "socket_type": "NodeSocketColor", "in_out": "INPUT"},
                            {"name": "Image", "socket_type": "NodeSocketColor", "in_out": "OUTPUT"}
                        ],
                        "nodes": [
                            {"id": "rl", "type": "CompositorNodeRLayers"},
                            {"id": "glare", "type": "CompositorNodeGlare", "inputs": {"Type": 0, "Quality": 0}},
                            {"id": "out", "type": "NodeGroupOutput"}
                        ],
                        "links": [
                            {"from": {"node": "rl", "socket": "Image"}, "to": {"node": "glare", "socket": "Image"}},
                            {"from": {"node": "glare", "socket": "Image"}, "to": {"node": "out", "socket": "Image"}}
                        ]
                    }),
                    note: "Replace the comp with Render Layers -> Bloom -> Group Output".into()
                },
                CommandExample {
                    params: json!({
                        "mode": "patch",
                        "nodes": [{"id": "viewer", "type": "CompositorNodeViewer"}],
                        "links": [{"from": {"node": "glare", "socket": "Image"}, "to": {"node": "viewer", "socket": "Image"}}]
                    }),
                    note: "Add a Viewer tap to an existing graph".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
