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
            "base_color": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4, "description": "Linear RGBA."},
            "metallic": {"type": "number"},
            "roughness": {"type": "number"},
            "ior": {"type": "number"},
            "alpha": {"type": "number"},
            "subsurface_weight": {"type": "number"},
            "subsurface_scale": {"type": "number"},
            "coat_weight": {"type": "number"},
            "emission_color": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4, "description": "Linear RGBA."},
            "emission_strength": {"type": "number"}
        },
        "required": ["base_color"]
    })
}

fn bump_result() -> Value {
    json!({
        "type": "object",
        "description": "State of the material's procedural bump chain.",
        "properties": {
            "enabled": {"type": "boolean"},
            "strength": {"type": ["number", "null"], "description": "Null when disabled."},
            "source": {"type": ["string", "null"], "enum": ["noise", "voronoi", null], "description": "Procedural source feeding the Bump node; null when disabled."},
            "scale": {"type": ["number", "null"], "description": "Texture scale; null when disabled."},
            "detail": {"type": ["number", "null"], "description": "Noise detail; null when disabled."}
        },
        "required": ["enabled", "strength", "source", "scale", "detail"]
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "material.create".into(),
            category: "material".into(),
            summary: "Create or update a Principled BSDF material from shorthand values (colour, roughness, metallic, emission, bump), optionally assigning it. Use nodegraph.apply for custom shader graphs.".into(),
            description: "Only explicitly supplied parameters change on an existing material of the same name.\nNumeric colours are linear scene-referred; hex strings are sRGB and converted to linear.\nnoise_scale, noise_detail or voronoi_scale build a Noise or Voronoi Texture -> Bump chain into the Principled Normal input, at strength 0.2 unless bump_strength is given.\nUse material.assign to attach an existing material to an object or to specific faces.".into(),
            side_effects: "Creates or mutates the named material datablock and its node tree, and with 'objects' sets slot 0 of the listed objects.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "detail": crate::detail_param("principled values equal to the Principled BSDF defaults, bump unless enabled, and an empty objects list."),
                    "name": {"type": "string", "minLength": 1, "description": "Material datablock name."},
                    "base_color": color_schema("Base colour as linear RGB/RGBA in 0..1, or an sRGB hex string such as '#ff6600'."),
                    "roughness": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Surface roughness; 0 is mirror."},
                    "metallic": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Metallic weight; 1 is metal."},
                    "ior": {"type": "number", "minimum": 0.0, "maximum": 1000.0, "default": 1.45, "description": "Index of refraction for dielectrics."},
                    "alpha": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Opacity; below 1 renders transparent as it is. How EEVEE blends it is Material.surface_render_method, untouched here: DITHERED (Blender's default) is stochastic and resolves with samples, BLENDED sorts and blends. blend_method is a deprecated alias of it (BLEND = BLENDED, every other value = DITHERED)."},
                    "subsurface_weight": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Subsurface scattering weight."},
                    "subsurface_scale": {"type": "number", "minimum": 0.0, "description": "Subsurface radius scale in metres."},
                    "coat_weight": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Clear-coat layer weight."},
                    "emission_color": color_schema("Emission colour as linear RGBA in 0..1, or an sRGB hex string."),
                    "emission_strength": {"type": "number", "minimum": 0.0, "description": "Emission strength of the Principled emission input."},
                    "bump_strength": {
                        "type": "number",
                        "minimum": 0.0,
                        "maximum": 10.0,
                        "description": "Procedural bump strength; 0 removes the bump chain, omit to keep the current chain."
                    },
                    "noise_scale": {"type": "number", "exclusiveMinimum": 0.0, "description": "Noise texture scale in cycles per metre; enables a noise bump."},
                    "noise_detail": {"type": "number", "minimum": 0.0, "maximum": 16.0, "description": "Noise texture fractal octaves; enables a noise bump."},
                    "voronoi_scale": {"type": "number", "exclusiveMinimum": 0.0, "description": "Voronoi cellular bump scale in cycles per metre; takes precedence over the noise bump."},
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": "Object names to receive this material in slot 0."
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
                    "node_count": {"type": "integer", "description": "Nodes in the material's node tree."},
                    "objects": {"type": "array", "items": {"type": "string"}, "description": "Objects that received the material in slot 0."},
                    "principled": principled_result(),
                    "bump": bump_result()
                },
                "required": ["name", "created", "node_count", "principled"]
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
                    params: json!({
                        "name": "RoughStone",
                        "base_color": "#8a8a85",
                        "roughness": 0.8,
                        "noise_scale": 9.0,
                        "noise_detail": 3.0,
                        "bump_strength": 0.2
                    }),
                    note: "Rough grey surface with a procedural noise bump".into()
                },
                CommandExample {
                    params: json!({
                        "name": "Coral",
                        "base_color": "#ff6600",
                        "roughness": 0.55,
                        "bump_strength": 0.35,
                        "noise_scale": 14.0,
                        "noise_detail": 4.0,
                        "objects": ["Suzanne"]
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
            summary: "Assigns an existing material to an object's material slot, optionally only to listed faces. Use material.create with 'objects' to create the material in the same step.".into(),
            description: "Material must already exist. Validates all indices and names before mutating. Idempotent. Use nodegraph.apply for the material's shader graph.".into(),
            side_effects: "Writes the object's material slots and polygon material_index values; may append empty slots.".into(),
            cost_hint: "Cheap; grows with the number of faces given.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "material": {"type": "string", "minLength": 1, "description": "Name of an existing material datablock."},
                    "object": {"type": "string", "minLength": 1, "description": "Object receiving the material."},
                    "slot_index": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 127,
                        "default": 0, "description": "Material slot to fill; slots are appended when the index is beyond the current slot count."
                    },
                    "face_indices": {
                        "type": "array",
                        "items": {"type": "integer", "minimum": 0},
                        "minItems": 1,
                        "description": "Mesh polygon indices whose material_index is set to slot_index; object must be a mesh. Omit to assign the slot without changing faces."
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
                    "slots": {"type": "integer", "description": "Total material slots after the assignment."},
                    "materials": {"type": "array", "items": {"type": ["string", "null"]}, "description": "Material name per slot, null for empty slots."},
                    "assigned_faces": {"type": "integer", "description": "Number of polygons whose material_index was written."},
                    "face_indices": {"type": "array", "items": {"type": "integer"}}
                },
                "required": ["object", "material", "slot_index", "slots", "materials", "assigned_faces"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"material": "RoughStone", "object": "Suzanne"}),
                    note: "Assign RoughStone to slot 0".into()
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
            summary: "Lists every material datablock with user count, node count and the object slots that reference it. Use nodegraph.inspect to read one material's nodes.".into(),
            description: "Materials are sorted by name. Use scene.inspect for object-level detail.".into(),
            side_effects: "".into(),
            cost_hint: "Grows with materials and slots.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "count": {"type": "integer", "minimum": 0},
                    "materials": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "users": {"type": "integer", "minimum": 0, "description": "Blender's real user count for the datablock."},
                                "node_count": {"type": "integer", "minimum": 0, "description": "0 when the material has no node tree."},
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
