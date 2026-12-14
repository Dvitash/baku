//! Opt-in measurement, GPU required. Build this same fixture in release
//! against dev and the candidate. Alternate processes, one GPU owner at
//! a time. No speed assertion: compare paired timings outside the test suite.
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, GpuMode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::json;
use std::time::Instant;

fn main() {
    assert!(std::env::var_os("BAKU_FRAME_STORE").is_none());
    let engine = BlenderEngine::init_default(true).unwrap();
    let registry = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("sequence-1080p");
    let mut config = BaConfig {
        gpu: GpuMode::On,
        ..Default::default()
    };
    engine.file_reset(1920, 1080, 1, 24).unwrap();
    engine
        .op_call_json("MESH_OT_primitive_cube_add", "{}", None)
        .unwrap();
    engine
        .op_call_json("OBJECT_OT_camera_add", r#"{"location":[0,0,6]}"#, None)
        .unwrap();
    engine
        .rna_set_any_json("scene.camera", r#""Camera""#)
        .unwrap();
    engine
        .rna_set_any_json("scene.render.engine", r#""BLENDER_EEVEE""#)
        .unwrap();
    engine.depsgraph_update().unwrap();
    let tmp = std::path::PathBuf::from(
        std::env::args_os()
            .nth(1)
            .expect("pass an empty output directory"),
    );
    let n = 8_u32;
    for (name, count) in [("warmup", 2), ("measured", n)] {
        let out = tmp.join(name);
        let request = json!({"out_dir":out, "frame_start":1,"frame_end":count,
            "width":1920,"height":1080,"percentage":100,"samples":1,"chunk_size":4,"detail":true});
        let start = Instant::now();
        let result = registry
            .dispatch(
                "render.sequence",
                &request,
                &engine,
                &mut state,
                &mut config,
                &specs,
            )
            .unwrap();
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        assert_eq!(result["engine"], "BLENDER_EEVEE");
        assert_eq!(result["frames_rendered"], count);
        if name == "warmup" {
            continue;
        }
        let mut pixels = blake3::Hasher::new();
        let rows = result["frames"].as_array().unwrap();
        assert_eq!(rows.len(), n as usize);
        for row in rows {
            let img = image::open(row["path"].as_str().unwrap())
                .unwrap()
                .into_rgba8();
            assert_eq!(img.dimensions(), (1920, 1080));
            assert!(row["mean_luma"].is_number());
            pixels.update(img.as_raw());
        }
        let chunks: f64 = result["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["elapsed_ms"].as_f64().unwrap())
            .sum();
        println!(
            "SEQUENCE_1080P {}",
            json!({"frames":count,"wall_ms":elapsed,
            "ms_per_frame":elapsed/f64::from(count),"post_ms_per_frame":(elapsed-chunks)/f64::from(count),
            "pixels":pixels.finalize().to_hex().as_str()})
        );
    }
}
