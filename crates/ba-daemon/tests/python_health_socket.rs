//! python.run_file's health over the daemon socket: on by default, the health param
//! is validated, and config.python_health turns it off. GPU-free: the daemon runs on this test's
//! main thread with init_gpu = false.

use ba_daemon::ServerOptions;
use ba_protocol::{ErrorCode, Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

fn temp_root() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("ba-python-health-{}-{}", std::process::id(), nanos));
    fs::create_dir_all(&dir).expect("create temp root");
    dir
}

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

fn call(stream: &mut UnixStream, cmd: &str, params: Value) -> Response {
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
    serde_json::from_value(value).expect("response decodes")
}

fn ok(stream: &mut UnixStream, cmd: &str, params: Value) -> Value {
    let response = call(stream, cmd, params);
    assert!(response.ok, "{cmd}: {:?}", response.error);
    response.result.unwrap()
}

fn client_scenario(socket: &Path, root: &Path) {
    let mut stream = connect(socket);
    ok(&mut stream, "session.reset", json!({}));
    let build = root.join("build.py");
    fs::write(
        &build,
        "m = bpy.data.meshes.new('M')\nm.from_pydata([(0,0,0),(1,0,0),(0,1,0)], [], [(0,1,2)])\nbpy.context.scene.collection.objects.link(bpy.data.objects.new('Tri', m))\n",
    )
    .unwrap();
    let built = ok(
        &mut stream,
        "python.run_file",
        json!({"path": build.to_str().unwrap()}),
    );
    let health = &built["health"];
    assert_eq!(health["counts"]["objects"], 1, "{health}");
    assert_eq!(health["no_material"]["items"], json!(["Tri"]), "{health}");
    assert_eq!(health["diff"]["objects"]["added_names"], json!(["Tri"]));

    let script = root.join("move.py");
    fs::write(&script, "bpy.data.objects['Tri'].location.x = 2.0\n").unwrap();
    let ran = ok(
        &mut stream,
        "python.run_file",
        json!({"path": script.to_str().unwrap()}),
    );
    assert_eq!(ran["health"]["diff"]["since"], "previous_run");
    assert_eq!(
        ran["health"]["diff"]["objects"]["changed_names"],
        json!(["Tri"])
    );

    let rejected = call(
        &mut stream,
        "python.run_file",
        json!({"path": script.to_str().unwrap(), "health": "no"}),
    );
    let error = rejected.error.expect("health must be a boolean");
    assert_eq!(error.code, ErrorCode::ValidationError);
    assert!(error.message.contains("params.health"), "{}", error.message);

    ok(
        &mut stream,
        "config.set",
        json!({"python_health": false, "persist": false}),
    );
    let quiet = ok(
        &mut stream,
        "python.run_file",
        json!({"path": script.to_str().unwrap()}),
    );
    assert!(quiet.get("health").is_none(), "{quiet}");
    let config = ok(&mut stream, "config.get", json!({}));
    assert_eq!(config["config"]["python_health"], false);
    assert_eq!(config["defaults"]["python_health"], true);
}

#[test]
fn python_health_over_the_socket() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let config_path = root.join("config.json");

    let client_socket = socket.clone();
    let client_root = root.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket, &client_root));

    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: "teartest-r2-health-socket".to_string(),
        token: None,
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(1)),
        pool_index: Some(1),
        owner_pid: None,
        config_path: Some(config_path),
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
    client_result.expect("client scenario failed");
    let _ = fs::remove_dir_all(&root);
}
