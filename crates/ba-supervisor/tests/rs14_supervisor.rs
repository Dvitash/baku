//! RS-14 supervisor, crash recovery, shared cache and warm worker pool tests.
//!
//! All daemons here are a tiny in-process fake: the test binary re-executes
//! itself with BA_FAKE_DAEMON=1 and serves the real ba_protocol framing, so the
//! supervisor is exercised end-to-end without linking Blender or touching a GPU.

use ba_supervisor::ba_protocol::error::ErrorBody;
use ba_supervisor::ba_protocol::{
    CommandError, ErrorCode, Request, Response, read_frame, write_frame,
};
use ba_supervisor::serde_json::{self, Value, json};
use ba_supervisor::{
    DaemonLauncher, PoolJob, SessionManager, SessionRecord, SessionState, SupervisorError,
    WorkerPool, pid_alive, process_is_our_daemon, resolve_runtime_root, terminate_pid,
    validate_session_id, wait_pid_exit,
};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Fake daemon (the child half of the test binary)
// ---------------------------------------------------------------------------

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

#[test]
fn fake_daemon_entry() {
    if std::env::var_os("BA_FAKE_DAEMON").is_none() {
        return;
    }
    // Die with the test process. The SessionCleanup guard stops these daemons
    // on panic, but cannot run when the harness is killed (SIGKILL, OOM), and
    // they are reparented once the test process is gone. A parent-death signal
    // is not usable here: the supervisor may spawn the daemon from a short-lived
    // helper thread, and PR_SET_PDEATHSIG tracks that thread, not the process.
    let parent = unsafe { libc::getppid() };
    if parent == 1 {
        std::process::exit(0);
    }
    let args: Vec<String> = std::env::args().collect();
    let socket = arg_value(&args, "--socket").expect("fake daemon needs --socket");
    let session_id = arg_value(&args, "--session").unwrap_or_else(|| "fake".to_string());
    let token = arg_value(&args, "--token");
    let idle = arg_value(&args, "--idle-timeout");

    if let Some(path) = std::env::var_os("BA_FAKE_ARGV_FILE") {
        let payload = json!({
            "args": args,
            "session_id": session_id,
            "idle_timeout": idle,
            "xdg_cache_home": std::env::var("XDG_CACHE_HOME").ok(),
            "runtime_dir": std::env::var("BLENDER_AGENT_RUNTIME_DIR").ok(),
            "idle_env": std::env::var("BLENDER_AGENT_IDLE_SHUTDOWN_SECS").ok(),
            "token_env": std::env::var("BLENDER_AGENT_TOKEN").ok(),
            "session_env": std::env::var("BLENDER_AGENT_SESSION").ok(),
            "pool_gpu": std::env::var("BLENDER_AGENT_GPU").ok(),
            "max_vram_mb": std::env::var("BLENDER_AGENT_MAX_VRAM_MB").ok(),
        });
        let _ = fs::write(path, serde_json::to_vec_pretty(&payload).unwrap());
    }

    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind fake daemon socket");
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(0o600));
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    println!("READY {socket}");

    let objects = Arc::new(AtomicI64::new(0));
    let shutdown = Arc::new(AtomicBool::new(false));
    while !shutdown.load(Ordering::SeqCst) {
        if unsafe { libc::getppid() } != parent {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let objects = Arc::clone(&objects);
                let shutdown = Arc::clone(&shutdown);
                let session_id = session_id.clone();
                let token = token.clone();
                std::thread::spawn(move || {
                    fake_handle(stream, &session_id, token.as_deref(), &objects, &shutdown);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
    let _ = fs::remove_file(&socket);
}

fn fake_handle(
    mut stream: std::os::unix::net::UnixStream,
    session_id: &str,
    token: Option<&str>,
    objects: &AtomicI64,
    shutdown: &AtomicBool,
) {
    let mut reader = match stream.try_clone() {
        Ok(reader) => reader,
        Err(_) => return,
    };
    loop {
        let request: Request = match read_frame(&mut reader) {
            Ok(Some(request)) => request,
            _ => return,
        };
        if let Some(expected) = token
            && request.token.as_deref() != Some(expected)
        {
            let body = CommandError::new(ErrorCode::AuthError, "invalid token")
                .with_hint("Use the token from the session registry (mode 0600).")
                .to_body();
            let _ = write_frame(&mut stream, &Response::err(request.id.clone(), body, 0.0));
            continue;
        }
        let mut shut = false;
        let response = match request.cmd.as_str() {
            "session.ping" => Response::ok(
                request.id.clone(),
                json!({
                    "pong": true,
                    "session_id": session_id,
                    "blender_version": "5.3.0-test",
                    "uptime_s": 0.012,
                    "pid": std::process::id(),
                }),
                0.0,
            ),
            "session.info" => Response::ok(
                request.id.clone(),
                json!({
                    "session_id": session_id,
                    "pid": std::process::id(),
                    "objects_count": objects.load(Ordering::SeqCst),
                    "command_count": 0,
                }),
                0.0,
            ),
            "session.open" => {
                let path = request
                    .params
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if path.is_empty() || !Path::new(path).is_file() {
                    Response::err(
                        request.id.clone(),
                        ErrorBody {
                            code: ErrorCode::NotFound,
                            message: format!("blend file not found: {path}"),
                            fix_hint: Some("Check the snapshot path and retry.".to_string()),
                            details: None,
                        },
                        0.0,
                    )
                } else {
                    objects.store(1, Ordering::SeqCst);
                    Response::ok(
                        request.id.clone(),
                        json!({"path": path, "object_count": 1}),
                        0.0,
                    )
                }
            }
            "snapshot.save" => Response::ok(
                request.id.clone(),
                json!({"path": request.params.get("path").cloned().unwrap_or(Value::Null), "bytes": 64}),
                0.0,
            ),
            "session.shutdown" => {
                shut = true;
                Response::ok(
                    request.id.clone(),
                    json!({"bye": true, "session_id": session_id}),
                    0.0,
                )
            }
            "test.crash_once" => {
                let marker = std::env::var_os("BA_FAKE_CRASH_MARKER");
                if let Some(marker) = marker
                    && !Path::new(&marker).exists()
                {
                    let _ = fs::write(&marker, b"crashed");
                    std::process::exit(0);
                }
                Response::ok(request.id.clone(), json!({"crashed": false}), 0.0)
            }
            "test.echo" => {
                let mut object = match request.params {
                    Value::Object(map) => map,
                    other => {
                        let mut map = serde_json::Map::new();
                        map.insert("params".to_string(), other);
                        map
                    }
                };
                object.insert(
                    "worker_session".to_string(),
                    Value::String(session_id.to_string()),
                );
                object.insert("worker_pid".to_string(), json!(std::process::id()));
                Response::ok(request.id.clone(), Value::Object(object), 0.0)
            }
            "render.frame" | "render.sequence" | "pool.prewarm" => Response::ok(
                request.id.clone(),
                json!({"ok": true, "worker_session": session_id, "preview_mode": "eevee_fast"}),
                0.0,
            ),
            other => {
                let body = CommandError::new(
                    ErrorCode::UnknownCommand,
                    format!("unknown command {other}"),
                )
                .with_hint("Call ba commands to list supported commands.")
                .to_body();
                Response::err(request.id.clone(), body, 0.0)
            }
        };
        if write_frame(&mut stream, &response).is_err() {
            return;
        }
        if shut {
            shutdown.store(true, Ordering::SeqCst);
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ba-rs14-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct SessionCleanup {
    manager: SessionManager,
}

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        for status in self.manager.list_sessions() {
            let _ = self.manager.stop(&status.session_id);
            if let Some(pid) = status.pid
                && pid_alive(pid)
                && process_is_our_daemon(pid, &status.socket_path)
            {
                terminate_pid(pid, Duration::from_secs(1));
            }
        }
    }
}

fn fake_launcher(argv_file: Option<&Path>) -> DaemonLauncher {
    let exe = std::env::current_exe().expect("current test executable");
    let args: Vec<OsString> = vec![
        "--exact".into(),
        "fake_daemon_entry".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
        // Everything after -- is ignored by libtest; supervisor appends its daemon args.
        "--".into(),
    ];
    let mut launcher = DaemonLauncher {
        program: Some(exe),
        args,
        env: Vec::new(),
    };
    launcher.env.push(("BA_FAKE_DAEMON".into(), "1".into()));
    if let Some(path) = argv_file {
        launcher
            .env
            .push(("BA_FAKE_ARGV_FILE".into(), path.as_os_str().to_os_string()));
    }
    launcher
}

fn test_manager(root: &Path) -> SessionManager {
    let config = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("shared-cache")),
        idle_shutdown_secs: 321,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.to_path_buf()), config);
    manager.set_daemon_launcher(fake_launcher(None));
    manager.set_boot_timeout(Duration::from_secs(15));
    manager
}

fn wait_dead(pid: u32) {
    assert!(
        wait_pid_exit(pid, Duration::from_secs(10)),
        "pid {pid} did not exit"
    );
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn write_stale_record(manager: &SessionManager, record: &SessionRecord) {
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
        .expect("write stale record");
    use std::io::Write as _;
    file.write_all(&serde_json::to_vec(record).unwrap())
        .unwrap();
}

// ---------------------------------------------------------------------------
// Session registry / lifecycle
// ---------------------------------------------------------------------------

#[test]
fn session_lifecycle_and_registry() {
    let tmp = TempDir::new("lifecycle");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let client = manager.ensure_running("alpha").expect("ensure alpha");
    let pong = client.call_simple("session.ping").expect("ping");
    assert_eq!(pong["pong"], true);
    assert_eq!(pong["session_id"], "alpha");

    let record_path = manager.record_path("alpha").unwrap();
    assert!(record_path.is_file());
    assert_eq!(mode(&record_path), 0o600, "state JSON must be 0600");
    let record: SessionRecord =
        serde_json::from_slice(&fs::read(&record_path).unwrap()).expect("record json");
    assert_eq!(record.session_id, "alpha");
    assert!(!record.token.is_empty());
    assert!(pid_alive(record.pid));
    assert!(record.started_at > 0.0);
    assert!(record.socket_path.exists());
    assert!(record.log_file.exists());
    assert!(record.last_snapshot_path.is_none());

    // A separate manager (a second CLI invocation) must reuse the warm daemon.
    let manager2 = test_manager(tmp.path());
    let second = manager2.ensure_running("alpha").expect("reuse alpha");
    let info = second.call_simple("session.info").expect("info");
    assert_eq!(info["pid"].as_u64(), Some(u64::from(record.pid)));
    assert_eq!(info["session_id"], "alpha");

    let status = manager2.status("alpha").expect("status");
    assert!(status.running && status.healthy);
    assert_eq!(status.status, SessionState::Running);
    assert_eq!(status.pid, Some(record.pid));
    assert!(status.socket_exists);
    assert!(
        fs::metadata(&status.socket_path)
            .unwrap()
            .file_type()
            .is_socket()
    );
    assert_eq!(mode(&status.socket_path), 0o600);

    assert!(manager2.stop("alpha").expect("stop"));
    wait_dead(record.pid);
    assert!(!record_path.exists());
    assert!(!record.socket_path.exists());
    let stopped = manager2.status("alpha").expect("status after stop");
    assert!(!stopped.running);
    assert_eq!(stopped.status, SessionState::NotFound);
    assert_eq!(stopped.pid, None);
    assert!(!manager2.stop("alpha").expect("second stop is a no-op"));
}

#[test]
fn stale_state_is_cleaned_and_reused_pid_is_never_killed() {
    let tmp = TempDir::new("stale");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.ensure_dirs().unwrap();

    // 1) Dead PID + stale socket placeholder.
    let stale_socket = manager.socket_path("stale").unwrap();
    fs::create_dir_all(stale_socket.parent().unwrap()).unwrap();
    fs::write(&stale_socket, b"stale socket placeholder").unwrap();
    write_stale_record(
        &manager,
        &SessionRecord {
            session_id: "stale".to_string(),
            pid: 999_999_999,
            socket_path: stale_socket.clone(),
            token: "stale-token".to_string(),
            started_at: 1.0,
            log_file: manager.log_path("stale").unwrap(),
            last_snapshot_path: None,
            owner: None,
        },
    );

    let client = manager.ensure_running("stale").expect("recover stale");
    assert_eq!(client.ping().unwrap()["session_id"], "stale");
    let fresh = manager.read_record("stale").expect("fresh record");
    assert_ne!(fresh.pid, 999_999_999);
    assert!(pid_alive(fresh.pid));
    assert!(
        fs::metadata(&fresh.socket_path)
            .unwrap()
            .file_type()
            .is_socket()
    );
    assert!(manager.stop("stale").unwrap());

    // 2) A live but foreign PID (ourselves) must not be killed.
    let me = std::process::id();
    let reused_socket = manager.socket_path("reused").unwrap();
    write_stale_record(
        &manager,
        &SessionRecord {
            session_id: "reused".to_string(),
            pid: me,
            socket_path: reused_socket,
            token: "not-ours".to_string(),
            started_at: 1.0,
            log_file: manager.log_path("reused").unwrap(),
            last_snapshot_path: None,
            owner: None,
        },
    );
    let client = manager
        .ensure_running("reused")
        .expect("replace foreign pid");
    assert_eq!(client.ping().unwrap()["pong"], true);
    assert!(
        pid_alive(me),
        "supervisor must never kill a reused foreign pid"
    );
    let fresh = manager.read_record("reused").expect("fresh reused record");
    assert_ne!(fresh.pid, me);
    assert!(manager.stop("reused").unwrap());
}

#[test]
fn orphan_socket_without_registry_is_replaced() {
    let tmp = TempDir::new("orphan");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.ensure_dirs().unwrap();
    let socket = manager.socket_path("orphan").unwrap();
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    fs::write(&socket, b"orphan").unwrap();

    let client = manager.ensure_running("orphan").expect("start over orphan");
    assert_eq!(client.ping().unwrap()["session_id"], "orphan");
    assert!(fs::metadata(&socket).unwrap().file_type().is_socket());
    assert!(manager.stop("orphan").unwrap());
}

#[test]
fn restart_replaces_the_daemon() {
    let tmp = TempDir::new("restart");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let first = manager.start("restartable").expect("start");
    let old_pid = first.pid.expect("pid");
    assert!(pid_alive(old_pid));

    let second = manager.restart("restartable").expect("restart");
    assert!(second.running);
    assert_ne!(second.pid, Some(old_pid));
    wait_dead(old_pid);
    assert!(pid_alive(second.pid.unwrap()));
    assert!(manager.stop("restartable").unwrap());
}

// ---------------------------------------------------------------------------
// Crash recovery
// ---------------------------------------------------------------------------

#[test]
fn call_autostarts_and_returns_plain_results() {
    let tmp = TempDir::new("autostart");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let pong = manager
        .call("ondemand", "session.ping", json!({}))
        .expect("autostart ping");
    assert_eq!(pong["pong"], true);
    assert_eq!(pong["session_id"], "ondemand");
    assert!(pong.get("_recovered").is_none());
    assert!(manager.status("ondemand").unwrap().running);

    let info = manager
        .call_with_recovery("ondemand", "session.info", json!({}))
        .expect("info");
    assert_eq!(info["session_id"], "ondemand");
    assert!(info.get("_recovered").is_none());
    assert!(manager.stop("ondemand").unwrap());
}

#[test]
fn sigkill_crash_recovery_respawns_and_reports_metadata() {
    let tmp = TempDir::new("crash");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    manager.start("crash").expect("start");
    let old_pid = manager.status("crash").unwrap().pid.expect("pid");
    unsafe {
        libc::kill(old_pid as libc::pid_t, libc::SIGKILL);
    }
    wait_dead(old_pid);

    let result = manager
        .call("crash", "session.ping", json!({}))
        .expect("recover ping");
    assert_eq!(result["pong"], true);
    assert_eq!(result["_recovered"], true);
    assert!(result["_recovery"]["original_error"].as_str().is_some());
    let new_status = manager.status("crash").unwrap();
    assert!(new_status.running);
    assert_ne!(new_status.pid, Some(old_pid));
    assert_eq!(
        result["_recovery"]["new_pid"].as_u64(),
        new_status.pid.map(u64::from)
    );
    assert!(manager.stop("crash").unwrap());
}

#[test]
fn mid_command_crash_recovers_and_retries_once() {
    let tmp = TempDir::new("midcrash");
    let marker = tmp.path().join("crashed.marker");
    let mut manager = test_manager(tmp.path());
    manager.daemon.env.push((
        "BA_FAKE_CRASH_MARKER".into(),
        marker.as_os_str().to_os_string(),
    ));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    manager.start("midcrash").expect("start");
    let old_pid = manager.status("midcrash").unwrap().pid.unwrap();
    let result = manager
        .call("midcrash", "test.crash_once", json!({}))
        .expect("recover from mid-command crash");
    assert_eq!(result["_recovered"], true);
    assert_eq!(result["_recovery"]["cause"], "crash");
    assert_eq!(
        result["_recovery"]["new_pid"].as_u64(),
        manager.status("midcrash").unwrap().pid.map(u64::from)
    );
    assert_ne!(manager.status("midcrash").unwrap().pid, Some(old_pid));
    assert_eq!(result["crashed"], false, "retry runs on the fresh daemon");
    assert!(marker.is_file());
    assert!(manager.stop("midcrash").unwrap());
}

#[test]
fn crash_recovery_restores_last_snapshot() {
    let tmp = TempDir::new("restore");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let marker = tmp.path().join("marker.blend");
    fs::write(&marker, b"BLENDER-fake").unwrap();

    manager.start("restore").expect("start");
    let client = manager.ensure_running("restore").expect("client");
    let opened = client
        .call("session.open", json!({"path": marker.to_string_lossy()}))
        .expect("open marker");
    assert_eq!(opened["object_count"], 1);
    manager
        .remember_snapshot("restore", &marker)
        .expect("remember snapshot");
    let record = manager.read_record("restore").expect("record");
    assert_eq!(record.last_snapshot_path.as_deref(), Some(marker.as_path()));

    let old_pid = manager.status("restore").unwrap().pid.unwrap();
    unsafe {
        libc::kill(old_pid as libc::pid_t, libc::SIGKILL);
    }
    wait_dead(old_pid);

    let result = manager
        .call("restore", "session.info", json!({}))
        .expect("recovered info");
    assert_eq!(result["_recovered"], true);
    let expected = std::path::absolute(&marker).unwrap();
    assert_eq!(
        result["_recovery"]["restored_snapshot"].as_str(),
        Some(expected.to_string_lossy().as_ref())
    );
    assert!(result["_recovery"]["restore_error"].is_null());
    assert_eq!(result["objects_count"], 1);
    assert!(manager.stop("restore").unwrap());
}

#[test]
fn crash_recovery_preserves_shm_snapshot() {
    let tmp = TempDir::new("shmrestore");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let marker = tmp.path().join("marker.blend");
    fs::write(&marker, b"BLENDER-fake").unwrap();

    let session_id = format!("shmtest{}", std::process::id());
    manager.start(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let shm_dir = ba_protocol::shm_base_dir().join(format!("{session_id}-{old_pid}"));
    fs::create_dir_all(&shm_dir).expect("create shm dir");
    let shm_snapshot = shm_dir.join("snap-0001.blend");
    fs::copy(&marker, &shm_snapshot).expect("copy snapshot into shm");
    manager
        .remember_snapshot(&session_id, &shm_snapshot)
        .expect("remember");

    unsafe {
        libc::kill(old_pid as libc::pid_t, libc::SIGKILL);
    }
    wait_dead(old_pid);

    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("recover from shm snapshot");
    assert_eq!(result["_recovered"], true);
    assert_eq!(result["objects_count"], 1);
    assert!(
        shm_snapshot.is_file(),
        "crash cleanup must not delete tracked shm snapshots"
    );
    assert!(manager.stop(&session_id).unwrap());
    let _ = fs::remove_dir_all(&shm_dir);
}

/// Plant a snapshot in the daemon's snapshot dir, as its snapshot.save would.
fn plant_shm_snapshot(session_id: &str, pid: u32) -> PathBuf {
    let dir = ba_protocol::shm_base_dir().join(format!("{session_id}-{pid}"));
    fs::create_dir_all(&dir).expect("create shm dir");
    let snapshot = dir.join("snap-0001.blend");
    fs::write(&snapshot, b"BLENDER-fake").expect("write shm snapshot");
    snapshot
}

fn sigkill(pid: u32) {
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    wait_dead(pid);
}

#[test]
fn stop_removes_crashed_snapshot_dirs_and_forgets_tracked_snapshot() {
    let tmp = TempDir::new("shmstop");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let session_id = format!("teartest-fix-lifecycle-stop{}", std::process::id());
    manager.start(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let snapshot = plant_shm_snapshot(&session_id, old_pid);
    manager
        .remember_snapshot(&session_id, &snapshot)
        .expect("remember");
    sigkill(old_pid);
    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("recover");
    assert_eq!(result["_recovered"], true);
    assert!(snapshot.is_file(), "recovery keeps the restored snapshot");

    assert!(manager.stop(&session_id).unwrap());
    assert!(
        !snapshot.parent().unwrap().exists(),
        "stop must remove the crashed daemon's snapshot dir"
    );
    assert!(manager.last_snapshot_path(&session_id).is_none());

    // A session started after the stop must not resurrect pre-stop state.
    manager.start(&session_id).expect("restart");
    let pid = manager.status(&session_id).unwrap().pid.unwrap();
    sigkill(pid);
    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("recover again");
    assert_eq!(result["_recovered"], true);
    assert!(result["_recovery"]["restored_snapshot"].is_null());
    assert_eq!(result["objects_count"], 0);
    assert!(manager.stop(&session_id).unwrap());
}

#[test]
fn crash_recovery_restores_untracked_shm_snapshot() {
    // snapshot.save sent straight over the socket (ba CLI, MCP) is not tracked by
    // this manager; recovery still finds it in the crashed daemon's shm dir.
    let tmp = TempDir::new("shmadopt");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let session_id = format!("teartest-fix-lifecycle-adopt{}", std::process::id());
    let client = manager.ensure_running(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let snapshot = plant_shm_snapshot(&session_id, old_pid);
    client.call("snapshot.save", json!({})).expect("save");
    assert!(manager.last_snapshot_path(&session_id).is_none());
    sigkill(old_pid);

    let (_client, recovery) = manager
        .ensure_running_ex(&session_id)
        .expect("ensure_running recovers");
    let recovery = recovery.expect("recovery reported");
    assert_eq!(
        recovery["restored_snapshot"].as_str(),
        Some(snapshot.to_string_lossy().as_ref())
    );
    let info = manager
        .call(&session_id, "session.info", json!({}))
        .expect("info");
    assert_eq!(info["objects_count"], 1);
    assert!(manager.stop(&session_id).unwrap());
    assert!(!snapshot.parent().unwrap().exists());
}

#[test]
fn crash_recovery_prefers_the_snapshot_another_process_tracked() {
    // Two supervisors of one session (say an embedder and the ba CLI): the record
    // written by the second wins over the first one's in-memory tracking.
    let tmp = TempDir::new("shmshared");
    let first = test_manager(tmp.path());
    let second = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: first.clone(),
    };
    let session_id = format!("teartest-fix-lifecycle-shared{}", std::process::id());
    first.start(&session_id).expect("start");
    let older = tmp.path().join("older.blend");
    let newer = tmp.path().join("newer.blend");
    fs::write(&older, b"BLENDER-fake").unwrap();
    fs::write(&newer, b"BLENDER-fake").unwrap();
    first.remember_snapshot(&session_id, &older).expect("first");
    second
        .remember_snapshot(&session_id, &newer)
        .expect("second");
    sigkill(first.status(&session_id).unwrap().pid.unwrap());

    let result = first
        .call(&session_id, "session.info", json!({}))
        .expect("recover");
    let expected = std::path::absolute(&newer).unwrap();
    assert_eq!(result["_recovery"]["restored_snapshot"], json!(expected));
    assert!(first.stop(&session_id).unwrap());
}

#[test]
fn clean_shutdown_discards_crashed_snapshot_dirs() {
    let tmp = TempDir::new("shmshutdown");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let session_id = format!("teartest-fix-lifecycle-shut{}", std::process::id());
    manager.start(&session_id).expect("start");
    let old_pid = manager.status(&session_id).unwrap().pid.unwrap();
    let snapshot = plant_shm_snapshot(&session_id, old_pid);
    sigkill(old_pid);
    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("recover");
    assert_eq!(result["_recovery"]["restored_snapshot"], json!(snapshot));

    // session.shutdown over the socket ends the session: the next start is fresh.
    let pid = manager.status(&session_id).unwrap().pid.unwrap();
    let client = manager.ensure_running(&session_id).expect("client");
    client
        .call("session.shutdown", json!({}))
        .expect("shutdown");
    wait_dead(pid);
    let result = manager
        .call(&session_id, "session.info", json!({}))
        .expect("fresh start");
    assert!(result["_recovery"]["restored_snapshot"].is_null());
    assert_eq!(result["objects_count"], 0);
    assert!(!snapshot.parent().unwrap().exists());
    assert!(manager.stop(&session_id).unwrap());
}

#[test]
fn remote_error_is_not_retried_as_a_crash() {
    let tmp = TempDir::new("remote");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.start("remote").expect("start");
    let pid = manager.status("remote").unwrap().pid.unwrap();
    let error = manager
        .call("remote", "not.a.command", json!({}))
        .expect_err("unknown command must fail");
    assert!(matches!(error, SupervisorError::Remote(_)));
    assert_eq!(
        manager.status("remote").unwrap().pid,
        Some(pid),
        "daemon must stay up"
    );
    assert!(manager.stop("remote").unwrap());
}

// ---------------------------------------------------------------------------
// Names, runtime roots and sockets
// ---------------------------------------------------------------------------

#[test]
fn session_id_validation() {
    for bad in ["", "../escape", "bad/id", "with space", &"x".repeat(65)] {
        assert!(
            validate_session_id(bad).is_err(),
            "{bad:?} should be rejected"
        );
    }
    for good in ["default", "a", "A0._-z", &"x".repeat(64)] {
        assert!(
            validate_session_id(good).is_ok(),
            "{good:?} should be accepted"
        );
    }
    let tmp = TempDir::new("ids");
    let manager = test_manager(tmp.path());
    assert!(manager.ensure_running("../escape").is_err());
    assert!(manager.status("bad/id").is_err());
}

#[test]
fn runtime_root_resolution_matches_m1_contract() {
    assert_eq!(
        resolve_runtime_root(Some(Path::new("/tmp/example"))),
        PathBuf::from("/tmp/example/blender-agent")
    );
    assert_eq!(
        resolve_runtime_root(Some(Path::new("/tmp/example/blender-agent"))),
        PathBuf::from("/tmp/example/blender-agent")
    );

    let tmp = TempDir::new("envroot");
    let old_xdg = std::env::var_os("XDG_RUNTIME_DIR");
    let old_agent = std::env::var_os("BLENDER_AGENT_RUNTIME_DIR");
    unsafe {
        std::env::remove_var("BLENDER_AGENT_RUNTIME_DIR");
        std::env::set_var("XDG_RUNTIME_DIR", tmp.path());
    }
    let from_xdg = resolve_runtime_root(None);
    unsafe {
        match old_xdg {
            Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
        match old_agent {
            Some(value) => std::env::set_var("BLENDER_AGENT_RUNTIME_DIR", value),
            None => std::env::remove_var("BLENDER_AGENT_RUNTIME_DIR"),
        }
    }
    assert_eq!(from_xdg, tmp.path().join("blender-agent"));
}

#[test]
fn long_runtime_dir_uses_short_socket_path() {
    let tmp = TempDir::new("longpath");
    let long_root = tmp.path().join(format!("long-{}", "x".repeat(80)));
    let manager = test_manager(&long_root);
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let status = manager.start("longpath").expect("start long path session");
    assert!(status.running);
    let socket_len = std::os::unix::ffi::OsStrExt::as_bytes(status.socket_path.as_os_str()).len();
    assert!(
        socket_len <= 100,
        "socket path too long: {} bytes",
        socket_len
    );
    assert!(
        fs::metadata(&status.socket_path)
            .unwrap()
            .file_type()
            .is_socket()
    );
    assert_eq!(
        manager.call("longpath", "session.ping", json!({})).unwrap()["pong"],
        true
    );
    assert!(manager.stop("longpath").unwrap());
    assert!(!status.socket_path.exists());
}

#[test]
fn list_sessions_and_unknown_status() {
    let tmp = TempDir::new("list");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    assert!(manager.list_sessions().is_empty());
    let unknown = manager.status("ghost").expect("unknown status");
    assert!(!unknown.running);
    assert_eq!(unknown.status, SessionState::NotFound);
    assert_eq!(unknown.pid, None);

    manager.start("alpha").expect("alpha");
    manager.start("beta").expect("beta");
    let sessions = manager.list_sessions();
    assert_eq!(
        sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    assert!(sessions.iter().all(|s| s.running));
    assert!(manager.stop("alpha").unwrap());
    assert!(manager.stop("beta").unwrap());
}

#[test]
fn concurrent_ensure_is_serialized_by_flock() {
    let tmp = TempDir::new("flock");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let pids = std::thread::scope(|scope| {
        let first = {
            let manager = &manager;
            scope.spawn(move || {
                let client = manager.ensure_running("shared").expect("thread a");
                client.ping().unwrap()["pid"].as_u64().unwrap()
            })
        };
        let second = {
            let manager = &manager;
            scope.spawn(move || {
                let client = manager.ensure_running("shared").expect("thread b");
                client.ping().unwrap()["pid"].as_u64().unwrap()
            })
        };
        vec![first.join().unwrap(), second.join().unwrap()]
    });
    assert_eq!(pids[0], pids[1], "both callers must share one daemon");
    assert_eq!(manager.list_sessions().len(), 1);
    assert!(manager.stop("shared").unwrap());
}

// ---------------------------------------------------------------------------
// Daemon configuration + shared shader cache
// ---------------------------------------------------------------------------

#[test]
fn daemon_receives_idle_timeout_cache_env_and_prewarm_flag() {
    let tmp = TempDir::new("argv");
    let argv_file = tmp.path().join("argv.json");
    let mut manager = test_manager(tmp.path());
    manager.config.prewarm_shaders = true;
    manager.set_daemon_launcher(fake_launcher(Some(&argv_file)));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    manager.start("configured").expect("start configured");
    let payload: Value = serde_json::from_slice(&fs::read(&argv_file).expect("argv file")).unwrap();
    let args: Vec<&str> = payload["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let value_after = |flag: &str| {
        args.iter()
            .position(|arg| *arg == flag)
            .and_then(|index| args.get(index + 1))
            .copied()
    };
    assert_eq!(value_after("--session"), Some("configured"));
    assert!(
        value_after("--token").is_none(),
        "token must pass via env, not argv"
    );
    assert_eq!(value_after("--idle-shutdown"), Some("321"));
    assert!(args.contains(&"--prewarm"));
    assert_eq!(
        payload["xdg_cache_home"].as_str(),
        Some(manager.shader_cache().root.to_string_lossy().as_ref())
    );
    assert_eq!(
        payload["runtime_dir"].as_str(),
        Some(manager.runtime_root.to_string_lossy().as_ref())
    );
    assert_eq!(payload["idle_env"].as_str(), Some("321"));
    assert!(payload["token_env"].as_str().is_some());
    assert_eq!(payload["session_env"].as_str(), Some("configured"));
    assert!(manager.stop("configured").unwrap());
}

#[test]
fn shared_cache_stats_and_clear() {
    let tmp = TempDir::new("cache");
    let manager = test_manager(tmp.path());
    let cache = manager.shader_cache();
    cache.ensure().unwrap();
    let spirv = cache.root.join("vk-spirv-cache");
    let cycles = cache.root.join("cycles/lib/kernel");
    fs::create_dir_all(&spirv).unwrap();
    fs::create_dir_all(&cycles).unwrap();
    fs::write(spirv.join("a.spv"), vec![0u8; 100]).unwrap();
    fs::write(spirv.join("b.spv"), vec![0u8; 50]).unwrap();
    fs::write(cycles.join("optix.ptx"), vec![0u8; 25]).unwrap();

    let stats = cache.stats().unwrap();
    assert_eq!(stats.files, 3);
    assert_eq!(stats.bytes, 175);
    let spirv_bucket = stats
        .buckets
        .iter()
        .find(|b| b.name == "vk-spirv-cache")
        .unwrap();
    assert!(spirv_bucket.exists);
    assert_eq!(spirv_bucket.files, 2);
    assert_eq!(spirv_bucket.bytes, 150);

    cache.clear().unwrap();
    assert!(cache.root.is_dir());
    let cleared = cache.stats().unwrap();
    assert_eq!(cleared.files, 0);
    assert_eq!(cleared.bytes, 0);
}

#[test]
fn missing_daemon_reports_actionable_error() {
    let tmp = TempDir::new("nodmn");
    let mut manager = test_manager(tmp.path());
    manager.set_daemon_launcher(DaemonLauncher::new("/nonexistent/ba-daemon"));
    let error = manager
        .start("nodmn")
        .expect_err("missing daemon must fail");
    match &error {
        SupervisorError::DaemonNotFound { searched } => {
            assert!(searched.iter().any(|path| path.contains("ba-daemon")));
        }
        other => panic!("unexpected error: {other}"),
    }
    assert!(error.hint().contains("BLENDER_AGENT_DAEMON_BIN"));
    assert!(!manager.record_path("nodmn").unwrap().exists());
}

// ---------------------------------------------------------------------------
// Warm worker pool
// ---------------------------------------------------------------------------

#[test]
fn worker_pool_cold_start_vs_warm_reuse() {
    let tmp = TempDir::new("pool");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    // One no-GPU test-double worker only; the GPU rule keeps real pools at 0.
    let mut pool = WorkerPool::new(manager.clone(), 1);
    assert!(!pool.gpu_enabled(), "GPU use must be opt-in");

    let cold_started = Instant::now();
    let status = pool.ensure().expect("cold pool ensure");
    let cold_ms = cold_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(status.size, 1);
    assert_eq!(status.ready, 1, "the worker must answer ping");
    assert_eq!(status.workers.len(), 1);
    assert!(!status.gpu);
    let cold_pid = status.workers[0].status.pid.expect("worker pid");
    assert!(pid_alive(cold_pid));
    let boot_ms = status.workers[0]
        .boot_ms
        .expect("cold start records boot time");

    let warm_started = Instant::now();
    let warm = pool.ensure().expect("warm pool ensure");
    let warm_ms = warm_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        warm.workers[0].status.pid,
        Some(cold_pid),
        "warm ensure reuses the daemon"
    );
    assert_eq!(warm.ready, 1);

    println!(
        "RS14_COLD_WORKER_START_MS={cold_ms:.2} warm_reuse_ms={warm_ms:.2} worker_boot_ms={boot_ms:.2}"
    );

    // Scaling is tested with a second short-lived test double (still no GPU).
    let scaled = pool.scale(2).expect("scale up");
    assert_eq!(scaled.ready, 2);
    let second_pid = scaled.workers[1].status.pid.expect("second pid");
    let shrunk = pool.scale(1).expect("scale down");
    assert_eq!(shrunk.size, 1);
    wait_dead(second_pid);
    assert_eq!(pool.shutdown().expect("shutdown"), 1);
    assert_eq!(pool.status().ready, 0);
}

#[test]
#[ignore = "starts one short-lived no-GPU ba-daemon; run manually after cargo build -p ba-daemon"]
fn real_daemon_cold_vs_warm_boot() {
    let tmp = TempDir::new("realdaemon");
    let config = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(tmp.path().join("shared-cache")),
        idle_shutdown_secs: 30,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(tmp.path().to_path_buf()), config);
    manager.set_boot_timeout(Duration::from_secs(60));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };

    let cold_started = Instant::now();
    let status = manager.start("real").expect("start real ba-daemon");
    let cold_ms = cold_started.elapsed().as_secs_f64() * 1000.0;
    assert!(status.running && status.healthy);
    let pid = status.pid.expect("pid");

    let warm_started = Instant::now();
    let client = manager.ensure_running("real").expect("reuse real daemon");
    let warm_ms = warm_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(client.ping().unwrap()["pong"], true);

    println!(
        "RS14_REAL_DAEMON_COLD_BOOT_MS={cold_ms:.2} WARM_ENSURE_MS={warm_ms:.2} PID={pid} GPU_INIT=false"
    );
    assert!(manager.stop("real").unwrap());
}

#[test]
fn pool_defaults_to_zero_workers_and_gpu_off() {
    let tmp = TempDir::new("pooldefault");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let pool = WorkerPool::from_config(manager.clone());
    assert_eq!(
        pool.size(),
        0,
        "pool_size from config must not allocate workers"
    );
    assert!(!pool.gpu_enabled(), "GPU must be off by default");
    assert_eq!(pool.status().ready, 0);
    assert!(
        manager.list_sessions().is_empty(),
        "no daemon may be spawned"
    );
}

#[test]
fn worker_pool_parallel_chunks() {
    let tmp = TempDir::new("pooljobs");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    // Two no-GPU test doubles: proves parallel dispatch without touching VRAM.
    let mut pool = WorkerPool::new(manager.clone(), 2).with_prefix("render");

    let results = pool
        .run_chunks(
            "test.echo",
            &json!({"tag": "shot-a"}),
            vec![
                json!({"chunk": 0, "frame_start": 1, "frame_end": 4}),
                json!({"chunk": 1, "frame_start": 5, "frame_end": 8}),
                json!({"chunk": 2, "frame_start": 9, "frame_end": 12}),
                json!({"chunk": 3, "frame_start": 13, "frame_end": 16}),
            ],
        )
        .expect("run chunks");
    assert_eq!(results.len(), 4);
    assert!(
        results.iter().all(|result| result.is_ok()),
        "jobs: {results:?}"
    );
    let workers: Vec<usize> = results.iter().map(|result| result.worker).collect();
    assert_eq!(workers, vec![0, 1, 0, 1]);
    for (index, result) in results.iter().enumerate() {
        let value = result.result.as_ref().unwrap();
        assert_eq!(value["chunk"], index);
        assert_eq!(value["tag"], "shot-a");
        assert_eq!(value["worker_session"], format!("render-{}", index % 2));
    }

    let explicit = pool
        .run_parallel(vec![
            PoolJob::new("test.echo", json!({"n": 1})),
            PoolJob::new("test.echo", json!({"n": 2})).on_worker(1),
            PoolJob::new("test.echo", json!({"n": 3})).on_worker(1),
        ])
        .expect("explicit workers");
    assert_eq!(
        explicit.iter().map(|r| r.worker).collect::<Vec<_>>(),
        vec![0, 1, 1]
    );
    assert_eq!(pool.shutdown().unwrap(), 2);
}

#[test]
fn pool_gpu_policy_is_forwarded_to_workers() {
    let tmp = TempDir::new("poolgpuenv");
    let argv_file = tmp.path().join("argv.json");
    let mut manager = test_manager(tmp.path());
    manager.set_daemon_launcher(fake_launcher(Some(&argv_file)));
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let mut pool = WorkerPool::new(manager.clone(), 1);
    pool.set_max_vram_mb(Some(4096));
    pool.ensure().expect("pool ensure");
    let payload: Value = serde_json::from_slice(&fs::read(&argv_file).unwrap()).unwrap();
    assert_eq!(payload["pool_gpu"].as_str(), Some("0"));
    assert_eq!(payload["max_vram_mb"].as_str(), Some("4096"));

    assert_eq!(pool.shutdown().unwrap(), 1);
    pool.set_gpu_enabled(true);
    pool.ensure().expect("pool ensure with gpu");
    let payload: Value = serde_json::from_slice(&fs::read(&argv_file).unwrap()).unwrap();
    assert_eq!(payload["pool_gpu"].as_str(), Some("1"));
    assert_eq!(pool.shutdown().unwrap(), 1);
}

#[test]
fn prewarm_is_refused_while_gpu_is_reserved() {
    let tmp = TempDir::new("poolgpuoff");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let mut pool = WorkerPool::new(manager.clone(), 1);
    let error = pool
        .prewarm()
        .expect_err("prewarm must be refused with GPU off");
    assert!(matches!(error, SupervisorError::InvalidArgument(_)));
    assert!(error.to_string().contains("reserved for training"));
    assert!(
        manager.list_sessions().is_empty(),
        "refusal must not spawn a worker"
    );
}

#[test]
#[ignore = "needs GPU; run after training"]
fn worker_pool_prewarms_shaders() {
    let tmp = TempDir::new("poolprewarm");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let mut pool = WorkerPool::new(manager.clone(), 1);
    pool.set_gpu_enabled(true);
    let report = pool.prewarm().expect("prewarm");
    assert_eq!(report.workers.len(), 1);
    assert!(
        report.workers.iter().all(|worker| worker.ok),
        "prewarm: {report:?}"
    );
    assert!(report.total_ms >= 0.0);
    assert_eq!(report.workers[0].session_id, "pool-0");
    assert_eq!(pool.shutdown().unwrap(), 1);
}

#[test]
fn zero_size_pool_is_safe_and_jobs_are_rejected() {
    let tmp = TempDir::new("poolzero");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    let mut pool = WorkerPool::new(manager, 0);
    let status = pool.ensure().expect("empty pool");
    assert_eq!(status.size, 0);
    assert!(status.workers.is_empty());
    let error = pool
        .run_parallel(vec![PoolJob::new("session.ping", json!({}))])
        .expect_err("no workers");
    assert!(matches!(error, SupervisorError::InvalidArgument(_)));
}

#[test]
fn stopping_an_owner_stops_its_workers_and_nobody_elses() {
    let tmp = TempDir::new("poolowner");
    let argv_file = tmp.path().join("argv.json");
    let manager = test_manager(tmp.path());
    let _guard = SessionCleanup {
        manager: manager.clone(),
    };
    manager.start("boss").expect("owner session");
    manager.start("bystander").expect("unrelated session");

    let mut owned = manager.clone();
    owned.owner = Some("boss".to_string());
    owned.set_daemon_launcher(fake_launcher(Some(&argv_file)));
    let mut pool = WorkerPool::new(owned, 2).with_prefix("boss.pool");
    let status = pool.ensure().expect("workers");
    assert_eq!(status.ready, 2);
    let worker_pids: Vec<u32> = status
        .workers
        .iter()
        .map(|w| w.status.pid.expect("worker pid"))
        .collect();
    assert_eq!(
        manager.read_record("boss.pool-0").unwrap().owner.as_deref(),
        Some("boss")
    );
    // Workers learn their slot from --pool-index (the last spawned one wrote argv.json).
    let payload: Value = serde_json::from_slice(&fs::read(&argv_file).unwrap()).unwrap();
    let args: Vec<String> = serde_json::from_value(payload["args"].clone()).unwrap();
    let slot = arg_value(&args, "--pool-index").expect("--pool-index");
    assert!(slot == "0" || slot == "1", "{args:?}");

    // A worker of another owner, and a session whose name only looks like a worker.
    let mut other = manager.clone();
    other.owner = Some("bystander".to_string());
    other.start("bystander.pool-0").expect("foreign worker");
    manager
        .start("boss.pool-9")
        .expect("lookalike without owner");

    assert!(manager.stop("boss").unwrap());
    for pid in &worker_pids {
        wait_dead(*pid);
    }
    assert!(manager.read_record("boss.pool-0").is_none());
    assert!(manager.read_record("boss.pool-1").is_none());
    for survivor in ["bystander", "bystander.pool-0", "boss.pool-9"] {
        assert!(
            manager.status(survivor).unwrap().healthy,
            "{survivor} must keep running"
        );
    }

    // Stopping an owner that is not running (crashed, or already gone) still stops its
    // leftover workers.
    let mut ghost = manager.clone();
    ghost.owner = Some("ghost".to_string());
    ghost.start("ghost.pool-0").expect("orphaned worker");
    let orphan = manager.read_record("ghost.pool-0").unwrap().pid;
    assert!(!manager.stop("ghost").unwrap());
    wait_dead(orphan);
    assert!(manager.status("bystander.pool-0").unwrap().healthy);
    assert!(manager.status("boss.pool-9").unwrap().healthy);
}

#[test]
fn stop_with_kill_never_signals_unrelated_reused_pid_and_no_kill_spares_workers() {
    let dir = TempDir::new("pid-reuse-and-no-kill");
    let manager = SessionManager::new(
        Some(dir.path().to_path_buf()),
        ba_supervisor::ba_protocol::BaConfig::default(),
    );

    // Spawn an unrelated process whose start time is right now (within record_running's window)
    // and write a stale session record pointing at its PID.
    let mut foreign = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn sleep");
    let foreign_pid = foreign.id();
    std::fs::create_dir_all(&manager.sessions_dir).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let fake_record = serde_json::json!({
        "session_id": "reused",
        "pid": foreign_pid,
        "socket_path": manager.socket_path("reused").unwrap(),
        "token": "tok",
        "started_at": now,
        "log_file": manager.log_path("reused").unwrap(),
    });
    std::fs::write(
        manager.sessions_dir.join("reused.json"),
        serde_json::to_string(&fake_record).unwrap(),
    )
    .unwrap();
    assert!(manager.read_record("reused").is_some());

    let out = manager
        .stop_with("reused", Duration::from_millis(200), true)
        .unwrap();
    assert!(
        !out.was_running,
        "reused foreign PID must not count as running: {out:?}"
    );
    assert!(
        ba_supervisor::pid_alive(foreign_pid),
        "unrelated process was killed on PID reuse!"
    );
    let _ = foreign.kill();
    let _ = foreign.wait();

    // A pool worker whose process ignores SIGTERM must NOT be SIGKILLed when kill=false.
    let worker_sock = manager.socket_path("boss.pool-0").unwrap();
    let mut stubborn = std::process::Command::new("bash")
        .args([
            "-c",
            "trap '' TERM; while true; do sleep 1; done",
            "stub-worker",
            &worker_sock.to_string_lossy(),
        ])
        .spawn()
        .expect("spawn stubborn worker");
    std::thread::sleep(Duration::from_millis(50));
    let worker_pid = stubborn.id();
    let worker_record = serde_json::json!({
        "session_id": "boss.pool-0",
        "pid": worker_pid,
        "socket_path": worker_sock,
        "token": "tok",
        "started_at": now,
        "log_file": manager.log_path("boss.pool-0").unwrap(),
        "owner": "boss",
    });
    std::fs::write(
        manager.sessions_dir.join("boss.pool-0.json"),
        serde_json::to_string(&worker_record).unwrap(),
    )
    .unwrap();
    assert!(manager.read_record("boss.pool-0").is_some());

    let no_kill = manager
        .stop_with("boss", Duration::from_millis(150), false)
        .unwrap();
    assert_eq!(no_kill.workers_running, 1, "{no_kill:?}");
    assert!(
        ba_supervisor::pid_alive(worker_pid),
        "stop_with(..., kill=false) killed an owned worker!"
    );
    let _ = stubborn.kill();
    let _ = stubborn.wait();
}
