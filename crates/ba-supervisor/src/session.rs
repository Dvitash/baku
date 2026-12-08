//! Persistent named sessions: 0600 registry, flock, auto-start, crash recovery,
//! idle-timeout configuration and shared shader cache wiring (RS-14).
//!
//! The high-level flow is:
//!
//!   ensure_running(id) -> reuse healthy daemon, else start a detached one
//!   call(id, cmd)      -> ensure + run; on a broken socket respawn, restore the
//!                         last tracked snapshot and retry exactly once
//!   stop(id)           -> graceful session.shutdown, then verified SIGTERM/KILL
//!
//! State lives in <runtime>/sessions/<id>.json (mode 0600), sockets in
//! <runtime>/sockets/<id>.sock (or a short /tmp fallback), logs in
//! <runtime>/logs/<id>.log and per-session flock files in <runtime>/locks.

use crate::cache::ShaderCache;
use crate::error::{Result, SupervisorError};
use crate::paths::{
    ensure_private_dir, resolve_runtime_root, short_socket_root, socket_path_for, tail_file,
    validate_session_id,
};
use crate::process::{
    FileLock, pid_alive, process_has_cmdline, process_is_our_daemon, process_running,
    process_started_unix, terminate_pid, terminate_process,
};
use ba_protocol::shm::shm_base_dir;
use ba_protocol::transport::{self, Stream};
use ba_protocol::{
    BaConfig, CommandError, ErrorCode, GpuDecision, GpuMode, Request, Response, read_frame,
    write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Session used by the CLI when no --session flag is given.
pub const DEFAULT_SESSION: &str = "default";
const DEFAULT_BOOT_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(120);
const LOG_TAIL_BYTES: usize = 4000;
/// How long stop() waits for a session to exit before it terminates what is left.
const STOP_GRACE: Duration = Duration::from_secs(5);

static UNIQUE: AtomicU64 = AtomicU64::new(1);

/// On-disk registry entry returned by the daemon supervisor.
///
/// The field set matches the M1 contract: exactly session_id, pid, socket_path,
/// token, started_at and log_file, plus last_snapshot_path only when known and
/// owner only for pool workers (the session whose daemon spawned them).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub pid: u32,
    pub socket_path: PathBuf,
    pub token: String,
    pub started_at: f64,
    pub log_file: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_snapshot_path: Option<PathBuf>,
    /// Session that owns this worker: stopping the owner stops it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// What SessionManager::stop_with did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StopOutcome {
    /// A daemon for the session was running (or still exiting) when the stop began.
    pub was_running: bool,
    /// The daemon and every pool worker it had have exited.
    pub stopped: bool,
    /// The daemon's pid, when one was running.
    pub pid: Option<u32>,
    /// Pool workers of the session that were running and have exited.
    pub workers_stopped: usize,
    /// Pool workers still running when the wait ended.
    pub workers_running: usize,
    pub elapsed: Duration,
}

/// Lifecycle state reported by SessionManager::status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    NotFound,
    Running,
    Unresponsive,
    Stale,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Running => "running",
            Self::Unresponsive => "unresponsive",
            Self::Stale => "stale",
        }
    }
}

/// Rich status for one named session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatus {
    pub session_id: String,
    pub pid: Option<u32>,
    pub socket_path: PathBuf,
    pub token: Option<String>,
    pub started_at: Option<f64>,
    pub log_file: PathBuf,
    pub running: bool,
    pub healthy: bool,
    pub stale: bool,
    pub pid_alive: bool,
    pub socket_exists: bool,
    pub status: SessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blender_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objects_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Seconds since the session last finished a command or job (0 while one runs), from
    /// its `session.ping` (the probe itself does not reset it): a long uptime with a small
    /// `idle_seconds` is in use, with a large one it is only waiting to time out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_seconds: Option<f64>,
    /// The session's live GPU state as `session.info`/`session.ping` report it
    /// (`{enabled, backend, reason}`), so a GPU-free session is not read off an
    /// older line of its append-only log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<Value>,
}

fn env_boot_timeout() -> Option<Duration> {
    let raw = std::env::var("BLENDER_AGENT_BOOT_TIMEOUT_MS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let legacy = std::env::var("BA_DAEMON_BOOT_TIMEOUT_MS")
                .ok()
                .filter(|s| !s.trim().is_empty())?;
            eprintln!("[ba-supervisor] warning: BA_DAEMON_BOOT_TIMEOUT_MS is deprecated; use BLENDER_AGENT_BOOT_TIMEOUT_MS instead");
            Some(legacy)
        })?;
    raw.trim()
        .parse::<u64>()
        .ok()
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
}

/// How to launch ba-daemon. Defaults are resolved from BLENDER_AGENT_DAEMON_BIN, the
/// sibling of the current executable and PATH. Embedders/tests may replace it.
#[derive(Debug, Clone, Default)]
pub struct DaemonLauncher {
    pub program: Option<PathBuf>,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

impl DaemonLauncher {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: Some(program.into()),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

/// A thin client for one warm session. Each call opens a fresh socket
/// connection (the daemon listener is cheap; the CLI round-trip is ~0.3 ms).
#[derive(Debug, Clone)]
pub struct SessionClient {
    socket_path: PathBuf,
    token: String,
    timeout: Duration,
}

impl SessionClient {
    pub fn new(
        socket_path: impl Into<PathBuf>,
        token: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            socket_path: socket_path.into(),
            token: token.into(),
            timeout,
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Run one command and return its result object.
    pub fn call(&self, cmd: &str, params: Value) -> Result<Value> {
        exchange_value(&self.socket_path, &self.token, cmd, params, self.timeout)
    }

    pub fn call_simple(&self, cmd: &str) -> Result<Value> {
        self.call(cmd, json!({}))
    }

    pub fn ping(&self) -> Result<Value> {
        self.call_simple("session.ping")
    }

    /// Open a persistent stream for several requests over one connection. The
    /// caller is responsible for writing length-prefixed frames with the
    /// session token in each request.
    pub fn open_stream(&self) -> Result<Stream> {
        let stream = transport::connect(&self.socket_path).map_err(|e| {
            SupervisorError::io(format!("connect {}", self.socket_path.display()), e)
        })?;
        stream
            .set_read_timeout(Some(self.timeout))
            .and_then(|()| stream.set_write_timeout(Some(self.timeout)))
            .map_err(|e| SupervisorError::io("configure session socket timeouts", e))?;
        Ok(stream)
    }
}

/// The outcome of an ensure_running call, including whether a daemon was spawned.
pub(crate) struct EnsureOutcome {
    pub client: SessionClient,
    pub recovery: Option<Value>,
    #[allow(dead_code)]
    pub started: bool,
}

/// Persistent named sessions with on-demand auto-start and crash recovery.
#[derive(Debug, Clone)]
pub struct SessionManager {
    pub runtime_root: PathBuf,
    pub config: BaConfig,
    pub sessions_dir: PathBuf,
    pub sockets_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub locks_dir: PathBuf,
    pub boot_timeout: Duration,
    pub call_timeout: Duration,
    pub daemon: DaemonLauncher,
    /// Some: the caller chose GPU or GPU-free ([`Self::set_init_gpu`]); None: decided when a
    /// daemon starts ([`Self::gpu_decision`]).
    pub init_gpu: Option<bool>,
    pub init_error: Option<String>,
    /// Recorded as the owner of every session this manager starts (pool workers).
    pub owner: Option<String>,
    shader_cache: ShaderCache,
    snapshots: Arc<Mutex<HashMap<String, PathBuf>>>,
}

impl SessionManager {
    /// Best-effort constructor matching the skeleton contract. Directory
    /// creation errors are recorded in init_error and surfaced by the first
    /// operation instead of panicking.
    pub fn new(runtime_dir: Option<PathBuf>, config: BaConfig) -> Self {
        let mut manager = Self::assemble(runtime_dir, config);
        if let Err(e) = manager.ensure_dirs() {
            manager.init_error = Some(e.to_string());
        }
        manager
    }

    /// Fallible constructor for embedders that want to fail fast.
    pub fn try_new(runtime_dir: Option<PathBuf>, config: BaConfig) -> Result<Self> {
        let manager = Self::assemble(runtime_dir, config);
        manager.ensure_dirs()?;
        Ok(manager)
    }

    pub fn with_default() -> Self {
        Self::new(None, BaConfig::default())
    }

    fn assemble(runtime_dir: Option<PathBuf>, config: BaConfig) -> Self {
        let runtime_root = resolve_runtime_root(runtime_dir.as_deref());
        let shader_cache = ShaderCache::resolve(&config);
        let boot_timeout = env_boot_timeout().unwrap_or(DEFAULT_BOOT_TIMEOUT);
        Self {
            sessions_dir: runtime_root.join("sessions"),
            sockets_dir: runtime_root.join("sockets"),
            logs_dir: runtime_root.join("logs"),
            locks_dir: runtime_root.join("locks"),
            runtime_root,
            config,
            boot_timeout,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            daemon: DaemonLauncher::default(),
            init_gpu: None,
            init_error: None,
            owner: None,
            shader_cache,
            snapshots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.runtime_root,
            &self.sessions_dir,
            &self.sockets_dir,
            &self.logs_dir,
            &self.locks_dir,
        ] {
            ensure_private_dir(dir).map_err(|e| {
                SupervisorError::io(format!("create runtime directory {}", dir.display()), e)
            })?;
        }
        self.shader_cache.ensure()
    }

    // -- configuration ----------------------------------------------------

    pub fn set_daemon_launcher(&mut self, launcher: DaemonLauncher) {
        self.daemon = launcher;
    }

    pub fn set_daemon_program(&mut self, program: impl Into<PathBuf>) {
        self.daemon.program = Some(program.into());
    }

    pub fn set_boot_timeout(&mut self, timeout: Duration) {
        self.boot_timeout = timeout;
    }

    pub fn set_call_timeout(&mut self, timeout: Duration) {
        self.call_timeout = timeout;
    }

    pub fn set_init_gpu(&mut self, init_gpu: bool) {
        self.init_gpu = Some(init_gpu);
    }

    /// Whether the daemons this manager starts get the GPU, and why: the caller's choice
    /// ([`Self::set_init_gpu`]), else this manager's config (environment overrides included),
    /// where gpu = auto defers to the user config file and then to a usable GPU device. Reads
    /// the file and probes only when called (daemon start), never on the request path.
    pub fn gpu_decision(&self) -> GpuDecision {
        match self.init_gpu {
            Some(true) => GpuDecision {
                enabled: true,
                reason: "requested by the caller (--gpu)".to_string(),
            },
            Some(false) => GpuDecision {
                enabled: false,
                reason: "requested GPU-free by the caller (--no-gpu)".to_string(),
            },
            None => {
                let mut config = self.config.clone();
                if config.gpu_env.is_none()
                    && config.gpu == GpuMode::Auto
                    && let Ok(file) = BaConfig::load_file(BaConfig::config_path())
                {
                    config.gpu = file.gpu;
                }
                config.gpu_decision(ba_protocol::platform::usable_gpu_device)
            }
        }
    }

    pub fn set_idle_shutdown_secs(&mut self, secs: u64) {
        self.config.idle_shutdown_secs = secs;
    }

    pub fn set_cache_dir(&mut self, cache_dir: Option<PathBuf>) {
        self.config.cache_dir = cache_dir;
        self.shader_cache = ShaderCache::resolve(&self.config);
    }

    pub fn shader_cache(&self) -> &ShaderCache {
        &self.shader_cache
    }

    pub fn idle_shutdown_secs(&self) -> u64 {
        self.config.idle_shutdown_secs
    }

    // -- paths ------------------------------------------------------------

    pub fn socket_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(socket_path_for(&self.runtime_root, session_id))
    }

    pub fn record_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(self.sessions_dir.join(format!("{session_id}.json")))
    }

    pub fn log_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(self.logs_dir.join(format!("{session_id}.log")))
    }

    pub fn lock_path(&self, session_id: &str) -> Result<PathBuf> {
        validate_session_id(session_id)?;
        Ok(self.locks_dir.join(format!("{session_id}.lock")))
    }

    fn lock(&self, session_id: &str) -> Result<FileLock> {
        let path = self.lock_path(session_id)?;
        FileLock::acquire(&path)
            .map_err(|e| SupervisorError::io(format!("acquire session lock {}", path.display()), e))
    }

    // -- registry ---------------------------------------------------------

    pub fn read_record(&self, session_id: &str) -> Option<SessionRecord> {
        let path = self.record_path(session_id).ok()?;
        let raw = std::fs::read_to_string(&path).ok()?;
        let record: SessionRecord = serde_json::from_str(&raw).ok()?;
        if record.session_id != session_id {
            return None;
        }
        Some(record)
    }

    fn write_record(&self, record: &SessionRecord) -> Result<()> {
        let path = self.record_path(&record.session_id)?;
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent).map_err(|e| {
                SupervisorError::io(format!("create sessions directory {}", parent.display()), e)
            })?;
        }
        let payload = serde_json::to_vec(record)
            .map_err(|e| SupervisorError::Internal(format!("serialize session record: {e}")))?;
        let tmp = self.sessions_dir.join(format!(
            ".{}.{}.{}.tmp",
            record.session_id,
            std::process::id(),
            UNIQUE.fetch_add(1, Ordering::Relaxed)
        ));
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| SupervisorError::io(format!("write {}", tmp.display()), e))?;
            file.write_all(&payload)
                .and_then(|()| file.sync_all())
                .map_err(|e| SupervisorError::io(format!("write {}", tmp.display()), e))?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| {
            SupervisorError::io(format!("rename {} -> {}", tmp.display(), path.display()), e)
        })?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }

    fn remove_record(&self, session_id: &str) {
        if let Ok(path) = self.record_path(session_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    pub fn remember_snapshot(&self, session_id: &str, path: impl AsRef<Path>) -> Result<()> {
        validate_session_id(session_id)?;
        let resolved =
            std::path::absolute(path.as_ref()).unwrap_or_else(|_| path.as_ref().to_path_buf());
        if let Ok(mut snapshots) = self.snapshots.lock() {
            snapshots.insert(session_id.to_string(), resolved.clone());
        }
        if let Some(mut record) = self.read_record(session_id) {
            record.last_snapshot_path = Some(resolved);
            self.write_record(&record)?;
        }
        Ok(())
    }

    pub fn last_snapshot_path(&self, session_id: &str) -> Option<PathBuf> {
        if let Ok(snapshots) = self.snapshots.lock()
            && let Some(path) = snapshots.get(session_id)
        {
            return Some(path.clone());
        }
        self.read_record(session_id)?.last_snapshot_path
    }

    fn track_snapshot(&self, session_id: &str, cmd: &str, params: &Value, result: &Value) {
        let mut candidate: Option<String> = None;
        if cmd == "snapshot.save" {
            candidate = result
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if candidate.is_none() {
            candidate = result
                .get("snapshot_path")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if candidate.is_none() {
            candidate = params
                .get("snapshot_path")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if let Some(path) = candidate {
            let _ = self.remember_snapshot(session_id, path);
        }
    }

    // -- health / cleanup -------------------------------------------------

    fn probe(
        &self,
        record: &SessionRecord,
        timeout: Duration,
        expect_session: Option<&str>,
    ) -> Option<Value> {
        if !record.socket_path.exists() {
            return None;
        }
        let info = exchange_value(
            &record.socket_path,
            &record.token,
            "session.ping",
            json!({}),
            timeout,
        )
        .ok()?;
        if info.get("pong").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        if let Some(expected) = expect_session
            && info.get("session_id").and_then(Value::as_str) != Some(expected)
        {
            return None;
        }
        Some(info)
    }

    fn socket_dir_allowed(&self, path: &Path) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        let Ok(parent) = std::path::absolute(parent) else {
            return false;
        };
        let allowed = [
            std::path::absolute(&self.sockets_dir),
            std::path::absolute(&self.runtime_root),
            std::path::absolute(short_socket_root()),
        ];
        allowed
            .into_iter()
            .flatten()
            .any(|candidate| candidate == parent)
    }

    fn cleanup_files(&self, record: &SessionRecord, preserve_snapshots: bool) {
        if record.socket_path.exists() && self.socket_dir_allowed(&record.socket_path) {
            let _ = std::fs::remove_file(&record.socket_path);
        }
        self.remove_record(&record.session_id);
        self.cleanup_shm(record, preserve_snapshots);
    }

    fn cleanup_shm(&self, record: &SessionRecord, preserve_snapshots: bool) {
        let dir = session_shm_dir(&record.session_id, record.pid);
        if !dir.is_dir() || pid_alive(record.pid) {
            return;
        }
        if preserve_snapshots {
            let tracked: Vec<PathBuf> = self
                .snapshots
                .lock()
                .map(|map| map.values().cloned().collect())
                .unwrap_or_default();
            let mut all = tracked;
            if let Some(path) = &record.last_snapshot_path {
                all.push(path.clone());
            }
            if all.iter().any(|snapshot| {
                std::path::absolute(snapshot)
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    == std::path::absolute(&dir).ok()
            }) {
                return;
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Before a crashed daemon's files are cleaned up, track the newest snapshot it
    /// saved in /dev/shm (unless the tracked one is newer), so recovery restores it
    /// whichever front door (socket, ba, MCP) saved it. The dirs are found by session
    /// prefix, because a listing may already have pruned the record naming that daemon's
    /// pid. Returns whether a snapshot was adopted.
    fn adopt_crash_snapshot(&self, session_id: &str, pid: Option<u32>) -> bool {
        let Some((newest, saved_at)) = newest_crash_snapshot(session_id, pid) else {
            return false;
        };
        let tracked_at = self
            .last_snapshot_path(session_id)
            .and_then(|path| std::fs::metadata(path).ok()?.modified().ok());
        if tracked_at.is_none_or(|tracked| saved_at > tracked)
            && let Ok(mut snapshots) = self.snapshots.lock()
        {
            snapshots.insert(session_id.to_string(), newest);
            return true;
        }
        false
    }

    /// Remove the snapshot dirs of every dead daemon of this session (the one just
    /// stopped and crashed ones kept for recovery).
    fn remove_dead_shm_dirs(&self, session_id: &str) {
        for dir in dead_shm_dirs(session_id) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // -- spawn ------------------------------------------------------------

    fn resolve_daemon_program(&self) -> Result<PathBuf> {
        let mut searched = Vec::new();
        if let Some(program) = &self.daemon.program {
            searched.push(program.display().to_string());
            if is_executable(program) {
                return Ok(program.clone());
            }
            return Err(SupervisorError::DaemonNotFound { searched });
        }
        let env_daemon = std::env::var_os("BLENDER_AGENT_DAEMON_BIN").or_else(|| {
            let legacy = std::env::var_os("BA_DAEMON_BIN")?;
            eprintln!("[ba-supervisor] warning: BA_DAEMON_BIN is deprecated; use BLENDER_AGENT_DAEMON_BIN instead");
            Some(legacy)
        });
        if let Some(value) = env_daemon {
            let program = PathBuf::from(value);
            searched.push(program.display().to_string());
            if is_executable(&program) {
                return Ok(program);
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut dirs = Vec::new();
            if let Some(dir) = exe.parent() {
                dirs.push(dir.to_path_buf());
                if let Some(parent) = dir.parent() {
                    dirs.push(parent.to_path_buf());
                }
            }
            for dir in dirs {
                let candidate = dir.join("ba-daemon");
                searched.push(candidate.display().to_string());
                if is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let candidate = dir.join("ba-daemon");
                searched.push(candidate.display().to_string());
                if is_executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        Err(SupervisorError::DaemonNotFound { searched })
    }

    /// Spawn contract with RS-15's ba-daemon:
    ///
    ///   ba-daemon --socket PATH --session ID --token TOKEN
    ///             [--idle-timeout SECS] [--init-gpu]
    ///
    /// env: BLENDER_AGENT_TOKEN, XDG_CACHE_HOME (one shared shader cache),
    /// BLENDER_AGENT_RUNTIME_DIR, BLENDER_AGENT_GPU (+ BLENDER_AGENT_GPU_REASON), BLENDER_AGENT_IDLE_SHUTDOWN_SECS,
    /// BLENDER_AGENT_SESSION.
    ///
    /// The daemon must bind PATH with mode 0600, answer session.ping with
    /// pong/session_id, implement session.info/session.shutdown, and use the
    /// idle timeout to release VRAM. It must NOT initialise the GPU unless
    /// --init-gpu is passed (the GPU is reserved for training by default).
    fn spawn_daemon(
        &self,
        session_id: &str,
        token: &str,
        socket_path: &Path,
        log_file: &Path,
    ) -> Result<u32> {
        let program = self.resolve_daemon_program()?;
        self.shader_cache.ensure()?;
        if let Some(parent) = socket_path.parent() {
            ensure_private_dir(parent).map_err(|e| {
                SupervisorError::io(format!("create socket directory {}", parent.display()), e)
            })?;
        }
        if let Some(parent) = log_file.parent() {
            ensure_private_dir(parent).map_err(|e| {
                SupervisorError::io(format!("create log directory {}", parent.display()), e)
            })?;
        }
        if socket_path.exists() {
            let _ = std::fs::remove_file(socket_path);
        }

        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(log_file)
            .map_err(|e| {
                SupervisorError::io(format!("open daemon log {}", log_file.display()), e)
            })?;
        let stderr = log
            .try_clone()
            .map_err(|e| SupervisorError::io("clone daemon log handle", e))?;

        let mut command = Command::new(&program);
        command.args(&self.daemon.args);
        command
            .arg("--socket")
            .arg(socket_path)
            .arg("--session")
            .arg(session_id);
        if self.config.idle_shutdown_secs > 0 {
            command
                .arg("--idle-shutdown")
                .arg(self.config.idle_shutdown_secs.to_string());
        }
        let gpu = self.gpu_decision();
        if gpu.enabled {
            command.arg("--gpu");
        }
        command
            .env("BLENDER_AGENT_TOKEN", token)
            .env("BLENDER_AGENT_GPU", if gpu.enabled { "1" } else { "0" })
            .env(ba_protocol::platform::ENV_GPU_REASON, &gpu.reason)
            .env("XDG_CACHE_HOME", &self.shader_cache.root)
            .env("BLENDER_AGENT_RUNTIME_DIR", &self.runtime_root)
            .env(
                "BLENDER_AGENT_IDLE_SHUTDOWN_SECS",
                self.config.idle_shutdown_secs.to_string(),
            )
            .env("BLENDER_AGENT_SESSION", session_id)
            // External GPU admission belongs to the calling command, not to a daemon that
            // outlives it: clients send it per request instead (Request::gpu_admitted).
            .env_remove(ba_protocol::ENV_GPU_ADMITTED);
        for (key, value) in &self.daemon.env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = command
            .spawn()
            .map_err(|e| SupervisorError::io(format!("spawn {}", program.display()), e))?;
        let pid = child.id();
        let deadline = Instant::now() + self.boot_timeout;
        loop {
            if let Ok(Some(_status)) = child.try_wait() {
                return Err(SupervisorError::DaemonExited {
                    pid: Some(pid),
                    log_tail: tail_file(log_file, LOG_TAIL_BYTES),
                });
            }
            if socket_path.exists()
                && exchange_value(
                    socket_path,
                    token,
                    "session.ping",
                    json!({}),
                    Duration::from_secs(1),
                )
                .is_ok()
            {
                return Ok(pid);
            }
            if Instant::now() >= deadline {
                terminate_pid(pid, Duration::from_secs(1));
                return Err(SupervisorError::BootTimeout {
                    seconds: self.boot_timeout.as_secs_f64(),
                    log_tail: tail_file(log_file, LOG_TAIL_BYTES),
                });
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // -- lifecycle --------------------------------------------------------

    pub fn start(&self, session_id: &str) -> Result<SessionStatus> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        self.start_unlocked(session_id, false)
    }

    pub fn start_force(&self, session_id: &str) -> Result<SessionStatus> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        self.start_unlocked(session_id, true)
    }

    fn start_unlocked(&self, session_id: &str, force_restart: bool) -> Result<SessionStatus> {
        self.ensure_dirs()?;
        if force_restart {
            self.stop_unlocked(session_id)?;
        } else if let Some(record) = self.read_record(session_id) {
            if pid_alive(record.pid) {
                if self
                    .probe(&record, Duration::from_secs(2), Some(session_id))
                    .is_some()
                {
                    return self.status_with_timeout(session_id, Duration::from_secs(2));
                }
                if process_is_our_daemon(record.pid, &record.socket_path) {
                    terminate_pid(record.pid, Duration::from_secs(3));
                }
            }
            self.cleanup_files(&record, true);
        }

        let token = random_token();
        let socket_path = self.socket_path(session_id)?;
        let log_file = self.log_path(session_id)?;
        let pid = self.spawn_daemon(session_id, &token, &socket_path, &log_file)?;
        let record = SessionRecord {
            session_id: session_id.to_string(),
            pid,
            socket_path,
            token,
            started_at: now_unix(),
            log_file,
            last_snapshot_path: self
                .snapshots
                .lock()
                .ok()
                .and_then(|map| map.get(session_id).cloned()),
            owner: self.owner.clone(),
        };
        if let Err(e) = self.write_record(&record) {
            terminate_pid(pid, Duration::from_secs(2));
            self.cleanup_files(&record, false);
            return Err(e);
        }
        self.status_with_timeout(session_id, Duration::from_secs(2))
    }

    pub fn ensure_running(&self, session_id: &str) -> Result<SessionClient> {
        self.ensure_running_ex(session_id).map(|(client, _)| client)
    }

    /// Like ensure_running, but also reports whether a dead/stale daemon was
    /// replaced. The recovery object is attached by call() when relevant.
    pub fn ensure_running_ex(&self, session_id: &str) -> Result<(SessionClient, Option<Value>)> {
        let outcome = self.ensure_running_outcome(session_id)?;
        Ok((outcome.client, outcome.recovery))
    }

    pub(crate) fn ensure_running_outcome(&self, session_id: &str) -> Result<EnsureOutcome> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        self.ensure_running_unlocked(session_id)
    }

    fn ensure_running_unlocked(&self, session_id: &str) -> Result<EnsureOutcome> {
        let started_at = Instant::now();
        let mut replaced = false;
        let mut old_pid = None;
        let mut original_error = None;

        if let Some(record) = self.read_record(session_id) {
            // The record is shared by every process supervising the session (ba, MCP,
            // embedders), so its tracked snapshot wins over this process's memory.
            if let Ok(mut snapshots) = self.snapshots.lock() {
                match &record.last_snapshot_path {
                    Some(snapshot) => snapshots.insert(session_id.to_string(), snapshot.clone()),
                    None => snapshots.remove(session_id),
                };
            }
            old_pid = Some(record.pid);
            let alive = pid_alive(record.pid);
            // A daemon that exited cleanly (session.shutdown, idle timeout) removes its
            // socket and snapshots; a crashed one leaves both behind.
            let clean_exit = !alive && !record.socket_path.exists();
            if alive {
                if self
                    .probe(&record, Duration::from_secs(2), Some(session_id))
                    .is_some()
                {
                    let client =
                        SessionClient::new(record.socket_path, record.token, self.call_timeout);
                    return Ok(EnsureOutcome {
                        client,
                        recovery: None,
                        started: false,
                    });
                }
                if process_is_our_daemon(record.pid, &record.socket_path) {
                    terminate_pid(record.pid, Duration::from_secs(3));
                }
                original_error = Some("previous daemon was alive but unresponsive".to_string());
            } else {
                original_error =
                    Some("previous daemon was not running (stale registry/socket)".to_string());
            }
            if clean_exit {
                self.cleanup_files(&record, false);
                self.remove_dead_shm_dirs(session_id);
            } else {
                self.adopt_crash_snapshot(session_id, Some(record.pid));
                self.cleanup_files(&record, true);
            }
            replaced = true;
        } else {
            let socket_path = self.socket_path(session_id)?;
            if socket_path.exists() && !socket_has_listener(&socket_path) {
                let _ = std::fs::remove_file(&socket_path);
            }
            // A listing prunes a crashed daemon's record; its snapshots are still in
            // /dev/shm under <session>-<pid>, so adopt them and recover as if the record
            // were still there.
            if self.adopt_crash_snapshot(session_id, None) {
                replaced = true;
                original_error = Some(
                    "previous daemon's record was pruned; its snapshot was adopted".to_string(),
                );
            }
        }

        let status = self.start_unlocked(session_id, false)?;
        let record =
            self.read_record(session_id)
                .ok_or_else(|| SupervisorError::NotRegistered {
                    session_id: session_id.to_string(),
                })?;
        let client = SessionClient::new(
            record.socket_path.clone(),
            record.token.clone(),
            self.call_timeout,
        );
        let recovery = if replaced {
            let (restored, restore_error) = self.restore_snapshot(&client, session_id);
            Some(json!({
                "session_id": session_id,
                "old_pid": old_pid,
                "new_pid": status.pid,
                "cause": "stale_state",
                "recovery_ms": round_ms(started_at.elapsed().as_secs_f64() * 1000.0),
                "original_error": original_error,
                "restored_snapshot": restored,
                "restore_error": restore_error,
            }))
        } else {
            None
        };
        Ok(EnsureOutcome {
            client,
            recovery,
            started: true,
        })
    }

    /// [`Self::status`] with its own probe timeout, for callers that want a quick answer or
    /// none (a GPU-wait error naming the sessions that hold the slots).
    pub fn status_within(
        &self,
        session_id: &str,
        probe_timeout: Duration,
    ) -> Result<SessionStatus> {
        self.status_with_timeout(session_id, probe_timeout)
    }

    pub fn status(&self, session_id: &str) -> Result<SessionStatus> {
        validate_session_id(session_id)?;
        self.status_with_timeout(session_id, Duration::from_secs(2))
    }

    /// Status shape for a session with no registry entry (used by pool.status
    /// and by the CLI when a name has never been started).
    pub fn not_found_status(&self, session_id: &str) -> SessionStatus {
        SessionStatus {
            session_id: session_id.to_string(),
            pid: None,
            socket_path: self
                .socket_path(session_id)
                .unwrap_or_else(|_| self.sockets_dir.join(format!("{session_id}.sock"))),
            token: None,
            started_at: None,
            log_file: self
                .log_path(session_id)
                .unwrap_or_else(|_| self.logs_dir.join(format!("{session_id}.log"))),
            running: false,
            healthy: false,
            stale: false,
            pid_alive: false,
            socket_exists: false,
            status: SessionState::NotFound,
            blender_version: None,
            uptime_s: None,
            objects_count: None,
            idle_timeout_secs: Some(self.config.idle_shutdown_secs),
            idle_seconds: None,
            gpu: None,
        }
    }

    fn status_with_timeout(
        &self,
        session_id: &str,
        probe_timeout: Duration,
    ) -> Result<SessionStatus> {
        let socket_path = self.socket_path(session_id)?;
        let log_file = self.log_path(session_id)?;
        let Some(record) = self.read_record(session_id) else {
            let _ = (socket_path, log_file);
            return Ok(self.not_found_status(session_id));
        };

        let alive = pid_alive(record.pid);
        let socket_exists = record.socket_path.exists();
        let mut status = SessionStatus {
            session_id: session_id.to_string(),
            pid: Some(record.pid),
            socket_path: record.socket_path.clone(),
            token: Some(record.token.clone()),
            started_at: Some(record.started_at),
            log_file: record.log_file.clone(),
            running: false,
            healthy: false,
            stale: !alive,
            pid_alive: alive,
            socket_exists,
            status: if alive {
                SessionState::Unresponsive
            } else {
                SessionState::Stale
            },
            blender_version: None,
            uptime_s: None,
            objects_count: None,
            idle_timeout_secs: Some(self.config.idle_shutdown_secs),
            idle_seconds: None,
            gpu: None,
        };
        if alive && let Some(info) = self.probe(&record, probe_timeout, Some(session_id)) {
            status.running = true;
            status.healthy = true;
            status.stale = false;
            status.status = SessionState::Running;
            status.blender_version = info
                .get("blender_version")
                .and_then(Value::as_str)
                .map(str::to_string);
            status.uptime_s = info.get("uptime_s").and_then(Value::as_f64);
            status.objects_count = info.get("objects_count").and_then(Value::as_i64);
            status.idle_seconds = info.get("idle_seconds").and_then(Value::as_f64);
            status.gpu = info.get("gpu").cloned();
        }
        Ok(status)
    }

    pub fn stop(&self, session_id: &str) -> Result<bool> {
        self.stop_with(session_id, STOP_GRACE, true)
            .map(|outcome| outcome.was_running)
    }

    /// Stop a session and wait up to `wait` until its daemon and its pool workers have
    /// all exited. The daemon is asked to shut down (it cancels its running job and stops
    /// its workers); with `kill`, whatever still runs when `wait` expires gets SIGTERM,
    /// then SIGKILL. A daemon that is still exiting keeps its record, so the next stop
    /// finds and waits for it again.
    pub fn stop_with(&self, session_id: &str, wait: Duration, kill: bool) -> Result<StopOutcome> {
        validate_session_id(session_id)?;
        let _lock = self.lock(session_id)?;
        self.stop_unlocked_with(session_id, wait, kill)
    }

    fn stop_unlocked(&self, session_id: &str) -> Result<bool> {
        self.stop_unlocked_with(session_id, STOP_GRACE, true)
            .map(|outcome| outcome.was_running)
    }

    fn stop_unlocked_with(
        &self,
        session_id: &str,
        wait: Duration,
        kill: bool,
    ) -> Result<StopOutcome> {
        let started = Instant::now();
        if let Ok(mut snapshots) = self.snapshots.lock() {
            snapshots.remove(session_id);
        }
        let deadline = started + wait;
        let Some(record) = self.read_record(session_id) else {
            self.remove_dead_shm_dirs(session_id);
            let (workers_stopped, workers_running) =
                self.stop_owned_by_with(session_id, deadline, kill);
            return Ok(StopOutcome {
                workers_stopped,
                workers_running,
                elapsed: started.elapsed(),
                ..StopOutcome::default()
            });
        };
        // An exiting daemon (socket gone, leader thread a zombie) no longer answers a
        // ping but still runs until its last thread has torn down.
        let running = self.record_running(&record);
        let healthy = running
            && self
                .probe(&record, Duration::from_secs(1), Some(session_id))
                .is_some();
        let workers: Vec<SessionRecord> = self
            .owned_records(session_id)
            .into_iter()
            .filter(|worker| self.record_running(worker))
            .collect();
        if healthy {
            let _ = exchange_value(
                &record.socket_path,
                &record.token,
                "session.shutdown",
                json!({}),
                Duration::from_secs(3),
            );
        }
        let mut exited = !running || wait_until(deadline, || !self.record_running(&record));
        if !exited && kill && self.record_running(&record) {
            exited = terminate_process(record.pid, Duration::from_secs(3));
        }
        if exited {
            self.cleanup_files(&record, false);
            self.remove_dead_shm_dirs(session_id);
            // The daemon stops its workers as it exits; this covers one that could not.
            self.stop_owned_by_with(session_id, deadline, kill);
            wait_until(deadline, || {
                !workers.iter().any(|worker| self.record_running(worker))
            });
            if kill {
                for worker in &workers {
                    if self.record_running(worker) {
                        terminate_process(worker.pid, Duration::from_secs(3));
                    }
                }
            }
        }
        let workers_left = workers
            .iter()
            .filter(|worker| self.record_running(worker))
            .count();
        Ok(StopOutcome {
            was_running: running || healthy,
            stopped: (running || healthy) && exited && workers_left == 0,
            pid: running.then_some(record.pid),
            workers_stopped: workers.len() - workers_left,
            workers_running: workers_left,
            elapsed: started.elapsed(),
        })
    }

    /// The record's pid still runs and is the daemon the record names: its argv names
    /// the record's socket, or (once an exiting process has dropped its argv) it started
    /// when the record was written, so a reused pid is never mistaken for it.
    fn record_running(&self, record: &SessionRecord) -> bool {
        if !process_running(record.pid) {
            return false;
        }
        if process_is_our_daemon(record.pid, &record.socket_path) {
            return true;
        }
        // Only fall back to start time when the process has already dropped its argv on
        // exit; a live process whose non-empty cmdline does not name our socket is a reused
        // PID and must never be signalled.
        if process_has_cmdline(record.pid) {
            return false;
        }
        let slack = self.boot_timeout.as_secs_f64() + 30.0;
        process_started_unix(record.pid).is_some_and(|started| {
            started <= record.started_at + 30.0 && started >= record.started_at - slack
        })
    }

    fn owned_records(&self, owner: &str) -> Vec<SessionRecord> {
        self.list_records()
            .into_iter()
            .filter(|record| record.owner.as_deref() == Some(owner) && record.session_id != owner)
            .collect()
    }

    fn stop_owned_by_with(&self, owner: &str, deadline: Instant, kill: bool) -> (usize, usize) {
        let mut stopped = 0;
        let mut running = 0;
        for record in self.owned_records(owner) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if let Ok(outcome) = self.stop_with(&record.session_id, rem, kill) {
                if outcome.stopped {
                    stopped += 1;
                } else if outcome.was_running {
                    running += 1;
                }
            }
        }
        (stopped, running)
    }

    /// Stop every pool worker whose record names `owner`, and only those. The owner's
    /// daemon stops its workers itself when it shuts down; this also covers an owner that
    /// was killed or did not finish in time. Returns how many workers were running.
    pub fn stop_owned_by(&self, owner: &str) -> usize {
        self.stop_owned_by_with(owner, Instant::now() + STOP_GRACE, true)
            .0
    }

    pub fn restart(&self, session_id: &str) -> Result<SessionStatus> {
        self.stop(session_id)?;
        self.start(session_id)
    }

    /// Read session records from disk without probing or pinging any socket.
    pub fn list_records(&self) -> Vec<SessionRecord> {
        let Ok(entries) = std::fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if validate_session_id(stem).is_err() {
                continue;
            }
            if let Some(rec) = self.read_record(stem) {
                records.push(rec);
            }
        }
        records.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        records
    }

    pub fn list_sessions(&self) -> Vec<SessionStatus> {
        let Ok(entries) = std::fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut sessions = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if validate_session_id(stem).is_err() {
                continue;
            }
            if let Ok(status) = self.status_with_timeout(stem, Duration::from_millis(500)) {
                if status.stale {
                    // A dead daemon's record is reported once and then pruned, so a
                    // machine that crashed sessions does not hand them to every later
                    // listing. Its /dev/shm snapshots stay for the next start to adopt.
                    self.prune_stale_record(stem, status.pid);
                }
                sessions.push(status);
            }
        }
        sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        sessions
    }

    /// Remove a dead session's record and socket, unless a daemon was started for the same
    /// session meanwhile: the lock makes a concurrent start wait, and the pid check catches
    /// a record rewritten between the listing's read and the lock. A live daemon's record is
    /// never touched.
    fn prune_stale_record(&self, session_id: &str, pid: Option<u32>) {
        let Ok(_lock) = self.lock(session_id) else {
            return;
        };
        let Some(record) = self.read_record(session_id) else {
            return;
        };
        if Some(record.pid) != pid || pid_alive(record.pid) {
            return;
        }
        if record.socket_path.exists()
            && self.socket_dir_allowed(&record.socket_path)
            && !socket_has_listener(&record.socket_path)
        {
            let _ = std::fs::remove_file(&record.socket_path);
        }
        self.remove_record(session_id);
    }

    // -- calls / recovery -------------------------------------------------

    /// Run one command, auto-starting the session and recovering once from a
    /// crashed daemon. On recovery the last tracked snapshot is restored first.
    pub fn call(&self, session_id: &str, cmd: &str, params: Value) -> Result<Value> {
        self.call_with_mode(session_id, cmd, params, true)
    }

    pub fn call_simple(&self, session_id: &str, cmd: &str) -> Result<Value> {
        self.call(session_id, cmd, json!({}))
    }

    pub fn call_with_recovery(&self, session_id: &str, cmd: &str, params: Value) -> Result<Value> {
        self.call_with_mode(session_id, cmd, params, true)
    }

    fn call_with_mode(
        &self,
        session_id: &str,
        cmd: &str,
        params: Value,
        recover: bool,
    ) -> Result<Value> {
        validate_session_id(session_id)?;
        let (client, recovery) = self.ensure_running_ex(session_id)?;
        match client.call(cmd, params.clone()) {
            Ok(result) => {
                self.track_snapshot(session_id, cmd, &params, &result);
                Ok(attach_recovery(result, recovery))
            }
            Err(e) if recover && e.is_connection_error() => {
                self.recover_call(session_id, cmd, &params, e)
            }
            Err(e) => Err(e),
        }
    }

    fn restore_snapshot(
        &self,
        client: &SessionClient,
        session_id: &str,
    ) -> (Option<String>, Option<String>) {
        let snapshot = self
            .last_snapshot_path(session_id)
            .filter(|path| path.is_file());
        let Some(snapshot) = snapshot else {
            return (None, None);
        };
        let path = snapshot.to_string_lossy().to_string();
        match client.call("session.open", json!({ "path": path })) {
            Ok(_) => (Some(path), None),
            Err(e) => (None, Some(e.to_string())),
        }
    }

    fn recover_call(
        &self,
        session_id: &str,
        cmd: &str,
        params: &Value,
        original_error: SupervisorError,
    ) -> Result<Value> {
        let started_at = Instant::now();
        let original = original_error.to_string();
        if let Some(record) = self.read_record(session_id) {
            let alive = pid_alive(record.pid);
            if alive && process_is_our_daemon(record.pid, &record.socket_path) {
                terminate_pid(record.pid, Duration::from_secs(3));
            }
            self.adopt_crash_snapshot(session_id, Some(record.pid));
            self.cleanup_files(&record, true);
        }

        let status = self.start(session_id)?;
        let client = self.ensure_running(session_id)?;
        let (restored, restore_error) = self.restore_snapshot(&client, session_id);
        let result = match client.call(cmd, params.clone()) {
            Ok(result) => result,
            Err(e) if e.is_connection_error() => {
                return Err(SupervisorError::RecoveryFailed {
                    command: cmd.to_string(),
                    original,
                });
            }
            Err(e) => return Err(e),
        };
        self.track_snapshot(session_id, cmd, params, &result);
        let recovery = json!({
            "session_id": session_id,
            "old_pid": null,
            "new_pid": status.pid,
            "cause": "crash",
            "recovery_ms": round_ms(started_at.elapsed().as_secs_f64() * 1000.0),
            "original_error": original,
            "restored_snapshot": restored,
            "restore_error": restore_error,
        });
        Ok(attach_recovery(result, Some(recovery)))
    }

    /// One-shot request helper kept from the skeleton (used by ba CLI).
    pub fn send_request(
        socket_path: &Path,
        req: &Request,
        timeout: Duration,
    ) -> std::result::Result<Response, String> {
        exchange(socket_path, req, timeout).map_err(|e| e.to_string())
    }
}

/// Remove a daemon's own registry entry when it exits cleanly (session.shutdown, idle
/// timeout, owner gone), so no stale record is left for the next `ba daemon status` /
/// `list`. Only the record that names `pid` is removed: a record a restarted daemon wrote
/// for the same session, or one belonging to another process, stays untouched.
pub fn remove_own_record(runtime_root: &Path, session_id: &str, pid: u32) {
    if validate_session_id(session_id).is_err() {
        return;
    }
    let path = runtime_root
        .join("sessions")
        .join(format!("{session_id}.json"));
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(record) = serde_json::from_str::<SessionRecord>(&raw) else {
        return;
    };
    if record.session_id == session_id && record.pid == pid {
        let _ = std::fs::remove_file(path);
    }
}

fn attach_recovery(result: Value, recovery: Option<Value>) -> Value {
    let Some(recovery) = recovery else {
        return result;
    };
    let mut map = match result {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("result".to_string(), other);
            map
        }
    };
    map.insert("_recovered".to_string(), Value::Bool(true));
    map.insert("_recovery".to_string(), recovery);
    Value::Object(map)
}

fn exchange(socket_path: &Path, req: &Request, timeout: Duration) -> std::io::Result<Response> {
    let mut stream = transport::connect(socket_path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write_frame(&mut stream, req)?;
    match read_frame::<_, Response>(&mut stream)? {
        Some(response) => Ok(response),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "daemon closed socket before responding",
        )),
    }
}

fn exchange_value(
    socket_path: &Path,
    token: &str,
    cmd: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let request = Request {
        id: Some("supervisor".to_string()),
        cmd: cmd.to_string(),
        params,
        token: Some(token.to_string()),
        gpu_admitted: ba_protocol::env_gpu_admitted(),
    };
    let response = exchange(socket_path, &request, timeout)
        .map_err(|e| SupervisorError::io(format!("call {cmd} on {}", socket_path.display()), e))?;
    if response.ok {
        return Ok(response.result.unwrap_or_else(|| Value::Object(Map::new())));
    }
    Err(SupervisorError::Remote(response.error.unwrap_or_else(
        || {
            CommandError::new(
                ErrorCode::InternalError,
                "daemon returned an error without a body",
            )
            .with_hint("Check the ba-daemon log for the underlying Blender error.")
            .to_body()
        },
    )))
}

/// The /dev/shm directory a daemon with this pid keeps the session's snapshots in.
fn session_shm_dir(session_id: &str, pid: u32) -> PathBuf {
    shm_base_dir().join(format!("{session_id}-{pid}"))
}

/// Every `<session>-<pid>` snapshot dir of this session whose daemon is gone.
fn dead_shm_dirs(session_id: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(shm_base_dir()) else {
        return Vec::new();
    };
    let prefix = format!("{session_id}-");
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let pid = name.to_str()?.strip_prefix(&prefix)?;
            if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let pid = pid.parse::<u32>().ok()?;
            let path = entry.path();
            (path.is_dir() && !pid_alive(pid)).then_some(path)
        })
        .collect()
}

/// The newest snapshot a crashed daemon of this session left in /dev/shm, with its mtime:
/// in the dir of `pid` when that is known, and in every dead daemon dir of the session
/// (the dir of a pruned record included).
fn newest_crash_snapshot(session_id: &str, pid: Option<u32>) -> Option<(PathBuf, SystemTime)> {
    let mut dirs = dead_shm_dirs(session_id);
    if let Some(pid) = pid {
        let dir = session_shm_dir(session_id, pid);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.into_iter()
        .filter_map(|dir| newest_blend(&dir))
        .max_by_key(|(_, modified)| *modified)
}

/// The most recently written .blend in dir and its mtime.
fn newest_blend(dir: &Path) -> Option<(PathBuf, SystemTime)> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "blend"))
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|meta| meta.is_file())?;
            Some((entry.path(), meta.modified().ok()?))
        })
        .max_by_key(|(_, modified)| *modified)
}

fn socket_has_listener(socket_path: &Path) -> bool {
    match transport::connect(socket_path) {
        Ok(stream) => {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
            true
        }
        Err(_) => false,
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom")
        && file.read_exact(&mut bytes).is_ok()
    {
        return hex(&bytes);
    }
    let mut seed = now_unix().to_bits()
        ^ u64::from(std::process::id())
        ^ UNIQUE
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for chunk in bytes.chunks_mut(8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let raw = seed.to_le_bytes();
        chunk.copy_from_slice(&raw[..chunk.len()]);
    }
    hex(&bytes)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Poll `done` every 10 ms until it holds or `deadline` passes; returns its last value.
fn wait_until(deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round_ms(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}
