use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// A structured pool warning: max_workers or the VRAM guard granted fewer workers than
/// requested, or VRAM could not be checked.
fn pool_warnings_schema() -> Value {
    json!({
        "type": "array",
        "description": "Why fewer workers than requested were started: MAX_WORKERS (config max_workers cap), VRAM_LIMIT (free VRAM fits fewer GPU workers; free_mib, per_worker_mib and headroom_mib say why) or VRAM_UNKNOWN (no GPU memory probe on this machine, currently only NVIDIA via nvidia-smi; nothing was checked).",
        "items": {
            "type": "object",
            "properties": {
                "code": {"type": "string", "enum": ["MAX_WORKERS", "VRAM_LIMIT", "VRAM_UNKNOWN"]},
                "requested": {"type": "integer", "minimum": 0},
                "granted": {"type": "integer", "minimum": 0},
                "max_workers": {"type": "integer", "minimum": 1},
                "free_mib": {"type": "integer", "minimum": 0},
                "per_worker_mib": {"type": "integer", "minimum": 0},
                "headroom_mib": {"type": "integer", "minimum": 0},
                "message": {"type": "string"}
            },
            "required": ["code", "requested", "granted", "message"],
            "additionalProperties": false
        }
    })
}

/// One worker row of pool.status / pool.scale.
fn worker_rows_schema() -> Value {
    json!({
        "type": "array",
        "description": "This session daemon's warm workers, by slot.",
        "items": {
            "type": "object",
            "properties": {
                "index": {"type": "integer", "minimum": 0, "description": "Pool slot (the worker's --pool-index)."},
                "session_id": {"type": "string", "description": "Worker session id, <session>.pool-<index>."},
                "pid": {"type": ["integer", "null"], "description": "Worker process id."},
                "state": {"type": "string", "enum": ["idle", "syncing", "busy", "exited"], "description": "idle (warm, waiting), syncing (opening the session's state), busy (rendering, see current_job), exited (idled out or died; the next render or pool.prewarm starts it again)."},
                "gpu": {"type": "boolean", "description": "Worker GPU init (same as its session)."},
                "current_job": {"type": ["string", "null"], "description": "What the worker is doing for its session, e.g. \"render.sequence frames 1-56\"."},
                "uptime_s": {"type": ["number", "null"], "description": "Seconds since the worker started; null when exited."},
                "vram_mib": {"type": ["integer", "null"], "description": "Peak VRAM the worker reached during its last pool render or VRAM probe (GPU pools; needs a GPU memory probe, currently NVIDIA via nvidia-smi), or null."},
                "socket_path": {"type": ["string", "null"], "description": "The worker's own transport endpoint (a Unix socket on Linux and macOS)."}
            },
            "required": ["index", "session_id", "pid", "state", "gpu", "current_job", "uptime_s", "vram_mib", "socket_path"],
            "additionalProperties": false
        }
    })
}

/// Per-worker rows of pool.prewarm.
fn prewarm_worker_rows() -> Value {
    json!({
        "type": "array",
        "description": "Each pool worker's prewarm (empty without a pool or in a GPU-free session).",
        "items": {
            "type": "object",
            "properties": {
                "index": {"type": "integer", "minimum": 0},
                "session_id": {"type": "string"},
                "prewarmed": {"type": "boolean"},
                "reason": {"type": ["string", "null"], "description": "already_warm, gpu_disabled or no_active_camera when the worker rendered nothing."},
                "total_ms": {"type": ["number", "null"]},
                "error": {"type": ["string", "null"]}
            },
            "required": ["index", "session_id", "prewarmed", "reason", "total_ms", "error"],
            "additionalProperties": false
        }
    })
}

pub fn specs() -> Vec<CommandSpec> {
    let mode = json!({"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"]});
    vec![
        CommandSpec {
            name: "pool.status".into(),
            category: "pool".into(),
            summary: "Report this session's warm workers and this daemon's GPU, shader-cache and prewarm state. Use job.list for job state.".into(),
            description: "Lists the warm worker daemons this session daemon runs (pool.scale starts them): per worker its slot, session id, pid, state (idle, syncing, busy, exited), GPU mode, current job, uptime and last measured VRAM. Also reports this daemon's own slot (worker_index and role: a session daemon is primary, a pool worker reports its --pool-index), max_workers, the per-worker VRAM estimate of the GPU guard, whether its GPU backend is enabled, its prewarm state and timing, the effective shared shader-cache directory and the render defaults it inherited from config. Answered from in-memory state without contacting the workers: a worker that idled out or died shows state exited.".into(),
            when_to_use: "Use after pool.scale to see which workers run and what they do, before a parallel render.sequence, and after pool.prewarm to confirm the warm state. Use job.list for job state and config.get for configured values.".into(),
            side_effects: "None; read-only.".into(),
            cost_hint: "Cheap; answered while jobs and renders run.".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "pool_size": {"type": "integer", "minimum": 0, "description": "Worker slots this session daemon runs (0 without a pool)."},
                    "max_workers": {"type": "integer", "minimum": 1, "description": "Config max_workers cap."},
                    "per_worker_vram_mib": {"type": ["integer", "null"], "description": "VRAM estimate per GPU worker: the first worker's peak during a probe render of one frame (at least the session daemon's own VRAM), raised to the highest peak a worker reaches in later pool renders; null until measured or in GPU-free sessions."},
                    "workers": worker_rows_schema(),
                    "session_id": {"type": "string", "description": "Session id served by this daemon."},
                    "worker_index": {"type": ["integer", "null"], "description": "This daemon's pool slot (--pool-index), or null for a session daemon."},
                    "role": {"type": "string", "enum": ["primary", "worker"], "description": "primary for the session daemon, worker for a pool slot."},
                    "gpu": {"type": "boolean", "description": "True when this daemon initialised its GPU backend (--gpu); false keeps VRAM free. Its workers use the same mode."},
                    "prewarm_shaders": {"type": "boolean", "description": "Configured prewarm_shaders setting."},
                    "prewarmed": {"type": "boolean", "description": "True when pool.prewarm has warmed this daemon since it started."},
                    "prewarm_frames": {"type": "integer", "minimum": 0, "description": "Frames rendered by successful pool.prewarm calls in this daemon."},
                    "last_prewarm_ms": {"type": "integer", "minimum": 0, "description": "Wall time of the last successful prewarm in milliseconds."},
                    "cache_dir": {"type": ["string", "null"], "description": "Effective shared shader-cache directory (config cache_dir, or XDG_CACHE_HOME/blender-agent), or null when neither is set."},
                    "xdg_cache_home": {"type": ["string", "null"], "description": "XDG_CACHE_HOME as seen by this daemon (workers get the same), or null when unset."},
                    "idle_shutdown_secs": {"type": "integer", "minimum": 0, "description": "Idle shutdown timeout in seconds (0 disables it)."},
                    "default_engine": {"type": "string", "description": "Configured default render engine."},
                    "cycles_device": {"type": "string", "description": "Configured Cycles compute device."},
                    "note": {"type": "string", "description": "How workers relate to this session."}
                },
                "required": ["pool_size", "max_workers", "per_worker_vram_mib", "workers", "session_id", "worker_index", "role", "gpu", "prewarm_shaders", "prewarmed", "prewarm_frames", "last_prewarm_ms", "cache_dir", "xdg_cache_home", "idle_shutdown_secs", "default_engine", "cycles_device", "note"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Check the warm workers before a parallel render.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Control,
        },
        CommandSpec {
            name: "pool.scale".into(),
            category: "pool".into(),
            summary: "Start or stop this session's warm worker daemons so exactly size of them run (0 stops all). Use it before a parallel render.sequence; pool.status shows the workers.".into(),
            description: "Makes this session daemon run exactly 'size' warm ba-daemon workers: it starts missing ones (in parallel; also restarting workers that idled out) and stops the highest slots beyond size. Workers are sessions <session>.pool-N with their own sockets and tokens, the session's config file, GPU mode (GPU only when this session was started with GPU init) and shared shader cache; each new worker opens a copy of the session's current state. They stop with the session: session.shutdown, idle shutdown and 'ba daemon stop --session NAME' stop them, a crashed session's workers stop themselves within a second, and they idle out after idle_shutdown_secs like any daemon. size is clamped to config max_workers. In a GPU session the first worker renders one frame of the scene while its peak VRAM is measured (at least the session daemon's own VRAM); more workers start only while free VRAM (nvidia-smi, minus what running workers may still grow to that estimate) fits the estimate per worker plus 1024 MiB of headroom, so fewer may start, with a VRAM_LIMIT warning. The granted size becomes the live config pool_size; persist true also writes it to the config file (informational; nothing spawns from it at start). A pool worker refuses this command (INVALID_STATE).".into(),
            when_to_use: "Use before a parallel render.sequence (whose workers default to the pool size) or pool.prewarm, and with size 0 to release the workers' memory and VRAM when done. Use pool.status to watch them; session.shutdown stops the session and its workers.".into(),
            side_effects: "Starts or stops ba-daemon worker processes (each a full Blender holding RAM, and VRAM in GPU sessions), saves a temporary copy of the scene for new workers to open (removed afterwards), and with persist true writes pool_size to the config file. Does not change this session's scene.".into(),
            cost_hint: "Starting workers boots and loads the scene in each; stopping is quick.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "size": {"type": "integer", "minimum": 0, "maximum": 64, "description": "Exact number of warm workers to run (0 stops them all); clamped to config max_workers."},
                    "persist": {"type": "boolean", "default": false, "description": "Also write pool_size to the config file (informational only)."}
                },
                "required": ["size"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "previous_size": {"type": "integer", "minimum": 0, "description": "Worker slots before this call."},
                    "requested": {"type": "integer", "minimum": 0, "description": "Size asked for."},
                    "size": {"type": "integer", "minimum": 0, "description": "Worker slots after this call (less than requested when max_workers or VRAM limited it; see warnings)."},
                    "started": {"type": "integer", "minimum": 0, "description": "Worker processes started by this call."},
                    "stopped": {"type": "integer", "minimum": 0, "description": "Worker processes stopped by this call."},
                    "gpu": {"type": "boolean", "description": "Workers have GPU init (same as this session)."},
                    "workers": worker_rows_schema(),
                    "warnings": pool_warnings_schema(),
                    "pool_size": {"type": "integer", "minimum": 0, "description": "Config pool_size after this call (= size)."},
                    "persisted": {"type": "boolean", "description": "True when the config file was written (persist true)."},
                    "path": {"type": ["string", "null"], "description": "Config file that was written, or null when not persisted."},
                    "persist_error": {"type": ["string", "null"], "description": "Why the config file could not be written, or null."}
                },
                "required": ["previous_size", "requested", "size", "started", "stopped", "gpu", "workers", "warnings", "pool_size", "persisted", "path", "persist_error"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample { params: json!({"size": 4}), note: "Run four warm workers for a parallel render.sequence.".into() },
                CommandExample { params: json!({"size": 0}), note: "Stop all workers and release their memory and VRAM.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "pool.prewarm".into(),
            category: "pool".into(),
            summary: "Compile and cache GPU shaders in this daemon and its warm workers so later renders skip shader compilation. Use pool.status to check the warm state.".into(),
            description: "Renders a tiny frame range (default 2 frames at 160x90, Workbench) through this daemon's real render path so GPU pipelines and Cycles kernels land in the shared disk shader cache and the next render skips cold compilation; then does the same in every pool worker (after loading the session's current state into them), reported in workers. Pass workers to grow the pool to that size first (like pool.scale, clamped by max_workers and the VRAM guard; see pool_warnings). Three results for this daemon: prewarmed=true with the frames and timings it rendered; prewarmed=true, skipped=true, reason=already_warm when it was already warmed (force=true re-renders); or prewarmed=false with reason gpu_disabled (started without GPU init: neither it nor its workers warm, workers is empty) or no_active_camera (open a scene with a camera first). Submit with background=true to run it as a job with per-frame progress that job.cancel can stop.".into(),
            when_to_use: "Use after a cold boot or pool.scale, before a latency-sensitive render sequence, so its renders skip the cold shader compile. Use pool.status to inspect warmth and the cache directory. Do not use it to change cache location; that is config.set cache_dir.".into(),
            side_effects: "Runs GPU work in this daemon and its workers (only with GPU init) and writes to the shared shader cache directory; rendered frames go to a temp directory that is removed afterwards. With workers, may start worker processes. Holds VRAM while it runs; no scene data changes.".into(),
            cost_hint: "Slow on a cold shader cache, fast when the disk cache is warm, instant when already warm.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "workers": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Grow the pool to at least this many workers before warming (clamped by max_workers and the VRAM guard). Default: warm the workers that exist."},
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
                "required": ["prewarmed", "mode", "workers", "pool_warnings"],
                "oneOf": [
                    {
                        "type": "object",
                        "description": "This call warmed the daemon.",
                        "properties": {
                            "prewarmed": {"const": true},
                            "mode": mode,
                            "engine": {"type": "string", "description": "Render engine id used (BLENDER_WORKBENCH or BLENDER_EEVEE)."},
                            "frames": {"type": "integer", "minimum": 0, "description": "Frames rendered."},
                            "width": {"type": "integer"},
                            "height": {"type": "integer"},
                            "samples": {"type": "integer"},
                            "simplify_subdiv": {"type": "integer", "description": "Simplify subdivision level used (-1 = the scene's own Simplify settings, -2 = Simplify off for eevee_full)."},
                            "total_ms": {"type": "number", "minimum": 0},
                            "per_frame_ms": {"type": "number", "minimum": 0},
                            "workers": prewarm_worker_rows(),
                            "pool_warnings": pool_warnings_schema()
                        },
                        "required": ["prewarmed", "mode", "engine", "frames", "width", "height", "samples", "simplify_subdiv", "total_ms", "per_frame_ms", "workers", "pool_warnings"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "description": "Already warm; nothing rendered here (pass force=true to re-render). Workers are still warmed.",
                        "properties": {
                            "prewarmed": {"const": true},
                            "skipped": {"const": true},
                            "reason": {"const": "already_warm"},
                            "mode": mode,
                            "frames_total": {"type": "integer", "minimum": 0, "description": "Frames rendered by earlier prewarms in this daemon."},
                            "workers": prewarm_worker_rows(),
                            "pool_warnings": pool_warnings_schema()
                        },
                        "required": ["prewarmed", "skipped", "reason", "mode", "frames_total", "workers", "pool_warnings"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "description": "Not warmed: the daemon has no GPU init or the scene has no active camera.",
                        "properties": {
                            "prewarmed": {"const": false},
                            "reason": {"type": "string", "enum": ["gpu_disabled", "no_active_camera"]},
                            "mode": mode,
                            "engine": {"type": "string"},
                            "hint": {"type": "string"},
                            "workers": prewarm_worker_rows(),
                            "pool_warnings": pool_warnings_schema()
                        },
                        "required": ["prewarmed", "reason", "mode", "engine", "hint", "workers", "pool_warnings"],
                        "additionalProperties": false
                    }
                ]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Warm this daemon and its workers with two tiny Workbench frames.".into() },
                CommandExample { params: json!({"mode": "eevee_fast", "frames": 1, "workers": 2}), note: "Grow the pool to two workers and warm the EEVEE pipelines everywhere.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
