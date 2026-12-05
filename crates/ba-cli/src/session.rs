//! Named-session registry and daemon lifecycle for the CLI.
//!
//! The CLI owns the client half of supervision: it reads/writes the per-session
//! 0600 JSON record, shortens AF_UNIX socket paths, spawns a detached
//! "ba-daemon" on demand, waits for it to answer session.ping, and stops it
//! gracefully before falling back to SIGTERM/SIGKILL.
//!
//! Layout (matches ba-supervisor):
//!   <runtime>/sessions/<name>.json   0600 record
//!   <runtime>/sockets/<name>.sock    0600 socket (shortened under /tmp when long)
//!   <runtime>/logs/<name>.log        daemon stderr
//!
//! Sanitized because no libc is linked: process-group detach uses
//! CommandExt::process_group and signals shell out to /bin/kill.

use crate::args::Globals;
use crate::client;
use crate::error::CliError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_SESSION_ID: usize = 64;
const MAX_SOCKET_BYTES: usize = 100;

pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn resolve(explicit: Option<&Path>) -> Self {
        let root = explicit
            .map(|path| path.to_path_buf())
            .or_else(|| {
                std::env::var_os("BLENDER_AGENT_RUNTIME_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| {
                std::env::var_os("XDG_RUNTIME_DIR")
                    .filter(|value| !value.is_empty())
                    .map(|dir| PathBuf::from(dir).join("blender-agent"))
            })
            .unwrap_or_else(|| PathBuf::from(format!("/tmp/blender-agent-{}", current_uid())));
        Self { root }
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    pub fn sockets_dir(&self) -> PathBuf {
        self.root.join("sockets")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn locks_dir(&self) -> PathBuf {
        self.root.join("locks")
    }

    pub fn record_path(&self, session: &str) -> PathBuf {
        self.sessions_dir().join(format!("{session}.json"))
    }

    pub fn log_file(&self, session: &str) -> PathBuf {
        self.logs_dir().join(format!("{session}.log"))
    }

    /// AF_UNIX paths are capped near 108 bytes; fall back to a short /tmp alias.
    pub fn socket_path(&self, session: &str) -> PathBuf {
        let direct = self.sockets_dir().join(format!("{session}.sock"));
        if direct.as_os_str().as_bytes().len() <= MAX_SOCKET_BYTES {
            return direct;
        }
        let hash = fnv1a(format!("{}:{}", self.root.display(), session).as_bytes());
        PathBuf::from(format!(
            "/tmp/ba-{}-{hash:016x}.sock",
            sanitize(session, 24)
        ))
    }

    pub fn ensure_dirs(&self) -> Result<(), CliError> {
        let root_existed = self.root.exists();
        for dir in [
            self.root.clone(),
            self.sessions_dir(),
            self.sockets_dir(),
            self.logs_dir(),
            self.locks_dir(),
        ] {
            fs::create_dir_all(&dir).map_err(|error| {
                CliError::internal(format!(
                    "cannot create runtime dir {}: {error}",
                    dir.display()
                ))
            })?;
            // Never chmod a pre-existing user directory such as /tmp.
            if dir != self.root || !root_existed {
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub pid: u32,
    pub socket_path: PathBuf,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub blender_bin: String,
    #[serde(default)]
    pub started_at: f64,
    #[serde(default)]
    pub log_file: PathBuf,
}

impl SessionRecord {
    pub fn read(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn write(&self, path: &Path) -> Result<(), CliError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                CliError::internal(format!("cannot create {}: {error}", parent.display()))
            })?;
        }
        let data = serde_json::to_vec(self).map_err(|error| {
            CliError::internal(format!("cannot encode session record: {error}"))
        })?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|error| {
                    CliError::internal(format!("cannot write {}: {error}", tmp.display()))
                })?;
            file.write_all(&data).map_err(|error| {
                CliError::internal(format!("cannot write {}: {error}", tmp.display()))
            })?;
            let _ = file.sync_all();
        }
        fs::rename(&tmp, path).map_err(|error| {
            CliError::internal(format!("cannot publish {}: {error}", path.display()))
        })?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub session_id: String,
    pub socket_path: PathBuf,
    pub token: Option<String>,
    pub pid: Option<u32>,
}

pub fn validate_session_id(name: &str) -> Result<(), CliError> {
    if name.is_empty() {
        return Err(CliError::validation("session name must not be empty"));
    }
    if name.len() > MAX_SESSION_ID {
        return Err(CliError::validation(format!(
            "session name must be at most {MAX_SESSION_ID} bytes"
        )));
    }
    if name.starts_with('.') || name.contains("..") {
        return Err(CliError::validation(format!(
            "invalid session name '{name}': must not contain '..' or start with '.'"
        )));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
    {
        return Err(CliError::validation(format!(
            "invalid session name '{name}': use letters, digits, '-', '_' or '.'"
        )));
    }
    Ok(())
}

pub fn read_record(paths: &Paths, session: &str) -> Option<SessionRecord> {
    let record = SessionRecord::read(&paths.record_path(session))?;
    if record.session_id != session {
        return None;
    }
    Some(record)
}

fn cleanup_stale(paths: &Paths, session: &str, record: &SessionRecord) {
    let _ = fs::remove_file(&record.socket_path);
    let _ = fs::remove_file(paths.socket_path(session));
    let _ = fs::remove_file(paths.record_path(session));
}

/// Connect to (starting if needed) the named session.
pub fn ensure_session(paths: &Paths, name: &str, allow_start: bool) -> Result<Session, CliError> {
    validate_session_id(name)?;
    paths.ensure_dirs()?;
    if let Some(session) = try_existing(paths, name) {
        return Ok(session);
    }
    if !allow_start {
        return Err(
            CliError::connection(format!("no running daemon for session '{name}'"))
                .with_hint("Start it with \"ba daemon start\" (or drop --no-start)."),
        );
    }
    let _lock = StartLock::acquire(paths, name, Duration::from_secs(30))?;
    if let Some(session) = try_existing(paths, name) {
        return Ok(session);
    }
    let record = spawn_daemon(paths, name)?;
    Ok(Session {
        session_id: name.to_string(),
        socket_path: record.socket_path,
        token: Some(record.token),
        pid: Some(record.pid),
    })
}

fn try_existing(paths: &Paths, name: &str) -> Option<Session> {
    let record = read_record(paths, name)?;
    if !pid_alive(record.pid) {
        cleanup_stale(paths, name, &record);
        return None;
    }
    if !client::probe(&record.socket_path)
        && !wait_for_socket(&record.socket_path, Duration::from_millis(1500))
    {
        if looks_like_our_daemon(record.pid) {
            let _ = terminate(&record, Duration::from_millis(2000));
        }
        cleanup_stale(paths, name, &record);
        return None;
    }
    Some(Session {
        session_id: record.session_id,
        socket_path: record.socket_path,
        token: Some(record.token),
        pid: Some(record.pid),
    })
}

fn spawn_daemon(paths: &Paths, session: &str) -> Result<SessionRecord, CliError> {
    let binary = daemon_binary()?;
    let socket = paths.socket_path(session);
    if socket.exists() {
        let _ = fs::remove_file(&socket);
    }
    let token = generate_token();
    let log_file = paths.log_file(session);
    let stderr = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_file)
        .map_err(|error| {
            CliError::internal(format!(
                "cannot open daemon log {}: {error}",
                log_file.display()
            ))
        })?;

    let mut command = Command::new(&binary);
    command
        .arg("--socket")
        .arg(&socket)
        .arg("--session")
        .arg(session)
        .env("BLENDER_AGENT_TOKEN", &token)
        .env("BLENDER_AGENT_RUNTIME_DIR", &paths.root)
        .env("BLENDER_AGENT_SESSION", session)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    // GPU is opt-in only: tests and normal CLI use stay on the no-GPU path.
    if env_flag("BA_INIT_GPU") {
        command.arg("--init-gpu");
    }
    command.process_group(0);

    let child = command.spawn().map_err(|error| {
        CliError::connection(format!(
            "failed to start daemon '{}': {error}",
            binary.display()
        ))
        .with_hint(
            "Build it with \"cargo build -p ba-daemon\" or point BA_DAEMON_BIN at the binary.",
        )
    })?;
    let pid = child.id();
    drop(child);

    let record = SessionRecord {
        session_id: session.to_string(),
        pid,
        socket_path: socket.clone(),
        token,
        blender_bin: binary.display().to_string(),
        started_at: now_unix(),
        log_file,
    };
    match wait_ready(session, &record) {
        Ok(()) => {}
        Err(error) => {
            let _ = terminate(&record, Duration::from_millis(500));
            cleanup_stale(paths, session, &record);
            return Err(error);
        }
    }

    if let Some(existing) = read_record(paths, session)
        && existing.pid == record.pid
    {
        return Ok(existing);
    }
    record.write(&paths.record_path(session))?;
    Ok(record)
}

fn wait_ready(session: &str, record: &SessionRecord) -> Result<(), CliError> {
    let budget = boot_timeout();
    let deadline = Instant::now() + budget;
    let mut delay = Duration::from_millis(5);
    loop {
        if !pid_alive(record.pid) {
            let tail = tail_of(&record.log_file, 4096);
            return Err(CliError::connection(format!(
                "daemon for session '{session}' exited during startup"
            ))
            .with_hint("Check the daemon log; build it with \"cargo build -p ba-daemon\".")
            .with_details(json!({
                "log_file": record.log_file.display().to_string(),
                "log_tail": tail,
            })));
        }
        if client::probe(&record.socket_path)
            && client::ping_once(
                &record.socket_path,
                Some(&record.token),
                Duration::from_millis(1500),
            )
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let tail = tail_of(&record.log_file, 4096);
            return Err(CliError::timeout(format!(
                "daemon for session '{session}' did not become ready within {} ms",
                budget.as_millis()
            ))
            .with_hint("Raise BA_DAEMON_BOOT_TIMEOUT_MS or check the daemon log.")
            .with_details(json!({
                "log_file": record.log_file.display().to_string(),
                "log_tail": tail,
            })));
        }
        std::thread::sleep(delay);
        if delay < Duration::from_millis(50) {
            delay *= 2;
        }
    }
}

pub fn stop_session(paths: &Paths, name: &str) -> Result<Value, CliError> {
    validate_session_id(name)?;
    let Some(record) = read_record(paths, name) else {
        return Ok(json!({ "stopped": false, "session_id": name, "pid": null }));
    };
    let mut stopped = false;
    if pid_alive(record.pid) {
        stopped = terminate(&record, Duration::from_millis(5000));
    }
    let _ = fs::remove_file(&record.socket_path);
    let _ = fs::remove_file(paths.socket_path(name));
    let _ = fs::remove_file(paths.record_path(name));
    Ok(json!({ "stopped": stopped, "session_id": name, "pid": record.pid }))
}

pub fn session_status(paths: &Paths, name: &str) -> Result<Value, CliError> {
    validate_session_id(name)?;
    let socket = paths.socket_path(name);
    let log_file = paths.log_file(name);
    match read_record(paths, name) {
        None => Ok(json!({
            "session_id": name,
            "running": false,
            "healthy": false,
            "pid": null,
            "socket_path": socket.display().to_string(),
            "socket_exists": socket.exists(),
            "status": "not_found",
            "started_at": null,
            "uptime_s": null,
            "log_file": log_file.display().to_string(),
            "blender_bin": null,
        })),
        Some(record) => Ok(status_of(&record)),
    }
}

fn status_of(record: &SessionRecord) -> Value {
    let alive = pid_alive(record.pid);
    let healthy = alive
        && client::ping_once(
            &record.socket_path,
            Some(&record.token),
            Duration::from_millis(2000),
        );
    let status = if !alive {
        "stale"
    } else if healthy {
        "running"
    } else {
        "unhealthy"
    };
    json!({
        "session_id": record.session_id,
        "running": alive,
        "healthy": healthy,
        "pid": record.pid,
        "socket_path": record.socket_path.display().to_string(),
        "socket_exists": record.socket_path.exists(),
        "status": status,
        "started_at": record.started_at,
        "uptime_s": (now_unix() - record.started_at).max(0.0),
        "log_file": record.log_file.display().to_string(),
        "blender_bin": record.blender_bin,
    })
}

pub fn list_sessions(paths: &Paths) -> Value {
    let mut sessions: Vec<Value> = Vec::new();
    if let Ok(entries) = fs::read_dir(paths.sessions_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            if let Some(record) = SessionRecord::read(&path) {
                sessions.push(status_of(&record));
            }
        }
    }
    sessions.sort_by(|left, right| {
        left.get("session_id")
            .and_then(|value| value.as_str())
            .cmp(&right.get("session_id").and_then(|value| value.as_str()))
    });
    json!({ "count": sessions.len(), "sessions": sessions })
}

pub fn token_for_socket(paths: &Paths, socket: &Path) -> Option<String> {
    if let Some(token) = scan_tokens(&paths.sessions_dir(), socket) {
        return Some(token);
    }
    // Derive the runtime root from <root>/sockets/<name>.sock so an explicit
    // --socket still finds its 0600 session record when --runtime-dir is omitted.
    if socket.parent().and_then(|dir| dir.file_name()) == Some(std::ffi::OsStr::new("sockets"))
        && let Some(root) = socket.parent().and_then(|dir| dir.parent())
    {
        return scan_tokens(&root.join("sessions"), socket);
    }
    None
}

fn scan_tokens(sessions_dir: &Path, socket: &Path) -> Option<String> {
    let entries = fs::read_dir(sessions_dir).ok()?;
    for entry in entries.flatten() {
        let Some(record) = SessionRecord::read(&entry.path()) else {
            continue;
        };
        if record.socket_path == socket && !record.token.is_empty() {
            return Some(record.token);
        }
    }
    None
}

/// Resolve where the next request should go, honouring --socket/--token.
pub fn resolve_for_call(globals: &Globals) -> Result<Session, CliError> {
    let paths = Paths::resolve(globals.runtime_dir.as_deref());
    if let Some(socket) = &globals.socket {
        let token = globals
            .token
            .clone()
            .or_else(|| globals.token_from_env())
            .or_else(|| token_for_socket(&paths, socket));
        return Ok(Session {
            session_id: globals.session_name(),
            socket_path: socket.clone(),
            token,
            pid: None,
        });
    }
    ensure_session(&paths, &globals.session_name(), !globals.no_start)
}

fn terminate(record: &SessionRecord, grace: Duration) -> bool {
    if client::probe(&record.socket_path) {
        let _ = client::call_once(
            &record.socket_path,
            Some(&record.token),
            "session.shutdown",
            json!({}),
            Duration::from_millis(2000),
        );
    }
    if wait_dead(record.pid, grace) {
        return true;
    }
    if signal(record.pid, "TERM") && wait_dead(record.pid, Duration::from_millis(2000)) {
        return true;
    }
    let _ = signal(record.pid, "KILL");
    wait_dead(record.pid, Duration::from_millis(2000));
    true
}

pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .map(|(_, rest)| !rest.trim_start().starts_with('Z'))
            .unwrap_or(true),
        Err(_) => Path::new(&format!("/proc/{pid}")).exists(),
    }
}

fn wait_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !pid_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_socket(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if client::probe(path) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn signal(pid: u32, name: &str) -> bool {
    let kill = if Path::new("/bin/kill").exists() {
        PathBuf::from("/bin/kill")
    } else if Path::new("/usr/bin/kill").exists() {
        PathBuf::from("/usr/bin/kill")
    } else {
        PathBuf::from("kill")
    };
    Command::new(kill)
        .arg("-s")
        .arg(name)
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn looks_like_our_daemon(pid: u32) -> bool {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .replace('\0', " ")
                .contains("ba-daemon")
        })
        .unwrap_or(false)
}

fn daemon_binary() -> Result<PathBuf, CliError> {
    if let Some(explicit) = std::env::var_os("BA_DAEMON_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
        return Err(CliError::connection(format!(
            "BA_DAEMON_BIN points at '{}', which is not a file",
            path.display()
        )));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("ba-daemon");
        if sibling.is_file() {
            return Ok(sibling);
        }
        for ancestor in dir.ancestors().take(4) {
            for profile in ["debug", "release"] {
                let candidate = ancestor.join("target").join(profile).join("ba-daemon");
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("ba-daemon");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(CliError::connection("cannot find the ba-daemon binary")
        .with_hint("Build it with \"cargo build -p ba-daemon\" or set BA_DAEMON_BIN to its path."))
}

fn generate_token() -> String {
    let mut bytes = [0u8; 24];
    let mut filled = false;
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        filled = file.read_exact(&mut bytes).is_ok();
    }
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let seed = format!("{nanos}:{}:{}", std::process::id(), now_unix());
        let hash = fnv1a(seed.as_bytes());
        bytes[..8].copy_from_slice(&hash.to_be_bytes());
        for (index, byte) in bytes.iter_mut().enumerate().skip(8) {
            *byte = (hash.rotate_left(index as u32) & 0xff) as u8;
        }
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn boot_timeout() -> Duration {
    std::env::var("BA_DAEMON_BOOT_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(60))
}

fn tail_of(path: &Path, max_bytes: u64) -> String {
    let Ok(metadata) = fs::metadata(path) else {
        return String::new();
    };
    let length = metadata.len();
    let sink = fs::File::open(path);
    let Ok(mut file) = sink else {
        return String::new();
    };
    use std::io::{Read, Seek, SeekFrom};
    let start = length.saturating_sub(max_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buffer = Vec::new();
    let _ = file.read_to_end(&mut buffer);
    String::from_utf8_lossy(&buffer).to_string()
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn current_uid() -> String {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("Uid:"))
                .and_then(|line| {
                    line.split_whitespace()
                        .nth(1)
                        .map(|value| value.to_string())
                })
        })
        .unwrap_or_else(|| "0".to_string())
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn sanitize(name: &str, max: usize) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .take(max)
        .collect()
}

/// O_EXCL lock file so two concurrent CLI invocations cannot spawn two daemons.
struct StartLock {
    path: PathBuf,
}

impl StartLock {
    fn acquire(paths: &Paths, session: &str, timeout: Duration) -> Result<Self, CliError> {
        paths.ensure_dirs()?;
        let path = paths.locks_dir().join(format!("{session}.start.lock"));
        let deadline = Instant::now() + timeout;
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let owner = fs::read_to_string(&path)
                        .ok()
                        .and_then(|text| text.trim().parse::<u32>().ok());
                    let age = fs::metadata(&path)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|modified| modified.elapsed().ok());
                    let stale = match owner {
                        Some(pid) => !pid_alive(pid),
                        None => age.map(|age| age > Duration::from_secs(5)).unwrap_or(false),
                    } || age
                        .map(|age| age > Duration::from_secs(120))
                        .unwrap_or(false);
                    if stale {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return Err(CliError::timeout(format!(
                            "timed out waiting for another CLI to start session '{session}'"
                        ))
                        .with_hint("Another process may be booting Blender; retry in a moment."));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => {
                    return Err(CliError::internal(format!(
                        "cannot create start lock {}: {error}",
                        path.display()
                    )));
                }
            }
        }
    }
}

impl Drop for StartLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_session_ids() {
        for bad in ["", "../escape", "bad/id", "with space", "..", ".hidden"] {
            assert!(
                validate_session_id(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
        for good in ["default", "hero-01", "a.b", "ABC_xyz"] {
            assert!(
                validate_session_id(good).is_ok(),
                "expected '{good}' to be accepted"
            );
        }
        let long = "x".repeat(65);
        assert!(validate_session_id(&long).is_err());
    }

    #[test]
    fn long_runtime_dir_uses_short_tmp_socket() {
        let deep = PathBuf::from(format!("/tmp/{}/{}", "x".repeat(60), "y".repeat(60)));
        let paths = Paths { root: deep };
        let socket = paths.socket_path("a-session-name");
        let text = socket.as_os_str().as_bytes();
        assert!(
            text.len() <= MAX_SOCKET_BYTES,
            "socket path too long: {}",
            socket.display()
        );
        assert!(socket.display().to_string().starts_with("/tmp/"));
    }

    #[test]
    fn short_runtime_dir_keeps_session_socket() {
        let paths = Paths {
            root: PathBuf::from("/tmp/ba-rs16-unit"),
        };
        let socket = paths.socket_path("hero");
        assert_eq!(socket, PathBuf::from("/tmp/ba-rs16-unit/sockets/hero.sock"));
    }

    #[test]
    fn record_roundtrips_with_0600() {
        let root = PathBuf::from(format!("/tmp/ba-rs16-record-{}", std::process::id()));
        let paths = Paths { root: root.clone() };
        paths.ensure_dirs().expect("dirs");
        let record = SessionRecord {
            session_id: "unit".into(),
            pid: 1234,
            socket_path: paths.socket_path("unit"),
            token: "t0ken".into(),
            blender_bin: "/bin/true".into(),
            started_at: 1.5,
            log_file: paths.log_file("unit"),
        };
        let path = paths.record_path("unit");
        record.write(&path).expect("write");
        let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let loaded = read_record(&paths, "unit").expect("read");
        assert_eq!(loaded.pid, 1234);
        assert_eq!(loaded.token, "t0ken");
        let _ = fs::remove_dir_all(root);
    }
}
