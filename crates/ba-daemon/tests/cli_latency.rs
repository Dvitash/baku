//! Regression tests for the `ba` CLI process against a real warm GPU-free
//! `ba-daemon`: fresh-connection and full CLI latency, and background jobs
//! submitted through the CLI and `ba mcp`.
//!
//! Catches polling/sleep regressions in the daemon accept loop or extra
//! pre-flight socket pings in the CLI (previously ~30 ms per invocation).

use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) * 0.5
    } else {
        values[mid]
    }
}

fn find_ba_cli(daemon_bin: &std::path::Path) -> Option<PathBuf> {
    if let Some(dir) = daemon_bin.parent() {
        let sibling = dir.join("ba");
        if sibling.is_file() {
            return Some(sibling);
        }
        if let Some(parent) = dir.parent() {
            let up = parent.join("ba");
            if up.is_file() {
                return Some(up);
            }
        }
    }
    None
}

/// A real ba-daemon owned by one test. `Drop` stops it by PID and removes its
/// runtime dir, so a failed assertion or a panic cannot leave the daemon (and
/// its engine) running. `--idle-shutdown 60` is a backstop in case the test
/// process is killed before `Drop` can run.
struct DaemonGuard {
    child: Option<Child>,
    root: PathBuf,
    socket: PathBuf,
    token: String,
}

impl DaemonGuard {
    fn start(tag: &str) -> Self {
        let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
        let root =
            std::env::temp_dir().join(format!("ba-cli-latency-{tag}-{}", std::process::id()));
        let rt_dir = root.join("blender-agent");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&rt_dir).expect("mkdir runtime dir");
        let socket = rt_dir.join("lat.sock");
        let token = "lat-test-token".to_string();

        let child = Command::new(&daemon_bin)
            .args([
                "--socket",
                socket.to_str().unwrap(),
                "--session",
                "lat-test",
                "--idle-shutdown",
                "60",
            ])
            .env("BLENDER_AGENT_TOKEN", &token)
            .env("BLENDER_AGENT_GPU", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ba-daemon");

        // Own the child before the READY assertion so a failed boot is killed too.
        let mut guard = Self {
            child: Some(child),
            root,
            socket,
            token,
        };
        {
            use std::io::{BufRead, BufReader};
            let stdout = guard.child().stdout.take().expect("stdout");
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read READY");
            assert!(
                line.starts_with("READY "),
                "expected READY line from ba-daemon, got: {line:?}"
            );
        }
        guard
    }

    fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("daemon child")
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("daemon child").id()
    }

    fn runtime_dir(&self) -> PathBuf {
        self.root.join("blender-agent")
    }

    fn socket(&self) -> &Path {
        &self.socket
    }

    fn token(&self) -> &str {
        &self.token
    }

    /// Record the daemon as session "lat-test" so `ba --session lat-test` finds it.
    fn write_session_record(&self) {
        let rt_dir = self.runtime_dir();
        let sessions_dir = rt_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
        let rec = json!({
            "session_id": "lat-test",
            "pid": self.pid(),
            "socket_path": self.socket.to_string_lossy(),
            "token": self.token,
            "started_at": 0.0,
            "log_file": rt_dir.join("lat.log").to_string_lossy(),
        });
        std::fs::write(sessions_dir.join("lat-test.json"), rec.to_string()).expect("write rec");
    }

    /// Wait for a daemon that was shut down cleanly (session.shutdown).
    fn wait(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.wait();
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            // Reap with a bound instead of `wait()` so a daemon that ignores
            // the kill can never hang the test suite.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            let _ = std::fs::remove_dir_all(
                ba_protocol::shm_base_dir().join(format!("lat-test-{pid}")),
            );
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn fresh_connection_and_cli_process_ping_have_no_poll_delay() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let mut daemon = DaemonGuard::start("fresh");
    let rt_dir = daemon.runtime_dir();
    let sock_path = daemon.socket().to_path_buf();
    let token = daemon.token().to_string();

    // 1. Fresh Unix-socket connect + session.ping + close (no connection reuse).
    let req = Request {
        id: Some("lat".into()),
        cmd: "session.ping".into(),
        params: json!({}),
        token: Some(token.clone()),
        gpu_admitted: false,
    };
    // Warm up 2 connections.
    for _ in 0..2 {
        let mut s = UnixStream::connect(&sock_path).expect("warmup connect");
        write_frame(&mut s, &req).expect("warmup write");
        let resp: Response = read_frame(&mut s).expect("warmup read").expect("frame");
        assert!(resp.ok, "warmup ping failed: {resp:?}");
    }

    let mut fresh_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t = Instant::now();
        let mut s = UnixStream::connect(&sock_path).expect("connect");
        write_frame(&mut s, &req).expect("write");
        let resp: Response = read_frame(&mut s).expect("read").expect("frame");
        drop(s);
        assert!(resp.ok);
        fresh_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let fresh_med = median(fresh_ms);
    let fresh_limit = if cfg!(debug_assertions) { 3.0 } else { 1.0 };
    assert!(
        fresh_med <= fresh_limit,
        "fresh socket connect + session.ping + close median {fresh_med:.3} ms exceeded {fresh_limit:.1} ms (poll sleep regression?)"
    );

    // 2. Full CLI process path (spawn `ba`, connect, session.ping, exit) if `ba` binary is built.
    if let Some(ba_bin) = find_ba_cli(&daemon_bin) {
        // Also create a session record so --session fast path is exercised too.
        daemon.write_session_record();

        for mode in ["session", "socket"] {
            for _ in 0..2 {
                let mut cmd = Command::new(&ba_bin);
                if mode == "session" {
                    cmd.args(["--session", "lat-test", "session.ping"]);
                } else {
                    cmd.args([
                        "--socket",
                        sock_path.to_str().unwrap(),
                        "--no-start",
                        "session.ping",
                    ]);
                }
                let out = cmd
                    .env("BLENDER_AGENT_RUNTIME_DIR", &rt_dir)
                    .output()
                    .expect("warmup ba");
                assert!(out.status.success(), "ba warmup failed ({mode}): {:?}", out);
            }

            let mut cli_ms = Vec::with_capacity(15);
            for _ in 0..15 {
                let t = Instant::now();
                let mut cmd = Command::new(&ba_bin);
                if mode == "session" {
                    cmd.args(["--session", "lat-test", "session.ping"]);
                } else {
                    cmd.args([
                        "--socket",
                        sock_path.to_str().unwrap(),
                        "--no-start",
                        "session.ping",
                    ]);
                }
                let out = cmd
                    .env("BLENDER_AGENT_RUNTIME_DIR", &rt_dir)
                    .output()
                    .expect("run ba");
                assert!(out.status.success(), "ba failed ({mode}): {:?}", out);
                let parsed: Value = serde_json::from_slice(&out.stdout).expect("json stdout");
                assert_eq!(parsed["pong"], true);
                cli_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            let cli_med = median(cli_ms);
            let cli_limit = if cfg!(debug_assertions) { 8.0 } else { 1.5 };
            assert!(
                cli_med <= cli_limit,
                "full CLI process path ({mode}) median {cli_med:.3} ms exceeded {cli_limit:.1} ms"
            );
            eprintln!(
                "CLI_LATENCY mode={mode} fresh_conn_ms={fresh_med:.3} cli_proc_ms={cli_med:.3}"
            );
        }
    }

    // Cleanly shut down the daemon; Drop kills it if this never ran.
    let shut = Request {
        id: Some("shut".into()),
        cmd: "session.shutdown".into(),
        params: json!({}),
        token: Some(token),
        gpu_admitted: false,
    };
    if let Ok(mut s) = UnixStream::connect(&sock_path) {
        let _ = write_frame(&mut s, &shut);
        let _ = read_frame::<_, Response>(&mut s);
    }
    daemon.wait();
}

#[test]
fn a_panicking_test_stops_its_daemon() {
    // Regression: the daemon (started with --idle-shutdown 0) used to outlive
    // the test process whenever an assertion failed before the clean shutdown.
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    let observed = Arc::new(AtomicU32::new(0));
    let slot = Arc::clone(&observed);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let daemon = DaemonGuard::start("panic");
        slot.store(daemon.pid(), Ordering::SeqCst);
        panic!("forced panic: the guard must still stop the daemon");
    }));
    assert!(result.is_err(), "the closure must panic");

    let pid = observed.load(Ordering::SeqCst);
    assert!(pid > 0, "the daemon pid was never recorded");
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && proc_dir.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !proc_dir.exists(),
        "ba-daemon {pid} survived a panicking test"
    );
}

/// Run `ba --session lat-test <args>` against the guard's daemon.
fn ba_json(ba_bin: &Path, daemon: &DaemonGuard, args: &[&str]) -> (i32, Value) {
    let out = Command::new(ba_bin)
        .args(["--session", "lat-test", "--no-start"])
        .args(args)
        .env("BLENDER_AGENT_RUNTIME_DIR", daemon.runtime_dir())
        .stdin(Stdio::null())
        .output()
        .expect("run ba");
    let text = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    let value = serde_json::from_slice(text)
        .unwrap_or_else(|e| panic!("ba {args:?}: non-JSON output ({e}): {out:?}"));
    (out.status.code().unwrap_or(-1), value)
}

#[test]
fn cli_and_mcp_submit_background_jobs() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let Some(ba_bin) = find_ba_cli(&daemon_bin) else {
        eprintln!("skipping: the ba binary is not built next to ba-daemon");
        return;
    };
    let daemon = DaemonGuard::start("jobs");
    daemon.write_session_record();

    // --json form and typed flags both submit a job instead of failing local validation.
    let (code, queued) = ba_json(
        &ba_bin,
        &daemon,
        &[
            "scene.inspect",
            "--json",
            r#"{"background": true, "job_name": "cli-bg"}"#,
        ],
    );
    assert_eq!(code, 0, "{queued}");
    assert_eq!(queued["state"], "queued", "{queued}");
    let job_id = queued["job_id"].as_str().expect("job_id").to_string();
    let (code, flagged) = ba_json(
        &ba_bin,
        &daemon,
        &["scene.inspect", "--background", "--priority", "high"],
    );
    assert_eq!(code, 0, "{flagged}");
    assert_eq!(flagged["priority_label"], "high", "{flagged}");

    let wait = json!({"job_id": job_id, "timeout_ms": 60000}).to_string();
    let (code, done) = ba_json(&ba_bin, &daemon, &["job.wait", "--json", &wait]);
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["timed_out"], false, "{done}");
    assert_eq!(done["name"], "cli-bg", "{done}");
    assert_eq!(done["params"], json!({}), "job keys are stripped: {done}");
    assert!(done["result"]["objects"].is_array(), "{done}");

    // Synchronous calls may carry background=false; wrong types fail locally.
    let (code, sync) = ba_json(
        &ba_bin,
        &daemon,
        &["scene.inspect", "--json", r#"{"background": false}"#],
    );
    assert_eq!(code, 0, "{sync}");
    assert!(sync["objects"].is_array(), "{sync}");
    let (code, bad) = ba_json(
        &ba_bin,
        &daemon,
        &["scene.inspect", "--json", r#"{"background": "yes"}"#],
    );
    assert_eq!(code, 2, "{bad}");
    assert_eq!(bad["error"]["code"], "VALIDATION_ERROR", "{bad}");

    // The daemon itself rejects a mistyped job key instead of running it synchronously.
    let req = Request {
        id: Some("bad".into()),
        cmd: "scene.inspect".into(),
        params: json!({"background": true, "priority": "soon"}),
        token: Some(daemon.token().to_string()),
        gpu_admitted: false,
    };
    let mut s = UnixStream::connect(daemon.socket()).expect("connect");
    write_frame(&mut s, &req).expect("write");
    let resp: Response = read_frame(&mut s).expect("read").expect("frame");
    assert!(!resp.ok, "{resp:?}");
    let error = resp.error.expect("error body");
    assert_eq!(error.code, ba_protocol::error::ErrorCode::ValidationError);
    assert!(
        error.message.contains("params.priority"),
        "{}",
        error.message
    );

    // MCP: tools/list advertises the job keys on long-running tools, and a background
    // tools/call queues a job on any tool (the daemon validates the full job options).
    let mut mcp = Command::new(&ba_bin)
        .args(["--session", "lat-test", "--no-start", "mcp"])
        .env("BLENDER_AGENT_RUNTIME_DIR", daemon.runtime_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ba mcp");
    {
        use std::io::Write;
        let mut stdin = mcp.stdin.take().expect("mcp stdin");
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "cli-jobs", "version": "0"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "scene_inspect", "arguments": {"background": true, "job_name": "mcp-bg"}}}),
        ] {
            writeln!(stdin, "{message}").expect("write mcp");
        }
    }
    let out = mcp.wait_with_output().expect("ba mcp output");
    let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let by_id = |id: i64| {
        responses
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("no MCP response {id}: {responses:?}"))
    };
    let tools = by_id(2)["result"]["tools"].as_array().expect("tools");
    let schema_of = |name: &str| {
        tools
            .iter()
            .find(|t| t["name"] == name)
            .map(|t| t["inputSchema"].clone())
            .unwrap_or_else(|| panic!("tool {name} missing"))
    };
    for key in ["background", "priority", "job_name"] {
        assert!(
            schema_of("render_sequence")["properties"][key].is_object(),
            "render_sequence inputSchema lacks {key}"
        );
    }
    assert!(schema_of("job_wait")["properties"]["background"].is_null());
    let call = by_id(3);
    assert_ne!(call["result"]["isError"], true, "{call}");
    let text = call["result"]["content"][0]["text"].as_str().expect("text");
    let queued: Value = serde_json::from_str(text).expect("tool result json");
    let wait = json!({"job_id": queued["job_id"], "timeout_ms": 60000}).to_string();
    let (code, done) = ba_json(&ba_bin, &daemon, &["job.wait", "--json", &wait]);
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["name"], "mcp-bg", "{done}");
}

/// One MCP tools/call through `ba mcp` against the guard's daemon; returns the tool result JSON.
fn mcp_call(ba_bin: &Path, daemon: &DaemonGuard, tool: &str, arguments: &Value) -> Value {
    let mut mcp = Command::new(ba_bin)
        .args(["--session", "lat-test", "--no-start", "mcp"])
        .env("BLENDER_AGENT_RUNTIME_DIR", daemon.runtime_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ba mcp");
    {
        use std::io::Write;
        let mut stdin = mcp.stdin.take().expect("mcp stdin");
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fix-hint", "version": "0"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}),
        ] {
            writeln!(stdin, "{message}").expect("write mcp");
        }
    }
    let out = mcp.wait_with_output().expect("ba mcp output");
    let call = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|r| r["id"] == 2)
        .expect("tools/call response");
    assert_ne!(call["result"]["isError"], true, "{call}");
    serde_json::from_str(call["result"]["content"][0]["text"].as_str().expect("text"))
        .expect("tool result json")
}

#[test]
fn invalid_driver_fix_hint_runs_verbatim_from_cli_and_mcp() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let Some(ba_bin) = find_ba_cli(&daemon_bin) else {
        eprintln!("skipping: the ba binary is not built next to ba-daemon");
        return;
    };
    let daemon = DaemonGuard::start("drvfix");
    daemon.write_session_record();
    let build = json!({"code": "o = bpy.data.objects.new('Crate', None)\n\
        bpy.context.scene.collection.objects.link(o)\no['lift'] = 0.5\n\
        d = o.driver_add('location', 2).driver\nd.expression = 'lift'\n\
        v = d.variables.new()\nv.name = 'lift'\nv.targets[0].id = o\nresult = True"});
    let (code, built) = ba_json(
        &ba_bin,
        &daemon,
        &["python.exec", "--json", &build.to_string()],
    );
    assert_eq!(code, 0, "{built}");
    let invalid_hint = || {
        let misspell = json!({"code": "bpy.data.objects['Crate'].animation_data.drivers[0]\
            .driver.variables[0].targets[0].data_path = '[\"lfit\"]'"});
        let (code, out) = ba_json(
            &ba_bin,
            &daemon,
            &["python.exec", "--json", &misspell.to_string()],
        );
        assert_eq!(code, 0, "{out}");
        let (_, report) = ba_json(&ba_bin, &daemon, &["scene.validate"]);
        report["issues"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["code"] == "invalid_driver")
            .unwrap_or_else(|| panic!("no invalid_driver: {report}"))
            .clone()
    };
    let driver_issues = || {
        let (_, report) = ba_json(&ba_bin, &daemon, &["scene.validate"]);
        report["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["code"] == "invalid_driver")
            .count()
    };

    // CLI: the fix's "ba rna.set --json '...'" line, run by a shell exactly as printed.
    let issue = invalid_hint();
    let line = issue["fix"]["cli"].as_str().expect("fix.cli");
    assert!(line.starts_with("ba rna.set --json '"), "{line}");
    let path = format!(
        "{}:{}",
        ba_bin.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new("sh")
        .args(["-c", line])
        .env("PATH", path)
        .env("BLENDER_AGENT_SESSION", "lat-test")
        .env("BLENDER_AGENT_RUNTIME_DIR", daemon.runtime_dir())
        .stdin(Stdio::null())
        .output()
        .expect("run the hint's CLI line");
    assert!(out.status.success(), "{line}: {out:?}");
    let set: Value = serde_json::from_slice(&out.stdout).expect("rna.set JSON");
    assert_eq!(set["value"], "[\"lift\"]", "{set}");
    assert_eq!(set["driver"]["is_valid"], true, "{set}");
    assert_eq!(driver_issues(), 0);

    // MCP: the hint's params object as the rna_set tool's arguments, unchanged; the hint has no
    // CLI quoting and MCP's scene_validate drops fix.cli.
    let issue = invalid_hint();
    let hint = issue["fix_hint"].as_str().unwrap();
    assert!(!hint.contains("--json"), "{hint}");
    let start = hint.find("Send rna.set params ").expect("params") + "Send rna.set params ".len();
    let end = start + hint[start..].find(". Then ").expect("params end");
    let arguments: Value = serde_json::from_str(&hint[start..end]).expect("params JSON");
    let report = mcp_call(&ba_bin, &daemon, "scene_validate", &json!({}));
    let fix = report["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["code"] == "invalid_driver")
        .map(|i| i["fix"].clone())
        .unwrap_or_else(|| panic!("no invalid_driver: {report}"));
    assert_eq!(
        fix,
        json!({"command": "rna.set", "params": arguments}),
        "{report}"
    );
    let set = mcp_call(&ba_bin, &daemon, "rna_set", &arguments);
    assert_eq!(set["driver"]["is_valid"], true, "{set}");
    assert_eq!(driver_issues(), 0);
}

/// A process that exited is gone or a zombie waiting for this test to reap it.
fn exited(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
        })
        .unwrap_or(true)
}

#[test]
fn session_shutdown_returns_after_the_daemon_exited() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let Some(ba_bin) = find_ba_cli(&daemon_bin) else {
        eprintln!("skipping: the ba binary is not built next to ba-daemon");
        return;
    };
    // CLI: no sleep needed before daemon list.
    let daemon = DaemonGuard::start("shutcli");
    daemon.write_session_record();
    let (code, bye) = ba_json(&ba_bin, &daemon, &["session.shutdown"]);
    assert_eq!(code, 0, "{bye}");
    assert_eq!(bye["bye"], true, "{bye}");
    assert_eq!(bye["pid"], daemon.pid(), "{bye}");
    assert_eq!(bye["exited"], true, "{bye}");
    assert!(
        exited(daemon.pid()),
        "daemon still running after session.shutdown returned"
    );
    let (code, list) = ba_json(&ba_bin, &daemon, &["daemon", "list"]);
    assert_eq!(code, 0, "{list}");
    let row = list["sessions"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["session_id"] == "lat-test"))
        .unwrap_or_else(|| panic!("lat-test not listed: {list}"));
    assert_eq!(row["running"], false, "{list}");

    // MCP: the session_shutdown tool waits the same way.
    let daemon = DaemonGuard::start("shutmcp");
    daemon.write_session_record();
    let bye = mcp_call(&ba_bin, &daemon, "session_shutdown", &json!({}));
    assert_eq!(bye["pid"], daemon.pid(), "{bye}");
    assert_eq!(bye["exited"], true, "{bye}");
    assert!(
        exited(daemon.pid()),
        "daemon still running after the MCP call returned"
    );
}

/// One request on the guard's socket.
fn socket_call(daemon: &DaemonGuard, cmd: &str, params: Value) -> Response {
    let req = Request {
        id: Some(cmd.into()),
        cmd: cmd.into(),
        params,
        token: Some(daemon.token().to_string()),
        gpu_admitted: false,
    };
    let mut s = UnixStream::connect(daemon.socket()).expect("connect");
    write_frame(&mut s, &req).expect("write");
    read_frame(&mut s).expect("read").expect("frame")
}

#[test]
fn deprecated_param_names_answer_alike_over_socket_cli_and_mcp() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_ba-daemon"));
    let Some(ba_bin) = find_ba_cli(&daemon_bin) else {
        eprintln!("skipping: the ba binary is not built next to ba-daemon");
        return;
    };
    let daemon = DaemonGuard::start("deprecated");
    daemon.write_session_record();
    for name in ["ViaSocket", "ViaCli", "ViaMcp"] {
        let created = socket_call(
            &daemon,
            "object.create",
            json!({"type": "empty", "name": name}),
        );
        assert!(created.ok, "{created:?}");
    }
    let warning = "'names' is deprecated; pass 'objects' instead.";
    let expected =
        |name: &str| json!({"deleted": [name], "count": 1, "purged": 0, "warnings": [warning]});

    let direct = socket_call(&daemon, "object.delete", json!({"names": ["ViaSocket"]}));
    assert_eq!(direct.result, Some(expected("ViaSocket")), "{direct:?}");
    // Old and canonical name together are ambiguous.
    let both = socket_call(
        &daemon,
        "object.delete",
        json!({"names": ["ViaCli"], "objects": ["ViaCli"]}),
    );
    let error = both.error.expect("both names rejected");
    assert!(
        error.message.contains("pass only 'objects'"),
        "{}",
        error.message
    );

    let (code, cli) = ba_json(
        &ba_bin,
        &daemon,
        &["object.delete", "--names", r#"["ViaCli"]"#],
    );
    assert_eq!(code, 0, "{cli}");
    assert_eq!(cli, expected("ViaCli"));
    let (code, cli_both) = ba_json(
        &ba_bin,
        &daemon,
        &[
            "object.delete",
            "--names",
            r#"["X"]"#,
            "--objects",
            r#"["X"]"#,
        ],
    );
    assert_eq!(code, 2, "{cli_both}");
    assert_eq!(cli_both["error"]["code"], "VALIDATION_ERROR", "{cli_both}");

    let mut mcp = Command::new(&ba_bin)
        .args(["--session", "lat-test", "--no-start", "mcp"])
        .env("BLENDER_AGENT_RUNTIME_DIR", daemon.runtime_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ba mcp");
    {
        use std::io::Write;
        let mut stdin = mcp.stdin.take().expect("mcp stdin");
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "deprecated", "version": "0"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "object_delete", "arguments": {"names": ["ViaMcp"]}}}),
        ] {
            writeln!(stdin, "{message}").expect("write mcp");
        }
    }
    let out = mcp.wait_with_output().expect("ba mcp output");
    let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let by_id = |id: i64| {
        responses
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("no MCP response {id}: {responses:?}"))
    };
    let tools = by_id(2)["result"]["tools"].as_array().expect("tools");
    let delete = tools
        .iter()
        .find(|t| t["name"] == "object_delete")
        .expect("object_delete");
    assert!(delete["inputSchema"]["properties"]["objects"].is_object());
    assert!(
        delete["inputSchema"]["properties"]["names"].is_null(),
        "old names stay hidden"
    );
    let call = by_id(3);
    assert_ne!(call["result"]["isError"], true, "{call}");
    let text = call["result"]["content"][0]["text"].as_str().expect("text");
    let via_mcp: Value = serde_json::from_str(text).expect("tool result json");
    assert_eq!(via_mcp, expected("ViaMcp"));
}
