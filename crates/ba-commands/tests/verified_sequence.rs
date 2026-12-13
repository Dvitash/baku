//! Exercise the public dispatch, not a parallel test renderer.
use ba_commands::{HandlerRegistry, SessionState, handlers::render};
use ba_protocol::{BaConfig, GpuMode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::{fs, process::Command, time::Instant};

#[test]
fn still_path_has_no_sequence_work() {
    let src = include_str!("../src/handlers/render.rs");
    let still = src
        .split_once("pub fn handle_frame(")
        .unwrap()
        .1
        .split_once("pub fn handle_contact_sheet(")
        .unwrap()
        .0;
    for forbidden in [
        "ba_frames",
        "sequence_digest",
        "freeze_sequence",
        "file_save_exact",
        "external_files_stamp",
        "frame_key(",
    ] {
        assert!(
            !still.contains(forbidden),
            "ordinary render.frame acquired {forbidden}"
        );
    }
}

// Supply the cache directory only to an isolated process. Never set a process
// environment variable in the multithreaded test harness.
fn run(gpu: bool) {
    let dir = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sequence_child", "--nocapture"])
        .env("BAKU_FRAME_STORE", dir.path().join("store"))
        .env("BA_SEQUENCE_TRIAL", if gpu { "gpu" } else { "cpu" })
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn verified_cycles_cpu() {
    run(false)
}

#[test]
#[ignore = "needs the GPU"]
fn verified_cycles_gpu() {
    run(true)
}

#[test]
#[ignore = "real CPU still microbenchmark, run in release mode"]
fn still_microbenchmark() {
    for policy in ["control", "verified"] {
        let root = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "sequence_child", "--nocapture"])
            .env("BA_SEQUENCE_TRIAL", policy)
            .env("BA_STILL_OUTPUT", root.path())
            .env_remove("BAKU_FRAME_STORE");
        if policy == "verified" {
            command.env("BAKU_FRAME_STORE", root.path().join("store"));
        }
        assert!(command.status().unwrap().success());
    }
}

#[test]
fn sequence_child() {
    let Ok(device) = std::env::var("BA_SEQUENCE_TRIAL") else {
        return;
    };
    let gpu = device == "gpu";
    let eng = BlenderEngine::init_default(gpu).unwrap();
    let mut cfg = BaConfig {
        gpu: if gpu { GpuMode::On } else { GpuMode::Off },
        cycles_device: if gpu { "AUTO" } else { "CPU" }.into(),
        ..Default::default()
    };
    assert_eq!(eng.gpu_enabled(), gpu);
    if gpu {
        render::init_cycles_device(&eng, &cfg);
    }
    let reg = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("sequence-proof");
    eng.file_reset(64, 40, 1, 24).unwrap();
    eng.op_call_json("MESH_OT_primitive_cube_add", "{}", None)
        .unwrap();
    eng.op_call_json("OBJECT_OT_camera_add", r#"{"location":[0,0,6]}"#, None)
        .unwrap();
    eng.rna_set_any_json("scene.camera", r#""Camera""#).unwrap();
    eng.rna_set_any_json("scene.render.engine", r#""CYCLES""#)
        .unwrap();
    eng.rna_set_any_json("scene.cycles.use_denoising", "false")
        .unwrap();
    eng.depsgraph_update().unwrap();
    let mut call =
        |cmd: &str, params: &Value| reg.dispatch(cmd, params, &eng, &mut state, &mut cfg, &specs);
    if let Some(out) = std::env::var_os("BA_STILL_OUTPUT") {
        let root = std::path::PathBuf::from(out);
        let args = json!({"device":"CPU","width":16,"height":16,"samples":1,"path":root.join("still.png")});
        call("render.frame", &args).unwrap();
        let mut times = Vec::new();
        for _ in 0..1000 {
            let now = Instant::now();
            call("render.frame", &args).unwrap();
            times.push(now.elapsed().as_micros());
        }
        times.sort_unstable();
        let hashes = ba_frames::HASH_CALLS.load(std::sync::atomic::Ordering::Relaxed);
        let freezes = render::SEQUENCE_FREEZES.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!((hashes, freezes), (0, 0));
        assert!(!root.join("store").exists());
        eprintln!(
            "{device} 1,000 Cycles CPU stills: p50={}us p95={}us hashes={hashes} freezes={freezes}",
            times[499], times[949]
        );
        return;
    }
    let cache = std::path::PathBuf::from(std::env::var_os("BAKU_FRAME_STORE").unwrap());
    let root = cache.parent().unwrap();
    let out = root.join("plates");
    let device = if gpu { "GPU" } else { "CPU" };
    let still =
        json!({"device":device,"width":64,"height":40,"samples":1,"path":root.join("one.png")});
    call("render.frame", &still).unwrap();
    assert_eq!(
        ba_frames::HASH_CALLS.load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert!(
        !cache.exists(),
        "render.frame must not initialize the frame store"
    );

    let req = json!({"out_dir":out,"frame_start":1,"frame_end":7,"chunk_size":4,"device":device,"samples":1,"detail":true});
    let mut sequence = |req: &Value| {
        let result = call("render.sequence", req).unwrap();
        eprintln!(
            "verified {device} {}: {} rendered, warnings: {}",
            result["device"], result["frames_rendered"], result["warnings"]
        );
        if gpu {
            assert_ne!(result["device"], "CPU");
        }
        result
    };
    assert_eq!(sequence(&req)["frames_rendered"], 7);
    let frozen = || {
        serde_json::from_slice::<ba_frames::Manifest>(&fs::read(out.join("frames.json")).unwrap())
            .unwrap()
    };
    let first = frozen();
    fs::write(ba_frames::path(&out, 3), []).unwrap();
    assert_eq!(sequence(&req)["frames_rendered"], 0);
    assert!(ba_frames::path(&out, 3).metadata().unwrap().len() > 0);
    assert_eq!(first.frames, frozen().frames);

    for i in [0, 1, 4] {
        fs::remove_file(cache.join(format!("frames/{}.json", first.frames[i].key))).unwrap();
    }
    let repair = sequence(&req);
    assert_eq!(repair["frames_rendered"], 3);
    assert_eq!(repair["chunks"][0]["frame_end"], 2);
    assert_eq!(repair["chunks"][1]["frame_start"], 5);
    for (r, expected) in frozen().frames.iter().zip(first.frames) {
        assert_eq!(r.pixels, expected.pixels);
    }
    let mut changed = req.clone();
    changed["samples"] = json!(2);
    assert_eq!(sequence(&changed)["frames_rendered"], 7);
    assert_eq!(
        render::SEQUENCE_FREEZES.load(std::sync::atomic::Ordering::Relaxed),
        4
    );
}
