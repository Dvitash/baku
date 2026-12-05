"""Core rendering command specifications: configure, preview, single frame (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

_STATS_SCHEMA = {
    "type": "object",
    "description": "Pixel luminance statistics computed from the rendered image.",
    "properties": {
        "width": {"type": "integer"},
        "height": {"type": "integer"},
        "mean_luma": {"type": "number"},
        "min_luma": {"type": "number"},
        "max_luma": {"type": "number"},
        "std_luma": {"type": "number"},
        "clipped_pct": {"type": "number"},
        "is_blank": {
            "type": "boolean",
            "description": "True when the frame is essentially black or uniform (likely a failed render).",
        },
    },
    "required": ["width", "height", "is_blank"],
}

_RENDER_RESULT_PROPS = {
    "path": {"type": "string", "description": "Absolute path of the written image file."},
    "frame": {"type": "integer"},
    "width": {"type": "integer"},
    "height": {"type": "integer"},
    "bytes": {"type": "integer"},
    "render_ms": {"type": "number"},
    "stats": _STATS_SCHEMA,
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="render.configure",
        category="render",
        summary="Configure render engine, resolution, samples, color management and output format.",
        description=(
            "Updates the active scene's render settings in place. Only supplied parameters "
            "are changed, so it is safe to call incrementally. 'samples' sets both the EEVEE "
            "taa_render_samples and Cycles samples so switching engines keeps the same budget. "
            "Color management follows Blender 5.x AgX defaults: 'view_transform', 'look', "
            "'exposure' and 'gamma'. Returns the full resulting render configuration."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "engine": {
                    "type": "string",
                    "enum": ["BLENDER_EEVEE", "CYCLES"],
                    "description": "Render engine to activate.",
                },
                "width": {"type": "integer", "minimum": 16, "maximum": 16384},
                "height": {"type": "integer", "minimum": 16, "maximum": 16384},
                "percentage": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 200,
                    "description": "Resolution percentage applied on top of width/height.",
                },
                "samples": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 4096,
                    "description": "Render samples for EEVEE (taa_render_samples) and Cycles.",
                },
                "fps": {"type": "integer", "minimum": 1, "maximum": 240},
                "frame_start": {"type": "integer", "minimum": -10000, "maximum": 100000},
                "frame_end": {"type": "integer", "minimum": -10000, "maximum": 100000},
                "frame_step": {"type": "integer", "minimum": 1, "maximum": 1000},
                "file_format": {
                    "type": "string",
                    "enum": ["PNG", "JPEG", "OPEN_EXR"],
                },
                "color_mode": {
                    "type": "string",
                    "enum": ["BW", "RGB", "RGBA"],
                },
                "film_transparent": {"type": "boolean"},
                "view_transform": {
                    "type": "string",
                    "enum": ["AgX", "Standard", "Filmic"],
                    "description": "Color-management view transform.",
                },
                "look": {
                    "type": "string",
                    "description": "Color-management look, e.g. 'AgX - Medium High Contrast' or 'None'.",
                },
                "exposure": {"type": "number", "minimum": -20.0, "maximum": 20.0},
                "gamma": {"type": "number", "minimum": 0.01, "maximum": 10.0},
                "use_shadows": {
                    "type": "boolean",
                    "description": "Enable EEVEE shadows (ignored by Cycles).",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "engine": {"type": "string"},
                "resolution": {
                    "type": "array",
                    "items": {"type": "integer"},
                    "minItems": 3,
                    "maxItems": 3,
                    "description": "[width, height, percentage].",
                },
                "samples": {"type": "integer"},
                "fps": {"type": "integer"},
                "frame_start": {"type": "integer"},
                "frame_end": {"type": "integer"},
                "frame_step": {"type": "integer"},
                "file_format": {"type": "string"},
                "color_mode": {"type": "string"},
                "film_transparent": {"type": "boolean"},
                "view_transform": {"type": "string"},
                "look": {"type": "string"},
                "exposure": {"type": "number"},
                "gamma": {"type": "number"},
                "use_shadows": {"type": "boolean"},
            },
            "required": [
                "engine",
                "resolution",
                "samples",
                "fps",
                "frame_start",
                "frame_end",
                "file_format",
                "color_mode",
                "film_transparent",
                "view_transform",
            ],
        },
        examples=[
            {
                "params": {
                    "engine": "BLENDER_EEVEE",
                    "width": 1920,
                    "height": 1080,
                    "samples": 16,
                    "view_transform": "AgX",
                    "film_transparent": False,
                },
                "note": "Production-quality EEVEE still with AgX color management",
            },
            {
                "params": {
                    "engine": "CYCLES",
                    "width": 1280,
                    "height": 720,
                    "samples": 64,
                    "file_format": "OPEN_EXR",
                    "color_mode": "RGBA",
                },
                "note": "Cycles EXR output for compositing",
            },
            {
                "params": {"width": 320, "height": 180, "percentage": 100, "samples": 4},
                "note": "Fast draft resolution for agent observe loops",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="render.preview",
        category="render",
        summary="Render a fast warm EEVEE preview PNG with tiny resolution and samples.",
        description=(
            "Temporarily overrides the scene to EEVEE at the requested small resolution "
            "(default 320x180) and sample count (default 4), renders the requested frame "
            "(default: the scene's current frame) to a PNG, then restores every original "
            "render setting in a finally block. Returns the output path, actual pixel "
            "dimensions, timing and luminance statistics. Designed for the observe-act "
            "loop: render, inspect stats/pixels, adjust, render again in the same warm daemon."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "frame": {
                    "type": "integer",
                    "description": "Frame to render (defaults to scene.frame_current).",
                },
                "width": {"type": "integer", "minimum": 16, "maximum": 16384},
                "height": {"type": "integer", "minimum": 16, "maximum": 16384},
                "samples": {"type": "integer", "minimum": 1, "maximum": 4096},
                "out": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "Output PNG file or directory. Defaults to an auto-named file in the "
                        "session's /dev/shm scratch directory."
                    ),
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": _RENDER_RESULT_PROPS,
            "required": ["path", "frame", "width", "height", "bytes", "render_ms", "stats"],
        },
        examples=[
            {
                "params": {"width": 320, "height": 180, "samples": 4},
                "note": "Default fast preview of the current frame",
            },
            {
                "params": {"frame": 12, "width": 160, "height": 90, "samples": 2, "out": "/tmp/preview.png"},
                "note": "Tiny preview of frame 12 written to an explicit path",
            },
        ],
        mutating=False,
        returns_image=True,
    ),
    CommandSpec(
        name="render.frame",
        category="render",
        summary="Render one frame with the scene's render settings (or per-call overrides).",
        description=(
            "Renders a single still using the current scene configuration. Optional "
            "per-call overrides (width, height, percentage, samples, engine, file_format) "
            "apply only for this render and are restored afterwards, as is the previous "
            "current frame. Use this for final-quality stills; use render.preview for fast "
            "iteration. Returns the image path, dimensions, bytes, render time and luminance stats."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "frame": {
                    "type": "integer",
                    "description": "Frame to render (defaults to scene.frame_current).",
                },
                "out": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "Output image file or directory. Defaults to an auto-named file in the "
                        "session's /dev/shm scratch directory."
                    ),
                },
                "width": {"type": "integer", "minimum": 16, "maximum": 16384},
                "height": {"type": "integer", "minimum": 16, "maximum": 16384},
                "percentage": {"type": "integer", "minimum": 1, "maximum": 200},
                "samples": {"type": "integer", "minimum": 1, "maximum": 4096},
                "engine": {"type": "string", "enum": ["BLENDER_EEVEE", "CYCLES"]},
                "file_format": {"type": "string", "enum": ["PNG", "JPEG", "OPEN_EXR"]},
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": _RENDER_RESULT_PROPS,
            "required": ["path", "frame", "width", "height", "bytes", "render_ms", "stats"],
        },
        examples=[
            {
                "params": {"frame": 1},
                "note": "Render frame 1 with the scene's configured resolution and samples",
            },
            {
                "params": {
                    "frame": 24,
                    "out": "/tmp/shots/hero_0024.png",
                    "width": 1920,
                    "height": 1080,
                    "samples": 64,
                },
                "note": "Full-resolution still with a temporary quality override",
            },
        ],
        mutating=False,
        returns_image=True,
    ),
]
