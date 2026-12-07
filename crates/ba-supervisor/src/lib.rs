//! Session supervision, persistent registry, file locks, warm worker pool and
//! shared shader cache for blender-agent (owned by RS-14).
//!
//! Typical CLI flow:
//!
//!   let manager = SessionManager::new(None, BaConfig::load(...));
//!   let pong = manager.call("default", "session.ping", json!({}))?;
//!   let status = manager.status("default")?;
//!   manager.stop("default")?;
//!
//! Crash recovery is automatic in call(): a broken socket respawns the daemon,
//! restores the last snapshot passed to remember_snapshot (or discovered from
//! snapshot.save results), and retries once with _recovered/_recovery metadata.
//!
//! WorkerPool keeps N named sessions warm for parallel chunk rendering and can
//! prewarm Vulkan/Cycles shader caches by rendering a tiny frame per worker.
//! All daemons are spawned with one shared XDG_CACHE_HOME, which is the single
//! biggest render win: the cold 44.5 s 1080p shader compile becomes 1.55 s.

pub mod cache;
pub mod error;
pub mod gpu_slot;
pub mod paths;
pub mod pool;
pub mod process;
pub mod session;
pub mod vram;

/// Re-exported so integration tests and embedders can speak the wire protocol
/// without adding ba-protocol as a direct dependency.
pub use ba_protocol;
/// Re-exported for the same reason (test helpers build JSON statuses).
pub use serde_json;

pub use cache::{CacheBucket, CacheStats, ShaderCache};
pub use error::{Result, SupervisorError};
pub use paths::{
    MAX_SOCKET_PATH_BYTES, SESSION_ID_MAX_LEN, default_gpu_slot_prefix, resolve_runtime_root,
    socket_path_for, validate_session_id,
};
pub use pool::{
    PoolConfig, PoolJob, PoolJobResult, PoolStatus, PoolWorkerStatus, PrewarmReport,
    PrewarmRequest, PrewarmWorkerResult, WorkerPool,
};
pub use process::{
    FileLock, await_shutdown_exit, pid_alive, process_has_cmdline, process_is_our_daemon,
    process_running, process_started_unix, terminate_pid, terminate_process, wait_pid_exit,
};
pub use session::{
    DEFAULT_SESSION, DaemonLauncher, SessionClient, SessionManager, SessionRecord, SessionState,
    SessionStatus, StopOutcome,
};
pub use vram::{GpuMemory, GpuMemoryBackend, MIN_WORKER_VRAM_MIB, VRAM_HEADROOM_MIB};
