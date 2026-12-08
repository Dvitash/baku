//! Daemon transport for the MCP server.
//!
//! The MCP layer is deliberately thin: every tool call becomes one
//! length-prefixed JSON request on the session's Unix socket. Like the Python
//! M1 oracle, it attaches to an existing session when one is registered and can
//! lazily start one otherwise.

use ba_protocol::error::ErrorBody;
use ba_protocol::transport::{self, Stream};
use ba_protocol::{BaConfig, ErrorCode, Request, Response, read_frame, write_frame};
use ba_supervisor::SessionManager;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const CODE_CONNECTION_ERROR: &str = "CONNECTION_ERROR";
pub const CODE_TIMEOUT: &str = "TIMEOUT";
pub const CODE_DAEMON_ERROR: &str = "DAEMON_ERROR";
pub const CODE_PROTOCOL_ERROR: &str = "PROTOCOL_ERROR";

/// A command execution failure surfaced to the MCP client as a tool error.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientError {
    pub code: String,
    pub message: String,
    pub fix_hint: Option<String>,
    pub details: Option<Value>,
}

impl ClientError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            fix_hint: None,
            details: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.fix_hint = Some(hint.into());
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    fn connection(message: impl Into<String>) -> Self {
        Self::new(CODE_CONNECTION_ERROR, message)
            .with_hint("Start a session with 'ba daemon start' or pass BLENDER_AGENT_SOCKET.")
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for ClientError {}

/// Anything that can execute a blender-agent command. Tests inject fakes; the
/// process uses SessionClient.
pub trait RpcClient {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError>;

    /// Like [`RpcClient::call`], handing each ProgressEvent the daemon streams
    /// before the response (job.wait stream_progress) to `progress`.
    fn call_streaming(
        &mut self,
        cmd: &str,
        params: Value,
        progress: &mut dyn FnMut(Value),
    ) -> Result<Value, ClientError> {
        let _ = progress;
        self.call(cmd, params)
    }

    /// Release owned resources (for example an auto-started daemon).
    fn close(&mut self) {}

    /// Whether a call reaches a running daemon without connecting or starting one.
    fn is_open(&self) -> bool {
        true
    }

    /// The build the daemon that answered reported; `None` from a daemon older than the
    /// protocol's `build` field. Clients treat `None` and any other build as stale.
    fn daemon_build(&mut self) -> Option<String> {
        // A client that does not speak to a real daemon (tests, in-process fakes) is the
        // current build, so no notice is invented.
        Some(env!("BA_BUILD_COMMIT").to_string())
    }
}

/// A connection to one daemon socket using the ba-protocol framing.
pub struct BlenderClient {
    socket: PathBuf,
    stream: Stream,
    token: Option<String>,
    timeout: Duration,
    next_id: u64,
    /// Build of the daemon that answered the last call (`None` when it predates the field).
    build: Option<String>,
}

impl BlenderClient {
    pub fn connect(
        socket: impl Into<PathBuf>,
        token: Option<String>,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let socket = socket.into();
        let stream = transport::connect(&socket).map_err(|e| {
            ClientError::connection(format!(
                "cannot connect to daemon socket {}: {e}",
                socket.display()
            ))
        })?;
        Self::from_stream(socket, stream, token, timeout)
    }

    pub fn from_stream(
        socket: impl Into<PathBuf>,
        stream: Stream,
        token: Option<String>,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        stream.set_read_timeout(Some(timeout)).map_err(|e| {
            ClientError::new(
                CODE_CONNECTION_ERROR,
                format!("cannot set read timeout: {e}"),
            )
        })?;
        stream.set_write_timeout(Some(timeout)).map_err(|e| {
            ClientError::new(
                CODE_CONNECTION_ERROR,
                format!("cannot set write timeout: {e}"),
            )
        })?;
        Ok(Self {
            socket: socket.into(),
            stream,
            token,
            timeout,
            next_id: 0,
            build: None,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Build of the daemon that answered the last call.
    pub fn daemon_build(&self) -> Option<String> {
        self.build.clone()
    }

    pub fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        self.call_streaming(cmd, params, &mut |_| {})
    }

    /// Send one request; frames without "ok" before the response are
    /// ProgressEvents and go to `progress`.
    pub fn call_streaming(
        &mut self,
        cmd: &str,
        params: Value,
        progress: &mut dyn FnMut(Value),
    ) -> Result<Value, ClientError> {
        self.next_id += 1;
        let id = format!("mcp-{}", self.next_id);
        let request = Request {
            id: Some(id),
            cmd: cmd.to_string(),
            params,
            token: self.token.clone(),
            gpu_admitted: ba_protocol::env_gpu_admitted(),
        };
        write_frame(&mut self.stream, &request)
            .map_err(|e| ClientError::connection(format!("cannot write request to daemon: {e}")))?;

        let response: Response = loop {
            let frame: Option<Value> =
                read_frame(&mut self.stream).map_err(|e| io_error_to_client(e, self.timeout))?;
            let frame = frame.ok_or_else(|| {
                ClientError::connection("daemon closed the socket before responding")
            })?;
            if frame.get("ok").is_none() {
                progress(frame);
                continue;
            }
            break serde_json::from_value(frame).map_err(|e| {
                ClientError::new(CODE_PROTOCOL_ERROR, format!("invalid daemon response: {e}"))
            })?;
        };

        self.build = response.build.clone();
        if response.ok {
            Ok(response.result.unwrap_or(Value::Null))
        } else if let Some(error) = response.error {
            Err(error_body_to_client(error))
        } else {
            Err(ClientError::new(
                CODE_PROTOCOL_ERROR,
                "daemon returned ok=false without an error body",
            ))
        }
    }
}

fn io_error_to_client(error: io::Error, timeout: Duration) -> ClientError {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        ClientError::new(
            CODE_TIMEOUT,
            format!("daemon did not answer within {} ms", timeout.as_millis()),
        )
        .with_hint("Increase BLENDER_AGENT_MCP_TIMEOUT_MS or check daemon logs.")
    } else {
        ClientError::connection(format!("lost connection to daemon: {error}"))
    }
}

fn error_code_name(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::AuthError => "AUTH_ERROR",
        ErrorCode::ParseError => "PARSE_ERROR",
        ErrorCode::UnknownCommand => "UNKNOWN_COMMAND",
        ErrorCode::ValidationError => "VALIDATION_ERROR",
        ErrorCode::NotFound => "NOT_FOUND",
        ErrorCode::InvalidState => "INVALID_STATE",
        ErrorCode::DriverUnsafe => "DRIVER_UNSAFE",
        ErrorCode::BlenderError => "BLENDER_ERROR",
        ErrorCode::JobCancelled => "JOB_CANCELLED",
        ErrorCode::Timeout => "TIMEOUT",
        ErrorCode::ScriptError => "SCRIPT_ERROR",
        ErrorCode::InternalError => "INTERNAL_ERROR",
    }
}

fn error_body_to_client(error: ErrorBody) -> ClientError {
    let mut out = ClientError::new(error_code_name(error.code), error.message);
    out.fix_hint = error.fix_hint;
    out.details = error.details;
    out
}

/// Where a session lives and how to authenticate to it.
#[derive(Debug, Clone)]
pub struct SessionTarget {
    pub session_id: String,
    pub socket_path: PathBuf,
    pub token: Option<String>,
}

/// Options for the lazy session client.
#[derive(Debug, Clone)]
pub struct SessionClientOptions {
    pub session_id: String,
    pub runtime_dir: Option<PathBuf>,
    pub socket_path: Option<PathBuf>,
    pub token: Option<String>,
    pub timeout: Duration,
    /// Start a daemon when no live socket is found.
    pub autostart: bool,
    /// How long to wait for a freshly started daemon to accept connections.
    pub startup_timeout: Duration,
    /// Read BLENDER_AGENT_SOCKET / BLENDER_AGENT_TOKEN from the environment.
    pub respect_env: bool,
    /// Optional explicit ba-daemon binary (otherwise discovered).
    pub daemon_bin: Option<PathBuf>,
    /// Optional explicit ba CLI binary used for 'ba daemon start'.
    pub cli_bin: Option<PathBuf>,
}

impl Default for SessionClientOptions {
    fn default() -> Self {
        Self {
            session_id: "default".to_string(),
            runtime_dir: None,
            socket_path: None,
            token: None,
            timeout: Duration::from_secs(600),
            autostart: true,
            startup_timeout: Duration::from_secs(30),
            respect_env: true,
            daemon_bin: None,
            cli_bin: None,
        }
    }
}

/// Lazy, reconnecting daemon client used by the stdio MCP server.
pub struct SessionClient {
    options: SessionClientOptions,
    runtime_root: PathBuf,
    conn: Option<BlenderClient>,
    spawned: Option<Child>,
    started_by_us: bool,
    /// Build the daemon reported last (`None` before the first answer or from an old daemon).
    build: Option<String>,
}

impl SessionClient {
    pub fn new(options: SessionClientOptions) -> Self {
        let manager = SessionManager::new(options.runtime_dir.clone(), BaConfig::default());
        Self {
            options,
            runtime_root: manager.runtime_root,
            conn: None,
            spawned: None,
            started_by_us: false,
            build: None,
        }
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    /// Whether a daemon connection is open (the next call sends without connecting).
    pub fn is_connected(&self) -> bool {
        self.conn.is_some()
    }

    /// Whether this client started the daemon it is connected to.
    pub fn started_daemon(&self) -> bool {
        self.started_by_us
    }

    fn connect(&mut self) -> Result<(), ClientError> {
        let target = resolve_session_target(&self.options, &self.runtime_root)?;
        check_socket_path(&target.socket_path)?;

        if target.socket_path.exists() {
            match BlenderClient::connect(
                target.socket_path.clone(),
                target.token.clone(),
                self.options.timeout,
            ) {
                Ok(conn) => {
                    self.conn = Some(conn);
                    return Ok(());
                }
                Err(error) => {
                    if !self.options.autostart {
                        return Err(error.with_hint(format!(
                            "Socket {} exists but refused the connection; remove the stale session or start 'ba daemon start --session {}'.",
                            target.socket_path.display(),
                            self.options.session_id
                        )));
                    }
                }
            }
        } else if !self.options.autostart {
            return Err(ClientError::connection(format!(
                "no daemon socket at {}",
                target.socket_path.display()
            ))
            .with_details(json!({
                "session_id": self.options.session_id,
                "socket_path": target.socket_path,
            })));
        }

        self.start_daemon(&target)
    }

    fn start_daemon(&mut self, target: &SessionTarget) -> Result<(), ClientError> {
        let log_path = self
            .runtime_root
            .join("logs")
            .join(format!("{}.mcp-daemon.log", self.options.session_id));
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok();
        let _log_stdout = log.as_ref().and_then(|file| file.try_clone().ok());
        let _log_stderr = log.as_ref().and_then(|file| file.try_clone().ok());

        let launched = false;
        let mut launch_errors = Vec::new();

        // An explicitly requested socket must be honored, so spawn the daemon
        // binary there instead of letting the supervisor choose its own path.
        let explicit_socket = self.options.socket_path.is_some()
            || (self.options.respect_env && std::env::var_os("BLENDER_AGENT_SOCKET").is_some());

        // Preferred: delegate directly to the shared ba_supervisor::SessionManager.
        if !explicit_socket {
            let config = launch_config(self.options.respect_env, |name| std::env::var(name).ok());
            let mut mgr = SessionManager::new(Some(self.runtime_root.clone()), config);
            if let Some(ref daemon_bin) = self.options.daemon_bin {
                mgr.set_daemon_program(daemon_bin.clone());
            }
            match mgr.ensure_running(&self.options.session_id) {
                Ok(client) => {
                    let conn = BlenderClient::connect(
                        client.socket_path().to_path_buf(),
                        Some(client.token().to_string()),
                        self.options.timeout,
                    )?;
                    self.conn = Some(conn);
                    self.started_by_us = true;
                    return Ok(());
                }
                Err(error) => launch_errors.push(format!("SessionManager: {error}")),
            }
        }

        // Fallback: spawn the daemon binary directly. The daemon accepts the
        // same --socket/--session-id/--log-file flags as the M1 daemon.
        if !launched
            && let Some(daemon) = self.options.daemon_bin.clone().or_else(find_daemon_binary)
        {
            if let Some(parent) = target.socket_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let token = target.token.clone().unwrap_or_else(random_token);
            let mut command = Command::new(&daemon);
            command
                .arg("--socket")
                .arg(&target.socket_path)
                .arg("--session-id")
                .arg(&self.options.session_id)
                .arg("--log-file")
                .arg(&log_path)
                .env("BLENDER_AGENT_RUNTIME_DIR", &self.runtime_root)
                .env("BLENDER_AGENT_TOKEN", &token)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Some(file) = log.as_ref().and_then(|f| f.try_clone().ok()) {
                command.stderr(Stdio::from(file));
            }
            match command.spawn() {
                Ok(child) => {
                    self.spawned = Some(child);
                    self.options.token = Some(token);
                }
                Err(error) => launch_errors.push(format!("{}: {error}", daemon.display())),
            }
        }

        if self.spawned.is_none() {
            return Err(ClientError::new(
                CODE_DAEMON_ERROR,
                format!(
                    "no live daemon for session '{}' and no launcher found",
                    self.options.session_id
                ),
            )
            .with_hint("Run 'ba daemon start --session <name>' or set BLENDER_AGENT_SOCKET to an existing daemon.")
            .with_details(json!({
                "session_id": self.options.session_id,
                "socket_path": target.socket_path,
                "launch_errors": launch_errors,
                "log_file": log_path,
            })));
        }

        let deadline = Instant::now() + self.options.startup_timeout;
        loop {
            if let Some(child) = self.spawned.as_mut()
                && let Ok(Some(status)) = child.try_wait()
                && !status.success()
            {
                let tail = tail_file(&log_path);
                return Err(ClientError::new(
                    CODE_DAEMON_ERROR,
                    format!(
                        "daemon launcher exited with status {status} for session '{}'",
                        self.options.session_id
                    ),
                )
                .with_hint(
                    "Inspect the daemon log, then start a session manually with 'ba daemon start'.",
                )
                .with_details(json!({
                    "session_id": self.options.session_id,
                    "log_file": log_path,
                    "log_tail": tail,
                })));
            }

            if let Ok(current) = resolve_session_target(&self.options, &self.runtime_root)
                && current.socket_path.exists()
                && let Ok(conn) = BlenderClient::connect(
                    current.socket_path.clone(),
                    current.token.clone(),
                    self.options.timeout,
                )
            {
                self.conn = Some(conn);
                self.started_by_us = true;
                return Ok(());
            }

            if Instant::now() >= deadline {
                let tail = tail_file(&log_path);
                self.stop_spawned();
                return Err(ClientError::new(
                    CODE_DAEMON_ERROR,
                    format!(
                        "daemon for session '{}' did not become ready within {} ms",
                        self.options.session_id,
                        self.options.startup_timeout.as_millis()
                    ),
                )
                .with_hint("Check the daemon log for startup errors, or start it manually with 'ba daemon start'.")
                .with_details(json!({
                    "session_id": self.options.session_id,
                    "log_file": log_path,
                    "log_tail": tail,
                })));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn stop_spawned(&mut self) {
        if let Some(mut child) = self.spawned.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }
}

impl RpcClient for SessionClient {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        self.call_streaming(cmd, params, &mut |_| {})
    }

    fn is_open(&self) -> bool {
        self.is_connected()
    }

    fn daemon_build(&mut self) -> Option<String> {
        self.build.clone()
    }

    fn call_streaming(
        &mut self,
        cmd: &str,
        params: Value,
        progress: &mut dyn FnMut(Value),
    ) -> Result<Value, ClientError> {
        // This client keeps its connection open between calls, so the daemon it
        // belongs to may have exited meanwhile (idle shutdown releases its VRAM and
        // removes the socket). Reconnect before sending rather than after a failed
        // request, so nothing can run twice.
        if self
            .conn
            .as_ref()
            .is_some_and(|conn| !conn.socket_path().exists())
        {
            self.conn = None;
        }
        if self.conn.is_none() {
            self.connect()?;
        }
        let result = match self.conn.as_mut() {
            Some(conn) => conn.call_streaming(cmd, params, progress),
            None => Err(ClientError::connection("daemon connection is not open")),
        };
        if let Some(build) = self.conn.as_ref().and_then(BlenderClient::daemon_build) {
            self.build = Some(build);
        }
        if let Err(error) = &result
            && (error.code == CODE_CONNECTION_ERROR || error.code == CODE_TIMEOUT)
        {
            self.conn = None;
        }
        if cmd == "session.shutdown" {
            self.conn = None;
            return result.map(|mut value| {
                ba_supervisor::await_shutdown_exit(&mut value);
                value
            });
        }
        result
    }

    fn close(&mut self) {
        if self.started_by_us
            && let Some(conn) = self.conn.as_mut()
        {
            let _ = conn.call("session.shutdown", json!({}));
        }
        self.conn = None;
        self.stop_spawned();
        self.started_by_us = false;
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        self.close();
    }
}

/// Config for an auto-started daemon: like the ba CLI, BLENDER_AGENT_GPU and the
/// other BLENDER_AGENT_* overrides apply when the environment is respected.
pub fn launch_config<F>(respect_env: bool, get: F) -> BaConfig
where
    F: FnMut(&str) -> Option<String>,
{
    let mut config = BaConfig::default();
    if respect_env {
        let _ = config.apply_env_overrides_with(get);
    }
    config
}

/// Compute the runtime root exactly like ba-supervisor does.
pub fn runtime_root(runtime_dir: Option<PathBuf>) -> PathBuf {
    SessionManager::new(runtime_dir, BaConfig::default()).runtime_root
}

/// Resolve the socket and token for a session.
///
/// Precedence: explicit socket, BLENDER_AGENT_SOCKET, the supervisor session
/// record, then the conventional sockets/<session>.sock path.
pub fn resolve_session_target(
    options: &SessionClientOptions,
    runtime_root: &Path,
) -> Result<SessionTarget, ClientError> {
    validate_session_id(&options.session_id)?;

    let env_socket = if options.respect_env {
        std::env::var_os("BLENDER_AGENT_SOCKET").map(PathBuf::from)
    } else {
        None
    };
    let env_token = if options.respect_env {
        std::env::var_os("BLENDER_AGENT_TOKEN").map(|value| value.to_string_lossy().into_owned())
    } else {
        None
    };

    if let Some(socket) = options.socket_path.clone().or(env_socket) {
        return Ok(SessionTarget {
            session_id: options.session_id.clone(),
            socket_path: socket,
            token: options.token.clone().or(env_token),
        });
    }

    let record_path = runtime_root
        .join("sessions")
        .join(format!("{}.json", options.session_id));
    if let Ok(text) = std::fs::read_to_string(&record_path) {
        match serde_json::from_str::<SessionRecordFile>(&text) {
            Ok(record) => {
                let alive = record.pid.is_none_or(pid_alive);
                if alive {
                    return Ok(SessionTarget {
                        session_id: options.session_id.clone(),
                        socket_path: record.socket_path,
                        token: options.token.clone().or(record.token).or(env_token),
                    });
                }
            }
            Err(error) => {
                return Err(ClientError::new(
                    "INVALID_STATE",
                    format!(
                        "session record {} is corrupt: {error}",
                        record_path.display()
                    ),
                )
                .with_hint("Remove the stale session record or restart the session with 'ba daemon restart'."));
            }
        }
    }

    Ok(SessionTarget {
        session_id: options.session_id.clone(),
        socket_path: fallback_socket_path(runtime_root, &options.session_id),
        token: options.token.clone().or(env_token),
    })
}

pub fn validate_session_id(session_id: &str) -> Result<(), ClientError> {
    let valid_len = !session_id.is_empty() && session_id.len() <= 64;
    let valid_chars = session_id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    if valid_len && valid_chars {
        Ok(())
    } else {
        Err(ClientError::new(
            "VALIDATION_ERROR",
            format!("invalid session id '{session_id}'"),
        )
        .with_hint("Session ids are 1-64 characters of [A-Za-z0-9._-]."))
    }
}

fn check_socket_path(path: &Path) -> Result<(), ClientError> {
    let len = path.as_os_str().as_bytes().len();
    if len > 100 {
        return Err(ClientError::connection(format!(
            "socket path is {len} bytes (Unix limit is ~108): {}",
            path.display()
        ))
        .with_hint("Use a shorter runtime dir or pass BLENDER_AGENT_SOCKET to a short path."));
    }
    Ok(())
}

fn fallback_socket_path(runtime_root: &Path, session_id: &str) -> PathBuf {
    let conventional = runtime_root
        .join("sockets")
        .join(format!("{session_id}.sock"));
    if conventional.as_os_str().as_bytes().len() <= 100 {
        return conventional;
    }
    let digest = stable_hash(format!("{}:{}", runtime_root.display(), session_id).as_bytes());
    std::env::temp_dir().join(format!("ba-mcp-{digest:016x}.sock"))
}

fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn pid_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

fn find_daemon_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("BLENDER_AGENT_DAEMON_BIN") {
        let path = PathBuf::from(path);
        if is_executable(&path) {
            return Some(path);
        }
    }
    if let Some(path) = find_binary("ba-daemon") {
        return Some(path);
    }
    None
}

fn find_binary(name: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(name));
        candidates.push(dir.join("deps").join(name));
    }
    for profile in ["debug", "release"] {
        candidates.push(PathBuf::from("target").join(profile).join(name));
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            candidates.push(dir.join(name));
        }
    }
    candidates.into_iter().find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn random_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let pid = std::process::id();
    let stack = &nanos as *const _ as usize;
    format!("mcp-{pid}-{nanos:032x}-{stack:x}")
}

fn tail_file(path: &Path) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let length = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = length.saturating_sub(4096);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buffer = Vec::new();
    if std::io::Read::read_to_end(&mut file, &mut buffer).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

#[derive(Debug, Deserialize)]
struct SessionRecordFile {
    socket_path: PathBuf,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
}
