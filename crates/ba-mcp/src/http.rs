//! Streamable HTTP transport used by 'ba mcp --listen ADDR'.
//!
//! One endpoint, /mcp, takes JSON-RPC over POST and answers with
//! application/json, or with a chunked text/event-stream when a tools/call that
//! carries `_meta.progressToken` streams daemon progress (job.wait
//! stream_progress). There is no server-initiated stream, so GET answers 405;
//! DELETE ends an MCP session. initialize opens an MCP session and returns its
//! Mcp-Session-Id, which every later request must send.
//!
//! Every request needs 'Authorization: Bearer <token>'. The check runs on the
//! request head alone, before the body is read or anything is parsed.
//!
//! Each MCP session is bound to one blender-agent session: the
//! X-Blender-Agent-Session header on initialize, else the fixed --session one,
//! or with --session-per-client one of its own. The server-answered
//! ba_session_use tool shows or switches the binding. A session's daemon is
//! attached or auto-started on its first tool call, as with stdio, and stopped
//! when no MCP session uses it any more, after idle_shutdown_secs without calls,
//! or when the server exits; at most --max-sessions run at once.
//!
//! The HTTP/1.1 subset is hand-written on std::net (keep-alive, Content-Length
//! and chunked request bodies, Expect: 100-continue) with fixed limits on head
//! and body size, idle time and concurrent connections.

use crate::client::{
    CODE_CONNECTION_ERROR, ClientError, RpcClient, SessionClient, SessionClientOptions,
    launch_config,
};
use crate::jsonrpc::{INVALID_REQUEST, PARSE_ERROR, result_response, valid_request_id};
use crate::result::tool_error_result;
use crate::server::{McpServer, SUPPORTED_PROTOCOL_VERSIONS};
use crate::stdio::{session_client_options, session_name};
use ba_protocol::BaConfig;
use ba_supervisor::SessionManager;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Token source when --token-file is not given.
pub const TOKEN_ENV: &str = "BLENDER_AGENT_MCP_HTTP_TOKEN";
pub const MCP_PATH: &str = "/mcp";

const MIN_TOKEN_LEN: usize = 16;
const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 32;
const MAX_SESSIONS: usize = 1024;
/// Read timeout while a connection is idle or sends a request.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct HttpOptions {
    /// Address to bind, for example 127.0.0.1:8765 (port 0 picks a free one).
    pub listen: String,
    /// Allow a non-loopback bind address.
    pub allow_remote: bool,
    /// Read the bearer token from this file (created with mode 0600 when missing).
    pub token_file: Option<PathBuf>,
    /// Give each MCP session without X-Blender-Agent-Session its own
    /// blender-agent session named `<prefix>-<client>-<id>`, instead of the
    /// fixed --session one.
    pub per_client_prefix: Option<String>,
    /// Most blender-agent sessions with a live daemon connection at once.
    pub max_sessions: usize,
    /// List each tool's outputSchema (see [`McpServer::set_output_schema`]).
    pub output_schema: bool,
}

pub const DEFAULT_MAX_SESSIONS: usize = 4;
/// Request header that binds a new MCP session (on initialize) to a session.
pub const SESSION_HEADER: &str = "x-blender-agent-session";
/// Server-answered tool that shows or switches the session of an MCP session.
pub const SESSION_TOOL: &str = "ba_session_use";

/// Serve MCP over HTTP until SIGINT/SIGTERM/SIGHUP and return a process exit code.
pub fn run_mcp_http(session_id: &str, options: HttpOptions) -> i32 {
    match serve(session_id, options) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("[blender-agent-mcp] http transport error: {error}");
            1
        }
    }
}

fn serve(session_id: &str, options: HttpOptions) -> Result<(), String> {
    let session = session_name(session_id);
    let addr = resolve_listen(&options.listen)?;
    if !addr.ip().is_loopback() {
        if !options.allow_remote {
            return Err(format!(
                "refusing to listen on non-loopback address {addr} without --allow-remote; bind 127.0.0.1 and forward the port instead"
            ));
        }
        eprintln!(
            "[blender-agent-mcp] WARNING: listening on non-loopback {addr}: anyone who can reach it and has the token controls Blender (python.exec included); traffic is plain HTTP"
        );
    }
    let default = match &options.per_client_prefix {
        Some(prefix) => DefaultSession::PerClient(prefix.clone()),
        None => DefaultSession::Fixed(session.clone()),
    };
    let label = match &default {
        DefaultSession::Fixed(name) | DefaultSession::PerClient(name) => name.clone(),
    };
    check_session_name(&label).map_err(|error| error.message)?;

    let base_options = session_client_options(&session);
    // Every daemon this server starts reads its launch config (BLENDER_AGENT_GPU,
    // BLENDER_AGENT_CONFIG, ...) from the server's environment, as stdio does.
    let idle_secs =
        launch_config(base_options.respect_env, |name| std::env::var(name).ok()).idle_shutdown_secs;
    let runtime_root = SessionClient::new(base_options.clone())
        .runtime_root()
        .to_path_buf();
    let (token, source) = resolve_token(&options, &runtime_root, &label)?;

    let listener =
        TcpListener::bind(addr).map_err(|error| format!("cannot listen on {addr}: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| format!("cannot read bound address: {error}"))?;

    let max_sessions = options.max_sessions.max(1);
    let shared = Arc::new(Shared {
        token: token.into_bytes(),
        base_options,
        default: default.clone(),
        limit: Arc::new(Limit {
            max: max_sessions,
            running: AtomicUsize::new(0),
        }),
        ba: Mutex::new(HashMap::new()),
        output_schema: options.output_schema,
        sessions: Mutex::new(HashMap::new()),
        stopping: Mutex::new(Vec::new()),
        active: AtomicUsize::new(0),
        shutdown: AtomicBool::new(false),
    });
    if let DefaultSession::Fixed(name) = &default {
        shared.pin(name);
    }
    // Before any other thread exists, so every thread inherits the mask.
    spawn_signal_waiter(shared.clone(), wake_addr(bound))
        .map_err(|error| format!("cannot install signal handling: {error}"))?;
    if idle_secs > 0 {
        spawn_idle_reaper(shared.clone(), Duration::from_secs(idle_secs))
            .map_err(|error| format!("cannot start the idle reaper: {error}"))?;
    }

    let token_file = match &source {
        TokenSource::File(path) | TokenSource::Generated(path) => {
            Value::String(path.display().to_string())
        }
        TokenSource::Env => Value::Null,
    };
    let url = format!("http://{bound}{MCP_PATH}");
    let (mode, mode_note) = match &default {
        DefaultSession::Fixed(name) => ("fixed", format!("session '{name}'")),
        DefaultSession::PerClient(prefix) => (
            "per-client",
            format!("one session per client, named '{prefix}-<client>-<id>'"),
        ),
    };
    println!(
        "{}",
        json!({"url": url, "session": label, "session_mode": mode, "max_sessions": max_sessions,
            "token_file": token_file, "token_source": source.name()})
    );
    let _ = io::stdout().flush();
    let token_note = match &source {
        TokenSource::Env => format!("token from {TOKEN_ENV}"),
        TokenSource::File(path) | TokenSource::Generated(path) => {
            format!("token in {}", path.display())
        }
    };
    eprintln!(
        "[blender-agent-mcp] MCP Streamable HTTP on {url}, {mode_note} (at most {max_sessions} running); send 'Authorization: Bearer <token>' ({token_note})"
    );

    for incoming in listener.incoming() {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let stream = match incoming {
            Ok(stream) => stream,
            Err(_) => {
                // For example EMFILE; back off instead of spinning.
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        if shared.active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            shared.active.fetch_sub(1, Ordering::SeqCst);
            reject_busy(stream);
            continue;
        }
        let worker = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("ba-mcp-http".to_string())
            .spawn(move || {
                let _guard = ActiveGuard(&worker.active);
                serve_connection(&worker, stream);
            });
        if spawned.is_err() {
            shared.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    let entries: Vec<Arc<BaSession>> = shared
        .ba
        .lock()
        .unwrap()
        .drain()
        .map(|(_, entry)| entry.session)
        .collect();
    for session in entries {
        session.stop();
    }
    let stopping: Vec<_> = shared.stopping.lock().unwrap().drain(..).collect();
    for handle in stopping {
        let _ = handle.join();
    }
    if let TokenSource::Generated(path) = &source {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared state: MCP sessions bound to blender-agent sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum DefaultSession {
    Fixed(String),
    PerClient(String),
}

struct Shared {
    token: Vec<u8>,
    base_options: SessionClientOptions,
    default: DefaultSession,
    limit: Arc<Limit>,
    /// blender-agent session name -> its clients and how many MCP sessions use it.
    ba: Mutex<HashMap<String, BaEntry>>,
    /// Mcp-Session-Id -> binding. Lock order: sessions, then ba.
    sessions: Mutex<HashMap<String, McpSession>>,
    /// Background stops of released sessions, joined before the server exits.
    stopping: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Passed to every session's MCP servers (`--no-output-schema` turns it off).
    output_schema: bool,
    active: AtomicUsize,
    shutdown: AtomicBool,
}

struct McpSession {
    ba: String,
    seen: Instant,
}

struct BaEntry {
    session: Arc<BaSession>,
    bindings: usize,
    /// The fixed --session session lives as long as the server.
    pinned: bool,
}

impl Shared {
    fn new_entry(&self, name: &str) -> BaEntry {
        let mut options = self.base_options.clone();
        options.session_id = name.to_string();
        BaEntry {
            session: Arc::new(BaSession::new(
                options,
                self.limit.clone(),
                self.output_schema,
            )),
            bindings: 0,
            pinned: false,
        }
    }

    fn pin(&self, name: &str) {
        let mut ba = self.ba.lock().unwrap();
        if !ba.contains_key(name) {
            let entry = self.new_entry(name);
            ba.insert(name.to_string(), entry);
        }
        ba.get_mut(name).unwrap().pinned = true;
    }

    fn bind(&self, name: &str) {
        let mut ba = self.ba.lock().unwrap();
        if !ba.contains_key(name) {
            let entry = self.new_entry(name);
            ba.insert(name.to_string(), entry);
        }
        ba.get_mut(name).unwrap().bindings += 1;
    }

    /// Drop one binding; the last one of an unpinned session stops it (in the
    /// background: a daemon this server started gets session.shutdown).
    fn release(&self, name: &str) {
        let stopped = {
            let mut ba = self.ba.lock().unwrap();
            match ba.get_mut(name) {
                Some(entry) => {
                    entry.bindings = entry.bindings.saturating_sub(1);
                    if entry.bindings == 0 && !entry.pinned {
                        ba.remove(name).map(|entry| entry.session)
                    } else {
                        None
                    }
                }
                None => None,
            }
        };
        if let Some(session) = stopped {
            let mut stopping = self.stopping.lock().unwrap();
            stopping.retain(|handle| !handle.is_finished());
            stopping.push(std::thread::spawn(move || session.stop()));
        }
    }

    fn ba_session(&self, name: &str) -> Option<Arc<BaSession>> {
        self.ba
            .lock()
            .unwrap()
            .get(name)
            .map(|entry| entry.session.clone())
    }

    /// The session a new MCP session binds to: the header, else the default.
    fn initial_session(
        &self,
        header: Option<&str>,
        client: Option<&str>,
    ) -> Result<String, ClientError> {
        if let Some(name) = header {
            check_session_name(name)?;
            return Ok(name.to_string());
        }
        match &self.default {
            DefaultSession::Fixed(name) => Ok(name.clone()),
            DefaultSession::PerClient(prefix) => per_client_name(prefix, client)
                .map_err(|error| ClientError::new("INTERNAL_ERROR", error.to_string())),
        }
    }

    fn open_session(&self, ba_name: &str) -> io::Result<String> {
        let id = random_hex(16)?;
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, session)| session.seen)
                .map(|(id, _)| id.clone())
            && let Some(evicted) = sessions.remove(&oldest)
        {
            self.release(&evicted.ba);
        }
        self.bind(ba_name);
        sessions.insert(
            id.clone(),
            McpSession {
                ba: ba_name.to_string(),
                seen: Instant::now(),
            },
        );
        Ok(id)
    }

    /// The blender-agent session an MCP session is bound to, marking it used.
    fn touch_session(&self, id: &str) -> Option<String> {
        let mut sessions = self.sessions.lock().unwrap();
        let session = sessions.get_mut(id)?;
        session.seen = Instant::now();
        Some(session.ba.clone())
    }

    fn close_session(&self, id: &str) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.remove(id) {
            Some(session) => {
                self.release(&session.ba);
                true
            }
            None => false,
        }
    }

    /// [`SESSION_TOOL`]: report or rebind the MCP session's blender-agent session.
    fn use_session(&self, id: &str, arguments: &Value) -> Value {
        let name = match arguments.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => Some(name.as_str()),
            Some(_) => {
                let error = ClientError::new("VALIDATION_ERROR", "'name' must be a string");
                return tool_error(&error);
            }
        };
        let mut sessions = self.sessions.lock().unwrap();
        let Some(session) = sessions.get_mut(id) else {
            let error = ClientError::new("NOT_FOUND", "this MCP session has ended");
            return tool_error(&error);
        };
        let Some(name) = name else {
            return tool_text(&json!({"session": session.ba}));
        };
        if let Err(error) = check_session_name(name) {
            return tool_error(&error);
        }
        let previous = std::mem::replace(&mut session.ba, name.to_string());
        if previous != name {
            self.bind(name);
            self.release(&previous);
        }
        tool_text(&json!({"session": name, "previous": previous}))
    }
}

/// One blender-agent session as the server drives it: an owner client that
/// attaches or auto-starts the daemon, and a pool of idle MCP servers whose
/// clients a request checks out so calls run concurrently.
struct BaSession {
    gate: DaemonGate,
    worker_options: SessionClientOptions,
    servers: Mutex<Vec<McpServer>>,
    output_schema: bool,
    in_flight: AtomicUsize,
    last_used: Mutex<Instant>,
}

impl BaSession {
    fn new(options: SessionClientOptions, limit: Arc<Limit>, output_schema: bool) -> Self {
        let mut worker_options = options.clone();
        worker_options.autostart = false;
        Self {
            gate: DaemonGate {
                name: options.session_id.clone(),
                autostart: options.autostart,
                owner: Mutex::new(SessionClient::new(options)),
                ready: AtomicBool::new(false),
                limit,
            },
            worker_options,
            servers: Mutex::new(Vec::new()),
            output_schema,
            in_flight: AtomicUsize::new(0),
            last_used: Mutex::new(Instant::now()),
        }
    }

    fn checkout(self: &Arc<Self>) -> McpServer {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        *self.last_used.lock().unwrap() = Instant::now();
        if let Some(server) = self.servers.lock().unwrap().pop() {
            return server;
        }
        let client = PooledClient {
            inner: SessionClient::new(self.worker_options.clone()),
            session: self.clone(),
        };
        let mut server = McpServer::new(Box::new(client));
        server.set_output_schema(self.output_schema);
        server
    }

    fn checkin(&self, mut server: McpServer) {
        server.set_progress_sink(None);
        self.servers.lock().unwrap().push(server);
        *self.last_used.lock().unwrap() = Instant::now();
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Close every connection; a daemon this server started is shut down. The
    /// next tool call attaches or starts it again.
    fn stop(&self) {
        let servers: Vec<McpServer> = self.servers.lock().unwrap().drain(..).collect();
        for mut server in servers {
            server.close();
        }
        let (started, runtime_root) = {
            let owner = self.gate.owner.lock().unwrap();
            (owner.started_daemon(), owner.runtime_root().to_path_buf())
        };
        self.gate.close();
        if started {
            // Confirms the exit and removes the session record, so 'ba daemon
            // list' does not collect stopped per-client sessions.
            let manager = SessionManager::new(Some(runtime_root), BaConfig::default());
            let _ = manager.stop(&self.gate.name);
        }
    }
}

/// Caps how many blender-agent sessions have a live daemon connection.
struct Limit {
    max: usize,
    running: AtomicUsize,
}

/// Starts or attaches one session's daemon once, through the owner client, so
/// pooled clients never race to auto-start it and only the owner shuts down a
/// daemon it started.
struct DaemonGate {
    name: String,
    autostart: bool,
    owner: Mutex<SessionClient>,
    ready: AtomicBool,
    limit: Arc<Limit>,
}

impl DaemonGate {
    fn ensure(&self) -> Result<(), ClientError> {
        if self.ready.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut owner = self.owner.lock().unwrap();
        if self.ready.load(Ordering::SeqCst) {
            return Ok(());
        }
        let max = self.limit.max;
        if self
            .limit
            .running
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < max).then_some(n + 1)
            })
            .is_err()
        {
            return Err(ClientError::new(
                "SESSION_LIMIT",
                format!(
                    "this server already drives {max} blender-agent sessions (--max-sessions {max}); '{}' cannot start",
                    self.name
                ),
            )
            .with_hint(format!(
                "Switch to a running session with {SESSION_TOOL} {{\"name\": \"<session>\"}}, end MCP sessions you no longer need (an unused session stops), or restart the server with a higher --max-sessions."
            ))
            .with_details(json!({"session": self.name, "max_sessions": max})));
        }
        if self.autostart
            && let Err(error) = owner.call("session.ping", json!({}))
        {
            self.limit.running.fetch_sub(1, Ordering::SeqCst);
            return Err(error);
        }
        self.ready.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// The daemon went away: the next call starts or attaches again.
    fn reset(&self) {
        if self.ready.swap(false, Ordering::SeqCst) {
            self.limit.running.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn close(&self) {
        let mut owner = self.owner.lock().unwrap();
        owner.close();
        self.reset();
    }
}

struct PooledClient {
    inner: SessionClient,
    session: Arc<BaSession>,
}

impl RpcClient for PooledClient {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        self.call_streaming(cmd, params, &mut |_| {})
    }

    fn call_streaming(
        &mut self,
        cmd: &str,
        params: Value,
        progress: &mut dyn FnMut(Value),
    ) -> Result<Value, ClientError> {
        let gate = &self.session.gate;
        gate.ensure()?;
        let connected = self.inner.is_connected();
        let mut result = self.inner.call_streaming(cmd, params.clone(), progress);
        if let Err(error) = &result
            && error.code == CODE_CONNECTION_ERROR
        {
            gate.reset();
            // Nothing was sent when the connect itself failed (for example the
            // daemon was stopped as idle): start or attach it and retry once.
            if !connected {
                gate.ensure()?;
                result = self.inner.call_streaming(cmd, params, progress);
            }
        }
        result
    }

    fn close(&mut self) {
        self.inner.close();
    }
}

/// Stop sessions (except the pinned --session one) after the daemon's own
/// idle_shutdown_secs without a tool call: the server's open connections would
/// otherwise keep their daemons from ever idling out.
fn spawn_idle_reaper(shared: Arc<Shared>, idle: Duration) -> io::Result<()> {
    let tick = (idle / 4).clamp(Duration::from_millis(200), Duration::from_secs(30));
    std::thread::Builder::new()
        .name("ba-mcp-idle".to_string())
        .spawn(move || {
            loop {
                std::thread::sleep(tick);
                let idle_sessions: Vec<Arc<BaSession>> = shared
                    .ba
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|entry| !entry.pinned)
                    .map(|entry| entry.session.clone())
                    .filter(|session| {
                        session.gate.ready.load(Ordering::SeqCst)
                            && session.in_flight.load(Ordering::SeqCst) == 0
                            && session.last_used.lock().unwrap().elapsed() >= idle
                    })
                    .collect();
                for session in idle_sessions {
                    session.stop();
                }
            }
        })?;
    Ok(())
}

struct ActiveGuard<'a>(&'a AtomicUsize);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------

fn serve_connection(shared: &Shared, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut writer = stream;
    loop {
        let head = match read_head(&mut reader) {
            Ok(Some(head)) => head,
            Ok(None) | Err(HttpError::Io(_)) => return,
            Err(HttpError::Status(status, message)) => {
                let _ = respond_error(&mut writer, status, &message, &[], false);
                return;
            }
        };
        if shared.shutdown.load(Ordering::SeqCst) {
            return;
        }
        match handle_request(shared, &head, &mut reader, &mut writer) {
            Ok(true) if head.keep_alive() => {}
            _ => return,
        }
    }
}

/// Answer one request. Ok(false) closes the connection (for example when the
/// body was left unread).
fn handle_request<R: BufRead>(
    shared: &Shared,
    head: &Head,
    reader: &mut R,
    writer: &mut TcpStream,
) -> io::Result<bool> {
    if !authorized(head, &shared.token) {
        respond_error(
            writer,
            401,
            "missing or invalid bearer token",
            &[("WWW-Authenticate", "Bearer")],
            false,
        )?;
        return Ok(false);
    }
    if let Some(origin) = head.header("origin")
        && !loopback_origin(origin)
    {
        respond_error(writer, 403, "Origin is not a loopback origin", &[], false)?;
        return Ok(false);
    }
    let path = head.target.split('?').next().unwrap_or_default();
    if path != MCP_PATH {
        let message = format!("no such endpoint; use {MCP_PATH}");
        respond_error(writer, 404, &message, &[], false)?;
        return Ok(false);
    }
    let has_body = head.header("transfer-encoding").is_some()
        || head
            .header("content-length")
            .is_some_and(|length| length.trim() != "0");

    match head.method.as_str() {
        "POST" => {}
        "DELETE" => {
            let status = match head.header("mcp-session-id") {
                None => 400,
                Some(id) if shared.close_session(id) => 204,
                Some(_) => 404,
            };
            if status == 204 {
                respond(writer, 204, &[], None, b"", !has_body)?;
            } else {
                let message = "unknown or missing Mcp-Session-Id";
                respond_error(writer, status, message, &[], !has_body)?;
            }
            return Ok(!has_body);
        }
        _ => {
            // No server-initiated SSE stream (GET) and no CORS (OPTIONS).
            respond_error(
                writer,
                405,
                "use POST for JSON-RPC and DELETE to end a session",
                &[("Allow", "POST, DELETE")],
                !has_body,
            )?;
            return Ok(!has_body);
        }
    }

    let body = match read_body(head, reader, writer) {
        Ok(body) => body,
        Err(HttpError::Status(status, message)) => {
            respond_error(writer, status, &message, &[], false)?;
            return Ok(false);
        }
        Err(HttpError::Io(error)) => return Err(error),
    };
    handle_post(shared, head, &body, writer)
}

fn handle_post(
    shared: &Shared,
    head: &Head,
    body: &[u8],
    writer: &mut TcpStream,
) -> io::Result<bool> {
    let message: Value = match serde_json::from_slice(body) {
        Ok(message) => message,
        Err(error) => {
            let body = json!({"jsonrpc": "2.0", "id": null,
                "error": {"code": PARSE_ERROR, "message": format!("Parse error: {error}")}});
            respond_json(writer, 400, &[], &body)?;
            return Ok(true);
        }
    };
    if let Some(version) = head.header("mcp-protocol-version")
        && !SUPPORTED_PROTOCOL_VERSIONS.contains(&version)
    {
        let message = format!(
            "unsupported MCP-Protocol-Version '{version}'; supported: {}",
            SUPPORTED_PROTOCOL_VERSIONS.join(", ")
        );
        respond_error(writer, 400, &message, &[], true)?;
        return Ok(true);
    }

    let initialize = message.get("method").and_then(Value::as_str) == Some("initialize")
        && message.get("id").is_some();
    let (session, ba_name) = if initialize {
        let client = message
            .pointer("/params/clientInfo/name")
            .and_then(Value::as_str);
        let ba_name = match shared.initial_session(head.header(SESSION_HEADER), client) {
            Ok(name) => name,
            Err(error) => {
                let message = match &error.fix_hint {
                    Some(hint) => format!("{} ({SESSION_HEADER}): {hint}", error.message),
                    None => error.message.clone(),
                };
                respond_error(writer, 400, &message, &[], true)?;
                return Ok(true);
            }
        };
        (shared.open_session(&ba_name)?, ba_name)
    } else {
        let bound = head
            .header("mcp-session-id")
            .map(|id| (id, shared.touch_session(id)));
        match bound {
            None => {
                let message = "missing Mcp-Session-Id header; send initialize first";
                respond_error(writer, 400, message, &[], true)?;
                return Ok(true);
            }
            Some((_, None)) => {
                let message = "unknown or expired Mcp-Session-Id; send initialize again";
                respond_error(writer, 404, message, &[], true)?;
                return Ok(true);
            }
            Some((id, Some(ba_name))) => (id.to_string(), ba_name),
        }
    };
    let Some(ba) = shared.ba_session(&ba_name) else {
        let message = "the MCP session's blender-agent session has ended; send initialize again";
        respond_error(writer, 404, message, &[], true)?;
        return Ok(true);
    };
    let session_header = [("Mcp-Session-Id", session.as_str())];
    let extra: &[(&str, &str)] = if initialize { &session_header } else { &[] };

    let accepts_sse = head
        .header("accept")
        .is_some_and(|accept| accept.contains("text/event-stream"));
    let sse = Arc::new(Mutex::new(SseWriter {
        stream: writer.try_clone()?,
        opened: false,
        failed: false,
    }));
    let mut server = ba.checkout();
    if accepts_sse {
        let sink = sse.clone();
        server.set_progress_sink(Some(Box::new(move |notification| {
            sink.lock().unwrap().send(&notification);
        })));
    }
    let response = dispatch(shared, &session, &ba_name, &mut server, message);
    ba.checkin(server);

    let mut sse = sse.lock().unwrap();
    if sse.opened {
        if let Some(response) = &response {
            sse.send(response);
        }
        sse.finish();
        return Ok(!sse.failed);
    }
    match response {
        Some(response) => respond_json(writer, 200, extra, &response)?,
        None => respond(writer, 202, extra, None, b"", true)?,
    }
    Ok(true)
}

/// Hand a message to the MCP server, answering [`SESSION_TOOL`] here and adding
/// the session binding to initialize and tools/list. Batch elements are
/// handled one by one so each gets the same treatment.
fn dispatch(
    shared: &Shared,
    mcp_session: &str,
    ba_name: &str,
    server: &mut McpServer,
    message: Value,
) -> Option<Value> {
    match message {
        Value::Array(items) if !items.is_empty() => {
            let responses: Vec<Value> = items
                .into_iter()
                .filter_map(|item| dispatch_one(shared, mcp_session, ba_name, server, item))
                .collect();
            (!responses.is_empty()).then_some(Value::Array(responses))
        }
        other => dispatch_one(shared, mcp_session, ba_name, server, other),
    }
}

fn dispatch_one(
    shared: &Shared,
    mcp_session: &str,
    ba_name: &str,
    server: &mut McpServer,
    message: Value,
) -> Option<Value> {
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if method == "tools/call"
        && message.pointer("/params/name").and_then(Value::as_str) == Some(SESSION_TOOL)
        && let Some(id) = message.get("id").filter(|id| valid_request_id(id))
    {
        let arguments = message
            .pointer("/params/arguments")
            .cloned()
            .unwrap_or(Value::Null);
        return Some(result_response(
            id.clone(),
            shared.use_session(mcp_session, &arguments),
        ));
    }
    let mut response = server.handle_message(message)?;
    if let Some(result) = response.get_mut("result").and_then(Value::as_object_mut) {
        match method.as_str() {
            "tools/list" => {
                if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
                    let mut tool = session_tool_definition();
                    if !shared.output_schema {
                        tool.as_object_mut().map(|tool| tool.remove("outputSchema"));
                    }
                    tools.push(tool);
                }
            }
            "initialize" => {
                result.insert(
                    "_meta".to_string(),
                    json!({"blender-agent/session": ba_name}),
                );
                if let Some(Value::String(instructions)) = result.get_mut("instructions") {
                    instructions.push_str(&format!(
                        " This MCP session drives blender-agent session '{ba_name}' (session_ping reports it as session_id); {SESSION_TOOL} {{\"name\": \"<session>\"}} switches it, and MCP sessions using the same name share one scene."
                    ));
                }
            }
            _ => {}
        }
    }
    Some(response)
}

fn session_tool_definition() -> Value {
    json!({
        "name": SESSION_TOOL,
        "title": "ba session use",
        "description": "Show or switch the blender-agent session (the Blender scene and daemon) this MCP connection drives. Without name it returns the current session; with name every later tool call of this connection goes to that session, started on first use. Connections that use the same name share its scene; a session no connection uses any more is stopped.",
        "inputSchema": {
            "type": "object",
            "properties": {"name": {"type": "string", "description": "Session name: 1-64 of [A-Za-z0-9._-], starting alphanumeric"}}
        },
        "outputSchema": {
            "type": "object",
            "properties": {"session": {"type": "string"}, "previous": {"type": "string"}},
            "required": ["session"]
        },
        "annotations": {"readOnlyHint": false, "openWorldHint": false}
    })
}

/// Same shape as every other tool result (crate::result).
fn tool_text(value: &Value) -> Value {
    json!({"content": [{"type": "text", "text": value.to_string()}], "structuredContent": value, "isError": false})
}

fn tool_error(error: &ClientError) -> Value {
    tool_error_result(error, None)
}

/// Session names as ba-supervisor accepts them.
fn check_session_name(name: &str) -> Result<(), ClientError> {
    ba_supervisor::validate_session_id(name).map_err(|_| {
        ClientError::new("VALIDATION_ERROR", format!("invalid session name '{name}'")).with_hint(
            "Session names are 1-64 characters of [A-Za-z0-9._-], starting with a letter or digit.",
        )
    })
}

/// `<prefix>-<client>-<6 hex>`: the initialize clientInfo.name reduced to
/// session-name characters and 20 bytes, so 'ba daemon list' shows whose is whose.
fn per_client_name(prefix: &str, client: Option<&str>) -> io::Result<String> {
    let mut client: String = client
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._".contains(c) {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while client.contains("--") {
        client = client.replace("--", "-");
    }
    let client: String = client.trim_matches('-').chars().take(20).collect();
    let client = client.trim_end_matches('-');
    let prefix: String = prefix.chars().take(32).collect();
    let suffix = random_hex(3)?;
    Ok(if client.is_empty() {
        format!("{prefix}-{suffix}")
    } else {
        format!("{prefix}-{client}-{suffix}")
    })
}

/// Switches a POST response to a chunked text/event-stream on the first
/// progress notification. A client that went away only stops the stream; the
/// tool call still runs to completion.
struct SseWriter {
    stream: TcpStream,
    opened: bool,
    failed: bool,
}

impl SseWriter {
    fn send(&mut self, message: &Value) {
        if self.failed {
            return;
        }
        let mut out = Vec::new();
        if !self.opened {
            self.opened = true;
            out.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\n\r\n");
        }
        let event = format!("event: message\ndata: {message}\n\n");
        out.extend_from_slice(format!("{:x}\r\n{event}\r\n", event.len()).as_bytes());
        if self.stream.write_all(&out).is_err() {
            self.failed = true;
        }
    }

    fn finish(&mut self) {
        if !self.failed && self.stream.write_all(b"0\r\n\r\n").is_err() {
            self.failed = true;
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP/1.1 parsing and responses
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum HttpError {
    Io(io::Error),
    Status(u16, String),
}

impl From<io::Error> for HttpError {
    fn from(error: io::Error) -> Self {
        HttpError::Io(error)
    }
}

fn bad(status: u16, message: impl Into<String>) -> HttpError {
    HttpError::Status(status, message.into())
}

#[derive(Debug)]
struct Head {
    method: String,
    target: String,
    http11: bool,
    /// Lower-cased names, values trimmed.
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn keep_alive(&self) -> bool {
        match self.header("connection").map(str::to_ascii_lowercase) {
            Some(value) if value.split(',').any(|token| token.trim() == "close") => false,
            Some(value) if value.split(',').any(|token| token.trim() == "keep-alive") => true,
            _ => self.http11,
        }
    }
}

/// Read a request line and headers; Ok(None) on a clean close between requests.
fn read_head<R: BufRead>(reader: &mut R) -> Result<Option<Head>, HttpError> {
    let mut total = 0usize;
    let mut line = Vec::new();
    let request_line = loop {
        line.clear();
        if read_line(reader, &mut line, &mut total, MAX_HEAD_BYTES)? == 0 {
            return Ok(None);
        }
        let text = trim_eol(&line);
        if !text.is_empty() {
            break String::from_utf8_lossy(text).into_owned();
        }
    };
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad(400, "malformed request line"));
    };
    let http11 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => return Err(bad(505, "only HTTP/1.x is supported")),
    };

    let mut headers = Vec::new();
    loop {
        line.clear();
        if read_line(reader, &mut line, &mut total, MAX_HEAD_BYTES)? == 0 {
            return Err(HttpError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        let text = trim_eol(&line);
        if text.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(bad(431, "too many header fields"));
        }
        let text = String::from_utf8_lossy(text);
        let Some((name, value)) = text.split_once(':') else {
            return Err(bad(400, "malformed header field"));
        };
        if name.is_empty() || name.trim() != name {
            return Err(bad(400, "malformed header field"));
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    Ok(Some(Head {
        method: method.to_string(),
        target: target.to_string(),
        http11,
        headers,
    }))
}

/// Read one line, keeping the running total under `limit`.
fn read_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    total: &mut usize,
    limit: usize,
) -> Result<usize, HttpError> {
    let too_long = || bad(431, format!("request head exceeds {limit} bytes"));
    let remaining = limit.saturating_sub(*total);
    if remaining == 0 {
        return Err(too_long());
    }
    let read = reader
        .by_ref()
        .take(remaining as u64)
        .read_until(b'\n', buf)?;
    *total += read;
    if read > 0 && buf.last() != Some(&b'\n') {
        if *total >= limit {
            return Err(too_long());
        }
        return Err(HttpError::Io(io::ErrorKind::UnexpectedEof.into()));
    }
    Ok(read)
}

fn trim_eol(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn too_large() -> HttpError {
    bad(413, format!("request body exceeds {MAX_BODY_BYTES} bytes"))
}

/// Read a Content-Length or chunked body of at most MAX_BODY_BYTES, answering
/// Expect: 100-continue once the declared size is known to fit.
fn read_body<R: BufRead>(
    head: &Head,
    reader: &mut R,
    writer: &mut TcpStream,
) -> Result<Vec<u8>, HttpError> {
    let length = match (
        head.header("transfer-encoding"),
        head.header("content-length"),
    ) {
        (Some(_), Some(_)) => return Err(bad(400, "both Content-Length and Transfer-Encoding")),
        (Some(coding), None) if coding.eq_ignore_ascii_case("chunked") => None,
        (Some(_), None) => return Err(bad(501, "only chunked transfer-encoding is supported")),
        (None, None) => return Err(bad(411, "Content-Length required")),
        (None, Some(value)) => Some(
            value
                .parse::<usize>()
                .map_err(|_| bad(400, "invalid Content-Length"))?,
        ),
    };
    if length.is_some_and(|length| length > MAX_BODY_BYTES) {
        return Err(too_large());
    }
    if head
        .header("expect")
        .is_some_and(|expect| expect.eq_ignore_ascii_case("100-continue"))
    {
        writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }

    let Some(length) = length else {
        return read_chunked(reader);
    };
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    Ok(body)
}

fn read_chunked<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, HttpError> {
    let mut body = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut used = 0usize;
        if read_line(reader, &mut line, &mut used, MAX_HEAD_BYTES)? == 0 {
            return Err(HttpError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        let text = String::from_utf8_lossy(trim_eol(&line)).into_owned();
        let size = text.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| bad(400, "invalid chunk size"))?;
        if size == 0 {
            // Trailer fields, then the final empty line.
            loop {
                line.clear();
                if read_line(reader, &mut line, &mut used, MAX_HEAD_BYTES)? == 0
                    || trim_eol(&line).is_empty()
                {
                    return Ok(body);
                }
            }
        }
        if body.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err(too_large());
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            return Err(bad(400, "malformed chunk"));
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Error",
    }
}

fn respond(
    writer: &mut impl Write,
    status: u16,
    extra: &[(&str, &str)],
    content_type: Option<&str>,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    let mut out = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (name, value) in extra {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(content_type) = content_type {
        out.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    if status != 204 {
        out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    if !keep_alive {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    writer.write_all(&bytes)?;
    writer.flush()
}

fn respond_json(
    writer: &mut impl Write,
    status: u16,
    extra: &[(&str, &str)],
    body: &Value,
) -> io::Result<()> {
    let body = serde_json::to_vec(body).unwrap_or_default();
    respond(writer, status, extra, Some("application/json"), &body, true)
}

/// HTTP-level failures carry a JSON-RPC error body with a null id.
fn respond_error(
    writer: &mut impl Write,
    status: u16,
    message: &str,
    extra: &[(&str, &str)],
    keep_alive: bool,
) -> io::Result<()> {
    let body = json!({"jsonrpc": "2.0", "id": null,
        "error": {"code": INVALID_REQUEST, "message": message, "data": {"http_status": status}}});
    let body = serde_json::to_vec(&body).unwrap_or_default();
    respond(
        writer,
        status,
        extra,
        Some("application/json"),
        &body,
        keep_alive,
    )
}

fn reject_busy(mut stream: TcpStream) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let message = format!("more than {MAX_CONNECTIONS} concurrent connections");
    let _ = respond_error(&mut stream, 503, &message, &[("Retry-After", "1")], false);
}

// ---------------------------------------------------------------------------
// Auth, addresses, tokens, signals
// ---------------------------------------------------------------------------

fn authorized(head: &Head, token: &[u8]) -> bool {
    let Some((scheme, credentials)) = head
        .header("authorization")
        .and_then(|value| value.split_once(' '))
    else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer") && constant_time_eq(credentials.trim().as_bytes(), token)
}

/// Compares every byte of `expected` whatever `given` holds; only the length
/// can leak through timing.
fn constant_time_eq(given: &[u8], expected: &[u8]) -> bool {
    let mut diff = given.len() ^ expected.len();
    for (index, byte) in expected.iter().enumerate() {
        diff |= usize::from(byte ^ given.get(index).copied().unwrap_or(0));
    }
    std::hint::black_box(diff) == 0
}

/// Browsers send Origin; only pages served from a loopback host may call us
/// (DNS-rebinding guard, on top of the token).
fn loopback_origin(origin: &str) -> bool {
    let host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = host.split('/').next().unwrap_or_default();
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn resolve_listen(listen: &str) -> Result<SocketAddr, String> {
    listen
        .to_socket_addrs()
        .map_err(|error| format!("invalid --listen address '{listen}': {error}"))?
        .next()
        .ok_or_else(|| format!("--listen address '{listen}' resolves to nothing"))
}

/// Where the signal thread connects to wake the accept loop.
fn wake_addr(bound: SocketAddr) -> SocketAddr {
    let ip = match bound.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, bound.port())
}

/// Block SIGINT/SIGTERM/SIGHUP in every thread and wait for them on one, so
/// the server shuts down cleanly (an auto-started daemon included).
fn spawn_signal_waiter(shared: Arc<Shared>, wake: SocketAddr) -> io::Result<()> {
    // SAFETY: plain libc signal-mask calls on a zeroed sigset_t; this runs
    // before the transport spawns any other thread.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        set
    };
    std::thread::Builder::new()
        .name("ba-mcp-signals".to_string())
        .spawn(move || {
            let mut signal = 0;
            // SAFETY: `set` is a valid, initialised signal set.
            unsafe { libc::sigwait(&set, &mut signal) };
            shared.shutdown.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(&wake, Duration::from_secs(1));
        })?;
    Ok(())
}

enum TokenSource {
    File(PathBuf),
    Env,
    Generated(PathBuf),
}

impl TokenSource {
    fn name(&self) -> &'static str {
        match self {
            TokenSource::File(_) => "file",
            TokenSource::Env => "env",
            TokenSource::Generated(_) => "generated",
        }
    }
}

/// --token-file (read, or created 0600 with a fresh token when missing), then
/// BLENDER_AGENT_MCP_HTTP_TOKEN, else a fresh token in
/// `<runtime root>/mcp-http-<session>.token` (0600, removed on exit).
fn resolve_token(
    options: &HttpOptions,
    runtime_root: &Path,
    session: &str,
) -> Result<(String, TokenSource), String> {
    if let Some(path) = &options.token_file {
        return match fs::metadata(path) {
            Ok(meta) => {
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    return Err(format!(
                        "token file {} has mode {mode:o}; it must not be readable by group or others (chmod 600)",
                        path.display()
                    ));
                }
                let token = fs::read_to_string(path).map_err(|error| {
                    format!("cannot read token file {}: {error}", path.display())
                })?;
                Ok((check_token(token.trim())?, TokenSource::File(path.clone())))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let token = new_token()?;
                write_token_file(path, &token)?;
                Ok((token, TokenSource::File(path.clone())))
            }
            Err(error) => Err(format!(
                "cannot read token file {}: {error}",
                path.display()
            )),
        };
    }
    if let Ok(token) = std::env::var(TOKEN_ENV)
        && !token.trim().is_empty()
    {
        return Ok((check_token(token.trim())?, TokenSource::Env));
    }
    let safe: String = session
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = runtime_root.join(format!("mcp-http-{safe}.token"));
    let _ = fs::remove_file(&path);
    let token = new_token()?;
    write_token_file(&path, &token)?;
    Ok((token, TokenSource::Generated(path)))
}

fn check_token(token: &str) -> Result<String, String> {
    if token.len() < MIN_TOKEN_LEN || token.chars().any(|c| !c.is_ascii_graphic()) {
        return Err(format!(
            "the bearer token must be at least {MIN_TOKEN_LEN} printable ASCII characters without spaces"
        ));
    }
    Ok(token.to_string())
}

fn new_token() -> Result<String, String> {
    random_hex(32).map_err(|error| format!("cannot read /dev/urandom: {error}"))
}

fn write_token_file(path: &Path, token: &str) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(format!("{token}\n").as_bytes()))
        .map_err(|error| format!("cannot write token file {}: {error}", path.display()))
}

fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0u8; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn constant_time_eq_matches_only_equal_tokens() {
        assert!(constant_time_eq(b"abcdefghijklmnop", b"abcdefghijklmnop"));
        assert!(!constant_time_eq(b"abcdefghijklmnoq", b"abcdefghijklmnop"));
        assert!(!constant_time_eq(b"abcdefghijklmno", b"abcdefghijklmnop"));
        assert!(!constant_time_eq(b"abcdefghijklmnopq", b"abcdefghijklmnop"));
        assert!(!constant_time_eq(b"", b"abcdefghijklmnop"));
    }

    #[test]
    fn head_parsing_limits_and_keep_alive() {
        let raw = "POST /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t\r\n\r\n";
        let head = read_head(&mut Cursor::new(raw)).unwrap().unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.header("authorization"), Some("Bearer t"));
        assert!(head.keep_alive());
        let raw = "GET /mcp HTTP/1.0\r\n\r\n";
        assert!(
            !read_head(&mut Cursor::new(raw))
                .unwrap()
                .unwrap()
                .keep_alive()
        );
        assert!(read_head(&mut Cursor::new("")).unwrap().is_none());

        let huge = format!(
            "GET /mcp HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(MAX_HEAD_BYTES)
        );
        assert!(matches!(
            read_head(&mut Cursor::new(huge)),
            Err(HttpError::Status(431, _))
        ));
        let many: String = (0..=MAX_HEADERS).map(|i| format!("X{i}: v\r\n")).collect();
        let many = format!("GET /mcp HTTP/1.1\r\n{many}\r\n");
        assert!(matches!(
            read_head(&mut Cursor::new(many)),
            Err(HttpError::Status(431, _))
        ));
        let v2 = "GET /mcp HTTP/2\r\n\r\n";
        assert!(matches!(
            read_head(&mut Cursor::new(v2)),
            Err(HttpError::Status(505, _))
        ));
    }

    #[test]
    fn chunked_bodies_decode_and_respect_the_limit() {
        let raw = "4\r\nWiki\r\n5;x=y\r\npedia\r\n0\r\nT: v\r\n\r\n";
        assert_eq!(read_chunked(&mut Cursor::new(raw)).unwrap(), b"Wikipedia");
        let big = format!("{:x}\r\n", MAX_BODY_BYTES + 1);
        assert!(matches!(
            read_chunked(&mut Cursor::new(big)),
            Err(HttpError::Status(413, _))
        ));
    }

    #[test]
    fn per_client_names_are_readable_valid_session_names() {
        let name =
            per_client_name("mcp", Some("OpenCode / Agent #7 (very long client name)")).unwrap();
        assert!(name.starts_with("mcp-opencode-agent-7-ver-"), "{name}");
        assert!(check_session_name(&name).is_ok(), "{name}");
        let bare = per_client_name("mcp", Some("///")).unwrap();
        assert_eq!(bare.len(), "mcp-".len() + 6, "{bare}");
        let long = per_client_name(&"p".repeat(64), Some(&"c".repeat(64))).unwrap();
        assert!(check_session_name(&long).is_ok(), "{long}");
        assert_ne!(
            per_client_name("mcp", None).unwrap(),
            per_client_name("mcp", None).unwrap()
        );
        assert!(check_session_name("-x").is_err());
        assert!(check_session_name("a b").is_err());
    }

    #[test]
    fn origins_and_tokens() {
        assert!(loopback_origin("http://localhost:3000"));
        assert!(loopback_origin("http://127.0.0.1"));
        assert!(loopback_origin("http://[::1]:8080"));
        assert!(!loopback_origin("http://evil.example"));
        assert!(!loopback_origin("http://127.0.0.1.evil.example:80"));
        assert!(check_token("short").is_err());
        assert!(check_token("0123456789abcdef").is_ok());
        assert!(check_token("0123456789 abcdef").is_err());
        assert_eq!(new_token().unwrap().len(), 64);
    }
}
