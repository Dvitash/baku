//! Warm worker pool end to end, GPU-free: a real session daemon started by the supervisor
//! runs real worker daemons (pool.scale), reports them (pool.status), renders a Cycles CPU
//! sequence across them with the same pixels as a single-daemon render, and its workers
//! stop with it (ba daemon stop, SIGKILL of the session, idle shutdown).

use ba_imaging::{PixelTolerance, diff_rgba8};
use ba_spec::SpecRegistry;
use ba_supervisor::{SessionClient, SessionManager, SupervisorError, pid_alive, wait_pid_exit};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PREFIX: &str = "teartest-fix-worker-pool-wiring";

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("ba-pool-workers-{tag}-{}", std::process::id()));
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

/// Stops every session of the test's runtime dir, workers included, even on panic.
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
    let config_file = root.join("config.json");
    std::fs::write(&config_file, config.to_string()).unwrap();
    let base = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("cache")),
        idle_shutdown_secs: config["idle_shutdown_secs"].as_u64().unwrap_or(120),
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    manager.set_daemon_launcher(
        ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BLENDER_AGENT_CONFIG", config_file.as_os_str()),
    );
    // GPU-free unless a test asks for the GPU (the default would follow this machine's device).
    manager.set_init_gpu(false);
    manager.set_boot_timeout(Duration::from_secs(60));
    manager.set_call_timeout(Duration::from_secs(300));
    manager
}

fn call(client: &SessionClient, cmd: &str, mut params: Value) -> Value {
    // These cases compare the per-frame rows of two sequences, which the compact result
    // leaves out.
    if cmd == "render.sequence" && params.get("detail").is_none() {
        params["detail"] = json!(true);
    }
    let result = client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"));
    if !cmd.starts_with("pool.") && cmd != "render.sequence" {
        return result;
    }
    let specs = SpecRegistry::load_all();
    let errors = ba_spec::validate_params(&result, &specs.get(cmd).unwrap().result_schema);
    assert!(
        errors.is_empty(),
        "{cmd} result does not match its schema: {errors:?}\n{result}"
    );
    result
}

fn worker_pids(status: &Value) -> Vec<u32> {
    status["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["pid"].as_u64().expect("worker pid") as u32)
        .collect()
}

fn wait_dead(pid: u32, what: &str) {
    assert!(
        wait_pid_exit(pid, Duration::from_secs(20)),
        "{what} (pid {pid}) is still running"
    );
}

/// Cycles CPU, fixed seed, no denoising: bit-exact between daemons. An emissive plane that
/// drops to 10% at frame 4 (in worker 1's slice) and a moving lit cube so every frame
/// differs.
const SCENE: &str = r#"
for (const o of [...D.objects]) D.objects.remove(o);
await ba.render.configure({engine: 'CYCLES', samples: 4, width: 48, height: 27, percentage: 100});
await ba.rna.set({path: 'scene.cycles.device', value: 'CPU'});
for (const [k, v] of [['seed', 7], ['use_denoising', false]]) await ba.rna.set({path: 'scene.cycles.' + k, value: v});
const sc = C.scene;
if (!sc.world) sc.world = D.worlds.new('World');
sc.world.use_nodes = true;
sc.world.node_tree.nodes.get('Background').inputs.get('Strength').default_value = 0.0;
await ba.mesh.from_data({name: 'Plate', vertices: [[-8, -8, 0], [8, -8, 0], [8, 8, 0], [-8, 8, 0]], faces: [[0, 1, 2, 3]]});
const mat = D.materials.new('Glow');
mat.use_nodes = true;
const nt = mat.node_tree;
nt.nodes.clear();
const em = nt.nodes.new('ShaderNodeEmission'), out = nt.nodes.new('ShaderNodeOutputMaterial');
nt.links.new(em.outputs.get(0), out.inputs.get(0));
D.objects.get('Plate').data.materials.append(mat);
const strength = em.inputs.get('Strength');
for (let frame = 1; frame < 7; frame++) {
  strength.default_value = frame < 4 ? 1.0 : 0.1;
  strength.keyframe_insert('default_value', -1, frame);
}
await ba.object.create({type: 'cube', name: 'Cube', location: [0, 0, 1]});
const cube = D.objects.get('Cube');
for (const [frame, x] of [[1, -3.0], [6, 3.0]]) {
  cube.location[0] = x;
  cube.keyframe_insert('location', -1, frame);
}
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.location = [0, -12, 9];
cam.rotation_euler = [0.9, 0, 0];
sc.camera = cam;
sc.frame_start = 1; sc.frame_end = 6;
return true;
"#;

fn pixels(path: &str) -> (u32, Vec<u8>) {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .to_rgba8();
    (img.width(), img.into_raw())
}

/// The two sequences rendered the same frames, equal within `tol` (their stats too when exact).
fn assert_same_frames(a: &Value, b: &Value, tol: PixelTolerance) {
    let (fa, fb) = (
        a["frames"].as_array().unwrap(),
        b["frames"].as_array().unwrap(),
    );
    assert_eq!(fa.len(), fb.len());
    for (x, y) in fa.iter().zip(fb) {
        let (x, y) = (&x["path"], &y["path"]);
        let ((wx, px), (wy, py)) = (pixels(x.as_str().unwrap()), pixels(y.as_str().unwrap()));
        assert_eq!((wx, px.len()), (wy, py.len()), "{x} and {y} differ in size");
        let d = diff_rgba8(&px, &py, wx, true);
        assert!(tol.allows(&d), "{x} and {y} differ beyond {tol:?}: {d:?}");
    }
    assert_eq!(a["frames_rendered"], b["frames_rendered"]);
    // Frames that may differ slightly have slightly different stats.
    if tol == PixelTolerance::EXACT {
        let stats = |frames: &[Value]| -> Vec<Value> {
            frames
                .iter()
                .map(|row| {
                    let mut row = row.clone();
                    row.as_object_mut().unwrap().remove("path");
                    row
                })
                .collect()
        };
        assert_eq!(stats(fa), stats(fb));
    }
}

#[test]
fn pool_workers_render_like_one_daemon_and_stop_with_their_session() {
    let tmp = Tmp::new("main");
    let manager = manager(&tmp.0, json!({"max_workers": 2, "idle_shutdown_secs": 120}));
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-a");
    let client = manager.ensure_running(&session).expect("session daemon");
    call(
        &client,
        "script.run",
        json!({"code": SCENE, "timeout_ms": 120_000}),
    );

    // No pool yet: workers default to 1.
    let empty = call(&client, "pool.status", json!({}));
    assert_eq!(empty["size"], 0);
    assert_eq!(empty["workers"], json!([]));

    // pool.scale really starts workers, clamped to max_workers.
    let scaled = call(&client, "pool.scale", json!({"size": 3}));
    assert_eq!(scaled["previous_size"], 0, "{scaled}");
    assert_eq!(scaled["size"], 2, "{scaled}");
    assert_eq!(scaled["started"], 2, "{scaled}");
    assert_eq!(scaled["gpu"], false);
    assert_eq!(
        scaled["pool_warnings"][0]["code"], "MAX_WORKERS",
        "{scaled}"
    );
    assert_eq!(
        scaled["warnings"][0], scaled["pool_warnings"][0]["message"],
        "{scaled}"
    );
    let status = call(&client, "pool.status", json!({}));
    assert_eq!(status["size"], 2);
    let pids = worker_pids(&status);
    assert_ne!(pids[0], pids[1]);
    for (i, w) in status["workers"].as_array().unwrap().iter().enumerate() {
        assert_eq!(w["index"], i);
        assert_eq!(w["session_id"], format!("{session}.pool-{i}"));
        assert_eq!(w["state"], "idle", "{w}");
        assert_eq!(w["gpu"], false);
        assert!(w["uptime_s"].as_f64().unwrap() >= 0.0);
        assert!(pid_alive(pids[i]));
        let record = manager
            .read_record(&format!("{session}.pool-{i}"))
            .expect("worker record");
        assert_eq!(record.owner.as_deref(), Some(session.as_str()));
        assert_eq!(record.pid, pids[i]);
    }
    assert_ne!(
        status["workers"][0]["socket_path"],
        status["workers"][1]["socket_path"]
    );

    // A worker is a real daemon in slot i with the session's scene, and runs no pool.
    let worker = manager
        .ensure_running(&format!("{session}.pool-1"))
        .unwrap();
    let ws = call(&worker, "pool.status", json!({}));
    assert_eq!(
        (ws["role"].as_str(), ws["worker_index"].as_u64()),
        (Some("worker"), Some(1))
    );
    let objects = call(
        &worker,
        "script.run",
        json!({"code": "const names = []; for (const o of D.objects) names.push(o.name); return names.sort();", "full_result": true}),
    );
    assert_eq!(
        objects["result"],
        json!(["Cam", "Cube", "Plate"]),
        "{objects}"
    );
    match worker.call("pool.scale", json!({"size": 1})) {
        Err(SupervisorError::Remote(body)) => assert_eq!(
            body.code,
            ba_supervisor::ba_protocol::ErrorCode::InvalidState
        ),
        other => panic!("a worker must refuse pool.scale: {other:?}"),
    }

    // Edits after the scale reach the workers: render.sequence re-syncs them.
    call(
        &client,
        "script.run",
        json!({"code": "D.objects.get('Cube').scale = [1.5, 1.0, 0.5]; return true;"}),
    );
    let single = call(
        &client,
        "render.sequence",
        json!({"out_dir": tmp.0.join("w1"), "workers": 1, "chunk_size": 2}),
    );
    assert_eq!(single["workers"], 1);
    let pooled = call(
        &client,
        "render.sequence",
        json!({"out_dir": tmp.0.join("w2"), "workers": 2, "chunk_size": 2}),
    );
    assert_eq!(pooled["workers"], 2, "{pooled}");
    let used: Vec<i64> = pooled["chunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["worker"].as_i64().unwrap())
        .collect();
    assert_eq!(used, vec![0, 0, 1, 1], "{pooled}");
    assert_same_frames(&single, &pooled, PixelTolerance::EXACT);
    // Default workers = pool size.
    let default = call(
        &client,
        "render.sequence",
        json!({"out_dir": tmp.0.join("wd")}),
    );
    assert_eq!(default["workers"], 2);
    assert_same_frames(&single, &default, PixelTolerance::EXACT);
    assert_eq!(
        worker_pids(&call(&client, "pool.status", json!({}))),
        pids,
        "same warm workers"
    );

    // GPU-free session: prewarm refuses and warms no workers.
    let prewarm = call(&client, "pool.prewarm", json!({"frames": 1}));
    assert_eq!(prewarm["reason"], "gpu_disabled");
    assert_eq!(prewarm["workers"], json!([]));

    // Shrinking stops the highest slot.
    let down = call(&client, "pool.scale", json!({"size": 1}));
    assert_eq!(
        (down["size"].as_u64(), down["stopped"].as_u64()),
        (Some(1), Some(1)),
        "{down}"
    );
    wait_dead(pids[1], "stopped worker 1");
    let pids = [pids[0]];

    // ba daemon stop --session X stops X's workers too, and nobody else's.
    let other = format!("{PREFIX}-b");
    let other_client = manager.ensure_running(&other).unwrap();
    call(
        &other_client,
        "script.run",
        json!({"code": SCENE, "timeout_ms": 120_000}),
    );
    let other_pids = worker_pids(&call(&other_client, "pool.scale", json!({"size": 1})));
    assert!(manager.stop(&session).unwrap());
    wait_dead(pids[0], "worker of the stopped session");
    assert!(manager.read_record(&format!("{session}.pool-0")).is_none());
    assert!(
        pid_alive(other_pids[0]),
        "another session's worker must keep running"
    );
    let status = call(&other_client, "pool.status", json!({}));
    assert_eq!(status["workers"][0]["state"], "idle");

    // A crashed session takes its workers down.
    let owner_pid = manager.read_record(&other).unwrap().pid;
    unsafe { libc_kill(owner_pid) };
    wait_dead(owner_pid, "killed session");
    wait_dead(other_pids[0], "worker of the killed session");
    manager.stop(&other).unwrap();
}

#[test]
fn pool_workers_idle_out_with_their_session() {
    let tmp = Tmp::new("idle");
    let manager = manager(&tmp.0, json!({"idle_shutdown_secs": 3}));
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-c");
    let client = manager.ensure_running(&session).expect("session daemon");
    let scaled = call(&client, "pool.scale", json!({"size": 1}));
    let worker = worker_pids(&scaled)[0];
    let owner = manager.read_record(&session).unwrap().pid;
    drop(client);
    wait_dead(owner, "idle session");
    wait_dead(worker, "worker of the idle session");
}

#[test]
fn stop_waits_for_busy_pool_workers() {
    let tmp = Tmp::new("stopwait");
    let manager = manager(&tmp.0, json!({"max_workers": 2, "idle_shutdown_secs": 120}));
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-stop");
    let client = manager.ensure_running(&session).expect("session daemon");
    call(
        &client,
        "script.run",
        json!({"code": SCENE, "timeout_ms": 120_000}),
    );
    // Long enough that the workers are mid-render when the stop arrives; one thread each.
    call(
        &client,
        "script.run",
        json!({"code": "C.scene.frame_end = 2000;
C.scene.render.threads_mode = 'FIXED';
C.scene.render.threads = 1;
return true;"}),
    );
    let pids = worker_pids(&call(&client, "pool.scale", json!({"size": 2})));
    let owner = manager.read_record(&session).unwrap().pid;
    let job = client
        .call(
            "render.sequence",
            json!({"out_dir": tmp.0.join("busy"), "workers": 2, "background": true}),
        )
        .unwrap();
    assert_eq!(job["accepted"], true, "{job}");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !call(&client, "pool.status", json!({}))["workers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|w| !w["current_job"].is_null())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "workers never got busy"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let outcome = manager
        .stop_with(&session, Duration::from_secs(15), false)
        .unwrap();
    assert!(outcome.was_running, "{outcome:?}");
    assert!(outcome.stopped, "{outcome:?}");
    assert_eq!(outcome.pid, Some(owner));
    assert_eq!(outcome.workers_stopped, 2, "{outcome:?}");
    assert_eq!(outcome.workers_running, 0, "{outcome:?}");
    for pid in pids.iter().chain([&owner]) {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "pid {pid} still runs after stopped: true"
        );
    }
    assert!(manager.list_records().is_empty());
}

/// SIGKILL without a libc dependency in this test crate.
unsafe fn libc_kill(pid: u32) {
    let status = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("kill");
    assert!(status.success());
}

/// EEVEE and Workbench (GPU): the same scene rendered by two pool workers equals one daemon's
/// render (Workbench exactly, EEVEE within `PixelTolerance::CROSS_PROCESS`: stock EEVEE
/// is not reproducible across processes); pool.prewarm warms the workers. Run through the GPU gate:
/// GPU_SLOT_PREFIX=/tmp/tear-gpu-slot CSK_GPU_SLOTS=2 CSK_MIN_FREE_MIB=4000 ~/work/gpu-slot.sh
///   cargo test -p ba-daemon --test pool_workers -- --ignored
#[test]
#[ignore = "needs the GPU; run through ~/work/gpu-slot.sh"]
fn gpu_pool_workers_render_like_one_daemon() {
    let tmp = Tmp::new("gpu");
    let mut manager = manager(&tmp.0, json!({"idle_shutdown_secs": 120, "gpu": true}));
    manager.set_init_gpu(true);
    let _cleanup = Cleanup(manager.clone());
    let session = format!("{PREFIX}-gpu");
    let client = manager
        .ensure_running(&session)
        .expect("GPU session daemon");
    call(
        &client,
        "script.run",
        json!({"code": SCENE.replace("'CYCLES'", "'BLENDER_EEVEE'"), "timeout_ms": 120_000}),
    );
    call(
        &client,
        "script.run",
        json!({"code": "C.scene.eevee.taa_render_samples = 4; return true;"}),
    );

    let prewarm = call(
        &client,
        "pool.prewarm",
        json!({"frames": 1, "workers": 2, "force": true}),
    );
    let warmed = prewarm["workers"].as_array().unwrap();
    assert_eq!(warmed.len(), 2, "{prewarm}");
    assert!(warmed.iter().all(|w| w["prewarmed"] == true), "{prewarm}");
    let status = call(&client, "pool.status", json!({}));
    assert!(
        status["workers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["gpu"] == true)
    );
    assert!(status["per_worker_vram_mib"].as_u64().is_some(), "{status}");

    for engine in ["BLENDER_EEVEE", "BLENDER_WORKBENCH"] {
        call(&client, "render.configure", json!({"engine": engine}));
        let single = call(
            &client,
            "render.sequence",
            json!({"out_dir": tmp.0.join(format!("{engine}-1")), "workers": 1}),
        );
        let pooled = call(
            &client,
            "render.sequence",
            json!({"out_dir": tmp.0.join(format!("{engine}-2")), "workers": 2}),
        );
        assert_eq!(pooled["workers"], 2, "{pooled}");
        // Workers are other processes: EEVEE within its cross-process tolerance, Workbench exact.
        let tol = if engine == "BLENDER_EEVEE" {
            PixelTolerance::CROSS_PROCESS
        } else {
            PixelTolerance::EXACT
        };
        assert_same_frames(&single, &pooled, tol);
    }

    // Cycles on the GPU with OpenImageDenoise on the GPU: workers denoise on the GPU too, not
    // on the CPU (their Cycles preference device list is empty, so the denoise device used to
    // fall back to the CPU, ~9x slower per frame).
    call(
        &client,
        "script.run",
        json!({"code": "await ba.render.configure({engine: 'CYCLES', samples: 16, width: 640, height: 360});\nfor (const [k, v] of [['device', 'GPU'], ['use_denoising', true], ['denoiser', 'OPENIMAGEDENOISE'], ['denoising_use_gpu', true]]) {\n  await ba.rna.set({path: 'scene.cycles.' + k, value: v});\n}\nC.scene.frame_end = 12;\nreturn true;", "timeout_ms": 120_000}),
    );
    let seq = |name: &str, workers: u32| {
        call(
            &client,
            "render.sequence",
            json!({"out_dir": tmp.0.join(name), "workers": workers, "chunk_size": 6}),
        )
    };
    let single = seq("cycles-1", 1);
    let pooled = seq("cycles-2", 2);
    assert_eq!(pooled["workers"], 2, "{pooled}");
    let (one, two) = (
        single["steady_frame_ms"].as_f64().unwrap(),
        pooled["steady_frame_ms"].as_f64().unwrap(),
    );
    assert!(
        two <= 3.0 * one + 25.0,
        "pool workers denoise far slower than one daemon: {two:.1} vs {one:.1} ms per frame"
    );
    assert_same_frames(&single, &pooled, PixelTolerance::CROSS_PROCESS);

    let pids = worker_pids(&call(&client, "pool.status", json!({})));
    assert!(manager.stop(&session).unwrap());
    for pid in pids {
        wait_dead(pid, "GPU worker of the stopped session");
    }
}
