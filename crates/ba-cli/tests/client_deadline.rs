//! How long the ba CLI waits, against a live GPU-free daemon: a daemon working on a request
//! sends keepalives, so --timeout only fires on a silent daemon and never cuts a long command
//! short; a client that disconnects cancels its command; and session.shutdown of a busy daemon
//! cancels what it runs, so the next command on the session name runs on a fresh daemon.

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A runtime dir of its own; Drop stops every daemon in it and removes it.
struct Runtime(PathBuf);

impl Runtime {
    fn new(tag: &str) -> Self {
        // /tmp: socket paths must fit in 100 bytes (macOS's $TMPDIR alone is 53).
        let dir = Path::new("/tmp").join(format!("ba-deadline-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn command(&self, session: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        command
            .args(["--session", session])
            .args(args)
            .env("BLENDER_AGENT_RUNTIME_DIR", &self.0)
            .env("BLENDER_AGENT_GPU", "0")
            .env_remove("BLENDER_AGENT_TIMEOUT_MS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Start `ba` with `input` on its stdin.
    fn spawn(&self, session: &str, args: &[&str], input: &str) -> Child {
        let mut child = self.command(session, args).spawn().expect("spawn ba");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child
    }

    fn run(&self, session: &str, args: &[&str], input: &str) -> Output {
        finish(self.spawn(session, args, input))
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ba"))
            .args(["daemon", "stop", "--all", "--kill"])
            .env("BLENDER_AGENT_RUNTIME_DIR", &self.0)
            .output();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The output of `child`, which must end within a minute: none of these commands takes more
/// than seconds unless the behaviour under test is broken (a busy loop that is never cancelled).
fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "ba still waiting after a minute: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

fn ok(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn error(output: &Output) -> Value {
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = if output.stderr.is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    serde_json::from_slice::<Value>(text).unwrap()["error"].clone()
}

/// Wait until the session's daemon is working on something (session.ping: idle_seconds 0).
fn wait_busy(runtime: &Runtime, session: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let ping = ok(&runtime.run(session, &["session.ping"], ""));
        if ping["idle_seconds"] == json!(0) || ping["idle_seconds"] == json!(0.0) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the script never started: {ping}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A program that runs until it is cancelled (its own budget is far beyond the test's).
const FOREVER: &str = "while (true) {}\n";

#[test]
fn a_command_longer_than_the_client_timeout_completes() {
    let runtime = Runtime::new("long");
    let session = "deadline-long";
    ok(&runtime.run(session, &["session.ping"], ""));
    // The program runs four times the client's --timeout; the daemon's keepalives keep it waiting.
    let busy = "const t = Date.now() + 4000;\nwhile (Date.now() < t) {}\nreturn 'done';\n";
    let out = ok(&runtime.run(session, &["--timeout", "1s", "script", "-"], busy));
    assert_eq!(out["result"], "done", "{out}");

    // A job.wait longer than the client's --timeout returns the job's end the same way.
    let job = ok(&runtime.run(session, &["script", "--background", "-"], busy));
    let job_id = job["job_id"].as_str().unwrap();
    let done = ok(&runtime.run(
        session,
        &[
            "--timeout",
            "1s",
            "job.wait",
            "--job_id",
            job_id,
            "--timeout_ms",
            "60000",
        ],
        "",
    ));
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["timed_out"], false, "{done}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}

#[test]
fn a_client_that_disconnects_cancels_its_script() {
    let runtime = Runtime::new("gone");
    let session = "deadline-gone";
    ok(&runtime.run(session, &["session.ping"], ""));
    let mut client = runtime.spawn(
        session,
        &["script", "--timeout_ms", "3600000", "-"],
        &format!("C.scene['marked'] = 1;\n{FOREVER}"),
    );
    wait_busy(&runtime, session);
    client.kill().unwrap();
    client.wait().unwrap();

    // The daemon stopped the program and rolled it back: the next command runs at once.
    let out = ok(&runtime.run(session, &["script", "-"], "C.scene.get('marked') ?? 'none'"));
    assert_eq!(out["result"], "none", "{out}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}

#[test]
fn shutting_down_a_busy_daemon_never_drops_the_next_command() {
    let runtime = Runtime::new("shutdown");
    let session = "deadline-shutdown";
    ok(&runtime.run(session, &["session.ping"], ""));
    let old = runtime.spawn(
        session,
        &["script", "--timeout_ms", "3600000", "-"],
        FOREVER,
    );
    wait_busy(&runtime, session);

    let bye = ok(&runtime.run(session, &["session.shutdown"], ""));
    // The next command on the session name runs, on a new daemon.
    let next = ok(&runtime.run(session, &["script", "-"], "1 + 1"));
    assert_eq!(next["result"], 2, "{next}");
    let info = ok(&runtime.run(session, &["session.info"], ""));
    assert_ne!(info["pid"], bye["pid"], "{info} {bye}");

    // The old client got an answer: its script was cancelled, not dropped.
    let old = error(&finish(old));
    assert_eq!(old["code"], "JOB_CANCELLED", "{old}");
    ok(&runtime.run(session, &["session.shutdown"], ""));
}
