//! Job ordering regression test (GPU-free, like rs15_daemon.rs).
//!
//! Covers BUG-4 from the tear 'jobs' MBT and the plane split it led to:
//! * a scene command runs after every job queued before it: a background
//!   object.set queued while another client's synchronous python.exec occupies the
//!   actor is visible to a synchronous probe sent after it (the probe's request
//!   used to overtake the job's wake-up in the actor channel);
//! * control-plane commands (session.ping, job.status/list/cancel, config.get,
//!   pool.status, session.shutdown) answer while a long job runs and others are
//!   queued, instead of waiting behind the queue.
//!
//! Blender can be initialised only once per process, so the daemon runs on the
//! test's main thread and the scenario drives it from helper threads.

use ba_daemon::ServerOptions;
use ba_protocol::{Request, Response, read_frame, write_frame};
use ba_spec::SpecRegistry;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const TOKEN: &str = "teartest-fix-actor-sync-after-queued-token";
const SESSION: &str = "teartest-fix-actor-sync-after-queued";
/// Load-tolerant bound for a control answer; the jobs it races take several seconds.
const CONTROL_BOUND: Duration = Duration::from_secs(1);

fn temp_root() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("ba-job-order-{}-{}", std::process::id(), nanos));
    fs::create_dir_all(&dir).expect("create temp root");
    dir
}

struct Client {
    stream: UnixStream,
    next_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        Ok(Self { stream, next_id: 0 })
    }

    fn connect_retry(socket: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match Self::connect(socket) {
                Ok(client) => return client,
                Err(error) => {
                    if Instant::now() >= deadline {
                        panic!(
                            "daemon never accepted a connection on {:?}: {}",
                            socket, error
                        );
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    fn call(&mut self, cmd: &str, params: Value) -> Response {
        self.next_id += 1;
        let request = Request {
            id: Some(format!("req-{}", self.next_id)),
            cmd: cmd.to_string(),
            params,
            token: Some(TOKEN.to_string()),
            gpu_admitted: false,
        };
        write_frame(&mut self.stream, &request).expect("write request");
        let value: Value = read_frame(&mut self.stream)
            .expect("read response frame")
            .expect("daemon closed the connection");
        serde_json::from_value(value).expect("response decodes")
    }
}

fn ok(response: Response, what: &str) -> Value {
    if !response.ok {
        panic!("{} failed: {:?}", what, response.error);
    }
    response.result.unwrap_or(Value::Null)
}

fn job_id_from(value: &Value) -> String {
    value["job_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no job_id in {}", value))
        .to_string()
}

fn job_state(client: &mut Client, job_id: &str) -> String {
    let view = ok(
        client.call("job.status", json!({ "job_id": job_id })),
        "job.status",
    );
    view["state"].as_str().unwrap_or_default().to_string()
}

fn wait_until_running(client: &mut Client, job_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match job_state(client, job_id).as_str() {
            "running" => return,
            "succeeded" | "failed" | "cancelled" => {
                panic!("job {} finished while we waited for it to run", job_id)
            }
            _ => {}
        }
        assert!(Instant::now() < deadline, "job {} never started", job_id);
        thread::sleep(Duration::from_millis(10));
    }
}

fn submit_selftest(client: &mut Client, steps: u32) -> String {
    let accepted = ok(
        client.call(
            "daemon.selftest",
            json!({"background": true, "steps": steps, "step_ms": 25}),
        ),
        "daemon.selftest submit",
    );
    job_id_from(&accepted)
}

/// Call a control command and require an answer within CONTROL_BOUND.
fn timed(client: &mut Client, cmd: &str, params: Value) -> Value {
    let started = Instant::now();
    let response = client.call(cmd, params);
    let elapsed = started.elapsed();
    assert!(
        elapsed < CONTROL_BOUND,
        "{} took {:?} while a job ran; control commands must not wait for jobs",
        cmd,
        elapsed
    );
    ok(response, cmd)
}

fn validate_result(registry: &SpecRegistry, cmd: &str, result: &Value) {
    let spec = registry
        .get(cmd)
        .unwrap_or_else(|| panic!("no spec registered for {}", cmd));
    let errs = ba_spec::validator::validate_params(result, &spec.result_schema);
    assert!(
        errs.is_empty(),
        "{} result violates its result_schema: {}\nresult: {}",
        cmd,
        errs.join("; "),
        result
    );
}

/// BUG-4: a job queued while the actor is busy runs before a scene request sent
/// after it. Returns false when the trial could not set up the race (the job was
/// not still queued when the probe was sent).
fn queued_write_is_visible(socket: &Path, trial: u32) -> bool {
    let busy_socket = socket.to_path_buf();
    let busy = thread::spawn(move || {
        let mut a = Client::connect_retry(&busy_socket);
        ok(
            a.call(
                "python.exec",
                json!({"code": "import time; time.sleep(1.0)"}),
            ),
            "busy python.exec",
        );
    });
    thread::sleep(Duration::from_millis(200));

    let mut b = Client::connect_retry(socket);
    let key = format!("p{}", trial);
    let accepted = ok(
        b.call(
            "object.set",
            json!({"background": true, "name": "J0", "custom_props": {key.clone(): trial}}),
        ),
        "background object.set",
    );
    let job_id = job_id_from(&accepted);
    let raced = job_state(&mut b, &job_id) == "queued";

    let mut c = Client::connect_retry(socket);
    let probe = ok(
        c.call(
            "python.exec",
            json!({"code": format!("import bpy\nresult = '{}' in bpy.data.objects['J0'].keys()", key)}),
        ),
        "probe python.exec",
    );
    busy.join().expect("busy client");
    let done = ok(
        b.call("job.wait", json!({"job_id": job_id, "timeout_ms": 10000})),
        "job.wait",
    );
    assert_eq!(done["state"], "succeeded", "{}", done);
    assert_eq!(
        probe["result"], true,
        "a scene request ran before the job queued ahead of it (job {}, trial {})",
        job_id, trial
    );
    raced
}

fn client_scenario(socket: &Path) {
    let registry = SpecRegistry::load_all();
    let mut client = Client::connect_retry(socket);
    ok(
        client.call("object.create", json!({"type": "empty", "name": "J0"})),
        "object.create",
    );

    // 1. Scene reads see writes queued before them.
    let mut raced = 0;
    for trial in 0..5 {
        if queued_write_is_visible(socket, trial) {
            raced += 1;
        }
        if raced >= 2 {
            break;
        }
    }
    assert!(
        raced > 0,
        "the job never stayed queued behind the busy client"
    );

    // 2. Control commands answer while a long job runs and another is queued.
    let long = submit_selftest(&mut client, 400);
    wait_until_running(&mut client, &long);
    let queued = submit_selftest(&mut client, 1);
    assert_eq!(job_state(&mut client, &queued), "queued");

    let pong = timed(&mut client, "session.ping", json!({}));
    assert_eq!(pong["pong"], true);
    assert_eq!(pong["session_id"], SESSION);
    validate_result(&registry, "session.ping", &pong);
    let status = timed(&mut client, "job.status", json!({"job_id": long}));
    assert_eq!(status["state"], "running", "{}", status);
    timed(&mut client, "job.list", json!({}));
    let config = timed(&mut client, "config.get", json!({}));
    validate_result(&registry, "config.get", &config);
    let pool = timed(&mut client, "pool.status", json!({}));
    assert_eq!(pool["session_id"], SESSION);
    validate_result(&registry, "pool.status", &pool);
    let cancelled = timed(&mut client, "job.cancel", json!({"job_id": long}));
    assert_eq!(cancelled["cancelled"], true, "{}", cancelled);
    let long_done = ok(
        client.call("job.wait", json!({"job_id": long, "timeout_ms": 10000})),
        "job.wait long",
    );
    assert_eq!(long_done["state"], "cancelled", "{}", long_done);
    let queued_done = ok(
        client.call("job.wait", json!({"job_id": queued, "timeout_ms": 10000})),
        "job.wait queued",
    );
    assert_eq!(queued_done["state"], "succeeded", "{}", queued_done);

    // 3. session.shutdown answers during a long job and stops the daemon.
    let last = submit_selftest(&mut client, 400);
    wait_until_running(&mut client, &last);
    let bye = timed(&mut client, "session.shutdown", json!({}));
    assert_eq!(bye["bye"], true);
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(10);
    while socket.exists() {
        assert!(
            Instant::now() < deadline,
            "daemon still serving 10 s after session.shutdown"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn scene_requests_follow_queued_jobs_and_control_does_not_wait() {
    let root = temp_root();
    let socket = root.join("ba-job-order.sock");
    let config_path = root.join("config.json");

    let client_socket = socket.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket));

    // Blender init (init_gpu = false) happens on this thread, exactly once.
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: SESSION.to_string(),
        token: Some(TOKEN.to_string()),
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(2)),
        pool_index: Some(1),
        owner_pid: None,
        config_path: Some(config_path),
        prewarm_on_start: false,
        max_jobs_retained: 64,
        log_level: Some("error".to_string()),
    });

    let client_result = clients.join();
    assert!(
        served.is_ok(),
        "daemon returned an error: {:?}",
        served.err()
    );
    client_result.expect("client scenario failed");
    assert!(!socket.exists(), "socket file must not survive shutdown");

    let _ = fs::remove_dir_all(&root);
}
