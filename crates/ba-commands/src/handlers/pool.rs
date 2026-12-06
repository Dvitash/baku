//! `pool.status` / `pool.scale` / `pool.prewarm`: warm worker pool control (RS-15).
//!
//! `ba-daemon` is one warm worker. The supervisor (`ba-supervisor`) owns the
//! multi-process `WorkerPool`: it spawns N daemons with distinct sockets,
//! `--pool-index` and a shared `XDG_CACHE_HOME`, and routes chunked renders.
//! These commands split responsibilities:
//!
//! * `pool.scale` persists the desired pool size in `BaConfig.pool_size` and
//!   reports it; the supervisor is what actually starts/stops worker processes.
//! * `pool.status` reports this daemon's own slot, GPU state, shader-cache
//!   location and whether it has been prewarmed in this session.
//! * `pool.prewarm` renders a tiny frame range through the real render path so
//!   Vulkan/Cycles pipelines land in the shared disk cache. It needs a GPU-backed
//!   daemon plus an active camera; inside a background job it streams per-frame
//!   progress and honours `job.cancel`. A daemon started with `gpu = false`
//!   answers with `"prewarmed": false, "reason": "gpu_disabled"` instead of quietly
//!   spinning up Vulkan.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

static PREWARMED: AtomicBool = AtomicBool::new(false);
static PREWARM_FRAMES: AtomicU64 = AtomicU64::new(0);
static PREWARM_MS: AtomicU64 = AtomicU64::new(0);
static WORKER_INDEX: AtomicI64 = AtomicI64::new(-1);
static GPU_ENABLED: AtomicBool = AtomicBool::new(false);

/// Record which worker slot this daemon occupies (set from `--pool-index`).
pub fn set_worker_index(index: Option<usize>) {
    WORKER_INDEX.store(index.map(|i| i as i64).unwrap_or(-1), Ordering::Relaxed);
}

pub fn worker_index() -> Option<usize> {
    let raw = WORKER_INDEX.load(Ordering::Relaxed);
    (raw >= 0).then_some(raw as usize)
}

/// Record whether this daemon initialised Blender's GPU backend (from `--gpu`).
///
/// The default is `false`: a session that only edits data never needs Vulkan and
/// must not hold VRAM while another workload (e.g. model training) owns the GPU.
pub fn set_gpu_enabled(enabled: bool) {
    GPU_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn gpu_enabled() -> bool {
    GPU_ENABLED.load(Ordering::Relaxed)
}

pub fn is_prewarmed() -> bool {
    PREWARMED.load(Ordering::Relaxed)
}

/// Validated `pool.prewarm` parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct PrewarmParams {
    pub mode: String,
    pub engine: &'static str,
    pub simplify_subdiv: i32,
    pub frames: i32,
    pub width: i32,
    pub height: i32,
    pub samples: i32,
    pub force: bool,
}

impl PrewarmParams {
    pub fn from_params(params: &Value) -> Result<Self, CommandError> {
        let mode_raw = params
            .get("mode")
            .or_else(|| params.get("preview_mode"))
            .and_then(|v| v.as_str())
            .unwrap_or("workbench")
            .trim()
            .to_ascii_lowercase();
        let (mode, engine, simplify_subdiv) = match mode_raw.as_str() {
            "workbench" => ("workbench".to_string(), "BLENDER_WORKBENCH", 0),
            "eevee_fast" | "fast" => ("eevee_fast".to_string(), "BLENDER_EEVEE", 0),
            "eevee_full" | "full" => ("eevee_full".to_string(), "BLENDER_EEVEE", -1),
            other => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Unknown prewarm mode '{}'", other),
                )
                .with_hint("Use \"workbench\" (fastest), \"eevee_fast\" (simplify_subdiv=0) or \"eevee_full\"."));
            }
        };
        let frames = int_param(params, &["frames", "frame_count"], 2, 1, 64)?;
        let width = int_param(params, &["width"], 160, 16, 1920)?;
        let height = int_param(params, &["height"], 90, 16, 1080)?;
        let samples = int_param(params, &["samples"], 2, 1, 64)?;
        Ok(Self {
            mode,
            engine,
            simplify_subdiv,
            frames,
            width,
            height,
            samples,
            force: params
                .get("force")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        })
    }
}

fn int_param(
    params: &Value,
    names: &[&str],
    default: i32,
    min: i32,
    max: i32,
) -> Result<i32, CommandError> {
    let Some(raw) = names.iter().find_map(|name| params.get(*name)) else {
        return Ok(default);
    };
    let value = raw.as_i64().ok_or_else(|| {
        CommandError::new(
            ErrorCode::ValidationError,
            format!("pool.prewarm.{} must be an integer", names[0]),
        )
        .with_hint(format!("Pass an integer between {} and {}.", min, max))
    })?;
    if value < min as i64 || value > max as i64 {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!(
                "pool.prewarm.{} must be between {} and {} (got {})",
                names[0], min, max, value
            ),
        )
        .with_hint("Prewarm is a shader-warmup step: tiny frames, a handful of them."));
    }
    Ok(value as i32)
}

fn skipped(params: &PrewarmParams, reason: &str, hint: &str) -> Value {
    json!({
        "prewarmed": false,
        "reason": reason,
        "mode": params.mode,
        "engine": params.engine,
        "hint": hint,
    })
}

/// Render a tiny frame range to compile shader pipelines and record the result.
///
/// Called by `pool.prewarm` (synchronously) and by the daemon's job runner when
/// the command is submitted with `"background": true`, so both paths share the
/// same warmup and progress behaviour.
pub fn run_prewarm(engine: &BlenderEngine, params: &Value) -> Result<Value, CommandError> {
    let params = PrewarmParams::from_params(params)?;
    if !gpu_enabled() {
        return Ok(skipped(
            &params,
            "gpu_disabled",
            "This daemon was started without GPU init (gpu = false) to keep VRAM free. Restart it with --gpu (or BLENDER_AGENT_GPU=1) to prewarm shader pipelines.",
        ));
    }
    if is_prewarmed() && !params.force {
        return Ok(json!({
            "prewarmed": true,
            "skipped": true,
            "reason": "already_warm",
            "mode": params.mode,
            "frames_total": PREWARM_FRAMES.load(Ordering::Relaxed),
        }));
    }
    crate::handlers::jobs::stage("warming");

    let dir = std::env::temp_dir().join(format!(
        "ba-prewarm-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Cannot create prewarm output dir {}: {}", dir.display(), e),
        )
    })?;
    let pattern = dir.join("f_####").to_string_lossy().into_owned();
    let started = Instant::now();
    let result = unsafe {
        engine.render_anim(
            &pattern,
            Some(params.engine),
            1,
            params.frames,
            1,
            params.width,
            params.height,
            params.samples,
            params.simplify_subdiv,
            crate::handlers::jobs::render_progress_cb(),
            std::ptr::null_mut(),
        )
    };
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    let _ = std::fs::remove_dir_all(&dir);

    match result {
        Ok(anim) => {
            PREWARMED.store(true, Ordering::Relaxed);
            PREWARM_FRAMES.fetch_add(anim.frames_rendered.max(0) as u64, Ordering::Relaxed);
            PREWARM_MS.store(total_ms.round() as u64, Ordering::Relaxed);
            crate::handlers::jobs::stage("warm");
            Ok(json!({
                "prewarmed": true,
                "mode": params.mode,
                "engine": params.engine,
                "frames": anim.frames_rendered,
                "width": params.width,
                "height": params.height,
                "samples": params.samples,
                "simplify_subdiv": params.simplify_subdiv,
                "total_ms": (total_ms * 100.0).round() / 100.0,
                "per_frame_ms": if anim.frames_rendered > 0 {
                    ((total_ms / anim.frames_rendered as f64) * 100.0).round() / 100.0
                } else {
                    0.0
                },
            }))
        }
        Err(e) => {
            if e.message.to_ascii_lowercase().contains("camera") {
                Ok(skipped(
                    &params,
                    "no_active_camera",
                    "Open a .blend with an active camera (session.open) before prewarming; the supervisor prewarms a warm worker after its scene is loaded.",
                ))
            } else if crate::handlers::jobs::is_cancelled() {
                Err(CommandError::new(
                    ErrorCode::JobCancelled,
                    "pool.prewarm cancelled by client",
                ))
            } else {
                Err(CommandError::new(ErrorCode::BlenderError, e.message).with_hint(
                    "pool.prewarm renders a tiny frame range to warm Vulkan/Cycles pipelines; retry after session.open.",
                ))
            }
        }
    }
}

fn cache_location(config: &BaConfig) -> (Option<String>, Option<String>) {
    let xdg = std::env::var("XDG_CACHE_HOME").ok();
    let configured = config
        .cache_dir
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let effective = configured.clone().or_else(|| {
        xdg.as_ref()
            .map(|root| format!("{}/blender-agent", root.trim_end_matches('/')))
    });
    (effective, xdg)
}

fn handle_status(ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    Ok(status_result(ctx.config, &ctx.state.session_id))
}

/// pool.status's result. The daemon also calls it off the actor (control plane),
/// so it must not touch Blender.
pub fn status_result(config: &BaConfig, session_id: &str) -> Value {
    let index = worker_index();
    let (cache_dir, xdg) = cache_location(config);
    json!({
        "pool_size": config.pool_size,
        "session_id": session_id,
        "worker_index": match index { Some(i) => json!(i), None => Value::Null },
        "role": if index.is_some() { "worker" } else { "primary" },
        "gpu": gpu_enabled(),
        "prewarm_shaders": config.prewarm_shaders,
        "prewarmed": is_prewarmed(),
        "prewarm_frames": PREWARM_FRAMES.load(Ordering::Relaxed),
        "last_prewarm_ms": PREWARM_MS.load(Ordering::Relaxed),
        "cache_dir": cache_dir,
        "xdg_cache_home": xdg,
        "idle_shutdown_secs": config.idle_shutdown_secs,
        "default_engine": config.default_engine,
        "cycles_device": config.cycles_device,
        "note": "Warm worker processes are spawned, scaled and health-checked by the ba-supervisor WorkerPool; each daemon reports its own slot, GPU state, shader cache and prewarm state.",
    })
}

fn handle_scale(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let size = params
        .get("size")
        .or_else(|| params.get("workers"))
        .or_else(|| params.get("pool_size"))
        .and_then(|v| v.as_u64())
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::ValidationError,
                "pool.scale.size is required",
            )
            .with_hint("Pass the number of warm workers to keep, e.g. {\"size\": 4} (0 disables warm workers).")
        })?;
    if size > 64 {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("pool.scale.size must be <= 64 (got {})", size),
        )
        .with_hint("Each warm worker is a full Blender process; 0-8 is typical."));
    }
    let previous_size = ctx.config.pool_size;
    ctx.config.pool_size = size as usize;
    let (persisted, path, persist_error) = match crate::handlers::config::persist_config(ctx.config)
    {
        Ok((path, _bytes)) => (true, Some(path), None),
        Err(err) => (false, None, Some(err)),
    };
    // The daemon records the desired size; it never spawns or stops worker
    // processes itself, so started/stopped are always 0 here.
    Ok(json!({
        "previous_size": previous_size,
        "size": size,
        "started": 0,
        "stopped": 0,
        "pool_size": ctx.config.pool_size,
        "persisted": persisted,
        "path": path,
        "persist_error": persist_error,
        "note": "The desired pool size is stored in BaConfig.pool_size; this daemon does not start or stop worker processes itself (ba-supervisor's WorkerPool owns them).",
    }))
}

fn handle_prewarm(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    run_prewarm(ctx.engine, params)
}

/// True for the commands this module owns.
pub fn is_control(cmd: &str) -> bool {
    matches!(cmd, "pool.status" | "pool.scale" | "pool.prewarm")
}

/// Daemon-side entry point (validates against the spec when one is registered).
pub fn control(
    cmd: &str,
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Option<Result<Value, CommandError>> {
    if !is_control(cmd) {
        return None;
    }
    if let Some(err) = crate::handlers::jobs::validate_control(ctx, cmd, params) {
        return Some(Err(err));
    }
    Some(match cmd {
        "pool.status" => handle_status(ctx, params),
        "pool.scale" => handle_scale(ctx, params),
        "pool.prewarm" => handle_prewarm(ctx, params),
        _ => unreachable!(),
    })
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("pool.status", handle_status);
    reg.register("pool.scale", handle_scale);
    reg.register("pool.prewarm", handle_prewarm);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarm_defaults_are_gpu_light() {
        let p = PrewarmParams::from_params(&json!({})).unwrap();
        assert_eq!(p.mode, "workbench");
        assert_eq!(p.engine, "BLENDER_WORKBENCH");
        assert_eq!(p.simplify_subdiv, 0);
        assert_eq!((p.frames, p.width, p.height, p.samples), (2, 160, 90, 2));
        assert!(!p.force);
    }

    #[test]
    fn prewarm_modes_and_aliases() {
        let fast = PrewarmParams::from_params(&json!({
            "mode": "eevee_fast", "frames": 3, "width": 320, "height": 180, "samples": 4, "force": true
        }))
        .unwrap();
        assert_eq!(fast.engine, "BLENDER_EEVEE");
        assert_eq!(fast.simplify_subdiv, 0);
        assert_eq!(fast.frames, 3);
        assert!(fast.force);

        let full =
            PrewarmParams::from_params(&json!({"preview_mode": "eevee_full", "frame_count": 4}))
                .unwrap();
        assert_eq!(full.simplify_subdiv, -1);
        assert_eq!(full.frames, 4);
    }

    #[test]
    fn prewarm_rejects_bad_params() {
        assert!(PrewarmParams::from_params(&json!({"mode": "octane"})).is_err());
        assert!(PrewarmParams::from_params(&json!({"frames": 0})).is_err());
        assert!(PrewarmParams::from_params(&json!({"frames": 1000})).is_err());
        assert!(PrewarmParams::from_params(&json!({"width": "wide"})).is_err());
        assert!(PrewarmParams::from_params(&json!({"height": 5000})).is_err());
    }

    #[test]
    fn worker_and_gpu_flags_roundtrip() {
        set_worker_index(Some(3));
        assert_eq!(worker_index(), Some(3));
        set_worker_index(None);
        assert_eq!(worker_index(), None);

        set_gpu_enabled(false);
        assert!(!gpu_enabled());
        // The default must keep the GPU free.
        set_gpu_enabled(false);
    }

    #[test]
    fn control_names_are_exact() {
        assert!(is_control("pool.status"));
        assert!(is_control("pool.prewarm"));
        assert!(!is_control("pool"));
        assert!(!is_control("config.get"));
    }
}
