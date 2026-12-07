//! A warm render equals a cold render of the same file, after the render's object set changed.
//!
//! Regression (tear M-REN-1@pixels): ba turns Cycles' persistent render data on for every render
//! (`scene->r.mode |= R_PERSISTENT_DATA` in ba_render_frame), and Cycles' incremental re-sync of
//! that persistent scene is not bit-exact when the set of objects changes. With two lights and the
//! scene's only mesh hidden, adding one object left one pixel 1/255 off a cold render of the same
//! saved file. Stock Blender reproduces it with use_persistent_data on and is exact without it, so
//! the shim now starts a render cold when the object set differs from the one the persistent scene
//! was built from. Cycles CPU, so this runs without a GPU.

use ba_imaging::{PixelTolerance, diff_rgba8};
use ba_supervisor::{SessionClient, SessionManager, pid_alive};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PREFIX: &str = "teartest-warm-cold-render";

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ba-warm-cold-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stops every session of the test's runtime dir, even on panic.
struct Cleanup(SessionManager);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for record in self.0.list_records() {
            let _ = self.0.stop(&record.session_id);
            if pid_alive(record.pid) {
                ba_supervisor::terminate_pid(record.pid, Duration::from_secs(2));
            }
        }
    }
}

fn manager(root: &Path) -> SessionManager {
    let config_file = root.join("config.json");
    std::fs::write(
        &config_file,
        json!({"gpu": false, "cycles_device": "CPU", "idle_shutdown_secs": 120}).to_string(),
    )
    .unwrap();
    let base = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("cache")),
        cycles_device: "CPU".into(),
        idle_shutdown_secs: 120,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    manager.set_daemon_launcher(
        ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BLENDER_AGENT_CONFIG", config_file.as_os_str()),
    );
    manager.set_init_gpu(false);
    manager.set_boot_timeout(Duration::from_secs(60));
    manager.set_call_timeout(Duration::from_secs(300));
    manager
}

fn call(client: &SessionClient, cmd: &str, params: Value) -> Value {
    client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"))
}

fn rgba(path: &Path) -> (u32, Vec<u8>) {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .to_rgba8();
    (img.width(), img.into_raw())
}

/// Render frame 1 with Cycles into `path` and read the pixels back.
fn render(client: &SessionClient, path: &Path) -> (u32, Vec<u8>) {
    call(
        client,
        "render.frame",
        json!({"engine": "CYCLES", "frame": 1, "path": path}),
    );
    rgba(path)
}

#[test]
fn a_warm_render_equals_a_cold_render_after_the_object_set_changed() {
    let tmp = Tmp::new("objset");
    let manager = manager(&tmp.0);
    let _cleanup = Cleanup(manager.clone());
    let warm_session = format!("{PREFIX}-warm");
    let cold_session = format!("{PREFIX}-cold");
    let warm = manager.ensure_running(&warm_session).expect("warm daemon");

    // tear's render fixture: a fixed seed, no denoiser and no dithering, so Cycles CPU is
    // bit-exact across processes.
    call(&warm, "session.reset", json!({"width": 32, "height": 18}));
    call(
        &warm,
        "render.configure",
        json!({"engine": "CYCLES", "samples": 4, "view_transform": "Standard"}),
    );
    for (path, value) in [
        ("scene.cycles.use_denoising", json!(false)),
        ("scene.cycles.seed", json!(0)),
        ("scene.cycles.use_animated_seed", json!(false)),
        ("scene.render.dither_intensity", json!(0.0)),
    ] {
        call(&warm, "rna.set", json!({"path": path, "value": value}));
    }
    call(
        &warm,
        "camera.configure",
        json!({"name": "Cam", "location": [5.0, -5.0, 3.5], "look_at": [0.0, 0.0, 0.0], "set_active": true}),
    );
    call(
        &warm,
        "object.create",
        json!({"type": "monkey", "name": "Base"}),
    );
    call(
        &warm,
        "light.configure",
        json!({"name": "Key", "light_type": "POINT", "energy": 800.0, "location": [3.0, -2.0, 4.0]}),
    );
    call(
        &warm,
        "world.configure",
        json!({"color": [0.05, 0.06, 0.08]}),
    );

    // The trigger: a render, then the only mesh hidden and a second light added, a second render
    // (a persistent Cycles scene with two lights and no visible mesh), then a new object.
    render(&warm, &tmp.0.join("r1.png"));
    call(
        &warm,
        "object.set",
        json!({"name": "Base", "hide_render": true}),
    );
    call(
        &warm,
        "light.configure",
        json!({"name": "L0", "light_type": "POINT", "energy": 100.0, "color": [0.1, 0.1, 0.1],
               "location": [3.0, 0.0, 0.0], "look_at": [0.0, 0.0, 0.0]}),
    );
    render(&warm, &tmp.0.join("r2.png"));
    call(
        &warm,
        "object.create",
        json!({"type": "cube", "name": "O1", "location": [0.0, 0.0, 0.0], "scale": [0.3, 0.3, 0.3],
               "smooth": false}),
    );

    let warm_path = tmp.0.join("warm.png");
    let (width, warm_px) = render(&warm, &warm_path);
    let blend = tmp.0.join("cold.blend");
    call(&warm, "session.save", json!({"path": &blend, "copy": true}));

    // The same file, opened cold in a second daemon.
    let cold = manager.ensure_running(&cold_session).expect("cold daemon");
    call(&cold, "session.open", json!({"path": &blend}));
    call(
        &cold,
        "rna.set",
        json!({"path": "scene.cycles.device", "value": "CPU"}),
    );
    let (cold_width, cold_px) = render(&cold, &tmp.0.join("cold.png"));

    assert_eq!(width, cold_width, "warm and cold rendered different sizes");
    let diff = diff_rgba8(&warm_px, &cold_px, width, true);
    assert!(
        PixelTolerance::EXACT.allows(&diff),
        "the warm render differs from a cold render of the same file: {diff:?}"
    );
}
