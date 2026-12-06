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
                "description": "Caller-chosen identifier used by links; defaults to type plus an index suffix when omitted."
            },
            "type": {
                "type": "string",
                "minLength": 1,
                "description": "Blender compositor node idname, for example 'CompositorNodeRLayers', 'CompositorNodeGlare', 'NodeGroupOutput' (the 5.x composite output) or 'CompositorNodeViewer'."
            },
            "name": {"type": "string", "description": "Optional node name shown in Blender."},
            "location": {
                "type": "array",
                "items": {"type": "number"},
                "minItems": 2,
                "maxItems": 2,
                "description": "Editor [x, y] position; cosmetic only."
            },
            "inputs": {
                "type": "object",
                "additionalProperties": true,
                "description": "Input socket values by socket name or identifier. Scalar values set default_value; strings/numbers for menu sockets select enum items."
            },
            "props": {
                "type": "object",
                "additionalProperties": true,
                "description": "Node RNA properties to set by name, for example {'mute': true}. Node settings that Blender 5.x exposes as sockets (such as a Glare node's Type and Quality) belong in 'inputs'."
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
            summary: "Enable or disable the scene compositor and ensure its node tree exists.".into(),
            description: "Toggles the scene compositor at render time and prepares its node tree. enabled maps to scene.render.use_compositing (does the compositor run after rendering); use_nodes ensures scene.use_nodes is on and creates an empty compositor node tree when missing so compositor.apply can populate it. Only the supplied flags change. Inspect node contents with compositor.apply results or schema.describe; use compositor.apply to author nodes and links.".into(),
            when_to_use: "Use to switch compositing on or off and to materialize the compositor node tree before compositor.apply. Use nodegraph.apply with target 'COMPOSITOR' only for generic node-graph edits; compositor.apply is the compositor-specific declarative path.".into(),
            side_effects: "Mutates scene.render.use_compositing and scene.use_nodes and may create an empty compositor node tree. Marks the scene dirty. Enabling compositing with no Composite output node can produce a black render, so pair it with compositor.apply.".into(),
            cost_hint: "< 1 ms".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "enabled": {"type": "boolean", "description": "Run the compositor after rendering (scene.render.use_compositing)."},
                    "use_compositing": {"type": "boolean", "description": "Alias for enabled."},
                    "use_nodes": {"type": "boolean", "description": "Legacy alias for create."},
                    "film_transparent": {"type": "boolean", "description": "Enable transparent background (film_transparent)."},
                    "use_transparent_film": {"type": "boolean", "description": "Alias for film_transparent."},
                    "device": {"type": "string", "enum": ["CPU", "GPU"], "description": "Compositor execution device (CPU or GPU)."},
                    "compositor_device": {"type": "string", "enum": ["CPU", "GPU"], "description": "Alias for device."},
                    "precision": {"type": "string", "enum": ["AUTO", "FULL"], "description": "Compositor precision (AUTO or FULL)."},
                    "compositor_precision": {"type": "string", "enum": ["AUTO", "FULL"], "description": "Alias for precision."},
                    "node_group": {"type": "string", "minLength": 1, "description": "Compositor node-group name to bind to the scene."},
                    "group_name": {"type": "string", "minLength": 1, "description": "Alias for node_group."},
                    "create": {"type": "boolean", "default": true, "description": "Create the compositor node group if missing."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "enabled": {"type": "boolean"},
                    "use_nodes": {"type": "boolean"},
                    "node_count": {"type": "integer"},
                    "output_node": {"type": ["string", "null"], "description": "Name of the Composite output node, or null when absent."},
                    "viewer_node": {"type": ["string", "null"], "description": "Name of the Viewer node, or null when absent."}
                },
                "required": ["enabled", "use_nodes", "node_count"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"enabled": true, "use_nodes": true}),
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
            summary: "Apply a declarative compositor node graph (replace or patch) to the scene.".into(),
            description: "Builds compositor nodes and links from a declarative description on the scene's compositor node tree. mode='replace' clears the existing tree first (the usual authoring path), while mode='patch' adds to the existing graph and rewires the listed sockets. Nodes are identified by caller-chosen id (defaulting to type), and links reference those ids or node names plus socket names/identifiers. Input socket values and node RNA properties can be set in the same call, so a complete comp (Render Layers -> Glare/Bloom -> Color Balance -> Composite) is one atomic request. The call ensures scene.use_nodes and render.use_compositing are on. Returns created node/link counts and the resolved output/viewer node names; a live socket error names the node and available sockets.".into(),
            when_to_use: "Use to author post-processing (glare, bloom, color grading, lens distortion, overlays, compositing passes) declaratively. Use nodegraph.apply for shader or geometry node trees, and compositor.configure alone when you only need to bypass or enable compositing.".into(),
            side_effects: "With mode='replace' deletes existing compositor nodes and links; always adds/removes nodes and links, enables scene.use_nodes and scene.render.use_compositing, and marks the scene dirty. Recommend snapshot.save before a replace of a hand-authored comp.".into(),
            cost_hint: "< 1 ms to build; compositing itself runs at render time and adds per-frame cost".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "minLength": 1, "description": "Compositor node-group name (defaults to the active scene compositor group)."},
                    "group_name": {"type": "string", "minLength": 1, "description": "Alias for target."},
                    "enabled": {"type": "boolean", "description": "Optionally enable/disable compositing when applying."},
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
                        "description": "Socket connections to create; endpoints reference node ids, names or existing nodes."
                    },
                    "interface": {
                        "type": "array",
                        "description": "Optional compositor node-group interface sockets."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "mode": {"type": "string", "enum": ["replace", "patch"]},
                    "nodes_created": {"type": "integer"},
                    "nodes_removed": {"type": "integer"},
                    "links_created": {"type": "integer"},
                    "node_count": {"type": "integer"},
                    "output_node": {"type": ["string", "null"]},
                    "viewer_node": {"type": ["string", "null"]},
                    "ms": {"type": "number"}
                },
                "required": ["mode", "nodes_created", "nodes_removed", "links_created", "node_count", "ms"],
                "additionalProperties": false
            }),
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
