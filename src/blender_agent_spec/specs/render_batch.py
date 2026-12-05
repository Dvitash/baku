"""Batch rendering command specifications: contact sheets and frame sequences (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="render.contact_sheet",
        category="render",
        summary="Render a grid contact sheet of sampled frames with pixel-font frame labels.",
        description=(
            "Renders a list of frames (or an evenly sampled count across the scene frame range) "
            "in the warm daemon at lightweight tile resolution, composites the tiles into a "
            "cols x rows grid with dark borders, stamps a crisp 5x7 bitmap label (F001, F012, ...) "
            "on the top-left of every tile, writes a single PNG, and restores the scene render "
            "settings and current frame afterwards. Useful for fast animation review."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "frames": {
                    "type": "array",
                    "items": {"type": "integer"},
                    "minItems": 1,
                    "maxItems": 256,
                    "description": "Explicit frame numbers to render, in grid order.",
                },
                "count": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 256,
                    "description": (
                        "Number of evenly sampled frames across frame_start..frame_end. "
                        "Ignored when frames is provided."
                    ),
                },
                "frame_start": {
                    "type": "integer",
                    "description": "Sampling range start (defaults to scene.frame_start).",
                },
                "frame_end": {
                    "type": "integer",
                    "description": "Sampling range end (defaults to scene.frame_end).",
                },
                "cols": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 32,
                    "description": "Grid columns; defaults to ceil(sqrt(frame_count)).",
                },
                "tile_width": {
                    "type": "integer",
                    "minimum": 16,
                    "maximum": 2048,
                    "description": "Per-frame tile width in pixels (default 320).",
                },
                "tile_height": {
                    "type": "integer",
                    "minimum": 16,
                    "maximum": 2048,
                    "description": "Per-frame tile height in pixels (default 180).",
                },
                "samples": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 256,
                    "description": "EEVEE render samples per tile (default 4).",
                },
                "border": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 32,
                    "description": "Dark gutter/border thickness in pixels (default 2).",
                },
                "label_scale": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 16,
                    "description": "Pixel-font scale; 0 auto-sizes from tile dimensions.",
                },
                "out": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Output PNG path (defaults to a temp path in the session shm dir).",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "width": {"type": "integer"},
                "height": {"type": "integer"},
                "cols": {"type": "integer"},
                "rows": {"type": "integer"},
                "frames": {"type": "array", "items": {"type": "integer"}},
                "frame_ms": {
                    "type": "number",
                    "description": "Average per-frame render time in milliseconds.",
                },
                "frame_times_ms": {
                    "type": "array",
                    "items": {"type": "number"},
                    "description": "Per-frame render times in milliseconds, in grid order.",
                },
                "total_ms": {"type": "number"},
                "bytes": {"type": "integer"},
            },
            "required": [
                "path", "width", "height", "cols", "rows", "frames",
                "frame_ms", "total_ms", "bytes",
            ],
        },
        examples=[
            {
                "params": {
                    "frames": [1, 12, 24, 36],
                    "tile_width": 320,
                    "tile_height": 180,
                    "samples": 4,
                },
                "note": "Fast 2x2 review sheet of four key frames",
            },
            {
                "params": {"count": 9, "frame_start": 1, "frame_end": 48, "cols": 3},
                "note": "Nine frames sampled evenly across the scene range",
            },
        ],
        mutating=False,
        returns_image=True,
    ),
    CommandSpec(
        name="render.sequence",
        category="render",
        summary="Render a frame range to frame_####.png files, optionally chunked across Blender workers.",
        description=(
            "Renders frame_start..frame_end (with step) into out_dir as frame_####.png. Work is "
            "split into chunks: workers=1 renders chunk-by-chunk in the warm daemon and reports "
            "per-chunk timings; workers>1 saves a temporary .blend snapshot to the session shm "
            "directory and fans out parallel stock Blender worker subprocesses, one per chunk, "
            "then verifies every expected frame file exists. Optionally encodes the result to an "
            "H.264 MP4 with ffmpeg. Render overrides are restored afterwards."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "frame_start": {
                    "type": "integer",
                    "description": "First frame (defaults to scene.frame_start).",
                },
                "frame_end": {
                    "type": "integer",
                    "description": "Last frame (defaults to scene.frame_end).",
                },
                "step": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 1000,
                    "description": "Frame step (default 1).",
                },
                "out_dir": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Directory that receives frame_####.png files.",
                },
                "chunk_size": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 10000,
                    "description": "Frames per chunk (default 10).",
                },
                "workers": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 16,
                    "description": "Parallel Blender worker subprocesses (default 1 = warm daemon).",
                },
                "width": {
                    "type": "integer",
                    "minimum": 16,
                    "maximum": 16384,
                    "description": "Optional render width override.",
                },
                "height": {
                    "type": "integer",
                    "minimum": 16,
                    "maximum": 16384,
                    "description": "Optional render height override.",
                },
                "percentage": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "description": "Optional resolution percentage override.",
                },
                "samples": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 4096,
                    "description": "Optional render samples override.",
                },
                "fps": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 240,
                    "description": "FPS used when encoding MP4 (defaults to scene.render.fps).",
                },
                "encode_mp4": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "Optional MP4 output path (relative paths resolve inside out_dir). "
                        "Requires ffmpeg on PATH."
                    ),
                },
            },
            "required": ["out_dir"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "out_dir": {"type": "string"},
                "frames_rendered": {"type": "integer"},
                "frame_files": {"type": "array", "items": {"type": "string"}},
                "chunks": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "start": {"type": "integer"},
                            "end": {"type": "integer"},
                            "ms": {"type": "number"},
                        },
                        "required": ["start", "end", "ms"],
                    },
                },
                "total_ms": {"type": "number"},
                "video_path": {"type": ["string", "null"]},
            },
            "required": [
                "out_dir", "frames_rendered", "frame_files", "chunks",
                "total_ms", "video_path",
            ],
        },
        examples=[
            {
                "params": {"frame_start": 1, "frame_end": 48, "out_dir": "/tmp/shot", "chunk_size": 8},
                "note": "Warm-daemon chunked sequence render",
            },
            {
                "params": {
                    "frame_start": 1,
                    "frame_end": 96,
                    "out_dir": "/tmp/shot",
                    "chunk_size": 12,
                    "workers": 4,
                    "encode_mp4": "/tmp/shot/sequence.mp4",
                },
                "note": "Parallel worker chunks plus MP4 encode",
            },
        ],
        mutating=False,
    ),
]
