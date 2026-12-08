use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::{BA_ERR_NOT_FOUND, ShimError};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Milliseconds on [`clock`] when this session last did work for a client.
static LAST_WORK_MS: AtomicU64 = AtomicU64::new(0);

fn clock() -> &'static Instant {
    static CLOCK: OnceLock<Instant> = OnceLock::new();
    CLOCK.get_or_init(Instant::now)
}

/// Note that the session did work for a client: a command ran on the actor or a job
/// finished. The daemon's idle shutdown and `idle_seconds` measure from here.
///
/// Liveness and monitoring calls are deliberately not work: `session.ping`,
/// `config.get` and `job.*` are answered on the control plane and
/// never reach this, so polling `ba daemon status` / `ba daemon list` neither keeps
/// an unused session (and its VRAM) alive nor reports it as freshly used.
pub fn mark_work() {
    LAST_WORK_MS.store(clock().elapsed().as_millis() as u64, Ordering::SeqCst);
}

/// How long this session has been idle: no command and no job since then.
pub fn idle_for() -> Duration {
    let now = clock().elapsed().as_millis() as u64;
    Duration::from_millis(now.saturating_sub(LAST_WORK_MS.load(Ordering::SeqCst)))
}

/// [`idle_for`] in seconds, rounded like `uptime_s`.
pub fn idle_seconds() -> f64 {
    (idle_for().as_secs_f64() * 1000.0).round() / 1000.0
}

pub fn map_shim_err(e: ShimError) -> CommandError {
    let code = match e.code {
        BA_ERR_NOT_FOUND => ErrorCode::NotFound,
        2 => ErrorCode::ValidationError,
        4 => ErrorCode::InvalidState,
        6 => ErrorCode::DriverUnsafe,
        _ => ErrorCode::BlenderError,
    };
    CommandError::new(code, e.message)
}

fn handle_ping(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let init_gpu = params
        .get("init_gpu")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if init_gpu {
        if !ctx.engine.gpu_enabled() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "init_gpu needs the GPU, but this daemon was started without GPU init (gpu = false)",
            )
            .with_hint(crate::handlers::render::GPU_OPT_IN_HINT));
        }
        let raw = ctx.engine.gpu_info_json().map_err(|e| {
            crate::handlers::gpu::remember_init_error(e.message.clone());
            map_shim_err(e)
        })?;
        crate::handlers::gpu::remember_info(&serde_json::from_str(&raw).unwrap_or(json!({})));
    }
    let gpu = crate::handlers::gpu::state(ctx.engine.gpu_enabled(), false);
    Ok(json!({
        "pong": true,
        "session_id": ctx.state.session_id,
        "blender_version": ctx.engine.version(),
        "uptime_s": (ctx.state.started_at.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        "idle_seconds": idle_seconds(),
        "gpu": gpu,
    }))
}

fn handle_info(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    // bpy.data.filepath is the only place the session's file lives: nothing caches a copy that
    // could drift from it (a snapshot or rollback opens a copy and puts the session's back).
    let filepath = ctx.engine.file_path();
    let mut info = json!({
        "session_id": ctx.state.session_id,
        "pid": std::process::id(),
        "blender_version": ctx.engine.version(),
        "uptime_s": (ctx.state.started_at.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        "idle_seconds": idle_seconds(),
        "gpu": crate::handlers::gpu::state(ctx.engine.gpu_enabled(), false),
        "command_count": ctx.state.command_count,
        "registered_commands": ctx.registered_commands.len(),
        "commands": ctx.registered_commands,
        "dirty": ctx.state.dirty,
        "filepath": filepath,
        "current_snapshot": ctx.state.current_snapshot,
        "snapshots_count": ctx.state.snapshots.len(),
        "snapshots": crate::handlers::snapshot::snapshot_rows(ctx.state),
        "build": build_info(),
    });
    if let Some(file) = saved_file_state(&filepath) {
        info["file"] = file;
    }
    if params.get("digest").and_then(Value::as_bool) == Some(true) {
        info["digest"] = scene_digest(ctx)?;
    }
    Ok(info)
}

/// Size and modification time of the .blend this session has open, read with one stat and
/// without touching the scene: an agent compares them with what it saw to tell whether
/// anything (another session, another tool) saved over the file since it last read it.
/// None when the session has no file or the path is gone.
fn saved_file_state(path: &str) -> Option<Value> {
    if path.is_empty() {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some(json!({"size": meta.len(), "mtime": (mtime * 1e6).round() / 1e6}))
}

/// The contact-sheet tile cache's content digest of the scene (crate::blend_digest): one
/// hash for the scene and one per camera digested on its own, as 16 hex digits.
fn scene_digest(ctx: &CommandContext<'_>) -> Result<Value, CommandError> {
    let cameras: Vec<String> = crate::handlers::scene::scene_view(ctx.engine)?
        .of_type("CAMERA")
        .into_iter()
        .map(|camera| camera.name.clone())
        .collect();
    let digest = crate::shots::scene_digest(ctx.engine, &ctx.state.shm_dir, &cameras)
        .map_err(|message| CommandError::new(ErrorCode::BlenderError, message))?;
    let cameras: serde_json::Map<String, Value> = digest
        .cameras
        .iter()
        .filter(|(_, camera)| camera.isolated)
        .map(|(name, camera)| (name.clone(), json!(format!("{:016x}", camera.local))))
        .collect();
    Ok(json!({"scene": format!("{:016x}", digest.global), "cameras": cameras}))
}

/// Daemon commit/date and the loaded lib with its patch hash: ba-release.sh writes
/// "<sha256 of the patch> <commit>" to .ba-lib-patch next to the lib it installs.
fn build_info() -> Value {
    let (commit, date) = crate::BUILD
        .get()
        .copied()
        .unwrap_or(("unknown", "unknown"));
    let lib = blender_sys::loaded_lib_path();
    let lib_patch = std::fs::read_to_string(lib.with_file_name(".ba-lib-patch"))
        .ok()
        .and_then(|text| {
            text.split_whitespace()
                .next()
                .map(|hash| hash.chars().take(12).collect::<String>())
        });
    json!({
        "commit": commit,
        "date": date,
        "lib": lib.to_string_lossy(),
        "lib_patch": lib_patch,
    })
}

fn handle_reset(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let w = params.get("width").and_then(|v| v.as_i64()).unwrap_or(1920) as i32;
    let h = params
        .get("height")
        .and_then(|v| v.as_i64())
        .unwrap_or(1080) as i32;
    let samples = params.get("samples").and_then(|v| v.as_i64()).unwrap_or(16) as i32;
    let fps = params.get("fps").and_then(|v| v.as_i64()).unwrap_or(24) as i32;
    ctx.engine
        .file_reset(w, h, samples, fps)
        .map_err(map_shim_err)?;
    if params
        .get("clear_snapshots")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        ctx.state.clear_snapshots();
    }
    ctx.state.dirty = false;
    Ok(json!({
        "object_count": 0,
        "engine": "BLENDER_EEVEE",
        "resolution": [w, h, 100],
        "fps": fps,
    }))
}

fn handle_open(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    // Already home-expanded by HandlerRegistry::dispatch.
    let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let allow_scripts = params
        .get("allow_scripts")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let objects = ctx
        .engine
        .file_open(Path::new(path), allow_scripts)
        .map_err(map_shim_err)?;
    ctx.state.dirty = false;
    Ok(json!({"path": path, "object_count": objects}))
}

fn handle_save(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    // Already home-expanded by HandlerRegistry::dispatch.
    let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let copy = params
        .get("copy")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let compress = params
        .get("compress")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Some(parent) = Path::new(path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let bytes = ctx
        .engine
        .file_save(Path::new(path), copy, compress)
        .map_err(map_shim_err)?;
    if !copy {
        ctx.state.dirty = false;
    }
    Ok(json!({"path": path, "bytes": bytes}))
}

fn handle_shutdown(ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    ctx.state.shutdown_requested = true;
    Ok(json!({"bye": true, "session_id": ctx.state.session_id, "pid": std::process::id()}))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("session.ping", handle_ping);
    reg.register("session.info", handle_info);
    reg.register("session.reset", handle_reset);
    reg.register("session.open", handle_open);
    reg.register("session.save", handle_save);
    reg.register("session.shutdown", handle_shutdown);
}
