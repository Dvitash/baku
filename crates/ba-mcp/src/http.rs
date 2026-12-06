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
//! request head alone, before the body is read or anything is parsed. All MCP
//! sessions share the one blender-agent session named by --session, exactly as
//! one stdio server does: the daemon is attached or auto-started on the first
//! tool call and an auto-started daemon is shut down when the server exits.
//!
//! The HTTP/1.1 subset is hand-written on std::net (keep-alive, Content-Length
//! and chunked request bodies, Expect: 100-continue) with fixed limits on head
//! and body size, idle time and concurrent connections.

use crate::client::{
    CODE_CONNECTION_ERROR, ClientError, RpcClient, SessionClient, SessionClientOptions,
};
use crate::jsonrpc::{INVALID_REQUEST, PARSE_ERROR};
use crate::server::{McpServer, SUPPORTED_PROTOCOL_VERSIONS};
use crate::stdio::{session_client_options, session_name};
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

#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    /// Address to bind, for example 127.0.0.1:8765 (port 0 picks a free one).
    pub listen: String,
    /// Allow a non-loopback bind address.
    pub allow_remote: bool,
    /// Read the bearer token from this file (created with mode 0600 when missing).
    pub token_file: Option<PathBuf>,
}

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
                "refusing to listen on non-loopback address {addr} without --allow-remote; bind 127.0.0.1 and forward the port (ssh -L) instead"
            ));
        }
        eprintln!(
            "[blender-agent-mcp] WARNING: listening on non-loopback {addr}: anyone who can reach it and has the token controls Blender (python.exec included); traffic is plain HTTP"
        );
    }

    let owner_options = session_client_options(&session);
    let owner = SessionClient::new(owner_options.clone());
    let (token, source) = resolve_token(&options, owner.runtime_root(), &session)?;

    let listener =
        TcpListener::bind(addr).map_err(|error| format!("cannot listen on {addr}: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| format!("cannot read bound address: {error}"))?;

    let mut worker_options = owner_options.clone();
    worker_options.autostart = false;
    let gate = Arc::new(DaemonGate {
        autostart: owner_options.autostart,
        owner: Mutex::new(owner),
        ready: AtomicBool::new(false),
    });
    let shared = Arc::new(Shared {
        token: token.into_bytes(),
        gate,
        worker_options,
        servers: Mutex::new(Vec::new()),
        sessions: Mutex::new(HashMap::new()),
        active: AtomicUsize::new(0),
        shutdown: AtomicBool::new(false),
    });
    // Before any other thread exists, so every thread inherits the mask.
    spawn_signal_waiter(shared.clone(), wake_addr(bound))
        .map_err(|error| format!("cannot install signal handling: {error}"))?;

    let token_file = match &source {
        TokenSource::File(path) | TokenSource::Generated(path) => {
            Value::String(path.display().to_string())
        }
        TokenSource::Env => Value::Null,
    };
    let url = format!("http://{bound}{MCP_PATH}");
    println!(
        "{}",
        json!({"url": url, "session": session, "token_file": token_file, "token_source": source.name()})
    );
    let _ = io::stdout().flush();
    let token_note = match &source {
        TokenSource::Env => format!("token from {TOKEN_ENV}"),
        TokenSource::File(path) | TokenSource::Generated(path) => {
            format!("token in {}", path.display())
        }
    };
    eprintln!(
        "[blender-agent-mcp] MCP Streamable HTTP on {url} for session '{session}'; send 'Authorization: Bearer <token>' ({token_note})"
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

    for mut server in shared.servers.lock().unwrap().drain(..) {
        server.close();
    }
    shared.gate.owner.lock().unwrap().close();
    if let TokenSource::Generated(path) = &source {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared state and the daemon client
// ---------------------------------------------------------------------------

struct Shared {
    token: Vec<u8>,
    gate: Arc<DaemonGate>,
    worker_options: SessionClientOptions,
    /// Idle MCP servers; a request checks one out so calls run concurrently.
    servers: Mutex<Vec<McpServer>>,
    /// Mcp-Session-Id -> last use.
    sessions: Mutex<HashMap<String, Instant>>,
    active: AtomicUsize,
    shutdown: AtomicBool,
}

impl Shared {
    fn checkout(&self) -> McpServer {
        if let Some(server) = self.servers.lock().unwrap().pop() {
            return server;
        }
        let client = PooledClient {
            inner: SessionClient::new(self.worker_options.clone()),
            gate: self.gate.clone(),
        };
        McpServer::new(Box::new(client))
    }

    fn checkin(&self, mut server: McpServer) {
        server.set_progress_sink(None);
        self.servers.lock().unwrap().push(server);
    }

    fn open_session(&self) -> io::Result<String> {
        let id = random_hex(16)?;
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, seen)| **seen)
                .map(|(id, _)| id.clone())
        {
            sessions.remove(&oldest);
        }
        sessions.insert(id.clone(), Instant::now());
        Ok(id)
    }

    fn touch_session(&self, id: &str) -> bool {
        match self.sessions.lock().unwrap().get_mut(id) {
            Some(seen) => {
                *seen = Instant::now();
                true
            }
            None => false,
        }
    }
}

/// Starts or attaches the session daemon once, through one owner client, so
/// pooled clients never race to auto-start it and only the owner shuts down a
/// daemon it started.
struct DaemonGate {
    autostart: bool,
    owner: Mutex<SessionClient>,
    ready: AtomicBool,
}

impl DaemonGate {
    fn ensure(&self) -> Result<(), ClientError> {
        if !self.autostart || self.ready.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut owner = self.owner.lock().unwrap();
        if !self.ready.load(Ordering::SeqCst) {
            owner.call("session.ping", json!({}))?;
            self.ready.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

struct PooledClient {
    inner: SessionClient,
    gate: Arc<DaemonGate>,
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
        self.gate.ensure()?;
        let result = self.inner.call_streaming(cmd, params, progress);
        if let Err(error) = &result
            && error.code == CODE_CONNECTION_ERROR
        {
            // The daemon went away: let the next call start or attach again.
            self.gate.ready.store(false, Ordering::SeqCst);
        }
        result
    }

    fn close(&mut self) {
        self.inner.close();
    }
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
                Some(id) if shared.sessions.lock().unwrap().remove(id).is_some() => 204,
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
    let session = if initialize {
        shared.open_session()?
    } else {
        match head.header("mcp-session-id") {
            None => {
                let message = "missing Mcp-Session-Id header; send initialize first";
                respond_error(writer, 400, message, &[], true)?;
                return Ok(true);
            }
            Some(id) if !shared.touch_session(id) => {
                let message = "unknown or expired Mcp-Session-Id; send initialize again";
                respond_error(writer, 404, message, &[], true)?;
                return Ok(true);
            }
            Some(id) => id.to_string(),
        }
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
    let mut server = shared.checkout();
    if accepts_sse {
        let sink = sse.clone();
        server.set_progress_sink(Some(Box::new(move |notification| {
            sink.lock().unwrap().send(&notification);
        })));
    }
    let response = server.handle_message(message);
    shared.checkin(server);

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
