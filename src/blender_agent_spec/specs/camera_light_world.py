"""Camera, light, and World configuration command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

_VEC3 = {
    "type": "array",
    "items": {"type": "number"},
    "minItems": 3,
    "maxItems": 3,
}

_COLOR = {
    "type": "array",
    "items": {"type": "number", "minimum": 0.0},
    "minItems": 3,
    "maxItems": 4,
    "description": "RGB (or RGBA) color; values are non-negative and may exceed 1 for HDR emission.",
}

_ROTATION_DEGREES = {
    "anyOf": [
        {"type": "number", "description": "Yaw around the world Z axis, in degrees."},
        {
            "type": "array",
            "items": {"type": "number"},
            "minItems": 3,
            "maxItems": 3,
            "description": "Explicit XYZ Euler rotation, in degrees.",
        },
    ],
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="camera.configure",
        category="camera",
        summary="Create or update a camera object and its lens, clipping, shift, and DOF settings.",
        description=(
            "Creates a camera object (or updates an existing one) with optional look-at aiming. "
            "Supports perspective and orthographic cameras, focal length, sensor width, clip range, "
            "lens shift, and depth of field with a focus distance or focus object. "
            "When 'name' is omitted, the active scene camera is used (or the only camera in the scene), "
            "falling back to an object named 'Camera'. New cameras become the active scene camera when the "
            "scene has none; set_active=true always promotes the configured camera and set_active=false "
            "leaves the active camera untouched. clip_start must be greater than 0 and less than clip_end."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Camera object name. Defaults to the active scene camera or 'Camera'.",
                },
                "create_if_missing": {
                    "type": "boolean",
                    "description": "Create the camera object when it does not exist. Default true.",
                },
                "set_active": {
                    "type": "boolean",
                    "description": "Make this camera the active scene camera (scene.camera).",
                },
                "location": {
                    **_VEC3,
                    "description": "World-space camera location [x, y, z].",
                },
                "look_at": {
                    **_VEC3,
                    "description": "World-space point to aim the camera at (-Z track axis, Y up).",
                },
                "type": {
                    "type": "string",
                    "enum": ["PERSP", "ORTHO"],
                    "description": "Camera projection type.",
                },
                "lens": {
                    "type": "number",
                    "exclusiveMinimum": 0.0,
                    "description": "Focal length in millimetres (perspective cameras).",
                },
                "ortho_scale": {
                    "type": "number",
                    "exclusiveMinimum": 0.0,
                    "description": "Orthographic view width in scene units.",
                },
                "sensor_width": {
                    "type": "number",
                    "exclusiveMinimum": 0.0,
                    "description": "Camera sensor width in millimetres.",
                },
                "clip_start": {
                    "type": "number",
                    "exclusiveMinimum": 0.0,
                    "description": "Near clipping distance.",
                },
                "clip_end": {
                    "type": "number",
                    "exclusiveMinimum": 0.0,
                    "description": "Far clipping distance.",
                },
                "shift_x": {
                    "type": "number",
                    "description": "Horizontal lens shift in sensor units.",
                },
                "shift_y": {
                    "type": "number",
                    "description": "Vertical lens shift in sensor units.",
                },
                "dof": {
                    "type": "object",
                    "properties": {
                        "enabled": {
                            "type": "boolean",
                            "description": "Enable depth of field (camera.data.dof.use_dof).",
                        },
                        "focus_distance": {
                            "type": "number",
                            "exclusiveMinimum": 0.0,
                            "description": "Focus distance in scene units (used when focus_object is unset).",
                        },
                        "focus_object": {
                            "type": ["string", "null"],
                            "description": "Object name to focus on, or null to clear the focus object.",
                        },
                        "aperture_fstop": {
                            "type": "number",
                            "exclusiveMinimum": 0.0,
                            "description": "Aperture f-stop; lower values create stronger blur.",
                        },
                    },
                    "additionalProperties": False,
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "camera": {"type": "string", "description": "Camera datablock name."},
                "created": {"type": "boolean"},
                "active": {"type": "boolean", "description": "True when this is the scene's active camera."},
                "type": {"type": "string", "enum": ["PERSP", "ORTHO", "PANO", "CUSTOM"]},
                "location": _VEC3,
                "rotation_euler": _VEC3,
                "lens": {"type": "number"},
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
                        "aperture_fstop": {"type": "number"},
                    },
                    "required": ["enabled", "focus_distance", "focus_object", "aperture_fstop"],
                },
            },
            "required": [
                "name",
                "camera",
                "created",
                "active",
                "type",
                "location",
                "rotation_euler",
                "lens",
                "clip_start",
                "clip_end",
                "dof",
            ],
        },
        examples=[
            {
                "params": {
                    "name": "HeroCam",
                    "location": [7.0, -7.0, 5.0],
                    "look_at": [0.0, 0.0, 1.0],
                    "lens": 50.0,
                },
                "note": "Create a 50 mm camera aimed at a hero object",
            },
            {
                "params": {
                    "name": "HeroCam",
                    "type": "ORTHO",
                    "ortho_scale": 12.0,
                    "dof": {"enabled": True, "focus_distance": 8.0, "aperture_fstop": 2.8},
                },
                "note": "Switch an existing camera to orthographic with shallow DOF",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="light.configure",
        category="light",
        summary="Create or update a light object with type-specific shape, size, energy, and spot/sun settings.",
        description=(
            "Creates a point, sun, spot, or area light (or updates an existing one), with optional "
            "look-at aiming. Type-specific parameters are validated against the final light type: "
            "size/size_y/shape apply to AREA lights, spot_size_degrees/spot_blend to SPOT lights, and "
            "angle_degrees to SUN lights. Providing a parameter that does not apply to the resulting "
            "light type raises VALIDATION_ERROR instead of silently ignoring it. shadow_soft_size applies "
            "to POINT, SPOT, and SUN lights. When 'name' is omitted, the scene's only light is used if "
            "there is exactly one, otherwise a light named 'Light' is created. Spot sizes, blend, and sun "
            "angle are expressed in human-friendly degrees and stored as radians."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Light object name. Defaults to the only light in the scene or 'Light'.",
                },
                "create_if_missing": {
                    "type": "boolean",
                    "description": "Create the light object when it does not exist. Default true.",
                },
                "light_type": {
                    "type": "string",
                    "enum": ["POINT", "SUN", "SPOT", "AREA"],
                    "description": "Light type. Defaults to the existing type, or POINT when creating.",
                },
                "location": {
                    **_VEC3,
                    "description": "World-space light location [x, y, z].",
                },
                "look_at": {
                    **_VEC3,
                    "description": "World-space point to aim the light at (-Z track axis, Y up).",
                },
                "energy": {
                    "type": "number",
                    "minimum": 0.0,
                    "description": "Light energy in watts (irradiance for sun lights).",
                },
                "color": _COLOR,
                "use_shadow": {
                    "type": "boolean",
                    "description": "Enable shadow casting for this light.",
                },
                "shadow_soft_size": {
                    "type": "number",
                    "minimum": 0.0,
                    "description": "Shadow softness radius for POINT, SPOT, and SUN lights.",
                },
                "size": {
                    "type": "number",
                    "minimum": 0.0,
                    "description": "AREA light size in scene units (X size for rectangular/elliptical shapes).",
                },
                "size_y": {
                    "type": "number",
                    "minimum": 0.0,
                    "description": "AREA light Y size. Implies shape=RECTANGLE when shape is omitted.",
                },
                "shape": {
                    "type": "string",
                    "enum": ["SQUARE", "RECTANGLE", "DISK", "ELLIPSE"],
                    "description": "AREA light shape.",
                },
                "spot_size_degrees": {
                    "type": "number",
                    "exclusiveMinimum": 0.0,
                    "maximum": 180.0,
                    "description": "SPOT cone angle in degrees.",
                },
                "spot_blend": {
                    "type": "number",
                    "minimum": 0.0,
                    "maximum": 1.0,
                    "description": "SPOT cone edge softness (0 = hard, 1 = fully blended).",
                },
                "angle_degrees": {
                    "type": "number",
                    "exclusiveMinimum": 0.0,
                    "maximum": 180.0,
                    "description": "SUN angular diameter in degrees (soft-shadow size).",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "light": {"type": "string", "description": "Light datablock name."},
                "created": {"type": "boolean"},
                "light_type": {"type": "string", "enum": ["POINT", "SUN", "SPOT", "AREA"]},
                "location": _VEC3,
                "rotation_euler": _VEC3,
                "energy": {"type": "number"},
                "color": {
                    "type": "array",
                    "items": {"type": "number"},
                    "minItems": 3,
                    "maxItems": 3,
                },
                "use_shadow": {"type": "boolean"},
                "shadow_soft_size": {"type": ["number", "null"]},
                "size": {"type": ["number", "null"]},
                "size_y": {"type": ["number", "null"]},
                "shape": {"type": ["string", "null"]},
                "spot_size_degrees": {"type": ["number", "null"]},
                "spot_blend": {"type": ["number", "null"]},
                "angle_degrees": {"type": ["number", "null"]},
            },
            "required": [
                "name",
                "light",
                "created",
                "light_type",
                "location",
                "rotation_euler",
                "energy",
                "color",
                "use_shadow",
            ],
        },
        examples=[
            {
                "params": {
                    "name": "KeyArea",
                    "light_type": "AREA",
                    "location": [3.0, -3.0, 4.0],
                    "look_at": [0.0, 0.0, 1.0],
                    "energy": 500.0,
                    "color": [1.0, 0.85, 0.7],
                    "size": 3.0,
                    "size_y": 1.5,
                },
                "note": "Warm rectangular key light",
            },
            {
                "params": {
                    "name": "RimSpot",
                    "light_type": "SPOT",
                    "location": [-3.0, 3.0, 4.0],
                    "look_at": [0.0, 0.0, 1.0],
                    "energy": 800.0,
                    "spot_size_degrees": 45.0,
                    "spot_blend": 0.3,
                    "shadow_soft_size": 0.5,
                },
                "note": "Soft-edged spot light",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="world.configure",
        category="world",
        summary="Configure the active scene World background color, strength, HDRI environment, rotation, and AO.",
        description=(
            "Configures the active scene World's Background shader and, optionally, an HDRI environment "
            "texture with rotation and strength. The World and its Background node are created when "
            "missing. hdri_rotation_degrees accepts either a single number (yaw around world Z) or an "
            "explicit [x, y, z] Euler rotation in degrees. hdri_strength overrides strength when supplied. "
            "An HDRI linked to the Background color takes precedence over the flat 'color' value. "
            "use_ambient_occlusion is mapped to EEVEE Next's fast GI setting: true enables fast GI in "
            "'AMBIENT_OCCLUSION_ONLY' mode and false disables it. Rendering is not performed by this command."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "color": _COLOR,
                "strength": {
                    "type": "number",
                    "minimum": 0.0,
                    "description": "Background emission strength.",
                },
                "hdri_path": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Path to an HDRI/equirectangular image file to use as the environment.",
                },
                "hdri_rotation_degrees": _ROTATION_DEGREES,
                "hdri_strength": {
                    "type": "number",
                    "minimum": 0.0,
                    "description": "Background strength for the HDRI; overrides 'strength' when provided.",
                },
                "use_ambient_occlusion": {
                    "type": "boolean",
                    "description": "Enable/disable EEVEE fast-GI ambient occlusion.",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "world": {"type": "string"},
                "created": {"type": "boolean"},
                "color": {
                    "type": "array",
                    "items": {"type": "number"},
                    "minItems": 3,
                    "maxItems": 3,
                },
                "strength": {"type": "number"},
                "hdri": {
                    "anyOf": [
                        {"type": "null"},
                        {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "image": {"type": "string"},
                                "rotation_degrees": _VEC3,
                            },
                            "required": ["path", "image", "rotation_degrees"],
                        },
                    ]
                },
                "use_ambient_occlusion": {"type": "boolean"},
                "fast_gi_method": {"type": "string"},
            },
            "required": ["world", "created", "color", "strength", "hdri", "use_ambient_occlusion"],
        },
        examples=[
            {
                "params": {"color": [0.05, 0.08, 0.12], "strength": 0.8},
                "note": "Cool dark studio background",
            },
            {
                "params": {
                    "hdri_path": "/assets/studio.hdr",
                    "hdri_rotation_degrees": 90.0,
                    "hdri_strength": 1.5,
                    "use_ambient_occlusion": True,
                },
                "note": "Rotated HDRI environment with ambient occlusion",
            },
        ],
        mutating=True,
    ),
]
