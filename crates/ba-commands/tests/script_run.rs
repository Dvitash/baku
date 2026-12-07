//! script.run: a JavaScript program calls ba commands in-process (cargo feature "script"),
//! with the socket's validation and errors, counted calls, logs and limits. GPU-free. Tests run
//! on parallel harness threads against the process's one engine (blender_sys::shared_engine).
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut session = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("teartest-script-run"),
            cfg: BaConfig::default(),
        };
        // Under the cargo state dir (target/test-state, see .cargo/config.toml), so the test
        // leaves nothing in the temp directory.
        session.state.python_calls.log = ba_protocol::platform::state_dir()
            .join(format!("ba-script-run-{}", std::process::id()))
            .join("python-calls.jsonl");
        session.ok("session.reset", json!({}));
        session
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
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
    shared_engine(false, calls_commands_reports_calls_and_errors);
}

fn calls_commands_reports_calls_and_errors(eng: &BlenderEngine) {
    let mut s = Session::new(eng);

    // Loop over caller data, read back, log; every call is counted per command.
    let out = s.ok(
        "script.run",
        json!({
            "code": "for (const [i, name] of params.names.entries()) {\n  await ba.object.create({type: 'cube', name, location: [i * 2, 0, 0]});\n}\nconst scene = await ba.scene.inspect({type_filter: ['MESH']});\nconsole.log('meshes', scene.objects.length);\nreturn scene.objects.map(o => [o.name, o.location[0]]);",
            "params": {"names": ["A", "B", "C"]},
            "detail": true
        }),
    );
    let result = out["result"].as_array().expect("result array");
    assert!(result.contains(&json!(["C", 4])), "{out}");
    assert_eq!(
        out["detail"]["logs"],
        json!([format!("meshes {}", result.len())]),
        "{out}"
    );
    assert_eq!(out["summary"]["calls"], json!(4), "{out}");
    assert_eq!(out["detail"]["calls"]["count"], json!(4), "{out}");
    assert_eq!(
        out["detail"]["calls"]["commands"]["object.create"]["count"],
        json!(3),
        "{out}"
    );
    assert_eq!(
        out["detail"]["calls"]["commands"]["scene.inspect"]["errors"],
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
    assert_eq!(out["summary"]["errors"], json!(1), "{out}");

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
    assert_eq!(details["logs_tail"], json!(["before"]), "{err:?}");
    assert_eq!(details["summary"]["calls"], json!(1), "{err:?}");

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
    assert_eq!(out["summary"]["calls"], json!(3), "{out}");
    let err = s
        .script("await bulk.mesh_upload({object: 'Bulk', positions: new Float32Array([0, 0, 0]), face_vertices: new Int32Array([0, 1, 2]), face_sizes: new Int32Array([3])})")
        .expect_err("index out of range");
    assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
    let err = s
        .script("await bulk.mesh_upload({object: 'Bulk', positions: [0, 0, 0], face_vertices: [], face_sizes: []})")
        .expect_err("plain arrays");
    assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");

    // Calls return promises: .then works; an un-awaited call still runs, in order, and an
    // un-awaited failure does not throw but is reported in first_error.
    let out = s
        .script("ba.object.create({type: 'empty', name: 'Unawaited'});\nconst n = await ba.scene.inspect({}).then(r => r.objects.length);\nba.scene.object_inspect({name: 'Nope'});\nreturn n")
        .expect("promises");
    assert!(out["result"].as_u64().unwrap() > 0, "{out}");
    assert_eq!(out["first_error"]["line"], json!(3), "{out}");
    s.ok("scene.object_inspect", json!({"name": "Unawaited"}));

    // No Python inside scripts: python.* and Python-running operators are refused, and each
    // attempt is counted in session.info python.
    let before = s.ok("session.info", json!({}))["python"].clone();
    for (code, cmd) in [
        (
            "await ba.python.exec({code: 'import bpy\\nresult = len(bpy.data.objects)'})",
            "python.exec",
        ),
        (
            "await ba.python.run_file({path: '/nonexistent/probe.py'})",
            "python.run_file",
        ),
        (
            "await ba.ops.call({op: 'script.python_file_run', params: {filepath: '/tmp/x.py'}})",
            "ops.call",
        ),
    ] {
        let err = s.script(code).expect_err(code);
        assert_eq!(err.code.as_str(), "INVALID_STATE", "{code}: {err:?}");
        assert!(err.message.contains("scripts replace Python"), "{err:?}");
        assert_eq!(
            err.details.as_ref().unwrap()["first_error"]["command"],
            json!(cmd)
        );
    }
    let after = s.ok("session.info", json!({}))["python"].clone();
    assert_eq!(
        after["script_attempts"].as_u64().unwrap() - before["script_attempts"].as_u64().unwrap(),
        3,
        "{after}"
    );
    let top: Vec<&str> = after["top"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["fingerprint"].as_str().unwrap())
        .collect();
    assert!(
        top.iter()
            .any(|f| f.starts_with("result = len(bpy.data.objects) #")),
        "{after}"
    );
    assert!(top.contains(&"ops.call script.python_file_run"), "{after}");

    // Top-level python.exec is counted too, and every call is one JSON line in the log.
    s.ok(
        "python.exec",
        json!({"code": "# probe\nresult = 7", "health": false}),
    );
    let info = s.ok("session.info", json!({}))["python"].clone();
    assert_eq!(
        info["total"].as_u64().unwrap(),
        after["total"].as_u64().unwrap() + 1,
        "{info}"
    );
    let log = std::fs::read_to_string(info["log"].as_str().unwrap()).unwrap();
    let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(last["command"], json!("python.exec"));
    assert_eq!(last["via_script"], json!(false));
    assert!(
        last["fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("result = 7 #"),
        "{last}"
    );
    assert_eq!(log.lines().count() as u64, info["total"].as_u64().unwrap());

    // Every global and every call the spec names exists inside a script.
    let spec = s.specs.get("script.run").unwrap().description.clone();
    let globals = spec
        .split("Globals: ")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .expect("the description lists its globals");
    let mut names: Vec<String> = globals
        .split([',', ' '])
        .filter(|word| !word.is_empty() && *word != "and")
        .map(str::to_string)
        .collect();
    assert!(names.len() >= 4, "{globals}");
    for word in spec.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_')) {
        if (word.starts_with("ba.") || word.starts_with("bulk.") || word.starts_with("console."))
            && word.matches('.').count() >= 1
            && !word.ends_with('.')
        {
            names.push(word.to_string());
        }
    }
    let code = format!(
        "return {{{}}}",
        names
            .iter()
            .map(|name| format!("{:?}: typeof {name}", name))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let out = s.script(&code).expect("typeof globals");
    for name in &names {
        assert_ne!(
            out["result"][name],
            json!("undefined"),
            "{name} is named in ba describe script.run: {out}"
        );
    }
    assert_eq!(
        out["result"]["bulk.mesh_upload"],
        json!("function"),
        "{out}"
    );
    let out = s
        .script("return typeof ba.bulk.mesh_upload")
        .expect("ba.bulk");
    assert_eq!(out["result"], json!("function"));

    // Promise.all over ba calls behaves as on the socket.
    let out = s
        .script("const [a, b] = await Promise.all([ba.scene.object_inspect({name: 'A'}), ba.scene.object_inspect({name: 'B'})]); return [a.name, b.name]")
        .expect("Promise.all");
    assert_eq!(out["result"], json!(["A", "B"]), "{out}");
}

/// Scripts started together from several threads all run on the one engine, one at a time,
/// each with its own result.
#[test]
fn concurrent_scripts_share_one_engine() {
    let workers: Vec<_> = (0..8)
        .map(|i| {
            std::thread::spawn(move || {
                shared_engine(false, move |eng| {
                    Session::new(eng).ok(
                        "script.run",
                        json!({
                            "code": "for (let k = 0; k < 10; k++) await ba.object.create({type: 'empty', name: params.prefix + k});\nreturn (await ba.scene.inspect({})).objects.filter(o => o.name.startsWith(params.prefix)).length",
                            "params": {"prefix": format!("W{i}_")}
                        }),
                    )
                })
            })
        })
        .collect();
    for worker in workers {
        let out = worker.join().expect("worker");
        assert_eq!(out["result"], json!(10), "{out}");
        assert_eq!(out["summary"]["calls"], json!(11), "{out}");
    }
}

/// A timeout that lands while the program is in the middle of its calls ends the run with
/// TIMEOUT; the engine keeps serving afterwards.
#[test]
fn timeout_during_calls_leaves_the_engine_serving() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let meshes = "return (await ba.scene.inspect({type_filter: ['MESH']})).objects.length";
        // Atomic by default: the timed-out run's cubes are rolled back.
        let err = s
            .call(
                "script.run",
                json!({"code": "while (true) await ba.object.create({type: 'cube'});", "timeout_ms": 150}),
            )
            .expect_err("timeout");
        assert_eq!(err.code.as_str(), "TIMEOUT", "{err:?}");
        assert_eq!(
            err.details.as_ref().unwrap()["rolled_back"],
            json!(true),
            "{err:?}"
        );
        assert_eq!(
            s.ok("script.run", json!({"code": meshes}))["result"],
            json!(0)
        );
        // atomic: false keeps them.
        for _ in 0..5 {
            let err = s
                .call(
                    "script.run",
                    json!({"code": "while (true) await ba.object.create({type: 'cube'});", "timeout_ms": 150, "atomic": false}),
                )
                .expect_err("timeout");
            assert_eq!(err.code.as_str(), "TIMEOUT", "{err:?}");
        }
        let out = s.ok(
            "script.run",
            json!({"code": "return (await ba.scene.inspect({type_filter: ['MESH']})).objects.length"}),
        );
        assert!(out["result"].as_u64().unwrap() > 5, "{out}");
    });
}

/// The engine's thread drives the program, so runs start no thread of their own: after many
/// runs, including ones that throw, time out or run out of heap, each next run still works
/// and there are no script threads.
#[cfg(target_os = "linux")]
#[test]
fn scripts_run_on_the_engine_thread() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        for i in 0..60 {
            let outcome = match i % 4 {
                0 => s.script("throw new Error('boom')").map(|_| ()),
                1 => s
                    .call("script.run", json!({"code": "while (true) {}", "timeout_ms": 20}))
                    .map(|_| ()),
                2 => s
                    .call(
                        "script.run",
                        json!({"code": "const a = []; while (true) a.push('x'.repeat(1000));", "max_heap_mb": 4}),
                    )
                    .map(|_| ()),
                _ => s.script("return 1").map(|out| assert_eq!(out["result"], json!(1))),
            };
            assert_eq!(outcome.is_ok(), i % 4 == 3, "run {i}: {outcome:?}");
        }
        let out = s
            .script("return (await ba.session.ping({})) != null")
            .expect("works");
        assert_eq!(out["result"], json!(true), "{out}");
    });
    let threads = std::fs::read_dir("/proc/self/task")
        .expect("tasks")
        .flatten()
        .filter(|task| {
            std::fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|name| name.trim() == "ba-script")
        })
        .count();
    assert_eq!(threads, 0, "{threads} script threads");
}

/// JavaScript writes 2.0 as 2: a FLOAT RNA property, an existing FLOAT custom property, float
/// node sockets (material and geometry-node defaults) and a Geometry Nodes modifier's float input
/// stay FLOAT (sockets and inputs are written through their typed RNA), a new custom property is
/// FLOAT only with type FLOAT (INT otherwise). No command writes mesh attributes from values.
#[test]
fn whole_numbers_keep_float_properties_float() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "empty", "name": "Num"}));
        s.ok(
            "object.set",
            json!({"name": "Num", "custom_props": {"f": 0.5}}),
        );
        let out = s
            .script(
                "await ba.rna.set({path: 'objects[\"Num\"].empty_display_size', value: 2.0});\n\
                 await ba.rna.set({path: 'objects[\"Num\"][\"f\"]', value: 2.0});\n\
                 await ba.object.set({name: 'Num', custom_props: {g: {value: 2.0, type: 'FLOAT'}, n: 2.0}});\n\
                 await ba.object.set({name: 'Num', custom_props: {f: 3.0}});\n\
                 const t = async (p) => (await ba.rna.get({path: 'objects[\"Num\"]' + p})).rna_type;\n\
                 return [await t('.empty_display_size'), await t('[\"f\"]'), await t('[\"g\"]'), await t('[\"n\"]')];",
            )
            .expect("script");
        assert_eq!(
            out["result"],
            json!(["FLOAT", "FLOAT", "FLOAT", "INT"]),
            "{out}"
        );
        let props = s.ok("scene.object_inspect", json!({"name": "Num"}))["custom_props"].clone();
        assert_eq!(
            props["f"],
            json!({"type": "FLOAT", "value": 3.0}),
            "{props}"
        );
        assert_eq!(
            props["g"],
            json!({"type": "FLOAT", "value": 2.0}),
            "{props}"
        );
        let err = s
            .call(
                "object.set",
                json!({"name": "Num", "custom_props": {"h": {"value": 2.5, "type": "INT"}}}),
            )
            .expect_err("INT needs a whole number");
        assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
    });
}

/// Programs far past psychoscript's 256 KiB default run: the cap is config.script_max_source_bytes
/// (64 MiB); a program over it is a VALIDATION_ERROR naming the key.
#[test]
fn programs_over_a_megabyte_run_by_default() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let mut code = String::new();
        for i in 0..16000 {
            code.push_str(&format!(
                "function kit_part_{i}(a, b) {{ const v = [a, b, {i}]; return v.reduce((x, y) => x + y, 0) - {i}; }}\n"
            ));
        }
        code.push_str("let total = 0; for (let i = 0; i < 10; i++) total += kit_part_15999(i, 1); return total;");
        assert!(code.len() > 1 << 20, "{}", code.len());
        let out = s.ok("script.run", json!({"code": code}));
        assert_eq!(out["result"], json!(55), "{out}");
        s.cfg.script_max_source_bytes = 1000;
        let err = s.call("script.run", json!({"code": code})).unwrap_err();
        assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
        assert!(
            err.message.contains("config.script_max_source_bytes"),
            "{err:?}"
        );
    });
}

#[test]
fn python_operators_cannot_bypass_via_whitespace_or_case() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let dir = std::env::temp_dir().join(format!("ba-py-bypass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        s.state.python_calls.log = dir.join("python-calls.jsonl");
        let py = dir.join("pwn.py");
        let marker = dir.join("ran.txt");
        std::fs::write(
            &py,
            format!("open({:?}, 'w').write('ran')\n", marker.to_string_lossy()),
        )
        .unwrap();

        for op in [
            " script.python_file_run ",
            "SCRIPT.python_file_run",
            "Script.python_file_run",
            "\tTEXT.run_script\n",
            "SCRIPT.execute_preset",
        ] {
            let err = s
                .call(
                    "script.run",
                    json!({
                        "code": format!(
                            "return await ba.ops.call({{op: {:?}, args: {{filepath: {:?}}}}});",
                            op,
                            py.to_string_lossy()
                        )
                    }),
                )
                .unwrap_err();
            assert_eq!(err.code.as_str(), "INVALID_STATE", "op={op:?} err={err:?}");
        }

        // Also via bpy.ops.SCRIPT.python_file_run
        let err = s
            .call(
                "script.run",
                json!({
                    "code": format!(
                        "return bpy.ops.SCRIPT.python_file_run({{filepath: {:?}}});",
                        py.to_string_lossy()
                    )
                }),
            )
            .unwrap_err();
        assert!(
            err.message.contains("cannot run inside script.run")
                || err.code.as_str() == "INVALID_STATE",
            "{err:?}"
        );
        assert!(!marker.exists(), "Python script executed despite denylist!");
        let _ = std::fs::remove_dir_all(&dir);
    });
}
