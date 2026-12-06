//! 'ba mcp --listen': MCP Streamable HTTP transport end to end.
//!
//! The first test runs the real binary against an in-process fake daemon
//! (BLENDER_AGENT_SOCKET), so it needs no Blender: handshake, tools/list (equal
//! to stdio's), tools/call, progress over SSE, auth, limits, sessions, stdio
//! unchanged and clean shutdown. The second auto-starts a real GPU-free daemon
//! in an isolated runtime dir and renders one tiny CPU Cycles frame in the
//! background, then streams job.wait progress.

use ba_protocol::{ProgressEvent, Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = PathBuf::from("/tmp").join(format!(
            "ba-mcp-http-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Fake daemon: answers session.ping, accepts background jobs and streams two
// ProgressEvents before a job.wait response.
// ---------------------------------------------------------------------------

/// session.ping reports `name` as session_id, like a daemon of that session.
fn start_fake_daemon(dir: &Path, name: &str) -> PathBuf {
    let socket = dir.join(format!("{name}.sock"));
    let listener = UnixListener::bind(&socket).expect("bind fake daemon");
    let name = name.to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let name = name.clone();
            std::thread::spawn(move || {
                while let Ok(Some(request)) = read_frame::<_, Request>(&mut stream) {
                    if request.cmd == "job.wait" && request.params["stream_progress"] == json!(true)
                    {
                        for done in 1..=2 {
                            let event = ProgressEvent::new("job-1", done, done, 2, "rendering");
                            write_frame(&mut stream, &event).unwrap();
                        }
                    }
                    let result = match request.cmd.as_str() {
                        "session.ping" => json!({"pong": true, "session_id": name}),
                        "job.wait" => json!({"job_id": "job-1", "state": "succeeded"}),
                        _ if request.params["background"] == json!(true) => {
                            json!({"accepted": true, "job_id": "job-1", "state": "queued"})
                        }
                        _ => json!({"cmd": request.cmd}),
                    };
                    let response = Response::ok(request.id.clone(), result, 0.01);
                    if write_frame(&mut stream, &response).is_err() {
                        return;
                    }
                }
            });
        }
    });
    socket
}

// ---------------------------------------------------------------------------
// Server process and a tiny HTTP/1.1 client
// ---------------------------------------------------------------------------

struct Server {
    child: Child,
    url_host: String,
    token: String,
    token_file: PathBuf,
}

impl Server {
    fn start(runtime: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        command
            .args(["mcp", "--listen", "127.0.0.1:0"])
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("BLENDER_AGENT_RUNTIME_DIR", runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn ba mcp --listen");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .expect("read the listen line");
        let info: Value =
            serde_json::from_str(&line).unwrap_or_else(|_| panic!("listen line is JSON: {line:?}"));
        let url = info["url"].as_str().expect("url").to_string();
        assert!(
            url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp"),
            "{url}"
        );
        assert_eq!(info["token_source"], "generated");
        let token_file = PathBuf::from(info["token_file"].as_str().expect("token_file"));
        let mode = std::fs::metadata(&token_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "token file mode");
        let token = std::fs::read_to_string(&token_file)
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(token.len(), 64);
        let url_host = url
            .trim_start_matches("http://")
            .trim_end_matches("/mcp")
            .to_string();
        Self {
            child,
            url_host,
            token,
            token_file,
        }
    }

    fn connect(&self) -> Conn {
        let stream = TcpStream::connect(&self.url_host).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        Conn {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
        }
    }

    /// SIGTERM, then wait for a clean exit.
    fn stop(mut self) -> i32 {
        let pid = self.child.id().to_string();
        Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(
                Instant::now() < deadline,
                "ba mcp --listen did not exit on SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Conn {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("JSON body: {}", String::from_utf8_lossy(&self.body)))
    }

    /// The data payloads of an event-stream body.
    fn events(&self) -> Vec<Value> {
        String::from_utf8_lossy(&self.body)
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }
}

impl Conn {
    fn send(&mut self, method: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut out = format!("{method} /mcp HTTP/1.1\r\nHost: localhost\r\n");
        for (name, value) in headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        if !body.is_empty() || method == "POST" {
            out.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(body);
        // The server may answer and close before reading a rejected body.
        let _ = self.stream.write_all(&bytes);
        self.read_reply()
    }

    fn read_reply(&mut self) -> Reply {
        let mut line = String::new();
        self.reader.read_line(&mut line).expect("status line");
        let status: u16 = line.split(' ').nth(1).expect("status").parse().unwrap();
        let mut headers = Vec::new();
        loop {
            line.clear();
            self.reader.read_line(&mut line).unwrap();
            let text = line.trim_end();
            if text.is_empty() {
                break;
            }
            let (name, value) = text.split_once(':').unwrap();
            headers.push((name.to_string(), value.trim().to_string()));
        }
        let mut reply = Reply {
            status,
            headers,
            body: Vec::new(),
        };
        if reply.header("transfer-encoding") == Some("chunked") {
            loop {
                line.clear();
                self.reader.read_line(&mut line).unwrap();
                let size = usize::from_str_radix(line.trim(), 16).unwrap();
                let mut chunk = vec![0u8; size + 2];
                self.reader.read_exact(&mut chunk).unwrap();
                if size == 0 {
                    break;
                }
                reply.body.extend_from_slice(&chunk[..size]);
            }
        } else if let Some(length) = reply.header("content-length") {
            let mut body = vec![0u8; length.parse().unwrap()];
            self.reader.read_exact(&mut body).unwrap();
            reply.body = body;
        }
        reply
    }
}

fn rpc(id: u64, method: &str, params: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        .unwrap()
}

/// A tool result's structuredContent (results and errors alike).
fn tool_text(reply: &Value) -> Value {
    let structured = &reply["result"]["structuredContent"];
    assert!(structured.is_object(), "structuredContent: {reply}");
    structured.clone()
}

/// initialize + notifications/initialized; returns the Mcp-Session-Id.
fn handshake(conn: &mut Conn, auth: &str) -> String {
    handshake_as(conn, auth, None, "t").0
}

/// Like [`handshake`] with an optional X-Blender-Agent-Session and a client
/// name; also returns the initialize result.
fn handshake_as(
    conn: &mut Conn,
    auth: &str,
    ba_session: Option<&str>,
    client: &str,
) -> (String, Value) {
    let mut headers = vec![
        ("Authorization", auth),
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
    ];
    if let Some(name) = ba_session {
        headers.push(("X-Blender-Agent-Session", name));
    }
    let init = conn.send(
        "POST",
        &headers,
        &rpc(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": client, "version": "1"}}),
        ),
    );
    assert_eq!(init.status, 200, "{init:?}");
    let result = init.json()["result"].clone();
    assert_eq!(result["protocolVersion"], "2025-06-18");
    let session = init
        .header("mcp-session-id")
        .expect("Mcp-Session-Id")
        .to_string();
    assert_eq!(session.len(), 32);
    let note =
        serde_json::to_vec(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .unwrap();
    let ack = conn.send(
        "POST",
        &[
            ("Authorization", auth),
            ("Mcp-Session-Id", &session),
            ("MCP-Protocol-Version", "2025-06-18"),
        ],
        &note,
    );
    assert_eq!(ack.status, 202);
    (session, result)
}

/// tools/call over an MCP session; returns (isError, parsed text payload).
fn call_tool(
    conn: &mut Conn,
    auth: &str,
    session: &str,
    name: &str,
    arguments: Value,
) -> (bool, Value) {
    let reply = conn.send(
        "POST",
        &[("Authorization", auth), ("Mcp-Session-Id", session)],
        &rpc(
            20,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        ),
    );
    assert_eq!(reply.status, 200, "{reply:?}");
    let reply = reply.json();
    (reply["result"]["isError"] == true, tool_text(&reply))
}

fn stdio_tools_list(runtime: &Path, socket: &Path) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ba"))
        .args(["mcp", "--session", "stdio"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("BLENDER_AGENT_RUNTIME_DIR", runtime)
        .env("BLENDER_AGENT_SOCKET", socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = Vec::new();
    for message in [
        rpc(1, "initialize", json!({"protocolVersion": "2025-06-18"})),
        rpc(2, "tools/list", json!({})),
        rpc(
            3,
            "tools/call",
            json!({"name": "session_ping", "arguments": {}}),
        ),
    ] {
        input.extend_from_slice(&message);
        input.push(b'\n');
    }
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "stdio answers one line per request");
    assert_eq!(tool_text(&lines[2])["pong"], true);
    lines[1]["result"].clone()
}

#[test]
fn http_transport_against_fake_daemon() {
    let dir = TempDir::new("fake");
    let socket = start_fake_daemon(dir.path(), "http-fake");
    let socket_env = socket.display().to_string();
    let server = Server::start(
        dir.path(),
        &["--session", "http-fake"],
        &[("BLENDER_AGENT_SOCKET", socket_env.as_str())],
    );
    let auth = format!("Bearer {}", server.token);
    let mut conn = server.connect();

    // Auth is checked on the head alone, before any parsing.
    let missing = server.connect().send("POST", &[], b"not json");
    assert_eq!(missing.status, 401);
    assert_eq!(missing.header("www-authenticate"), Some("Bearer"));
    let wrong = format!("Bearer {}x", &server.token[..63]);
    let wrong = server
        .connect()
        .send("POST", &[("Authorization", &wrong)], b"not json");
    assert_eq!(wrong.status, 401);
    let basic = server
        .connect()
        .send("POST", &[("Authorization", "Basic Zm9vOmJhcg==")], b"{}");
    assert_eq!(basic.status, 401);

    let (session, init) = handshake_as(&mut conn, &auth, None, "t");
    assert_eq!(init["_meta"]["blender-agent/session"], "http-fake");
    assert!(
        init["instructions"]
            .as_str()
            .unwrap()
            .contains("'http-fake'")
    );
    let headers = [
        ("Authorization", auth.as_str()),
        ("Mcp-Session-Id", session.as_str()),
        ("MCP-Protocol-Version", "2025-06-18"),
        ("Accept", "application/json, text/event-stream"),
    ];

    // Same tool list as stdio, on the same keep-alive connection.
    let list = conn.send("POST", &headers, &rpc(2, "tools/list", json!({})));
    assert_eq!(list.status, 200);
    assert_eq!(list.header("content-type"), Some("application/json"));
    // Same tools as stdio, both ending with the server-answered ba_session_use.
    let http_tools = list.json()["result"].clone();
    let last = http_tools["tools"].as_array().unwrap().last().unwrap();
    assert_eq!(last["name"], "ba_session_use");
    assert!(http_tools["tools"].as_array().unwrap().len() > 50);
    assert_eq!(
        http_tools,
        stdio_tools_list(dir.path(), &socket),
        "stdio and HTTP tools/list differ"
    );

    let ping = conn.send(
        "POST",
        &headers,
        &rpc(
            3,
            "tools/call",
            json!({"name": "session_ping", "arguments": {}}),
        ),
    );
    assert_eq!(tool_text(&ping.json())["pong"], true);

    let render = conn.send(
        "POST",
        &headers,
        &rpc(
            4,
            "tools/call",
            json!({"name": "render_frame", "arguments": {"background": true}}),
        ),
    );
    let job_id = tool_text(&render.json())["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    // A progressToken plus stream_progress switches the answer to SSE.
    let wait = conn.send(
        "POST",
        &headers,
        &rpc(
            5,
            "tools/call",
            json!({"name": "job_wait", "arguments": {"job_id": job_id, "stream_progress": true}, "_meta": {"progressToken": "w1"}}),
        ),
    );
    assert_eq!(wait.status, 200);
    assert_eq!(wait.header("content-type"), Some("text/event-stream"));
    let events = wait.events();
    assert_eq!(events.len(), 3, "{events:?}");
    for (index, event) in events[..2].iter().enumerate() {
        assert_eq!(event["method"], "notifications/progress");
        assert_eq!(event["params"]["progressToken"], "w1");
        assert_eq!(event["params"]["progress"], index as u64 + 1);
        let progress: Value =
            serde_json::from_str(event["params"]["message"].as_str().unwrap()).unwrap();
        assert_eq!(progress["frames_done"], index as u64 + 1);
    }
    assert_eq!(events[2]["id"], 5);
    assert_eq!(tool_text(&events[2])["state"], "succeeded");

    // Without a progressToken the same call answers plain JSON.
    let plain = conn.send(
        "POST",
        &headers,
        &rpc(
            6,
            "tools/call",
            json!({"name": "job_wait", "arguments": {"job_id": "job-1", "stream_progress": true}}),
        ),
    );
    assert_eq!(plain.header("content-type"), Some("application/json"));
    assert_eq!(tool_text(&plain.json())["state"], "succeeded");

    // Limits, sessions, methods.
    let big = vec![b' '; 8 * 1024 * 1024 + 1];
    assert_eq!(server.connect().send("POST", &headers, &big).status, 413);
    let no_session = conn.send("POST", &headers[..1], &rpc(7, "tools/list", json!({})));
    assert_eq!(no_session.status, 400);
    let unknown = [("Authorization", auth.as_str()), ("Mcp-Session-Id", "0123")];
    assert_eq!(
        conn.send("POST", &unknown, &rpc(8, "tools/list", json!({})))
            .status,
        404
    );
    let version = [
        headers[0],
        headers[1],
        ("MCP-Protocol-Version", "1999-01-01"),
    ];
    assert_eq!(
        conn.send("POST", &version, &rpc(9, "tools/list", json!({})))
            .status,
        400
    );
    assert_eq!(conn.send("POST", &headers, b"{nope").status, 400);
    assert_eq!(conn.send("GET", &headers, b"").status, 405);
    let origin = [headers[0], headers[1], ("Origin", "http://evil.example")];
    assert_eq!(
        server
            .connect()
            .send("POST", &origin, &rpc(10, "ping", json!({})))
            .status,
        403
    );
    assert_eq!(conn.send("DELETE", &headers, b"").status, 204);
    assert_eq!(
        conn.send("POST", &headers, &rpc(11, "tools/list", json!({})))
            .status,
        404
    );

    let token_file = server.token_file.clone();
    assert_eq!(server.stop(), 0);
    assert!(
        !token_file.exists(),
        "the generated token file is removed on exit"
    );
}

#[test]
fn http_transport_renders_with_a_real_daemon() {
    let dir = TempDir::new("real");
    let session = format!("r2-mcp-http-test-{}", std::process::id());
    let server = Server::start(dir.path(), &["--session", &session], &[]);
    let auth = format!("Bearer {}", server.token);
    let mut conn = server.connect();
    let session_id = handshake(&mut conn, &auth);
    let headers = [
        ("Authorization", auth.as_str()),
        ("Mcp-Session-Id", session_id.as_str()),
        ("Accept", "application/json, text/event-stream"),
    ];

    let ping = conn.send(
        "POST",
        &headers,
        &rpc(
            2,
            "tools/call",
            json!({"name": "session_ping", "arguments": {}}),
        ),
    );
    let pong = tool_text(&ping.json());
    assert_eq!(pong["pong"], true, "{pong}");
    assert_eq!(pong["session_id"], session.as_str());

    // GPU-free session: a tiny CPU Cycles still as a background job.
    let out = dir.path().join("frame.png");
    let render = conn.send(
        "POST",
        &headers,
        &rpc(
            3,
            "tools/call",
            json!({"name": "render_frame", "arguments": {"background": true, "engine": "CYCLES",
                "samples": 1, "width": 32, "height": 32, "path": out}}),
        ),
    );
    let accepted = tool_text(&render.json());
    let job_id = accepted["job_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{accepted}"));

    let wait = conn.send(
        "POST",
        &headers,
        &rpc(
            4,
            "tools/call",
            json!({"name": "job_wait", "arguments": {"job_id": job_id, "stream_progress": true,
                "timeout_ms": 120000}, "_meta": {"progressToken": 7}}),
        ),
    );
    assert_eq!(wait.status, 200);
    let final_reply = if wait.header("content-type") == Some("text/event-stream") {
        let events = wait.events();
        assert!(events.len() >= 2, "{events:?}");
        assert!(
            events[..events.len() - 1]
                .iter()
                .all(|event| event["method"] == "notifications/progress"
                    && event["params"]["progressToken"] == 7)
        );
        events.last().unwrap().clone()
    } else {
        wait.json()
    };
    let job = tool_text(&final_reply);
    assert_eq!(job["state"], "succeeded", "{job}");
    assert!(out.exists(), "render wrote {}", out.display());

    // Shutting down the server shuts down the daemon it auto-started.
    assert_eq!(daemon_status(dir.path(), &session)["running"], true);
    assert_eq!(server.stop(), 0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while daemon_status(dir.path(), &session)["running"] == true {
        assert!(
            Instant::now() < deadline,
            "auto-started daemon still running"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn daemon_status(runtime: &Path, session: &str) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_ba"))
        .args(["daemon", "status", "--session", session])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("BLENDER_AGENT_RUNTIME_DIR", runtime)
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}
/// Register a fake daemon as the running daemon of session `name`.
fn register_fake_session(runtime: &Path, name: &str) {
    let socket = start_fake_daemon(runtime, name);
    let sessions = runtime.join("blender-agent").join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let record = json!({"socket_path": socket});
    std::fs::write(sessions.join(format!("{name}.json")), record.to_string()).unwrap();
}

/// Retry `call` until it stops failing with SESSION_LIMIT (a released session
/// is stopped in the background).
fn call_until_admitted(conn: &mut Conn, auth: &str, session: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (is_error, payload) = call_tool(conn, auth, session, "session_ping", json!({}));
        if !is_error {
            return payload;
        }
        assert_eq!(payload["code"], "SESSION_LIMIT", "{payload}");
        assert!(
            Instant::now() < deadline,
            "session never admitted: {payload}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn http_sessions_bind_per_mcp_session_against_fake_daemons() {
    let dir = TempDir::new("bind");
    for name in ["http-def", "alpha", "beta"] {
        register_fake_session(dir.path(), name);
    }
    let server = Server::start(
        dir.path(),
        &["--session", "http-def", "--max-sessions", "2"],
        &[
            ("BLENDER_AGENT_MCP_AUTOSTART", "0"),
            ("BLENDER_AGENT_IDLE_SHUTDOWN_SECS", "0"),
        ],
    );
    let auth = format!("Bearer {}", server.token);
    let mut conn = server.connect();
    let ping =
        |conn: &mut Conn, session: &str| call_tool(conn, &auth, session, "session_ping", json!({}));

    // The header binds an MCP session; without it the fixed --session applies.
    let (a, init_a) = handshake_as(&mut conn, &auth, Some("alpha"), "agent-a");
    assert_eq!(init_a["_meta"]["blender-agent/session"], "alpha");
    assert_eq!(ping(&mut conn, &a).1["session_id"], "alpha");
    let (b, init_b) = handshake_as(&mut conn, &auth, None, "agent-b");
    assert_eq!(init_b["_meta"]["blender-agent/session"], "http-def");
    assert_eq!(ping(&mut conn, &b).1["session_id"], "http-def");

    // A third session is over --max-sessions 2 until one is released.
    let (c, _) = handshake_as(&mut conn, &auth, Some("beta"), "agent-c");
    let (is_error, limit) = ping(&mut conn, &c);
    assert!(is_error);
    assert_eq!(limit["code"], "SESSION_LIMIT", "{limit}");
    assert!(
        limit["fix_hint"]
            .as_str()
            .unwrap()
            .contains("ba_session_use")
    );

    // ba_session_use reports and switches the binding of this MCP session only.
    let (_, current) = call_tool(&mut conn, &auth, &c, "ba_session_use", json!({}));
    assert_eq!(current, json!({"session": "beta"}));
    let (_, switched) = call_tool(
        &mut conn,
        &auth,
        &c,
        "ba_session_use",
        json!({"name": "alpha"}),
    );
    assert_eq!(switched, json!({"session": "alpha", "previous": "beta"}));
    assert_eq!(ping(&mut conn, &c).1["session_id"], "alpha");
    assert_eq!(ping(&mut conn, &b).1["session_id"], "http-def");
    let (is_error, bad) = call_tool(
        &mut conn,
        &auth,
        &c,
        "ba_session_use",
        json!({"name": "../x"}),
    );
    assert!(is_error);
    assert_eq!(bad["code"], "VALIDATION_ERROR");

    let invalid = conn.send(
        "POST",
        &[
            ("Authorization", auth.as_str()),
            ("X-Blender-Agent-Session", "no spaces"),
        ],
        &rpc(1, "initialize", json!({"protocolVersion": "2025-06-18"})),
    );
    assert_eq!(invalid.status, 400);
    assert!(
        invalid.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid session name")
    );

    // Ending both MCP sessions on alpha releases it, which frees a slot.
    let end = |conn: &mut Conn, session: &str| {
        conn.send(
            "DELETE",
            &[
                ("Authorization", auth.as_str()),
                ("Mcp-Session-Id", session),
            ],
            b"",
        )
        .status
    };
    assert_eq!(end(&mut conn, &a), 204);
    assert_eq!(end(&mut conn, &c), 204);
    let (d, _) = handshake_as(&mut conn, &auth, Some("beta"), "agent-d");
    assert_eq!(
        call_until_admitted(&mut conn, &auth, &d)["session_id"],
        "beta"
    );
    assert_eq!(server.stop(), 0);
}

/// stdio answers ba_session_use too: one binding for the whole process, switched to another
/// session's daemon (attached or started like the default) and back.
#[test]
fn stdio_session_use_switches_this_process() {
    let dir = TempDir::new("stdio-use");
    for name in ["stdio-a", "stdio-b"] {
        register_fake_session(dir.path(), name);
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_ba"))
        .args(["mcp", "--session", "stdio-a"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("BLENDER_AGENT_RUNTIME_DIR", dir.path())
        .env("BLENDER_AGENT_MCP_AUTOSTART", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let call = |id: u64, name: &str, arguments: Value| {
        rpc(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
    };
    let mut input = Vec::new();
    for message in [
        rpc(1, "initialize", json!({"protocolVersion": "2025-06-18"})),
        call(2, "session_ping", json!({})),
        call(3, "ba_session_use", json!({})),
        call(4, "ba_session_use", json!({"name": "stdio-b"})),
        call(5, "session_ping", json!({})),
        call(6, "ba_session_use", json!({"name": "stdio-a"})),
        call(7, "session_ping", json!({})),
        call(8, "ba_session_use", json!({"name": "../x"})),
    ] {
        input.extend_from_slice(&message);
        input.push(b'\n');
    }
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 8, "{lines:?}");
    assert!(
        lines[0]["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("session 'stdio-a'; ba_session_use")
    );
    assert_eq!(tool_text(&lines[1])["session_id"], "stdio-a");
    assert_eq!(tool_text(&lines[2]), json!({"session": "stdio-a"}));
    assert_eq!(
        tool_text(&lines[3]),
        json!({"session": "stdio-b", "previous": "stdio-a"})
    );
    assert_eq!(tool_text(&lines[4])["session_id"], "stdio-b");
    assert_eq!(
        tool_text(&lines[5]),
        json!({"session": "stdio-a", "previous": "stdio-b"})
    );
    assert_eq!(tool_text(&lines[6])["session_id"], "stdio-a");
    assert_eq!(lines[7]["result"]["isError"], true);
    assert_eq!(tool_text(&lines[7])["code"], "VALIDATION_ERROR");
}

/// `--no-output-schema` leaves every outputSchema (ba_session_use's too) out of the
/// HTTP tools/list; results keep structuredContent.
#[test]
fn http_no_output_schema() {
    let dir = TempDir::new("noout");
    let socket = start_fake_daemon(dir.path(), "http-noout");
    let socket_env = socket.display().to_string();
    let server = Server::start(
        dir.path(),
        &["--session", "http-noout", "--no-output-schema"],
        &[("BLENDER_AGENT_SOCKET", socket_env.as_str())],
    );
    let auth = format!("Bearer {}", server.token);
    let mut conn = server.connect();
    let (session, _) = handshake_as(&mut conn, &auth, None, "t");
    let headers = [
        ("Authorization", auth.as_str()),
        ("Mcp-Session-Id", session.as_str()),
    ];
    let list = conn
        .send("POST", &headers, &rpc(2, "tools/list", json!({})))
        .json();
    let tools = list["result"]["tools"].as_array().expect("tools");
    assert!(tools.iter().any(|tool| tool["name"] == "ba_session_use"));
    assert!(
        tools.iter().all(|tool| tool.get("outputSchema").is_none()),
        "{list}"
    );
    let (is_error, ping) = call_tool(&mut conn, &auth, &session, "session_ping", json!({}));
    assert!(!is_error && ping["pong"] == true, "{ping}");
    assert_eq!(server.stop(), 0);
}

#[test]
fn http_idle_sessions_free_their_slot() {
    let dir = TempDir::new("idle");
    for name in ["alpha", "beta"] {
        register_fake_session(dir.path(), name);
    }
    let server = Server::start(
        dir.path(),
        &["--session-per-client", "--max-sessions", "1"],
        &[
            ("BLENDER_AGENT_MCP_AUTOSTART", "0"),
            ("BLENDER_AGENT_IDLE_SHUTDOWN_SECS", "1"),
        ],
    );
    let auth = format!("Bearer {}", server.token);
    let mut conn = server.connect();
    let (a, _) = handshake_as(&mut conn, &auth, Some("alpha"), "a");
    let (b, _) = handshake_as(&mut conn, &auth, Some("beta"), "b");
    assert_eq!(
        call_tool(&mut conn, &auth, &a, "session_ping", json!({})).1["session_id"],
        "alpha"
    );
    // alpha holds the only slot until it has been idle for idle_shutdown_secs.
    assert_eq!(
        call_tool(&mut conn, &auth, &b, "session_ping", json!({})).1["code"],
        "SESSION_LIMIT"
    );
    assert_eq!(
        call_until_admitted(&mut conn, &auth, &b)["session_id"],
        "beta"
    );
    assert_eq!(server.stop(), 0);
}

#[test]
fn http_session_per_client_with_real_daemons() {
    let dir = TempDir::new("perclient");
    let prefix = format!("r2t{}", std::process::id());
    let server = Server::start(
        dir.path(),
        &[
            "--session-per-client",
            "--session",
            &prefix,
            "--max-sessions",
            "1",
        ],
        &[],
    );
    let auth = format!("Bearer {}", server.token);
    let mut conn = server.connect();

    // Named <prefix>-<clientInfo.name, sanitized>-<6 hex>; ping reports it.
    let (a, init_a) = handshake_as(&mut conn, &auth, None, "Test Client/A");
    let name_a = init_a["_meta"]["blender-agent/session"]
        .as_str()
        .unwrap()
        .to_string();
    let pattern = format!("{prefix}-test-client-a-");
    assert!(
        name_a.starts_with(&pattern) && name_a.len() == pattern.len() + 6,
        "{name_a}"
    );
    let (_, pong) = call_tool(&mut conn, &auth, &a, "session_ping", json!({}));
    assert_eq!(pong["session_id"], name_a.as_str(), "{pong}");
    assert_eq!(daemon_status(dir.path(), &name_a)["running"], true);

    // A second client gets its own session, over the limit while A runs.
    let (b, init_b) = handshake_as(&mut conn, &auth, None, "Test Client/B");
    let name_b = init_b["_meta"]["blender-agent/session"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(name_a, name_b);
    let (is_error, limit) = call_tool(&mut conn, &auth, &b, "session_ping", json!({}));
    assert!(is_error && limit["code"] == "SESSION_LIMIT", "{limit}");

    // Ending A stops its auto-started daemon; then B starts its own.
    let deleted = conn.send(
        "DELETE",
        &[("Authorization", auth.as_str()), ("Mcp-Session-Id", &a)],
        b"",
    );
    assert_eq!(deleted.status, 204);
    assert_eq!(
        call_until_admitted(&mut conn, &auth, &b)["session_id"],
        name_b.as_str()
    );
    assert_eq!(daemon_status(dir.path(), &name_a)["running"], false);
    // Its record is removed too (in the background, right after the stop).
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let listed = Command::new(env!("CARGO_BIN_EXE_ba"))
            .args(["daemon", "list"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("BLENDER_AGENT_RUNTIME_DIR", dir.path())
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
        if !listed.contains(&name_a) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "stopped session still listed: {listed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(server.stop(), 0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while daemon_status(dir.path(), &name_b)["running"] == true {
        assert!(
            Instant::now() < deadline,
            "per-client daemon still running after shutdown"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
