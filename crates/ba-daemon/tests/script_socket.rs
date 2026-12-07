//! script.run over the daemon socket (cargo feature "script"): one request runs many
//! commands in-process; a background script.run is a job; an uncaught command error keeps
//! its code; concurrent clients, plain requests and mid-call cancels share one session.
//! GPU-free: the daemon runs on this test's main thread with init_gpu = false.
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
    assert_eq!(out["summary"]["calls"], json!(21), "{out}");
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
        ok(&mut stream, "job.cancel", json!({"job_id": job["job_id"]}));
        let done = ok(
            &mut stream,
            "job.wait",
            json!({"job_id": job["job_id"], "timeout_ms": 10000}),
        );
        assert_eq!(done["state"], json!("cancelled"), "{code}: {done}");
    }
    // The session still serves requests afterwards.
    ok(&mut stream, "scene.object_inspect", json!({"name": "E2"}));
    concurrent_clients(socket);
    ok(&mut stream, "scene.object_inspect", json!({"name": "E2"}));
    overridden_writes_fail_the_run(socket);
    images_come_back_in_the_run(socket);
    a_runs_edits_survive_save_and_reopen(socket);
    a_frame_read_is_evaluated_on_the_first_call(socket);
    a_program_file_runs_through_path(socket, socket.parent().expect("socket dir"));
    ok(&mut stream, "session.shutdown", json!({}));
}

/// A background script whose every call is a large `bulk.mesh_upload`, so a cancel mostly
/// lands while one of its calls is running on the actor.
const SLOW_CALLS: &str = "await ba.object.create({type: 'plane', name: params.name});
const n = 300, positions = new Float32Array((n + 1) * (n + 1) * 3);
for (let y = 0; y <= n; y++) for (let x = 0; x <= n; x++) positions.set([x, y, 0], (y * (n + 1) + x) * 3);
const face_vertices = new Int32Array(n * n * 4), face_sizes = new Int32Array(n * n).fill(4);
for (let y = 0; y < n; y++) for (let x = 0; x < n; x++) {
  const v = y * (n + 1) + x;
  face_vertices.set([v, v + 1, v + n + 2, v + n + 1], (y * n + x) * 4);
}
while (true) await bulk.mesh_upload({object: params.name, positions, face_vertices, face_sizes});";

/// Several connections at once: foreground scripts from four clients, plain requests from
/// another while they run, and background scripts cancelled mid-call from a third. Every
/// script keeps its own result and the session keeps serving.
fn concurrent_clients(socket: &Path) {
    let mut workers: Vec<thread::JoinHandle<()>> = (0..4)
        .map(|client| {
            let socket = socket.to_path_buf();
            thread::spawn(move || {
                let mut stream = connect(&socket);
                for round in 0..3 {
                    let out = ok(
                        &mut stream,
                        "script.run",
                        json!({
                            "code": "for (let k = 0; k < 10; k++) await ba.object.create({type: 'empty', name: params.prefix + k});\nreturn (await ba.scene.inspect({})).objects.filter(o => o.name.startsWith(params.prefix)).length",
                            "params": {"prefix": format!("C{client}_{round}_")}
                        }),
                    );
                    assert_eq!(out["result"], json!(10), "{out}");
                    assert_eq!(out["summary"]["calls"], json!(11), "{out}");
                }
            })
        })
        .collect();
    let plain_socket = socket.to_path_buf();
    workers.push(thread::spawn(move || {
        let mut stream = connect(&plain_socket);
        for k in 0..20 {
            let name = format!("P{k}");
            ok(
                &mut stream,
                "object.create",
                json!({"type": "empty", "name": name}),
            );
            let found = ok(&mut stream, "scene.object_inspect", json!({"name": name}));
            assert_eq!(found["name"], json!(name));
        }
    }));
    let cancel_socket = socket.to_path_buf();
    workers.push(thread::spawn(move || {
        let mut stream = connect(&cancel_socket);
        // Building the arrays takes about half a second in a debug build; cancel after that.
        for (round, delay_ms) in [600u64, 800, 1000].into_iter().enumerate() {
            let job = ok(
                &mut stream,
                "script.run",
                json!({"code": SLOW_CALLS, "params": {"name": format!("Grid{round}")}, "background": true}),
            );
            thread::sleep(Duration::from_millis(delay_ms));
            ok(&mut stream, "job.cancel", json!({"job_id": job["job_id"]}));
            let done = ok(
                &mut stream,
                "job.wait",
                json!({"job_id": job["job_id"], "timeout_ms": 15000}),
            );
            assert_eq!(done["state"], json!("cancelled"), "{done}");
        }
    }));
    let panics: Vec<_> = workers
        .into_iter()
        .filter_map(|worker| worker.join().err())
        .collect();
    if let Some(panic) = panics.into_iter().next() {
        std::panic::resume_unwind(panic);
    }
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

/// A run that leaves a value animation overrides must fail and roll back: an agent reads a
/// successful result as the state the scene is in. Keying the channel in the same run, and a
/// run that ends on another frame, must still succeed.
fn overridden_writes_fail_the_run(socket: &Path) {
    let mut stream = connect(socket);
    ok(&mut stream, "session.reset", json!({}));
    ok(
        &mut stream,
        "script.run",
        json!({"code": "await ba.object.create({type: 'cube', name: 'Keyed'});\nawait ba.anim.keyframe({object: 'Keyed', data_path: 'location', index: 2, keys: [[1, 0], [24, 5]]});"}),
    );

    // Writing the keyed channel: the datablock holds it now, the next evaluation does not.
    let failed = call(
        &mut stream,
        "script.run",
        json!({"code": "D.objects['Keyed'].location = [9, 9, 9];"}),
    );
    let error = failed
        .error
        .expect("a write animation overrides fails the run");
    assert_eq!(error.code, ErrorCode::InvalidState, "{error:?}");
    let details = error.details.as_ref().expect("details");
    assert_eq!(details["rolled_back"], json!(true), "{details}");
    let overridden = details["overridden"].as_array().expect("overridden list");
    assert_eq!(overridden.len(), 1, "{details}");
    assert_eq!(overridden[0]["object"], json!("Keyed"));
    assert_eq!(overridden[0]["field"], json!("location"));
    assert_eq!(overridden[0]["overridden_by"], json!("fcurve"));
    // Rolled back: the write is gone, not kept half-applied.
    let after = ok(
        &mut stream,
        "scene.object_inspect",
        json!({"name": "Keyed"}),
    );
    assert_eq!(
        after["transform"]["location"],
        json!([0.0, 0.0, 0.0]),
        "{after}"
    );

    // Write, then key the channel: the value is the one the run asked for.
    ok(
        &mut stream,
        "script.run",
        json!({"code": "const ob = D.objects['Keyed'];\nob.location = [0, 0, 7];\nob.keyframe_insert('location', 2, 1);"}),
    );

    // A run that ends on another frame: animation wrote those values, not the run.
    ok(
        &mut stream,
        "script.run",
        json!({"code": "C.scene.frame_set(24); return C.scene.frame_current;"}),
    );

    // An object the run created, keyed in the same run, is not an override either.
    ok(
        &mut stream,
        "script.run",
        json!({"code": "await ba.object.create({type: 'cube', name: 'Fresh', location: [1, 2, 3]});\nawait ba.anim.keyframe({object: 'Fresh', data_path: 'location', index: 0, keys: [[1, 1], [24, 4]]});"}),
    );
}

/// images: true returns the run's rendered images as PNG data, so the program that rendered
/// them can look at them in the same call. Cycles on the CPU: this daemon has no GPU.
fn images_come_back_in_the_run(socket: &Path) {
    let mut stream = connect(socket);
    ok(
        &mut stream,
        "session.reset",
        json!({"width": 64, "height": 36}),
    );
    ok(
        &mut stream,
        "object.create",
        json!({"type": "camera", "name": "ImgCam", "location": [0, -4, 0]}),
    );
    ok(&mut stream, "camera.configure", json!({"name": "ImgCam"}));
    ok(
        &mut stream,
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 1}),
    );
    let code = "const f = await ba.render.frame({});\nconst s = await ba.render.contact_sheet({frames: [1], tile_width: 64});\nreturn [f.path, s.path];";

    // Without asking, only the paths come back.
    let paths = ok(&mut stream, "script.run", json!({"code": code}));
    assert!(paths.get("images").is_none(), "{paths}");
    assert_eq!(paths["files"].as_array().map(Vec::len), Some(2), "{paths}");

    let out = ok(
        &mut stream,
        "script.run",
        json!({"code": code, "images": true}),
    );
    let images = out["images"].as_array().expect("images").clone();
    assert_eq!(images.len(), 2, "{out}");
    for image in &images {
        assert_eq!(image["mime"], json!("image/png"), "{image}");
        assert!(image["width"].as_u64().unwrap_or(0) > 0, "{image}");
        assert!(image["height"].as_u64().unwrap_or(0) > 0, "{image}");
        let base64 = image["base64"].as_str().unwrap_or_default();
        assert!(base64.len() > 64, "{image}");
        // Real PNG bytes: the file's own magic, decoded from the base64.
        let bytes = base64_decode(base64);
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{image}");
        // The path is one of the run's files, so an agent can read the full-size file too.
        assert!(
            out["files"]
                .as_array()
                .unwrap()
                .contains(&image["path"].clone()),
            "{out}"
        );
    }
}

/// Minimal base64 decode for the PNG magic check (no dependency for one assertion).
fn base64_decode(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for byte in text.bytes().take_while(|b| *b != b'=') {
        let Some(value) = ALPHABET.iter().position(|a| *a == byte) else {
            continue;
        };
        acc = (acc << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

/// Many kinds of edit in one run survive a save and a reopen: the file is the state, so what
/// a run reported must still be there after a round trip.
fn a_runs_edits_survive_save_and_reopen(socket: &Path) {
    let mut stream = connect(socket);
    ok(&mut stream, "session.reset", json!({}));
    let code = "
await ba.step('build', async () => {
  await ba.object.create({type: 'cube', name: 'Hero', location: [1, 2, 3]});
  await ba.object.create({type: 'empty', name: 'Ctrl'});
  await ba.object.set({name: 'Hero', parent: 'Ctrl', keep_transform: true});
  await ba.rig.define_controls({object: 'Ctrl', controls: [{name: 'lift', default: 0.25, min: -1, max: 1, description: 'Lift'}]});
  await ba.constraint.add({object: 'Hero', type: 'COPY_LOCATION', target: 'Ctrl', name: 'CL', influence: 0.5});
  await ba.rig.drive({object: 'Hero', data_path: 'scale', index: 0, expression: 'max(0.1, v)', variables: [{name: 'v', target: 'Ctrl', data_path: '[\"lift\"]'}]});
});
await ba.step('keys', async () => {
  const ob = D.objects['Ctrl'];
  ob.animation_data_create();
  ob.animation_data.action = D.actions.new('CtrlAction');
  const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'location', {index: 2});
  const n = 400, co = new Float32Array(n * 2);
  for (let i = 0; i < n; i++) { co[i * 2] = i + 1; co[i * 2 + 1] = Math.sin(i / 20); }
  fc.keyframe_points.add(n);
  fc.keyframe_points.foreach_set('co', co);
  fc.update();
  ob['audit_note'] = 'audit';
  return fc.keyframe_points.length;
});
return 'built';";
    let built = ok(&mut stream, "script.run", json!({"code": code}));
    assert_eq!(built["result"], json!("built"), "{built}");

    let blend =
        std::env::temp_dir().join(format!("ba-script-roundtrip-{}.blend", std::process::id()));
    let saved = ok(
        &mut stream,
        "session.save",
        json!({"path": blend.to_string_lossy()}),
    );
    assert!(saved["bytes"].as_u64().unwrap_or(0) > 0, "{saved}");

    // Reopen the file and read every edit back.
    ok(
        &mut stream,
        "session.open",
        json!({"path": blend.to_string_lossy()}),
    );
    let hero = ok(&mut stream, "scene.object_inspect", json!({"name": "Hero"}));
    assert_eq!(hero["parent"], json!("Ctrl"), "{hero}");
    assert_eq!(hero["constraints"][0]["name"], json!("CL"), "{hero}");
    assert_eq!(hero["constraints"][0]["influence"], json!(0.5), "{hero}");
    assert_eq!(hero["drivers"][0]["data_path"], json!("scale"), "{hero}");
    let ctrl = ok(&mut stream, "scene.object_inspect", json!({"name": "Ctrl"}));
    let lift = &ctrl["custom_props"]["lift"];
    assert_eq!(lift["value"], json!(0.25), "{ctrl}");
    // The control's UI metadata round-trips with it.
    assert_eq!(lift["min"], json!(-1.0), "{ctrl}");
    assert_eq!(lift["max"], json!(1.0), "{ctrl}");
    assert_eq!(lift["description"], json!("Lift"), "{ctrl}");
    assert_eq!(
        ctrl["custom_props"]["audit_note"]["value"],
        json!("audit"),
        "{ctrl}"
    );
    assert_eq!(ctrl["fcurves"][0]["data_path"], json!("location"), "{ctrl}");
    assert_eq!(ctrl["fcurves"][0]["keyframe_count"], json!(400), "{ctrl}");
    let _ = fs::remove_file(&blend);
}

/// A read of a frame reports that frame's evaluated values on the FIRST call, scene already
/// on the frame included: a write that animation overrides is still in the original datablock
/// until the frame is evaluated, and reporting it would be the frame's value for nobody.
fn a_frame_read_is_evaluated_on_the_first_call(socket: &Path) {
    let mut stream = connect(socket);
    ok(&mut stream, "session.reset", json!({}));
    // Key visibility and a transform, leaving the raw writes of the last edit behind.
    ok(
        &mut stream,
        "script.run",
        json!({"code": "
await ba.object.create({type: 'cube', name: 'V'});
const ob = D.objects['V'];
ob.hide_render = false; ob.keyframe_insert('hide_render', {frame: 1});
ob.hide_render = true;  ob.keyframe_insert('hide_render', {frame: 10});
ob.location = [0, 0, 0]; ob.keyframe_insert('location', 2, 1);
ob.location = [0, 0, 5]; ob.keyframe_insert('location', 2, 10);
return C.scene.frame_current;"}),
    );

    // The scene is on frame 1, which is the first frame read: it must still be evaluated.
    let first = ok(
        &mut stream,
        "scene.object_inspect",
        json!({"name": "V", "frame": 1}),
    );
    assert_eq!(first["hide_render"], json!(false), "{first}");
    assert_eq!(first["transform"]["location"][2], json!(0.0), "{first}");
    // Another frame, then the same one again: every call agrees with the keys.
    let ten = ok(
        &mut stream,
        "scene.object_inspect",
        json!({"name": "V", "frame": 10}),
    );
    assert_eq!(ten["hide_render"], json!(true), "{ten}");
    assert_eq!(ten["transform"]["location"][2], json!(5.0), "{ten}");
    let again = ok(
        &mut stream,
        "scene.object_inspect",
        json!({"name": "V", "frame": 1}),
    );
    assert_eq!(again["hide_render"], first["hide_render"], "{again}");
    assert_eq!(
        again["transform"]["location"][2], first["transform"]["location"][2],
        "{again}"
    );

    // A raw write in a later run does not leak into the next frame read either.
    ok(
        &mut stream,
        "script.run",
        json!({"code": "const ob = D.objects['V'];\nob.location = [0, 0, 77];\nob.keyframe_insert('location', 2, 20);", "atomic": false}),
    );
    let after = ok(
        &mut stream,
        "scene.object_inspect",
        json!({"name": "V", "frame": 1}),
    );
    assert_eq!(after["transform"]["location"][2], json!(0.0), "{after}");
}

/// A program file runs through script.run {path}: the daemon reads it, so an MCP or code-mode
/// caller needs no shell to ship a file, and the CLI maps onto the same parameter. Exactly
/// one of code or path, and a path outside the root is refused with the reason.
fn a_program_file_runs_through_path(socket: &Path, root: &Path) {
    let mut stream = connect(socket);
    let dir = root.join("progs");
    fs::create_dir_all(&dir).unwrap();
    let prog = dir.join("prog.js");
    fs::write(
        &prog,
        "import { two } from './lib/x.js';\nreturn {n: 40 + two, p: params.p};",
    )
    .unwrap();
    fs::create_dir_all(dir.join("lib")).unwrap();
    fs::write(dir.join("lib/x.js"), "export const two = 2;").unwrap();

    // path alone runs the file, with its relative imports resolving next to it.
    let out = ok(
        &mut stream,
        "script.run",
        json!({"path": prog.to_string_lossy(), "params": {"p": 7}}),
    );
    assert_eq!(out["result"], json!({"n": 42, "p": 7}), "{out}");

    // Code with the same source is the other way to pass the same program.
    let same = ok(
        &mut stream,
        "script.run",
        json!({"code": "return {n: 42, p: params.p};", "params": {"p": 7}}),
    );
    assert_eq!(same["result"], out["result"], "{same}");

    // Both: a validation error, not a precedence rule.
    let both = call(
        &mut stream,
        "script.run",
        json!({"path": prog.to_string_lossy(), "code": "return 1"}),
    );
    let error = both.error.expect("code and path together are refused");
    assert_eq!(error.code, ErrorCode::ValidationError, "{error:?}");
    assert!(error.message.contains("both given"), "{error:?}");

    // Neither: also an error, naming both ways.
    let none = call(&mut stream, "script.run", json!({}));
    let error = none.error.expect("no program is refused");
    assert_eq!(error.code, ErrorCode::ValidationError, "{error:?}");

    // With a root, the file resolves under it as fs.read does, relative or absolute, and a
    // path outside it is refused with the reason.
    let under = ok(
        &mut stream,
        "script.run",
        json!({"path": "progs/prog.js", "root": root.to_string_lossy(), "params": {"p": 1}}),
    );
    assert_eq!(under["result"]["n"], json!(42), "{under}");
    let outside = std::env::temp_dir().join(format!("ba-outside-{}.js", std::process::id()));
    fs::write(&outside, "return 1;").unwrap();
    let refused = call(
        &mut stream,
        "script.run",
        json!({"path": outside.to_string_lossy(), "root": root.to_string_lossy()}),
    );
    let error = refused.error.expect("a path outside the root is refused");
    assert_eq!(error.code, ErrorCode::ValidationError, "{error:?}");
    assert!(error.message.contains("outside"), "{error:?}");
    let _ = fs::remove_file(&outside);
}
