//! Runtime directory resolution, session-id validation and short socket paths.

use crate::error::{Result, SupervisorError};
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Maximum session identifier length, matching the Python M1 contract.
pub const SESSION_ID_MAX_LEN: usize = 64;

/// Unix-domain socket paths are limited to ~108 bytes; stay well below it.
pub const MAX_SOCKET_PATH_BYTES: usize = 100;

/// Resolve the supervisor runtime root.
///
/// Precedence: explicit argument, BLENDER_AGENT_RUNTIME_DIR, XDG_RUNTIME_DIR,
/// then /tmp/blender-agent-<uid>. Like the M1 supervisor, an explicit base
/// directory gets a blender-agent component appended unless it already ends
/// in one, so callers may pass either an XDG-style base or the final root.
pub fn resolve_runtime_root(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return append_agent_component(absolutize(path.to_path_buf()));
    }
    if let Some(value) = std::env::var_os("BLENDER_AGENT_RUNTIME_DIR") {
        return append_agent_component(absolutize(PathBuf::from(value)));
    }
    if let Some(value) = std::env::var_os("XDG_RUNTIME_DIR") {
        return absolutize(PathBuf::from(value)).join("blender-agent");
    }
    PathBuf::from(format!("/tmp/blender-agent-{}", effective_uid()))
}

fn append_agent_component(base: PathBuf) -> PathBuf {
    if base.file_name() == Some(std::ffi::OsStr::new("blender-agent")) {
        base
    } else {
        base.join("blender-agent")
    }
}

fn absolutize(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// Effective user id, used for per-user runtime and socket directories.
pub fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}

/// Validate a session identifier before it becomes a filename.
pub fn validate_session_id(session_id: &str) -> Result<()> {
    let valid_len = !session_id.is_empty() && session_id.len() <= SESSION_ID_MAX_LEN;
    let mut chars = session_id.chars();
    let valid_first = chars
        .next()
        .map(|c| c.is_ascii_alphanumeric())
        .unwrap_or(false);
    let valid_rest = session_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid_len && valid_first && valid_rest {
        Ok(())
    } else {
        Err(SupervisorError::InvalidSessionId {
            session_id: session_id.to_string(),
        })
    }
}

/// Deterministic short socket directory used when the runtime root is too long.
pub fn short_socket_root() -> PathBuf {
    PathBuf::from(format!("/tmp/ba-{}", effective_uid()))
}

/// Default GPU slot lock prefix (`/tmp/ba-<uid>/gpu-slot`, files `gpu-slot-<n>.lock`): one
/// fixed per-user location, so every daemon of the user shares the slots whatever its runtime
/// dir or TMPDIR. Set config.gpu_slot_prefix to share slots across users or with a wrapper.
pub fn default_gpu_slot_prefix() -> PathBuf {
    short_socket_root().join("gpu-slot")
}

/// Compute the session socket path, falling back to a short deterministic path
/// when <root>/sockets/<id>.sock exceeds the Unix socket limit.
pub fn socket_path_for(root: &Path, session_id: &str) -> PathBuf {
    let candidate = root.join("sockets").join(format!("{session_id}.sock"));
    if candidate.as_os_str().as_bytes().len() <= MAX_SOCKET_PATH_BYTES {
        return candidate;
    }
    let mut key = Vec::new();
    key.extend_from_slice(root.as_os_str().as_bytes());
    key.push(0);
    key.extend_from_slice(session_id.as_bytes());
    short_socket_root().join(format!("{:016x}.sock", fnv1a64(&key)))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Create a directory owned by the current user with mode 0700.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists but is not a directory", path.display()),
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode != 0o700 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Read the final limit bytes of a log file, lossily decoded for error messages.
pub(crate) fn tail_file(path: &Path, limit: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(limit);
    String::from_utf8_lossy(&bytes[start..]).trim().to_string()
}

/// Build an OsString argument vector for tests and embedding callers.
pub fn os_args<I, S>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    args.into_iter().map(Into::into).collect()
}
