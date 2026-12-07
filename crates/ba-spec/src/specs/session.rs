use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::json;

const GPU_INFO: &str = r#"{
    "type": "object",
    "description": "Whether this session has the GPU, and the GPU module status.",
    "properties": {
        "enabled": {"type": "boolean", "description": "The daemon uses the GPU (--gpu, BLENDER_AGENT_GPU or config.gpu, auto by default). false: GPU-free, so EEVEE/Workbench renders and GPU Cycles are refused."},
        "backend": {"type": "string", "description": "NONE when GPU-free, 'lazy' until the GPU module initialises (init_gpu or the first GPU render), 'failed' when init_gpu could not initialise it, then VULKAN, OPENGL or METAL."},
        "reason": {"type": "string", "description": "Why the session has the GPU or not, e.g. 'config gpu=false', 'env BLENDER_AGENT_GPU=0', 'config gpu=auto: no usable GPU device' or 'init failed: ...'. Present whenever the daemon recorded it (always for ba-daemon)."},
        "cycles_device": {"type": "string", "description": "Cycles compute device this session renders with: OPTIX, CUDA, HIP, ONEAPI, METAL or CPU, and 'lazy' while a GPU session has not resolved it yet (resolving enumerates the card, so it waits for the first call that could render: a Cycles render, session.ping init_gpu, python.exec/run_file, an ops.call render operator). Resolved from config.cycles_device (AUTO takes the first usable of OPTIX, CUDA, HIP, ONEAPI, METAL); render.configure cycles_device changes it. CPU in a GPU-free session and when the machine has no usable compute device, which reason then says; a Cycles render on the CPU takes no GPU slot."},
        "vendor": {"type": "string"},
        "renderer": {"type": "string"}
    },
    "required": ["enabled", "backend", "cycles_device"]
}"#;

pub fn specs() -> Vec<CommandSpec> {
    let gpu_info: serde_json::Value = serde_json::from_str(GPU_INFO).expect("valid GPU schema");
    vec![
        CommandSpec {
            name: "session.ping".into(),
            category: "session".into(),
            summary: "Check the daemon is alive and report Blender version, uptime and GPU status. Use session.info for file, dirty and snapshot details.".into(),
            description: "Cheap liveness probe that never touches scene data. Without init_gpu it is a control-plane command: the daemon answers it at once, even while a job runs or others are queued. Returns the session id, the Blender version string (for example \"5.3.0\"), seconds since the daemon started, idle_seconds since the session last ran a command or job (this call does not reset it, so a monitor can tell an unused session from a busy one; the idle shutdown uses the same clock), and the GPU state: gpu.enabled says whether this session has the GPU at all (python.* health blocks repeat it). With init_gpu=true it first initializes Blender's GPU module and reports backend, vendor and renderer; the call then costs several hundred milliseconds, binds VRAM and, like scene commands, runs after the jobs queued before it.".into(),
            when_to_use: "Use as the first call of a workflow, after a transport timeout or reconnect, or before rendering to confirm the GPU is ready. Use session.info instead when you also need scene, file, snapshot, or command-metadata details; use scene.inspect or scene.validate when the question is about scene content rather than daemon health.".into(),
            side_effects: "None with init_gpu=false. init_gpu=true initializes the GPU/offscreen render context in the daemon (VRAM stays allocated until shutdown) and is a no-op if already initialized.".into(),
            cost_hint: "Cheap; init_gpu:true pays GPU setup on the first call.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "init_gpu": {
                        "type": "boolean",
                        "default": false,
                        "description": "Initialize Blender's GPU module before reporting status. Use when a render is next; otherwise leave false to stay lazy. A GPU-free session (gpu = false) answers INVALID_STATE instead of touching the GPU."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "pong": {"type": "boolean", "description": "Always true when the daemon answers."},
                    "session_id": {"type": "string"},
                    "blender_version": {"type": "string", "description": "Blender version, for example '5.3.0'."},
                    "uptime_s": {"type": "number", "description": "Seconds since daemon start."},
                    "idle_seconds": {"type": "number", "minimum": 0, "description": "Seconds since this session last ran a command or finished a job. Liveness and monitoring calls (session.ping, config.get, pool.status, job.*) do not count, so polling this does not reset it; the daemon's idle shutdown measures the same clock."},
                    "gpu": gpu_info
                },
                "required": ["pong", "session_id", "blender_version", "uptime_s", "idle_seconds", "gpu"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Liveness check without touching the GPU.".into() },
                CommandExample { params: json!({"init_gpu": true}), note: "Confirm the GPU backend is ready before a render batch.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Control,
        },
        CommandSpec {
            name: "session.info".into(),
            category: "session".into(),
            summary: "Return this session's metadata: PID, uptime, open file, dirty flag, snapshot head and command list. Use session.ping for a minimal health check.".into(),
            description: "Inspects the warm in-process session without modifying it. Reports process id, uptime, how many commands have been executed, the registered command names, whether the scene has unsaved edits, the .blend path last opened or saved (empty string for an unsaved scene), the current snapshot branch and snapshot, how many snapshots exist, build: which daemon commit and shim patch are running, the GPU state (gpu.enabled, and gpu.reason saying why, e.g. config gpu=false or no usable GPU device), and python: this session's python.exec/python.run_file calls and refused python attempts from script.run, with the most frequent code fingerprints (first code line that is not an import or comment, plus a hash) and the local JSONL log that records each one (the commands scripts still lack, ranked). digest=true adds the scene's content digest (the contact sheet's tile cache key): compare two digests to tell whether anything that reaches a render changed.".into(),
            when_to_use: "Use at workflow start, after crash recovery, or before saving/restoring to learn which file and snapshot branch are active. Use session.ping for a minimal health check; use snapshot.list to inspect the full undo history; use scene.inspect for scene contents.".into(),
            side_effects: "None.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "digest": {"type": "boolean", "default": false, "description": "Also return the scene's content digest (saves a copy of the scene to hash it, so it costs a save)."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "session_id": {"type": "string"},
                    "pid": {"type": "integer", "description": "OS process id of the daemon."},
                    "blender_version": {"type": "string"},
                    "uptime_s": {"type": "number", "description": "Seconds since daemon start."},
                    "idle_seconds": {"type": "number", "minimum": 0, "description": "Seconds since this session last ran a command or finished a job, as session.ping and ba daemon status report it (this call is itself a command, so it reports the gap before it)."},
                    "gpu": gpu_info.clone(),
                    "command_count": {"type": "integer", "description": "Commands successfully executed in this session; session.ping, job.*, config.* and pool.* are not counted."},
                    "registered_commands": {"type": "integer"},
                    "commands": {"type": "array", "items": {"type": "string"}, "description": "Registered command names."},
                    "dirty": {"type": "boolean", "description": "True when the scene has unsaved changes."},
                    "filepath": {"type": "string", "description": "Active .blend path, or an empty string when the scene was never opened/saved."},
                    "current_branch": {"type": "string"},
                    "current_snapshot": {"type": ["string", "null"]},
                    "snapshots_count": {"type": "integer"},
                    "build": {
                        "type": "object",
                        "description": "Which build is running: the daemon's git commit (\"-dirty\" when built from uncommitted changes) and build date, the loaded libblender_agent path and the first 12 hex digits of the sha256 of the shim patch it was built from (null when the lib dir has no .ba-lib-patch record).",
                        "properties": {
                            "commit": {"type": "string"},
                            "date": {"type": "string"},
                            "lib": {"type": "string"},
                            "lib_patch": {"type": ["string", "null"]}
                        },
                        "required": ["commit", "date", "lib", "lib_patch"]
                    },
                    "python": {
                        "type": "object",
                        "description": "python.* calls of this session: total, script_attempts (refused inside script.run), top fingerprints, and log (python-calls.jsonl in the state dir (~/.local/state/blender-agent); one JSON line per call, rotated at 1 MiB, never sent anywhere).",
                        "properties": {
                            "total": {"type": "integer", "minimum": 0},
                            "script_attempts": {"type": "integer", "minimum": 0},
                            "top": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "fingerprint": {"type": "string"},
                                        "command": {"type": "string"},
                                        "count": {"type": "integer", "minimum": 1}
                                    },
                                    "required": ["fingerprint", "command", "count"]
                                }
                            },
                            "log": {"type": "string"}
                        },
                        "required": ["total", "script_attempts", "top", "log"]
                    },
                    "digest": {
                        "type": "object",
                        "description": "digest=true: content hashes (16 hex digits) of everything the saved scene holds that can reach a render: every datablock byte for byte (animation, drivers, materials, node values, world, render and colour settings, modifiers, packed data). Left out: UI datablocks (window manager, screens, workspaces), the active camera, timeline markers, the current frame, the output path, evaluation caches, and the contents of external files (images, caches, libraries are referenced by path only). cameras holds the cameras nothing else references (no children, constraint, driver, modifier or node pointing at them, not instanced), each hashed on its own with the camera data and actions only it uses; their edits change only their own hash. Other cameras are part of scene.",
                        "properties": {
                            "scene": {"type": "string"},
                            "cameras": {"type": "object", "additionalProperties": {"type": "string"}}
                        },
                        "required": ["scene", "cameras"],
                        "additionalProperties": false
                    },
                },
                "required": [
                    "session_id", "pid", "blender_version", "uptime_s", "idle_seconds", "command_count",
                    "registered_commands", "commands", "dirty", "filepath",
                    "current_branch", "current_snapshot", "snapshots_count", "build", "gpu", "python"
                ]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Inspect the warm daemon before starting work.".into() },
                CommandExample { params: json!({"digest": true}), note: "The scene's content digest, to compare with a later one.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "session.reset".into(),
            category: "session".into(),
            summary: "Replace the scene with a clean empty scene and default render settings. Use snapshot.restore to go back to a checkpoint instead.".into(),
            description: "Loads Blender factory settings with an empty scene and configures render resolution, EEVEE samples and scene FPS. Nothing of the previous file survives (scene settings, compositor, markers, view layers included). This discards every object and datablock in memory, including unsaved edits, and clears the active filepath. Snapshots on disk survive unless clear_snapshots=true.".into(),
            when_to_use: "Use to start a brand-new scene deterministically. Use session.open to load an existing .blend instead; use snapshot.restore to undo back to a checkpoint instead; use render.configure to change render settings without discarding the scene.".into(),
            side_effects: "Destroys all in-memory objects/datablocks and the undo history inside Blender; resets the active filepath and dirty flag. clear_snapshots=true also deletes this session's RAM-backed snapshots and branches.".into(),
            cost_hint: "Reloads factory settings; independent of scene size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "width": {"type": "integer", "minimum": 4, "maximum": 65536, "default": 1920, "description": "Render width in pixels."},
                    "height": {"type": "integer", "minimum": 4, "maximum": 65536, "default": 1080, "description": "Render height in pixels."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 16777216, "default": 16, "description": "EEVEE render samples (taa_render_samples)."},
                    "fps": {"type": "integer", "minimum": 1, "maximum": 32767, "default": 24, "description": "Scene frames per second."},
                    "clear_snapshots": {"type": "boolean", "default": false, "description": "Also delete all RAM-backed snapshots and branches for this session."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object_count": {"type": "integer", "description": "Object count after reset (always 0)."},
                    "engine": {"type": "string", "description": "Active render engine id, for example BLENDER_EEVEE."},
                    "resolution": {"type": "array", "items": {"type": "integer"}, "minItems": 3, "maxItems": 3, "description": "[width, height, percentage]."},
                    "fps": {"type": "integer"}
                },
                "required": ["object_count", "engine", "resolution", "fps"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Clean 1920x1080, 16-sample EEVEE scene.".into() },
                CommandExample { params: json!({"width": 640, "height": 360, "samples": 4, "fps": 24}), note: "Fast 360p preview scene.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "session.open".into(),
            category: "session".into(),
            summary: "Open a .blend file in this session, replacing the current scene. Use asset.import to add a file's contents to the current scene.".into(),
            description: "Reads a .blend file from disk in-process (no subprocess) and makes it the active file. Returns the object count. Embedded Python scripts are NOT executed unless allow_scripts=true. The active filepath and dirty flag are updated; in-memory changes not saved or snapshotted are lost.".into(),
            when_to_use: "Use to load an existing .blend scene, or to jump back to a saved file. Use snapshot.restore for fast RAM-backed undo within this session; use session.reset for an empty scene; use asset.import for glTF/USD/FBX content into the current scene.".into(),
            side_effects: "Replaces all scene data and the active filepath. allow_scripts=true can execute arbitrary Python embedded in the file, so keep it false for untrusted files.".into(),
            cost_hint: "Grows with file size and datablock count.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "minLength": 1, "description": "Absolute path to a .blend file. Relative paths resolve against the daemon's working directory."},
                    "allow_scripts": {"type": "boolean", "default": false, "description": "Execute Python scripts registered in the file. Leave false unless the file is trusted."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path that was opened."},
                    "object_count": {"type": "integer", "description": "Number of objects in the opened scene."}
                },
                "required": ["path", "object_count"]
            }),
            examples: vec![
                CommandExample { params: json!({"path": "/data/scene.blend"}), note: "Load a scene without running embedded scripts.".into() },
                CommandExample { params: json!({"path": "/tmp/trusted.blend", "allow_scripts": true}), note: "Load a trusted file that needs its registered Python drivers/scripts.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "session.save".into(),
            category: "session".into(),
            summary: "Write the current scene to a .blend file. Use snapshot.save for quick in-session checkpoints.".into(),
            description: "Saves the live scene to a .blend file, creating parent directories when needed. copy=true writes the file without changing the active filepath; copy=false (default) makes path the active file and clears the dirty flag. Datablocks with zero users (for example a material no object uses) are written too, so session.open restores exactly the saved scene; they load back with zero users. Optional compression trades CPU for a smaller file.".into(),
            when_to_use: "Use for durable hand-off to another tool or person. Use snapshot.save for fast RAM-backed checkpoints that power undo and branching; use asset.export for glTF/USD/FBX exchange formats.".into(),
            side_effects: "Writes or overwrites the target file. copy=false also changes the session filepath and clears dirty.".into(),
            cost_hint: "Grows with scene size and compression.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "minLength": 1, "description": "Destination .blend file path."},
                    "copy": {"type": "boolean", "default": false, "description": "Write a copy without changing the active filepath."},
                    "compress": {"type": "boolean", "default": false, "description": "Compress the .blend with zstd."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "bytes": {"type": "integer", "description": "Size of the written file in bytes."}
                },
                "required": ["path", "bytes"]
            }),
            examples: vec![
                CommandExample { params: json!({"path": "/tmp/out.blend"}), note: "Save and make /tmp/out.blend the active file.".into() },
                CommandExample { params: json!({"path": "/tmp/backup.blend", "copy": true, "compress": true}), note: "Write a compressed backup without changing the active file.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "session.shutdown".into(),
            category: "session".into(),
            summary: "Stop this session's daemon and its workers, freeing memory and VRAM and deleting its snapshots. Save first with session.save if you need the scene.".into(),
            description: "Answers first, then stops the socket server, cleans its RAM-backed snapshot files and its socket, and shuts Blender down. It is a control-plane command: it answers at once, does not wait for jobs, asks a running job to stop at its next safe point and cancels queued jobs. The response carries bye=true, the session id and the daemon pid; the connection closes immediately afterwards. The ba CLI and the MCP server then wait up to 10 s for that process to exit before returning (exited says whether it did), so ba daemon list right afterwards no longer shows the session running; a raw socket client can wait on pid itself. Unsaved changes are lost.".into(),
            when_to_use: "Use when finished with a session on a shared GPU host, or before upgrading/restarting. To keep work, call session.save or snapshot.save first. Use pool.scale size=0 to record that no warm workers are wanted while keeping this session; use session.reset to clear the scene without stopping the process.".into(),
            side_effects: "Terminates the daemon process and deletes its RAM-backed snapshots. IRREVERSIBLE for unsaved scene changes.".into(),
            cost_hint: "The daemon answers at once; through ba or MCP the call returns once the process has exited (usually well under a second, at most 10 s).".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "bye": {"type": "boolean"},
                    "session_id": {"type": "string"},
                    "pid": {"type": "integer", "description": "Process id of the daemon that is shutting down."},
                    "exited": {"type": "boolean", "description": "Added by the ba CLI and the MCP server, which wait up to 10 s for the daemon to exit: whether it did."}
                },
                "required": ["bye", "session_id"]
            }),
            examples: vec![CommandExample { params: json!({}), note: "Stop the daemon after saving work.".into() }],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Control,
        },
    ]
}
