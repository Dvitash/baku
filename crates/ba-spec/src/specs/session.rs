use crate::schema::{CommandExample, CommandSpec};
use serde_json::json;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "session.ping".into(),
            category: "session".into(),
            summary: "Health-check the in-process Blender daemon and query GPU status.".into(),
            description: "Lightweight liveness probe returning Blender version, uptime, and Vulkan GPU backend info.".into(),
            when_to_use: "Use to verify a session is alive or inspect GPU readiness before rendering.".into(),
            side_effects: "None (optionally initializes Vulkan offscreen context if init_gpu=true).".into(),
            cost_hint: "< 1 ms".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "init_gpu": {"type": "boolean", "description": "Initialize Vulkan GPU backend if not yet active."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "pong": {"type": "boolean"},
                    "session_id": {"type": "string"},
                    "blender_version": {"type": "string"},
                    "uptime_s": {"type": "number"},
                    "gpu": {"type": "object"}
                },
                "required": ["pong", "session_id", "blender_version"]
            }),
            examples: vec![CommandExample { params: json!({}), note: "Basic ping".into() }],
            mutating: false,
            returns_image: false,
        },
        CommandSpec {
            name: "session.info".into(),
            category: "session".into(),
            summary: "Return daemon metadata, registered commands, GPU info, and snapshot counts.".into(),
            description: "Inspects the live in-process Blender session state including PID, uptime, dirty flag, active snapshot branch, and registered command list.".into(),
            when_to_use: "Use at the start of a workflow or after crash recovery to inspect session state.".into(),
            side_effects: "None.".into(),
            cost_hint: "< 1 ms".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "session_id": {"type": "string"},
                    "pid": {"type": "integer"},
                    "blender_version": {"type": "string"},
                    "registered_commands": {"type": "integer"},
                    "commands": {"type": "array", "items": {"type": "string"}}
                }
            }),
            examples: vec![CommandExample { params: json!({}), note: "Inspect session".into() }],
            mutating: false,
            returns_image: false,
        },
        CommandSpec {
            name: "session.reset".into(),
            category: "session".into(),
            summary: "Reset Blender to a clean empty scene with EEVEE defaults.".into(),
            description: "Loads an empty startup scene and configures resolution, samples, and FPS.".into(),
            when_to_use: "Use before building a new scene from scratch.".into(),
            side_effects: "Replaces the active scene in memory; optionally clears /dev/shm snapshots.".into(),
            cost_hint: "~15-30 ms".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "width": {"type": "integer", "minimum": 16, "maximum": 16384},
                    "height": {"type": "integer", "minimum": 16, "maximum": 16384},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 4096},
                    "fps": {"type": "integer", "minimum": 1, "maximum": 240},
                    "clear_snapshots": {"type": "boolean"}
                },
                "additionalProperties": false
            }),
            result_schema: json!({"type": "object", "properties": {"objects": {"type": "integer"}}}),
            examples: vec![CommandExample { params: json!({"width": 1920, "height": 1080, "samples": 16}), note: "Clean 1080p scene".into() }],
            mutating: true,
            returns_image: false,
        },
        CommandSpec {
            name: "session.open".into(),
            category: "session".into(),
            summary: "Open an existing .blend file directly in-process.".into(),
            description: "Reads a .blend file via WM_file_read (auto-exec disabled by default).".into(),
            when_to_use: "Use to load a production scene such as clay.blend into the warm daemon.".into(),
            side_effects: "Replaces current scene in memory.".into(),
            cost_hint: "~20 ms for 11 MB scene".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "minLength": 1},
                    "allow_scripts": {"type": "boolean"}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({"type": "object", "properties": {"path": {"type": "string"}, "objects": {"type": "integer"}}}),
            examples: vec![CommandExample { params: json!({"path": "/tmp/scene.blend"}), note: "Open .blend".into() }],
            mutating: true,
            returns_image: false,
        },
        CommandSpec {
            name: "session.save".into(),
            category: "session".into(),
            summary: "Save the current scene to a .blend file on disk.".into(),
            description: "Writes the current Main datablocks via BLO_write_file.".into(),
            when_to_use: "Use to persist finished scenes to disk (use snapshot.save for fast /dev/shm undo).".into(),
            side_effects: "Writes file to disk.".into(),
            cost_hint: "~5-30 ms".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "minLength": 1},
                    "copy": {"type": "boolean"},
                    "compress": {"type": "boolean"}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({"type": "object", "properties": {"path": {"type": "string"}, "bytes": {"type": "integer"}}}),
            examples: vec![CommandExample { params: json!({"path": "/tmp/out.blend", "copy": true}), note: "Save copy".into() }],
            mutating: true,
            returns_image: false,
        },
        CommandSpec {
            name: "session.shutdown".into(),
            category: "session".into(),
            summary: "Gracefully shut down the in-process Blender daemon and release VRAM.".into(),
            description: "Stops the socket server, cleans up /dev/shm snapshots, and shuts down Blender cleanly.".into(),
            when_to_use: "Use when finished with a session to free GPU memory on shared hosts.".into(),
            side_effects: "Terminates the session daemon.".into(),
            cost_hint: "~50 ms".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({"type": "object", "properties": {"bye": {"type": "boolean"}}}),
            examples: vec![CommandExample { params: json!({}), note: "Stop daemon".into() }],
            mutating: true,
            returns_image: false,
        },
    ]
}
