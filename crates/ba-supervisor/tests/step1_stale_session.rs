//! Bug #9: every clean daemon exit (session.shutdown, idle timeout) used to leave
//! <runtime>/sessions/<id>.json behind, so `ba daemon status`/`list` kept reporting a
//! "stale" session until the next start happened to clean it up. A daemon now removes its
//! own registry entry as it exits, and only when that entry names its pid, so a record a
//! restarted daemon wrote under the same session name, and a crashed daemon's stale record,
//! are never touched.
//!
//! The daemons here are the tiny in-process fake from rs14_supervisor: the test binary
//! re-executes itself with BA_STEP1_FAKE_DAEMON=1 and serves the real wire protocol. Its
//! clean exit does exactly what ba-daemon's serve_session_with exit path does: unlink the
//! socket, then call remove_own_record with its own pid. No Blender, no GPU.

use ba_supervisor::ba_protocol::{Request, Response, read_frame, write_frame};
use ba_supervisor::session::{SessionRecord, remove_own_record};
use ba_supervisor::{DaemonLauncher, SessionManager, SessionState, pid_alive, wait_pid_exit};
use serde_json::json;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Fake daemon (the child half of the test binary)
// ---------------------------------------------------------------------------

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

/// The exit path serve_session_with runs after its actor returns: the socket goes, then the
/// daemon's own session record (only if it still names this pid).
fn fake_clean_exit(socket: &Path, session_id: &str) -> ! {
    let _ = fs::remove_file(socket);
    if let Some(root) = std::env::var_os("BLENDER_AGENT_RUNTIME_DIR") {
        remove_own_record(Path::new(&root), session_id, std::process::id());
    }
    std::process::exit(0);
}

#[test]
fn step1_fake_daemon_entry() {
    if std::env::var_os("BA_STEP1_FAKE_DAEMON").is_none() {
        return;
    }
    let parent = unsafe { libc::getppid() };
    if parent == 1 {
        std::process::exit(0);
    }
    let args: Vec<String> = std::env::args().collect();
    let socket = PathBuf::from(arg_value(&args, "--socket").expect("fake daemon needs --socket"));
    let session_id = arg_value(&args, "--session").unwrap_or_else(|| "fake".to_string());
    let idle = arg_value(&args, "--idle-shutdown")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0);

    let _ = fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind fake socket");
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true).expect("nonblocking");
    println!("READY {}", socket.display());

    if let Some(secs) = idle {
        let socket = socket.clone();
        let session_id = session_id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            fake_clean_exit(&socket, &session_id);
        });
    }

    loop {
        if unsafe { libc::getppid() } != parent {
            break;
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let socket = socket.clone();
                let session_id = session_id.clone();
                std::thread::spawn(move || {
                    let mut reader = match stream.try_clone() {
                        Ok(reader) => reader,
                        Err(_) => return,
                    };
                    while let Ok(Some(request)) = read_frame::<_, Request>(&mut reader) {
                        let response = match request.cmd.as_str() {
                            "session.ping" => Response::ok(
                                request.id.clone(),
                                json!({
                                    "pong": true,
                                    "session_id": session_id,
                                    "blender_version": "5.3.0-test",
                                    "uptime_s": 0.01,
                                    "pid": std::process::id(),
                                }),
                                0.0,
                            ),
                            "session.info" => Response::ok(
                                request.id.clone(),
                                json!({"session_id": session_id, "pid": std::process::id()}),
                                0.0,
                            ),
                            "session.shutdown" => {
                                let _ = write_frame(
                                    &mut stream,
                                    &Response::ok(
                                        request.id.clone(),
                                        json!({"bye": true, "session_id": session_id}),
                                        0.0,
                                    ),
                                );
                                fake_clean_exit(&socket, &session_id);
                            }
                            other => {
                                Response::ok(request.id.clone(), json!({"unknown": other}), 0.0)
                            }
                        };
                        if write_frame(&mut stream, &response).is_err() {
                            return;
                        }
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    fake_clean_exit(&socket, &session_id);
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ba-step1-stale-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Cleanup(SessionManager);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for record in self.0.list_records() {
            let _ = self.0.stop(&record.session_id);
            if pid_alive(record.pid) {
                ba_supervisor::terminate_pid(record.pid, Duration::from_secs(2));
            }
        }
    }
}

fn fake_launcher() -> DaemonLauncher {
    let exe = std::env::current_exe().expect("current test executable");
    let args: Vec<OsString> = vec![
        "--exact".into(),
        "step1_fake_daemon_entry".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
        "--".into(),
    ];
    DaemonLauncher {
        program: Some(exe),
        args,
        env: vec![("BA_STEP1_FAKE_DAEMON".into(), "1".into())],
    }
}

fn test_manager(root: &Path, idle_shutdown_secs: u64) -> SessionManager {
    let config = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("shared-cache")),
        idle_shutdown_secs,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), config);
    manager.set_daemon_launcher(fake_launcher());
    manager.set_boot_timeout(Duration::from_secs(15));
    manager.set_init_gpu(false);
    manager
}

fn write_record(manager: &SessionManager, record: &SessionRecord) {
    manager.ensure_dirs().expect("runtime dirs");
    let path = manager
        .record_path(&record.session_id)
        .expect("record path");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .expect("write record");
    use std::io::Write as _;
    file.write_all(&serde_json::to_vec(record).unwrap())
        .unwrap();
}

fn record(manager: &SessionManager, session_id: &str, pid: u32) -> SessionRecord {
    SessionRecord {
        session_id: session_id.to_string(),
        pid,
        socket_path: manager.socket_path(session_id).unwrap(),
        token: "test-token".to_string(),
        started_at: 1.0,
        log_file: manager.log_path(session_id).unwrap(),
        last_snapshot_path: None,
        owner: None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn clean_shutdown_deletes_the_daemons_own_record() {
    let tmp = TempDir::new("shutdown");
    let manager = test_manager(tmp.path(), 0);
    let _cleanup = Cleanup(manager.clone());
    let session = "step1-shutdown";
    manager.start(session).expect("start");
    let started = manager.read_record(session).expect("record");
    let path = manager.record_path(session).unwrap();
    assert!(path.is_file() && started.socket_path.exists());

    let client = manager.ensure_running(session).expect("client");
    client
        .call("session.shutdown", json!({}))
        .expect("shutdown");
    assert!(
        wait_pid_exit(started.pid, Duration::from_secs(10)),
        "daemon {} did not exit",
        started.pid
    );

    // No manager.stop()/cleanup: the exiting daemon removed its own registry entry.
    assert!(
        !path.exists(),
        "{} leaked after a clean session.shutdown",
        path.display()
    );
    assert!(!started.socket_path.exists(), "socket leaked");
    assert_eq!(
        manager.status(session).unwrap().status,
        SessionState::NotFound
    );
}

#[test]
fn idle_timeout_deletes_the_daemons_own_record() {
    let tmp = TempDir::new("idle");
    let manager = test_manager(tmp.path(), 2);
    let _cleanup = Cleanup(manager.clone());
    let session = "step1-idle";
    manager.start(session).expect("start");
    let started = manager.read_record(session).expect("record");
    let path = manager.record_path(session).unwrap();

    assert!(
        wait_pid_exit(started.pid, Duration::from_secs(15)),
        "daemon {} ignored its 2s idle timeout",
        started.pid
    );
    assert!(
        !path.exists(),
        "{} leaked after an idle shutdown",
        path.display()
    );
    assert!(!started.socket_path.exists(), "socket leaked");
    assert_eq!(
        manager.status(session).unwrap().status,
        SessionState::NotFound
    );
}

#[test]
fn record_removal_only_matches_the_daemons_own_pid() {
    let tmp = TempDir::new("pid");
    let manager = test_manager(tmp.path(), 0);
    manager.ensure_dirs().unwrap();
    let root = manager.runtime_root.clone();
    let me = std::process::id();

    // Our own record: removed.
    write_record(&manager, &record(&manager, "own", me));
    let own = manager.record_path("own").unwrap();
    remove_own_record(&root, "own", me);
    assert!(!own.exists());

    // A dead pid (a crashed daemon): a clean exit elsewhere must never remove it.
    let crashed = record(&manager, "crashed", 999_999_999);
    write_record(&manager, &crashed);
    let path = manager.record_path("crashed").unwrap();
    remove_own_record(&root, "crashed", me);
    assert!(path.is_file(), "a crashed daemon's record must stay");
    assert_eq!(
        manager.status("crashed").unwrap().status,
        SessionState::Stale
    );
    let _ = fs::remove_file(&path);

    // A restarted daemon's record for the same session (another pid): stays.
    write_record(&manager, &record(&manager, "restarted", me + 1));
    let path = manager.record_path("restarted").unwrap();
    remove_own_record(&root, "restarted", me);
    assert!(path.is_file(), "a restarted daemon's record must stay");
}
