//! Result-schema contract for the commands only a running daemon answers:
//! job.list, job.status, job.wait, job.cancel, session.shutdown, and addon.install
//! (skipped in-process by spec_result_schema.rs because it installs files).
//!
//! A real daemon serves this test over its socket (GPU-free, like rs15_jobs_contract.rs).
//! The job commands run through their main variants: job.status queued, running and
//! finished; job.wait succeeded, failed, timed out and cancelled (stream_progress
//! off); job.cancel queued, running and terminal. addon.install installs a tiny .py
//! add-on and a .zip add-on built here, with enable off and on, into Blender user
//! dirs redirected to a temp dir. Every result must validate against the command's
//! result_schema, and its MCP structuredContent against the projected outputSchema
//! (ba_mcp::tools::output_schema), which code mode types its returns from.

use ba_daemon::ServerOptions;
use ba_protocol::{Request, Response, read_frame, write_frame};
use ba_spec::SpecRegistry;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const TOKEN: &str = "result-schema-socket-token";
const SESSION: &str = "result-schema-socket";

fn temp_root() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "ba-result-schema-socket-{}-{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("create temp root");
    dir
}

struct Client {
    stream: UnixStream,
    next_id: u64,
    registry: SpecRegistry,
}

impl Client {
    fn connect_retry(socket: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match UnixStream::connect(socket) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(60)))
                        .unwrap();
                    return Self {
                        stream,
                        next_id: 0,
                        registry: SpecRegistry::load_all(),
                    };
                }
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "daemon never accepted a connection on {socket:?}: {error}"
                    );
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    fn call(&mut self, cmd: &str, params: Value) -> io::Result<Response> {
        self.next_id += 1;
        let request = Request {
            id: Some(format!("req-{}", self.next_id)),
            cmd: cmd.to_string(),
            params,
            token: Some(TOKEN.to_string()),
            gpu_admitted: false,
        };
        write_frame(&mut self.stream, &request)?;
        let value: Value = read_frame(&mut self.stream)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed"))?;
        Ok(serde_json::from_value(value).expect("response decodes"))
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        let response = self
            .call(cmd, params.clone())
            .unwrap_or_else(|error| panic!("{cmd} {params}: {error}"));
        assert!(response.ok, "{cmd} {params} failed: {:?}", response.error);
        response.result.unwrap_or(Value::Null)
    }

    /// Call cmd and check its result against the command's result_schema and its
    /// MCP structuredContent against the projected outputSchema.
    fn checked(&mut self, cmd: &str, params: Value) -> Value {
        let result = self.ok(cmd, params.clone());
        self.validate(cmd, &params, &result);
        result
    }

    fn validate(&self, cmd: &str, params: &Value, result: &Value) {
        let spec = self.registry.get(cmd).expect("spec");
        let errors = ba_spec::validator::validate_params(result, &spec.result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} {params} result does not match its result_schema: {}\nresult: {result}",
            errors.join("; ")
        );
        let structured = ba_mcp::result::tool_result(spec, result)["structuredContent"].clone();
        let errors =
            ba_spec::validator::validate_params(&structured, &ba_mcp::tools::output_schema(spec));
        assert!(
            errors.is_empty(),
            "{cmd} {params} structuredContent does not match its MCP outputSchema: {}\nresult: {result}",
            errors.join("; ")
        );
    }

    fn submit(&mut self, cmd: &str, mut params: Value) -> String {
        params["background"] = json!(true);
        let accepted = self.ok(cmd, params);
        accepted["job_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no job_id in {accepted}"))
            .to_string()
    }

    fn selftest(&mut self, steps: u64, step_ms: u64) -> String {
        self.submit(
            "daemon.selftest",
            json!({"steps": steps, "step_ms": step_ms}),
        )
    }

    fn wait_until_running(&mut self, job_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.ok("job.status", json!({"job_id": job_id}))["state"] != "running" {
            assert!(Instant::now() < deadline, "job {job_id} never started");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait(&mut self, job_id: &str, timeout_ms: u64) -> Value {
        self.checked(
            "job.wait",
            json!({"job_id": job_id, "timeout_ms": timeout_ms, "stream_progress": false}),
        )
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Minimal stored (uncompressed) single-entry ZIP, so the test needs no zip tool.
fn zip_store(name: &str, data: &[u8]) -> Vec<u8> {
    let crc = crc32(data).to_le_bytes();
    let size = (data.len() as u32).to_le_bytes();
    let name_len = (name.len() as u16).to_le_bytes();
    let mut out = Vec::new();
    out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
    out.extend_from_slice(&crc);
    out.extend_from_slice(&size);
    out.extend_from_slice(&size);
    out.extend_from_slice(&name_len);
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(data);
    let central_offset = (out.len() as u32).to_le_bytes();
    let mut central = Vec::new();
    central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
    central.extend_from_slice(&crc);
    central.extend_from_slice(&size);
    central.extend_from_slice(&size);
    central.extend_from_slice(&name_len);
    central.extend_from_slice(&[0; 12]);
    central.extend_from_slice(&0u32.to_le_bytes());
    central.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0]);
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_offset);
    out.extend_from_slice(&[0, 0]);
    out
}

fn addon_source(name: &str) -> String {
    format!(
        "bl_info = {{\"name\": \"{name}\", \"version\": (0, 1, 0), \"blender\": (4, 2, 0), \"category\": \"Development\"}}\n\ndef register():\n    pass\n\ndef unregister():\n    pass\n"
    )
}

fn jobs_scenario(client: &mut Client) {
    let empty = client.checked("job.list", json!({}));
    assert_eq!(empty["count"], 0, "{empty}");

    // A running blocker keeps later jobs queued.
    let blocker = client.selftest(200, 20);
    client.wait_until_running(&blocker);
    let running = client.checked("job.status", json!({"job_id": blocker}));
    assert_eq!(running["state"], "running", "{running}");

    let later = client.selftest(3, 5);
    let queued = client.checked("job.status", json!({"job_id": later}));
    assert_eq!(queued["state"], "queued", "{queued}");
    let poll = client.wait(&later, 0);
    assert_eq!(
        (&poll["state"], &poll["timed_out"]),
        (&json!("queued"), &json!(true))
    );
    let timed_out = client.wait(&blocker, 50);
    assert_eq!(
        (&timed_out["state"], &timed_out["timed_out"]),
        (&json!("running"), &json!(true))
    );
    let active = client.checked("job.list", json!({"state": ["queued", "running"]}));
    assert_eq!(active["count"], 2, "{active}");

    // Cancel a queued job, then the running one.
    let doomed = client.selftest(3, 5);
    let cancel_queued = client.checked("job.cancel", json!({"job_id": doomed}));
    assert_eq!(
        (&cancel_queued["cancelled"], &cancel_queued["state"]),
        (&json!(true), &json!("cancelled"))
    );
    let cancelled_queued = client.wait(&doomed, 10_000);
    assert_eq!(cancelled_queued["state"], "cancelled", "{cancelled_queued}");
    let cancel_running = client.checked("job.cancel", json!({"job_id": blocker}));
    assert_eq!(cancel_running["cancelled"], true, "{cancel_running}");
    let cancelled_running = client.wait(&blocker, 10_000);
    assert_eq!(
        (&cancelled_running["state"], &cancelled_running["timed_out"]),
        (&json!("cancelled"), &json!(false))
    );

    // Succeeded and failed, as daemon.selftest and as a scene command.
    let succeeded = client.wait(&later, 10_000);
    assert_eq!(succeeded["state"], "succeeded", "{succeeded}");
    let finished = client.checked("job.status", json!({"job_id": later}));
    assert_eq!(finished["state"], "succeeded", "{finished}");
    let created = client.submit("object.create", json!({"type": "cube", "name": "JobCube"}));
    let created = client.wait(&created, 10_000);
    assert_eq!(created["state"], "succeeded", "{created}");
    assert_eq!(created["kind"], "command", "{created}");
    let missing = client.submit("object.delete", json!({"name": "NoSuchObject"}));
    let failed = client.wait(&missing, 10_000);
    assert_eq!(failed["state"], "failed", "{failed}");
    assert!(failed["error"]["code"].is_string(), "{failed}");
    let failed_status = client.checked("job.status", json!({"job_id": missing}));
    assert_eq!(failed_status["state"], "failed", "{failed_status}");

    let cancel_terminal = client.checked("job.cancel", json!({"job_id": later}));
    assert_eq!(cancel_terminal["cancelled"], false, "{cancel_terminal}");
    let all = client.checked("job.list", json!({"limit": 100}));
    assert_eq!(all["count"], 5, "{all}");
    client.checked(
        "job.list",
        json!({"state": "failed", "cmd": "object.delete"}),
    );
}

fn addon_scenario(client: &mut Client, root: &Path) {
    let py = root.join("ba_schema_py_addon.py");
    fs::write(&py, addon_source("BA Schema Py")).unwrap();
    let off = client.checked(
        "addon.install",
        json!({"path": py.to_str().unwrap(), "enable": false}),
    );
    assert_eq!(off["module"], "ba_schema_py_addon", "{off}");
    assert_eq!(off["name"], "BA Schema Py", "{off}");
    assert_eq!(off["version"], "0.1.0", "{off}");
    assert_eq!(
        (&off["installed"], &off["enabled"]),
        (&json!(true), &json!(false))
    );

    let zip = root.join("ba_schema_zip_addon.zip");
    let source = addon_source("BA Schema Zip");
    fs::write(
        &zip,
        zip_store("ba_schema_zip_addon/__init__.py", source.as_bytes()),
    )
    .unwrap();
    let on = client.checked("addon.install", json!({"path": zip.to_str().unwrap()}));
    assert_eq!(on["module"], "ba_schema_zip_addon", "{on}");
    assert_eq!(
        (&on["installed"], &on["enabled"]),
        (&json!(true), &json!(true))
    );
    assert!(
        on["path"].as_str().unwrap().ends_with("__init__.py"),
        "{on}"
    );

    // Reinstalling over the module names it from the archive.
    let again = client.checked(
        "addon.install",
        json!({"path": zip.to_str().unwrap(), "overwrite": true}),
    );
    assert_eq!(again["module"], "ba_schema_zip_addon", "{again}");
    assert_eq!(again["enabled"], true, "{again}");
}

fn client_scenario(socket: &Path, root: &Path) {
    let mut client = Client::connect_retry(socket);
    client.ok("session.ping", json!({}));
    jobs_scenario(&mut client);
    addon_scenario(&mut client, root);

    let bye = client.checked("session.shutdown", json!({}));
    assert_eq!(bye["bye"], true, "{bye}");
    assert_eq!(bye["session_id"], SESSION, "{bye}");
    assert_eq!(bye["pid"], std::process::id(), "{bye}");
    // The ba CLI and the MCP server add whether the daemon exited.
    let mut waited = bye.clone();
    waited["exited"] = json!(true);
    client.validate("session.shutdown", &json!({}), &waited);
}

#[test]
fn daemon_only_results_match_their_result_schema() {
    let root = temp_root();
    let socket = root.join("ba.sock");
    // addon.install must never write into the user's real Blender dirs.
    for (var, dir) in [
        ("BLENDER_USER_CONFIG", "config"),
        ("BLENDER_USER_SCRIPTS", "scripts"),
        ("BLENDER_USER_EXTENSIONS", "extensions"),
        ("BLENDER_USER_DATAFILES", "datafiles"),
    ] {
        let path = root.join("blender").join(dir);
        fs::create_dir_all(&path).unwrap();
        unsafe { std::env::set_var(var, &path) };
    }

    let client_socket = socket.clone();
    let client_root = root.clone();
    let clients = thread::spawn(move || client_scenario(&client_socket, &client_root));

    // Blender init (init_gpu = false) happens on this thread, exactly once.
    let served = ba_daemon::serve_session_with(ServerOptions {
        socket_path: socket.clone(),
        session_id: SESSION.to_string(),
        token: Some(TOKEN.to_string()),
        gpu: false,
        idle_shutdown: Some(Duration::from_secs(30)),
        pool_index: Some(1),
        owner_pid: None,
        config_path: Some(root.join("config.json")),
        prewarm_on_start: false,
        max_jobs_retained: 64,
        log_level: Some("error".to_string()),
    });

    let client_result = clients.join();
    assert!(
        served.is_ok(),
        "daemon returned an error: {:?}",
        served.err()
    );
    client_result.expect("client scenario failed");
    assert!(
        root.join("blender/scripts/addons/ba_schema_zip_addon")
            .is_dir(),
        "the add-on went into the redirected user scripts dir"
    );
    let _ = fs::remove_dir_all(&root);
}
