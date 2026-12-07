//! A GPU-free daemon (gpu = false, the default) never opens the GPU: Workbench/EEVEE
//! renders, `session.ping {"init_gpu": true}` and CUDA/OptiX Cycles devices fail fast with
//! INVALID_STATE, Cycles renders run on the CPU, and the process holds no NVIDIA device.
//! Also covers render.configure keeping the Cycles device across incremental calls.

use ba_daemon::ServerOptions;
use ba_protocol::{ErrorCode, Request, Response, read_frame, write_frame};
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
        "ba-gpu-free-render-{}-{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("create temp root");
    dir
}

fn connect(socket: &Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(20)))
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

fn call(stream: &mut UnixStream, cmd: &str, params: Value) -> Response {
    let request = Request {
        id: Some(cmd.to_string()),
        cmd: cmd.to_string(),
        params,
        token: None,
        gpu_admitted: false,
    };
    write_frame(stream, &request).expect("write request");
    let value: Value = read_frame(stream)
        .expect("read response")
        .expect("daemon closed the connection");
    serde_json::from_value(value).expect("response decodes")
}

fn expect_gpu_free_error(stream: &mut UnixStream, cmd: &str, params: Value) -> String {
    let response = call(stream, cmd, params.clone());
    assert!(
        !response.ok,
        "{cmd} {params} must be refused in a GPU-free daemon: {:?}",
        response.result
    );
    let error = response.error.expect("error object");
    assert_eq!(
        error.code,
        ErrorCode::InvalidState,
        "{cmd} {params}: {}",
        error.message
    );
    assert!(
        error.message.contains("gpu = false"),
        "{cmd}: {}",
        error.message
    );
    let hint = error.fix_hint.unwrap_or_default();
    assert!(
        hint.contains("BLENDER_AGENT_GPU=1") && hint.contains("daemon restart"),
        "{cmd}: hint must say how to opt in to the GPU: {hint}"
    );
    hint
}

fn ok(stream: &mut UnixStream, cmd: &str, params: Value) -> Value {
    let response = call(stream, cmd, params.clone());
    assert!(response.ok, "{cmd} {params}: {:?}", response.error);
    response.result.unwrap_or(Value::Null)
}

fn cycles_device(stream: &mut UnixStream) -> String {
    let value = ok(stream, "rna.get", json!({"path": "scene.cycles.device"}));
    value["value"].as_str().unwrap_or_default().to_string()
}

/// Device nodes of the GPU this process has open (/dev/nvidia*, /dev/dri/*).
fn open_gpu_devices() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/proc/self/fd") else {
        return Vec::new();
    };
    entries
        .filter_map(|e| fs::read_link(e.ok()?.path()).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| p.starts_with("/dev/nvidia") || p.starts_with("/dev/dri/"))
        .collect()
}

/// Whether nvidia-smi lists this process as a GPU compute/graphics user (None: no nvidia-smi).
fn listed_by_nvidia_smi() -> Option<bool> {
    let out = std::process::Command::new("nvidia-smi")
        .args(["--query-compute-apps=pid", "--format=csv,noheader"])
        .output()
        .ok()?;
    let pid = std::process::id().to_string();
    let compute = String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.trim() == pid);
    let all = std::process::Command::new("nvidia-smi").output().ok()?;
    let graphics = String::from_utf8_lossy(&all.stdout)
        .split_whitespace()
        .any(|w| w == pid);
    Some(compute || graphics)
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
    let out = root.join("out.png").to_string_lossy().into_owned();
    let seq = root.join("seq").to_string_lossy().into_owned();

    // The gpu state names the Cycles device of this session (the CPU) and why it has no GPU.
    let gpu = ok(&mut stream, "session.ping", json!({}))["gpu"].clone();
    assert_eq!(gpu["enabled"], false, "{gpu}");
    assert_eq!(gpu["cycles_device"], "CPU", "{gpu}");
    assert!(
        gpu["reason"].as_str().is_some_and(|r| !r.is_empty()),
        "a GPU-free session must say why: {gpu}"
    );

    // Workbench / EEVEE need Vulkan: refused, never lazily initialised.
    for mode in ["workbench", "eevee_fast", "eevee_full"] {
        let hint = expect_gpu_free_error(
            &mut stream,
            "render.frame",
            json!({"preset": mode, "width": 32, "height": 18}),
        );
        assert!(
            hint.starts_with("Retry this call with {\"engine\": \"CYCLES\"}"),
            "the per-call alternative comes before the restart: {hint}"
        );
    }
    expect_gpu_free_error(
        &mut stream,
        "render.frame",
        json!({"engine": "BLENDER_WORKBENCH", "path": out, "width": 32, "height": 18}),
    );
    ok(
        &mut stream,
        "render.configure",
        json!({"engine": "BLENDER_EEVEE"}),
    );
    let hint = expect_gpu_free_error(
        &mut stream,
        "render.frame",
        json!({"path": out, "width": 32, "height": 18}),
    );
    assert!(
        hint.starts_with("Retry this call with {\"engine\": \"CYCLES\"}"),
        "render.frame leads with its own GPU-free retry: {hint}"
    );
    // The retry the hint names renders here and leaves the scene's engine alone.
    ok(
        &mut stream,
        "render.frame",
        json!({"path": out, "width": 32, "height": 18, "samples": 1, "engine": "CYCLES"}),
    );
    let engine = ok(
        &mut stream,
        "rna.get",
        json!({"path": "scene.render.engine"}),
    );
    assert_eq!(engine["value"], "BLENDER_EEVEE");
    expect_gpu_free_error(
        &mut stream,
        "render.contact_sheet",
        json!({"frames": [1, 2], "path": out}),
    );
    // Tiling frames already on disk renders nothing, so it works here and takes no GPU slot.
    let sheet_path = root.join("sheet.png");
    let sheet = ok(
        &mut stream,
        "render.contact_sheet",
        json!({"images": [{"path": out, "frame": 7}, {"path": out, "frame": 8}], "path": sheet_path}),
    );
    assert!(sheet_path.exists(), "{sheet}");
    assert_eq!(sheet["frames"], json!([7, 8]));
    assert!(sheet.get("gpu_slot").is_none(), "{sheet}");
    expect_gpu_free_error(
        &mut stream,
        "render.sequence",
        json!({"frame_start": 1, "frame_end": 2, "out_dir": seq}),
    );
    expect_gpu_free_error(&mut stream, "session.ping", json!({"init_gpu": true}));
    expect_gpu_free_error(
        &mut stream,
        "render.configure",
        json!({"cycles_device": "OPTIX"}),
    );

    // Switching to Cycles defaults to the CPU here (config.cycles_device is OPTIX).
    ok(
        &mut stream,
        "render.configure",
        json!({"engine": "CYCLES", "samples": 2}),
    );
    assert_eq!(cycles_device(&mut stream), "CPU");

    // Incremental calls keep the device (they used to re-apply the config default).
    ok(
        &mut stream,
        "rna.set",
        json!({"path": "scene.cycles.device", "value": "GPU"}),
    );
    ok(&mut stream, "render.configure", json!({"samples": 3}));
    assert_eq!(cycles_device(&mut stream), "GPU");
    ok(&mut stream, "render.configure", json!({"engine": "CYCLES"}));
    assert_eq!(cycles_device(&mut stream), "GPU");
    ok(
        &mut stream,
        "render.configure",
        json!({"cycles_device": "CPU"}),
    );
    ok(&mut stream, "render.configure", json!({"width": 48}));
    assert_eq!(cycles_device(&mut stream), "CPU");

    // A GPU device preference is stored but not applied in a GPU-free session.
    ok(
        &mut stream,
        "config.set",
        json!({"cycles_device": "OPTIX", "persist": false}),
    );
    ok(
        &mut stream,
        "render.configure",
        json!({"engine": "BLENDER_EEVEE"}),
    );
    ok(&mut stream, "render.configure", json!({"engine": "CYCLES"}));
    assert_eq!(cycles_device(&mut stream), "CPU");

    // Cycles renders run on the CPU even when the scene asks for the GPU.
    ok(
        &mut stream,
        "rna.set",
        json!({"path": "scene.cycles.device", "value": "GPU"}),
    );
    let frame = ok(
        &mut stream,
        "render.frame",
        json!({"path": out, "width": 32, "height": 18, "samples": 2}),
    );
    assert!(
        Path::new(&out).exists(),
        "Cycles CPU render wrote nothing: {frame}"
    );
    assert_eq!(
        cycles_device(&mut stream),
        "GPU",
        "render must not rewrite the scene device"
    );
    assert!(
        frame.get("gpu_slot").is_none() && frame.get("gpu_wait_ms").is_none(),
        "a CPU render must not take or wait for a GPU slot: {frame}"
    );

    let devices = open_gpu_devices();
    assert!(
        devices.is_empty(),
        "GPU-free daemon opened GPU devices: {devices:?}"
    );
    assert_ne!(
        listed_by_nvidia_smi(),
        Some(true),
        "nvidia-smi lists the GPU-free daemon as a GPU user"
    );
}

#[test]
fn gpu_free_daemon_never_touches_the_gpu() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let config_path = root.join("config.json");

    let client_socket = socket.clone();
    let client_root = root.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket, &client_root));

    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: "teartest-fix-render-gpu-free".to_string(),
        token: None,
        gpu: false,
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
