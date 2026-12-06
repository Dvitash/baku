//! RS-15 GPU shader-warmup test (opt-in).
//!
//! This is the only RS-15 test that renders, so it is ignored by default: the RTX
//! 5090 is shared with training. Run it when the GPU is free:
//!
//!   cargo test -p ba-daemon --test rs15_gpu_prewarm -- --ignored --test-threads=1
//!
//! Frames are deliberately tiny (160x90, Workbench, simplify_subdiv = 0) and the
//! daemon exits at the end, releasing Vulkan/Cycles VRAM.

use ba_daemon::ServerOptions;
use ba_protocol::{ProgressEvent, Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

struct Client {
    stream: UnixStream,
    id: u64,
}

impl Client {
    fn connect_retry(socket: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match UnixStream::connect(socket) {
                Ok(stream) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(180)));
                    return Self { stream, id: 0 };
                }
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "daemon never became ready: {}",
                        error
                    );
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    fn call(&mut self, cmd: &str, params: Value) -> Response {
        self.id += 1;
        let request = Request {
            id: Some(format!("gpu-{}", self.id)),
            cmd: cmd.to_string(),
            params,
            token: None,
            gpu_admitted: false,
        };
        write_frame(&mut self.stream, &request).expect("write request");
        let value: Value = read_frame(&mut self.stream)
            .expect("read frame")
            .expect("daemon closed");
        assert!(
            value.get("ok").is_some(),
            "expected Response, got {}",
            value
        );
        serde_json::from_value(value).expect("response decodes")
    }

    fn call_stream(&mut self, cmd: &str, params: Value) -> (Vec<ProgressEvent>, Response) {
        self.id += 1;
        let request = Request {
            id: Some(format!("gpu-{}", self.id)),
            cmd: cmd.to_string(),
            params,
            token: None,
            gpu_admitted: false,
        };
        write_frame(&mut self.stream, &request).expect("write request");
        let mut events = Vec::new();
        loop {
            let value: Value = read_frame(&mut self.stream)
                .expect("read frame")
                .expect("daemon closed");
            if value.get("ok").is_some() {
                return (
                    events,
                    serde_json::from_value(value).expect("response decodes"),
                );
            }
            events.push(serde_json::from_value(value).expect("progress event decodes"));
        }
    }
}

fn expect_ok(response: Response, what: &str) -> Value {
    assert!(response.ok, "{} failed: {:?}", what, response.error);
    response.result.unwrap_or(Value::Null)
}

fn temp_root() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("ba-rs15-gpu-{}-{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn client_scenario(socket: &Path) {
    let mut client = Client::connect_retry(socket);
    let ping = expect_ok(
        client.call("session.ping", json!({"init_gpu": true})),
        "ping",
    );
    let backend = ping["gpu"]["backend"].as_str().unwrap_or_default();
    assert!(
        !backend.is_empty() && backend != "NONE",
        "expected a GPU backend, got {ping}"
    );

    if let Some(scene) = std::env::var_os("BA_TEST_SCENE")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
    {
        expect_ok(
            client.call("session.open", json!({"path": scene.to_string_lossy()})),
            "session.open BA_TEST_SCENE",
        );
    } else {
        expect_ok(
            client.call(
                "session.reset",
                json!({"width": 160, "height": 90, "samples": 2}),
            ),
            "session.reset",
        );
        // An empty scene has no camera; prewarm renders through the active one.
        expect_ok(
            client.call(
                "camera.configure",
                json!({"name": "Cam", "location": [4, -4, 3], "look_at": [0, 0, 0], "set_active": true}),
            ),
            "camera.configure",
        );
    }

    let submitted = expect_ok(
        client.call(
            "pool.prewarm",
            json!({
                "mode": "workbench",
                "frames": 3,
                "width": 160,
                "height": 90,
                "samples": 1,
                "force": true,
                "background": true
            }),
        ),
        "pool.prewarm",
    );
    let job_id = submitted["job_id"].as_str().expect("job_id").to_string();
    let (events, finished) = client.call_stream(
        "job.wait",
        json!({"job_id": job_id, "stream_progress": true, "timeout_ms": 180_000}),
    );
    let finished = expect_ok(finished, "job.wait prewarm");
    assert_eq!(finished["state"], "succeeded");
    let result = &finished["result"];
    assert_eq!(result["prewarmed"], true, "prewarm result: {}", result);
    let render_events = events.iter().filter(|e| e.stage == "render").count();
    assert!(
        render_events >= 2,
        "expected per-frame progress events, got {:?}",
        events
    );
    eprintln!(
        "RS15 GPU prewarm: {} frames, {} progress events",
        result["frames"],
        events.len()
    );

    expect_ok(client.call("session.shutdown", json!({})), "shutdown");
}

#[test]
#[ignore = "needs GPU; run after training"]
fn rs15_gpu_prewarm_streams_render_progress() {
    let root = temp_root();
    let socket = root.join("ba-rs15-gpu.sock");
    let client_socket = socket.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket));

    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: "rs15-gpu".to_string(),
        token: None,
        gpu: true,
        idle_shutdown: Some(Duration::from_secs(5)),
        pool_index: None,
        owner_pid: None,
        config_path: Some(root.join("config.json")),
        prewarm_on_start: false,
        max_jobs_retained: 32,
        log_level: Some("info".to_string()),
    });

    let client_result = clients.join();
    assert!(served.is_ok(), "daemon error: {:?}", served.err());
    client_result.expect("GPU client scenario failed");
    assert!(!socket.exists(), "socket must be gone after shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
