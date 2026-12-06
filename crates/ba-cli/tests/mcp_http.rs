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

fn start_fake_daemon(dir: &Path) -> PathBuf {
    let socket = dir.join("fake.sock");
    let listener = UnixListener::bind(&socket).expect("bind fake daemon");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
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
                        "session.ping" => json!({"pong": true, "session_id": "fake"}),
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
    fn start(runtime: &Path, session: &str, env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        command
            .args(["mcp", "--listen", "127.0.0.1:0", "--session", session])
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

fn tool_text(reply: &Value) -> Value {
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    serde_json::from_str(text).unwrap()
}

/// initialize + notifications/initialized; returns the Mcp-Session-Id.
fn handshake(conn: &mut Conn, auth: &str) -> String {
    let init = conn.send(
        "POST",
        &[
            ("Authorization", auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &rpc(
            1,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
        ),
    );
    assert_eq!(init.status, 200, "{init:?}");
    assert_eq!(init.json()["result"]["protocolVersion"], "2025-06-18");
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
    session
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
    let socket = start_fake_daemon(dir.path());
    let socket_env = socket.display().to_string();
    let server = Server::start(
        dir.path(),
        "http-fake",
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

    let session = handshake(&mut conn, &auth);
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
    let http_tools = list.json()["result"].clone();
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
    let server = Server::start(dir.path(), &session, &[]);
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
