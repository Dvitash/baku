//! A daemon asked for the GPU on a machine where no GPU backend comes up (here: the Vulkan loader
//! finds no driver, as in a container without the GPU's userspace) boots GPU-free instead of
//! crashing: session.info says the GPU is off, Cycles renders on the CPU, EEVEE is refused as in
//! any GPU-free session, and it exits cleanly. Touches no GPU (no Vulkan driver loads, and a
//! GPU-free daemon never probes Cycles' GPU devices).

use ba_supervisor::SessionClient;
use serde_json::json;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn a_gpu_daemon_without_a_vulkan_driver_runs_gpu_free() {
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("novk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // Short: socket paths must fit in 100 bytes.
    let socket = std::env::temp_dir().join(format!("ba-novk-{}.sock", std::process::id()));
    let log = std::fs::File::create(root.join("daemon.log")).unwrap();
    let none = root.join("no-driver.json");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_ba-daemon"))
        .env("BAKU_RUNTIME_DIR", root.join("rt"))
        .env("BAKU_TOKEN", "t")
        .env("VK_ICD_FILENAMES", &none)
        .env("VK_DRIVER_FILES", &none)
        .args([
            "--session",
            "novk",
            "--gpu",
            "--idle-shutdown",
            "0",
            "--socket",
        ])
        .arg(&socket)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .expect("start ba-daemon");
    let client = SessionClient::new(socket.clone(), "t");
    let started = Instant::now();
    while client.ping().is_err() {
        if let Ok(Some(status)) = daemon.try_wait() {
            panic!(
                "ba-daemon exited during boot ({status}): {}",
                std::fs::read_to_string(root.join("daemon.log")).unwrap_or_default()
            );
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "ba-daemon never answered"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let info = client.call("session.info", json!({})).unwrap();
    assert_eq!(info["gpu"]["enabled"], false, "{info}");
    client
        .call(
            "script.run",
            json!({"code": "const sc = C.scene;
sc.render.engine = 'CYCLES';
sc.cycles.samples = 1;
sc.render.resolution_x = 32;
sc.render.resolution_y = 18;"}),
        )
        .unwrap();
    let png = root.join("frame.png");
    let frame = client.call("render.frame", json!({"path": png})).unwrap();
    assert_eq!(frame["device"], "CPU", "{frame}");
    assert!(png.is_file(), "{frame}");
    let eevee = client
        .call(
            "render.frame",
            json!({"path": root.join("eevee.png"), "engine": "BLENDER_EEVEE"}),
        )
        .unwrap_err();
    assert!(
        matches!(&eevee, ba_supervisor::SupervisorError::Remote(body) if body.code == ba_supervisor::ba_protocol::ErrorCode::InvalidState),
        "{eevee:?}"
    );
    client.call("session.shutdown", json!({})).unwrap();
    assert!(daemon.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&root);
}
