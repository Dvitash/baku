"""Session and daemon lifecycle command specifications (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="session.ping",
        category="session",
        summary="Health-check the daemon and query Blender/GPU status.",
        description=(
            "Lightweight liveness probe returning Blender version, daemon uptime, "
            "and Vulkan/GPU backend status. Optionally initializes the GPU module."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "init_gpu": {
                    "type": "boolean",
                    "description": "Call gpu.init() if GPU has not been initialized yet.",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "pong": {"type": "boolean"},
                "session_id": {"type": "string"},
                "blender_version": {"type": "string"},
                "uptime_s": {"type": "number"},
                "gpu_backend": {"type": "string"},
                "gpu_renderer": {"type": "string"},
                "gpu_vendor": {"type": "string"},
            },
            "required": ["pong", "session_id", "blender_version", "uptime_s"],
        },
        examples=[
            {"params": {}, "note": "Basic liveness ping"},
            {"params": {"init_gpu": True}, "note": "Ping and initialize GPU backend"},
        ],
        mutating=False,
    ),
    CommandSpec(
        name="session.info",
        category="session",
        summary="Return daemon state, GPU details, loaded file, and snapshot summary.",
        description=(
            "Returns runtime metadata about the warm headless Blender session including "
            "version, GPU renderer, dirty flag, active .blend path, command count, "
            "registered command count, and snapshot stack summary."
        ),
        params_schema={
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "session_id": {"type": "string"},
                "pid": {"type": "integer"},
                "blender_version": {"type": "string"},
                "uptime_s": {"type": "number"},
                "command_count": {"type": "integer"},
                "registered_commands": {"type": "integer"},
                "commands": {"type": "array", "items": {"type": "string"}},
                "dirty": {"type": "boolean"},
                "filepath": {"type": "string"},
                "gpu": {"type": "object"},
                "scene_name": {"type": "string"},
                "objects_count": {"type": "integer"},
                "current_branch": {"type": "string"},
                "current_snapshot": {"type": ["string", "null"]},
                "snapshots_count": {"type": "integer"},
            },
            "required": ["session_id", "pid", "blender_version", "objects_count"],
        },
        examples=[{"params": {}, "note": "Inspect warm daemon session metadata"}],
        mutating=False,
    ),
    CommandSpec(
        name="session.reset",
        category="session",
        summary="Reset Blender to a clean empty scene with EEVEE defaults.",
        description=(
            "Loads empty factory settings, creates a clean World shader, and configures "
            "EEVEE render defaults so subsequent commands start from a deterministic state."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "width": {"type": "integer", "minimum": 16, "maximum": 16384},
                "height": {"type": "integer", "minimum": 16, "maximum": 16384},
                "percentage": {"type": "integer", "minimum": 1, "maximum": 200},
                "samples": {"type": "integer", "minimum": 1, "maximum": 4096},
                "fps": {"type": "integer", "minimum": 1, "maximum": 240},
                "frame_start": {"type": "integer"},
                "frame_end": {"type": "integer"},
                "clear_snapshots": {
                    "type": "boolean",
                    "description": "Also delete saved /dev/shm snapshots for this session.",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "objects": {"type": "integer"},
                "engine": {"type": "string"},
                "resolution": {"type": "array", "items": {"type": "integer"}},
                "fps": {"type": "integer"},
            },
            "required": ["objects", "engine", "resolution"],
        },
        examples=[
            {"params": {}, "note": "Reset to clean 1080p EEVEE scene"},
            {"params": {"width": 640, "height": 360, "samples": 8}, "note": "Fast preview scene"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="session.open",
        category="session",
        summary="Open an existing .blend file in the warm daemon.",
        description=(
            "Opens a .blend file on disk. Python script auto-execution is disabled by default "
            "for safety; pass load_ui=False (always headless) and optionally allow_scripts=True."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "path": {"type": "string", "minLength": 1},
            },
            "required": ["path"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "objects": {"type": "integer"},
                "scene": {"type": "string"},
            },
            "required": ["path", "objects", "scene"],
        },
        examples=[{"params": {"path": "/tmp/scene.blend"}, "note": "Open a .blend file"}],
        mutating=True,
    ),
    CommandSpec(
        name="session.save",
        category="session",
        summary="Save the current Blender scene to a .blend file.",
        description=(
            "Writes the current Blender file to disk, creating parent directories if needed. "
            "Supports copy=True to write without changing the active filepath."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "path": {"type": "string", "minLength": 1},
                "copy": {"type": "boolean"},
                "compress": {"type": "boolean"},
            },
            "required": ["path"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "bytes": {"type": "integer"},
            },
            "required": ["path", "bytes"],
        },
        examples=[{"params": {"path": "/tmp/out.blend"}, "note": "Save scene to disk"}],
        mutating=True,
    ),
    CommandSpec(
        name="session.shutdown",
        category="session",
        summary="Gracefully shut down the headless Blender daemon.",
        description=(
            "Stops the daemon event loop, cleans up temporary /dev/shm snapshots and the "
            "Unix socket, and exits the Blender process cleanly."
        ),
        params_schema={
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "bye": {"type": "boolean"},
                "session_id": {"type": "string"},
            },
            "required": ["bye", "session_id"],
        },
        examples=[{"params": {}, "note": "Stop the daemon cleanly"}],
        mutating=True,
    ),
]
