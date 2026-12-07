use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn vec3(description: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "number"},
        "minItems": 3,
        "maxItems": 3,
        "description": description
    })
}

fn color(description: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "number", "minimum": 0.0},
        "minItems": 3,
        "maxItems": 4,
        "description": description
    })
}

fn rotation_degrees() -> Value {
    json!({
        "anyOf": [
            {"type": "number", "description": "Yaw around the world Z axis, in degrees."},
            {
                "type": "array",
                "items": {"type": "number"},
                "minItems": 3,
                "maxItems": 3,
                "description": "Explicit XYZ Euler rotation, in degrees."
            }
        ],
        "description": "HDRI rotation in degrees: a single Z yaw, or an explicit [x, y, z] Euler."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "camera.configure".into(),
            category: "camera".into(),
            summary: "Create or update a camera: lens, sensor, clipping, shift, depth of field, placement and aim. Use camera.fit to compute a framing for given objects.".into(),
            description: "A new camera becomes the scene's active camera only when the scene has none.\nUse object.transform for a plain camera move, object.create for a bare camera object, render.configure for resolution/samples/engine.".into(),
            side_effects: "Creates or mutates the camera object and its camera datablock, and may change scene.camera.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "detail": crate::detail_param("settings equal to a new camera's (perspective, 50 mm lens, 36 mm sensor, clip 0.1 to 1000 m, ortho scale 6, no shift, a zero location and rotation), depth of field unless enabled, created: false, and a camera that repeats name."),
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Camera object name. Defaults to the active scene camera, else the scene's only camera, else an object named 'Camera'."
                    },
                    "create_if_missing": {
                        "type": "boolean",
                        "default": true, "description": "Create the camera object when no camera resolves from name."
                    },
                    "set_active": {
                        "type": "boolean",
                        "description": "True promotes this camera to scene.camera; false leaves the active camera untouched."
                    },
                    "location": vec3("World-space camera location [x, y, z] in metres."),
                    "look_at": vec3("World-space point in metres to aim the camera at; rotation is computed from track axis -Z and up axis +Y."),
                    "type": {"type": "string", "enum": ["PERSP", "ORTHO"], "default": "PERSP", "description": "Camera projection type."},
                    "lens": {"type": "number", "exclusiveMinimum": 0.0, "default": 50, "description": "Focal length in millimetres, for PERSP cameras."},
                    "ortho_scale": {"type": "number", "exclusiveMinimum": 0.0, "description": "Orthographic view width in metres (default 6)."},
                    "sensor_width": {"type": "number", "exclusiveMinimum": 0.0, "default": 36, "description": "Camera sensor width in millimetres."},
                    "clip_start": {"type": "number", "exclusiveMinimum": 0.0, "default": 0.1, "description": "Near clipping distance in metres; must be greater than 0."},
                    "clip_end": {"type": "number", "exclusiveMinimum": 0.0, "default": 1000, "description": "Far clipping distance in metres; must exceed clip_start."},
                    "shift_x": {"type": "number", "description": "Horizontal lens shift as a fraction of sensor width."},
                    "shift_y": {"type": "number", "description": "Vertical lens shift as a fraction of sensor width."},
                    "dof": {
                        "type": "object",
                        "description": "Depth-of-field settings.",
                        "properties": {
                            "enabled": {"type": "boolean", "description": "Enable depth of field (camera.data.dof.use_dof)."},
                            "focus_distance": {"type": "number", "exclusiveMinimum": 0.0, "description": "Focus distance in metres; used only when focus_object is unset."},
                            "focus_object": {"type": ["string", "null"], "description": "Object name to focus on, which makes focus follow that object's motion, or null to clear it."},
                            "aperture_fstop": {"type": "number", "exclusiveMinimum": 0.0, "description": "Aperture f-stop; lower values blur more."}
                        },
                        "additionalProperties": false
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "camera": {"type": "string", "description": "Camera datablock name."},
                    "created": {"type": "boolean"},
                    "active": {"type": "boolean", "description": "True when this is the scene's active camera."},
                    "type": {"type": "string", "enum": ["PERSP", "ORTHO", "PANO", "CUSTOM"]},
                    "location": vec3("Final world location in metres."),
                    "rotation_euler": vec3("Final local Euler rotation in radians."),
                    "lens": {"type": "number", "description": "Focal length in millimetres."},
                    "ortho_scale": {"type": "number"},
                    "sensor_width": {"type": "number"},
                    "clip_start": {"type": "number"},
                    "clip_end": {"type": "number"},
                    "shift_x": {"type": "number"},
                    "shift_y": {"type": "number"},
                    "dof": {
                        "type": "object",
                        "properties": {
                            "enabled": {"type": "boolean"},
                            "focus_distance": {"type": "number"},
                            "focus_object": {"type": ["string", "null"]},
                            "aperture_fstop": {"type": "number"}
                        },
                        "required": ["enabled", "focus_distance", "focus_object", "aperture_fstop"]
                    }
                },
                "required": ["name", "active", "lens"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "name": "HeroCam",
                        "location": [7.0, -7.0, 5.0],
                        "look_at": [0.0, 0.0, 1.0],
                        "lens": 50.0
                    }),
                    note: "Create a 50 mm camera aimed at a hero object".into()
                },
                CommandExample {
                    params: json!({
                        "name": "HeroCam",
                        "type": "ORTHO",
                        "ortho_scale": 12.0,
                        "dof": {"enabled": true, "focus_distance": 8.0, "aperture_fstop": 2.8}
                    }),
                    note: "Switch an existing camera to orthographic with shallow DOF".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "light.configure".into(),
            category: "light".into(),
            summary: "Create or update a point, sun, spot or area light: energy, colour, size and shape, spot and sun settings, placement and look-at aiming. Use world.configure for environment lighting.".into(),
            description: "Type-specific params are validated against the final light type; one that does not apply raises VALIDATION_ERROR.\nAREA: size, size_y, shape. SPOT: spot_size_degrees, spot_blend. SUN: angle_degrees. POINT/SPOT/SUN: shadow_soft_size.\nobject.transform moves or aims a light without touching its light datablock; object.create with type='light' makes one with primitive params.".into(),
            side_effects: "Creates or mutates the light object and its light datablock.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "detail": crate::detail_param("unset settings, white colour, use_shadow true, a zero location and rotation, created: false, and a light that repeats name."),
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Light object name. Defaults to the scene's only light when exactly one exists, otherwise a light named 'Light'."
                    },
                    "create_if_missing": {
                        "type": "boolean",
                        "default": true, "description": "Create the light object when it does not exist."
                    },
                    "light_type": {
                        "type": "string",
                        "enum": ["POINT", "SUN", "SPOT", "AREA"],
                        "description": "Defaults to the existing light's type, or POINT when creating."
                    },
                    "location": vec3("World-space light location in metres."),
                    "look_at": vec3("World-space point in metres to aim the light at, using the -Z track axis and +Y up."),
                    "energy": {"type": "number", "minimum": 0.0, "description": "Radiant power in watts, or W/m^2 irradiance for SUN."},
                    "color": color("Linear RGB or RGBA; channels are non-negative and may exceed 1 for HDR emission."),
                    "use_shadow": {"type": "boolean", "description": "Enable shadow casting for this light."},
                    "shadow_soft_size": {
                        "type": "number",
                        "minimum": 0.0,
                        "description": "Shadow softness radius in metres."
                    },
                    "size": {"type": "number", "minimum": 0.0, "description": "AREA light X size in metres, and the radius for DISK and ELLIPSE shapes."},
                    "size_y": {"type": "number", "minimum": 0.0, "description": "AREA light Y size in metres; implies shape=RECTANGLE when shape is omitted."},
                    "shape": {"type": "string", "enum": ["SQUARE", "RECTANGLE", "DISK", "ELLIPSE"], "description": "AREA light shape."},
                    "spot_size_degrees": {"type": "number", "exclusiveMinimum": 0.0, "maximum": 180.0, "description": "SPOT cone angle."},
                    "spot_blend": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "SPOT cone edge softness, from hard to fully blended."},
                    "angle_degrees": {"type": "number", "exclusiveMinimum": 0.0, "maximum": 180.0, "description": "SUN angular diameter, controlling shadow softness."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "light": {"type": "string", "description": "Light datablock name."},
                    "created": {"type": "boolean"},
                    "light_type": {"type": "string", "enum": ["POINT", "SUN", "SPOT", "AREA"]},
                    "location": vec3("Final world location in metres."),
                    "rotation_euler": vec3("Final local Euler rotation in radians."),
                    "energy": {"type": "number"},
                    "color": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3, "description": "Linear RGB."},
                    "use_shadow": {"type": "boolean"},
                    "shadow_soft_size": {"type": ["number", "null"]},
                    "size": {"type": ["number", "null"]},
                    "size_y": {"type": ["number", "null"]},
                    "shape": {"type": ["string", "null"]},
                    "spot_size_degrees": {"type": ["number", "null"]},
                    "spot_blend": {"type": ["number", "null"]},
                    "angle_degrees": {"type": ["number", "null"]}
                },
                "required": ["name", "light_type", "energy"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "name": "KeyArea",
                        "light_type": "AREA",
                        "location": [3.0, -3.0, 4.0],
                        "look_at": [0.0, 0.0, 1.0],
                        "energy": 500.0,
                        "color": [1.0, 0.85, 0.7],
                        "size": 3.0,
                        "size_y": 1.5
                    }),
                    note: "Warm rectangular key light".into()
                },
                CommandExample {
                    params: json!({
                        "name": "RimSpot",
                        "light_type": "SPOT",
                        "location": [-3.0, 3.0, 4.0],
                        "look_at": [0.0, 0.0, 1.0],
                        "energy": 800.0,
                        "spot_size_degrees": 45.0,
                        "spot_blend": 0.3,
                        "shadow_soft_size": 0.5
                    }),
                    note: "Soft-edged spot light".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "world.configure".into(),
            category: "world".into(),
            summary: "Sets the active scene world's background colour and strength, HDRI environment and rotation, and EEVEE ambient occlusion. Use light.configure for individual lights.".into(),
            description: "World datablock and its Background node are created when missing.\nA linked HDRI takes precedence over `color`.\nuse_ambient_occlusion true sets EEVEE fast GI to 'AMBIENT_OCCLUSION_ONLY' mode.\nCustom environment shaders: nodegraph.apply on a world target. Renders nothing.".into(),
            side_effects: "Creates or mutates the world's Background node and may load an HDRI image into memory/VRAM; a previously linked HDRI stays linked unless a new one is supplied. Affects every render and the EEVEE viewport preview.".into(),
            cost_hint: "Cheap; grows with HDRI image size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "color": color("Background RGB(A), linear scene-referred; channels may exceed 1 for HDR."),
                    "strength": {"type": "number", "minimum": 0.0, "default": 1, "description": "Background emission strength."},
                    "hdri_path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Path to an HDRI/equirectangular image file for the environment."
                    },
                    "hdri_rotation_degrees": rotation_degrees(),
                    "hdri_strength": {
                        "type": "number",
                        "minimum": 0.0,
                        "description": "Background strength for the HDRI; overrides `strength` when supplied."
                    },
                    "use_ambient_occlusion": {
                        "type": "boolean",
                        "description": "Enables or disables EEVEE fast-GI ambient occlusion."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "world": {"type": "string"},
                    "created": {"type": "boolean"},
                    "color": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3, "description": "Resulting background colour as linear RGB."},
                    "strength": {"type": "number"},
                    "hdri": {
                        "anyOf": [
                            {"type": "null"},
                            {
                                "type": "object",
                                "properties": {
                                    "path": {"type": "string"},
                                    "image": {"type": "string", "description": "Image datablock name."},
                                    "rotation_degrees": vec3("[x, y, z] Euler rotation.")
                                },
                                "required": ["path", "image", "rotation_degrees"]
                            }
                        ],
                        "description": "Active HDRI environment; null when the background is a flat colour."
                    },
                    "use_ambient_occlusion": {"type": "boolean"},
                    "fast_gi_method": {"type": "string", "description": "EEVEE fast-GI method now configured."}
                },
                "required": ["world", "created", "color", "strength", "hdri", "use_ambient_occlusion"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"color": [0.05, 0.08, 0.12], "strength": 0.8}),
                    note: "Cool dark studio background".into()
                },
                CommandExample {
                    params: json!({
                        "hdri_path": "/assets/studio.hdr",
                        "hdri_rotation_degrees": 90.0,
                        "hdri_strength": 1.5,
                        "use_ambient_occlusion": true
                    }),
                    note: "Rotated HDRI environment with ambient occlusion".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        }
    ]
}
