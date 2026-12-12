//! Bounded GPU residency meets durable parking: five logical sessions on one GPU host with
//! default cap 3 on CPU, 2 in the hardware gate. Extra sessions park the oldest idle workers, a
//! running job is never evicted, and the parked worker's exact unsaved scene, packed image with
//! a relative path and snapshots come back before it answers the waking call.
//!
//! The integration test is opt-in because it needs a real GPU and real daemons:
//!
//!   cargo test -p ba-daemon --test parking -- --ignored
//!
//! The other tests are GPU-free: the host policy file and the residency permit domain.

use ba_supervisor::ba_protocol::BaConfig;
use ba_supervisor::ba_protocol::config::{
    DEFAULT_MAX_GPU_SESSIONS, DEFAULT_MAX_PARKED_BYTES, DEFAULT_PARKED_TTL_SECS, HOST_POLICY_KEYS,
};
use ba_supervisor::residency::{Permit, residency_dir};
use ba_supervisor::{DaemonLauncher, SessionClient, SessionManager};
use image::{Rgba, RgbaImage};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const K: usize = 3;
const GIB: u64 = 1024 * 1024 * 1024;
const NAMES: [&str; 5] = ["park-a", "park-b", "park-c", "park-d", "park-e"];

/// Tests that set BAKU_GPU_SLOT_PREFIX (directly or through a spawned manager) take turns.
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        // /tmp: socket paths must fit in 100 bytes (macOS's $TMPDIR alone is 53).
        let dir = Path::new("/tmp").join(format!("ba-parking-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stops every session of the test's runtime dir, even on panic.
struct Cleanup(SessionManager);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for name in NAMES {
            let _ = self.0.stop(name);
        }
        for record in self.0.list_records() {
            let _ = self.0.stop(&record.session_id);
        }
    }
}

fn manager(root: &Path, gpu: bool) -> SessionManager {
    // Shared hardware CI admits at most two simultaneous GPU contexts.
    let limit = if gpu { 2 } else { K };
    let prefix = root.join("slots").join("gpu-slot");
    let config_file = root.join("config.json");
    std::fs::write(
        &config_file,
        json!({
            "gpu": gpu,
            "gpu_slots": 2,
            "gpu_min_free_mib": 0,
            "gpu_slot_prefix": prefix.display().to_string(),
            "idle_shutdown_secs": 3600,
            "max_gpu_sessions": limit,
            "max_parked_bytes": 4 * GIB,
            "parked_ttl_secs": 24 * 60 * 60,
        })
        .to_string(),
    )
    .unwrap();
    let base = BaConfig {
        cache_dir: Some(root.join("cache")),
        idle_shutdown_secs: 3600,
        gpu_slot_prefix: Some(prefix.clone()),
        max_gpu_sessions: limit,
        max_parked_bytes: 4 * GIB,
        parked_ttl_secs: 24 * 60 * 60,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    manager.set_daemon_launcher(
        DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BAKU_CONFIG", config_file.as_os_str())
            .env("BAKU_GPU_SLOT_PREFIX", prefix.as_os_str())
            .env("BAKU_GPU_SLOTS", "2")
            .env("BAKU_GPU_MIN_FREE_MIB", "0")
            .env("HOME", root.join("home").as_os_str())
            .env("XDG_CACHE_HOME", root.join("cache").as_os_str()),
    );
    if !gpu {
        manager
            .daemon
            .env
            .push(("BAKU_TEST_CPU_RESIDENCY".into(), "1".into()));
    }
    manager.set_init_gpu(gpu);
    manager
}

fn call(client: &SessionClient, cmd: &str, params: Value) -> Value {
    client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"))
}

fn script(client: &SessionClient, code: &str) -> Value {
    call(
        client,
        "script.run",
        json!({"code": code, "timeout_ms": 180_000}),
    )["result"]
        .clone()
}

fn live_pids(manager: &SessionManager) -> Vec<u32> {
    NAMES
        .iter()
        .filter(|name| manager.read_record(name).is_some())
        .filter_map(|name| manager.liveness(name).ok().and_then(|l| l.pid()))
        .collect()
}

fn daemon_pid(manager: &SessionManager, name: &str) -> u32 {
    manager
        .liveness(name)
        .expect("liveness")
        .pid()
        .unwrap_or_else(|| panic!("{name} has no live daemon"))
}

fn process_gone(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) != 0 }
}

fn wait_for(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !done() {
        assert!(Instant::now() < deadline, "{what} within {timeout:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn log_tail(manager: &SessionManager, name: &str) -> String {
    let log = std::fs::read_to_string(manager.log_path(name).unwrap()).unwrap_or_default();
    log.lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Starts a session while sampling the live count, so no stage can hold K+1 workers.
fn open_sampling(manager: &SessionManager, name: &str) -> SessionClient {
    let starter = manager.clone();
    let wanted = name.to_string();
    let handle = std::thread::spawn(move || starter.ensure_running(&wanted));
    let mut peak = 0;
    loop {
        peak = peak.max(live_pids(manager).len());
        if handle.is_finished() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let client = handle.join().expect("start thread").unwrap_or_else(|e| {
        panic!(
            "start {name}: {e}\n{}",
            NAMES.map(|name| log_tail(manager, name)).join("\n")
        )
    });
    peak = peak.max(live_pids(manager).len());
    assert!(
        peak <= manager.config.max_gpu_sessions,
        "more than {K} GPU residents while {name} started (peak {peak})"
    );
    client
}

/// Runs a manager call (which may wake and restore a parked session) while sampling the live
/// count, so a restore can never overlap a fourth resident.
fn call_sampling(manager: &SessionManager, name: &str, cmd: &str, params: Value) -> Value {
    let caller = manager.clone();
    let wanted = name.to_string();
    let command = cmd.to_string();
    let sent = params.clone();
    let handle = std::thread::spawn(move || caller.call(&wanted, &command, sent));
    let mut peak = 0;
    loop {
        peak = peak.max(live_pids(manager).len());
        if handle.is_finished() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let result = handle.join().expect("call thread").unwrap_or_else(|e| {
        panic!(
            "{cmd} on {name}: {e}
{}",
            log_tail(manager, name)
        )
    });
    peak = peak.max(live_pids(manager).len());
    assert!(
        peak <= manager.config.max_gpu_sessions,
        "more than {K} GPU residents while {cmd} ran on {name} (peak {peak})"
    );
    result
}

fn job_state(client: &SessionClient, job_id: &str) -> Value {
    call(client, "job.status", json!({"job_id": job_id}))
}

fn wait_until_running(client: &SessionClient, job_id: &str) {
    wait_for("the job to run", Duration::from_secs(30), || {
        let view = job_state(client, job_id);
        match view["state"].as_str() {
            Some("running") if view["frames_done"].as_u64().unwrap_or(0) > 0 => true,
            Some("succeeded") | Some("failed") | Some("cancelled") => {
                panic!("job {job_id} ended before it could be seen running: {view}")
            }
            _ => false,
        }
    });
}

fn wait_until_state(client: &SessionClient, job_id: &str, wanted: &str) {
    wait_for("the job state", Duration::from_secs(30), || {
        job_state(client, job_id)["state"].as_str() == Some(wanted)
    });
}

fn has_snapshot(info: &Value, name: &str) -> bool {
    info["snapshots"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["name"].as_str() == Some(name)))
}

const SETUP: &str = r#"
const sc = C.scene;
bpy.ops.mesh.primitive_cube_add({size: 1});
const obj = C.active_object;
obj.name = 'ParkedCube';
obj.location = [1.25, -0.5, 2.75];
obj.color=[1,0,0,1];
const cam_data = bpy.data.cameras.new('ParkCam');
const cam = bpy.data.objects.new('ParkCam', cam_data);
sc.collection.objects.link(cam);
cam.location = [4, -6, 3];
cam.rotation_euler = [1.1, 0, 0.55];
sc.camera = cam;
sc.render.engine = 'BLENDER_EEVEE';
sc.frame_start = 1;
sc.frame_end = 60;
sc.frame_set(37);
const img = bpy.data.images.load(__PNG__);
img.name = 'PackedRel';
img.pack();
img.filepath = '//textures/relative-packed.png';
const px = new Float32Array(img.pixels.length);
img.pixels.foreach_get(px);
let sum = 0;
let hash = 0;
for (let i = 0; i < px.length; i++) {
  sum += px[i];
  hash = (hash * 16777619 + Math.round(px[i] * 255)) | 0;
}
return {
  filepath: bpy.data.filepath,
  packed: img.packed_file ? img.packed_file.size : -1,
  path: img.filepath,
  sum: Math.round(sum * 1000) / 1000,
  hash,
};
"#;

const EDIT: &str = r#"
const obj = bpy.data.objects.get('ParkedCube');
obj.location = [2.5, -0.25, 1.0];
obj.color=[0,1,0,1];
C.scene.frame_set(37);
return {x: obj.location[0], marker: (obj.color[1]===1?'edited':'kept'), frame: C.scene.frame_current};
"#;

const CHECK: &str = r#"
const obj = bpy.data.objects.get('ParkedCube');
const img = bpy.data.images.get('PackedRel');
let sum = -1;
let hash = 0;
let packed = -1;
let path = null;
if (img) {
  packed = img.packed_file ? img.packed_file.size : -1;
  path = img.filepath;
  const px = new Float32Array(img.pixels.length);
  img.pixels.foreach_get(px);
  sum = 0;
  for (let i = 0; i < px.length; i++) {
    sum += px[i];
    hash = (hash * 16777619 + Math.round(px[i] * 255)) | 0;
  }
  sum = Math.round(sum * 1000) / 1000;
}
return {
  object: !!obj,
  x: obj ? obj.location[0] : null,
  marker: obj ? (obj.color[1]===1?'edited':'kept') : null,
  frame: C.scene.frame_current,
  filepath: bpy.data.filepath,
  packed,
  path,
  sum,
  hash,
};
"#;

#[test]
fn config_file_sets_three_residents_four_gib_and_one_day() {
    assert_eq!(DEFAULT_MAX_GPU_SESSIONS, 3);
    assert_eq!(DEFAULT_MAX_PARKED_BYTES, 4 * GIB);
    assert_eq!(DEFAULT_PARKED_TTL_SECS, 24 * 60 * 60);
    assert!(HOST_POLICY_KEYS.contains(&"max_gpu_sessions"));

    let tmp = Tmp::new("config");
    let path = tmp.0.join("config.json");
    std::fs::write(
        &path,
        json!({
            "max_gpu_sessions": 3,
            "max_parked_bytes": 4 * GIB,
            "parked_ttl_secs": 24 * 60 * 60,
        })
        .to_string(),
    )
    .unwrap();
    let config = BaConfig::load_file(&path).expect("host policy file");
    assert_eq!(config.max_gpu_sessions, 3);
    assert_eq!(config.max_parked_bytes, 4 * GIB);
    assert_eq!(config.parked_ttl_secs, 24 * 60 * 60);
    config.validate_host_policy().expect("valid host policy");

    let mut zero = config.clone();
    zero.max_gpu_sessions = 0;
    assert!(zero.validate_host_policy().is_err());
    let mut too_many = config.clone();
    too_many.max_gpu_sessions = 65;
    assert!(too_many.validate_host_policy().is_err());
    let mut too_big = config.clone();
    too_big.max_parked_bytes = (1u64 << 40) + 1;
    assert!(too_big.validate_host_policy().is_err());
    let mut too_long = config;
    too_long.parked_ttl_secs = 7 * 24 * 60 * 60 + 1;
    assert!(too_long.validate_host_policy().is_err());
}

#[test]
fn residency_permits_never_exceed_three_and_request_the_oldest_idle() {
    let _env = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let tmp = Tmp::new("residency");
    let prefix = tmp.0.join("slots").join("gpu-slot");
    unsafe { std::env::set_var("BAKU_GPU_SLOT_PREFIX", &prefix) };

    let p1 = Permit::acquire(K).expect("first permit");
    p1.idle(true);
    std::thread::sleep(Duration::from_millis(5));
    let p2 = Permit::acquire(K).expect("second permit");
    p2.idle(true);
    std::thread::sleep(Duration::from_millis(5));
    let p3 = Permit::acquire(K).expect("third permit");
    p3.idle(true);

    // A fourth worker asks the oldest idle holder, never a newer one.
    let (tx, rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let _ = tx.send(Permit::acquire(K));
    });
    wait_for(
        "a park request for the oldest",
        Duration::from_secs(10),
        || p1.requested(),
    );
    assert!(!p2.requested());
    assert!(!p3.requested());
    drop(p1);
    let p4 = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the fourth permit")
        .expect("fourth permit after the oldest parked");
    waiter.join().expect("waiter");
    assert_eq!(p4.index, 1, "the freed oldest slot is reused");
    assert!(residency_dir(&prefix).join("slot-1.lock").exists());

    // The next request is for the now-oldest p2, not the fresh p4.
    let (tx, rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let _ = tx.send(Permit::acquire(K));
    });
    wait_for(
        "a park request for the next oldest",
        Duration::from_secs(10),
        || p2.requested(),
    );
    assert!(!p3.requested());
    drop(p2);
    let p5 = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the fifth permit")
        .expect("fifth permit after the second oldest parked");
    waiter.join().expect("waiter");
    assert_eq!(p5.index, 2);

    // All holders pinned: the request fails instead of waiting for an impossible eviction.
    p3.idle(false);
    p4.idle(false);
    p5.idle(false);
    let err = Permit::acquire(K).expect_err("no parkable victim");
    assert!(err.contains("SESSION_CAPACITY"), "{err}");
    assert!(err.contains("pinned"), "{err}");
    assert!(!residency_dir(&prefix).join("slot-4.lock").exists());

    drop((p3, p4, p5));
    unsafe { std::env::remove_var("BAKU_GPU_SLOT_PREFIX") };
}

#[test]
#[ignore = "needs a real GPU; cargo test -p ba-daemon --test parking -- --ignored"]
fn five_sessions_share_two_gpu_residents_and_restore_the_parked_exactly() {
    exercise_parking(true)
}
#[test]
#[cfg(debug_assertions)]
fn five_logical_sessions_use_at_most_three_workers() {
    exercise_parking(false)
}
fn exercise_parking(gpu: bool) {
    let _env = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let tmp = Tmp::new("gpu");
    let root = tmp.0.clone();
    let manager = manager(&root, gpu);
    let _cleanup = Cleanup(manager.clone());

    let png = root.join("assets").join("source.png");
    std::fs::create_dir_all(png.parent().unwrap()).unwrap();
    RgbaImage::from_fn(8, 8, |x, y| {
        Rgba([
            (x * 31 + 7) as u8,
            (y * 17 + 11) as u8,
            ((x + y) * 13 + 3) as u8,
            255,
        ])
    })
    .save(&png)
    .unwrap();
    let png_literal = serde_json::to_string(&png.display().to_string()).unwrap();

    let a = open_sampling(&manager, NAMES[0]);
    let submitted = call(
        &a,
        "daemon.selftest",
        json!({"steps":2,"step_ms":1,"background":true}),
    );
    let terminal_id = submitted["job_id"].as_str().unwrap();
    wait_until_state(&a, terminal_id, "succeeded");
    let made = script(&a, &SETUP.replace("__PNG__", &png_literal));

    assert_eq!(made["filepath"], "");
    assert!(
        made["packed"].as_u64().unwrap_or(0) > 0,
        "the image did not pack: {made}"
    );
    // Only the packed bytes may carry the image from here on.
    std::fs::remove_file(&png).unwrap();
    let packed_sum = made["sum"].as_f64().expect("image pixel sum");

    let saved = call(
        &a,
        "snapshot.save",
        json!({"name": "before-move", "note": "parking fidelity"}),
    );
    assert_eq!(saved["name"], "before-move");
    let edited = script(&a, EDIT);
    assert_eq!(edited["x"], 2.5);
    assert_eq!(edited["marker"], "edited");

    let before = call(&a, "session.info", json!({"digest": true}));
    assert_eq!(before["dirty"], true);
    assert_eq!(before["filepath"], "");
    assert!(has_snapshot(&before, "before-move"), "{before}");
    assert!(
        before["digest"]["scene"].is_string(),
        "session.info returned no scene digest: {before}"
    );
    let digest = before["digest"].clone();
    let pid_a = before["pid"].as_u64().expect("pid a") as u32;
    if gpu {
        if let Some(usage) = ba_supervisor::vram::process_vram_mib() {
            let mib = usage.get(&pid_a).copied().unwrap_or_default();
            eprintln!("park-a PID {pid_a} before park: {mib} MiB");
            assert!(
                mib > 0,
                "expected a measurable context for the resident GPU worker"
            );
        }
        let ping = call(&a, "session.ping", json!({"init_gpu": true}));
        assert_eq!(ping["gpu"]["enabled"], true, "a GPU resident: {ping}");
        let devices = ba_test_support::gpu_devices_open(pid_a).expect("observe the GPU daemon");
        assert!(
            !devices.is_empty(),
            "a GPU resident must hold a GPU device: {devices:?}"
        );
    }
    let b = open_sampling(&manager, NAMES[1]);
    let pid_b = daemon_pid(&manager, NAMES[1]);
    let _ = call(&b, "session.ping", json!({}));

    // A long, deterministic job in C: parking must never pick a busy worker.
    let c = open_sampling(&manager, NAMES[2]);
    let pid_c = daemon_pid(&manager, NAMES[2]);
    let job = call(
        &c,
        "daemon.selftest",
        json!({"steps": 6000, "step_ms": 50, "background": true, "job_name": "park-busy"}),
    );
    let job_id = job["job_id"].as_str().expect("job_id").to_string();
    wait_until_running(&c, &job_id);
    let frames_before = job_state(&c, &job_id)["frames_done"]
        .as_u64()
        .expect("frames_done");

    // The oldest idle (A) parks and exits first.
    let _d = open_sampling(&manager, NAMES[3]);
    wait_for("A to park", Duration::from_secs(20), || {
        manager.liveness(NAMES[0]).unwrap().pid().is_none()
    });
    wait_for("A's process to exit", Duration::from_secs(20), || {
        process_gone(pid_a)
    });
    if gpu && ba_supervisor::vram::process_vram_mib().is_some() {
        wait_for(
            "the driver to release the context",
            Duration::from_secs(15),
            || {
                ba_supervisor::vram::process_vram_mib()
                    .is_some_and(|u| u.get(&pid_a).copied().unwrap_or_default() == 0)
            },
        );
        eprintln!("park-a PID {pid_a} after park: 0 MiB");
    }
    assert!(
        ba_test_support::gpu_devices_open(pid_a).is_err(),
        "A's dead process still holds a GPU device"
    );
    assert_eq!(
        daemon_pid(&manager, NAMES[2]),
        pid_c,
        "the busy worker moved"
    );
    let running = job_state(&c, &job_id);
    assert_eq!(
        running["state"], "running",
        "the running job was evicted: {running}"
    );

    // B parks next. C must keep running even after it becomes oldest.
    let _e = open_sampling(&manager, NAMES[4]);
    wait_for("B to park", Duration::from_secs(20), || {
        manager.liveness(NAMES[1]).unwrap().pid().is_none()
    });
    wait_for("B's process to exit", Duration::from_secs(20), || {
        process_gone(pid_b)
    });
    assert!(ba_test_support::gpu_devices_open(pid_b).is_err());
    assert_eq!(live_pids(&manager).len(), manager.config.max_gpu_sessions);
    assert!(live_pids(&manager).contains(&pid_c));
    assert_eq!(daemon_pid(&manager, NAMES[2]), pid_c);
    let later = job_state(&c, &job_id);
    assert_eq!(
        later["state"], "running",
        "the running job was evicted: {later}"
    );
    assert!(
        later["frames_done"].as_u64().unwrap_or(0) > frames_before,
        "the running job made no progress during parking: {later}"
    );

    let done = ba_supervisor::parking::job(
        &manager.runtime_root,
        NAMES[0],
        "job.wait",
        &json!({"job_id":terminal_id}),
    )
    .unwrap();
    assert_eq!(done["result"]["steps"], 2);
    assert!(
        !manager.liveness(NAMES[0]).unwrap().is_alive(),
        "result retrieval woke a worker"
    );
    // Waking A parks another idle worker, restores the exact unsaved checkpoint and answers.
    let after = call_sampling(&manager, NAMES[0], "session.info", json!({"digest": true}));
    let a2 = open_sampling(&manager, NAMES[0]);
    assert_eq!(after["session_id"], NAMES[0]);
    assert_eq!(job_state(&a2, terminal_id)["state"], "succeeded");
    assert_eq!(after["dirty"], true, "unsaved edits lost: {after}");
    assert_eq!(after["filepath"], "", "an unsaved scene got a source path");
    assert_eq!(after["digest"], digest, "the restored scene differs");
    assert!(
        has_snapshot(&after, "before-move"),
        "snapshots lost: {after}"
    );

    let checked = script(&a2, CHECK);
    assert_eq!(checked["object"], true, "object lost: {checked}");
    assert_eq!(checked["x"], 2.5, "unsaved edit lost: {checked}");
    assert_eq!(checked["marker"], "edited");
    assert_eq!(checked["frame"], 37);

    assert_eq!(checked["filepath"], "");
    assert_eq!(
        checked["path"], "//textures/relative-packed.png",
        "the packed image's relative path changed"
    );
    assert!(
        checked["packed"].as_u64().unwrap_or(0) > 0,
        "the packed image lost its payload: {checked}"
    );
    let restored_sum = checked["sum"].as_f64().expect("restored pixel sum");
    assert!(
        (restored_sum - packed_sum).abs() < 1e-6,
        "packed pixels changed: {packed_sum} -> {restored_sum}"
    );
    assert_eq!(
        checked["hash"], made["hash"],
        "packed pixel content changed"
    );

    let restored = call(&a2, "snapshot.restore", json!({"name": "before-move"}));
    assert_eq!(restored["name"], "before-move");
    let rewound = script(&a2, CHECK);
    assert_eq!(
        rewound["x"], 1.25,
        "snapshot restore did not rewind: {rewound}"
    );
    assert_eq!(rewound["marker"], "kept");

    // The busy worker survived every wake and park.
    assert_eq!(daemon_pid(&manager, NAMES[2]), pid_c);
    assert_eq!(job_state(&c, &job_id)["state"], "running");
    call(&c, "job.cancel", json!({"job_id": job_id}));
    wait_until_state(&c, &job_id, "cancelled");

    let pids = live_pids(&manager);
    for name in NAMES {
        let _ = manager.stop(name);
    }
    wait_for("every daemon to exit", Duration::from_secs(30), || {
        live_pids(&manager).is_empty() && pids.iter().all(|pid| process_gone(*pid))
    });
    for pid in pids {
        assert!(process_gone(pid), "pid {pid} kept running");
        assert!(
            ba_test_support::gpu_devices_open(pid).is_err(),
            "pid {pid} still holds GPU device nodes"
        );
    }
}
