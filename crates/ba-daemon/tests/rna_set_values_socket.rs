//! rna.set value errors and misplaced nested params on the daemon socket, as the CLI --json and
//! MCP front doors send them: a value of the wrong JSON type names what arrived and the params to
//! send; a driver write reports whether the driver resolves now; object.create's top-level
//! light_type says it belongs inside params. GPU-free: the daemon runs on this test's main thread.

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
    let dir = std::env::temp_dir().join(format!(
        "ba-rna-set-values-{}-{}",
        std::process::id(),
        nanos
    ));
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

fn client_scenario(socket: &Path) {
    let mut stream = connect(socket);
    assert!(call(&mut stream, "session.reset", json!({})).ok);

    // A numeric string for an INT is read as the number, with a warning.
    let response = call(
        &mut stream,
        "rna.set",
        json!({"path": "scene.frame_current", "value": "2"}),
    );
    let result = response
        .result
        .expect("a numeric string for an INT is read");
    assert_eq!(result["value"], 2, "{result}");
    assert!(
        result["warnings"][0]
            .as_str()
            .unwrap()
            .contains("was read as 2"),
        "{result}"
    );
    let response = call(
        &mut stream,
        "rna.set",
        json!({"path": "scene.frame_current", "value": "two"}),
    );
    let error = response.error.expect("a non-numeric string is rejected");
    assert_eq!(error.code, ErrorCode::ValidationError);
    assert!(
        error.message.contains("needs a JSON number"),
        "{}",
        error.message
    );

    let response = call(
        &mut stream,
        "rna.set",
        json!({"path": "scene.render.filepath", "value": ["x"]}),
    );
    let error = response.error.expect("an array for a STRING is rejected");
    assert_eq!(error.code, ErrorCode::ValidationError);
    assert!(
        error
            .message
            .contains("needs a JSON string; got a JSON array"),
        "{}",
        error.message
    );
    assert_eq!(error.details.unwrap()["suggested_value"], "x");

    let build = "o = bpy.data.objects.new('E', None)\nbpy.context.scene.collection.objects.link(o)\n\
                 o['lift'] = 1.0\nd = o.driver_add('location', 0).driver\nv = d.variables.new()\n\
                 v.name = 'lift'\nv.targets[0].id = o\nv.targets[0].data_path = '[\"lift\"]'\n\
                 d.expression = 'lift'\nresult = True";
    let built = call(&mut stream, "python.exec", json!({"code": build}));
    assert!(built.ok, "{:?}", built.error);
    let target =
        "objects[\"E\"].animation_data.drivers[0].driver.variables[0].targets[0].data_path";
    // The driver data_path sent as a JSON array: the suggestion is the text that resolves.
    let response = call(
        &mut stream,
        "rna.set",
        json!({"path": target, "value": ["lift"]}),
    );
    let error = response.error.expect("an array for a STRING is rejected");
    assert_eq!(error.details.unwrap()["suggested_value"], "[\"lift\"]");
    let set = call(
        &mut stream,
        "rna.set",
        json!({"path": target, "value": "[\"lfit\"]"}),
    );
    let result = set.result.expect("written");
    assert_eq!(result["driver"]["is_valid"], false, "{result}");
    assert_eq!(
        result["driver"]["issues"][0]["fix"]["params"]["value"],
        "[\"lift\"]"
    );
    assert!(result["warnings"][0].as_str().is_some(), "{result}");
    let fix = result["driver"]["issues"][0]["fix"]["params"].clone();
    let set = call(&mut stream, "rna.set", fix);
    assert_eq!(set.result.expect("written")["driver"]["is_valid"], true);

    let response = call(
        &mut stream,
        "object.create",
        json!({"type": "light", "light_type": "AREA"}),
    );
    let error = response.error.expect("top-level light_type is rejected");
    assert!(
        error
            .message
            .contains("light_type is not a top-level parameter; pass it inside params"),
        "{}",
        error.message
    );
    let created = call(
        &mut stream,
        "object.create",
        json!({"type": "light", "params": {"light_type": "AREA"}}),
    );
    assert!(created.ok, "{:?}", created.error);
    // A value Blender clamps to the property's hard range is a failure, not a quiet write:
    // the property kept nothing the caller asked for.
    let camera = call(
        &mut stream,
        "object.create",
        json!({"type": "camera", "name": "ClampCam"}),
    );
    assert!(camera.ok, "{:?}", camera.error);
    let before = call(
        &mut stream,
        "rna.get",
        json!({"path": "cameras[\"ClampCam\"].lens"}),
    );
    let lens_before = before.result.expect("lens reads")["value"].clone();
    let clamped = call(
        &mut stream,
        "rna.set",
        json!({"path": "cameras[\"ClampCam\"].lens", "value": -5}),
    );
    let error = clamped.error.expect("a clamped write fails");
    assert_eq!(error.code, ErrorCode::ValidationError, "{error:?}");
    let details = error.details.expect("details");
    assert_eq!(details["requested"], json!(-5), "{details}");
    assert_eq!(details["restored"], json!(true), "{details}");
    assert_eq!(
        details["fix"]["params"]["value"], details["stored"],
        "{details}"
    );
    // Restored: the failed call left the property as it was.
    let after = call(
        &mut stream,
        "rna.get",
        json!({"path": "cameras[\"ClampCam\"].lens"}),
    );
    assert_eq!(after.result.expect("lens reads")["value"], lens_before);
    // An in-range write still works, float storage and all.
    let kept = call(
        &mut stream,
        "rna.set",
        json!({"path": "cameras[\"ClampCam\"].lens", "value": 35.5}),
    );
    assert!(kept.ok, "{:?}", kept.error);
}

#[test]
fn rna_set_values_and_nested_params_on_the_socket() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    let client_socket = socket.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket));

    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: "teartest-r2-eval2-values".to_string(),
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
    client_result.expect("client scenario failed");
    let _ = fs::remove_dir_all(root);
}
