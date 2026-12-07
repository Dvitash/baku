//! A warm (persistent-data) Cycles render after a Cycles settings change equals a cold render
//! of the same saved state: sample count (render.configure and the render.frame override, and
//! the restore after the override), adaptive sampling, seed, sampling pattern, bounces, denoise.
//! Cycles CPU, so it runs without a GPU.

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

fn max_diff(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len(), "image sizes differ");
    a.iter()
        .zip(b)
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0)
}

#[test]
fn warm_cycles_render_after_settings_change_equals_cold() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-cycles-persistent-samples");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_cycles_persist_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let png = |name: &str| dir.join(format!("{name}.png"));

    ok("session.reset", json!({"width": 48, "height": 27}));
    ok(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 4, "view_transform": "Standard"}),
    );
    for (path, value) in [
        ("scene.cycles.use_denoising", json!(false)),
        ("scene.cycles.seed", json!(0)),
        ("scene.cycles.use_animated_seed", json!(false)),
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
    let check = |ok: &mut OkFn<'_>,
                 label: &str,
                 change: &dyn Fn(&mut OkFn<'_>),
                 warm_params: Value|
     -> Option<String> {
        // Warm up persistent data with the current settings, then change one.
        ok(
            "render.frame",
            json!({"frame": 1, "path": png(&format!("{label}_before")).to_string_lossy()}),
        );
        change(ok);
        let mut params = warm_params;
        params["frame"] = json!(1);
        params["path"] = json!(png(&format!("{label}_warm")).to_string_lossy());
        ok("render.frame", params);
        let blend = dir.join(format!("{label}.blend"));
        ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        ok("session.open", json!({"path": blend.to_string_lossy()}));
        ok(
            "render.frame",
            json!({"frame": 1, "path": png(&format!("{label}_cold")).to_string_lossy()}),
        );
        let d = max_diff(
            &read_rgba(&png(&format!("{label}_warm"))),
            &read_rgba(&png(&format!("{label}_cold"))),
        );
        (d != 0).then(|| format!("{label}: warm differs from cold by up to {d}/255"))
    };
    let rna = |path: &'static str, value: Value| {
        move |ok: &mut OkFn<'_>| {
            ok("rna.set", json!({"path": path, "value": value.clone()}));
        }
    };

    failures.extend(check(
        &mut ok,
        "samples_configure",
        &|ok| {
            ok("render.configure", json!({"samples": 1}));
        },
        json!({}),
    ));
    failures.extend(check(
        &mut ok,
        "samples_configure_up",
        &|ok| {
            ok("render.configure", json!({"samples": 4}));
        },
        json!({}),
    ));
    // render.frame's samples override: the warm render uses 2 spp, the saved scene keeps 4, so the
    // cold render runs at 2 spp too via the same override.
    {
        ok(
            "render.frame",
            json!({"frame": 1, "path": png("override_before").to_string_lossy()}),
        );
        ok(
            "render.frame",
            json!({"frame": 1, "samples": 2, "path": png("override_warm").to_string_lossy()}),
        );
        // The restore after the override: the next plain render is back at 4 spp.
        ok(
            "render.frame",
            json!({"frame": 1, "path": png("override_restored_warm").to_string_lossy()}),
        );
        let blend = dir.join("override.blend");
        ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        ok("session.open", json!({"path": blend.to_string_lossy()}));
        ok(
            "render.frame",
            json!({"frame": 1, "path": png("override_restored_cold").to_string_lossy()}),
        );
        ok("session.open", json!({"path": blend.to_string_lossy()}));
        ok(
            "render.frame",
            json!({"frame": 1, "samples": 2, "path": png("override_cold").to_string_lossy()}),
        );
        for (warm, cold) in [
            ("override_warm", "override_cold"),
            ("override_restored_warm", "override_restored_cold"),
        ] {
            let d = max_diff(&read_rgba(&png(warm)), &read_rgba(&png(cold)));
            if d != 0 {
                failures.push(format!("{warm}: warm differs from cold by up to {d}/255"));
            }
        }
    }
    failures.extend(check(
        &mut ok,
        "adaptive_threshold",
        &rna("scene.cycles.adaptive_threshold", json!(0.5)),
        json!({}),
    ));
    failures.extend(check(
        &mut ok,
        "adaptive_off",
        &rna("scene.cycles.use_adaptive_sampling", json!(false)),
        json!({}),
    ));
    failures.extend(check(
        &mut ok,
        "seed",
        &rna("scene.cycles.seed", json!(7)),
        json!({}),
    ));
    failures.extend(check(
        &mut ok,
        "sampling_pattern",
        &rna("scene.cycles.sampling_pattern", json!("BLUE_NOISE")),
        json!({}),
    ));
    failures.extend(check(
        &mut ok,
        "max_bounces",
        &rna("scene.cycles.max_bounces", json!(1)),
        json!({}),
    ));
    failures.extend(check(
        &mut ok,
        "denoise_on",
        &rna("scene.cycles.use_denoising", json!(true)),
        json!({}),
    ));
    failures.extend(check(
        &mut ok,
        "python_exec_samples",
        &|ok| {
            ok(
                "python.exec",
                json!({"code": "import bpy\nbpy.context.scene.cycles.samples = 3\nresult = 1"}),
            );
        },
        json!({}),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "stale warm renders:\n{}",
        failures.join("\n")
    );
}
