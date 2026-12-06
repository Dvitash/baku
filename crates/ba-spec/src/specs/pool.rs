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
            summary: "Grow or shrink the warm worker pool to an exact size.".into(),
            description: "Starts or stops warm ba-daemon workers so the pool has exactly 'size' members. New workers pre-load Blender and share the persistent Vulkan/Cycles shader cache; stopped workers are asked to shut down and release VRAM. Busy workers are allowed to finish their current job before stopping, so the reported size may briefly exceed the request while draining. size=0 shuts the pool down while leaving the main session daemon running.".into(),
            when_to_use: "Use to add capacity before heavy parallel renders/contact sheets, or shrink to free VRAM on a shared GPU. Use pool.prewarm to compile shaders on existing workers; use config.set pool_size to make the size persistent across daemon restarts; use session.shutdown to stop the session daemon itself.".into(),
            side_effects: "Spawns or stops OS processes and allocates/frees their VRAM and memory. Changes are not persisted unless config.set pool_size is also used. Does not modify scene data or jobs running on the main daemon.".into(),
            cost_hint: "~150-700 ms per started worker (cold start; shader cache only helps the first render, not process startup); stopping is fast but busy workers drain first. No cost when the size already matches.".into(),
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
                    "previous_size": {"type": "integer", "minimum": 0},
                    "size": {"type": "integer", "minimum": 0, "description": "Size requested."},
                    "started": {"type": "integer", "minimum": 0, "description": "Workers started by this call."},
                    "stopped": {"type": "integer", "minimum": 0, "description": "Workers asked to stop by this call."}
                },
                "required": ["previous_size", "size", "started", "stopped"]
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
            summary: "Compile and cache GPU shaders on warm workers before rendering.".into(),
            description: "Asks the pool's warm workers to load the shared Vulkan pipeline cache and Cycles kernels (optionally only the first N workers) so the next render skips cold shader compilation. Waits until prewarming finishes or timeout_s expires and reports how many workers succeeded, how many failed, elapsed seconds, and the shared cache directory. Idempotent: workers already warm return quickly.".into(),
            when_to_use: "Use after pool.scale or a cold boot on a new machine, before a latency-sensitive render sequence, to turn a 40-65 s cold compile into a ~1.5 s warm-cache hit. Use pool.status to inspect warmth, and pool.scale if no workers exist yet. Do not use it to change cache location; that is config.set cache_dir.".into(),
            side_effects: "Runs GPU work on idle workers and writes to the shared shader cache directory. Busy workers are skipped rather than interrupted. Prewarming holds VRAM while it runs; no scene data changes.".into(),
            cost_hint: "~1.5 s when the shared disk cache is warm; up to ~45-65 s for a cold cache. Returns timeouts with failed counts instead of blocking forever.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "workers": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Prewarm only the first N workers (default: all idle workers)."},
                    "timeout_s": {"type": "number", "minimum": 1, "maximum": 3600, "default": 120, "description": "Maximum seconds to wait for prewarming."},
                    "mode": {"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"], "description": "Prewarm render mode."},
                    "preview_mode": {"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"], "description": "Alias for mode."},
                    "frames": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Tiny prewarm frame count (default 1)."},
                    "width": {"type": "integer", "minimum": 16, "maximum": 1024, "description": "Prewarm width in pixels."},
                    "height": {"type": "integer", "minimum": 16, "maximum": 1024, "description": "Prewarm height in pixels."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Prewarm sample count."},
                    "force": {"type": "boolean", "description": "Force re-prewarm even if already warmed."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "prewarmed": {"type": "integer", "minimum": 0, "description": "Workers that finished prewarming successfully."},
                    "failed": {"type": "integer", "minimum": 0, "description": "Workers that failed or did not finish before the timeout."},
                    "elapsed_s": {"type": "number", "minimum": 0},
                    "cache_dir": {"type": ["string", "null"], "description": "Shared cache directory that was warmed."}
                },
                "required": ["prewarmed", "failed", "elapsed_s", "cache_dir"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Prewarm every idle worker with the default 120 s budget.".into() },
                CommandExample { params: json!({"workers": 2, "timeout_s": 300}), note: "Prewarm two workers on a cold cache with a longer budget.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
