//! RS-13 acceptance tests: RNA oracle, escape hatches, embedded Python and add-ons.
//!
//! Blender is initialised ONCE for the whole test binary (see Shared Rules) and without
//! a GPU: every case here is API/introspection-only, so no render is required.

use ba_commands::handlers::{addon, escape, python, schema};
use ba_commands::{CommandContext, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

type Handler = fn(&mut CommandContext<'_>, &Value) -> Result<Value, CommandError>;

struct Harness {
    engine: BlenderEngine,
    state: SessionState,
    config: BaConfig,
    specs: SpecRegistry,
    names: Vec<String>,
}

impl Harness {
    fn call(&mut self, handler: Handler, params: Value) -> Result<Value, CommandError> {
        let mut ctx = CommandContext {
            engine: &self.engine,
            state: &mut self.state,
            config: &mut self.config,
            registry: &self.specs,
            registered_commands: &self.names,
        };
        handler(&mut ctx, &params)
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

/// Minimal stored (uncompressed) ZIP writer so the addon test needs no external tool.
fn zip_store(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let crc = crc32(data);
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x21u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x21u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn assert_value_near(actual: &Value, expected: f64) {
    let number = actual
        .as_f64()
        .unwrap_or_else(|| panic!("expected number, got {actual}"));
    assert!(
        (number - expected).abs() < 1e-5,
        "expected {expected}, got {number}"
    );
}

#[test]
fn rs13_oracle_python_addons() {
    let base = std::env::temp_dir().join(format!("ba_rs13_{}", std::process::id()));
    let scripts = base.join("scripts");
    std::fs::create_dir_all(&scripts).expect("create temp scripts dir");
    unsafe {
        std::env::set_var("BLENDER_USER_SCRIPTS", &scripts);
    }

    let engine = BlenderEngine::init_default(false).expect("ba_init (no GPU) failed");
    engine
        .file_reset(320, 180, 4, 24)
        .expect("file_reset failed");

    let handlers = HandlerRegistry::new();
    let names = handlers.names();
    for command in [
        "schema.search",
        "schema.describe",
        "python.exec",
        "python.run_file",
        "addon.list",
        "addon.enable",
        "addon.disable",
        "addon.install",
        "rna.get",
        "rna.set",
        "ops.call",
    ] {
        assert!(
            names.iter().any(|name| name == command),
            "missing handler {command}"
        );
    }

    let mut harness = Harness {
        engine,
        state: SessionState::new("rs13-test"),
        config: BaConfig::default(),
        specs: SpecRegistry::load_all(),
        names,
    };

    // ------------------------------------------------------------------ python.exec
    let exec = harness
        .call(
            python::handle_exec,
            json!({
                "code": "print('hello from bpy')\nresult = {'sum': params['a'] + params['b'], 'objects': len(bpy.data.objects)}",
                "params": {"a": 20, "b": 22},
                "timeout_ms": 5000,
            }),
        )
        .expect("python.exec failed");
    assert_eq!(exec["result"]["sum"], 42);
    assert_eq!(exec["result"]["objects"], 0);
    assert_eq!(exec["stdout"], "hello from bpy\n");
    assert_eq!(exec["serializable"], true);
    assert!(exec["elapsed_ms"].as_f64().unwrap() >= 0.0);

    let exec_error = harness
        .call(
            python::handle_exec,
            json!({"code": "raise ValueError('rs13 boom')"}),
        )
        .unwrap_err();
    assert_eq!(exec_error.code, ErrorCode::BlenderError);
    assert!(
        exec_error.message.contains("ValueError"),
        "message: {}",
        exec_error.message
    );
    assert!(exec_error.fix_hint.is_some());

    let timeout_started = Instant::now();
    let timeout = harness
        .call(
            python::handle_exec,
            json!({"code": "while True:\n    pass\n", "timeout_ms": 120}),
        )
        .unwrap_err();
    let timeout_elapsed = timeout_started.elapsed();
    assert_eq!(timeout.code, ErrorCode::Timeout, "unexpected: {timeout:?}");
    assert!(
        timeout_elapsed < Duration::from_secs(10),
        "timeout took {timeout_elapsed:?}"
    );
    let alive = harness
        .call(python::handle_exec, json!({"code": "result = 'alive'"}))
        .expect("session must survive a timeout");
    assert_eq!(alive["result"], "alive");

    // ----------------------------------------------------------------- python.run_file
    let recipe = base.join("recipe.py");
    std::fs::write(
        &recipe,
        "print('recipe ran')\nresult = {'doubled': params['x'] * 2, 'argv': argv}\n",
    )
    .unwrap();
    let run_file = harness
        .call(
            python::handle_run_file,
            json!({
                "path": recipe.to_str().unwrap(),
                "params": {"x": 21},
                "argv": ["--frame", "1"],
                "timeout_ms": 5000,
            }),
        )
        .expect("python.run_file failed");
    assert_eq!(run_file["result"]["doubled"], 42);
    assert_eq!(run_file["result"]["argv"][0], "--frame");
    assert_eq!(run_file["stdout"], "recipe ran\n");
    assert_eq!(run_file["path"], recipe.to_str().unwrap());

    // Script semantics like `blender -b -P script.py -- args`: unquoted absolute __file__,
    // __main__, sys.argv = [script] + argv, script dir on sys.path (sibling imports work),
    // and sys.argv / sys.path restored afterwards.
    let script_dir = base.join("rf_script");
    std::fs::create_dir_all(&script_dir).unwrap();
    std::fs::write(
        script_dir.join("rf_sibling.py"),
        "VALUE = 7
",
    )
    .unwrap();
    let script = script_dir.join("main.py");
    std::fs::write(
        &script,
        "import os, sys
import rf_sibling
result = {'file': __file__, 'name': __name__,          'argv': sys.argv, 'path0': sys.path[0], 'sibling': rf_sibling.VALUE,          'here': os.path.dirname(os.path.abspath(__file__))}
",
    )
    .unwrap();
    let argv_before = harness
        .call(
            python::handle_exec,
            json!({"code": "import sys
result = [list(sys.argv), list(sys.path)]"}),
        )
        .expect("python.exec sys.argv before");
    let script_run = harness
        .call(
            python::handle_run_file,
            json!({"path": script.to_str().unwrap(), "argv": ["--", "--x", "1"]}),
        )
        .expect("python.run_file script semantics");
    let script_str = script.to_str().unwrap();
    let dir_str = script_dir.to_str().unwrap();
    assert_eq!(script_run["result"]["file"], script_str);
    assert_eq!(script_run["result"]["name"], "__main__");
    assert_eq!(
        script_run["result"]["argv"],
        json!([script_str, "--", "--x", "1"])
    );
    assert_eq!(script_run["result"]["path0"], dir_str);
    assert_eq!(script_run["result"]["here"], dir_str);
    assert_eq!(script_run["result"]["sibling"], 7);
    let argv_after = harness
        .call(
            python::handle_exec,
            json!({"code": "import sys
result = [list(sys.argv), list(sys.path)]"}),
        )
        .expect("python.exec sys.argv after");
    assert_eq!(argv_after["result"], argv_before["result"]);
    let exec_file = harness
        .call(python::handle_exec, json!({"code": "result = __file__"}))
        .expect("python.exec __file__");
    assert_eq!(exec_file["result"], "<python.exec>");
    let failing = script_dir.join("fails.py");
    std::fs::write(&failing, "x = 1\nraise ValueError('boom')\n").unwrap();
    let failing_err = harness
        .call(
            python::handle_run_file,
            json!({"path": failing.to_str().unwrap()}),
        )
        .unwrap_err();
    let traceback = failing_err.details.as_ref().unwrap()["traceback"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        traceback.contains(&format!("File \"{}\", line 2", failing.display())),
        "traceback must name the real file: {traceback}"
    );
    // fresh_modules (default): like a new `blender -P` process, modules the run imported from
    // the script dir (plain or package) or fresh_module_paths are re-imported next call, also
    // after an exception; modules imported before the call and stdlib keep their identity;
    // sys.path entries the script added are removed again.
    let fresh_dir = base.join("rf_fresh");
    let fresh_lib = base.join("rf_fresh_lib");
    std::fs::create_dir_all(fresh_dir.join("rf_pkg")).unwrap();
    std::fs::create_dir_all(&fresh_lib).unwrap();
    std::fs::write(fresh_dir.join("rf_pkg").join("__init__.py"), "").unwrap();
    std::fs::write(fresh_dir.join("rf_preloaded.py"), "TOKEN = object()\n").unwrap();
    let write_version = |v: i32| {
        std::fs::write(fresh_dir.join("rf_fsib.py"), format!("X = {v}\n")).unwrap();
        std::fs::write(
            fresh_dir.join("rf_pkg").join("mod.py"),
            format!("X = {v}\n"),
        )
        .unwrap();
        std::fs::write(fresh_lib.join("rf_flib.py"), format!("X = {v}\n")).unwrap();
    };
    write_version(1);
    let fresh_main = fresh_dir.join("main.py");
    std::fs::write(
        &fresh_main,
        format!(
            "import sys, colorsys\nsys.path.append({lib:?})\nimport rf_fsib, rf_pkg.mod, rf_flib, rf_preloaded\n\
             result = {{'sib': rf_fsib.X, 'pkg': rf_pkg.mod.X, 'lib': rf_flib.X, \
             'preloaded': id(rf_preloaded), 'colorsys': id(colorsys)}}\n\
             if params.get('fail'):\n    raise RuntimeError('after imports')\n",
            lib = fresh_lib.to_str().unwrap()
        ),
    )
    .unwrap();
    // A module from the script dir imported before the call (e.g. by another session) stays.
    let preloaded = harness
        .call(
            python::handle_exec,
            json!({"code": format!(
                "import sys\nsys.path.insert(0, {d:?})\nimport rf_preloaded\nsys.path.remove({d:?})\nresult = id(rf_preloaded)",
                d = fresh_dir.to_str().unwrap()
            )}),
        )
        .expect("preload module")["result"]
        .clone();
    let path_before = harness
        .call(
            python::handle_exec,
            json!({"code": "import sys\nresult = list(sys.path)"}),
        )
        .expect("sys.path before")["result"]
        .clone();
    let lib_str = fresh_lib.to_str().unwrap();
    let run_fresh = |harness: &mut Harness, extra: Value| {
        let mut params =
            json!({"path": fresh_main.to_str().unwrap(), "fresh_module_paths": [lib_str]});
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        harness.call(python::handle_run_file, params)
    };
    let first = run_fresh(&mut harness, json!({})).expect("fresh run 1");
    assert_eq!(first["result"]["sib"], 1);
    assert_eq!(first["result"]["pkg"], 1);
    assert_eq!(first["result"]["lib"], 1);
    assert_eq!(first["result"]["preloaded"], preloaded);
    // Same size, same second: must still see the edit.
    write_version(2);
    let second = run_fresh(&mut harness, json!({})).expect("fresh run 2");
    assert_eq!(
        second["result"]["sib"], 2,
        "sibling module must be re-imported"
    );
    assert_eq!(
        second["result"]["pkg"], 2,
        "package submodule must be re-imported"
    );
    assert_eq!(
        second["result"]["lib"], 2,
        "fresh_module_paths module must be re-imported"
    );
    assert_eq!(second["result"]["preloaded"], preloaded);
    assert_eq!(second["result"]["colorsys"], first["result"]["colorsys"]);
    let path_after = harness
        .call(
            python::handle_exec,
            json!({"code": "import sys\nresult = list(sys.path)"}),
        )
        .expect("sys.path after")["result"]
        .clone();
    assert_eq!(
        path_after, path_before,
        "sys.path entries added by the script must be removed"
    );
    let leftover = harness
        .call(
            python::handle_exec,
            json!({"code": "import sys\nresult = [m for m in ('rf_fsib', 'rf_pkg', 'rf_pkg.mod', 'rf_flib') if m in sys.modules]"}),
        )
        .expect("sys.modules after")["result"]
        .clone();
    assert_eq!(leftover, json!([]));
    // Exception path evicts too.
    write_version(3);
    run_fresh(&mut harness, json!({"params": {"fail": true}})).unwrap_err();
    write_version(4);
    let after_error = run_fresh(&mut harness, json!({})).expect("fresh run after error");
    assert_eq!(after_error["result"]["sib"], 4);
    // Without fresh_module_paths the lib module is kept; fresh_modules=false keeps everything.
    write_version(5);
    let no_lib = harness
        .call(
            python::handle_run_file,
            json!({"path": fresh_main.to_str().unwrap()}),
        )
        .expect("run without fresh_module_paths");
    assert_eq!(no_lib["result"]["sib"], 5);
    assert_eq!(no_lib["result"]["lib"], 5);
    write_version(6);
    let kept_lib = run_fresh(&mut harness, json!({"fresh_modules": false})).expect("cached run");
    assert_eq!(kept_lib["result"]["sib"], 6);
    assert_eq!(
        kept_lib["result"]["lib"], 5,
        "lib stayed cached from the previous call"
    );
    write_version(7);
    let cached = run_fresh(&mut harness, json!({"fresh_modules": false})).expect("cached run 2");
    assert_eq!(
        cached["result"]["sib"], 6,
        "fresh_modules=false keeps modules cached"
    );
    let bad = harness
        .call(
            python::handle_run_file,
            json!({"path": fresh_main.to_str().unwrap(), "fresh_modules": "yes"}),
        )
        .unwrap_err();
    assert_eq!(bad.code, ErrorCode::ValidationError);

    let missing_file = harness
        .call(
            python::handle_run_file,
            json!({"path": base.join("missing.py").to_str().unwrap()}),
        )
        .unwrap_err();
    assert_eq!(missing_file.code, ErrorCode::NotFound);

    // ---------------------------------------------------------------------- rna.get/set
    let fps = harness
        .call(escape::handle_get, json!({"path": "scene.render.fps"}))
        .expect("rna.get fps");
    assert_eq!(fps["value"], 24);
    assert_eq!(fps["rna_type"], "INT");
    assert_eq!(fps["type"], "int");
    assert_eq!(fps["readonly"], false);

    let set_fps = harness
        .call(
            escape::handle_set,
            json!({"path": "scene.render.fps", "value": 30}),
        )
        .expect("rna.set fps");
    assert_eq!(set_fps["value"], 30);
    assert_eq!(set_fps["previous"], 24);
    assert_eq!(set_fps["changed"], true);

    harness
        .call(
            escape::handle_set,
            json!({"path": "scene.render.engine", "value": "BLENDER_WORKBENCH"}),
        )
        .expect("rna.set engine enum");
    let engine_name = harness
        .call(escape::handle_get, json!({"path": "scene.render.engine"}))
        .expect("rna.get engine");
    assert_eq!(engine_name["value"], "BLENDER_WORKBENCH");
    assert_eq!(engine_name["rna_type"], "ENUM");

    harness
        .engine
        .object_create("MESH", "RS13Cube")
        .expect("object_create");
    harness
        .engine
        .object_create("MESH", "RS13Parent")
        .expect("object_create parent");

    let set_location = harness
        .call(
            escape::handle_set,
            json!({"path": "objects[\"RS13Cube\"].location", "value": [1.0, 2.0, 3.0]}),
        )
        .expect("rna.set location");
    for (index, expected) in [1.0, 2.0, 3.0].iter().enumerate() {
        assert_value_near(&set_location["value"][index], *expected);
    }
    assert_eq!(set_location["rna_type"], "FLOAT");

    harness
        .call(
            escape::handle_set,
            json!({"path": "objects[\"RS13Cube\"].location[2]", "value": 9.0}),
        )
        .expect("rna.set location[2]");
    let location = harness
        .call(
            escape::handle_get,
            json!({"path": "objects[\"RS13Cube\"].location"}),
        )
        .expect("rna.get location");
    assert_eq!(location["value"][2], 9.0);

    harness
        .call(
            escape::handle_set,
            json!({"path": "objects[\"RS13Cube\"].hide_render", "value": true}),
        )
        .expect("rna.set bool");
    let hidden = harness
        .call(
            escape::handle_get,
            json!({"path": "objects[\"RS13Cube\"].hide_render"}),
        )
        .expect("rna.get bool");
    assert_eq!(hidden["value"], true);

    let custom = harness
        .call(
            escape::handle_set,
            json!({"path": "objects[\"RS13Cube\"][\"jaw_open\"]", "value": 0.5}),
        )
        .expect("rna.set custom property");
    assert_eq!(custom["value"], 0.5);
    let custom_get = harness
        .call(
            escape::handle_get,
            json!({"path": "objects[\"RS13Cube\"][\"jaw_open\"]"}),
        )
        .expect("rna.get custom property");
    assert_value_near(&custom_get["value"], 0.5);

    harness
        .call(
            escape::handle_set,
            json!({"path": "objects[\"RS13Cube\"].parent", "value": "RS13Parent"}),
        )
        .expect("rna.set pointer");
    let parent = harness
        .call(
            escape::handle_get,
            json!({"path": "objects[\"RS13Cube\"].parent"}),
        )
        .expect("rna.get pointer");
    assert_eq!(parent["value"], "RS13Parent");

    let readonly = harness
        .call(
            escape::handle_set,
            json!({"path": "objects[\"RS13Cube\"].users", "value": 2}),
        )
        .unwrap_err();
    assert_eq!(
        readonly.code,
        ErrorCode::InvalidState,
        "unexpected: {readonly:?}"
    );

    let wrong_length = harness
        .call(
            escape::handle_set,
            json!({"path": "objects[\"RS13Cube\"].location", "value": [1.0, 2.0]}),
        )
        .unwrap_err();
    assert_eq!(wrong_length.code, ErrorCode::ValidationError);

    let missing_object = harness
        .call(
            escape::handle_get,
            json!({"path": "objects[\"RS13Nope\"].location"}),
        )
        .unwrap_err();
    assert_eq!(missing_object.code, ErrorCode::NotFound);

    let bad_path = harness
        .call(escape::handle_get, json!({"path": "objects[].location"}))
        .unwrap_err();
    assert_eq!(bad_path.code, ErrorCode::ValidationError);

    // ------------------------------------------------------------------------ ops.call
    let cube = harness
        .call(
            escape::handle_ops_call,
            json!({"op": "mesh.primitive_cube_add", "args": {"size": 1.25}}),
        )
        .expect("ops.call cube");
    assert_eq!(cube["polled"], true);
    let status = cube["status"].as_array().expect("status array");
    assert!(
        status.iter().any(|item| item == "FINISHED"),
        "status: {status:?}"
    );
    assert!(cube["elapsed_ms"].as_f64().unwrap() >= 0.0);
    harness
        .call(
            escape::handle_get,
            json!({"path": "objects[\"Cube\"].location"}),
        )
        .expect("primitive cube object exists");

    let unknown_op = harness
        .call(
            escape::handle_ops_call,
            json!({"op": "rs13.definitely_missing"}),
        )
        .unwrap_err();
    assert_eq!(unknown_op.code, ErrorCode::NotFound);

    // ------------------------------------------------------------------- schema.search
    let build_started = Instant::now();
    let first_search = harness
        .call(
            schema::handle_search,
            json!({"query": "Principled", "limit": 5}),
        )
        .expect("schema.search build");
    let first_elapsed = build_started.elapsed();
    assert_eq!(first_search["index_cached"], false);
    assert!(first_search["index_build_ms"].as_f64().unwrap() > 0.0);
    let items = first_search["items"].as_array().expect("items");
    assert!(!items.is_empty());
    assert_eq!(items[0]["id"], "ShaderNodeBsdfPrincipled");
    assert_eq!(items[0]["kind"], "shader_node");
    assert!(
        !items[0]["sockets_preview"]["inputs"]
            .as_array()
            .unwrap()
            .is_empty(),
        "node socket preview must be populated"
    );

    let cached_started = Instant::now();
    let mut cached_iterations = 0;
    let mut cached_result = Value::Null;
    for _ in 0..50 {
        cached_result = harness
            .call(
                schema::handle_search,
                json!({"query": "Principled", "limit": 5}),
            )
            .expect("cached schema.search");
        cached_iterations += 1;
    }
    let cached_avg_us =
        cached_started.elapsed().as_secs_f64() * 1_000_000.0 / cached_iterations as f64;
    assert_eq!(cached_result["index_cached"], true);
    assert_eq!(cached_result["index_build_ms"], 0.0);
    assert_eq!(cached_result["items"][0]["id"], "ShaderNodeBsdfPrincipled");
    assert!(
        cached_avg_us < 500.0,
        "cached schema.search averaged {cached_avg_us:.1} us"
    );

    let modifier = harness
        .call(
            schema::handle_search,
            json!({"query": "Displace", "category": "modifier", "limit": 5}),
        )
        .expect("modifier search");
    assert_eq!(modifier["items"][0]["kind"], "modifier");
    assert_eq!(modifier["items"][0]["id"], "DisplaceModifier");

    let headless_ops = harness
        .call(
            schema::handle_search,
            json!({"query": "cube", "category": "operator", "headless_only": true, "limit": 10}),
        )
        .expect("operator search");
    for item in headless_ops["items"].as_array().unwrap() {
        assert_eq!(item["kind"], "operator");
        assert_eq!(item["headless_safe"], true);
    }

    let empty_query = harness
        .call(schema::handle_search, json!({"query": "   "}))
        .unwrap_err();
    assert_eq!(empty_query.code, ErrorCode::ValidationError);

    // ----------------------------------------------------------------- schema.describe
    let node = harness
        .call(
            schema::handle_describe,
            json!({"id": "ShaderNodeBsdfPrincipled"}),
        )
        .expect("describe node");
    assert_eq!(node["kind"], "shader_node");
    assert_eq!(node["id"], "ShaderNodeBsdfPrincipled");
    assert!(node["inputs"].as_array().unwrap().len() > 5);
    assert!(
        node["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|socket| socket["name"] == "Base Color"),
        "missing Base Color socket"
    );

    let modifier_info = harness
        .call(
            schema::handle_describe,
            json!({"id": "DisplaceModifier", "kind": "modifier"}),
        )
        .expect("describe modifier");
    assert_eq!(modifier_info["kind"], "modifier");
    assert!(
        modifier_info["properties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|prop| prop["name"] == "strength"),
        "missing strength property"
    );

    let operator_info = harness
        .call(
            schema::handle_describe,
            json!({"id": "mesh.primitive_cube_add", "kind": "operator"}),
        )
        .expect("describe operator");
    assert_eq!(operator_info["kind"], "operator");
    assert_eq!(operator_info["headless_safe"], true);
    assert!(
        operator_info["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|param| param["name"] == "size"),
        "missing size parameter"
    );

    let unknown = harness
        .call(
            schema::handle_describe,
            json!({"id": "DefinitelyNotARealNode"}),
        )
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);
    assert!(
        unknown
            .details
            .as_ref()
            .and_then(|details| details.get("suggestions"))
            .and_then(Value::as_array)
            .is_some_and(|suggestions| !suggestions.is_empty()),
        "expected suggestions in details"
    );

    // ---------------------------------------------------------------------- addon.*
    let addon_source = "bl_info = {\"name\": \"RS13 Demo Addon\", \"author\": \"RS13\", \"version\": (1, 2, 3), \"blender\": (4, 0, 0), \"location\": \"View3D\", \"description\": \"Tiny RS13 test addon\", \"category\": \"Development\"}\n\ndef register():\n    pass\n\ndef unregister():\n    pass\n";
    let zip_path = base.join("rs13_demo_addon.zip");
    std::fs::write(
        &zip_path,
        zip_store(&[("rs13_demo_addon/__init__.py", addon_source.as_bytes())]),
    )
    .unwrap();

    let installed = harness
        .call(
            addon::handle_install,
            json!({"path": zip_path.to_str().unwrap(), "enable": true}),
        )
        .expect("addon.install");
    assert_eq!(
        installed["module"], "rs13_demo_addon",
        "installed: {installed}"
    );
    assert_eq!(installed["installed"], true, "installed: {installed}");
    assert_eq!(installed["enabled"], true, "installed: {installed}");

    let listed = harness
        .call(
            addon::handle_list,
            json!({"refresh": true, "query": "rs13_demo_addon"}),
        )
        .expect("addon.list");
    assert_eq!(listed["count"], 1, "listed: {listed}");
    assert_eq!(listed["addons"][0]["module"], "rs13_demo_addon");
    assert_eq!(listed["addons"][0]["name"], "RS13 Demo Addon");
    assert_eq!(listed["addons"][0]["source"], "USER");
    assert_eq!(listed["addons"][0]["enabled"], true);
    assert_eq!(listed["addons"][0]["author"], "RS13");
    assert_eq!(listed["addons"][0]["version"], "1.2.3");

    let disabled = harness
        .call(addon::handle_disable, json!({"name": "rs13_demo_addon"}))
        .expect("addon.disable");
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["changed"], true);

    let after_disable = harness
        .call(
            addon::handle_list,
            json!({"refresh": true, "query": "rs13_demo_addon"}),
        )
        .expect("addon.list disabled");
    assert_eq!(after_disable["addons"][0]["enabled"], false);

    let enabled = harness
        .call(addon::handle_enable, json!({"name": "rs13_demo_addon"}))
        .expect("addon.enable");
    assert_eq!(enabled["enabled"], true);
    assert_eq!(enabled["changed"], true);

    let missing_addon = harness
        .call(
            addon::handle_enable,
            json!({"name": "rs13_definitely_missing"}),
        )
        .unwrap_err();
    assert_eq!(missing_addon.code, ErrorCode::NotFound);

    let missing_zip = harness
        .call(
            addon::handle_install,
            json!({"path": base.join("nope.zip").to_str().unwrap()}),
        )
        .unwrap_err();
    assert_eq!(missing_zip.code, ErrorCode::NotFound);
    let dir_zip = harness
        .call(
            addon::handle_install,
            json!({"path": scripts.to_str().unwrap()}),
        )
        .unwrap_err();
    assert_eq!(dir_zip.code, ErrorCode::ValidationError);

    eprintln!(
        "RS13 metrics: index build {:.1} ms, cached search {:.1} us, python.exec {:.1} ms, timeout enforced in {:.0} ms",
        first_elapsed.as_secs_f64() * 1000.0,
        cached_avg_us,
        exec["elapsed_ms"].as_f64().unwrap_or(0.0),
        timeout_elapsed.as_secs_f64() * 1000.0,
    );

    let engine = harness.engine;
    drop(engine);
    let _ = std::fs::remove_dir_all(&base);
}
