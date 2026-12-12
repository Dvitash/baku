//! Daemon transport for the MCP server.
//!
//! The MCP layer is deliberately thin: every tool call becomes one
//! length-prefixed JSON request on the session's Unix socket. Like the Python
//! M1 oracle, it attaches to an existing session when one is registered and can
//! lazily start one otherwise.

use ba_protocol::error::ErrorBody;
use ba_protocol::transport::{self, Stream};
use ba_protocol::{BaConfig, ErrorCode, Request, Response, silence_limit, write_frame};
use ba_supervisor::SessionManager;
use serde_json::{Value, json};
use std::fmt;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const CODE_CONNECTION_ERROR: &str = "CONNECTION_ERROR";
pub const CODE_TIMEOUT: &str = "TIMEOUT";
pub const CODE_DAEMON_ERROR: &str = "DAEMON_ERROR";
pub const CODE_PROTOCOL_ERROR: &str = "PROTOCOL_ERROR";

/// A shared "the caller is gone" flag: a server sets it when its input ends or a request is
/// cancelled, and every clone observes it. A cancelled client sends nothing more and drops its
/// socket, which makes the daemon cancel the work of a peer that disconnected.
#[derive(Clone, Debug, Default)]
pub struct Cancellation {
    flag: Arc<AtomicBool>,
    socket: Arc<std::sync::Mutex<Option<Stream>>>,
}

impl Cancellation {
    /// Signal that the caller is gone.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Some(socket) = self.socket.lock().unwrap().take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Whether [`Cancellation::cancel`] has been called.
    pub fn cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// A command execution failure surfaced to the MCP client as a tool error.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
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
            .with_hint("Start a session with 'ba daemon start' or pass BAKU_SOCKET.")
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for ClientError {}

/// Anything that can execute a Baku command. Tests inject fakes; the
/// process uses SessionClient.
pub trait RpcClient: Send {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError>;

    /// Like [`RpcClient::call`], handing each ProgressEvent the daemon streams
    /// before the response (job.wait stream_progress) to `progress`, and each of its
    /// keepalives (`{"keepalive": true}`: still working).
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
    next_id: u64,
    /// Build of the daemon that answered the last call (`None` when it predates the field).
    build: Option<String>,
}

impl BlenderClient {
    pub fn connect(socket: impl Into<PathBuf>, token: Option<String>) -> Result<Self, ClientError> {
        let socket = socket.into();
        let stream = transport::connect(&socket).map_err(|e| {
            ClientError::connection(format!(
                "cannot connect to daemon socket {}: {e}",
                socket.display()
            ))
        })?;
        Self::from_stream(socket, stream, token)
    }

    pub fn from_stream(
        socket: impl Into<PathBuf>,
        stream: Stream,
        token: Option<String>,
    ) -> Result<Self, ClientError> {
        // A working daemon sends keepalives: only silence this long means it stopped.
        let silence = silence_limit();
        stream.set_read_timeout(Some(silence)).map_err(|e| {
            ClientError::new(
                CODE_CONNECTION_ERROR,
                format!("cannot set read timeout: {e}"),
            )
        })?;
        stream.set_write_timeout(Some(silence)).map_err(|e| {
            ClientError::new(
                CODE_CONNECTION_ERROR,
                format!("cannot set write timeout: {e}"),
            )
        })?;
        Ok(Self {
            socket: socket.into(),
            stream,
            token,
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

    /// The id of the session the daemon serves, by session.ping within `timeout`. A socket that
    /// answers as another session (a reused path) or not as a ba daemon is refused here, before
    /// any command reaches it.
    pub fn identify(&mut self, timeout: Duration) -> Result<String, ClientError> {
        let silence = silence_limit();
        self.stream.set_read_timeout(Some(timeout)).map_err(|e| {
            ClientError::new(
                CODE_CONNECTION_ERROR,
                format!("cannot set read timeout: {e}"),
            )
        })?;
        let answer = self.call("session.ping", json!({}));
        let _ = self.stream.set_read_timeout(Some(silence));
        let pong = answer?;
        if pong.get("pong").and_then(Value::as_bool) != Some(true) {
            return Err(ClientError::new(
                CODE_PROTOCOL_ERROR,
                "the socket answered, but not as a ba daemon (session.ping has no pong)",
            ));
        }
        pong.get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                ClientError::new(
                    CODE_PROTOCOL_ERROR,
                    "the daemon did not report its session id",
                )
            })
    }

    pub fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        self.call_streaming(cmd, params, &mut |_| {})
    }

    /// Send one request; frames without "ok" before the response (ProgressEvents and
    /// keepalives) go to `progress`.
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
            protocol: ba_protocol::PROTOCOL_VERSION,
        };
        write_frame(&mut self.stream, &request)
            .map_err(|e| ClientError::connection(format!("cannot write request to daemon: {e}")))?;

        let progress = std::cell::RefCell::new(progress);
        let response = Response::read_heard(
            &mut self.stream,
            &mut |event| (progress.borrow_mut())(event),
            &mut || (progress.borrow_mut())(ba_protocol::keepalive()),
        )
        .map_err(|e| match e.kind() {
            io::ErrorKind::InvalidData => {
                ClientError::new(CODE_PROTOCOL_ERROR, format!("invalid daemon response: {e}"))
            }
            _ => io_error_to_client(e),
        })?
        .ok_or_else(|| ClientError::connection("daemon closed the socket before responding"))?;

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

fn io_error_to_client(error: io::Error) -> ClientError {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        ClientError::connection(format!(
            "the daemon stopped responding: nothing for {} s, not even a keepalive",
            silence_limit().as_secs()
        ))
        .with_hint("It is hung or gone; the command may or may not have run. The next call replaces the daemon; check the scene before repeating a change.")
        .with_details(json!({"silent_ms": silence_limit().as_millis() as u64}))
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
        ErrorCode::SessionStopping => "SESSION_STOPPING",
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
    /// Start (or recover) the session through the supervisor when no live socket is found;
    /// never with an explicit socket.
    pub autostart: bool,
    /// Read BAKU_SOCKET / BAKU_TOKEN from the environment.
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
            autostart: true,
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
    started_by_us: bool,
    /// Supervisor token of the daemon generation this client spawned: only that generation is
    /// closed at EOF, and only while no other caller has attached to it.
    started_token: Option<String>,
    /// Build the daemon reported last (`None` before the first answer or from an old daemon).
    build: Option<String>,
    cancellation: Option<Cancellation>,
    unclaimed: bool,
    restoring: bool,
}

impl SessionClient {
    pub fn new(options: SessionClientOptions) -> Self {
        let manager = SessionManager::new(options.runtime_dir.clone(), BaConfig::default());
        Self {
            options,
            runtime_root: manager.runtime_root,
            conn: None,
            started_by_us: false,
            started_token: None,
            build: None,
            cancellation: None,
            unclaimed: false,
            restoring: false,
        }
    }

    fn manager(&self) -> SessionManager {
        SessionManager::new(Some(self.runtime_root.clone()), BaConfig::default())
    }

    /// Share the caller's cancellation flag. Once it is cancelled no further command is sent,
    /// and the open socket is dropped so the daemon cancels the work of a gone peer.
    pub fn set_cancellation(&mut self, cancellation: Cancellation) {
        self.cancellation = Some(cancellation);
    }

    pub(crate) fn require_checkpoint(&mut self) {
        self.restoring = true;
    }
    pub(crate) fn set_unclaimed(&mut self, unclaimed: bool) {
        self.unclaimed = unclaimed;
    }
    fn cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(Cancellation::cancelled)
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    /// Whether a daemon connection is open (the next call sends without connecting).
    pub fn is_connected(&self) -> bool {
        self.conn.is_some()
    }

    /// The caller received a handle. Its daemon now lives until explicit or idle
    /// shutdown, independently of this request's socket and the MCP process.
    pub(crate) fn detach(&mut self) {
        self.started_by_us = false;
        self.started_token = None;
    }

    /// Whether this client started the daemon it is connected to.
    pub fn started_daemon(&self) -> bool {
        self.started_by_us
    }

    /// Refuse a session whose daemon speaks another wire protocol (one from before keepalives
    /// would look hung during any long command), before anything is sent. An explicit socket
    /// names no session record to read it from.
    fn check_protocol(&self) -> Result<(), ClientError> {
        if self.explicit_socket() {
            return Ok(());
        }
        let manager = SessionManager::new(Some(self.runtime_root.clone()), BaConfig::default());
        let ours = ba_protocol::PROTOCOL_VERSION;
        let session = &self.options.session_id;
        match manager.protocol_of(session) {
            Some(theirs) if theirs != ours => {
                let restart = if theirs < ours {
                    format!(
                        "Restart the session's daemon: save, then ba daemon restart --session {session} (that ends what it runs)."
                    )
                } else {
                    "Restart this MCP server so it runs the same ba as the daemon.".to_string()
                };
                let described = match theirs {
                    0 => "none (ba 0.4.0 or older)".to_string(),
                    version => version.to_string(),
                };
                Err(ClientError::new(
                    ErrorCode::InvalidState.as_str(),
                    format!("ba protocol mismatch: session '{session}' runs a daemon on protocol {described}, this ba speaks protocol {ours}; nothing was sent. {restart}"),
                )
                .with_hint(restart)
                .with_details(json!({"session": session, "daemon_protocol": theirs, "client_protocol": ours})))
            }
            _ => Ok(()),
        }
    }

    /// Connect for one command. With `autostart` false this only attaches: a session that is not
    /// live is reported, never started, recovered or replaced.
    fn connect(&mut self, autostart: bool) -> Result<(), ClientError> {
        let target = resolve_session_target(&self.options, &self.runtime_root)?;
        check_socket_path(&target.socket_path)?;
        let fixed = self.explicit_socket();
        let autostart = autostart && !fixed;
        // A named attach needs a live registered daemon: a dead generation's leftover socket is
        // a stale address, not something to reconnect to or replace.
        if !fixed {
            let manager = self.manager();
            let live = manager.read_record(&self.options.session_id).is_some()
                && manager
                    .liveness(&self.options.session_id)
                    .is_ok_and(|liveness| liveness.is_alive());
            if !live {
                return if autostart {
                    self.start_daemon()
                } else {
                    Err(self.not_live(&target))
                };
            }
        }

        if target.socket_path.exists() {
            match self.attach(&target) {
                Ok(()) => return Ok(()),
                // Another process may be replacing a dead daemon: the supervisor gets its usual
                // single chance. An identity or auth refusal is final: never start over it.
                Err(error) if autostart && error.code == CODE_CONNECTION_ERROR => {}
                Err(error) => {
                    return Err(match error.code.as_str() {
                        CODE_CONNECTION_ERROR => error.with_hint(format!(
                            "Socket {} exists but refused the connection; start 'ba daemon start --session {}'.",
                            target.socket_path.display(),
                            self.options.session_id
                        )),
                        _ => error,
                    });
                }
            }
        } else if !autostart {
            return Err(self.not_live(&target));
        }

        self.start_daemon()
    }

    fn attach(&mut self, target: &SessionTarget) -> Result<(), ClientError> {
        let mut conn = BlenderClient::connect(target.socket_path.clone(), target.token.clone())?;
        if self.cancellation.is_some() {
            let serves = conn.identify(Duration::from_secs(2))?;
            if serves != self.options.session_id {
                return Err(ClientError::new(
                    "INVALID_STATE",
                    format!(
                        "Socket serves '{serves}', not '{}'.",
                        self.options.session_id
                    ),
                ));
            }
        }
        self.conn = Some(conn);
        self.note_attached(target);
        Ok(())
    }

    /// Attaching to a daemon this client did not spawn makes it a session of another caller: its
    /// starter must not close it on EOF. A token this client started with is its own generation.
    fn note_attached(&self, target: &SessionTarget) {
        if self.explicit_socket() {
            return;
        }
        let Some(token) = target.token.as_deref() else {
            return;
        };
        if self.started_token.as_deref() == Some(token) {
            return;
        }
        let _ = self.manager().mark_adopted(&self.options.session_id, token);
    }

    /// No daemon is live for the session and this caller may not start one.
    fn not_live(&self, target: &SessionTarget) -> ClientError {
        if self.explicit_socket() {
            return ClientError::connection(format!(
                "no daemon socket at {}",
                target.socket_path.display()
            ))
            .with_details(json!({
                "session_id": self.options.session_id,
                "socket_path": target.socket_path,
            }));
        }
        ClientError::new(
            ErrorCode::NotFound.as_str(),
            format!(
                "session '{}' is not live or parked; no daemon was started",
                self.options.session_id
            ),
        )
        .with_hint("Call session_list; open/reset only to start over.")
        .with_details(json!({
            "session": self.options.session_id,
            "socket_path": target.socket_path,
        }))
    }

    /// An explicit socket names one daemon; the supervisor never starts one there.
    fn explicit_socket(&self) -> bool {
        is_fixed_socket(&self.options)
    }

    /// Start or recover the session through the supervisor, the one way ba starts a daemon.
    fn start_daemon(&mut self) -> Result<(), ClientError> {
        let config = launch_config(self.options.respect_env, |name| std::env::var(name).ok());
        let mut mgr = SessionManager::new(Some(self.runtime_root.clone()), config);
        if self.restoring {
            mgr.daemon
                .env
                .push(("BAKU_REQUIRE_CHECKPOINT".into(), "1".into()));
        }
        if self.unclaimed {
            mgr.daemon.env.push(("BAKU_UNCLAIMED".into(), "1".into()));
        }
        if let Some(ref daemon_bin) = self.options.daemon_bin {
            mgr.set_daemon_program(daemon_bin.clone());
        }
        let outcome = mgr
            .ensure_running_outcome(&self.options.session_id)
            .map_err(|error| {
                let mut details = json!({"session_id": self.options.session_id});
                if let (Some(map), Some(Value::Object(boot))) =
                    (details.as_object_mut(), error.details())
                {
                    map.extend(boot);
                }
                let message = error.to_string();
                let code = if message.contains("SESSION_CAPACITY:") {
                    "SESSION_CAPACITY"
                } else if self.restoring || message.contains("SESSION_RESTORE_FAILED:") {
                    "SESSION_RESTORE_FAILED"
                } else {
                    CODE_DAEMON_ERROR
                };
                ClientError::new(code, message)
                    .with_hint(error.hint())
                    .with_details(details)
            })?;
        let socket = outcome.client.socket_path().to_path_buf();
        let token = outcome.client.token().to_string();
        let conn = match BlenderClient::connect(socket, Some(token.clone())) {
            Ok(conn) => conn,
            Err(error) => {
                // The daemon this call spawned is not reachable: close that generation rather
                // than leaving it behind. One it merely attached to belongs to its starter.
                if outcome.started && !self.restoring {
                    let _ = mgr.close_if_own(&self.options.session_id, &token);
                }
                return Err(error);
            }
        };
        self.conn = Some(conn);
        if outcome.started && !self.restoring {
            self.started_by_us = true;
            self.started_token = Some(token);
        } else {
            self.started_by_us = false;
            self.started_token = None;
            let _ = mgr.mark_adopted(&self.options.session_id, &token);
        }
        Ok(())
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
        if self.cancelled() {
            self.conn = None;
            return Err(ClientError::connection(
                "the caller disconnected; the command was not sent",
            ));
        }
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
        // job.* and shutdown only ever reach a session that is live: they never start or
        // replace a daemon, even for a legacy caller that auto-starts other commands.
        let mut attach_only = is_attach_only(cmd);
        // Legacy callers can adopt an existing generated handle, but cannot
        // recreate one after closure or skip its pending reset.
        if self.cancellation.is_none() && !self.explicit_socket() && self.conn.is_none() {
            let id = &self.options.session_id;
            if ba_supervisor::parking::is_parked(&self.runtime_root, id)
                .map_err(|e| ClientError::new("INVALID_STATE", e))?
                || ba_supervisor::logical::pending(&self.runtime_root, id)
                    .map_err(|e| ClientError::new("INVALID_STATE", e))?
                    .is_some()
            {
                self.build = Some(env!("BA_BUILD_COMMIT").to_string());
                return crate::logical_call(self.options.clone(), cmd, params, None);
            }
            attach_only |= ba_supervisor::logical::generated(&self.runtime_root, id)
                .map_err(|e| ClientError::new("INVALID_STATE", e))?;
        }
        if self.conn.is_none() {
            self.connect(self.options.autostart && !attach_only)?;
        }
        if !matches!(cmd, "session.ping" | "session.shutdown") {
            self.check_protocol()?;
        }
        if let (Some(cancel), Some(conn)) = (&self.cancellation, &self.conn) {
            let mut socket = cancel.socket.lock().unwrap();
            if cancel.cancelled() {
                return Err(ClientError::new(
                    "JOB_CANCELLED",
                    "Request cancelled before dispatch",
                ));
            }
            *socket = Some(conn.stream.try_clone().map_err(io_error_to_client)?);
        }
        let result = match self.conn.as_mut() {
            Some(conn) => conn.call_streaming(cmd, params, progress),
            None => Err(ClientError::connection("daemon connection is not open")),
        };
        if let Some(cancel) = &self.cancellation {
            cancel.socket.lock().unwrap().take();
        }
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
            let manager = self.manager();
            return result.map(|mut value| {
                manager.await_shutdown_exit(&mut value, &self.options.session_id);
                value
            });
        }
        // Nothing is resent automatically: a daemon that dropped a reply may have run the
        // command, and a replacement is a new, empty generation. SESSION_STOPPING is refused
        // unrun, so that one alone is safe to repeat after checking.
        result.map_err(|error| {
            if self.cancellation.is_some()
                && matches!(
                    error.code.as_str(),
                    CODE_CONNECTION_ERROR | CODE_TIMEOUT | CODE_PROTOCOL_ERROR
                )
            {
                let session = &self.options.session_id;
                ClientError::new(
                    "OUTCOME_UNKNOWN",
                    format!("Session '{session}' may have changed: {}", error.message),
                )
                .with_hint("Check session_info or job_list before repeating a change.")
                .with_details(json!({"session":session}))
            } else if error.code == ErrorCode::SessionStopping.as_str() {
                error.with_hint(
                    "The session was shutting down and the command did not run; call it again.",
                )
            } else {
                error
            }
        })
    }

    fn close(&mut self) {
        self.conn = None;
        let close = (self.started_by_us, self.started_token.take());
        self.started_by_us = false;
        if let (true, Some(token)) = close {
            // Only the generation this client spawned, and only while no other caller has
            // attached to it: an adopted session outlives the caller that started it.
            let _ = self
                .manager()
                .close_if_own(&self.options.session_id, &token);
        }
    }
}

impl Drop for SessionClient {
    fn drop(&mut self) {
        self.close();
    }
}

/// Config for an auto-started daemon: the config file (BAKU_CONFIG, else
/// ~/.config/baku/config.json), then like the ba CLI the BAKU_* overrides when the environment
/// is respected.
pub fn launch_config<F>(respect_env: bool, get: F) -> BaConfig
where
    F: FnMut(&str) -> Option<String>,
{
    let mut config = BaConfig::load_file(BaConfig::config_path()).unwrap_or_default();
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
/// Precedence: explicit socket, BAKU_SOCKET, the supervisor session record of a daemon
/// that holds its life lock, then the supervisor's socket path for the session.
pub fn resolve_session_target(
    options: &SessionClientOptions,
    runtime_root: &Path,
) -> Result<SessionTarget, ClientError> {
    validate_session_id(&options.session_id)?;

    let env_socket = if options.respect_env {
        std::env::var_os("BAKU_SOCKET").map(PathBuf::from)
    } else {
        None
    };
    let env_token = if options.respect_env {
        std::env::var_os("BAKU_TOKEN").map(|value| value.to_string_lossy().into_owned())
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

    let manager = SessionManager::new(Some(runtime_root.to_path_buf()), BaConfig::default());
    if let Some(record) = manager.read_record(&options.session_id)
        && manager
            .liveness(&options.session_id)
            .is_ok_and(|liveness| liveness.is_alive())
    {
        // The live record is the preexisting identity: its socket and its token, not a stale
        // BAKU_TOKEN or --token from another generation.
        return Ok(SessionTarget {
            session_id: options.session_id.clone(),
            socket_path: record.socket_path,
            token: Some(record.token),
        });
    }

    Ok(SessionTarget {
        session_id: options.session_id.clone(),
        socket_path: ba_supervisor::socket_path_for(runtime_root, &options.session_id),
        token: None,
    })
}

pub fn validate_session_id(session_id: &str) -> Result<(), ClientError> {
    ba_supervisor::validate_session_id(session_id).map_err(|_| {
        ClientError::new(
            "VALIDATION_ERROR",
            format!("invalid session id '{session_id}'"),
        )
        .with_hint(
            "Session ids are 1-64 characters of [A-Za-z0-9._-], starting with a letter or digit.",
        )
    })
}

/// Whether an explicit socket (not a supervised session) is in use: one daemon, no autostart.
pub(crate) fn is_fixed_socket(options: &SessionClientOptions) -> bool {
    options.socket_path.is_some()
        || (options.respect_env && std::env::var_os("BAKU_SOCKET").is_some())
}

/// Commands that act on a live session only: never start or replace a daemon for them.
fn is_attach_only(cmd: &str) -> bool {
    cmd == "session.shutdown" || cmd.starts_with("job.")
}

/// The name a fixed socket serves. A live daemon is asked (one session.ping, which also
/// checks the token), so a socket reused for another session is not mistaken for the
/// configured one. A failed probe never synthesizes a session.
pub fn fixed_identity(options: &SessionClientOptions) -> Result<String, ClientError> {
    if !is_fixed_socket(options) {
        return Err(ClientError::new(
            ErrorCode::InvalidState.as_str(),
            "this client is not attached to a fixed socket",
        )
        .with_hint("Pass socket_path or set BAKU_SOCKET to use the fixed socket's session id."));
    }
    let root = runtime_root(options.runtime_dir.clone());
    let target = resolve_session_target(options, &root)?;
    check_socket_path(&target.socket_path)?;
    BlenderClient::connect(target.socket_path, target.token)?.identify(Duration::from_secs(2))
}

fn check_socket_path(path: &Path) -> Result<(), ClientError> {
    let len = path.as_os_str().as_bytes().len();
    if len > 100 {
        return Err(ClientError::connection(format!(
            "socket path is {len} bytes (Unix limit is ~108): {}",
            path.display()
        ))
        .with_hint("Use a shorter runtime dir or pass BAKU_SOCKET to a short path."));
    }
    Ok(())
}
