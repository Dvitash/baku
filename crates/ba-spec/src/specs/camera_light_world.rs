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
        "description": "HDRI rotation: a single Z yaw in degrees, or an explicit [x, y, z] Euler rotation in degrees."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "camera.configure".into(),
            category: "camera".into(),
            summary: "Create or update a camera: lens, sensor, clipping, shift, depth of field, placement and aim. Use camera.fit to compute a framing for given objects and object.transform for plain moves.".into(),
            description: (
                "Creates a camera object, or updates an existing one, with optional look-at aiming. Supports \
                 perspective and orthographic cameras, focal length, sensor width, clip range, lens shift and \
                 depth of field with either an explicit focus distance or a focus object. When 'name' is \
                 omitted the active scene camera is used (or the only camera in the scene), falling back to \
                 an object named 'Camera'. New cameras become the active scene camera when the scene has \
                 none; set_active=true always promotes the configured camera and set_active=false leaves the \
                 active camera untouched. clip_start must be greater than 0 and less than clip_end. The \
                 look-at quaternion is computed in Rust from track axis -Z and up axis +Y."
            ).into(),
            when_to_use: (
                "Use to author the shot camera (framing, lens, DOF). Use object.transform for a plain camera \
                 move without changing lens data, object.create when a bare camera object is enough, and \
                 render.configure for resolution/samples/engine settings."
            ).into(),
            side_effects: (
                "Creates or mutates the camera object and its camera datablock, and may change the scene's \
                 active camera (which changes what render.* renders). Setting focus_object creates a \
                 dependency that changes focus if that object moves."
            ).into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "detail": crate::detail_param("settings equal to a new camera's (perspective, clip 0.1..1000 m, 36 mm sensor, ortho scale 6, no shift, zero location and rotation), depth of field unless enabled, created: false and a camera that repeats name are left out."),
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Camera object name. Defaults to the active scene camera or 'Camera'."
                    },
                    "create_if_missing": {
                        "type": "boolean",
                        "description": "Create the camera object when it does not exist (default true)."
                    },
                    "set_active": {
                        "type": "boolean",
                        "description": "Make this camera the active scene camera (scene.camera)."
                    },
                    "location": vec3("World-space camera location [x, y, z] in metres."),
                    "look_at": vec3("World-space point in metres to aim the camera at (-Z track axis, +Y up)."),
                    "type": {"type": "string", "enum": ["PERSP", "ORTHO"], "description": "Camera projection type (default PERSP)."},
                    "lens": {"type": "number", "exclusiveMinimum": 0.0, "description": "Focal length in millimetres for perspective cameras (default 50)."},
                    "ortho_scale": {"type": "number", "exclusiveMinimum": 0.0, "description": "Orthographic view width in scene units (metres)."},
                    "sensor_width": {"type": "number", "exclusiveMinimum": 0.0, "description": "Camera sensor width in millimetres (default 36)."},
                    "clip_start": {"type": "number", "exclusiveMinimum": 0.0, "description": "Near clipping distance in metres (default 0.1)."},
                    "clip_end": {"type": "number", "exclusiveMinimum": 0.0, "description": "Far clipping distance in metres (default 1000); must exceed clip_start."},
                    "shift_x": {"type": "number", "description": "Horizontal lens shift in sensor units (0.1 shifts the frame by 10% of sensor width)."},
                    "shift_y": {"type": "number", "description": "Vertical lens shift in sensor units."},
                    "dof": {
                        "type": "object",
                        "description": "Depth-of-field settings.",
                        "properties": {
                            "enabled": {"type": "boolean", "description": "Enable depth of field (camera.data.dof.use_dof)."},
                            "focus_distance": {"type": "number", "exclusiveMinimum": 0.0, "description": "Focus distance in metres, used when focus_object is unset."},
                            "focus_object": {"type": ["string", "null"], "description": "Object name to focus on, or null to clear the focus object."},
                            "aperture_fstop": {"type": "number", "exclusiveMinimum": 0.0, "description": "Aperture f-stop; lower values create stronger blur."}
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
            summary: "Create or update a light: type, energy, colour, size and shape, spot and sun settings, placement and aim. Use world.configure for environment lighting.".into(),
            description: (
                "Creates a point, sun, spot or area light, or updates an existing one, with optional look-at \
                 aiming. Type-specific parameters are validated against the final light type: size/size_y/\
                 shape apply to AREA lights, spot_size_degrees/spot_blend to SPOT lights, and angle_degrees \
                 to SUN lights. Supplying a parameter that does not apply to the resulting light type raises \
                 VALIDATION_ERROR instead of silently ignoring it. shadow_soft_size applies to POINT, SPOT \
                 and SUN lights. When 'name' is omitted, the scene's only light is used if exactly one \
                 exists, otherwise a light named 'Light' is created. Spot sizes, blend and sun angle are \
                 expressed in human-friendly degrees and stored as radians."
            ).into(),
            when_to_use: (
                "Use to author lighting rigs (key/fill/rim, sun, spot). Use object.create with type='light' for \
                 a quick light with primitive params, object.transform to move or aim a light without \
                 changing its data, and world.configure for environment lighting."
            ).into(),
            side_effects: (
                "Creates or mutates the light object and its light datablock, changing illumination, shadows \
                 and render cost. Does not change the world background or material emission."
            ).into(),
            cost_hint: "Cheap; more lights cost render time.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "detail": crate::detail_param("unset settings, white colour, use_shadow true, a zero location and rotation, created: false and a light that repeats name are left out."),
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Light object name. Defaults to the scene's only light or 'Light'."
                    },
                    "create_if_missing": {
                        "type": "boolean",
                        "description": "Create the light object when it does not exist (default true)."
                    },
                    "light_type": {
                        "type": "string",
                        "enum": ["POINT", "SUN", "SPOT", "AREA"],
                        "description": "Light type. Defaults to the existing type, or POINT when creating."
                    },
                    "location": vec3("World-space light location [x, y, z] in metres."),
                    "look_at": vec3("World-space point in metres to aim the light at (-Z track axis, +Y up)."),
                    "energy": {"type": "number", "minimum": 0.0, "description": "Light power in watts (irradiance W/m^2 for sun lights)."},
                    "color": color("Linear RGB (or RGBA) colour; channels are non-negative and may exceed 1 for HDR emission."),
                    "use_shadow": {"type": "boolean", "description": "Enable shadow casting for this light."},
                    "shadow_soft_size": {
                        "type": "number",
                        "minimum": 0.0,
                        "description": "Shadow softness radius in metres for POINT, SPOT and SUN lights."
                    },
                    "size": {"type": "number", "minimum": 0.0, "description": "AREA light X size in metres (also the radius for DISK/ELLIPSE shapes)."},
                    "size_y": {"type": "number", "minimum": 0.0, "description": "AREA light Y size in metres; implies shape=RECTANGLE when shape is omitted."},
                    "shape": {"type": "string", "enum": ["SQUARE", "RECTANGLE", "DISK", "ELLIPSE"], "description": "AREA light shape."},
                    "spot_size_degrees": {"type": "number", "exclusiveMinimum": 0.0, "maximum": 180.0, "description": "SPOT cone angle in degrees."},
                    "spot_blend": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "SPOT cone edge softness, 0 = hard and 1 = fully blended."},
                    "angle_degrees": {"type": "number", "exclusiveMinimum": 0.0, "maximum": 180.0, "description": "SUN angular diameter in degrees, controlling shadow softness."}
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
                    "color": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3, "description": "Linear RGB colour."},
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
            summary: "Set the world background colour and strength, an HDRI environment and its rotation, and ambient occlusion. Use light.configure for individual lights.".into(),
            description: (
                "Configures the active scene world's Background shader and, optionally, an HDRI environment \
                 texture with rotation and strength. The world and its Background node are created when \
                 missing. hdri_rotation_degrees accepts either a single number (yaw around world Z) or an \
                 explicit [x, y, z] Euler rotation in degrees. hdri_strength overrides strength when supplied. \
                 An HDRI linked to the Background colour input takes precedence over the flat 'color' value. \
                 use_ambient_occlusion maps to EEVEE Next's fast GI setting: true enables fast GI in \
                 'AMBIENT_OCCLUSION_ONLY' mode and false disables it. No rendering is performed by this \
                 command."
            ).into(),
            when_to_use: (
                "Use to set environment lighting and background for renders. Use light.configure for discrete \
                 lamps, nodegraph.apply on a world target for custom environment shaders, and \
                 render.configure for engine/resolution settings."
            ).into(),
            side_effects: (
                "Creates or mutates the world datablock's Background node and may load an HDRI image into \
                 memory/VRAM. Affects every render and EEVEE viewport preview. A previously linked HDRI stays \
                 linked unless a new one is supplied."
            ).into(),
            cost_hint: "Cheap; loading an HDRI grows with image size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "color": color("Background RGB (or RGBA) colour, linear scene-referred; channels may exceed 1 for HDR."),
                    "strength": {"type": "number", "minimum": 0.0, "description": "Background emission strength (default 1.0)."},
                    "hdri_path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Path to an HDRI/equirectangular image file to use as the environment."
                    },
                    "hdri_rotation_degrees": rotation_degrees(),
                    "hdri_strength": {
                        "type": "number",
                        "minimum": 0.0,
                        "description": "Background strength for the HDRI; overrides 'strength' when provided."
                    },
                    "use_ambient_occlusion": {
                        "type": "boolean",
                        "description": "Enable or disable EEVEE fast-GI ambient occlusion."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "world": {"type": "string"},
                    "created": {"type": "boolean"},
                    "color": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3, "description": "Background colour as linear RGB."},
                    "strength": {"type": "number"},
                    "hdri": {
                        "anyOf": [
                            {"type": "null"},
                            {
                                "type": "object",
                                "properties": {
                                    "path": {"type": "string"},
                                    "image": {"type": "string", "description": "Image datablock name."},
                                    "rotation_degrees": vec3("Rotation as [x, y, z] Euler degrees.")
                                },
                                "required": ["path", "image", "rotation_degrees"]
                            }
                        ],
                        "description": "Active HDRI environment, or null when the background is a flat colour."
                    },
                    "use_ambient_occlusion": {"type": "boolean"},
                    "fast_gi_method": {"type": "string", "description": "EEVEE fast-GI method currently configured."}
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
