//! GPU render parity with stock Blender: EEVEE and Workbench renders (SUBSURF objects at several
//! levels, the AgX view) equal stock `~/opt/blender/blender -b` renders of the same .blend, Workbench
//! byte for byte and EEVEE within `PixelTolerance::CROSS_PROCESS` (stock is another process,
//! and stock EEVEE is not reproducible across processes). SUBSURF used to go through GPU subdivision here (this process has
//! a GPU context from the start) while stock tessellates on the CPU for final renders.
//!
//! Run with the GPU free: cargo test -p ba-commands --test gpu_render_matches_stock -- --ignored

use ba_commands::{HandlerRegistry, SessionState};
use ba_imaging::{PixelTolerance, diff_rgba8};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

fn read_rgba(path: &Path) -> (u32, Vec<u8>) {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgba8();
    (img.width(), img.into_raw())
}

#[test]
#[ignore = "needs GPU and stock Blender"]
fn gpu_renders_match_stock_blender() {
    let stock = std::env::var_os("BA_STOCK_BLENDER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("opt/blender/blender")
        });
    assert!(
        stock.is_file(),
        "stock Blender not found at {}",
        stock.display()
    );
    let eng = BlenderEngine::init_default(true).expect("ba_init(gpu) failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-render-stock-parity-gpu");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::On,
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_gpu_render_stock_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    ok("session.reset", json!({"width": 32, "height": 18}));
    ok(
        "render.configure",
        json!({"engine": "BLENDER_EEVEE", "samples": 4, "view_transform": "Standard"}),
    );
    ok(
        "rna.set",
        json!({"path": "scene.render.dither_intensity", "value": 0.0}),
    );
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
    ok(
        "modifier.add",
        json!({"object": "Base", "type": "SUBSURF", "name": "S", "props": {"levels": 0, "render_levels": 2}}),
    );

    let mut checked = 0;
    for (label, levels, render_levels, view) in [
        ("subsurf_0_2", 0, 2, "Standard"),
        ("subsurf_1_1", 1, 1, "Standard"),
        ("agx_subsurf_1_1", 1, 1, "AgX"),
    ] {
        ok(
            "modifier.set",
            json!({"object": "Base", "name": "S", "props": {"levels": levels, "render_levels": render_levels}}),
        );
        ok("render.configure", json!({"view_transform": view}));
        for engine in ["BLENDER_EEVEE", "BLENDER_WORKBENCH"] {
            let tag = format!("{label}_{engine}");
            let ours = dir.join(format!("ours_{tag}.png"));
            ok(
                "render.frame",
                json!({"engine": engine, "frame": 1, "path": ours.to_string_lossy()}),
            );
            ok("render.configure", json!({"engine": engine}));
            let blend = dir.join(format!("scene_{tag}.blend"));
            ok(
                "session.save",
                json!({"path": blend.to_string_lossy(), "copy": true}),
            );
            let prefix = dir.join(format!("stock_{tag}_"));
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
            let ((wa, a), (wb, b)) = (read_rgba(&ours), read_rgba(&stock_png));
            assert_eq!((wa, a.len()), (wb, b.len()), "{tag}: image sizes differ");
            let tol = if engine == "BLENDER_EEVEE" {
                PixelTolerance::CROSS_PROCESS
            } else {
                PixelTolerance::EXACT
            };
            let d = diff_rgba8(&a, &b, wa, true);
            assert!(
                tol.allows(&d),
                "{tag}: differs from stock Blender beyond {tol:?} (first: x, y, ours, stock): {d:?}"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 6);
    let _ = std::fs::remove_dir_all(&dir);
}
