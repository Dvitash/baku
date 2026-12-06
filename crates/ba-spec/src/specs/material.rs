use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn color_schema(description: &str) -> Value {
    json!({
        "anyOf": [
            {
                "type": "array",
                "items": {"type": "number"},
                "minItems": 3,
                "maxItems": 4
            },
            {
                "type": "string",
                "pattern": "^#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$"
            }
        ],
        "description": description
    })
}

fn principled_result() -> Value {
    json!({
        "type": "object",
        "description": "Final Principled BSDF values after the update.",
        "properties": {
            "base_color": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4, "description": "Linear RGBA base colour."},
            "metallic": {"type": "number"},
            "roughness": {"type": "number"},
            "ior": {"type": "number"},
            "alpha": {"type": "number"},
            "subsurface_weight": {"type": "number"},
            "subsurface_scale": {"type": "number"},
            "coat_weight": {"type": "number"},
            "emission_color": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4, "description": "Linear RGBA emission colour."},
            "emission_strength": {"type": "number"}
        },
        "required": [
            "base_color", "metallic", "roughness", "ior", "alpha", "subsurface_weight",
            "subsurface_scale", "coat_weight", "emission_color", "emission_strength"
        ]
    })
}

fn bump_result() -> Value {
    json!({
        "type": "object",
        "description": "State of the material's procedural bump chain.",
        "properties": {
            "enabled": {"type": "boolean"},
            "strength": {"type": ["number", "null"], "description": "Bump strength, or null when disabled."},
            "source": {"type": ["string", "null"], "enum": ["noise", "voronoi", null], "description": "Procedural source feeding the Bump node."},
            "scale": {"type": ["number", "null"], "description": "Texture scale, or null when disabled."},
            "detail": {"type": ["number", "null"], "description": "Noise detail, or null when disabled."}
        },
        "required": ["enabled", "strength", "source", "scale", "detail"]
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "material.create".into(),
            category: "material".into(),
            summary: "Create or update an idempotent Principled BSDF material from shader shorthand.".into(),
            description: (
                "Creates a material, or updates the existing material with the same name, by driving a \
                 Principled BSDF node directly in its node tree. Only explicitly supplied parameters change \
                 on an existing material, so repeated calls are idempotent. Procedural bump shorthand builds \
                 a Noise Texture -> Bump (or Voronoi Texture -> Bump) chain into the Principled Normal input; \
                 supplying noise_scale, noise_detail or voronoi_scale enables it with a default strength of \
                 0.2. clay_preset=true applies matte warm-clay defaults (base colour, roughness 0.65, light \
                 subsurface, noise bump) that explicit parameters override. Numeric colours are linear \
                 scene-referred RGB/RGBA; hex strings are sRGB and are converted to linear. When alpha < 1 \
                 the material switches to blended transparency. Optional assign_to names assign the material \
                 to slot 0 of those objects. For full node-graph control use nodegraph.apply instead."
            ).into(),
            when_to_use: (
                "Use for the common case of one shaded surface with Principled controls or a clay preset. Use \
                 nodegraph.apply for custom shader graphs beyond Principled/bump, and material.assign to \
                 attach an existing material to an object or specific faces."
            ).into(),
            side_effects: (
                "Creates or mutates the named material datablock and its node tree, and with assign_to changes \
                 slot 0 of the listed objects. Existing links to the material see the new shading immediately \
                 on the next depsgraph/render evaluation."
            ).into(),
            cost_hint: "~0.2 ms for a Principled-only material; < 1 ms including the procedural bump chain; assign_to is O(objects).".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Material datablock name."},
                    "base_color": color_schema("Base colour as linear [r, g, b] or [r, g, b, a] in 0..1, or an sRGB hex string such as '#ff6600'."),
                    "roughness": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Surface roughness, 0 = mirror and 1 = fully diffuse."},
                    "metallic": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Metallic weight, 0 = dielectric and 1 = metal."},
                    "ior": {"type": "number", "minimum": 0.0, "maximum": 5.0, "description": "Index of refraction for dielectrics (default 1.45)."},
                    "alpha": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Opacity, 0 = transparent and 1 = opaque; values below 1 enable blended transparency."},
                    "subsurface_weight": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Subsurface scattering weight; skin and clay use small values (0.05-0.2)."},
                    "subsurface_scale": {"type": "number", "minimum": 0.0, "description": "Subsurface radius scale in metres."},
                    "coat_weight": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Clear-coat layer weight."},
                    "emission_color": color_schema("Emission colour as linear RGBA in 0..1, or an sRGB hex string."),
                    "emission_strength": {"type": "number", "minimum": 0.0, "description": "Emission strength, typically 0 for non-emissive surfaces and > 1 for bright emitters."},
                    "bump_strength": {
                        "type": "number",
                        "minimum": 0.0,
                        "maximum": 10.0,
                        "description": "Procedural bump strength; 0 removes the bump chain, omit to preserve the current chain."
                    },
                    "noise_scale": {"type": "number", "exclusiveMinimum": 0.0, "description": "Noise texture scale in cycles per metre; implies a noise bump with default strength 0.2."},
                    "noise_detail": {"type": "number", "minimum": 0.0, "maximum": 16.0, "description": "Noise texture detail (fractal octaves); implies a noise bump."},
                    "voronoi_scale": {"type": "number", "exclusiveMinimum": 0.0, "description": "Voronoi cellular bump scale in cycles per metre; takes precedence over the noise bump."},
                    "clay_preset": {"type": "boolean", "description": "Apply matte warm-clay defaults (base colour, roughness 0.65, light subsurface, noise bump); explicit parameters override them."},
                    "assign_to": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": "Object names that should use this material in slot 0."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "created": {"type": "boolean", "description": "True when the material did not exist before."},
                    "clay_preset": {"type": "boolean", "description": "True when clay_preset was applied."},
                    "node_count": {"type": "integer", "description": "Number of nodes in the material's node tree."},
                    "assigned_to": {"type": "array", "items": {"type": "string"}, "description": "Objects that received the material in slot 0."},
                    "principled": principled_result(),
                    "bump": bump_result()
                },
                "required": ["name", "created", "clay_preset", "node_count", "assigned_to", "principled", "bump"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "name": "BrushedCopper",
                        "base_color": [0.95, 0.55, 0.35],
                        "metallic": 1.0,
                        "roughness": 0.28
                    }),
                    note: "Metallic copper from shorthand".into()
                },
                CommandExample {
                    params: json!({"name": "Clay", "clay_preset": true}),
                    note: "Warm matte clay with a procedural noise bump".into()
                },
                CommandExample {
                    params: json!({
                        "name": "Coral",
                        "base_color": "#ff6600",
                        "roughness": 0.55,
                        "bump_strength": 0.35,
                        "noise_scale": 14.0,
                        "noise_detail": 4.0,
                        "assign_to": ["Suzanne"]
                    }),
                    note: "Hex sRGB colour, procedural bump, assigned on creation".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "material.assign".into(),
            category: "material".into(),
            summary: "Assign a material to an object's material slot, optionally on specific faces only.".into(),
            description: (
                "Assigns an existing material datablock to an object's material slot. Slots are created or \
                 appended as needed when slot_index is beyond the current slot count. When face_indices is \
                 supplied the object must be a mesh and each listed polygon's material_index is set to \
                 slot_index, enabling per-face materials (eyes, labels, decals). All indices and names are \
                 validated before anything is mutated. Returns the slot table and the number of faces \
                 assigned."
            ).into(),
            when_to_use: (
                "Use to attach an existing material to an object or to paint specific faces with it. Use \
                 material.create with assign_to when you are creating the material in the same step, and \
                 nodegraph.apply when the material's shader needs a custom graph."
            ).into(),
            side_effects: (
                "Changes the object's material slots and/or polygon material indices; may append new empty \
                 slots. Does not create the material or modify the shader. Repeated calls with the same \
                 arguments are idempotent."
            ).into(),
            cost_hint: "< 0.1 ms; face assignment is O(number of supplied face indices).".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "material": {"type": "string", "minLength": 1, "description": "Existing material name."},
                    "object": {"type": "string", "minLength": 1, "description": "Object receiving the material."},
                    "slot_index": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 127,
                        "description": "Material slot to fill, starting at 0 (default 0); slots are appended when needed."
                    },
                    "face_indices": {
                        "type": "array",
                        "items": {"type": "integer", "minimum": 0},
                        "minItems": 1,
                        "description": "Mesh polygon indices that should use slot_index. Omit to assign the slot without changing faces."
                    }
                },
                "required": ["material", "object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "material": {"type": "string"},
                    "slot_index": {"type": "integer"},
                    "slots": {"type": "integer", "description": "Total material slots on the object after the assignment."},
                    "materials": {"type": "array", "items": {"type": ["string", "null"]}, "description": "Material name per slot, with null for empty slots."},
                    "assigned_faces": {"type": "integer", "description": "Number of polygons whose material_index was written."},
                    "face_indices": {"type": "array", "items": {"type": "integer"}, "description": "The face indices that were assigned."}
                },
                "required": ["object", "material", "slot_index", "slots", "materials", "assigned_faces"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"material": "Clay", "object": "Suzanne"}),
                    note: "Assign Clay to slot 0".into()
                },
                CommandExample {
                    params: json!({"material": "Eyes", "object": "Suzanne", "slot_index": 1, "face_indices": [12, 13]}),
                    note: "Use slot 1 on two specific faces".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "material.list".into(),
            category: "material".into(),
            summary: "List every material with user counts, node counts and the slots that reference it.".into(),
            description: (
                "Returns every material datablock in the current file with its real user count, node count \
                 (0 when the material has no node tree) and the object/slot pairs that reference it. \
                 Materials are sorted by name for stable diffs, so the result can be compared across edits."
            ).into(),
            when_to_use: (
                "Use to audit which materials exist and where they are used before assigning, deleting or \
                 rebuilding shaders. Use nodegraph.inspect for one material's node graph and \
                 scene.inspect for object-level detail."
            ).into(),
            side_effects: "None; pure read of the current file state.".into(),
            cost_hint: "~0.2-1 ms; O(materials + total material slots).".into(),
            params_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "count": {"type": "integer", "minimum": 0, "description": "Number of materials in the file."},
                    "materials": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "users": {"type": "integer", "minimum": 0, "description": "Blender's real user count for the datablock."},
                                "node_count": {"type": "integer", "minimum": 0},
                                "assigned_objects": {"type": "array", "items": {"type": "string"}, "description": "Objects with this material in at least one slot."},
                                "assigned_slots": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "object": {"type": "string"},
                                            "slot": {"type": "integer", "minimum": 0}
                                        },
                                        "required": ["object", "slot"]
                                    }
                                }
                            },
                            "required": ["name", "users", "node_count", "assigned_objects", "assigned_slots"]
                        }
                    }
                },
                "required": ["count", "materials"]
            }),
            examples: vec![CommandExample {
                params: json!({}),
                note: "List all materials in the file".into()
            }],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene
        }
    ]
}
