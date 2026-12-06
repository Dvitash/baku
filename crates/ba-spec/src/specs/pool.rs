use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::json;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "pool.status".into(),
            category: "pool".into(),
            summary: "Report this daemon's warm-pool slot, GPU state, shader-cache location and prewarm state.".into(),
            description: "Describes this ba-daemon's view of the warm worker pool. A pool is a set of ba-daemon worker processes started and stopped by the ba-supervisor; each daemon reports its own slot (worker_index and role), the configured pool size, whether its GPU backend is enabled, its prewarm state and timing, the effective shared shader-cache directory and the render defaults it inherited from config. It does not probe or aggregate the other workers: use config.get for configured pool_size/prewarm_shaders and job.list for job state. This is per-daemon state, not the supervisor's multi-process registry.".into(),
            when_to_use: "Use after pool.scale or a cold boot to inspect this worker's slot, GPU mode and shader-cache warmth, and after pool.prewarm to confirm it warmed. Use config.get for configured pool_size/prewarm_shaders and job.list for job state. The supervisor owns the live multi-process pool; this command is the per-daemon slot report.".into(),
            side_effects: "None; read-only.".into(),
            cost_hint: "< 1 ms (in-memory daemon state; no process probing, answered while jobs run).".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "pool_size": {"type": "integer", "minimum": 0, "description": "Configured number of warm workers (config pool_size)."},
                    "session_id": {"type": "string", "description": "Session id served by this daemon."},
                    "worker_index": {"type": ["integer", "null"], "description": "This daemon's pool slot (--pool-index), or null for the primary session."},
                    "role": {"type": "string", "enum": ["primary", "worker"], "description": "primary for the session daemon, worker for a pool slot."},
                    "gpu": {"type": "boolean", "description": "True when this daemon initialised its GPU backend (--gpu); false keeps VRAM free."},
                    "prewarm_shaders": {"type": "boolean", "description": "Configured prewarm_shaders setting."},
                    "prewarmed": {"type": "boolean", "description": "True when pool.prewarm has warmed this daemon since it started."},
                    "prewarm_frames": {"type": "integer", "minimum": 0, "description": "Frames rendered by successful pool.prewarm calls in this daemon."},
                    "last_prewarm_ms": {"type": "integer", "minimum": 0, "description": "Wall time of the last successful prewarm in milliseconds."},
                    "cache_dir": {"type": ["string", "null"], "description": "Effective shared shader-cache directory (config cache_dir, or XDG_CACHE_HOME/blender-agent), or null when neither is set."},
                    "xdg_cache_home": {"type": ["string", "null"], "description": "XDG_CACHE_HOME as seen by this daemon, or null when unset."},
                    "idle_shutdown_secs": {"type": "integer", "minimum": 0, "description": "Idle shutdown timeout in seconds (0 disables it)."},
                    "default_engine": {"type": "string", "description": "Configured default render engine."},
                    "cycles_device": {"type": "string", "description": "Configured Cycles compute device."},
                    "note": {"type": "string", "description": "Reminder that the supervisor owns the multi-process pool; each daemon reports its own slot."}
                },
                "required": ["pool_size", "session_id", "worker_index", "role", "gpu", "prewarm_shaders", "prewarmed", "prewarm_frames", "last_prewarm_ms", "cache_dir", "xdg_cache_home", "idle_shutdown_secs", "default_engine", "cycles_device", "note"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Check warm-pool capacity before a parallel render.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Control,
        },
        CommandSpec {
            name: "pool.scale".into(),
            category: "pool".into(),
            summary: "Set the desired warm worker pool size (config pool_size).".into(),
            description: "Records 'size' as this daemon's desired warm-pool size: it updates config pool_size and writes it to the config file, and reports the previous size. The daemon does not start or stop worker processes itself: warm ba-daemon workers are spawned and stopped by the ba-supervisor WorkerPool, so started and stopped are always 0 here. size=0 records that no extra workers are wanted; the main session daemon keeps running.".into(),
            when_to_use: "Use to record how many warm workers a parallel render should use, or set it back to 0 when done. Use pool.status to read the size back and pool.prewarm to warm this daemon's shaders; use session.shutdown to stop the session daemon itself.".into(),
            side_effects: "Writes pool_size to the config file (reported as persisted/path, or persist_error). Spawns and stops no processes and does not touch VRAM, scene data or jobs.".into(),
            cost_hint: "< 5 ms (one small config file write).".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "size": {"type": "integer", "minimum": 0, "maximum": 64, "description": "Exact number of warm workers to keep (0 disables the pool)."}
                },
                "required": ["size"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "previous_size": {"type": "integer", "minimum": 0, "description": "Configured pool size before this call."},
                    "size": {"type": "integer", "minimum": 0, "description": "Size requested."},
                    "started": {"type": "integer", "minimum": 0, "description": "Worker processes started by this call (always 0: the daemon only records the size)."},
                    "stopped": {"type": "integer", "minimum": 0, "description": "Worker processes stopped by this call (always 0: the daemon only records the size)."},
                    "pool_size": {"type": "integer", "minimum": 0, "description": "Configured pool size after this call."},
                    "persisted": {"type": "boolean", "description": "True when the config file was written."},
                    "path": {"type": ["string", "null"], "description": "Config file that was written, or null when persisting failed."},
                    "persist_error": {"type": ["string", "null"], "description": "Why the config file could not be written, or null."},
                    "note": {"type": "string"}
                },
                "required": ["previous_size", "size", "started", "stopped", "pool_size", "persisted", "path", "persist_error", "note"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample { params: json!({"size": 4}), note: "Have four warm workers for parallel 320p sequence chunks.".into() },
                CommandExample { params: json!({"size": 0}), note: "Release all worker VRAM when done.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "pool.prewarm".into(),
            category: "pool".into(),
            summary: "Compile and cache this daemon's GPU shaders before rendering.".into(),
            description: "Renders a tiny frame range (default 2 frames at 160x90, Workbench) through this daemon's real render path so Vulkan pipelines and Cycles kernels land in the shared disk shader cache and the next render skips cold compilation. It warms this daemon only; ba-supervisor prewarms each pool worker by sending it this command. Three results: prewarmed=true with the frames and timings it rendered; prewarmed=true, skipped=true, reason=already_warm when this daemon was already warmed (force=true re-renders); or prewarmed=false with reason gpu_disabled (the daemon was started without GPU init, so it refuses to allocate VRAM) or no_active_camera (open a scene with a camera first). Submit with background=true to run it as a job with per-frame progress that job.cancel can stop.".into(),
            when_to_use: "Use after a cold boot on a new machine, before a latency-sensitive render sequence, to turn a 40-65 s cold compile into a ~1.5 s warm-cache hit. Use pool.status to inspect warmth and the cache directory. Do not use it to change cache location; that is config.set cache_dir.".into(),
            side_effects: "Runs GPU work in this daemon (only when it was started with GPU init) and writes to the shared shader cache directory; the rendered frames go to a temp directory that is removed afterwards. Holds VRAM while it runs; no scene data changes.".into(),
            cost_hint: "~1.5 s when the shared disk cache is warm; up to ~45-65 s for a cold cache. Instant when GPU init is disabled or the daemon is already warm.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "workers": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Accepted for compatibility and ignored: a daemon warms only itself."},
                    "timeout_s": {"type": "number", "minimum": 1, "maximum": 3600, "description": "Accepted for compatibility and ignored; use background=true plus job.wait/job.cancel to bound the wait."},
                    "mode": {"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"], "description": "Prewarm render mode."},
                    "preview_mode": {"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"], "description": "Alias for mode."},
                    "frames": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Tiny prewarm frame count (default 2)."},
                    "width": {"type": "integer", "minimum": 16, "maximum": 1024, "description": "Prewarm width in pixels."},
                    "height": {"type": "integer", "minimum": 16, "maximum": 1024, "description": "Prewarm height in pixels."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Prewarm sample count."},
                    "force": {"type": "boolean", "description": "Force re-prewarm even if already warmed."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "required": ["prewarmed", "mode"],
                "oneOf": [
                    {
                        "type": "object",
                        "description": "This call warmed the daemon.",
                        "properties": {
                            "prewarmed": {"const": true},
                            "mode": {"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"]},
                            "engine": {"type": "string", "description": "Render engine id used (BLENDER_WORKBENCH or BLENDER_EEVEE)."},
                            "frames": {"type": "integer", "minimum": 0, "description": "Frames rendered."},
                            "width": {"type": "integer"},
                            "height": {"type": "integer"},
                            "samples": {"type": "integer"},
                            "simplify_subdiv": {"type": "integer", "description": "Simplify subdivision level used (-1 = scene setting)."},
                            "total_ms": {"type": "number", "minimum": 0},
                            "per_frame_ms": {"type": "number", "minimum": 0}
                        },
                        "required": ["prewarmed", "mode", "engine", "frames", "width", "height", "samples", "simplify_subdiv", "total_ms", "per_frame_ms"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "description": "Already warm; nothing rendered (pass force=true to re-render).",
                        "properties": {
                            "prewarmed": {"const": true},
                            "skipped": {"const": true},
                            "reason": {"const": "already_warm"},
                            "mode": {"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"]},
                            "frames_total": {"type": "integer", "minimum": 0, "description": "Frames rendered by earlier prewarms in this daemon."}
                        },
                        "required": ["prewarmed", "skipped", "reason", "mode", "frames_total"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "description": "Not warmed: the daemon has no GPU init or the scene has no active camera.",
                        "properties": {
                            "prewarmed": {"const": false},
                            "reason": {"type": "string", "enum": ["gpu_disabled", "no_active_camera"]},
                            "mode": {"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"]},
                            "engine": {"type": "string"},
                            "hint": {"type": "string"}
                        },
                        "required": ["prewarmed", "reason", "mode", "engine", "hint"],
                        "additionalProperties": false
                    }
                ]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Warm this daemon with two tiny Workbench frames.".into() },
                CommandExample { params: json!({"mode": "eevee_fast", "frames": 1, "force": true}), note: "Re-warm the EEVEE pipelines even if this daemon is already warm.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
