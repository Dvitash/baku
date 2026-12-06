use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn worker_schema() -> Value {
    json!({
        "type": "object",
        "description": "One warm ba-daemon worker process.",
        "properties": {
            "worker_id": {"type": "string"},
            "pid": {"type": "integer", "description": "OS process id."},
            "session_id": {"type": "string", "description": "Session id served by this worker."},
            "status": {"type": "string", "enum": ["starting", "idle", "busy", "stopped"]},
            "current_job": {"type": ["string", "null"], "description": "Job id currently executing, or null when idle."},
            "gpu_backend": {"type": ["string", "null"], "description": "VULKAN/OPENGL/METAL/NONE once initialized, null while lazy."},
            "uptime_s": {"type": "number", "description": "Seconds since this worker started."},
            "shader_cache_warm": {"type": "boolean", "description": "True when the shared shader caches are populated for this worker."}
        },
        "required": ["worker_id", "pid", "session_id", "status", "current_job", "gpu_backend", "uptime_s", "shader_cache_warm"]
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "pool.status".into(),
            category: "pool".into(),
            summary: "Report the warm worker pool: size, idle/busy counts, and per-worker state.".into(),
            description: "Describes the supervisor's pool of pre-started ba-daemon workers used for parallel chunked rendering and baking. Returns the configured pool size, how many workers are busy and idle, one row per worker (worker id, pid, session, status, current job, GPU backend, uptime, shader-cache warmth), and the shared cache directory and prewarm setting.".into(),
            when_to_use: "Use before submitting parallel renders to confirm capacity, after pool.scale to verify workers came up, or when renders are unexpectedly slow or serialized. Use job.list for job state and config.get for configured pool_size/prewarm_shaders. This reports the live pool, not the config file.".into(),
            side_effects: "None; read-only.".into(),
            cost_hint: "< 1 ms (in-memory worker registry; no process probing).".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "size": {"type": "integer", "minimum": 0, "description": "Total workers in the pool."},
                    "running": {"type": "integer", "minimum": 0, "description": "Workers currently executing a job."},
                    "idle": {"type": "integer", "minimum": 0, "description": "Warm workers ready to accept a job."},
                    "workers": {"type": "array", "items": worker_schema()},
                    "prewarm_shaders": {"type": "boolean"},
                    "cache_dir": {"type": ["string", "null"], "description": "Shared XDG_CACHE_HOME used for Vulkan and Cycles shader caches."}
                },
                "required": ["size", "running", "idle", "workers", "prewarm_shaders", "cache_dir"]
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
