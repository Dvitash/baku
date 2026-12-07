use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn object_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "description": "Name of the target object."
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
            summary: "Add a modifier to an object and set its properties. Use modifier.set to change an existing modifier and geonodes.apply for Geometry Nodes.".into(),
            description: (
                "Adds any Blender modifier type (SUBSURF, DISPLACE, SOLIDIFY, BEVEL, MIRROR, ARRAY, \
                 SIMPLE_DEFORM, SMOOTH, NODES, BOOLEAN, ...) to an object and sets arbitrary RNA properties \
                 from the props object. Vector properties accept lists, enum properties are validated \
                 against the live RNA enum, and object-reference properties such as mirror_object accept an \
                 object name. For DISPLACE and other textured modifiers, the optional 'texture' object \
                 creates a procedural texture (CLOUDS, VORONOI, MARBLE, STUCCI, WOOD) with noise settings \
                 and assigns it to the modifier. The modifier is appended to the end of the stack; use \
                 modifier.set with 'index' to reorder it. Disabled modifiers stay in the stack."
            ).into(),
            when_to_use: (
                "Use for non-destructive, adjustable deformation or generation. Use mesh.bmesh_ops for \
                 destructive topology edits, mesh.from_data for new geometry, geonodes.apply for \
                 Geometry Nodes modifiers with an interface, and object.join to merge meshes outright."
            ).into(),
            side_effects: (
                "Appends a modifier (and possibly a texture datablock) to the object. Changes the evaluated \
                 geometry and render cost immediately on the next depsgraph update. Does not bake the result \
                 into the mesh."
            ).into(),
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
                        "description": "Modifier name; defaults to a humanized form of the type (e.g. 'Subsurf'), made unique with a .001-style suffix if that name is taken. An explicit name must be unique on the object: a duplicate is rejected with INVALID_STATE (use modifier.set to update the existing modifier)."
                    },
                    "props": modifier_props_schema(
                        "Modifier RNA properties keyed by Blender identifier, e.g. {\"levels\": 2} for SUBSURF or {\"width\": 0.02, \"segments\": 3} for BEVEL. Lists are coerced to vectors, enums are validated against the live RNA enum, object references accept an object name or null."
                    ),
                    "texture": {
                        "type": "object",
                        "description": "Procedural texture to create and assign (DISPLACE and other modifiers with a texture pointer).",
                        "properties": {
                            "name": {"type": "string", "description": "Texture name; defaults to '<modifier>_tex'."},
                            "type": {
                                "type": "string",
                                "enum": ["CLOUDS", "VORONOI", "MARBLE", "STUCCI", "WOOD"],
                                "description": "Procedural texture family (default CLOUDS)."
                            },
                            "noise_scale": {"type": "number", "description": "Texture noise scale in object units; larger values give finer detail."},
                            "noise_depth": {"type": "integer", "minimum": 0, "description": "Texture noise depth (fractal detail levels)."},
                            "noise_basis": {"type": "string", "description": "Noise basis, e.g. BLENDER_ORIGINAL or IMPROVED_PERLIN."},
                            "noise_type": {"type": "string", "enum": ["SOFT_NOISE", "HARD_NOISE"], "description": "Noise softness."},
                            "intensity": {"type": "number", "description": "Texture intensity multiplier."},
                            "contrast": {"type": "number", "description": "Texture contrast multiplier."}
                        },
                        "additionalProperties": false
                    },
                    "show_viewport": {
                        "type": "boolean",
                        "default": true,
                        "description": "Evaluate the modifier in the viewport/depsgraph (default true)."
                    },
                    "show_render": {
                        "type": "boolean",
                        "default": true,
                        "description": "Evaluate the modifier when rendering (default true)."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Stack position for the new modifier (0 = first, evaluated first, e.g. ARMATURE ahead of WEIGHTED_NORMAL); default last. modifier.set index moves an existing one."
                    }
                },
                "required": ["object", "type"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "name": {"type": "string", "description": "Final modifier name (Blender suffixes a taken name, e.g. 'Subsurf.001')."},
                    "type": {"type": "string"},
                    "index": {"type": "integer", "minimum": 0, "description": "Position in the stack (0 = evaluated first)."},
                    "show_viewport": {"type": "boolean"},
                    "show_render": {"type": "boolean"},
                    "texture": {"type": ["string", "null"], "description": "Assigned texture name, or null."}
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
            summary: "Change, enable, disable or reorder an existing modifier. Use modifier.add to add one.".into(),
            description: (
                "Updates RNA properties of an existing modifier on an object, toggles its show_viewport and \
                 show_render flags, and optionally moves it to a new stack index. Reordering reports both the \
                 previous and resulting index. Properties are coerced and validated exactly like \
                 modifier.add. Only supplied keys change, so repeated calls are idempotent."
            ).into(),
            when_to_use: (
                "Use to tune or reorder a modifier already on the object. Add new ones with modifier.add and \
                 bake with modifier.apply; use object.set for object-level flags."
            ).into(),
            side_effects: (
                "Mutates the modifier's settings or stack order (and thus evaluated geometry). Reordering can \
                 change the result substantially because modifiers evaluate top to bottom."
            ).into(),
            cost_hint: "Cheap; the next evaluation dominates.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": object_schema(),
                    "name": {"type": "string", "minLength": 1, "description": "Existing modifier name."},
                    "props": modifier_props_schema(
                        "Modifier RNA properties to change, keyed by Blender identifier. Lists are coerced to vectors, enums are validated, object references accept an object name or null."
                    ),
                    "show_viewport": {"type": "boolean", "description": "Enable or disable the modifier in viewport/depsgraph evaluation."},
                    "show_render": {"type": "boolean", "description": "Enable or disable the modifier at render time."},
                    "index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "New position in the modifier stack (0 = first/evaluated first)."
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
            summary: "Remove a modifier from an object's stack without applying it. Use modifier.set with show_viewport/show_render false to disable it reversibly.".into(),
            description: (
                "Removes one named modifier from an object's stack and returns the removed name plus the \
                 remaining modifier names. Textures created by modifier.add are left in the file for reuse or \
                 explicit purging, so this cannot lose texture datablocks. A missing object or modifier \
                 raises NOT_FOUND."
            ).into(),
            when_to_use: (
                "Use to discard a modifier you no longer want. Use modifier.set to disable it non-destructively \
                 (show_viewport/show_render false) when you may re-enable it, and modifier.apply to bake it \
                 into the mesh before removing."
            ).into(),
            side_effects: (
                "Removes the modifier and its effect from evaluated geometry; remaining modifiers keep their \
                 relative order. Does not delete generated textures or node groups."
            ).into(),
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
                    "removed": {"type": "boolean", "description": "Always true (a missing modifier raises NOT_FOUND)."},
                    "remaining": {"type": "integer", "minimum": 0, "description": "Number of modifiers left on the object."},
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
            summary: "Bake a modifier, and every modifier above it in the stack, into the mesh. Use modifier.remove to drop a modifier without baking it.".into(),
            description: (
                "Applies modifiers without operators by evaluating the object through the depsgraph and \
                 replacing the object's mesh data with the evaluated mesh. With 'name', the named modifier \
                 and every enabled modifier before it are baked and removed, while later modifiers are \
                 temporarily disabled so their effect is not baked and are restored afterwards. With \
                 all=true the whole enabled stack is baked. Disabled modifiers are left in place because they \
                 contribute nothing to the evaluated mesh. Like Blender's Apply, viewport settings are baked \
                 (SUBSURF 'levels', not 'render_levels'), and the result equals applying each baked modifier \
                 in stack order. Materials and custom data layers are preserved. Only MESH objects are supported."
            ).into(),
            when_to_use: (
                "Use to freeze generated geometry before export, joining or a topology edit that must see final \
                 vertices. Prefer keeping modifiers live for renders so they remain adjustable; use \
                 modifier.remove to drop one without baking."
            ).into(),
            side_effects: (
                "Permanently replaces the mesh data with the evaluated result, removes the baked modifiers, \
                 and changes vertex/edge/polygon counts. The result is no longer adjustable; snapshot or save \
                 a copy first if the procedural stack must be recoverable."
            ).into(),
            cost_hint: "One evaluation of the stack; heavy for dense meshes.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": object_schema(),
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Modifier to apply; every enabled modifier before it is baked too."
                    },
                    "all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Apply the entire enabled modifier stack (default false). Use instead of 'name'."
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
