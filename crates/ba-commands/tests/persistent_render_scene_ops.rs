//! Persistent (warm) renders must pick up objects added or removed by every scene op.
//!
//! Each op that adds data has to invalidate the reused render depsgraph (relations + the
//! headless mutation counter); otherwise a warm render keeps the old object set. Cycles CPU
//! only, so it runs without a GPU.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

struct Harness {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
    dir: PathBuf,
}

impl Harness {
    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.handlers
            .dispatch(
                cmd,
                &params,
                &self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    }

    fn render(&mut self, name: &str) -> Vec<u8> {
        let path = self.dir.join(format!("{name}.png"));
        self.ok(
            "render.frame",
            json!({"engine": "CYCLES", "frame": 1, "path": path.to_string_lossy()}),
        );
        read_rgb(&path)
    }

    /// Save, reopen (drops all persistent render data) and render cold.
    fn render_cold(&mut self, name: &str) -> Vec<u8> {
        let blend = self.dir.join(format!("{name}.blend"));
        self.ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        self.ok("session.open", json!({"path": blend.to_string_lossy()}));
        self.render(&format!("{name}_cold"))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn read_rgb(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgb8()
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

fn changed_pixels(a: &[u8], b: &[u8]) -> usize {
    a.chunks(3)
        .zip(b.chunks(3))
        .filter(|(x, y)| x.iter().zip(y.iter()).any(|(p, q)| p.abs_diff(*q) > 8))
        .count()
}

/// Builds the base scene (camera, light, world, one cube) with deterministic Cycles CPU settings.
fn base_scene(h: &mut Harness) {
    h.ok("session.reset", json!({"width": 48, "height": 27}));
    h.ok(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 4, "view_transform": "Standard"}),
    );
    for (path, value) in [
        ("scene.cycles.use_denoising", json!(false)),
        ("scene.cycles.seed", json!(0)),
        ("scene.cycles.use_animated_seed", json!(false)),
        ("scene.render.dither_intensity", json!(0.0)),
    ] {
        h.ok("rna.set", json!({"path": path, "value": value}));
    }
    h.ok(
        "camera.configure",
        json!({"name": "Cam", "location": [5.0, -5.0, 3.5], "look_at": [0.0, 0.0, 0.5], "set_active": true}),
    );
    h.ok(
        "light.configure",
        json!({"name": "Key", "light_type": "POINT", "energy": 800.0, "location": [3.0, -2.0, 4.0]}),
    );
    h.ok("world.configure", json!({"color": [0.05, 0.06, 0.08]}));
    h.ok(
        "object.create",
        json!({"type": "cube", "name": "Base", "location": [-1.5, 0.0, 0.0], "scale": [0.5, 0.5, 0.5]}),
    );
}

/// Renders warm, applies `op`, renders warm again: the op must show up and match a cold render.
fn check_op(h: &mut Harness, label: &str, op: impl FnOnce(&mut Harness)) {
    base_scene(h);
    let before = h.render(&format!("{label}_before"));
    op(h);
    let warm = h.render(&format!("{label}_warm"));
    let changed = changed_pixels(&before, &warm);
    assert!(
        changed >= 20,
        "[{label}] warm render after the op is unchanged ({changed} px differ): stale persistent render"
    );
    let cold = h.render_cold(label);
    let d = max_diff(&warm, &cold);
    assert!(
        d <= 2,
        "[{label}] warm render differs from cold render (max {d}/255)"
    );
}

#[test]
fn warm_render_picks_up_objects_from_every_create_path() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let dir = std::env::temp_dir().join(format!("ba_persist_ops_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut h = Harness {
        eng,
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-fix-shim-digest-render-persist"),
        cfg,
        dir,
    };

    check_op(&mut h, "monkey", |h| {
        let r = h.ok(
            "object.create",
            json!({"type": "monkey", "name": "O1", "location": [0.0, 0.0, 1.2], "scale": [0.6, 0.6, 0.6]}),
        );
        assert_eq!(r["name"], "O1", "object.create result: {r}");
        let info = h.ok("scene.object_inspect", json!({"name": "O1"}));
        assert!(
            info.to_string().contains("507"),
            "monkey has no Suzanne topology (507 verts): {info}"
        );
    });
    check_op(&mut h, "curve", |h| {
        h.ok(
            "object.create",
            json!({"type": "curve", "name": "C1", "params": {"points": [[-1.0, 0.0, 1.0], [1.0, 0.0, 1.0], [1.0, 0.0, 2.0]], "extrude": 0.25}}),
        );
    });
    check_op(&mut h, "mesh_from_data", |h| {
        h.ok(
            "mesh.from_data",
            json!({"name": "Tri", "vertices": [[0.0, -0.5, 0.0], [1.5, -0.5, 0.0], [0.5, 0.5, 2.0]], "faces": [[0, 1, 2]]}),
        );
    });
}
