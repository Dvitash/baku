use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// A structured pool warning: max_workers or the VRAM guard granted fewer workers than
/// requested, or VRAM could not be checked.
fn pool_warnings_schema() -> Value {
    json!({
        "type": "array",
        "description": "Why fewer workers than requested were started. MAX_WORKERS: config max_workers cap. VRAM_LIMIT: free VRAM fits fewer GPU workers (free_mib, per_worker_mib, headroom_mib say why). VRAM_UNKNOWN: no GPU memory probe on this machine, currently only NVIDIA via nvidia-smi; nothing was checked.",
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
                "index": {"type": "integer", "minimum": 0, "description": "Pool slot; the worker's --pool-index."},
                "session_id": {"type": "string", "description": "Worker session id, `<session>.pool-<index>`."},
                "pid": {"type": ["integer", "null"]},
                "state": {"type": "string", "enum": ["idle", "syncing", "busy", "exited"], "description": "idle: warm, waiting. syncing: opening the session's state. busy: rendering, see current_job. exited: idled out or died; the next render or pool.prewarm starts it again."},
                "gpu": {"type": "boolean", "description": "Worker GPU init; same as its session."},
                "current_job": {"type": ["string", "null"], "description": "What the worker is doing for its session, e.g. \"render.sequence frames 1-56\"."},
                "uptime_s": {"type": ["number", "null"], "description": "Time since the worker started; null when exited."},
                "vram_mib": {"type": ["integer", "null"], "description": "Peak VRAM the worker reached during its last pool render or VRAM probe. GPU pools only; needs a GPU memory probe (currently NVIDIA via nvidia-smi), else null."},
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
        "description": "One entry per pool worker; empty without a pool or in a GPU-free session.",
        "items": {
            "type": "object",
            "properties": {
                "index": {"type": "integer", "minimum": 0},
                "session_id": {"type": "string"},
                "prewarmed": {"type": "boolean"},
                "reason": {"type": ["string", "null"], "description": "already_warm, gpu_disabled or no_active_camera when the worker rendered nothing."},
                "elapsed_ms": {"type": ["number", "null"], "description": "Wall time of that worker's prewarm."},
                "error": {"type": ["string", "null"]}
            },
            "required": ["index", "session_id", "prewarmed", "reason", "elapsed_ms", "error"],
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
            description: "Answered from in-memory state; workers are not contacted.\nAlso reports this daemon's own slot, role, max_workers, GPU guard VRAM estimate, prewarm timing and inherited render defaults.\nUse config.get for configured values.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap; answers while jobs and renders run.".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "size": {"type": "integer", "minimum": 0, "description": "Worker slots this session daemon runs, as pool.scale sets it; 0 without a pool."},
                    "max_workers": {"type": "integer", "minimum": 1, "description": "Config max_workers cap."},
                    "per_worker_vram_mib": {"type": ["integer", "null"], "description": "VRAM estimate per GPU worker: the first worker's peak during a one-frame probe render (at least the session daemon's own VRAM), raised to the highest peak a worker reaches in later pool renders; null until measured or in GPU-free sessions."},
                    "workers": worker_rows_schema(),
                    "session_id": {"type": "string", "description": "Session id served by this daemon."},
                    "worker_index": {"type": ["integer", "null"], "description": "This daemon's pool slot (--pool-index); null for a session daemon."},
                    "role": {"type": "string", "enum": ["primary", "worker"], "description": "primary for the session daemon, worker for a pool slot."},
                    "gpu": {"type": "boolean", "description": "True when this daemon initialised its GPU backend (--gpu); its workers use the same mode."},
                    "prewarm_shaders": {"type": "boolean", "description": "Configured prewarm_shaders setting."},
                    "prewarmed": {"type": "boolean", "description": "True when pool.prewarm has warmed this daemon since it started."},
                    "prewarm_frames": {"type": "integer", "minimum": 0, "description": "Frames rendered by successful pool.prewarm calls in this daemon."},
                    "last_prewarm_ms": {"type": "integer", "minimum": 0, "description": "Wall time of the last successful prewarm."},
                    "cache_dir": {"type": ["string", "null"], "description": "Effective shared shader-cache directory: config cache_dir, else XDG_CACHE_HOME/blender-agent; null when neither is set."},
                    "xdg_cache_home": {"type": ["string", "null"], "description": "XDG_CACHE_HOME as seen by this daemon; workers get the same."},
                    "idle_shutdown_secs": {"type": "integer", "minimum": 0, "description": "Idle shutdown timeout; 0 disables it."},
                    "default_engine": {"type": "string", "description": "Configured default render engine."},
                    "cycles_device": {"type": "string", "description": "Configured Cycles compute device."},
                    "note": {"type": "string", "description": "How workers relate to this session."}
                },
                "required": ["size", "max_workers", "per_worker_vram_mib", "workers", "session_id", "worker_index", "role", "gpu", "prewarm_shaders", "prewarmed", "prewarm_frames", "last_prewarm_ms", "cache_dir", "xdg_cache_home", "idle_shutdown_secs", "default_engine", "cycles_device", "note"],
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
            summary: "Runs exactly size warm ba-daemon workers for this session, starting missing slots and stopping the highest ones. Use pool.status to list workers without changing the pool.".into(),
            description: "Missing slots, including idled-out ones, start in parallel. Workers are sessions `<session>.pool-N` with their own sockets and tokens, the session's config file, its GPU init and a shared shader cache; each opens a copy of the session's current state.\nThey stop with the session (session.shutdown, idle shutdown, `ba daemon stop --session NAME`), idle out after idle_shutdown_secs, and self-stop within a second of the session crashing.\nGPU sessions: the first worker renders one frame to measure peak VRAM; further workers start only while free VRAM (nvidia-smi, minus room for running workers to grow) fits the per-worker estimate plus 1024 MiB headroom.\nGranted size becomes the live config pool_size; a parallel render.sequence defaults its worker count to it. INVALID_STATE on a pool worker.".into(),
            side_effects: "Starts or stops ba-daemon worker processes (RAM, and VRAM in GPU sessions), writes a temporary scene copy for new workers to open, and with persist true writes pool_size to the config file; this session's scene is unchanged.".into(),
            cost_hint: "Starting workers boots Blender and loads the scene in each; stopping is quick.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "size": {"type": "integer", "minimum": 0, "maximum": 64, "description": "Exact number of warm workers to run; 0 stops them all; clamped to config max_workers."},
                    "persist": {"type": "boolean", "default": false, "description": "Also write pool_size to the config file; nothing spawns from it at daemon start."}
                },
                "required": ["size"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "previous_size": {"type": "integer", "minimum": 0, "description": "Worker slots before this call."},
                    "requested": {"type": "integer", "minimum": 0},
                    "size": {"type": "integer", "minimum": 0, "description": "Worker slots after this call; below requested when max_workers or VRAM limited it, see pool_warnings."},
                    "started": {"type": "integer", "minimum": 0},
                    "stopped": {"type": "integer", "minimum": 0},
                    "gpu": {"type": "boolean", "description": "Workers have GPU init, matching this session."},
                    "workers": worker_rows_schema(),
                    "warnings": {"type": "array", "items": {"type": "string"}, "description": "Messages of pool_warnings."},
                    "pool_warnings": pool_warnings_schema(),
                    "persisted": {"type": "boolean"},
                    "path": {"type": ["string", "null"], "description": "Config file that was written; null when not persisted."},
                    "persist_error": {"type": ["string", "null"], "description": "Why the config file could not be written."}
                },
                "required": ["previous_size", "requested", "size", "started", "stopped", "gpu", "workers", "warnings", "pool_warnings", "persisted", "path", "persist_error"],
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
            summary: "Renders a tiny frame range in this daemon and each pool worker so GPU pipelines and Cycles kernels land in the shared disk shader cache. Use pool.status to inspect warm state.".into(),
            description: "Requires GPU init and an active camera; otherwise prewarmed=false with reason gpu_disabled or no_active_camera and workers empty.\nWorkers are loaded with the session's current state before warming.\nbackground=true runs it as a job with per-frame progress; job.cancel stops it.\nCache directory is set with config.set cache_dir.".into(),
            side_effects: "Writes to the shared shader cache directory, renders into a temp directory that is removed afterwards, holds VRAM while running, and may start worker processes; no scene data changes.".into(),
            cost_hint: "Slow on a cold shader cache, fast on a warm disk cache, instant when already warm.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "workers": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Grow the pool to at least this many workers before warming, as pool.scale does; clamped by max_workers and the VRAM guard, see pool_warnings. Defaults to the workers that already exist."},
                    "mode": {"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"], "default": "workbench", "description": "Render pipeline to compile shaders for."},
                    "frames": {"type": "integer", "minimum": 1, "maximum": 64, "default": 2, "description": "Number of tiny frames to render."},
                    "width": {"type": "integer", "minimum": 16, "maximum": 1024, "default": 160, "description": "Prewarm render width in pixels."},
                    "height": {"type": "integer", "minimum": 16, "maximum": 1024, "default": 90, "description": "Prewarm render height in pixels."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 64, "default": 2, "description": "Samples per prewarm frame."},
                    "force": {"type": "boolean", "description": "Re-render the prewarm even when this daemon is already warm; otherwise an already-warm daemon returns skipped with reason already_warm."}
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
                            "frames": {"type": "integer", "minimum": 0},
                            "width": {"type": "integer"},
                            "height": {"type": "integer"},
                            "samples": {"type": "integer"},
                            "simplify_subdiv": {"type": "integer", "description": "Simplify subdivision level used; -1 = the scene's own Simplify settings, -2 = Simplify off for eevee_full."},
                            "elapsed_ms": {"type": "number", "minimum": 0, "description": "Wall time of the whole call."},
                            "per_frame_ms": {"type": "number", "minimum": 0},
                            "workers": prewarm_worker_rows(),
                            "pool_warnings": pool_warnings_schema()
                        },
                        "required": ["prewarmed", "mode", "engine", "frames", "width", "height", "samples", "simplify_subdiv", "elapsed_ms", "per_frame_ms", "workers", "pool_warnings"],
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
