//! RS-09 integration tests: rig controls/drivers and evaluated poses.
//!
//! Keys are written through the bpy binding in `script.run` (`fcurve.keyframe_points`), so the
//! sections that need animation are built on the `script` feature.
//!
//! Blender may only be initialised once per process, so every in-process case lives
//! in this single `#[test]` (file_reset between sub-cases). Run with:
//!   cargo test -p ba-commands --test rs09_rig_anim -- --test-threads=1

#[cfg(feature = "script")]
use ba_commands::handlers::script;
use ba_commands::handlers::{python, rig, scene};
use ba_commands::{CommandContext, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Instant;

#[cfg(feature = "script")]
mod support;
#[cfg(feature = "script")]
use support::key_two;

fn call(
    name: &str,
    params: Value,
    engine: &BlenderEngine,
    state: &mut SessionState,
    cfg: &mut BaConfig,
) -> Result<Value, CommandError> {
    let specs = SpecRegistry::load_all();
    let registry = HandlerRegistry::new();
    let names = registry.names();
    // Handlers are called directly: run the evaluation dispatch runs before this command.
    if !ba_commands::eval::passes(name) {
        ba_commands::eval::flush(engine, state)?;
    }
    let mut ctx = CommandContext {
        engine,
        state,
        config: cfg,
        registry: &specs,
        registered_commands: &names,
    };
    // Old parameter names are rewritten and reported as the daemon does.
    let mut params = params;
    let warnings = ba_spec::deprecated::canonicalize(name, &mut params).expect("parameter names");
    let mut result = match name {
        "rig.define_controls" => rig::handle_define_controls(&mut ctx, &params),
        "rig.drive" => rig::handle_drive(&mut ctx, &params),
        "rig.undrive" => rig::handle_undrive(&mut ctx, &params),
        #[cfg(feature = "script")]
        "script.run" => script::handle_run(&mut ctx, &params),
        "scene.object_inspect" => scene::handle_object_inspect(&mut ctx, &params),
        "python.exec" => python::handle_exec(&mut ctx, &params),
        "scene.validate" => scene::handle_validate(&mut ctx, &params),
        other => panic!("unexpected command in test: {other}"),
    };
    if let Ok(value) = result.as_mut() {
        ba_spec::deprecated::attach_warnings(value, &warnings);
    }
    result
}

fn ok(
    name: &str,
    params: Value,
    engine: &BlenderEngine,
    state: &mut SessionState,
    cfg: &mut BaConfig,
) -> Value {
    match call(name, params, engine, state, cfg) {
        Ok(value) => value,
        Err(err) => panic!("{name} failed: {err}\ndetails={:?}", err.details),
    }
}

fn expect_err(
    name: &str,
    params: Value,
    engine: &BlenderEngine,
    state: &mut SessionState,
    cfg: &mut BaConfig,
    code: ErrorCode,
) -> CommandError {
    match call(name, params, engine, state, cfg) {
        Ok(value) => panic!("{name} unexpectedly succeeded: {value}"),
        Err(err) => {
            assert_eq!(
                err.code, code,
                "unexpected error code: {err}\ndetails={:?}",
                err.details
            );
            assert!(
                err.fix_hint.is_some(),
                "every CommandError must carry a fix_hint: {err}"
            );
            err
        }
    }
}

fn approx(actual: f64, expected: f64, eps: f64, what: &str) {
    assert!(
        (actual - expected).abs() <= eps,
        "{what}: expected {expected} +/- {eps}, got {actual}"
    );
}

/// The row of `name` in one frame of scene.object_inspect's evaluated rows.
fn obj<'a>(pose: &'a Value, name: &str) -> &'a Value {
    pose["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("{name} not evaluated: {pose}"))
}
fn num(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("expected number, got {value}"))
}

fn nums(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected array, got {value}"))
        .iter()
        .map(num)
        .collect()
}

fn digest(engine: &BlenderEngine) -> Value {
    serde_json::from_str(&engine.scene_state_digest_json().unwrap()).unwrap()
}

fn drivers_of<'a>(digest: &'a Value, object: &str) -> &'a Vec<Value> {
    digest["objects"][object]["drivers"]
        .as_array()
        .expect("object missing from digest")
}

#[cfg(feature = "script")]
fn fcurves_of<'a>(digest: &'a Value, object: &str) -> &'a Vec<Value> {
    digest["objects"][object]["fcurves"]
        .as_array()
        .expect("object missing from digest")
}

fn pose(
    engine: &BlenderEngine,
    state: &mut SessionState,
    cfg: &mut BaConfig,
    frame: f64,
    objects: &[&str],
) -> Value {
    let params = json!({"frames": [frame], "objects": objects});
    ok("scene.object_inspect", params, engine, state, cfg)["frames"][0].clone()
}

#[test]
fn rs09_rig_and_anim_in_process() {
    // No GPU init: RS-09 covers rigging/animation state only, never rendering.
    let engine = BlenderEngine::init_default(false).expect("ba_init failed");
    let mut state = SessionState::new("test-rs09");
    let mut cfg = BaConfig::default();
    engine.file_reset(320, 180, 4, 24).unwrap();

    // Every RS-09 rig command is registered in the shared handler registry.
    let registry = HandlerRegistry::new();
    let names = registry.names();
    for expected in ["rig.define_controls", "rig.drive", "rig.undrive"] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing handler {expected}"
        );
    }

    // ---- fixture: two cubes + empties, built with blender-sys primitives (no Python) ----
    const CUBE_VERTS: [f32; 24] = [
        -0.5, -0.5, -0.5, 0.5, -0.5, -0.5, 0.5, 0.5, -0.5, -0.5, 0.5, -0.5, -0.5, -0.5, 0.5, 0.5,
        -0.5, 0.5, 0.5, 0.5, 0.5, -0.5, 0.5, 0.5,
    ];
    const CUBE_FACE_VERTS: [i32; 24] = [
        0, 1, 2, 3, 4, 5, 6, 7, 0, 1, 5, 4, 1, 2, 6, 5, 2, 3, 7, 6, 3, 0, 4, 7,
    ];
    const CUBE_FACE_SIZES: [i32; 6] = [4, 4, 4, 4, 4, 4];
    for (name, location) in [("Cube", [0.0f32, 0.0, 0.0]), ("Ball", [2.0, 0.0, 0.0])] {
        engine
            .mesh_upload(name, &CUBE_VERTS, &CUBE_FACE_VERTS, &CUBE_FACE_SIZES, true)
            .unwrap();
        engine
            .object_transform(name, Some(location), None, None, false)
            .unwrap();
        engine.custom_prop_set_f64(name, "jaw_open", 0.0).unwrap();
    }
    for (name, location) in [
        ("Jaw", [0.0f32, 0.0, 0.0]),
        ("Jaw_Unsafe", [0.0, 0.0, 0.0]),
        ("Jaw_Undrive", [0.0, 0.0, 0.0]),
        ("Jaw_Expr", [0.0, 0.0, 0.0]),
        ("Driver_On_Prop", [0.0, 0.0, 0.0]),
        ("A", [0.5, 0.0, 0.0]),
        ("B", [1.0, 0.0, 0.0]),
        ("T", [0.0, 0.0, 0.0]),
    ] {
        engine.object_create("EMPTY", name).unwrap();
        engine
            .object_transform(name, Some(location), None, None, false)
            .unwrap();
    }
    engine
        .object_transform("B", None, Some([0.0, 0.0, 0.3]), None, false)
        .unwrap();

    // ================= rig.define_controls =================
    let t0 = Instant::now();
    let created = ok(
        "rig.define_controls",
        json!({
            "object": "Controls_Head",
            "create_empty_if_missing": true,
            "controls": [
                {
                    "name": "jaw_open",
                    "default": 0.0,
                    "min": -1.0,
                    "max": 1.0,
                    "soft_min": -0.5,
                    "soft_max": 0.5,
                    "description": "Jaw opening amount",
                    "subtype": "FACTOR",
                    "step": 0.01,
                    "precision": 3
                },
                {"name": "brow_raise", "default": 0.25, "min": 0.0, "max": 2.0}
            ]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let create_ms = t0.elapsed();
    assert_eq!(created["object"], "Controls_Head");
    assert_eq!(created["object_type"], "EMPTY");
    assert_eq!(created["created_object"], true);
    assert_eq!(created["created"], json!(["jaw_open", "brow_raise"]));
    assert_eq!(created["updated"], json!([]));
    let by_name: BTreeMap<&str, &Value> = created["controls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c))
        .collect();
    approx(num(&by_name["jaw_open"]["value"]), 0.0, 1e-9, "jaw value");
    approx(num(&by_name["jaw_open"]["min"]), -1.0, 1e-9, "jaw min");
    approx(num(&by_name["jaw_open"]["max"]), 1.0, 1e-9, "jaw max");
    approx(
        num(&by_name["jaw_open"]["soft_min"]),
        -0.5,
        1e-9,
        "jaw soft_min",
    );
    approx(
        num(&by_name["jaw_open"]["soft_max"]),
        0.5,
        1e-9,
        "jaw soft_max",
    );
    assert_eq!(by_name["jaw_open"]["description"], "Jaw opening amount");
    assert_eq!(by_name["jaw_open"]["subtype"], "FACTOR");
    approx(
        num(&by_name["brow_raise"]["value"]),
        0.25,
        1e-9,
        "brow value",
    );

    let digest_after = digest(&engine);
    approx(
        num(&digest_after["objects"]["Controls_Head"]["custom_props"]["jaw_open"]),
        0.0,
        1e-9,
        "digest jaw",
    );
    approx(
        num(&digest_after["objects"]["Controls_Head"]["custom_props"]["brow_raise"]),
        0.25,
        1e-9,
        "digest brow",
    );

    let t_update = Instant::now();
    let updated = ok(
        "rig.define_controls",
        json!({"object": "Controls_Head", "controls": [{"name": "jaw_open", "default": 0.4}]}),
        &engine,
        &mut state,
        &mut cfg,
    );
    let update_ms = t_update.elapsed();
    assert_eq!(updated["created_object"], false);
    assert_eq!(updated["created"], json!([]));
    assert_eq!(updated["updated"], json!(["jaw_open"]));
    approx(
        num(&updated["controls"][0]["value"]),
        0.4,
        1e-9,
        "updated jaw",
    );
    approx(
        num(&updated["controls"][0]["min"]),
        -1.0,
        1e-9,
        "metadata survives update",
    );
    assert_eq!(updated["controls"][0]["subtype"], "FACTOR");
    let digest_after = digest(&engine);
    approx(
        num(&digest_after["objects"]["Controls_Head"]["custom_props"]["jaw_open"]),
        0.4,
        1e-9,
        "updated digest jaw",
    );

    // define_controls errors
    expect_err(
        "rig.define_controls",
        json!({"object": "NoSuchObject", "controls": [{"name": "x", "default": 0.0}]}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::NotFound,
    );
    let bad_range = expect_err(
        "rig.define_controls",
        json!({
            "object": "Controls_Test",
            "create_empty_if_missing": true,
            "controls": [{"name": "bad", "default": 5.0, "min": 0.0, "max": 1.0}]
        }),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    assert!(
        bad_range.message.contains("default"),
        "{}",
        bad_range.message
    );
    expect_err(
        "rig.define_controls",
        json!({"object": "Controls_Test", "controls": [{"name": "not a name", "default": 0.0}]}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    expect_err(
        "rig.define_controls",
        json!({"object": "Controls_Test", "controls": [{"name": "_RNA_UI", "default": 0.0}]}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    let duplicate = expect_err(
        "rig.define_controls",
        json!({
            "object": "Controls_Dup",
            "create_empty_if_missing": true,
            "controls": [{"name": "same", "default": 0.0}, {"name": "same", "default": 1.0}]
        }),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    assert!(
        duplicate.message.contains("Duplicate"),
        "{}",
        duplicate.message
    );

    // ================= rig.drive: simple expression =================
    ok(
        "rig.define_controls",
        json!({
            "object": "Controls_Jaw",
            "create_empty_if_missing": true,
            "controls": [{"name": "jaw_open", "default": 0.0, "min": -1.0, "max": 1.0}]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let jaw_vars = json!([{
        "name": "jaw_open",
        "type": "SINGLE_PROP",
        "target": "Controls_Jaw",
        "data_path": "[\"jaw_open\"]"
    }]);
    let t0 = Instant::now();
    let driven = ok(
        "rig.drive",
        json!({
            "object": "Jaw",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "jaw_open * -0.45",
            "variables": jaw_vars
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let drive_us = t0.elapsed().as_micros();
    assert_eq!(driven["object"], "Jaw");
    assert_eq!(driven["data_path"], "rotation_euler");
    assert_eq!(driven["index"], 0);
    assert_eq!(driven["expression"], "jaw_open * -0.45");
    assert_eq!(driven["is_simple_expression"], true);
    assert_eq!(driven["is_valid"], true);
    assert_eq!(driven["variables_count"], 1);

    // Re-driving the same channel replaces the driver instead of stacking one.
    ok(
        "rig.drive",
        json!({
            "object": "Jaw",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "jaw_open * -0.45",
            "variables": jaw_vars
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let digest_after = digest(&engine);
    assert_eq!(drivers_of(&digest_after, "Jaw").len(), 1);
    assert_eq!(
        drivers_of(&digest_after, "Jaw")[0]["data_path"],
        "rotation_euler"
    );
    assert_eq!(drivers_of(&digest_after, "Jaw")[0]["index"], 0);
    assert_eq!(drivers_of(&digest_after, "Jaw")[0]["is_simple"], true);

    // Driving the control poses the driven object on depsgraph evaluation.
    ok(
        "rig.define_controls",
        json!({"object": "Controls_Jaw", "controls": [{"name": "jaw_open", "default": 1.0}]}),
        &engine,
        &mut state,
        &mut cfg,
    );
    engine.depsgraph_update().unwrap();
    let jaw_pose = pose(&engine, &mut state, &mut cfg, 1.0, &["Jaw"]);
    approx(
        num(&obj(&jaw_pose, "Jaw")["local_rotation_euler"][0]),
        -0.45,
        1e-3,
        "driven jaw",
    );

    // ================= rig.drive: unsafe expression guard =================
    ok(
        "rig.define_controls",
        json!({
            "object": "Controls_Unsafe",
            "create_empty_if_missing": true,
            "controls": [{"name": "placeholder", "default": 0.0}]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    for expression in ["__import__('os').getpid()", "[x for x in range(3)][0]"] {
        let unsafe_err = expect_err(
            "rig.drive",
            json!({
                "object": "Jaw_Unsafe",
                "data_path": "rotation_euler",
                "index": 0,
                "expression": expression
            }),
            &engine,
            &mut state,
            &mut cfg,
            ErrorCode::DriverUnsafe,
        );
        assert!(
            unsafe_err.message.contains("allow_python_expr"),
            "{}",
            unsafe_err.message
        );
        assert_eq!(
            unsafe_err.details.as_ref().unwrap()["is_simple_expression"],
            false
        );
    }
    let digest_unsafe = digest(&engine);
    assert!(drivers_of(&digest_unsafe, "Jaw_Unsafe").is_empty());

    let opted_in = ok(
        "rig.drive",
        json!({
            "object": "Jaw_Unsafe",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "__import__('os').getpid()",
            "allow_python_expr": true
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(opted_in["is_simple_expression"], false);
    // Kept, but reported: without auto-exec Blender blocks (and flags) the Python driver.
    assert_eq!(opted_in["is_valid"], false);
    assert_eq!(opted_in["python_blocked"], true);
    let digest_unsafe = digest(&engine);
    assert_eq!(drivers_of(&digest_unsafe, "Jaw_Unsafe").len(), 1);
    assert_eq!(
        drivers_of(&digest_unsafe, "Jaw_Unsafe")[0]["is_simple"],
        false
    );
    // The opted-in Python driver cannot evaluate without auto-exec; drop it again so
    // later depsgraph updates stay quiet (the .blend persistence path is covered above).
    let dropped_unsafe = ok(
        "rig.undrive",
        json!({"object": "Jaw_Unsafe", "all": true}),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(dropped_unsafe["remaining_count"], 0);

    // ================= rig.drive: expression length / validity =================
    let v_vars = json!([{
        "name": "v",
        "type": "SINGLE_PROP",
        "target": "Controls_Jaw",
        "data_path": "[\"jaw_open\"]"
    }]);
    // ChannelDriver.expression is char[256]: longer expressions would be truncated.
    let too_long = format!("v{}", " + v".repeat(70));
    assert_eq!(too_long.len(), 281);
    for allow in [false, true] {
        let err = expect_err(
            "rig.drive",
            json!({
                "object": "Jaw_Expr",
                "data_path": "location",
                "index": 0,
                "expression": too_long,
                "variables": v_vars,
                "allow_python_expr": allow
            }),
            &engine,
            &mut state,
            &mut cfg,
            ErrorCode::ValidationError,
        );
        assert!(
            err.message.contains("Jaw_Expr.location[0]"),
            "{}",
            err.message
        );
        assert!(err.message.contains("281 characters"), "{}", err.message);
        assert!(err.message.contains("255"), "{}", err.message);
        assert_eq!(err.details.as_ref().unwrap()["max_bytes"], 255);
    }
    // Syntax errors are reported as such (not as "unsafe"), with or without the opt-in.
    for allow in [false, true] {
        let err = expect_err(
            "rig.drive",
            json!({
                "object": "Jaw_Expr",
                "data_path": "location",
                "index": 0,
                "expression": "v * (2 +",
                "variables": v_vars,
                "allow_python_expr": allow
            }),
            &engine,
            &mut state,
            &mut cfg,
            ErrorCode::ValidationError,
        );
        assert!(
            err.message.contains("Jaw_Expr.location[0]"),
            "{}",
            err.message
        );
        assert!(err.message.contains("SyntaxError"), "{}", err.message);
    }
    assert!(drivers_of(&digest(&engine), "Jaw_Expr").is_empty());
    // A Python expression that compiles but fails to evaluate is removed and reported.
    let err = expect_err(
        "rig.drive",
        json!({
            "object": "Jaw_Expr",
            "data_path": "location",
            "index": 0,
            "expression": "v * undeclared_name",
            "variables": v_vars,
            "allow_python_expr": true
        }),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::BlenderError,
    );
    assert!(
        err.message.contains("Jaw_Expr.location[0]"),
        "{}",
        err.message
    );
    assert!(err.message.contains("undeclared_name"), "{}", err.message);
    assert!(drivers_of(&digest(&engine), "Jaw_Expr").is_empty());
    // A valid 200-character simple expression is accepted unchanged.
    let long_ok = format!("v{}", " + v".repeat(49));
    let long_ok = format!("{long_ok}{}", " ".repeat(200 - long_ok.len()));
    assert_eq!(long_ok.len(), 200);
    let accepted = ok(
        "rig.drive",
        json!({
            "object": "Jaw_Expr",
            "data_path": "location",
            "index": 0,
            "expression": long_ok,
            "variables": v_vars
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(accepted["is_simple_expression"], true);
    assert_eq!(accepted["is_valid"], true);
    let expr_drivers = digest(&engine);
    assert_eq!(drivers_of(&expr_drivers, "Jaw_Expr").len(), 1);
    assert_eq!(
        drivers_of(&expr_drivers, "Jaw_Expr")[0]["expression"]
            .as_str()
            .unwrap()
            .len(),
        200
    );
    // scene.validate flags an invalid driver created behind ba's back (python.exec).
    ok(
        "python.exec",
        json!({"code": "d = bpy.data.objects['Jaw_Expr'].driver_add('location', 1).driver\nd.type = 'SCRIPTED'\nd.expression = '1 +* 2'"}),
        &engine,
        &mut state,
        &mut cfg,
    );
    let report = ok("scene.validate", json!({}), &engine, &mut state, &mut cfg);
    let issues = report["issues"].as_array().unwrap();
    let invalid = issues
        .iter()
        .find(|i| i["code"] == "invalid_driver" && i["object"] == "Jaw_Expr")
        .unwrap_or_else(|| panic!("no invalid_driver issue: {report}"));
    assert!(
        invalid["message"]
            .as_str()
            .unwrap()
            .contains("Jaw_Expr.location[1]"),
        "{invalid}"
    );
    assert_eq!(report["ok"], false);
    let dropped_expr = ok(
        "rig.undrive",
        json!({"object": "Jaw_Expr", "all": true}),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(dropped_expr["remaining_count"], 0);

    // ================= rig.undrive =================
    ok(
        "rig.define_controls",
        json!({
            "object": "Controls_Undrive",
            "create_empty_if_missing": true,
            "controls": [{"name": "placeholder", "default": 0.0}]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    for index in 0..3 {
        ok(
            "rig.drive",
            json!({
                "object": "Jaw_Undrive",
                "data_path": "rotation_euler",
                "index": index,
                "expression": "v",
                "variables": [{
                    "name": "v",
                    "type": "SINGLE_PROP",
                    "target": "Controls_Undrive",
                    "data_path": "[\"placeholder\"]"
                }]
            }),
            &engine,
            &mut state,
            &mut cfg,
        );
    }
    let removed = ok(
        "rig.undrive",
        json!({"object": "Jaw_Undrive", "data_path": "rotation_euler", "index": 1}),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(
        removed["removed"],
        json!([{"data_path": "rotation_euler", "index": 1}])
    );
    assert_eq!(removed["removed_count"], 1);
    assert_eq!(removed["remaining_count"], 2);
    let digest_undrive = digest(&engine);
    let mut remaining: Vec<i64> = drivers_of(&digest_undrive, "Jaw_Undrive")
        .iter()
        .map(|d| d["index"].as_i64().unwrap())
        .collect();
    remaining.sort();
    assert_eq!(remaining, vec![0, 2]);

    let idempotent = ok(
        "rig.undrive",
        json!({"object": "Jaw_Undrive", "data_path": "rotation_euler", "index": 1}),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(idempotent["removed_count"], 0);
    assert_eq!(idempotent["remaining_count"], 2);

    let removed_all = ok(
        "rig.undrive",
        json!({"object": "Jaw_Undrive", "all": true}),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(removed_all["removed_count"], 2);
    assert_eq!(removed_all["remaining_count"], 0);
    assert!(drivers_of(&digest(&engine), "Jaw_Undrive").is_empty());

    expect_err(
        "rig.undrive",
        json!({"object": "Jaw_Undrive"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    expect_err(
        "rig.undrive",
        json!({"object": "NoSuchObject", "all": true}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::NotFound,
    );

    // ================= rig.drive: variable types =================
    let transforms = ok(
        "rig.drive",
        json!({
            "object": "T",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "lx",
            "variables": [{
                "name": "lx",
                "type": "TRANSFORMS",
                "target": "A",
                "transform_type": "LOC_X",
                "transform_space": "WORLD_SPACE"
            }]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(transforms["is_simple_expression"], true);
    assert_eq!(transforms["is_valid"], true);

    let loc_diff = ok(
        "rig.drive",
        json!({
            "object": "T",
            "data_path": "rotation_euler",
            "index": 1,
            "expression": "dx",
            "variables": [{
                "name": "dx",
                "type": "LOC_DIFF",
                "target": "A",
                "target2": "B",
                "transform_space": "WORLD_SPACE"
            }]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(loc_diff["is_simple_expression"], true);
    assert_eq!(loc_diff["is_valid"], true);

    let rot_diff = ok(
        "rig.drive",
        json!({
            "object": "T",
            "data_path": "rotation_euler",
            "index": 2,
            "expression": "rd",
            "variables": [{
                "name": "rd",
                "type": "ROTATION_DIFF",
                "target": "A",
                "target2": "B",
                "rotation_mode": "XYZ",
                "transform_space": "WORLD_SPACE"
            }]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(rot_diff["is_simple_expression"], true);
    assert_eq!(rot_diff["is_valid"], true);

    let t_pose = pose(&engine, &mut state, &mut cfg, 1.0, &["T"]);
    let t_rot = nums(&obj(&t_pose, "T")["local_rotation_euler"]);
    approx(t_rot[0], 0.5, 1e-3, "TRANSFORMS LOC_X");
    approx(t_rot[1].abs(), 0.5, 1e-3, "LOC_DIFF");
    approx(t_rot[2].abs(), 0.3, 1e-3, "ROTATION_DIFF");

    expect_err(
        "rig.drive",
        json!({
            "object": "T",
            "data_path": "location",
            "index": 0,
            "expression": "v",
            "variables": [{"name": "v", "type": "SINGLE_PROP", "target": "Ghost", "data_path": "location"}]
        }),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::NotFound,
    );
    let missing_second = expect_err(
        "rig.drive",
        json!({
            "object": "T",
            "data_path": "location",
            "index": 0,
            "expression": "dx",
            "variables": [{"name": "dx", "type": "LOC_DIFF", "target": "A"}]
        }),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    assert!(
        missing_second.message.contains("target2"),
        "{}",
        missing_second.message
    );

    // ================= rig.drive: validation errors =================
    let array_without_index = expect_err(
        "rig.drive",
        json!({"object": "T", "data_path": "location", "expression": "1.0"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    assert!(
        array_without_index.message.contains("index"),
        "{}",
        array_without_index.message
    );
    expect_err(
        "rig.drive",
        json!({"object": "T", "data_path": "no_such_property", "expression": "1.0"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    expect_err(
        "rig.drive",
        json!({"object": "T", "data_path": "name", "expression": "1.0"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    let dup_var = expect_err(
        "rig.drive",
        json!({
            "object": "T",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "v * 2.0",
            "variables": [
                {"name": "v", "type": "SINGLE_PROP", "target": "Controls_Unsafe", "data_path": "[\"placeholder\"]"},
                {"name": "v", "type": "SINGLE_PROP", "target": "Controls_Unsafe", "data_path": "[\"placeholder\"]"}
            ]
        }),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    assert!(dup_var.message.contains("Duplicate"), "{}", dup_var.message);

    // ================= rig.drive: custom-property scalar channel =================
    for name in ["Controls_Custom", "Driver_On_Prop"] {
        ok(
            "rig.define_controls",
            json!({
                "object": name,
                "create_empty_if_missing": true,
                "controls": [{"name": "placeholder", "default": 0.0}]
            }),
            &engine,
            &mut state,
            &mut cfg,
        );
    }
    let custom_drive = ok(
        "rig.drive",
        json!({
            "object": "Driver_On_Prop",
            "data_path": "[\"placeholder\"]",
            "expression": "v * 2.0",
            "variables": [{
                "name": "v",
                "type": "SINGLE_PROP",
                "target": "Controls_Custom",
                "data_path": "[\"placeholder\"]"
            }]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(custom_drive["index"], -1);
    assert_eq!(custom_drive["is_simple_expression"], true);
    assert_eq!(custom_drive["variables_count"], 1);
    ok(
        "rig.define_controls",
        json!({"object": "Controls_Custom", "controls": [{"name": "placeholder", "default": 0.75}]}),
        &engine,
        &mut state,
        &mut cfg,
    );
    engine.depsgraph_update().unwrap();
    let digest_custom = digest(&engine);
    let custom_drivers = drivers_of(&digest_custom, "Driver_On_Prop");
    assert_eq!(custom_drivers.len(), 1);
    assert_eq!(custom_drivers[0]["data_path"], "[\"placeholder\"]");
    assert_eq!(custom_drivers[0]["index"], 0);
    let prop_pose = pose(&engine, &mut state, &mut cfg, 1.0, &["Driver_On_Prop"]);
    approx(
        num(&obj(&prop_pose, "Driver_On_Prop")["custom_props"]["placeholder"]),
        1.5,
        1e-3,
        "driven custom property",
    );

    // ================= scene.object_inspect rows: frames, restore, errors =================
    // The per-frame rows need animation, so the keys come from the bpy binding.
    #[cfg(feature = "script")]
    {
        ok(
            "script.run",
            key_two("Ball", "location", 0, [(1.0, 0.0), (11.0, 5.0)]),
            &engine,
            &mut state,
            &mut cfg,
        );
        engine.scene_set_frame(6).unwrap();
        let rows = ok(
            "scene.object_inspect",
            json!({"objects": ["Ball"], "frames": [1, 3.5, 11]}),
            &engine,
            &mut state,
            &mut cfg,
        );
        let frames: Vec<&Value> = rows["frames"].as_array().unwrap().iter().collect();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["frame"], 1);
        assert_eq!(frames[1]["frame"], 3.5);
        for (frame, x) in frames.iter().zip([0.0, 1.25, 5.0]) {
            approx(
                num(&obj(frame, "Ball")["local_location"][0]),
                x,
                1e-4,
                "ball x per frame",
            );
        }
        // The scene stays on its frame; no frame means the current frame (6).
        let current = ok(
            "scene.object_inspect",
            json!({"objects": ["Ball"]}),
            &engine,
            &mut state,
            &mut cfg,
        );
        approx(
            num(&current["frames"][0]["frame"]),
            6.0,
            1e-9,
            "default frame",
        );
        approx(
            num(&obj(&current["frames"][0], "Ball")["local_location"][0]),
            2.5,
            1e-4,
            "ball x at the current frame",
        );
    }
    expect_err(
        "scene.object_inspect",
        json!({"frames": [3], "objects": ["MissingObject"]}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::NotFound,
    );

    // ================= layered action survives save/open =================
    // A custom property keyed through the bpy binding lands in a layered action.
    #[cfg(feature = "script")]
    ok(
        "script.run",
        key_two("Cube", "[\"jaw_open\"]", 0, [(1.0, 0.0), (11.0, 1.0)]),
        &engine,
        &mut state,
        &mut cfg,
    );
    let tmp_dir = std::path::PathBuf::from("/tmp/opencode");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let blend = tmp_dir.join(format!("ba_rs09_anim_{}.blend", std::process::id()));
    engine.file_save(&blend, false, false).unwrap();
    let reopened = engine.file_open(&blend, false).unwrap();
    assert!(
        reopened >= 2,
        "expected the animated fixture objects to survive save/open"
    );
    #[cfg(feature = "script")]
    {
        let saved_digest = digest(&engine);
        assert!(
            fcurves_of(&saved_digest, "Cube")
                .iter()
                .any(|fc| fc["data_path"] == "[\"jaw_open\"]" && fc["keys"].as_i64().unwrap() >= 2),
            "layered fcurves missing after reopen: {}",
            saved_digest["objects"]["Cube"]["fcurves"]
        );
    }
    let _ = std::fs::remove_file(&blend);

    // ================= numbers on an external scene (optional, BA_TEST_SCENE) =================
    let scene = std::env::var_os("BA_TEST_SCENE").map(std::path::PathBuf::from);
    let mut scene_pose_ms = None;
    if let Some(scene) = scene.filter(|p| p.is_file()) {
        let count = engine.file_open(&scene, false).unwrap();
        let scene_digest = digest(&engine);
        let object_count = scene_digest["objects"].as_object().unwrap().len();
        assert_eq!(count as usize, object_count);
        let t0 = Instant::now();
        let scene_pose = pose(&engine, &mut state, &mut cfg, 1.0, &[]);
        scene_pose_ms = Some(t0.elapsed());
        assert_eq!(
            scene_pose["objects"].as_array().unwrap().len(),
            object_count
        );
        let drivers: usize = scene_digest["objects"]
            .as_object()
            .unwrap()
            .values()
            .map(|o| o["drivers"].as_array().map(|a| a.len()).unwrap_or(0))
            .sum();
        let fcurves: usize = scene_digest["objects"]
            .as_object()
            .unwrap()
            .values()
            .map(|o| o["fcurves"].as_array().map(|a| a.len()).unwrap_or(0))
            .sum();
        eprintln!(
            "RS09 BA_TEST_SCENE: objects={object_count} drivers={drivers} fcurves={fcurves} pose_eval_all={:?}",
            scene_pose_ms.unwrap()
        );
    }

    eprintln!(
        "RS09 timings: define_controls(create,2)={create_ms:?} define_controls(update,1)={update_ms:?} drive={drive_us}us pose_eval_test_scene={scene_pose_ms:?}"
    );
}
