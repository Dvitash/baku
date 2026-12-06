//! script.run over the daemon socket (cargo feature "script"): one request runs many
//! commands in-process; a background script.run is a job; an uncaught command error keeps
//! its code. GPU-free: the daemon runs on this test's main thread with init_gpu = false.
#![cfg(feature = "script")]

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
        std::env::temp_dir().join(format!("ba-script-socket-{}-{}", std::process::id(), nanos));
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

fn client_scenario(socket: &Path) {
    let mut stream = connect(socket);
    ok(&mut stream, "session.reset", json!({}));
    let out = ok(
        &mut stream,
        "script.run",
        json!({"code": "for (let i = 0; i < 20; i++) await ba.object.create({type: 'empty', name: 'E' + i});\nreturn (await ba.scene.inspect({})).objects.length"}),
    );
    assert_eq!(out["result"], json!(20), "{out}");
    assert_eq!(out["calls"]["count"], json!(21), "{out}");
    // The objects persist in the session after the script.
    let scene = ok(&mut stream, "scene.object_inspect", json!({"name": "E19"}));
    assert_eq!(scene["name"], json!("E19"));

    // An uncaught command error fails the request with that command's code.
    let failed = call(
        &mut stream,
        "script.run",
        json!({"code": "await ba.scene.object_inspect({name: 'Nope'})"}),
    );
    let error = failed.error.expect("uncaught NOT_FOUND");
    assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
    assert_eq!(
        error.details.as_ref().unwrap()["first_error"]["command"],
        json!("scene.object_inspect")
    );

    // As a background job: job.wait returns the script's result.
    let job = ok(
        &mut stream,
        "script.run",
        json!({"code": "return (await ba.scene.object_inspect({name: 'E3'})).name", "background": true}),
    );
    let done = ok(
        &mut stream,
        "job.wait",
        json!({"job_id": job["job_id"], "timeout_ms": 10000}),
    );
    assert_eq!(done["state"], json!("succeeded"), "{done}");
    assert_eq!(done["result"]["result"], json!("E3"), "{done}");
    // job.cancel stops a background script promptly, computing or between calls.
    for code in [
        "while (true) {}",
        "while (true) await ba.scene.object_inspect({name: 'E1'});",
    ] {
        let job = ok(
            &mut stream,
            "script.run",
            json!({"code": code, "background": true}),
        );
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        ok(&mut stream, "job.cancel", json!({"job_id": job["job_id"]}));
        let done = ok(
            &mut stream,
            "job.wait",
            json!({"job_id": job["job_id"], "timeout_ms": 10000}),
        );
        assert_eq!(done["state"], json!("cancelled"), "{code}: {done}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{code}: {:?}",
            started.elapsed()
        );
    }
    // The session still serves requests afterwards.
    ok(&mut stream, "scene.object_inspect", json!({"name": "E2"}));
    ok(&mut stream, "session.shutdown", json!({}));
}

#[test]
fn script_run_over_the_socket() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let client_socket = socket.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket));
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: "teartest-script-socket".to_string(),
        token: None,
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(1)),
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
