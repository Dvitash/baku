use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::json;

#[test]
fn in_process_skeleton_and_clay_smoke_gpu_free() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let specs = SpecRegistry::load_all();
    let handlers = HandlerRegistry::new();
    let mut state = SessionState::new("test-skeleton");
    let mut cfg = BaConfig::default();
    assert!(!cfg.gpu);
    assert_eq!(cfg.pool_size, 0);

    let ping = handlers
        .dispatch(
            "session.ping",
            &json!({}),
            &eng,
            &mut state,
            &mut cfg,
            &specs,
        )
        .unwrap();
    assert_eq!(ping["pong"], true);
    assert!(ping["blender_version"].as_str().unwrap().starts_with("5.3"));

    let info = handlers
        .dispatch(
            "session.info",
            &json!({}),
            &eng,
            &mut state,
            &mut cfg,
            &specs,
        )
        .unwrap();
    assert_eq!(
        info["registered_commands"].as_u64().unwrap() as usize,
        specs.all().len()
    );

    handlers
        .dispatch(
            "session.reset",
            &json!({"width": 320, "height": 180, "samples": 4}),
            &eng,
            &mut state,
            &mut cfg,
            &specs,
        )
        .unwrap();
    let verts: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    eng.mesh_upload("Tri", &verts, &[0, 1, 2], &[3], true)
        .unwrap();
    eng.custom_prop_set_f64("Tri", "jaw_open", 0.75).unwrap();
    assert!((eng.custom_prop_get_f64("Tri", "jaw_open").unwrap() - 0.75).abs() < 1e-6);

    let tmp = std::env::temp_dir().join("ba_rs_skeleton_test.blend");
    let saved = handlers
        .dispatch(
            "session.save",
            &json!({"path": tmp.to_str().unwrap(), "copy": true}),
            &eng,
            &mut state,
            &mut cfg,
            &specs,
        )
        .unwrap();
    assert!(saved["bytes"].as_u64().unwrap() > 1000);
    let opened = handlers
        .dispatch(
            "session.open",
            &json!({"path": tmp.to_str().unwrap()}),
            &eng,
            &mut state,
            &mut cfg,
            &specs,
        )
        .unwrap();
    assert_eq!(opened["objects"], 1);
    let _ = std::fs::remove_file(&tmp);

    let clay = std::path::PathBuf::from(std::env::var("HOME").unwrap())
        .join("workspace/creator-blender/blender-kit/out/clay/clay.blend");
    if clay.is_file() {
        let count = eng.file_open(&clay, false).unwrap();
        assert_eq!(count, 122);

        let digest: serde_json::Value =
            serde_json::from_str(&eng.scene_state_digest_json().unwrap()).unwrap();
        let objs = digest["objects"].as_object().unwrap();
        assert_eq!(objs.len(), 122);
        assert!(digest["materials"].as_object().unwrap().len() >= 50);
        let total_drivers: usize = objs
            .values()
            .map(|o| o["drivers"].as_array().map(|a| a.len()).unwrap_or(0))
            .sum();
        let total_fcurves: usize = objs
            .values()
            .map(|o| o["fcurves"].as_array().map(|a| a.len()).unwrap_or(0))
            .sum();
        assert!(
            total_drivers >= 70,
            "expected >=70 drivers, got {}",
            total_drivers
        );
        assert!(
            total_fcurves >= 1,
            "expected >=1 fcurve, got {}",
            total_fcurves
        );
    }
}

#[test]
#[ignore = "needs GPU; run after training"]
fn clay_workbench_anim_progress_gpu() {
    use std::sync::atomic::{AtomicI32, Ordering};
    let eng = BlenderEngine::init_default(true).expect("ba_init failed");
    let clay = std::path::PathBuf::from(std::env::var("HOME").unwrap())
        .join("workspace/creator-blender/blender-kit/out/clay/clay.blend");
    if !clay.is_file() {
        return;
    }
    eng.file_open(&clay, false).unwrap();
    unsafe extern "C" fn on_prog(
        _frame: i32,
        _done: i32,
        _total: i32,
        _pct: f32,
        ud: *mut libc::c_void,
    ) {
        let c = unsafe { &*(ud as *const AtomicI32) };
        c.fetch_add(1, Ordering::Relaxed);
    }
    let ticks = AtomicI32::new(0);
    let out_dir = std::env::temp_dir().join("ba_rs_prog_test");
    let _ = std::fs::create_dir_all(&out_dir);
    let anim = unsafe {
        eng.render_anim(
            out_dir.join("f_####").to_str().unwrap(),
            Some("BLENDER_WORKBENCH"),
            1,
            7,
            2,
            160,
            90,
            2,
            0,
            Some(on_prog),
            (&ticks as *const AtomicI32) as *mut libc::c_void,
        )
    }
    .unwrap();
    assert_eq!(anim.frames_rendered, 4);
    assert_eq!(ticks.load(Ordering::Relaxed), 4);
    let _ = std::fs::remove_dir_all(&out_dir);
}
