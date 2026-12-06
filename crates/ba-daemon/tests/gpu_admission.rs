//! GPU admission end to end, GPU-free: two real daemons share one machine-wide GPU slot
//! (config gpu_slots = 1, gpu_slots_for_cpu_renders so their Cycles CPU renders take slots like
//! GPU renders do). A render queues while another process holds the slot, reports gpu_wait_ms,
//! a queued background render is cancellable with job.cancel, a synchronous one gives up at
//! config.default_timeout_ms, and the slot is free again as soon as a render returns.

use ba_spec::SpecRegistry;
use ba_supervisor::gpu_slot;
use ba_supervisor::{SessionClient, SessionManager, SupervisorError, pid_alive};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PREFIX: &str = "teartest-gpu-admission";

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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

fn manager(root: &Path, config: Value) -> SessionManager {
    manager_with(root, config, false)
}

fn manager_with(root: &Path, config: Value, gpu: bool) -> SessionManager {
    let config_file = root.join("config.json");
    std::fs::write(&config_file, config.to_string()).unwrap();
    let base = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("cache")),
        idle_shutdown_secs: 120,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    let launcher = ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
        .env("BLENDER_AGENT_CONFIG", config_file.as_os_str());
    manager.set_daemon_launcher(if gpu {
        launcher
    } else {
        // Exercise the unknown-probe path on every machine.
        launcher.env("BLENDER_AGENT_GPU_MEMORY_PROBE", "none")
    });
    manager.set_init_gpu(gpu);
    manager.set_boot_timeout(Duration::from_secs(60));
    manager.set_call_timeout(Duration::from_secs(300));
    manager
}

fn call(client: &SessionClient, cmd: &str, params: Value) -> Value {
    let result = client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"));
    if let Some(spec) = SpecRegistry::load_all().get(cmd)
        && cmd.starts_with("render.")
        && params.get("background").is_none()
    {
        let errors = ba_spec::validate_params(&result, &spec.result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} result does not match its schema: {errors:?}\n{result}"
        );
    }
    result
}

fn remote_error(result: Result<Value, SupervisorError>) -> ba_supervisor::ba_protocol::ErrorBody {
    match result {
        Err(SupervisorError::Remote(body)) => body,
        other => panic!("expected a daemon error, got {other:?}"),
    }
}

fn job_state(client: &SessionClient, id: &str) -> Value {
    call(client, "job.status", json!({"job_id": id}))
}

/// Cycles on the CPU at a tiny size; samples set how long one frame takes.
fn scene(samples: u32) -> String {
    format!(
        "import bpy\nsc = bpy.context.scene\nsc.render.engine = 'CYCLES'\nsc.cycles.device = 'CPU'\nsc.cycles.samples = {samples}\nsc.cycles.use_denoising = False\nsc.render.resolution_x, sc.render.resolution_y, sc.render.resolution_percentage = 64, 36, 100\nsc.frame_start, sc.frame_end = 1, 8"
    )
}

#[test]
fn two_daemons_share_one_gpu_slot() {
    let root = std::env::temp_dir().join(format!("ba-gpu-admission-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let tmp = Tmp(root);
    let prefix = tmp.0.join("slots").join("gpu-slot");
    let manager = manager(
        &tmp.0,
        json!({
            "gpu_slots": 1,
            "gpu_slots_for_cpu_renders": true,
            "gpu_slot_prefix": prefix,
            "gpu_min_free_mib": 1000,
        }),
    );
    let _cleanup = Cleanup(manager.clone());
    let a = manager
        .ensure_running(&format!("{PREFIX}-a"))
        .expect("daemon a");
    let b = manager
        .ensure_running(&format!("{PREFIX}-b"))
        .expect("daemon b");
    call(&a, "python.exec", json!({"code": scene(512)}));
    call(&b, "python.exec", json!({"code": scene(1)}));
    let out = |name: &str| tmp.0.join(name).to_string_lossy().into_owned();

    // Uncontended: the render takes slot 1 at once and reports it; the probe is unknown, so the
    // VRAM check is skipped with one VRAM_UNKNOWN warning per daemon.
    let first = call(&b, "render.frame", json!({"out": out("b0.png")}));
    assert_eq!(first["gpu_slot"]["slot"], 1, "{first}");
    assert_eq!(first["gpu_slot"]["slots"], 1);
    assert_eq!(first["gpu_slot"]["waited_for"], Value::Null);
    assert_eq!(first["gpu_slot"]["vram_check"], "unknown");
    assert_eq!(
        first["gpu_slot"]["warnings"][0]["code"], "VRAM_UNKNOWN",
        "{first}"
    );
    assert!(first["gpu_wait_ms"].as_f64().unwrap() < 1000.0, "{first}");
    let second = call(&b, "render.frame", json!({"out": out("b1.png")}));
    assert_eq!(
        second["gpu_slot"]["warnings"],
        json!([]),
        "warned once: {second}"
    );
    // Released as soon as the render returned.
    assert!(gpu_slot::try_acquire(&prefix, 1).unwrap().is_some());
    // Commands that do not render take no slot and get no GPU fields.
    let inspect = call(&b, "scene.inspect", json!({}));
    assert!(inspect.get("gpu_wait_ms").is_none());

    // Another process (here the test, like a flock wrapper) holds the slot: a background render
    // queues, and job.cancel stops it before it ever renders.
    let held = gpu_slot::try_acquire(&prefix, 1)
        .unwrap()
        .expect("slot free");
    let job = call(
        &b,
        "render.frame",
        json!({"out": out("queued.png"), "background": true}),
    );
    let id = job["job_id"].as_str().unwrap().to_string();
    std::thread::sleep(Duration::from_millis(600));
    let view = job_state(&b, &id);
    assert_eq!(view["state"], "running", "{view}");
    assert_eq!(view["stage"], "gpu_wait", "{view}");
    assert!(!Path::new(&out("queued.png")).exists());
    call(&b, "job.cancel", json!({"job_id": id}));
    let done = call(&b, "job.wait", json!({"job_id": id, "timeout_s": 20}));
    assert_eq!(done["state"], "cancelled", "{done}");
    assert!(!Path::new(&out("queued.png")).exists());

    // A synchronous render gives up at config.default_timeout_ms with TIMEOUT.
    call(
        &b,
        "config.set",
        json!({"values": {"default_timeout_ms": 400}, "persist": false}),
    );
    let started = Instant::now();
    let error = remote_error(b.call("render.frame", json!({"out": out("timeout.png")})));
    assert_eq!(
        error.code,
        ba_supervisor::ba_protocol::ErrorCode::Timeout,
        "{error:?}"
    );
    assert!(error.message.contains("GPU slot"), "{}", error.message);
    assert!(started.elapsed() >= Duration::from_millis(390));
    call(
        &b,
        "config.set",
        json!({"values": {"default_timeout_ms": 600000}, "persist": false}),
    );
    drop(held);

    // Two daemons: a's slow sequence holds the slot; b's render queues until a's is done.
    let job = call(
        &a,
        "render.sequence",
        json!({"out_dir": out("seq-a"), "frame_start": 1, "frame_end": 4, "background": true}),
    );
    let a_id = job["job_id"].as_str().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let view = job_state(&a, &a_id);
        if view["state"] == "running" && gpu_slot::try_acquire(&prefix, 1).unwrap().is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "a never took the slot: {view}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let queued = call(&b, "render.frame", json!({"out": out("b2.png")}));
    let a_view = job_state(&a, &a_id);
    assert_eq!(
        a_view["state"], "succeeded",
        "b rendered while a held the only slot: {a_view}"
    );
    assert_eq!(queued["gpu_slot"]["waited_for"], "slot", "{queued}");
    assert!(queued["gpu_wait_ms"].as_f64().unwrap() > 50.0, "{queued}");
    let a_result = call(&a, "job.wait", json!({"job_id": a_id, "timeout_s": 5}));
    assert_eq!(a_result["result"]["gpu_slot"]["slot"], 1, "{a_result}");
    assert!(gpu_slot::try_acquire(&prefix, 1).unwrap().is_some());
}

/// A session's pool counts as one GPU job: with one slot, two workers render a sequence under
/// the session's slot (no deadlock, no second slot), and the slot is busy while they render.
#[test]
fn pool_workers_render_under_their_sessions_slot() {
    let root = std::env::temp_dir().join(format!("ba-gpu-admission-pool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let tmp = Tmp(root);
    let prefix = tmp.0.join("slots").join("gpu-slot");
    let manager = manager(
        &tmp.0,
        json!({
            "gpu_slots": 1,
            "gpu_slots_for_cpu_renders": true,
            "gpu_slot_prefix": prefix,
            "max_workers": 2,
        }),
    );
    let _cleanup = Cleanup(manager.clone());
    let a = manager
        .ensure_running(&format!("{PREFIX}-pool"))
        .expect("daemon");
    call(&a, "python.exec", json!({"code": scene(1024)}));
    call(&a, "pool.scale", json!({"size": 2}));
    let job = call(
        &a,
        "render.sequence",
        json!({"out_dir": tmp.0.join("seq"), "workers": 2, "background": true}),
    );
    let id = job["job_id"].as_str().unwrap().to_string();
    let mut saw_busy = false;
    let deadline = Instant::now() + Duration::from_secs(120);
    let done = loop {
        let view = job_state(&a, &id);
        if view["state"] == "running" {
            saw_busy |= gpu_slot::try_acquire(&prefix, 1).unwrap().is_none();
        }
        if ba_commands_terminal(&view) {
            break view;
        }
        assert!(
            Instant::now() < deadline,
            "pool render never finished: {view}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(done["state"], "succeeded", "{done}");
    let result = &done["result"];
    assert_eq!(result["workers"], 2, "{result}");
    assert_eq!(result["frames_rendered"], 8, "{result}");
    assert_eq!(result["gpu_slot"]["slot"], 1, "{result}");
    assert!(
        saw_busy,
        "the session held the slot while its workers rendered"
    );
    assert!(gpu_slot::try_acquire(&prefix, 1).unwrap().is_some());
}

/// Two GPU daemons, one slot, the machine's real VRAM probe: a GPU render queues behind the
/// other daemon's, and the uncontended acquire cost (with and without the VRAM check) is printed.
#[test]
#[ignore = "needs the GPU; run through the machine's GPU gate"]
fn gpu_daemons_queue_for_one_slot() {
    let root = std::env::temp_dir().join(format!("ba-gpu-admission-gpu-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let tmp = Tmp(root);
    let prefix = tmp.0.join("slots").join("gpu-slot");
    let manager = manager_with(
        &tmp.0,
        json!({"gpu_slots": 1, "gpu_slot_prefix": prefix, "gpu_min_free_mib": 1}),
        true,
    );
    let _cleanup = Cleanup(manager.clone());
    let a = manager
        .ensure_running(&format!("{PREFIX}-gpu-a"))
        .expect("daemon a");
    let b = manager
        .ensure_running(&format!("{PREFIX}-gpu-b"))
        .expect("daemon b");
    let out = |name: &str| tmp.0.join(name).to_string_lossy().into_owned();
    let preview = |name: &str| {
        call(
            &b,
            "render.preview",
            json!({"preview_mode": "workbench", "width": 320, "height": 180, "out": out(name)}),
        )
    };

    preview("warm.png");
    let checked = preview("checked.png");
    let probe = ba_supervisor::vram::backend();
    let expected = if probe == ba_supervisor::GpuMemoryBackend::None {
        "unknown"
    } else {
        "ok"
    };
    assert_eq!(checked["gpu_slot"]["vram_check"], expected, "{checked}");
    if expected == "ok" {
        assert!(checked["gpu_slot"]["free_vram_mib"].as_u64().unwrap() > 0);
    }
    call(
        &b,
        "config.set",
        json!({"values": {"gpu_min_free_mib": 0}, "persist": false}),
    );
    let unchecked = preview("unchecked.png");
    assert_eq!(unchecked["gpu_slot"]["vram_check"], "off", "{unchecked}");
    eprintln!(
        "GPU_ADMISSION_BENCH uncontended gpu_wait_ms: with VRAM check ({}) {} ms, without {} ms; render_ms {}",
        probe.name(),
        checked["gpu_wait_ms"],
        unchecked["gpu_wait_ms"],
        unchecked["render_ms"]
    );

    // a's Cycles GPU sequence holds the slot; b's preview queues until it is done.
    call(
        &a,
        "python.exec",
        json!({"code": "sc = bpy.context.scene
sc.render.engine = 'CYCLES'
sc.cycles.samples = 2048
sc.cycles.use_denoising = False
sc.render.resolution_x, sc.render.resolution_y = 320, 180"}),
    );
    let job = call(
        &a,
        "render.sequence",
        json!({"out_dir": out("seq-a"), "frame_start": 1, "frame_end": 6, "background": true}),
    );
    let a_id = job["job_id"].as_str().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let view = job_state(&a, &a_id);
        if view["state"] == "running" && gpu_slot::try_acquire(&prefix, 1).unwrap().is_none() {
            break;
        }
        assert!(
            !ba_commands_terminal(&view),
            "a finished before b could queue: {view}"
        );
        assert!(Instant::now() < deadline, "a never took the slot: {view}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let queued = preview("queued.png");
    let a_view = job_state(&a, &a_id);
    assert_eq!(a_view["state"], "succeeded", "{a_view}");
    assert_eq!(queued["gpu_slot"]["waited_for"], "slot", "{queued}");
    eprintln!(
        "GPU_ADMISSION_BENCH queued preview gpu_wait_ms {} behind a {} ms sequence",
        queued["gpu_wait_ms"],
        call(&a, "job.wait", json!({"job_id": a_id}))["result"]["total_ms"]
    );
}

fn ba_commands_terminal(view: &Value) -> bool {
    matches!(
        view["state"].as_str(),
        Some("succeeded" | "failed" | "cancelled")
    )
}
