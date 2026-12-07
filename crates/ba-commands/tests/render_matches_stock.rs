//! render.frame's 8-bit PNG equals stock Blender's for the same .blend, as stock-vs-stock does:
//! dither (scene.render.dither_intensity, also next to clipping), AgX, and straight alpha with
//! film_transparent. Cycles CPU, so it runs without a GPU. Compares against
//! `~/opt/blender/blender -b` (BA_STOCK_BLENDER overrides); skipped when stock Blender is missing.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

fn read_rgba(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgba8()
        .into_raw()
}

#[test]
fn render_frame_matches_stock_blender() {
    let stock = std::env::var_os("BA_STOCK_BLENDER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("opt/blender/blender")
        });
    if !stock.is_file() {
        eprintln!("skipping: stock Blender not found at {}", stock.display());
        return;
    }
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-render-stock-parity");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_render_stock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    ok("session.reset", json!({"width": 48, "height": 27}));
    ok(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 4, "view_transform": "Standard"}),
    );
    for (path, value) in [
        ("scene.cycles.use_denoising", json!(false)),
        ("scene.cycles.seed", json!(0)),
        ("scene.cycles.use_animated_seed", json!(false)),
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

    // Each case changes the scene, then ours and stock render the same saved file.
    let cases: [(&str, Vec<(&str, Value)>); 5] = [
        (
            "dither_1",
            vec![("rna:scene.render.dither_intensity", json!(1.0))],
        ),
        (
            "dither_0",
            vec![("rna:scene.render.dither_intensity", json!(0.0))],
        ),
        (
            "agx_dither_0",
            vec![("configure", json!({"view_transform": "AgX"}))],
        ),
        (
            "clipping_dither_1",
            vec![
                ("configure", json!({"view_transform": "Standard"})),
                ("rna:scene.render.dither_intensity", json!(1.0)),
                ("world", json!({"color": [0.0, 0.0, 0.3], "strength": 1.7})),
            ],
        ),
        (
            "film_transparent_rgba",
            vec![
                ("rna:scene.render.dither_intensity", json!(0.0)),
                (
                    "world",
                    json!({"color": [0.05, 0.06, 0.08], "strength": 1.0}),
                ),
                ("configure", json!({"film_transparent": true})),
                ("rna:scene.render.image_settings.color_mode", json!("RGBA")),
            ],
        ),
    ];
    for (label, steps) in cases {
        for (step, value) in steps {
            match step.strip_prefix("rna:") {
                Some(path) => {
                    ok("rna.set", json!({"path": path, "value": value}));
                }
                None if step == "configure" => {
                    ok("render.configure", value);
                }
                None => {
                    ok("world.configure", value);
                }
            }
        }
        let ours = dir.join(format!("ours_{label}.png"));
        ok(
            "render.frame",
            json!({"frame": 1, "path": ours.to_string_lossy()}),
        );
        let blend = dir.join(format!("scene_{label}.blend"));
        ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        let prefix = dir.join(format!("stock_{label}_"));
        let out = Command::new(&stock)
            .args(["-b", "--factory-startup"])
            .arg(&blend)
            .arg("-o")
            .arg(format!("{}#", prefix.display()))
            .args(["-F", "PNG", "-f", "1"])
            .output()
            .expect("run stock blender");
        let stock_png = PathBuf::from(format!("{}1.png", prefix.display()));
        assert!(
            stock_png.is_file(),
            "stock Blender wrote no frame: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let (a, b) = (read_rgba(&ours), read_rgba(&stock_png));
        assert_eq!(a.len(), b.len(), "{label}: image sizes differ");
        let diffs: Vec<(usize, &[u8], &[u8])> = a
            .chunks(4)
            .zip(b.chunks(4))
            .enumerate()
            .filter(|(_, (x, y))| x != y)
            .map(|(i, (x, y))| (i, x, y))
            .collect();
        assert!(
            diffs.is_empty(),
            "{label}: {} px differ from stock Blender, first (px, ours, stock): {:?}",
            diffs.len(),
            &diffs[..diffs.len().min(4)]
        );
        if label == "film_transparent_rgba" {
            assert!(
                a.chunks(4).any(|p| p[3] > 0 && p[3] < 255),
                "no partially transparent pixels to compare"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
