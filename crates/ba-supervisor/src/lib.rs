//! Session supervision, persistent registry, file locks, warm worker pool, and shared shader cache (owned by RS-14).

use ba_protocol::{BaConfig, Request, Response, read_frame, write_frame};
use serde::{Deserialize, Serialize};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub pid: u32,
    pub socket_path: PathBuf,
    pub token: String,
    pub started_at: f64,
    pub log_file: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_snapshot_path: Option<PathBuf>,
}

pub struct SessionManager {
    pub runtime_root: PathBuf,
    pub config: BaConfig,
}

impl SessionManager {
    pub fn new(runtime_dir: Option<PathBuf>, config: BaConfig) -> Self {
        let root = runtime_dir.unwrap_or_else(|| {
            if let Ok(d) = std::env::var("BLENDER_AGENT_RUNTIME_DIR") {
                return PathBuf::from(d);
            }
            if let Ok(d) = std::env::var("XDG_RUNTIME_DIR") {
                return PathBuf::from(d).join("blender-agent");
            }
            let uid = unsafe { libc::geteuid() };
            PathBuf::from(format!("/tmp/blender-agent-{}", uid))
        });
        let _ = std::fs::create_dir_all(root.join("sessions"));
        let _ = std::fs::create_dir_all(root.join("sockets"));
        let _ = std::fs::create_dir_all(root.join("logs"));
        let _ = std::fs::create_dir_all(root.join("locks"));
        Self { runtime_root: root, config }
    }

    pub fn send_request(socket_path: &Path, req: &Request, timeout: Duration) -> Result<Response, String> {
        let mut stream = UnixStream::connect(socket_path).map_err(|e| e.to_string())?;
        stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        stream.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
        write_frame(&mut stream, req).map_err(|e| e.to_string())?;
        read_frame(&mut stream)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "daemon closed socket before responding".to_string())
    }
}
