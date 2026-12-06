//! script.run: a JavaScript program calls ba commands in-process (cargo feature "script"),
//! with the socket's validation and errors, counted calls, logs and limits. GPU-free.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

struct Session {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl Session {
    fn new() -> Self {
        let mut session = Self {
            eng: BlenderEngine::init_default(false).expect("ba_init failed"),
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("teartest-script-run"),
            cfg: BaConfig::default(),
        };
        session.ok("session.reset", json!({}));
        session
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            &self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn script(&mut self, code: &str) -> Result<Value, CommandError> {
        self.call("script.run", json!({"code": code}))
    }
}

#[test]
fn script_run_calls_commands_reports_calls_and_errors() {
    let mut s = Session::new();

    // Loop over caller data, read back, log; every call is counted per command.
    let out = s.ok(
        "script.run",
        json!({
            "code": "for (const [i, name] of params.names.entries()) {\n  await ba.object.create({type: 'cube', name, location: [i * 2, 0, 0]});\n}\nconst scene = await ba.scene.inspect({type_filter: ['MESH']});\nconsole.log('meshes', scene.objects.length);\nreturn scene.objects.map(o => [o.name, o.location[0]]);",
            "params": {"names": ["A", "B", "C"]}
        }),
    );
    let result = out["result"].as_array().expect("result array");
    assert!(result.contains(&json!(["C", 4])), "{out}");
    assert_eq!(
        out["logs"],
        json!([format!("meshes {}", result.len())]),
        "{out}"
    );
    assert_eq!(out["calls"]["count"], json!(4), "{out}");
    assert_eq!(
        out["calls"]["commands"]["object.create"]["count"],
        json!(3),
        "{out}"
    );
    assert_eq!(
        out["calls"]["commands"]["scene.inspect"]["errors"],
        json!(0),
        "{out}"
    );
    assert_eq!(out["truncated"], json!(false));
    assert!(out.get("first_error").is_none(), "{out}");
    assert!(
        s.state.dirty,
        "mutating calls inside the script mark the session dirty"
    );

    // A failing command throws a catchable Error with the wire error's fields;
    // first_error records it with its line even though the program caught it.
    let out = s
        .script("const x = 1;\ntry {\n  await ba.scene.object_inspect({name: 'Missing'});\n} catch (e) {\n  return [e.code, e.command, typeof e.fix_hint, e.message.startsWith('scene.object_inspect: ')];\n}")
        .expect("caught error");
    assert_eq!(
        out["result"],
        json!(["NOT_FOUND", "scene.object_inspect", "string", true]),
        "{out}"
    );
    assert_eq!(out["first_error"]["code"], json!("NOT_FOUND"), "{out}");
    assert_eq!(out["first_error"]["line"], json!(3), "{out}");
    assert_eq!(
        out["calls"]["commands"]["scene.object_inspect"]["errors"],
        json!(1)
    );

    // Validation errors are the socket's: unknown parameter, wrong type.
    let out = s
        .script(
            "try { await ba.object.create({type: 'cube', bogus: 1}) } catch (e) { return e.code }",
        )
        .expect("validation");
    assert_eq!(out["result"], json!("VALIDATION_ERROR"), "{out}");

    // Uncaught: the command's own code and hint, located, with logs and calls in details.
    let err = s
        .script("console.log('before');\nawait ba.scene.object_inspect({name: 'Missing'});")
        .expect_err("uncaught");
    assert_eq!(err.code.as_str(), "NOT_FOUND", "{err:?}");
    assert!(err.fix_hint.is_some(), "{err:?}");
    let details = err.details.clone().expect("details");
    assert_eq!(details["line"], json!(2), "{err:?}");
    assert_eq!(details["logs"], json!(["before"]), "{err:?}");
    assert_eq!(details["calls"]["count"], json!(1), "{err:?}");

    // The program's own errors: SCRIPT_ERROR; syntax the VM refuses: VALIDATION_ERROR.
    let err = s
        .script("const o = null;\nreturn o.x;")
        .expect_err("type error");
    assert_eq!(err.code.as_str(), "SCRIPT_ERROR", "{err:?}");
    assert_eq!(err.details.as_ref().unwrap()["line"], json!(2), "{err:?}");
    let err = s.script("return (").expect_err("syntax");
    assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
    let err = s.script("class A { #p = 1 }").expect_err("private field");
    assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");

    // Only commands: no unknown names, no recursion, no job control, no host access.
    let err = s
        .script("return await ba.object.nope({})")
        .expect_err("unknown");
    assert_eq!(err.code.as_str(), "SCRIPT_ERROR", "{err:?}");
    assert!(err.message.contains("ba.object.nope"), "{err:?}");
    for code in [
        "return await ba.script.run({code: '1'})",
        "return await ba.job.list({})",
    ] {
        let err = s.script(code).expect_err(code);
        assert_eq!(err.code.as_str(), "SCRIPT_ERROR", "{code}: {err:?}");
    }
    let out = s
        .script("return [typeof ba.object.nope, typeof ba.script, typeof ba.job, typeof ba.object.create]")
        .expect("typeof ba");
    assert_eq!(
        out["result"],
        json!(["undefined", "undefined", "undefined", "function"]),
        "{out}"
    );
    let out = s
        .script("return [typeof fetch, typeof setTimeout, typeof process, Object.keys(ba).includes('object')]")
        .expect("typeof");
    assert_eq!(
        out["result"],
        json!(["undefined", "undefined", "undefined", true]),
        "{out}"
    );
    let err = s
        .script("const fs = require('fs'); return fs.readFileSync('/etc/passwd')")
        .expect_err("fs");
    assert_eq!(err.code.as_str(), "SCRIPT_ERROR", "{err:?}");

    // Limits: time and memory.
    let err = s
        .call(
            "script.run",
            json!({"code": "while (true) {}", "timeout_ms": 200}),
        )
        .expect_err("timeout");
    assert_eq!(err.code.as_str(), "TIMEOUT", "{err:?}");
    let err = s
        .call("script.run", json!({"code": "const a = []; while (true) a.push('x'.repeat(1000) + a.length);", "max_heap_mb": 8}))
        .expect_err("heap");
    assert_eq!(err.code.as_str(), "SCRIPT_ERROR", "{err:?}");
    assert_eq!(
        err.details.as_ref().unwrap()["kind"],
        json!("MemoryLimitExceeded"),
        "{err:?}"
    );
    let out = s
        .call("script.run", json!({"code": "for (let i = 0; i < 1000; i++) console.log('line ' + i); return 1", "max_output_bytes": 200}))
        .expect("output cap");
    assert_eq!(out["truncated"], json!(true), "{out}");

    // bulk.mesh_upload takes typed arrays straight into ba_mesh_upload.
    let out = s
        .script("await ba.object.create({type: 'plane', name: 'Bulk'});\nconst positions = new Float32Array([0, 0, 0, 1, 0, 0, 1, 1, 0, 0, 1, 0, 2, 0, 0]);\nconst r = await bulk.mesh_upload({object: 'Bulk', positions, face_vertices: new Int32Array([0, 1, 2, 3, 1, 4, 2]), face_sizes: new Int32Array([4, 3])});\nconst o = await ba.scene.object_inspect({name: 'Bulk'});\nreturn [r, o.mesh?.vertices ?? o.mesh_stats?.vertices ?? null]")
        .expect("bulk upload");
    assert_eq!(
        out["result"][0],
        json!({"object": "Bulk", "vertices": 5, "polygons": 2}),
        "{out}"
    );
    assert_eq!(
        out["calls"]["commands"]["bulk.mesh_upload"]["count"],
        json!(1),
        "{out}"
    );
    let err = s
        .script("await bulk.mesh_upload({object: 'Bulk', positions: new Float32Array([0, 0, 0]), face_vertices: new Int32Array([0, 1, 2]), face_sizes: new Int32Array([3])})")
        .expect_err("index out of range");
    assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
    let err = s
        .script("await bulk.mesh_upload({object: 'Bulk', positions: [0, 0, 0], face_vertices: [], face_sizes: []})")
        .expect_err("plain arrays");
    assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");

    // Promise.all over ba calls and deprecated parameter names behave as on the socket.
    let out = s
        .script("const [a, b] = await Promise.all([ba.scene.object_inspect({name: 'A'}), ba.scene.object_inspect({name: 'B'})]); return [a.name, b.name]")
        .expect("Promise.all");
    assert_eq!(out["result"], json!(["A", "B"]), "{out}");
}
