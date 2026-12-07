use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn object_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "description": "Target object name."
    })
}

fn modifier_props_schema(description: &str) -> Value {
    json!({
        "type": "object",
        "description": description,
        "additionalProperties": true
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "modifier.add".into(),
            category: "modifier".into(),
            summary: "Adds a modifier of any Blender type to an object and sets its RNA properties. Use modifier.set to change an existing modifier and geonodes.apply for Geometry Nodes.".into(),
            description: "Appended to the end of the stack unless index is given. Disabled modifiers stay in the stack.\nUse mesh.bmesh_ops for destructive topology edits, mesh.from_data for new geometry, object.join to merge meshes.".into(),
            side_effects: "Adds a modifier and optionally a texture datablock to the object, changing evaluated geometry. Does not bake the result into the mesh.".into(),
            cost_hint: "Cheap to add; heavy modifiers slow every later evaluation and render.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": object_schema(),
                    "type": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Blender modifier type identifier, e.g. SUBSURF, DISPLACE, BEVEL, SOLIDIFY, MIRROR, ARRAY, NODES."
                    },
                    "name": {
                        "type": "string",
                        "description": "Modifier name; defaults to a humanized form of type (e.g. 'Subsurf') made unique with a .001-style suffix. An explicit duplicate name is rejected with INVALID_STATE."
                    },
                    "props": modifier_props_schema(
                        "Modifier RNA properties keyed by Blender identifier, e.g. {\"levels\": 2} for SUBSURF; lists are coerced to vectors, enums are validated against the live RNA enum, object-reference properties such as mirror_object accept an object name or null."
                    ),
                    "texture": {
                        "type": "object",
                        "description": "Procedural texture to create and assign; for DISPLACE and other modifiers with a texture pointer.",
                        "properties": {
                            "name": {"type": "string", "description": "Texture name; defaults to '<modifier>_tex'."},
                            "type": {
                                "type": "string",
                                "enum": ["CLOUDS", "VORONOI", "MARBLE", "STUCCI", "WOOD"],
                                "default": "CLOUDS", "description": "Procedural texture family."
                            },
                            "noise_scale": {"type": "number", "description": "Noise scale in object units; larger values give finer detail."},
                            "noise_depth": {"type": "integer", "minimum": 0, "description": "Fractal detail levels of the noise."},
                            "noise_basis": {"type": "string", "description": "Noise basis identifier, e.g. BLENDER_ORIGINAL or IMPROVED_PERLIN."},
                            "noise_type": {"type": "string", "enum": ["SOFT_NOISE", "HARD_NOISE"], "description": "Noise softness."},
                            "intensity": {"type": "number", "description": "Texture intensity multiplier."},
                            "contrast": {"type": "number", "description": "Texture contrast multiplier."}
                        },
                        "additionalProperties": false
                    },
                    "show_viewport": {
                        "type": "boolean",
                        "default": true,
                        "description": "Evaluate the modifier in the viewport/depsgraph."
                    },
                    "show_render": {
                        "type": "boolean",
                        "default": true,
                        "description": "Evaluate the modifier when rendering."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Stack position for the new modifier; 0 is evaluated first (e.g. ARMATURE ahead of WEIGHTED_NORMAL). Defaults to last. Use modifier.set to move an existing modifier."
                    }
                },
                "required": ["object", "type"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "name": {"type": "string"},
                    "type": {"type": "string"},
                    "index": {"type": "integer", "minimum": 0, "description": "Position in the stack; 0 is evaluated first."},
                    "show_viewport": {"type": "boolean"},
                    "show_render": {"type": "boolean"},
                    "texture": {"type": ["string", "null"], "description": "Assigned texture name."}
                },
                "required": ["object", "name", "type", "index", "show_viewport", "show_render"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"object": "Head", "type": "SUBSURF", "props": {"levels": 2, "render_levels": 2}}),
                    note: "Smooth a head mesh with a level-2 subdivision surface".into()
                },
                CommandExample {
                    params: json!({
                        "object": "Terrain",
                        "type": "DISPLACE",
                        "name": "Rocky",
                        "props": {"strength": 0.35, "mid_level": 0.4, "texture_coords": "LOCAL"},
                        "texture": {"type": "CLOUDS", "noise_scale": 0.3, "noise_depth": 2, "noise_basis": "BLENDER_ORIGINAL"}
                    }),
                    note: "Procedural rocky displacement with a clouds texture".into()
                },
                CommandExample {
                    params: json!({"object": "Wing", "type": "MIRROR", "props": {"use_axis": "X", "use_clip": true}}),
                    note: "Mirror geometry across the X axis".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "modifier.set".into(),
            category: "modifier".into(),
            summary: "Changes properties, visibility flags or stack position of an existing modifier. Use modifier.add to add one, modifier.apply to bake it.".into(),
            description: "Only supplied keys change; repeated calls are idempotent.\nModifiers evaluate top to bottom.\nUse object.set for object-level flags.".into(),
            side_effects: "Mutates the modifier's settings or stack order, and thus evaluated geometry.".into(),
            cost_hint: "Cheap; the next depsgraph evaluation dominates.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": object_schema(),
                    "name": {"type": "string", "minLength": 1, "description": "Existing modifier name."},
                    "props": modifier_props_schema(
                        "Modifier RNA properties to change, keyed by Blender identifier; lists are coerced to vectors, enums are validated, object references accept an object name or null."
                    ),
                    "show_viewport": {"type": "boolean", "description": "Modifier enabled in viewport/depsgraph evaluation."},
                    "show_render": {"type": "boolean", "description": "Modifier enabled at render time."},
                    "index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "New position in the modifier stack; 0 is evaluated first."
                    }
                },
                "required": ["object", "name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "name": {"type": "string"},
                    "index": {"type": "integer", "minimum": 0},
                    "previous_index": {"type": "integer", "minimum": 0},
                    "show_viewport": {"type": "boolean"},
                    "show_render": {"type": "boolean"}
                },
                "required": ["object", "name", "index", "previous_index", "show_viewport", "show_render"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"object": "Head", "name": "Subdivision", "props": {"levels": 3}}),
                    note: "Raise subdivision levels".into()
                },
                CommandExample {
                    params: json!({"object": "Head", "name": "Bevel", "index": 0, "show_render": false}),
                    note: "Move bevel first and exclude it from renders".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "modifier.remove".into(),
            category: "modifier".into(),
            summary: "Removes a named modifier from an object's stack without applying it. Use modifier.apply to bake it into the mesh instead.".into(),
            description: "Remaining modifiers keep their relative order.\nGenerated textures and node groups are left in the file.\nMissing object or modifier raises NOT_FOUND.\nUse modifier.set with show_viewport/show_render false to disable reversibly.".into(),
            side_effects: "Removes the modifier and its effect from the object's evaluated geometry.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": object_schema(),
                    "name": {"type": "string", "minLength": 1, "description": "Modifier name to remove."}
                },
                "required": ["object", "name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "name": {"type": "string", "description": "The removed modifier."},
                    "removed": {"type": "boolean", "description": "Always true."},
                    "remaining": {"type": "integer", "minimum": 0},
                    "modifiers": {"type": "array", "items": {"type": "string"}, "description": "Remaining modifier names in stack order."}
                },
                "required": ["object", "name", "removed", "remaining", "modifiers"]
            }),
            examples: vec![CommandExample {
                params: json!({"object": "Head", "name": "Bevel"}),
                note: "Remove the bevel modifier".into()
            }],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "modifier.apply".into(),
            category: "modifier".into(),
            summary: "Bakes modifiers into the object's mesh data and removes them from the stack. Use modifier.remove to drop a modifier without baking it.".into(),
            description: "Evaluates the object through the depsgraph and replaces its mesh data with the evaluated mesh; no operators.\nMESH objects only.\nBakes viewport settings (SUBSURF 'levels', not 'render_levels').\nMaterials and custom data layers are preserved; disabled modifiers are left in place.".into(),
            side_effects: "Replaces the mesh data with the evaluated result, removes the baked modifiers, and changes vertex/edge/polygon counts.".into(),
            cost_hint: "One stack evaluation; grows with vertex count.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": object_schema(),
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Modifier to bake, together with every enabled modifier before it; later modifiers are temporarily disabled so their effect is not baked, then restored. Mutually exclusive with 'all'."
                    },
                    "all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Bake the entire enabled stack; mutually exclusive with 'name'."
                    }
                },
                "required": ["object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "applied": {"type": "array", "items": {"type": "string"}, "description": "Modifier names baked into the mesh."},
                    "modifiers": {"type": "array", "items": {"type": "string"}, "description": "Modifier names left on the object, in stack order."},
                    "vertices": {"type": "integer", "minimum": 0},
                    "edges": {"type": "integer", "minimum": 0},
                    "polygons": {"type": "integer", "minimum": 0}
                },
                "required": ["object", "applied", "modifiers", "vertices", "edges", "polygons"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"object": "Head", "name": "Subdivision"}),
                    note: "Bake subdivision into the mesh".into()
                },
                CommandExample {
                    params: json!({"object": "Terrain", "all": true}),
                    note: "Bake the whole modifier stack".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        }
    ]
}
