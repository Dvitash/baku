//! RS-11 render tests.
//!
//! The GPU-backed end-to-end suite is #[ignore]d while the RTX 5090 is reserved for model
//! training. Run it after training with:
//!
//! cargo test -p ba-commands --test rs11_render_fast -- --ignored --test-threads=1
//!
//! Non-render verification (PNG/TGA codecs, contact-sheet tiling, thumbnail encoding,
//! parameter validation and the CPU-only scene-format guard) lives in the render handler's
//! unit tests and never touches the GPU.

use ba_commands::handlers::render::{
    handle_configure, handle_contact_sheet, handle_frame, handle_preview, handle_sequence,
};
use ba_commands::{CommandContext, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::json;

/// Optional external .blend (`BA_TEST_SCENE`) for checks on a larger scene of your own.
fn test_scene() -> Option<std::path::PathBuf> {
    let path = std::path::PathBuf::from(std::env::var_os("BA_TEST_SCENE")?);
    path.is_file().then_some(path)
}

#[test]
#[ignore = "needs GPU; run after training"]
fn rs11_gpu_render_suite() {
    let eng = BlenderEngine::init_default(true).expect("ba_init(GPU) failed");
    // The factory startup scene (cube, light, camera), or BA_TEST_SCENE when set.
    if let Some(scene) = test_scene() {
        let objects = eng.file_open(&scene, false).expect("open BA_TEST_SCENE");
        assert!(objects > 0, "BA_TEST_SCENE has no objects");
    }

    let out_dir = std::env::temp_dir().join("ba-rs11-gpu");
    std::fs::create_dir_all(&out_dir).unwrap();
    let p = |name: &str| out_dir.join(name).to_string_lossy().into_owned();

    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("rs11-gpu-suite");
    let mut cfg = BaConfig::default();
    let no_cmds: &[String] = &[];
    let mut ctx = CommandContext {
        engine: &eng,
        state: &mut state,
        config: &mut cfg,
        registry: &specs,
        registered_commands: no_cmds,
    };

    let configured = handle_configure(
        &mut ctx,
        &json!({
            "engine": "BLENDER_EEVEE",
            "width": 320,
            "height": 180,
            "percentage": 100,
            "samples": 4,
            "file_format": "PNG",
            "color_mode": "RGB",
            "film_transparent": false,
        }),
    )
    .expect("render.configure failed");
    assert_eq!(configured["engine"], "BLENDER_EEVEE");
    assert_eq!(configured["resolution"][0], 320);

    // One warm EEVEE scene: all three preview modes on the 320x180 frame.
    let workbench = handle_preview(
        &mut ctx,
        &json!({
            "preview_mode": "workbench", "frame": 15, "width": 320, "height": 180,
            "samples": 1, "path": p("preview_workbench.png"), "inline_thumbnail": true
        }),
    )
    .expect("workbench preview failed");
    assert_eq!(workbench["width"], 320);
    assert_eq!(workbench["height"], 180);
    assert_eq!(
        workbench["stats"]["is_blank"], false,
        "workbench preview is blank"
    );
    assert!(
        workbench["inline_thumbnail"]["base64"]
            .as_str()
            .unwrap()
            .starts_with("iVBORw0KGgo"),
        "inline thumbnail is not a base64 PNG"
    );

    let eevee_fast = handle_preview(
        &mut ctx,
        &json!({
            "preview_mode": "eevee_fast", "frame": 15, "width": 320, "height": 180,
            "samples": 4, "path": p("preview_eevee_fast.png")
        }),
    )
    .expect("eevee_fast preview failed");
    assert_eq!(
        eevee_fast["stats"]["is_blank"], false,
        "EEVEE fast preview is blank"
    );

    let eevee_full = handle_preview(
        &mut ctx,
        &json!({
            "preview_mode": "eevee_full", "frame": 15, "width": 320, "height": 180,
            "samples": 4, "path": p("preview_eevee_full.png")
        }),
    )
    .expect("eevee_full preview failed");
    assert_eq!(
        eevee_full["stats"]["is_blank"], false,
        "EEVEE full preview is blank"
    );

    eprintln!(
        "RS11_BENCH scene_320x180 workbench_ms={} eevee_fast_ms={} eevee_full_ms={}",
        workbench["render_ms"], eevee_fast["render_ms"], eevee_full["render_ms"]
    );
    assert!(
        workbench["render_ms"].as_f64().unwrap() < 1000.0,
        "workbench preview unexpectedly slow"
    );

    // render.frame: tiny PNG (160x90) plus a JPEG variant with an inline thumbnail.
    let frame = handle_frame(
        &mut ctx,
        &json!({
            "frame": 15, "width": 160, "height": 90, "percentage": 100, "samples": 2,
            "engine": "BLENDER_EEVEE", "simplify_subdiv": 0, "path": p("frame.png")
        }),
    )
    .expect("render.frame PNG failed");
    assert_eq!(frame["file_format"], "PNG");
    assert_eq!(frame["stats"]["is_blank"], false);
    assert_eq!(frame["width"], 160);

    let jpeg = handle_frame(
        &mut ctx,
        &json!({
            "frame": 15, "width": 160, "height": 90, "samples": 2,
            "engine": "BLENDER_EEVEE", "simplify_subdiv": 0,
            "file_format": "JPEG", "path": p("frame_jpeg"), "inline_thumbnail": true
        }),
    )
    .expect("render.frame JPEG failed");
    assert_eq!(jpeg["file_format"], "JPEG");
    assert!(std::path::Path::new(jpeg["path"].as_str().unwrap()).is_file());
    assert!(
        jpeg["inline_thumbnail"]["base64"]
            .as_str()
            .unwrap()
            .starts_with("iVBOR")
    );

    // Contact sheet: six uniform stepped frames -> ONE ba_render_anim call.
    let sheet = handle_contact_sheet(
        &mut ctx,
        &json!({
            "count": 6, "frame_start": 1, "frame_end": 11,
            "tile_width": 320, "tile_height": 180, "samples": 2,
            "preview_mode": "eevee_fast", "path": p("sheet.png")
        }),
    )
    .expect("render.contact_sheet failed");
    assert_eq!(sheet["render_mode"], "anim");
    assert_eq!(sheet["frames"], json!([1, 3, 5, 7, 9, 11]));
    assert_eq!(sheet["anim_frames_rendered"], 6);
    assert_eq!(sheet["cols"], 3);
    assert_eq!(sheet["rows"], 2);
    assert_eq!(sheet["width"], 968);
    assert_eq!(sheet["height"], 366);
    assert_eq!(sheet["stats"]["is_blank"], false);

    // Non-uniform key frames still use one anim call when the gcd stays tight.
    let gcd_sheet = handle_contact_sheet(
        &mut ctx,
        &json!({
            "frames": [1, 2, 4], "tile_width": 160, "tile_height": 90, "samples": 1,
            "preview_mode": "workbench", "path": p("sheet_gcd.png")
        }),
    )
    .expect("gcd contact sheet failed");
    assert_eq!(gcd_sheet["render_mode"], "anim");
    assert_eq!(gcd_sheet["frames"], json!([1, 2, 4]));

    // Sequence: four stepped frames in one chunk -> ONE ba_render_anim call.
    let seq = handle_sequence(
        &mut ctx,
        &json!({
            "frame_start": 1, "frame_end": 7, "frame_step": 2,
            "out_dir": p("seq"), "chunk_size": 4,
            "width": 160, "height": 90, "samples": 2, "engine": "BLENDER_WORKBENCH"
        }),
    )
    .expect("render.sequence failed");
    assert_eq!(seq["frames_rendered"], 4);
    assert_eq!(seq["chunks"].as_array().unwrap().len(), 1);
    assert_eq!(seq["chunks"][0]["frame_start"], 1);
    assert_eq!(seq["chunks"][0]["frame_end"], 7);

    let have_ffmpeg = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if have_ffmpeg {
        let seq_mp4 = handle_sequence(
            &mut ctx,
            &json!({
                "frame_start": 1, "frame_end": 5, "frame_step": 2,
                "out_dir": p("seq_mp4"), "chunk_size": 3,
                "width": 160, "height": 90, "samples": 1, "engine": "BLENDER_WORKBENCH",
                "encode_mp4": "sequence.mp4", "fps": 12
            }),
        )
        .expect("render.sequence + ffmpeg failed");
        let video = seq_mp4["video_path"].as_str().expect("no video_path");
        assert!(std::path::Path::new(video).is_file());
        assert!(std::fs::metadata(video).unwrap().len() > 0);
    } else {
        eprintln!("RS11 ffmpeg not available; MP4 encode check skipped");
    }

    eprintln!(
        "RS11_BENCH contact_sheet_6x320x180 total_ms={} frame_ms={} compose_ms={}",
        sheet["elapsed_ms"], sheet["frame_ms"], sheet["compose_ms"]
    );
    eprintln!(
        "RS11_BENCH sequence_4x160x90 total_ms={} chunk_ms={}",
        seq["elapsed_ms"], seq["chunks"][0]["elapsed_ms"]
    );

    // Cycles OptiX (tiny) proves GPU device switching end-to-end.
    let cycles_cfg = handle_configure(
        &mut ctx,
        &json!({"engine": "CYCLES", "cycles_device": "OPTIX", "width": 160, "height": 90, "samples": 2}),
    )
    .expect("Cycles OptiX configure failed");
    assert_eq!(cycles_cfg["engine"], "CYCLES");
    assert_eq!(cycles_cfg["cycles"]["device_type"], "OPTIX");
    let cycles_frame = handle_frame(
        &mut ctx,
        &json!({
            "frame": 15, "width": 160, "height": 90, "percentage": 100, "samples": 2,
            "engine": "CYCLES", "path": p("cycles_optix.png")
        }),
    )
    .expect("Cycles OptiX frame failed");
    assert_eq!(
        cycles_frame["stats"]["is_blank"], false,
        "Cycles OptiX frame is blank"
    );
    eprintln!(
        "RS11_BENCH cycles_optix_160x90_ms={}",
        cycles_frame["render_ms"]
    );

    // Leave the session on the production engine for downstream commands.
    handle_configure(
        &mut ctx,
        &json!({"engine": "BLENDER_EEVEE", "width": 320, "height": 180, "samples": 4}),
    )
    .expect("restore EEVEE failed");

    let _ = std::fs::remove_dir_all(&out_dir);
}
