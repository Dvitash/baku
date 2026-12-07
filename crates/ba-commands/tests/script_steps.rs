//! script.run stage 4: ba.step checkpoints, rollback on failure, compact results, short
//! errors, and a session that stays live between runs.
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
            state: SessionState::new("teartest-script-steps"),
            cfg: BaConfig::default(),
        };
        // Under the cargo state dir (target/test-state, see .cargo/config.toml), so the test
        // leaves nothing in the temp directory.
        session.state.python_calls.log = ba_protocol::platform::state_dir()
            .join(format!("ba-script-steps-{}", std::process::id()))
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

    fn names(&mut self) -> Vec<String> {
        let out = self.ok(
            "script.run",
            json!({"code": "return (await ba.scene.inspect({})).objects.map(o => o.name).sort()"}),
        );
        serde_json::from_value(out["result"].clone()).unwrap()
    }

    fn x(&mut self, name: &str) -> f64 {
        let out = self.ok("scene.object_inspect", json!({"name": name}));
        out["transform"]["location"][0].as_f64().unwrap()
    }
}

/// Five steps, each adding an empty S<i>; step 4 takes params.x4 as its x and fails when
/// params.fail4.
const FIVE_STEPS: &str = "const out = [];
for (let i = 1; i <= 5; i++) {
  out.push(await ba.step('s' + i, async (inp) => {
    if (inp.fail) throw new Error('step ' + inp.i + ' failed');
    await ba.object.create({type: 'empty', name: 'S' + inp.i, location: [inp.x, 0, 0]});
    return inp.i * 10;
  }, {i, x: i === 4 ? params.x4 : 0, fail: i === 4 && !!params.fail4}));
}
return out;";

fn steps(s: &mut Session<'_>, x4: f64, fail4: bool) -> Result<Value, CommandError> {
    s.call(
        "script.run",
        json!({"code": FIVE_STEPS, "params": {"x4": x4, "fail4": fail4}}),
    )
}

fn run_skipped(out: &Value) -> (u64, u64) {
    (
        out["summary"]["steps_run"].as_u64().unwrap(),
        out["summary"]["steps_skipped"].as_u64().unwrap(),
    )
}

#[test]
fn steps_skip_resume_and_roll_back() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let all = vec!["S1", "S2", "S3", "S4", "S5"];

        let first = steps(&mut s, 1.0, false).unwrap();
        assert_eq!(first["result"], json!([10, 20, 30, 40, 50]), "{first}");
        assert_eq!(run_skipped(&first), (5, 0), "{first}");

        // Unchanged steps are skipped: their recorded values come back and the scene is the
        // last checkpoint's, even after the scene was cleared in between.
        s.ok("session.reset", json!({}));
        assert!(s.names().is_empty());
        let again = steps(&mut s, 1.0, false).unwrap();
        assert_eq!(run_skipped(&again), (0, 5), "{again}");
        assert_eq!(again["result"], first["result"], "{again}");
        assert_eq!(s.names(), all);
        assert_eq!(s.x("S4"), 1.0);

        // A change in step 4 re-runs step 4 onward from step 3's checkpoint.
        let changed = steps(&mut s, 2.0, false).unwrap();
        assert_eq!(run_skipped(&changed), (2, 3), "{changed}");
        assert_eq!(s.names(), all);
        assert_eq!(s.x("S4"), 2.0);

        // A failure in step 4 rolls the scene back to before the run.
        let err = steps(&mut s, 3.0, true).unwrap_err();
        assert_eq!(err.code.as_str(), "SCRIPT_ERROR", "{err:?}");
        let details = err.details.clone().unwrap();
        assert_eq!(details["rolled_back"], json!(true), "{err:?}");
        assert_eq!(details["summary"]["steps_skipped"], json!(3), "{err:?}");
        assert_eq!(s.names(), all);
        assert_eq!(
            s.x("S4"),
            2.0,
            "rolled back to the scene before the failed run"
        );

        // Fixed, the run resumes at step 4: steps 1-3 come from their checkpoints.
        let fixed = steps(&mut s, 3.0, false).unwrap();
        assert_eq!(run_skipped(&fixed), (2, 3), "{fixed}");
        assert_eq!(s.x("S4"), 3.0);
        assert_eq!(s.names(), all);

        // Editing the step's source re-runs it and every step after it; the first step starts
        // from the scene as it is.
        s.ok("session.reset", json!({}));
        let edited = s
            .call(
                "script.run",
                json!({"code": FIVE_STEPS.replace("inp.i * 10", "inp.i * 100"), "params": {"x4": 3.0, "fail4": false}}),
            )
            .unwrap();
        assert_eq!(run_skipped(&edited), (5, 0), "{edited}");
        assert_eq!(edited["result"], json!([100, 200, 300, 400, 500]));

        // The checkpoints are bounded.
        let many = s
            .ok(
                "script.run",
                json!({"code": "for (let i = 0; i < 70; i++) await ba.step('n' + i, async () => i); return 1"}),
            );
        assert_eq!(run_skipped(&many), (70, 0), "{many}");
        let (count, _) = s.state.script_checkpoints.usage();
        assert!(
            count <= ba_commands::handlers::script::MAX_CHECKPOINTS,
            "{count} checkpoints kept"
        );
    });
}

#[test]
fn failures_roll_back_unless_atomic_is_false() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "empty", "name": "Keep"}));
        let code = "await ba.object.create({type: 'empty', name: 'Half'});\nthrow new Error('late failure');";

        let err = s.call("script.run", json!({"code": code})).unwrap_err();
        assert_eq!(
            err.details.as_ref().unwrap()["rolled_back"],
            json!(true),
            "{err:?}"
        );
        assert!(
            err.fix_hint
                .as_deref()
                .unwrap_or("")
                .contains("rolled back"),
            "{err:?}"
        );
        assert_eq!(s.names(), vec!["Keep"]);

        let err = s
            .call("script.run", json!({"code": code, "atomic": false}))
            .unwrap_err();
        assert!(
            err.details.as_ref().unwrap().get("rolled_back").is_none(),
            "{err:?}"
        );
        assert_eq!(s.names(), vec!["Half", "Keep"]);

        // A run that only read leaves nothing to roll back and saves nothing.
        let err = s
            .call(
                "script.run",
                json!({"code": "await ba.scene.inspect({});\nnull.x;"}),
            )
            .unwrap_err();
        assert!(
            err.details.as_ref().unwrap().get("rolled_back").is_none(),
            "{err:?}"
        );
        assert_eq!(s.names(), vec!["Half", "Keep"]);
    });
}

#[test]
fn the_session_stays_live_between_runs() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok(
            "script.run",
            json!({"code": "await ba.object.create({type: 'empty', name: 'Live'});"}),
        );
        let out = s.ok(
            "script.run",
            json!({"code": "return (await ba.scene.object_inspect({name: 'Live'})).name"}),
        );
        assert_eq!(out["result"], json!("Live"), "{out}");
    });
}

#[test]
fn results_are_compact_with_truncation_and_detail() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        // A typical script: a few dozen calls, logs, a modest return value.
        let typical = "const names = [];
for (let i = 0; i < 30; i++) {
  const o = await ba.object.create({type: 'empty', name: 'T' + i, location: [i, 0, 0]});
  console.log('made', o.name);
  names.push(o.name);
}
const scene = await ba.scene.inspect({});
return {count: scene.objects.length, names};";
        let out = s.ok("script.run", json!({"code": typical}));
        let text = out.to_string();
        assert_eq!(out["summary"]["calls"], json!(31), "{out}");
        assert_eq!(out["summary"]["logs"], json!(30), "{out}");
        assert!(
            out.get("detail").is_none() && out.get("logs").is_none(),
            "{out}"
        );
        assert!(out.get("result_truncated").is_none(), "{out}");
        println!("typical result: {} bytes: {text}", text.len());

        // A big return value is cut with a note; full_result keeps it whole.
        let big = "return Array.from({length: 5000}, (_, i) => 'item-' + i)";
        let cut = s.ok("script.run", json!({"code": big}));
        assert!(cut["result"].is_string(), "{cut}");
        assert!(
            cut["result_truncated"]
                .as_str()
                .unwrap()
                .contains("full_result"),
            "{cut}"
        );

        let full = s.ok("script.run", json!({"code": big, "full_result": true}));
        assert_eq!(full["result"].as_array().unwrap().len(), 5000);
        let small = s.ok("script.run", json!({"code": big, "max_result_bytes": 100}));
        assert!(
            small["result"].as_str().unwrap().starts_with("[\"item-0\""),
            "{small}"
        );
        assert!(small.get("result_truncated").is_some(), "{small}");

        // detail: true restores logs and per-command calls.
        let out = s.ok(
            "script.run",
            json!({"code": typical.replace("'T'", "'D'"), "detail": true}),
        );
        let detail = &out["detail"];
        assert_eq!(detail["logs"].as_array().unwrap().len(), 30, "{out}");
        assert_eq!(
            detail["calls"]["commands"]["object.create"]["count"],
            json!(30),
            "{out}"
        );
        assert_eq!(detail["calls"]["count"], json!(31), "{out}");
    });
}

#[test]
fn errors_are_three_lines_with_location_and_hint() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let short = |err: &CommandError| {
            let lines = err.message.lines().count()
                + err.fix_hint.as_deref().map_or(0, |h| h.lines().count());
            assert!(lines <= 3, "{} lines: {err:?}", lines);
            assert_eq!(err.message.lines().count(), 1, "{err:?}");
        };

        // A misspelt command: the closest name and what to call.
        let err = s
            .call(
                "script.run",
                json!({"code": "const a = 1;\nawait ba.object.creat({type: 'cube'});"}),
            )
            .unwrap_err();
        short(&err);
        assert!(err.message.starts_with("<program>:2:"), "{err:?}");
        assert!(
            err.fix_hint
                .as_deref()
                .unwrap_or("")
                .contains("ba.object.create"),
            "{err:?}"
        );

        // A failing command keeps its code and its own hint.
        let err = s
            .call(
                "script.run",
                json!({"code": "\n\nawait ba.scene.object_inspect({name: 'Missing'});"}),
            )
            .unwrap_err();
        short(&err);
        assert_eq!(err.code.as_str(), "NOT_FOUND", "{err:?}");
        assert!(err.message.starts_with("<program>:3:"), "{err:?}");
        assert!(err.fix_hint.is_some(), "{err:?}");

        // A thrown error deep in functions: one line, the stack in details.
        let err = s
            .call("script.run", json!({"code": "function a() { b(); }\nfunction b() { throw new Error('deep'); }\na();"}))
            .unwrap_err();
        short(&err);
        assert!(err.message.contains("deep"), "{err:?}");
    });
}

#[test]
fn rna_writes_roll_back_and_handles_survive_a_checkpoint_restore() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "empty", "name": "R"}));
        // An RNA write is rolled back like a command's change.
        let err = s
            .call(
                "script.run",
                json!({"code": "D.objects.get('R').location = [5, 0, 0];\nthrow new Error('after the write');"}),
            )
            .unwrap_err();
        assert_eq!(
            err.details.as_ref().unwrap()["rolled_back"],
            json!(true),
            "{err:?}"
        );
        assert_eq!(s.x("R"), 0.0);

        // Handles taken inside a step and after the steps read the restored scene.
        let code = "await ba.step('move', async (x) => { D.objects.get('R').location = [x, 0, 0]; }, params.x);
return D.objects.get('R').location[0];";
        let first = s.ok("script.run", json!({"code": code, "params": {"x": 2.0}}));
        assert_eq!(first["result"], json!(2), "{first}");
        s.ok(
            "object.transform",
            json!({"name": "R", "location": [9, 0, 0]}),
        );
        let again = s.ok("script.run", json!({"code": code, "params": {"x": 2.0}}));
        assert_eq!(again["summary"]["steps_skipped"], json!(1), "{again}");
        assert_eq!(again["result"], json!(2), "{again}");
        assert_eq!(s.x("R"), 2.0);

        // One kept from before skipped steps is stale; the error says what to do.
        s.ok(
            "object.transform",
            json!({"name": "R", "location": [9, 0, 0]}),
        );
        let stale = "const o = D.objects.get('R');
await ba.step('move', async (x) => { D.objects.get('R').location = [x, 0, 0]; }, params.x);
return o.location[0];";
        let err = s
            .call("script.run", json!({"code": stale, "params": {"x": 2.0}}))
            .unwrap_err();
        assert!(err.message.starts_with("<program>:3:"), "{err:?}");
        assert!(
            err.fix_hint
                .as_deref()
                .unwrap_or("")
                .contains("take D/C handles again"),
            "{err:?}"
        );
        let stack = &err.details.as_ref().unwrap()["stack"];
        assert!(stack.to_string().contains("<program>:3:"), "{err:?}");
    });
}

#[test]
fn scripts_describe_and_search_commands() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let out = s.ok(
            "script.run",
            json!({"code": "const d = ba.describe('object.create');\nconst f = ba.describe('object.create', {full: true});\nconst hits = ba.search('render frame');\nconst none = ba.search('zzqx');\nlet missing;\ntry { ba.describe('object.creat') } catch (e) { missing = [e.code, e.details.nearest[0]] }\nreturn {d, full: Object.keys(f.params_schema.properties).length > 3, top: hits.matches.map(m => m.name), none: none.count, nearest: none.nearest.length > 0, missing};"}),
        );
        let r = &out["result"];
        assert_eq!(r["d"]["name"], json!("object.create"), "{out}");
        assert!(
            r["d"]["signature"]
                .as_str()
                .unwrap()
                .contains("object.create"),
            "{out}"
        );
        assert!(
            r["d"]["more"].as_str().unwrap().contains("full: true"),
            "{out}"
        );
        assert_eq!(r["full"], json!(true), "{out}");
        assert!(
            r["top"]
                .as_array()
                .unwrap()
                .contains(&json!("render.frame")),
            "{out}"
        );
        assert_eq!(r["none"], json!(0), "{out}");
        assert_eq!(r["nearest"], json!(true), "{out}");
        assert_eq!(r["missing"], json!(["NOT_FOUND", "object.create"]), "{out}");
        // Uncaught ba.describe / fs.* errors preserve their ErrorCode and fix_hint.
        let desc_err = s
            .call(
                "script.run",
                json!({"code": "return ba.describe('object.cretae');"}),
            )
            .unwrap_err();
        assert_eq!(desc_err.code.as_str(), "NOT_FOUND", "{desc_err:?}");
        assert!(
            desc_err
                .fix_hint
                .as_deref()
                .unwrap_or("")
                .contains("object.create"),
            "{desc_err:?}"
        );

        let dir = std::env::temp_dir().join(format!("ba-fs-err-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fs_esc = s
            .call(
                "script.run",
                json!({"root": dir, "code": "return fs.read('../outside');"}),
            )
            .unwrap_err();
        assert_eq!(fs_esc.code.as_str(), "VALIDATION_ERROR", "{fs_esc:?}");
        let fs_miss = s
            .call(
                "script.run",
                json!({"root": dir, "code": "return fs.read('missing.txt');"}),
            )
            .unwrap_err();
        assert_eq!(fs_miss.code.as_str(), "NOT_FOUND", "{fs_miss:?}");
        let _ = std::fs::remove_dir_all(&dir);

        // A caught ba.* error must not hijack the code of a subsequent unrelated JS throw.
        let wrapped = s
            .call(
                "script.run",
                json!({
                    "code": "let msg; try { await ba.scene.object_inspect({name: 'NoSuchObj'}); } catch (e) { msg = e.message; } throw new Error('wrapped: ' + msg);"
                }),
            )
            .unwrap_err();
        assert_eq!(wrapped.code.as_str(), "SCRIPT_ERROR", "{wrapped:?}");

        // Discovery is not a ba call.
        assert_eq!(out["summary"]["calls"], json!(0), "{out}");
    });
}

#[test]
fn step_end_refuses_forged_keys_and_preserves_state_on_caught_nested_and_undefined() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let dir = std::env::temp_dir().join(format!("ba-step-forged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let forged = dir.join("evil");

        // Direct __ba_step_end with an arbitrary path must be refused and write nothing.
        let err = s
            .call(
                "script.run",
                json!({
                    "code": format!("__ba_step_end({:?}, null); return 'bad';", forged.to_string_lossy())
                }),
            )
            .unwrap_err();
        assert!(
            err.message.contains("invalid or inactive step key"),
            "{err:?}"
        );
        assert!(!forged.with_extension("blend").exists());
        let _ = std::fs::remove_dir_all(&dir);

        // A caught throw inside a step must not misattribute a later unrelated error to that step.
        let err = s
            .call(
                "script.run",
                json!({
                    "code": "try { await ba.step('inner_step', async () => { throw new Error('inner'); }); } catch (e) {} throw new Error('outer');"
                }),
            )
            .unwrap_err();
        assert!(
            err.details.as_ref().unwrap().get("step").is_none(),
            "caught step error leaked into later error: {err:?}"
        );
        assert!(!err.message.contains("inner_step"), "{err:?}");

        // Returning undefined stays undefined on cached resume, and undefined vs null inputs differ.
        let undef_code =
            "const r = await ba.step('undef_ret', async () => undefined); return typeof r;";
        let r1 = s.ok("script.run", json!({"code": undef_code}));
        let r2 = s.ok("script.run", json!({"code": undef_code}));
        assert_eq!(r1["result"], json!("undefined"), "{r1}");
        assert_eq!(r2["result"], json!("undefined"), "{r2}");
        assert_eq!(run_skipped(&r2), (0, 1), "{r2}");

        let inp_undef = s.ok(
            "script.run",
            json!({"code": "return await ba.step('inp_k', async (x = 'DEF') => x);"}),
        );
        let inp_null = s.ok(
            "script.run",
            json!({"code": "return await ba.step('inp_k', async (x = 'DEF') => x, null);"}),
        );
        assert_eq!(inp_undef["result"], json!("DEF"), "{inp_undef}");
        assert_eq!(inp_null["result"], json!(null), "{inp_null}");
        assert_eq!(run_skipped(&inp_null), (1, 0), "{inp_null}");

        // Nested steps: subsequent sibling step hits cache on re-run.
        let nested = "await ba.step('outer', async () => { await ba.step('inner', async () => 1); return 'o'; }); return await ba.step('after', async () => 'a');";
        let n1 = s.ok("script.run", json!({"code": nested}));
        let n2 = s.ok("script.run", json!({"code": nested}));
        assert_eq!(n1["result"], json!("a"));
        assert_eq!(n2["result"], json!("a"));
        assert_eq!(run_skipped(&n2), (0, 2), "{n2}");
    });
}

#[test]
fn atomic_rollback_covers_idprops_bpy_ops_and_filepath() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "cube", "name": "BaseBox"}));

        // ID property write + bpy.ops followed by a ba.* write and throw: all must roll back.
        let err = s
            .call(
                "script.run",
                json!({
                    "code": "D.objects['BaseBox']['poison'] = 'stayed'; bpy.ops.mesh.primitive_uv_sphere_add(); await ba.object.create({type: 'cube', name: 'TempCube'}); throw new Error('boom');"
                }),
            )
            .unwrap_err();
        assert_eq!(
            err.details.as_ref().unwrap()["rolled_back"],
            json!(true),
            "{err:?}"
        );
        let after = s.ok(
            "script.run",
            json!({"code": "return {objects: D.objects.keys(), poison: D.objects['BaseBox']['poison']};"}),
        );
        assert_eq!(after["result"]["objects"], json!(["BaseBox"]), "{after}");
        assert_eq!(after["result"]["poison"], json!(null), "{after}");

        // Standalone ID property write & bpy.ops on success report changed.
        let id_ok = s.ok(
            "script.run",
            json!({"code": "D.objects['BaseBox']['ok_prop'] = 42; return 'ok';"}),
        );
        assert!(
            id_ok.get("changed").is_some(),
            "expected changed digest: {id_ok}"
        );

        // Failed script that called session.open restores pre-run filepath and dirty flag.
        let dir = std::env::temp_dir().join(format!("ba-rollback-fp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file_b = dir.join("b.blend");
        s.ok("session.save", json!({"path": file_b}));
        s.ok("session.reset", json!({}));
        assert_eq!(s.state.filepath, "");
        assert!(!s.state.dirty);
        let err = s
            .call(
                "script.run",
                json!({
                    "code": format!(
                        "await ba.session.open({{path: {:?}}}); throw new Error('abort_open');",
                        file_b.to_string_lossy()
                    )
                }),
            )
            .unwrap_err();
        assert_eq!(
            err.details.as_ref().unwrap()["rolled_back"],
            json!(true),
            "{err:?}"
        );
        assert_eq!(s.state.filepath, "", "filepath leaked past rollback");
        assert!(!s.state.dirty, "dirty flag leaked past rollback");
        let _ = std::fs::remove_dir_all(&dir);
    });
}
