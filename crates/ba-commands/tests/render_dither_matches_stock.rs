//! render.frame's 8-bit output matches stock Blender for the same .blend, including the scene's
//! dither (scene.render.dither_intensity): Cycles CPU, so it runs without a GPU. Compares against
//! `~/opt/blender/blender -b` (BA_STOCK_BLENDER overrides); skipped when stock Blender is missing.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

fn read_rgb(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgb8()
        .into_raw()
}

#[test]
fn render_frame_dither_matches_stock_blender() {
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
    let mut state = SessionState::new("teartest-fix-shim-digest-render-dither");
    let mut cfg = BaConfig {
        gpu: false,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_dither_stock_{}", std::process::id()));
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
    ok(
        "object.create",
        json!({"type": "uv_sphere", "name": "Ball"}),
    );
    ok(
        "light.configure",
        json!({"name": "Key", "light_type": "POINT", "energy": 800.0, "location": [3.0, -2.0, 4.0]}),
    );
    ok("world.configure", json!({"color": [0.05, 0.06, 0.08]}));

    for dither in [1.0, 0.0] {
        ok(
            "rna.set",
            json!({"path": "scene.render.dither_intensity", "value": dither}),
        );
        let ours = dir.join(format!("ours_{dither}.png"));
        ok(
            "render.frame",
            json!({"frame": 1, "out": ours.to_string_lossy()}),
        );
        let blend = dir.join(format!("scene_{dither}.blend"));
        ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        let prefix = dir.join(format!("stock_{dither}_"));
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
        let (a, b) = (read_rgb(&ours), read_rgb(&stock_png));
        assert_eq!(a.len(), b.len(), "image sizes differ");
        let max = a
            .iter()
            .zip(&b)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        assert_eq!(
            max, 0,
            "dither {dither}: ours vs stock Blender differ by up to {max}/255"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
