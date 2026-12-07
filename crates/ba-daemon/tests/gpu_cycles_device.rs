//! A GPU session resolves Cycles' compute device at the first call that could render, reports it
//! as `gpu.cycles_device`, and GPU admission follows it: a Cycles render on the card takes a GPU
//! slot, one that stays on the CPU takes none. Machine-generic: when this machine has no usable
//! compute device (no CUDA/OptiX/HIP/oneAPI/Metal), the session reports CPU with a reason and
//! every Cycles render runs unadmitted, which this checks instead.
//!
//! Run with: cargo test -p ba-daemon --test gpu_cycles_device -- --ignored

use ba_daemon::ServerOptions;
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

fn temp_root() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "ba-gpu-cycles-device-{}-{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("create temp root");
    dir
}

fn connect(socket: &Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(300)))
                    .unwrap();
                return stream;
            }
            Err(error) => {
                assert!(Instant::now() < deadline, "daemon never listened: {error}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn ok(stream: &mut UnixStream, cmd: &str, params: Value) -> Value {
    let request = Request {
        id: Some(cmd.to_string()),
        cmd: cmd.to_string(),
        params: params.clone(),
        token: None,
        gpu_admitted: false,
    };
    write_frame(stream, &request).expect("write request");
    let value: Value = read_frame(stream)
        .expect("read response")
        .expect("daemon closed the connection");
    let response: Response = serde_json::from_value(value).expect("response decodes");
    assert!(response.ok, "{cmd} {params}: {:?}", response.error);
    response.result.unwrap_or(Value::Null)
}

fn gpu_state(stream: &mut UnixStream) -> Value {
    let ping = ok(stream, "session.ping", json!({}));
    let info = ok(stream, "session.info", json!({}));
    assert_eq!(
        ping["gpu"], info["gpu"],
        "ping and info report one gpu block"
    );
    ping["gpu"].clone()
}

fn scene_cycles_device(stream: &mut UnixStream) -> String {
    ok(stream, "rna.get", json!({"path": "scene.cycles.device"}))["value"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn render(stream: &mut UnixStream, path: &Path) -> Value {
    ok(
        stream,
        "render.frame",
        json!({"path": path, "engine": "CYCLES", "width": 64, "height": 36, "samples": 2}),
    )
}

/// One frame of the scene's engine through render.sequence, whose result names the device it
/// rendered on.
fn sequence(stream: &mut UnixStream, out_dir: &Path) -> Value {
    ok(
        stream,
        "render.sequence",
        json!({"out_dir": out_dir, "frame_start": 1, "frame_end": 1, "width": 64, "height": 36, "samples": 2}),
    )
}

/// Whether a render result took a GPU slot, and that its report is complete when it did.
fn took_a_slot(result: &Value) -> bool {
    match result.get("gpu_slot") {
        None | Some(Value::Null) => {
            assert!(
                result.get("gpu_wait_ms").is_none(),
                "no slot, so no wait is reported: {result}"
            );
            false
        }
        Some(slot) => {
            assert_eq!(slot["mode"], "slot", "{result}");
            assert!(result["gpu_wait_ms"].is_number(), "{result}");
            true
        }
    }
}

fn client_scenario(socket: &Path, root: &Path) {
    let mut stream = connect(socket);
    ok(
        &mut stream,
        "session.reset",
        json!({"width": 64, "height": 36}),
    );
    ok(
        &mut stream,
        "camera.configure",
        json!({"name": "Cam", "location": [4, -4, 3], "look_at": [0, 0, 0]}),
    );

    // Building a scene cannot render, so the device is not resolved yet: resolving enumerates
    // the card, and a GPU session that only inspects must leave it alone.
    let lazy = gpu_state(&mut stream);
    assert_eq!(lazy["enabled"], true, "{lazy}");
    assert_eq!(
        lazy["cycles_device"], "lazy",
        "nothing could render yet, so the device must not be resolved: {lazy}"
    );

    // Switching to Cycles resolves it, before any render has run.
    ok(
        &mut stream,
        "render.configure",
        json!({"engine": "CYCLES", "samples": 2, "width": 64, "height": 36}),
    );
    let gpu = gpu_state(&mut stream);
    let device = gpu["cycles_device"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        !matches!(device.as_str(), "" | "lazy" | "NONE"),
        "the gpu block must name the resolved Cycles device: {gpu}"
    );
    let on_card = device != "CPU";

    let first = render(&mut stream, &root.join("f1.png"));
    assert!(root.join("f1.png").exists(), "{first}");
    assert_eq!(first["engine"], "CYCLES", "{first}");
    let seq = sequence(&mut stream, &root.join("seq1"));
    assert_eq!(
        seq["device"],
        device.as_str(),
        "the device a render reports is the one the gpu block names: {seq}"
    );
    assert_eq!(
        took_a_slot(&first),
        on_card,
        "a render takes a GPU slot exactly when it uses the card ({device}): {first}"
    );
    // The resolved device holds for the session: the scene's value follows it and a render
    // leaves it alone.
    let expected_scene = if on_card { "GPU" } else { "CPU" };
    assert_eq!(scene_cycles_device(&mut stream), expected_scene, "{gpu}");

    if !on_card {
        // No usable compute device on this machine: the reason says so and nothing waits for
        // the card. That is the whole contract here.
        let reason = gpu["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("Cycles compute device"),
            "a GPU session without a compute device must say why: {gpu}"
        );
        return;
    }

    // Pinned to the CPU: reported as CPU, and the render takes no slot and waits for nothing.
    ok(
        &mut stream,
        "render.configure",
        json!({"cycles_device": "CPU"}),
    );
    let cpu_state = gpu_state(&mut stream);
    assert_eq!(cpu_state["cycles_device"], "CPU", "{cpu_state}");
    assert_eq!(scene_cycles_device(&mut stream), "CPU");
    let cpu = render(&mut stream, &root.join("f2.png"));
    assert_eq!(sequence(&mut stream, &root.join("seq2"))["device"], "CPU");
    assert!(
        !took_a_slot(&cpu),
        "a Cycles render on the CPU must not take or wait for a GPU slot: {cpu}"
    );
    // EEVEE still renders on the card in the same session, so it still takes a slot.
    let eevee = ok(
        &mut stream,
        "render.frame",
        json!({"path": root.join("f3.png"), "engine": "BLENDER_EEVEE", "width": 64, "height": 36, "samples": 1}),
    );
    assert!(took_a_slot(&eevee), "{eevee}");

    // Back to the configured default: the device and its admission come back.
    ok(
        &mut stream,
        "render.configure",
        json!({"cycles_device": "AUTO"}),
    );
    let back = gpu_state(&mut stream);
    assert_eq!(back["cycles_device"], device.as_str(), "{back}");
    assert_eq!(scene_cycles_device(&mut stream), "GPU");
    let again = render(&mut stream, &root.join("f4.png"));
    assert!(took_a_slot(&again), "{again}");
}

#[test]
#[ignore = "needs the GPU"]
fn a_gpu_session_resolves_reports_and_admits_its_cycles_device() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let config_path = root.join("config.json");
    // Private slot files and no VRAM gate: this test checks which renders ask for admission,
    // not how it shares the machine's slots with other sessions.
    fs::write(
        &config_path,
        json!({
            "gpu": true,
            "gpu_slots": 1,
            "gpu_min_free_mib": 0,
            "gpu_slot_prefix": root.join("slot"),
            "cycles_device": "AUTO",
        })
        .to_string(),
    )
    .expect("write config");

    let client_socket = socket.clone();
    let client_root = root.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket, &client_root));

    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: "teartest-fix-cycles-gpu-device".to_string(),
        token: None,
        gpu: true,
        idle_shutdown: Some(Duration::from_secs(1)),
        pool_index: None,
        owner_pid: None,
        config_path: Some(config_path),
        prewarm_on_start: false,
        max_jobs_retained: 16,
        log_level: Some("error".to_string()),
    });

    let client_result = clients.join();
    assert!(
        served.is_ok(),
        "daemon returned an error: {:?}",
        served.err()
    );
    client_result.expect("client scenario failed");
    let _ = fs::remove_dir_all(&root);
}
