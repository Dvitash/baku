//! Regression test for fresh-connection and full CLI process latency against a
//! real warm GPU-free `ba-daemon`.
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
    let daemon_pid = daemon.pid();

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
        let sessions_dir = rt_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).expect("mkdir sessions");
        let rec = json!({
            "session_id": "lat-test",
            "pid": daemon_pid,
            "socket_path": sock_path.to_string_lossy(),
            "token": token,
            "started_at": 0.0,
            "log_file": rt_dir.join("lat.log").to_string_lossy(),
        });
        std::fs::write(sessions_dir.join("lat-test.json"), rec.to_string()).expect("write rec");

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
