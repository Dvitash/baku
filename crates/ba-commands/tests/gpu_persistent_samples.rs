//! GPU: a warm EEVEE/Workbench render after a sample-count change (render.configure, the
//! render.frame samples override and the restore after it) equals a cold render of the same saved
//! state, and a Cycles render after an EEVEE detour with changed samples is not stale either.
//!
//! Run with the GPU free: cargo test -p ba-commands --test gpu_persistent_samples -- --ignored

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;

/// The command runner the helpers take.
type OkFn<'a> = dyn FnMut(&str, Value) -> Value + 'a;

fn read_rgba(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgba8()
        .into_raw()
}

#[test]
#[ignore = "needs GPU"]
fn gpu_warm_render_after_samples_change_equals_cold() {
    let eng = BlenderEngine::init_default(true).expect("ba_init(gpu) failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-cycles-persistent-samples-gpu");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_gpu_persist_samples_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let png = |name: &str| {
        dir.join(format!("{name}.png"))
            .to_string_lossy()
            .into_owned()
    };

    ok("session.reset", json!({"width": 48, "height": 27}));
    ok(
        "render.configure",
        json!({"engine": "BLENDER_EEVEE", "cycles_device": "CPU", "samples": 8, "view_transform": "Standard"}),
    );
    for (path, value) in [
        ("scene.cycles.use_denoising", json!(false)),
        ("scene.cycles.seed", json!(0)),
        ("scene.render.dither_intensity", json!(0.0)),
    ] {
        ok("rna.set", json!({"path": path, "value": value}));
    }
    ok(
        "camera.configure",
        json!({"name": "Cam", "location": [5.0, -5.0, 3.5], "look_at": [0.0, 0.0, 0.0], "set_active": true}),
    );
    ok("object.create", json!({"type": "monkey", "name": "Base"}));
    ok(
        "light.configure",
        json!({"name": "Key", "light_type": "POINT", "energy": 800.0, "location": [3.0, -2.0, 4.0]}),
    );
    ok("world.configure", json!({"color": [0.05, 0.06, 0.08]}));

    let mut failures = Vec::new();
    let mut compare_cold = |ok: &mut OkFn<'_>, label: &str, engine: &str, frame_params: Value| {
        let blend = dir.join(format!("{label}.blend"));
        ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        ok("session.open", json!({"path": blend.to_string_lossy()}));
        let mut p = frame_params;
        p["engine"] = json!(engine);
        p["frame"] = json!(1);
        p["path"] = json!(png(&format!("{label}_cold")));
        ok("render.frame", p);
        let a = read_rgba(Path::new(&png(&format!("{label}_warm"))));
        let b = read_rgba(Path::new(&png(&format!("{label}_cold"))));
        let d = a
            .iter()
            .zip(&b)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        if d != 0 {
            failures.push(format!("{label}: warm differs from cold by up to {d}/255"));
        }
    };

    for engine in ["BLENDER_EEVEE", "BLENDER_WORKBENCH"] {
        let frame = |ok: &mut OkFn<'_>, extra: Value, out: String| {
            let mut p = extra;
            p["engine"] = json!(engine);
            p["frame"] = json!(1);
            p["path"] = json!(out);
            ok("render.frame", p);
        };
        // render.configure samples change.
        frame(&mut ok, json!({}), png(&format!("{engine}_cfg_before")));
        ok("render.configure", json!({"samples": 1}));
        frame(&mut ok, json!({}), png(&format!("{engine}_cfg_warm")));
        compare_cold(&mut ok, &format!("{engine}_cfg"), engine, json!({}));
        ok("render.configure", json!({"samples": 8}));
        // Override, then the restore.
        frame(&mut ok, json!({}), png(&format!("{engine}_ovr_before")));
        frame(
            &mut ok,
            json!({"samples": 2}),
            png(&format!("{engine}_ovr_warm")),
        );
        frame(&mut ok, json!({}), png(&format!("{engine}_rst_warm")));
        compare_cold(&mut ok, &format!("{engine}_rst"), engine, json!({}));
        compare_cold(
            &mut ok,
            &format!("{engine}_ovr"),
            engine,
            json!({"samples": 2}),
        );
    }
    // Workbench anti-aliasing samples.
    ok(
        "render.frame",
        json!({"engine": "BLENDER_WORKBENCH", "frame": 1, "path": png("wb_aa_before")}),
    );
    ok(
        "rna.set",
        json!({"path": "scene.display.render_aa", "value": "OFF"}),
    );
    ok(
        "render.frame",
        json!({"engine": "BLENDER_WORKBENCH", "frame": 1, "path": png("wb_aa_warm")}),
    );
    compare_cold(&mut ok, "wb_aa", "BLENDER_WORKBENCH", json!({}));

    // Cycles at 4 spp, an EEVEE detour while samples drop to 1, Cycles again.
    ok("render.configure", json!({"samples": 4}));
    ok(
        "render.frame",
        json!({"engine": "CYCLES", "frame": 1, "path": png("mix_before")}),
    );
    ok(
        "render.frame",
        json!({"engine": "BLENDER_EEVEE", "frame": 1, "path": png("mix_eevee")}),
    );
    ok("render.configure", json!({"samples": 1}));
    ok(
        "render.frame",
        json!({"engine": "BLENDER_EEVEE", "frame": 1, "path": png("mix_eevee2")}),
    );
    ok(
        "render.frame",
        json!({"engine": "CYCLES", "frame": 1, "path": png("mix_warm")}),
    );
    compare_cold(&mut ok, "mix", "CYCLES", json!({}));

    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "stale warm renders:\n{}",
        failures.join("\n")
    );
}
