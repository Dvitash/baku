//! `pool.status` / `pool.scale` / `pool.prewarm`: warm worker pool control (RS-15).
//!
//! Ownership: a session daemon owns its workers. `pool.scale` makes this daemon start
//! or stop warm `ba-daemon` worker processes through ba-supervisor's `WorkerPool`
//! (sessions `<session>.pool-N`, each with its own socket, token and `--pool-index`,
//! the session's config file, GPU mode and shared `XDG_CACHE_HOME`). Each worker's
//! registry record names this session as `owner`, and the worker is started with
//! `--owner-pid`:
//!
//! * session.shutdown / idle shutdown: the daemon stops its workers before it exits;
//! * `ba daemon stop --session X` (SessionManager::stop) also stops every worker whose
//!   record names X as owner, and only those;
//! * a crash or SIGKILL of the session daemon: each worker notices within 250 ms that
//!   its owner pid is gone and shuts itself down. (PR_SET_PDEATHSIG is not used: it
//!   follows the spawning thread, and workers are spawned from short-lived threads.)
//! * workers idle out after the session's idle_shutdown_secs like any daemon; the next
//!   render or `pool.prewarm` starts them again.
//!
//! Workers get the session's scene by opening a copy saved for them (`sync_scene`).
//! GPU workers are only started when the card's free VRAM fits them (`vram_guard`).
//!
//! * `pool.status` reports this daemon's slot, GPU state, shader cache and prewarm
//!   state, plus its workers (pid, state, gpu, current job, uptime). It is answered
//!   on the control plane from `VIEW`, without touching Blender or the workers.
//! * `pool.prewarm` renders a tiny frame range through the real render path so
//!   Vulkan/Cycles pipelines land in the shared disk cache, in this daemon and in its
//!   workers. It needs a GPU-backed daemon plus an active camera; inside a background
//!   job it streams per-frame progress and honours `job.cancel`. A daemon started
//!   with `gpu = false` answers `"prewarmed": false, "reason": "gpu_disabled"`.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_supervisor::{
    DaemonLauncher, PoolJob, SessionManager, SupervisorError, WorkerPool, pid_alive, vram,
};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
            "eevee_full" | "full" => (
                "eevee_full".to_string(),
                "BLENDER_EEVEE",
                super::render::SIMPLIFY_OFF,
            ),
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
    super::gpu::acquire()?;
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
                    "pool.prewarm renders a tiny frame range to warm GPU and Cycles pipelines; retry after session.open.",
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
    let view = VIEW.lock().unwrap_or_else(|e| e.into_inner());
    let now = unix_now();
    let workers: Vec<Value> = view
        .workers
        .iter()
        .map(|w| {
            let alive = w.pid.is_some_and(pid_alive);
            json!({
                "index": w.index,
                "session_id": w.session_id,
                "pid": w.pid,
                "state": if alive { w.state } else { "exited" },
                "gpu": view.gpu,
                "current_job": if alive { json!(w.current_job) } else { Value::Null },
                "uptime_s": if alive { json!(((now - w.started_at).max(0.0) * 10.0).round() / 10.0) } else { Value::Null },
                "vram_mib": w.vram_mib,
                "socket_path": w.socket_path,
            })
        })
        .collect();
    json!({
        "pool_size": view.workers.len(),
        "max_workers": config.max_workers,
        "per_worker_vram_mib": view.per_worker_vram_mib,
        "workers": workers,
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
        "note": "workers are this session daemon's warm worker processes (pool.scale starts and stops them; they stop with the session). state exited means a worker idled out or died; the next render or pool.prewarm starts it again.",
    })
}

fn handle_scale(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let size = params
        .get("size")
        .or_else(|| params.get("workers"))
        .or_else(|| params.get("pool_size"))
        .and_then(|v| v.as_u64())
        .ok_or_else(|| {
            CommandError::new(ErrorCode::ValidationError, "pool.scale.size is required").with_hint(
                "Pass the number of warm workers to keep, e.g. {\"size\": 4} (0 stops them all).",
            )
        })?;
    if size > 64 {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("pool.scale.size must be <= 64 (got {})", size),
        )
        .with_hint("Each warm worker is a full Blender process; 0-8 is typical."));
    }
    let outcome = scale_pool(ctx, size as usize, ScaleMode::Exact, VramProbe::default())?;
    ctx.config.pool_size = outcome.size;
    // pool_size is informational (nothing spawns workers from it), so the config file is only
    // written on request.
    let persist = params.get("persist").and_then(Value::as_bool) == Some(true);
    let (persisted, path, persist_error) = if !persist {
        (false, None, None)
    } else {
        match crate::handlers::config::persist_config(ctx.config) {
            Ok((path, _bytes)) => (true, Some(path), None),
            Err(err) => (false, None, Some(err)),
        }
    };
    let status = status_result(ctx.config, &ctx.state.session_id);
    Ok(json!({
        "previous_size": outcome.previous,
        "requested": size,
        "size": outcome.size,
        "started": outcome.started,
        "stopped": outcome.stopped,
        "gpu": ctx.engine.gpu_enabled(),
        "workers": status["workers"],
        "warnings": outcome.warnings,
        "pool_size": ctx.config.pool_size,
        "persisted": persisted,
        "path": path,
        "persist_error": persist_error,
    }))
}

fn handle_prewarm(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let mut result = run_prewarm(ctx.engine, params)?;
    let (workers, warnings) = prewarm_workers(ctx, params)?;
    result["workers"] = json!(workers);
    result["pool_warnings"] = json!(warnings);
    Ok(result)
}

// --------------------------------------------------------------------------- //
// Worker pool owned by this session daemon
// --------------------------------------------------------------------------- //

/// How this daemon launches its workers (set once by ba-daemon at startup).
#[derive(Debug, Clone, Default)]
pub struct PoolOwner {
    /// ba-daemon executable for workers; None resolves BLENDER_AGENT_DAEMON_BIN, a
    /// sibling of the current executable, then PATH.
    pub daemon_program: Option<PathBuf>,
    /// The session daemon's effective idle shutdown, inherited by its workers.
    pub idle_shutdown_secs: Option<u64>,
}

static OWNER: Mutex<Option<PoolOwner>> = Mutex::new(None);

pub fn configure_owner(owner: PoolOwner) {
    *OWNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(owner);
}

struct Pool {
    workers: WorkerPool,
    /// Runtime dir made for the workers of a daemon started outside the supervisor.
    private_runtime: Option<PathBuf>,
}

/// The live pool. Only the actor thread changes it (scene-plane commands).
static POOL: Mutex<Option<Pool>> = Mutex::new(None);

#[derive(Debug, Clone)]
struct WorkerView {
    index: usize,
    session_id: String,
    pid: Option<u32>,
    socket_path: Option<String>,
    started_at: f64,
    state: &'static str,
    current_job: Option<String>,
    vram_mib: Option<u64>,
}

/// What pool.status reports without touching the actor or the workers.
#[derive(Debug)]
struct PoolView {
    gpu: bool,
    per_worker_vram_mib: Option<u64>,
    workers: Vec<WorkerView>,
}

static VIEW: Mutex<PoolView> = Mutex::new(PoolView {
    gpu: false,
    per_worker_vram_mib: None,
    workers: Vec::new(),
});

static SYNC_SEQ: AtomicU64 = AtomicU64::new(0);

fn view() -> std::sync::MutexGuard<'static, PoolView> {
    VIEW.lock().unwrap_or_else(|e| e.into_inner())
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn sup_err(error: SupervisorError) -> CommandError {
    let body = error.to_body();
    CommandError {
        code: body.code,
        message: body.message,
        fix_hint: body.fix_hint,
        details: body.details,
    }
}

/// Worker session ids are `<session>.pool-N`; long session names are shortened and
/// made unique with a hash so ids stay within the 64-character limit.
fn worker_prefix(session_id: &str) -> String {
    if session_id.len() <= 40 {
        return format!("{session_id}.pool");
    }
    let hash = session_id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{}-{:08x}.pool", &session_id[..30], hash as u32)
}

/// Live pool size: the default `workers` of render.sequence (1 without a pool).
pub fn pool_size() -> usize {
    view().workers.len()
}

fn make_pool(ctx: &CommandContext<'_>) -> Result<Pool, CommandError> {
    let owner = OWNER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default();
    let session_id = ctx.state.session_id.clone();
    let mut config = ctx.config.clone();
    if let Some(secs) = owner.idle_shutdown_secs {
        config.idle_shutdown_secs = secs;
    }
    // Daemons started by the supervisor share its runtime dir, so `ba daemon list/stop`
    // see the workers; a daemon started directly gets a private one.
    let private_runtime = std::env::var_os("BLENDER_AGENT_RUNTIME_DIR")
        .is_none()
        .then(|| {
            std::env::temp_dir().join(format!("ba-pool-{}-{}", std::process::id(), session_id))
        });
    let mut manager = SessionManager::try_new(private_runtime.clone(), config).map_err(sup_err)?;
    manager.owner = Some(session_id.clone());
    manager.set_boot_timeout(manager.boot_timeout.max(Duration::from_secs(60)));
    manager.set_call_timeout(Duration::from_secs(600));
    let mut launcher = DaemonLauncher {
        program: owner.daemon_program,
        args: vec!["--owner-pid".into(), std::process::id().to_string().into()],
        env: vec![(
            "BLENDER_AGENT_CONFIG".into(),
            crate::handlers::config::config_path().into_os_string(),
        )],
    };
    // Same shader cache as this daemon (launcher env wins over the manager's default).
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        launcher.env.push(("XDG_CACHE_HOME".into(), xdg));
    }
    manager.set_daemon_launcher(launcher);
    let gpu = ctx.engine.gpu_enabled();
    let mut workers = WorkerPool::new(manager, 0).with_prefix(worker_prefix(&session_id));
    workers.set_gpu_enabled(gpu);
    view().gpu = gpu;
    Ok(Pool {
        workers,
        private_runtime,
    })
}

/// Rebuild the worker rows from the supervisor's view (pids, sockets, start times).
fn refresh_view(pool: &Pool) {
    let status = pool.workers.status();
    let mut view = view();
    let old = std::mem::take(&mut view.workers);
    view.workers = status
        .workers
        .iter()
        .map(|w| {
            let previous = old
                .iter()
                .find(|o| o.index == w.index && o.pid == w.status.pid);
            WorkerView {
                index: w.index,
                session_id: w.session_id.clone(),
                pid: w.status.pid,
                socket_path: Some(w.status.socket_path.to_string_lossy().into_owned()),
                started_at: w.status.started_at.unwrap_or_else(unix_now),
                state: "idle",
                current_job: None,
                vram_mib: previous.and_then(|p| p.vram_mib),
            }
        })
        .collect();
}

fn set_worker_state(indices: &[usize], state: &'static str, job: Option<&str>) {
    let mut view = view();
    for w in view
        .workers
        .iter_mut()
        .filter(|w| indices.contains(&w.index))
    {
        w.state = state;
        w.current_job = job.map(str::to_string);
    }
}

/// Highest VRAM reading per worker pid while work runs. EEVEE frees most of its render
/// buffers after a render, so a reading taken afterwards underestimates what a worker needs.
#[derive(Debug)]
struct VramPeaks {
    by_pid: std::collections::HashMap<u32, u64>,
    last: Option<Instant>,
    every: Duration,
}

impl VramPeaks {
    fn every(every: Duration) -> Self {
        Self {
            by_pid: std::collections::HashMap::new(),
            last: None,
            every,
        }
    }

    /// Take a reading (~15 ms with nvidia-smi) unless the last one is more recent than `every`.
    fn sample(&mut self) {
        if self.last.is_some_and(|t| t.elapsed() < self.every) {
            return;
        }
        self.last = Some(Instant::now());
        for (pid, mib) in vram::process_vram_mib().unwrap_or_default() {
            let peak = self.by_pid.entry(pid).or_insert(0);
            *peak = (*peak).max(mib);
        }
    }

    /// Store each worker's peak, raise the per-worker estimate to the largest one and
    /// return it.
    fn record(mut self) -> Option<u64> {
        self.last = None;
        self.sample();
        let mut view = view();
        let mut max = None;
        for w in view.workers.iter_mut() {
            if let Some(mib) = w.pid.and_then(|pid| self.by_pid.get(&pid).copied()) {
                w.vram_mib = Some(mib);
                max = max.max(Some(mib));
            }
        }
        if let Some(peak) = max {
            view.per_worker_vram_mib = Some(view.per_worker_vram_mib.unwrap_or(0).max(peak));
        }
        max
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ScaleMode {
    /// pool.scale: exactly this many workers.
    Exact,
    /// Renders and prewarm: at least this many (never shrink the pool).
    AtLeast,
}

struct ScaleOutcome {
    previous: usize,
    size: usize,
    started: usize,
    stopped: usize,
    /// Workers that already opened the session's current state during this call.
    synced: Vec<usize>,
    warnings: Vec<Value>,
}

/// The render that measures the first GPU worker's VRAM: frame, width, height (0 = scene).
#[derive(Debug, Clone, Copy, Default)]
pub struct VramProbe {
    pub frame: Option<i32>,
    pub width: i32,
    pub height: i32,
}

fn scale_pool(
    ctx: &mut CommandContext<'_>,
    requested: usize,
    mode: ScaleMode,
    probe: VramProbe,
) -> Result<ScaleOutcome, CommandError> {
    if worker_index().is_some() {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            "This daemon is a pool worker; workers do not run pools of their own",
        )
        .with_hint(
            "Send pool.scale, pool.prewarm and render.sequence workers>1 to the session daemon that owns the pool.",
        ));
    }
    let mut warnings = Vec::new();
    let cap = ctx.config.max_workers.max(1);
    let mut target = requested;
    if target > cap {
        warnings.push(json!({
            "code": "MAX_WORKERS",
            "requested": requested,
            "granted": cap,
            "max_workers": cap,
            "message": format!("{requested} workers requested; config max_workers caps this session at {cap}."),
        }));
        target = cap;
    }
    let mut slot = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() && target == 0 {
        return Ok(ScaleOutcome {
            previous: 0,
            size: 0,
            started: 0,
            stopped: 0,
            synced: Vec::new(),
            warnings,
        });
    }
    if slot.is_none() {
        *slot = Some(make_pool(ctx)?);
    }
    let pool = slot.as_mut().expect("pool was just created");
    let previous = pool.workers.size();
    if mode == ScaleMode::AtLeast {
        target = target.max(previous);
    }
    let before: Vec<Option<u32>> = {
        let view = view();
        (0..previous.max(target))
            .map(|i| {
                view.workers
                    .iter()
                    .find(|w| w.index == i)
                    .and_then(|w| w.pid.filter(|pid| pid_alive(*pid)))
            })
            .collect()
    };
    let mut synced = Vec::new();
    if ctx.engine.gpu_enabled() && target > previous {
        target = vram_guard(
            ctx,
            pool,
            previous,
            target,
            probe,
            &mut synced,
            &mut warnings,
        )?;
    }
    pool.workers.scale(target).map_err(sup_err)?;
    refresh_view(pool);
    let fresh: Vec<usize> = {
        let view = view();
        view.workers
            .iter()
            .filter(|w| w.pid.is_some() && before.get(w.index).copied().flatten() != w.pid)
            .map(|w| w.index)
            .collect()
    };
    let stopped = before
        .iter()
        .enumerate()
        .filter(|(i, pid)| *i >= target && pid.is_some())
        .count();
    let unsynced: Vec<usize> = fresh
        .iter()
        .copied()
        .filter(|i| !synced.contains(i))
        .collect();
    sync_scene(ctx, pool, &unsynced)?;
    synced.extend(unsynced);
    Ok(ScaleOutcome {
        previous,
        size: target,
        started: fresh.len(),
        stopped,
        synced,
        warnings,
    })
}

/// How many GPU workers may run: start the first one and measure its peak VRAM while it
/// renders one frame of the scene (at least this daemon's own VRAM), then admit only as many more as free VRAM fits with
/// VRAM_HEADROOM_MIB to spare (free VRAM minus what running workers may still grow by). Later pool renders raise the estimate to the largest peak
/// a worker reached. Fewer workers than requested come with a VRAM_LIMIT warning.
fn vram_guard(
    ctx: &mut CommandContext<'_>,
    pool: &mut Pool,
    previous: usize,
    target: usize,
    probe: VramProbe,
    synced: &mut Vec<usize>,
    warnings: &mut Vec<Value>,
) -> Result<usize, CommandError> {
    let Some(memory) = vram::query_gpu_memory() else {
        warnings.push(json!({
            "code": "VRAM_UNKNOWN",
            "requested": target,
            "granted": target,
            "message": format!(
                "Free VRAM could not be measured (GPU memory probe: {}; only NVIDIA via nvidia-smi is supported), so it was not checked before starting GPU workers.",
                vram::backend().name()
            ),
        }));
        return Ok(target);
    };
    let mut current = previous;
    let known = view().per_worker_vram_mib;
    let per_worker = match known {
        Some(mib) => mib,
        None => {
            if current == 0 {
                let floor = vram::MIN_WORKER_VRAM_MIB;
                if vram::workers_that_fit(1, memory.free_mib, floor, vram::VRAM_HEADROOM_MIB) == 0 {
                    warnings.push(vram_warning(target, 0, memory.free_mib, floor));
                    return Ok(0);
                }
                pool.workers.scale(1).map_err(sup_err)?;
                refresh_view(pool);
                current = 1;
            }
            sync_scene(ctx, pool, &[0])?;
            synced.push(0);
            // The probe frame renders on worker 0 under this session's GPU slot.
            super::gpu::acquire()?;
            let measured = probe_render(pool, probe).unwrap_or(0);
            // This daemon holds the same scene; when it has rendered, that is a floor too.
            let own = vram::process_vram_mib()
                .and_then(|usage| usage.get(&std::process::id()).copied())
                .unwrap_or(0);
            let estimate = measured.max(own).max(vram::MIN_WORKER_VRAM_MIB);
            view().per_worker_vram_mib = Some(estimate);
            estimate
        }
    };
    // Running workers hold less than they need while rendering: reserve the difference.
    let usage = vram::process_vram_mib().unwrap_or_default();
    let reserved: u64 = view()
        .workers
        .iter()
        .filter_map(|w| w.pid.filter(|pid| pid_alive(*pid)))
        .map(|pid| per_worker.saturating_sub(usage.get(&pid).copied().unwrap_or(0)))
        .sum();
    let free = vram::query_gpu_memory()
        .map_or(memory.free_mib, |m| m.free_mib)
        .saturating_sub(reserved);
    let granted = current
        + vram::workers_that_fit(
            target.saturating_sub(current),
            free,
            per_worker,
            vram::VRAM_HEADROOM_MIB,
        );
    if granted < target {
        warnings.push(vram_warning(target, granted, free, per_worker));
    }
    Ok(granted.min(target))
}

fn vram_warning(requested: usize, granted: usize, free_mib: u64, per_worker_mib: u64) -> Value {
    json!({
        "code": "VRAM_LIMIT",
        "requested": requested,
        "granted": granted,
        "free_mib": free_mib,
        "per_worker_mib": per_worker_mib,
        "headroom_mib": vram::VRAM_HEADROOM_MIB,
        "message": format!(
            "Started {granted} of {requested} GPU workers: {free_mib} MiB VRAM free, about {per_worker_mib} MiB per worker and {} MiB kept free.",
            vram::VRAM_HEADROOM_MIB
        ),
    })
}

/// One frame on worker 0 with the scene's samples at render size, sampling its VRAM every
/// 50 ms while it renders. Returns worker 0's peak.
fn probe_render(pool: &mut Pool, probe: VramProbe) -> Option<u64> {
    let out = std::env::temp_dir().join(format!(
        "ba-pool-probe-{}-{}.png",
        std::process::id(),
        SYNC_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut params = json!({"path": out, "background": true});
    if let Some(frame) = probe.frame {
        params["frame"] = json!(frame);
    }
    if probe.width > 0 {
        params["width"] = json!(probe.width);
    }
    if probe.height > 0 {
        params["height"] = json!(probe.height);
    }
    set_worker_state(&[0], "busy", Some("vram probe render"));
    let mut peaks = VramPeaks::every(Duration::from_millis(50));
    // No camera or a failed render still leaves a measurable Blender process.
    let submitted = pool
        .workers
        .run_parallel(vec![PoolJob::new("render.frame", params).on_worker(0)]);
    let job_id = submitted.ok().and_then(|r| {
        r.first()?
            .result
            .as_ref()?
            .get("job_id")?
            .as_str()
            .map(str::to_string)
    });
    if let (Some(job_id), Ok(client)) = (job_id, pool.workers.worker(0)) {
        let deadline = Instant::now() + Duration::from_secs(600);
        while Instant::now() < deadline {
            peaks.sample();
            let state = client
                .call("job.status", json!({"job_id": job_id}))
                .ok()
                .and_then(|v| v["state"].as_str().map(str::to_string));
            if state.is_none_or(|s| crate::handlers::jobs::is_terminal_state(&s)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    let _ = std::fs::remove_file(&out);
    set_worker_state(&[0], "idle", None);
    peaks.record()
}

/// Load the session's current state into workers: save a copy, each worker opens it.
fn sync_scene(
    ctx: &mut CommandContext<'_>,
    pool: &mut Pool,
    indices: &[usize],
) -> Result<(), CommandError> {
    if indices.is_empty() {
        return Ok(());
    }
    let dir = ctx.state.shm_dir.clone();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!(
        "pool-sync-{}.blend",
        SYNC_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    ctx.engine.file_save(&path, true, false).map_err(|e| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Could not save the session's state for its workers: {}", e),
        )
        .with_hint(format!(
            "Workers open a copy saved in {}; check free space there (BLENDER_AGENT_SHM_DIR moves it).",
            dir.display()
        ))
    })?;
    set_worker_state(indices, "syncing", Some("session.open"));
    let mut rounds = vec![("session.open", json!({"path": path}))];
    if ctx.engine.gpu_enabled()
        && let Some(device) = crate::handlers::render::last_cycles_device()
    {
        // The Cycles device is a preference, not part of the .blend.
        rounds.push(("render.configure", json!({"cycles_device": device})));
    }
    let mut failure = None;
    for (cmd, params) in rounds {
        let jobs = indices
            .iter()
            .map(|&i| PoolJob::new(cmd, params.clone()).on_worker(i))
            .collect();
        match pool.workers.run_parallel(jobs) {
            Ok(results) => {
                if let Some(bad) = results.iter().find(|r| !r.is_ok()) {
                    failure = Some(
                        CommandError::new(
                            ErrorCode::BlenderError,
                            format!(
                                "Worker {} could not load the session's state ({}): {}",
                                bad.session_id,
                                cmd,
                                bad.error.as_deref().unwrap_or("no result")
                            ),
                        )
                        .with_hint("Check the worker log (ba daemon list), or scale the pool to 0 and back."),
                    );
                    break;
                }
            }
            Err(e) => {
                failure = Some(sup_err(e));
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&path);
    set_worker_state(indices, "idle", None);
    failure.map_or(Ok(()), Err)
}

/// Stop this daemon's workers (session shutdown). A no-op without a pool.
pub fn shutdown_workers() {
    let pool = POOL.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(pool) = pool {
        let _ = pool.workers.shutdown();
        if let Some(dir) = pool.private_runtime {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    view().workers.clear();
}

/// render.sequence chunks rendered by the pool, merged in frame order.
#[derive(Debug, Clone)]
pub struct ParallelSequence {
    pub workers: usize,
    pub chunks: Vec<Value>,
    pub frames_rendered: i32,
    pub first_frame_ms: Option<f64>,
    pub steady_frame_ms: Option<f64>,
    pub first_render_in_session: bool,
    /// The workers' warnings, prefixed with their index.
    pub warnings: Vec<String>,
}

/// Render `frames` with up to `workers` pool workers: grow the pool if needed (max_workers
/// and the VRAM guard may grant fewer), load the session's state into each worker, give
/// each a contiguous slice of the frames as a background render.sequence (workers 1), and
/// wait for them, forwarding progress and cancellation. Returns None (render in-process)
/// when fewer than two workers are available, plus the pool's structured warnings.
#[allow(clippy::too_many_arguments)]
pub fn render_sequence_parallel(
    ctx: &mut CommandContext<'_>,
    params: &Value,
    frames: &[i32],
    step: i32,
    out_dir: &Path,
    workers: usize,
    probe: VramProbe,
) -> Result<(Option<ParallelSequence>, Vec<Value>), CommandError> {
    // The workers render under this session's GPU slot (they take none of their own).
    super::gpu::acquire()?;
    let want = workers.min(frames.len());
    let outcome = scale_pool(ctx, want, ScaleMode::AtLeast, probe)?;
    let warnings = outcome.warnings;
    let n = outcome.size.min(want);
    if n < 2 {
        return Ok((None, warnings));
    }
    let mut slot = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pool) = slot.as_mut() else {
        return Ok((None, warnings));
    };
    let stale: Vec<usize> = (0..n).filter(|i| !outcome.synced.contains(i)).collect();
    sync_scene(ctx, pool, &stale)?;

    let mut base: Map<String, Value> = params.as_object().cloned().unwrap_or_default();
    for key in [
        "workers",
        "encode_mp4",
        "fps",
        "background",
        "priority",
        "job",
    ] {
        base.remove(key);
    }
    base.insert("out_dir".into(), json!(out_dir));
    base.insert("frame_step".into(), json!(step));
    base.insert("workers".into(), json!(1));
    base.insert("background".into(), json!(true));
    let (per, extra) = (frames.len() / n, frames.len() % n);
    let mut parts: Vec<&[i32]> = Vec::with_capacity(n);
    let mut at = 0;
    for i in 0..n {
        let len = per + usize::from(i < extra);
        parts.push(&frames[at..at + len]);
        at += len;
    }
    let session = ctx.state.session_id.clone();
    let jobs: Vec<PoolJob> = parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            let mut p = base.clone();
            p.insert("frame_start".into(), json!(part[0]));
            p.insert("frame_end".into(), json!(part[part.len() - 1]));
            p.insert(
                "job".into(),
                json!({"name": format!("{session} render.sequence part {i}")}),
            );
            PoolJob::new("render.sequence", Value::Object(p)).on_worker(i)
        })
        .collect();
    for (i, part) in parts.iter().enumerate() {
        let label = format!(
            "render.sequence frames {}-{}",
            part[0],
            part[part.len() - 1]
        );
        set_worker_state(&[i], "busy", Some(&label));
    }
    let mut peaks = ctx
        .engine
        .gpu_enabled()
        .then(|| VramPeaks::every(Duration::from_millis(200)));
    let result = run_parts(pool, jobs, &parts, frames.len(), peaks.as_mut());
    let all: Vec<usize> = (0..n).collect();
    set_worker_state(&all, "idle", None);
    if let Some(peaks) = peaks {
        peaks.record();
    }
    let results = result?;

    let mut merged = ParallelSequence {
        workers: n,
        chunks: Vec::new(),
        frames_rendered: 0,
        first_frame_ms: None,
        steady_frame_ms: None,
        first_render_in_session: false,
        warnings: Vec::new(),
    };
    let (mut steady_sum, mut steady_count) = (0.0, 0.0);
    for (i, r) in results.iter().enumerate() {
        for chunk in r["chunks"].as_array().into_iter().flatten() {
            let mut chunk = chunk.clone();
            chunk["worker"] = json!(i);
            merged.chunks.push(chunk);
        }
        let rendered = r["frames_rendered"].as_i64().unwrap_or(0);
        merged.frames_rendered += rendered as i32;
        if let Some(first) = r["first_frame_ms"].as_f64() {
            merged.first_frame_ms =
                Some(merged.first_frame_ms.map_or(first, |m: f64| m.max(first)));
        }
        if let Some(steady) = r["steady_frame_ms"].as_f64() {
            let calls = r["chunks"].as_array().map_or(1, Vec::len) as f64;
            let weight = (rendered as f64 - calls).max(1.0);
            steady_sum += steady * weight;
            steady_count += weight;
        }
        merged.first_render_in_session |= r["first_render_in_session"].as_bool() == Some(true);
        for w in r["warnings"].as_array().into_iter().flatten() {
            if let Some(text) = w.as_str() {
                merged.warnings.push(format!("worker {i}: {text}"));
            }
        }
    }
    merged.steady_frame_ms = (steady_count > 0.0).then(|| steady_sum / steady_count);
    Ok((Some(merged), warnings))
}

/// Submit the parts as background jobs and wait for all of them. Cancelling the
/// session's job cancels every part; one failed part fails the call.
fn run_parts(
    pool: &mut Pool,
    jobs: Vec<PoolJob>,
    parts: &[&[i32]],
    total: usize,
    mut peaks: Option<&mut VramPeaks>,
) -> Result<Vec<Value>, CommandError> {
    let submitted = pool.workers.run_parallel(jobs).map_err(sup_err)?;
    let clients: Vec<_> = (0..parts.len())
        .map(|i| pool.workers.worker(i))
        .collect::<Result<_, _>>()
        .map_err(sup_err)?;
    let mut ids: Vec<Option<String>> = submitted
        .iter()
        .map(|r| {
            r.result
                .as_ref()
                .and_then(|v| v["job_id"].as_str())
                .map(str::to_string)
        })
        .collect();
    let cancel_all = |ids: &[Option<String>]| {
        for (client, id) in clients.iter().zip(ids) {
            if let Some(id) = id {
                let _ = client.call("job.cancel", json!({"job_id": id}));
            }
        }
    };
    if let Some((i, bad)) = submitted.iter().enumerate().find(|(_, r)| !r.is_ok()) {
        cancel_all(&ids);
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!(
                "Worker {} did not accept its frames: {}",
                bad.session_id,
                bad.error.as_deref().unwrap_or("no job id")
            ),
        )
        .with_details(json!({"worker": i})));
    }
    let scope = crate::handlers::jobs::current_scope();
    let mut finished: Vec<Option<Value>> = vec![None; parts.len()];
    let mut done = vec![0i64; parts.len()];
    let mut reported = -1i64;
    loop {
        if crate::handlers::jobs::is_cancelled() {
            cancel_all(&ids);
            return Err(CommandError::new(
                ErrorCode::JobCancelled,
                "render.sequence cancelled by client; its pool workers were cancelled too",
            ));
        }
        for i in 0..parts.len() {
            if finished[i].is_some() {
                continue;
            }
            let id = ids[i].clone().unwrap_or_default();
            match clients[i].call("job.status", json!({"job_id": id})) {
                Ok(view) => {
                    done[i] = view["frames_done"].as_i64().unwrap_or(done[i]);
                    let state = view["state"].as_str().unwrap_or("");
                    if crate::handlers::jobs::is_terminal_state(state) {
                        ids[i] = None;
                        finished[i] = Some(view);
                    }
                }
                Err(e) => {
                    ids[i] = None;
                    cancel_all(&ids);
                    return Err(CommandError::new(
                        ErrorCode::BlenderError,
                        format!("Lost pool worker {i} while it rendered frames {}-{}: {}", parts[i][0], parts[i][parts[i].len() - 1], e),
                    )
                    .with_hint("The worker may have crashed (see its log via ba daemon list); render again to respawn it."));
                }
            }
        }
        let sum: i64 = done.iter().sum();
        if sum != reported
            && let Some(scope) = &scope
        {
            reported = sum;
            let progress = sum as f32 / total.max(1) as f32;
            scope.record_progress(sum as i32, total as i32, progress, "render");
        }
        if finished.iter().all(Option::is_some) {
            break;
        }
        if let Some(peaks) = peaks.as_deref_mut() {
            peaks.sample();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut results = Vec::with_capacity(parts.len());
    for (i, view) in finished.into_iter().enumerate() {
        let view = view.unwrap_or_default();
        if view["state"] == "succeeded" {
            results.push(view["result"].clone());
            continue;
        }
        let body = &view["error"];
        let code = serde_json::from_value(body["code"].clone()).unwrap_or(ErrorCode::BlenderError);
        let mut details = body["details"].clone();
        if !details.is_object() {
            details = json!({});
        }
        details["worker"] = json!(i);
        details["frames"] = json!([parts[i][0], parts[i][parts[i].len() - 1]]);
        let mut err = CommandError::new(
            code,
            format!(
                "Pool worker {i} failed frames {}-{}: {}",
                parts[i][0],
                parts[i][parts[i].len() - 1],
                body["message"].as_str().unwrap_or("job did not succeed")
            ),
        )
        .with_details(details);
        if let Some(hint) = body["fix_hint"].as_str() {
            err = err.with_hint(hint);
        }
        cancel_all(&ids);
        return Err(err);
    }
    Ok(results)
}

/// Warm the pool's workers (pool.prewarm): grow to `workers` if given, load the
/// session's state into each, then prewarm all of them in parallel.
fn prewarm_workers(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<(Vec<Value>, Vec<Value>), CommandError> {
    if worker_index().is_some() || !ctx.engine.gpu_enabled() {
        return Ok((Vec::new(), Vec::new()));
    }
    // The workers prewarm under this session's GPU slot (they take none of their own).
    super::gpu::acquire()?;
    let wanted = params
        .get("workers")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let live = pool_size();
    if live == 0 && wanted.is_none() {
        return Ok((Vec::new(), Vec::new()));
    }
    let outcome = scale_pool(
        ctx,
        wanted.unwrap_or(live),
        ScaleMode::AtLeast,
        VramProbe::default(),
    )?;
    let mut slot = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pool) = slot.as_mut() else {
        return Ok((Vec::new(), outcome.warnings));
    };
    let n = pool.workers.size();
    if n == 0 {
        return Ok((Vec::new(), outcome.warnings));
    }
    let stale: Vec<usize> = (0..n).filter(|i| !outcome.synced.contains(i)).collect();
    sync_scene(ctx, pool, &stale)?;
    let mut forwarded = params.as_object().cloned().unwrap_or_default();
    for key in ["workers", "timeout_s"] {
        forwarded.remove(key);
    }
    let forwarded = Value::Object(forwarded);
    let all: Vec<usize> = (0..n).collect();
    set_worker_state(&all, "busy", Some("pool.prewarm"));
    let jobs = (0..n)
        .map(|i| PoolJob::new("pool.prewarm", forwarded.clone()).on_worker(i))
        .collect();
    let results = pool.workers.run_parallel(jobs);
    set_worker_state(&all, "idle", None);
    let rows = results
        .map_err(sup_err)?
        .into_iter()
        .map(|r| {
            let value = r.result.clone().unwrap_or(Value::Null);
            json!({
                "index": r.worker,
                "session_id": r.session_id,
                "prewarmed": value["prewarmed"].as_bool().unwrap_or(false),
                "reason": value.get("reason").cloned().unwrap_or(Value::Null),
                "total_ms": value.get("total_ms").cloned().unwrap_or(Value::Null),
                "error": r.error,
            })
        })
        .collect();
    Ok((rows, outcome.warnings))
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
        assert_eq!(full.simplify_subdiv, super::super::render::SIMPLIFY_OFF);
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
