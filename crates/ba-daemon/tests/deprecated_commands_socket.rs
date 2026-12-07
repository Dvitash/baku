//! Deprecated command names over the daemon socket and inside script.run: each runs its
//! replacement, the result warns and names the replacement, and session.info counts the uses
//! by old name. GPU-free: the daemon runs on this test's main thread with init_gpu = false.
#![cfg(feature = "script")]

use ba_daemon::ServerOptions;
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

fn connect(socket: &Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(20)))
                    .unwrap();
                return stream;
            }
            Err(error) => {
                assert!(Instant::now() < deadline, "daemon never listened: {error}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn ok(stream: &mut UnixStream, cmd: &str, params: Value) -> Value {
    let request = Request {
        id: Some(cmd.to_string()),
        cmd: cmd.to_string(),
        params,
        token: None,
        gpu_admitted: false,
    };
    write_frame(stream, &request).expect("write request");
    let value: Value = read_frame(stream)
        .expect("read response")
        .expect("daemon closed the connection");
    let response: Response = serde_json::from_value(value).expect("response decodes");
    assert!(response.ok, "{cmd}: {:?}", response.error);
    response.result.unwrap()
}

fn warns_about(result: &Value, old: &str, new: &str) {
    let warnings = result["warnings"].as_array().expect("warnings");
    assert!(
        warnings.iter().any(|w| {
            let w = w.as_str().unwrap_or_default();
            w.contains(old) && w.contains(new)
        }),
        "{result}"
    );
}

fn client_scenario(socket: &Path) {
    let mut stream = connect(socket);
    ok(&mut stream, "session.reset", json!({}));
    ok(
        &mut stream,
        "object.create",
        json!({"type": "cube", "name": "Box", "location": [0.0, 0.0, 0.0]}),
    );
    ok(
        &mut stream,
        "object.create",
        json!({"type": "camera", "name": "Cam", "location": [0.0, -8.0, 0.0], "rotation_euler": [std::f64::consts::FRAC_PI_2, 0.0, 0.0]}),
    );
    let info = ok(&mut stream, "session.info", json!({}));
    let before = info["deprecated_commands"]["camera.visible"]
        .as_u64()
        .unwrap_or(0);

    // The old name runs the replacement with the same answer and a warning.
    let old = ok(&mut stream, "camera.visible", json!({"camera": "Cam"}));
    let new = ok(&mut stream, "camera.project", json!({"camera": "Cam"}));
    warns_about(&old, "camera.visible", "camera.project");
    assert_eq!(old["objects"], new["objects"]);
    assert_eq!(old["objects"][0]["name"], "Box", "{old}");
    assert!(new.get("warnings").is_none(), "{new}");

    // Inside a script: ba.camera.visible(...) is the same alias.
    let script = ok(
        &mut stream,
        "script.run",
        json!({"code": "const r = await ba.camera.visible({camera: 'Cam'}); return [r.objects[0].name, r.warnings]"}),
    );
    assert_eq!(script["result"][0], "Box", "{script}");
    assert!(
        script["result"][1][0]
            .as_str()
            .is_some_and(|w| w.contains("camera.project")),
        "{script}"
    );

    let info = ok(&mut stream, "session.info", json!({}));
    assert_eq!(
        info["deprecated_commands"]["camera.visible"],
        before + 2,
        "{info}"
    );
    assert!(
        info["commands"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c != "camera.visible"),
        "registered commands list only canonical names"
    );
    ok(&mut stream, "session.shutdown", json!({}));
}

fn temp_root() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "ba-deprecated-socket-{}-{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("create temp root");
    dir
}

#[test]
fn deprecated_commands_run_their_replacement_and_are_counted() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let client_socket = socket.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket));
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: "teartest-deprecated-socket".to_string(),
        token: None,
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(5)),
        pool_index: Some(1),
        owner_pid: None,
        config_path: Some(root.join("config.json")),
        prewarm_on_start: false,
        max_jobs_retained: 16,
        log_level: Some("error".to_string()),
    });
    let client_result = clients.join();
    assert!(
        served.is_ok(),
        "daemon returned an error: {:?}",
        served.err()
    );
    if let Err(panic) = client_result {
        std::panic::resume_unwind(panic);
    }
    let _ = fs::remove_dir_all(&root);
}
