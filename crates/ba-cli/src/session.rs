//! Thin CLI adapter over the single shared `ba_supervisor::SessionManager`.
//!
//! All session state files, locks, socket path shortening, detached `ba-daemon`
//! spawning, stale cleanup, and crash recovery live exclusively in `ba-supervisor`.

use crate::args::Globals;
use crate::error::CliError;
use ba_protocol::{BaConfig, ErrorCode};
use ba_supervisor::{SessionManager, SessionStatus, SupervisorError};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct Paths {
    pub root: Option<PathBuf>,
}

impl Paths {
    pub fn resolve(explicit: Option<&Path>) -> Self {
        Self {
            root: explicit.map(Path::to_path_buf),
        }
    }

    fn manager(&self) -> SessionManager {
        let mut cfg = BaConfig::default();
        let _ = cfg.apply_env_overrides();
        SessionManager::new(self.root.clone(), cfg)
    }
}

pub struct Session {
    pub session_id: String,
    pub socket_path: PathBuf,
    pub token: Option<String>,
    pub pid: Option<u32>,
}

fn map_sup_err(err: SupervisorError) -> CliError {
    let hint = err.hint();
    match err {
        SupervisorError::InvalidSessionId { session_id } => {
            CliError::parse(format!("invalid session id '{session_id}'")).with_hint(hint)
        }
        SupervisorError::Remote(body) => {
            let mut out = CliError::new("DAEMON_ERROR", 1, body.message);
            if let Some(h) = body.fix_hint {
                out = out.with_hint(h);
            }
            if let Some(d) = body.details {
                out = out.with_details(d);
            }
            out
        }
        other => CliError::connection(other.to_string()).with_hint(hint),
    }
}

fn status_json(st: &SessionStatus) -> Value {
    json!({
        "session_id": st.session_id,
        "running": st.running,
        "healthy": st.healthy,
        "stale": st.stale,
        "status": st.status.as_str(),
        "pid": st.pid,
        "pid_alive": st.pid_alive,
        "socket_path": st.socket_path.display().to_string(),
        "socket_exists": st.socket_exists,
        "log_file": st.log_file.display().to_string(),
        "started_at": st.started_at,
        "blender_version": st.blender_version,
        "uptime_s": st.uptime_s,
    })
}

pub fn ensure_session(paths: &Paths, name: &str, allow_start: bool) -> Result<Session, CliError> {
    let mgr = paths.manager();
    if allow_start {
        let client = mgr.ensure_running(name).map_err(map_sup_err)?;
        let rec = mgr.read_record(name);
        return Ok(Session {
            session_id: name.to_string(),
            socket_path: client.socket_path().to_path_buf(),
            token: Some(client.token().to_string()),
            pid: rec.map(|r| r.pid),
        });
    }
    let st = mgr.status(name).map_err(map_sup_err)?;
    if !st.running {
        return Err(CliError::connection(format!(
            "session '{name}' is not running (and --no-start was passed)"
        ))
        .with_hint(format!(
            "Start it first with: ba --session {name} daemon start"
        )));
    }
    let rec = mgr.read_record(name);
    Ok(Session {
        session_id: name.to_string(),
        socket_path: st.socket_path,
        token: rec.map(|r| r.token),
        pid: st.pid,
    })
}

pub fn stop_session(paths: &Paths, name: &str) -> Result<Value, CliError> {
    let mgr = paths.manager();
    let stopped = mgr.stop(name).map_err(map_sup_err)?;
    Ok(json!({
        "session_id": name,
        "stopped": stopped,
    }))
}

pub fn session_status(paths: &Paths, name: &str) -> Result<Value, CliError> {
    let mgr = paths.manager();
    let st = mgr.status(name).map_err(map_sup_err)?;
    Ok(status_json(&st))
}

pub fn list_sessions(paths: &Paths) -> Value {
    let mgr = paths.manager();
    let sessions: Vec<Value> = mgr.list_sessions().iter().map(status_json).collect();
    json!({
        "count": sessions.len(),
        "sessions": sessions,
    })
}

pub fn token_for_socket(paths: &Paths, socket: &Path) -> Option<String> {
    let mgr = paths.manager();
    let target = std::fs::canonicalize(socket).unwrap_or_else(|_| socket.to_path_buf());
    for st in mgr.list_sessions() {
        let cand = std::fs::canonicalize(&st.socket_path).unwrap_or(st.socket_path);
        if cand == target
            && let Some(rec) = mgr.read_record(&st.session_id)
        {
            return Some(rec.token);
        }
    }
    None
}

pub fn resolve_for_call(globals: &Globals) -> Result<Session, CliError> {
    let paths = Paths::resolve(globals.runtime_dir.as_deref());
    if let Some(socket) = &globals.socket {
        let token = globals
            .token
            .clone()
            .or_else(|| {
                std::env::var("BLENDER_AGENT_TOKEN")
                    .ok()
                    .filter(|v| !v.is_empty())
            })
            .or_else(|| token_for_socket(&paths, socket));
        return Ok(Session {
            session_id: globals.session_name(),
            socket_path: socket.clone(),
            token,
            pid: None,
        });
    }
    let name = globals.session_name();
    let mut sess = ensure_session(&paths, &name, !globals.no_start)?;
    if let Some(tok) = &globals.token {
        sess.token = Some(tok.clone());
    }
    let _ = ErrorCode::ValidationError;
    Ok(sess)
}
