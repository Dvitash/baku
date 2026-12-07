//! RS-09 integration tests: rig controls/drivers and animation handlers.
//!
//! Blender may only be initialised once per process, so every in-process case lives
//! in this single `#[test]` (file_reset between sub-cases). Run with:
//!   cargo test -p ba-commands --test rs09_rig_anim -- --test-threads=1

use ba_commands::handlers::{anim, python, rig, scene};
use ba_commands::{CommandContext, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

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
        "anim.keyframe" => anim::handle_keyframe(&mut ctx, &params),
        "anim.fmodifier" => anim::handle_fmodifier(&mut ctx, &params),
        "anim.pose_eval" => anim::handle_pose_eval(&mut ctx, &params),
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

/// The row of `name` in an anim.pose_eval objects list.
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
    keep: bool,
) -> Value {
    let mut params = json!({"frame": frame, "keep_frame": keep});
    if !objects.is_empty() {
        params["objects"] = json!(objects);
    }
    ok("anim.pose_eval", params, engine, state, cfg)
}

fn local_rot_z(pose: &Value, object: &str) -> f64 {
    num(&obj(pose, object)["local_rotation_euler"][2])
}

fn local_loc_z(pose: &Value, object: &str) -> f64 {
    num(&obj(pose, object)["local_location"][2])
}

#[test]
fn rs09_rig_and_anim_in_process() {
    // No GPU init: RS-09 covers rigging/animation state only, never rendering.
    let engine = BlenderEngine::init_default(false).expect("ba_init failed");
    let mut state = SessionState::new("test-rs09");
    let mut cfg = BaConfig::default();
    engine.file_reset(320, 180, 4, 24).unwrap();

    // All six RS-09 commands are registered in the shared handler registry.
    let registry = HandlerRegistry::new();
    let names = registry.names();
    for expected in [
        "rig.define_controls",
        "rig.drive",
        "rig.undrive",
        "anim.keyframe",
        "anim.fmodifier",
        "anim.pose_eval",
    ] {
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
    let jaw_pose = pose(&engine, &mut state, &mut cfg, 1.0, &["Jaw"], false);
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

    let t_pose = pose(&engine, &mut state, &mut cfg, 1.0, &["T"], false);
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
    let prop_pose = pose(
        &engine,
        &mut state,
        &mut cfg,
        1.0,
        &["Driver_On_Prop"],
        false,
    );
    approx(
        num(&obj(&prop_pose, "Driver_On_Prop")["custom_props"]["placeholder"]),
        1.5,
        1e-3,
        "driven custom property",
    );

    // ================= anim.keyframe: transform + custom property =================
    let t0 = Instant::now();
    let kf = ok(
        "anim.keyframe",
        json!({
            "object": "Cube",
            "data_path": "location",
            "index": 2,
            "keys": [[1, 0.0, "LINEAR"], [11, 2.0, "LINEAR"]]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let keyframe_ms = t0.elapsed();
    assert_eq!(kf["keys_inserted"], 2);
    assert_eq!(
        (num(&kf["frame_start"]), num(&kf["frame_end"])),
        (1.0, 11.0)
    );
    assert_eq!(kf["stepped"], false);
    assert_eq!(kf["objects"][0]["name"], "Cube");
    assert_eq!(kf["objects"][0]["layered_action"], true);
    assert!(
        kf["objects"][0]["fcurves"]
            .as_array()
            .unwrap()
            .iter()
            .any(|fc| {
                fc["data_path"] == "location" && fc["index"] == 2 && fc["keyframe_count"] == 2
            }),
        "{}",
        kf["objects"][0]["fcurves"]
    );

    let custom_kf = ok(
        "anim.keyframe",
        json!({
            "object": "Cube",
            "data_path": "[\"jaw_open\"]",
            "keys": [[1, 0.0, "LINEAR"], [11, 1.0, "LINEAR"]]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(custom_kf["keys_inserted"], 2);
    // Default returns ONLY the fcurves touched by this call (not prior 'location' fcurves).
    let touched_fcs = custom_kf["objects"][0]["fcurves"].as_array().unwrap();
    assert_eq!(
        touched_fcs.len(),
        1,
        "anim.keyframe must return only touched fcurves by default: {touched_fcs:?}"
    );
    assert_eq!(touched_fcs[0]["data_path"], "[\"jaw_open\"]");

    // Opt-in include_all_fcurves=true returns every fcurve on the object's action.
    let all_kf = ok(
        "anim.keyframe",
        json!({
            "object": "Cube",
            "data_path": "[\"jaw_open\"]",
            "keys": [[1, 0.0, "LINEAR"], [11, 1.0, "LINEAR"]],
            "include_all_fcurves": true
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let all_fcs = all_kf["objects"][0]["fcurves"].as_array().unwrap();
    assert!(
        all_fcs.len() >= 2
            && all_fcs.iter().any(|fc| fc["data_path"] == "location")
            && all_fcs.iter().any(|fc| fc["data_path"] == "[\"jaw_open\"]"),
        "include_all_fcurves=true must return all fcurves on the object: {all_fcs:?}"
    );

    let mid = pose(&engine, &mut state, &mut cfg, 6.0, &["Cube"], false);
    let cube = &obj(&mid, "Cube");
    approx(num(&cube["location"][2]), 1.0, 1e-4, "cube world z at 6");
    approx(
        num(&cube["local_location"][2]),
        1.0,
        1e-4,
        "cube local z at 6",
    );
    approx(
        num(&cube["custom_props"]["jaw_open"]),
        0.5,
        1e-4,
        "cube jaw at 6",
    );
    let bbox = &cube["world_bbox"];
    let dims = nums(&bbox["dimensions"]);
    approx(dims[0], 1.0, 1e-4, "bbox x");
    approx(dims[1], 1.0, 1e-4, "bbox y");
    approx(dims[2], 1.0, 1e-4, "bbox z");
    assert_eq!(mid["restored_frame"], mid["previous_frame"]);

    let start = pose(&engine, &mut state, &mut cfg, 1.0, &["Cube"], false);
    approx(
        num(&obj(&start, "Cube")["location"][2]),
        0.0,
        1e-5,
        "cube z at 1",
    );
    approx(
        num(&obj(&start, "Cube")["custom_props"]["jaw_open"]),
        0.0,
        1e-5,
        "cube jaw at 1",
    );

    // ================= anim.keyframe: CONSTANT + stepped-on-2s =================
    let constant = ok(
        "anim.keyframe",
        json!({
            "object": "Ball",
            "data_path": "rotation_euler",
            "index": 2,
            "keys": [[1, 0.0, "CONSTANT"], [11, 1.0, "CONSTANT"]]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(constant["keys_inserted"], 2);
    for (frame, expected) in [
        (1.0, 0.0),
        (5.0, 0.0),
        (10.0, 0.0),
        (11.0, 1.0),
        (20.0, 1.0),
    ] {
        let p = pose(&engine, &mut state, &mut cfg, frame, &["Ball"], false);
        approx(local_rot_z(&p, "Ball"), expected, 1e-5, "CONSTANT ball");
    }

    let stepped = ok(
        "anim.keyframe",
        json!({
            "object": "Ball",
            "data_path": "location",
            "index": 2,
            "keys": [[1, 0.0, "LINEAR"], [11, 10.0, "LINEAR"]],
            "frame_step": 2
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(stepped["stepped"], true);
    approx(num(&stepped["frame_step"]), 2.0, 1e-9, "stepped frame step");
    approx(
        num(&stepped["frame_offset"]),
        1.0,
        1e-9,
        "default frame offset",
    );
    assert!(stepped.get("warnings").is_none(), "{stepped}");
    let stepped_fc = stepped["objects"][0]["fcurves"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fc| fc["data_path"] == "location" && fc["index"] == 2)
        .expect("stepped fcurve");
    let modifier = &stepped_fc["modifiers"][0];
    assert_eq!(modifier["type"], "STEPPED");
    approx(
        num(&modifier["props"]["frame_step"]),
        2.0,
        1e-9,
        "STEPPED frame_step",
    );
    approx(
        num(&modifier["props"]["frame_offset"]),
        1.0,
        1e-9,
        "STEPPED frame_offset",
    );

    let mut values = Vec::new();
    for frame in 1..=7 {
        let p = pose(
            &engine,
            &mut state,
            &mut cfg,
            frame as f64,
            &["Ball"],
            false,
        );
        values.push(local_loc_z(&p, "Ball"));
    }
    approx(values[0], 0.0, 1e-5, "step f1");
    approx(values[1], 0.0, 1e-5, "step f2");
    approx(values[2], 2.0, 1e-4, "step f3");
    approx(values[2], values[3], 1e-5, "step f3==f4");
    approx(values[4], 4.0, 1e-4, "step f5");
    approx(values[4], values[5], 1e-5, "step f5==f6");

    // Deprecated alias: stepped_on_2s still means frame_step 2, with a warning.
    engine.object_create("EMPTY", "Alias_Test").unwrap();
    let alias = ok(
        "anim.keyframe",
        json!({
            "object": "Alias_Test",
            "data_path": "location",
            "index": 2,
            "keys": [[1, 0.0], [11, 1.0]],
            "stepped_on_2s": true
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(alias["stepped"], true);
    approx(num(&alias["frame_step"]), 2.0, 1e-9, "alias frame step");
    assert!(
        alias["warnings"][0]
            .as_str()
            .is_some_and(|w| w.contains("frame_step")),
        "{alias}"
    );

    // Default interpolation is BEZIER (eased), and explicit frame_step implies stepping.
    engine.object_create("EMPTY", "Bezier_Test").unwrap();
    let bezier = ok(
        "anim.keyframe",
        json!({
            "object": "Bezier_Test",
            "data_path": "location",
            "index": 2,
            "keys": [[1, 0.0], [11, 1.0]]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(bezier["keys_inserted"], 2);
    assert_eq!(bezier["stepped"], false);
    let bez_mid = pose(&engine, &mut state, &mut cfg, 6.0, &["Bezier_Test"], false);
    approx(
        local_loc_z(&bez_mid, "Bezier_Test"),
        0.5,
        1e-3,
        "BEZIER midpoint",
    );
    let bez_early = pose(&engine, &mut state, &mut cfg, 2.0, &["Bezier_Test"], false);
    assert!(
        local_loc_z(&bez_early, "Bezier_Test") < 0.05,
        "BEZIER should ease out of the first key (linear would be 0.1)"
    );

    let explicit_step = ok(
        "anim.keyframe",
        json!({
            "object": "Bezier_Test",
            "data_path": "location",
            "index": 0,
            "keys": [[1, 0.0], [11, 1.0]],
            "frame_step": 3,
            "frame_offset": 0
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(explicit_step["stepped"], true);
    approx(
        num(&explicit_step["frame_step"]),
        3.0,
        1e-9,
        "explicit step",
    );
    let explicit_fc = explicit_step["objects"][0]["fcurves"]
        .as_array()
        .unwrap()
        .iter()
        .find(|fc| fc["data_path"] == "location" && fc["index"] == 0)
        .expect("explicit-step fcurve");
    let explicit_mod = &explicit_fc["modifiers"][0];
    assert_eq!(explicit_mod["type"], "STEPPED");
    approx(
        num(&explicit_mod["props"]["frame_step"]),
        3.0,
        1e-9,
        "explicit step prop",
    );
    approx(
        num(&explicit_mod["props"]["frame_offset"]),
        0.0,
        1e-9,
        "explicit offset prop",
    );

    // ================= anim.fmodifier =================
    let added = ok(
        "anim.fmodifier",
        json!({
            "object": "Cube",
            "action": "add",
            "type": "NOISE",
            "data_path": "location",
            "index": 2,
            "props": {"strength": 0.3, "scale": 8.0}
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(added["count"], 1);
    assert_eq!(added["fcurves"][0]["modifiers"][0]["type"], "NOISE");
    approx(
        num(&added["fcurves"][0]["modifiers"][0]["props"]["strength"]),
        0.3,
        1e-6,
        "noise strength",
    );
    approx(
        num(&added["fcurves"][0]["modifiers"][0]["props"]["scale"]),
        8.0,
        1e-6,
        "noise scale",
    );

    let listed = ok(
        "anim.fmodifier",
        json!({"object": "Cube", "action": "list", "data_path": "location", "index": 2, "type": "NOISE"}),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(listed["count"], 1);
    assert!(
        listed["fcurves"][0]["modifiers"][0]["name"]
            .as_str()
            .unwrap()
            .starts_with("Noise")
    );

    let cleared = ok(
        "anim.fmodifier",
        json!({"object": "Cube", "action": "clear", "data_path": "location", "index": 2, "type": "NOISE"}),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(cleared["removed"], 1);
    assert_eq!(cleared["count"], 1);
    let empty = ok(
        "anim.fmodifier",
        json!({"object": "Cube", "action": "list", "data_path": "location", "index": 2, "type": "NOISE"}),
        &engine,
        &mut state,
        &mut cfg,
    );
    assert_eq!(empty["fcurves"][0]["modifiers"], json!([]));

    let stepped_mod = ok(
        "anim.fmodifier",
        json!({
            "object": "Cube",
            "action": "add",
            "type": "STEPPED",
            "data_path": "location",
            "index": 2,
            "props": {"frame_step": 3, "frame_offset": 1}
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let stepped_info = &stepped_mod["fcurves"][0]["modifiers"][0];
    assert_eq!(stepped_info["type"], "STEPPED");
    approx(
        num(&stepped_info["props"]["frame_step"]),
        3.0,
        1e-9,
        "fmodifier step 3",
    );
    approx(
        num(&stepped_info["props"]["frame_offset"]),
        1.0,
        1e-9,
        "fmodifier offset 1",
    );

    expect_err(
        "anim.fmodifier",
        json!({"object": "Cube", "action": "add", "type": "NOISE", "data_path": "scale"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::NotFound,
    );
    expect_err(
        "anim.fmodifier",
        json!({"object": "Nope", "action": "list"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::NotFound,
    );
    expect_err(
        "anim.fmodifier",
        json!({"object": "Cube", "action": "add", "type": "BOGUS"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    expect_err(
        "anim.fmodifier",
        json!({"object": "Cube", "action": "add", "type": "NOISE", "props": {"bogus_prop": 1}}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );

    // Fresh fixture semantics: strip leftover modifiers before the batch case.
    for object in ["Cube", "Ball"] {
        let cleared_all = ok(
            "anim.fmodifier",
            json!({"object": object, "action": "clear"}),
            &engine,
            &mut state,
            &mut cfg,
        );
        assert!(cleared_all["removed"].as_i64().unwrap() >= 1, "{object}");
    }

    // ================= anim.keyframe: batch =================
    let t0 = Instant::now();
    let batch = ok(
        "anim.keyframe",
        json!({
            "batch": {
                "Cube": {
                    "location": [[1, [0.0, 0.0, 0.0]], [11, [0.0, 0.0, 3.0]]],
                    "[\"jaw_open\"]": [[1, 0.0], [11, 1.0]]
                },
                "Ball": {
                    "rotation_euler": {
                        "keys": [[1, [0.0, 0.0, 0.0]], [11, [0.0, 0.0, 1.0]]],
                        "interpolation": "LINEAR"
                    },
                    "location": {"keys": [[1, 4.0], [11, 6.0]], "index": 2}
                }
            },
            "interpolation": "LINEAR"
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let batch_ms = t0.elapsed();
    assert_eq!(batch["keys_inserted"], 16);
    assert_eq!(
        (num(&batch["frame_start"]), num(&batch["frame_end"])),
        (1.0, 11.0)
    );
    let batch_names: BTreeSet<&str> = batch["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(batch_names, BTreeSet::from(["Cube", "Ball"]));

    let batch_pose = pose(&engine, &mut state, &mut cfg, 6.0, &["Cube", "Ball"], false);
    assert_eq!(batch_pose["count"], 2);
    approx(
        num(&obj(&batch_pose, "Cube")["local_location"][2]),
        1.5,
        1e-4,
        "batch cube z",
    );
    approx(
        num(&obj(&batch_pose, "Cube")["custom_props"]["jaw_open"]),
        0.5,
        1e-4,
        "batch jaw",
    );
    approx(
        local_rot_z(&batch_pose, "Ball"),
        0.5,
        1e-4,
        "batch ball rot",
    );
    approx(
        num(&obj(&batch_pose, "Ball")["local_location"][2]),
        5.0,
        1e-4,
        "batch ball z",
    );

    // ================= anim.pose_eval: keep_frame + errors =================
    ok(
        "anim.keyframe",
        json!({
            "object": "Ball",
            "data_path": "location",
            "index": 0,
            "keys": [[1, 0.0, "LINEAR"], [11, 5.0, "LINEAR"]]
        }),
        &engine,
        &mut state,
        &mut cfg,
    );
    let kept = pose(&engine, &mut state, &mut cfg, 6.0, &["Ball"], true);
    assert_eq!(kept["keep_frame"], true);
    assert_eq!(kept["restored_frame"], Value::Null);
    approx(
        num(&obj(&kept, "Ball")["local_location"][0]),
        2.5,
        1e-4,
        "kept ball x",
    );
    let again = ok(
        "anim.pose_eval",
        json!({"frame": 6, "objects": ["Ball"], "keep_frame": true}),
        &engine,
        &mut state,
        &mut cfg,
    );
    approx(
        num(&again["previous_frame"]),
        6.0,
        1e-9,
        "keep_frame previous",
    );
    approx(
        num(&obj(&again, "Ball")["local_location"][0]),
        2.5,
        1e-4,
        "kept ball x again",
    );

    let restored = pose(&engine, &mut state, &mut cfg, 11.0, &["Ball"], false);
    approx(
        num(&restored["restored_frame"]),
        6.0,
        1e-9,
        "restored frame",
    );
    let at_six = pose(&engine, &mut state, &mut cfg, 6.0, &["Ball"], false);
    approx(
        num(&obj(&at_six, "Ball")["local_location"][0]),
        2.5,
        1e-4,
        "ball x after restore",
    );
    // No frame: the scene's current frame (6, kept above), like scene.object_inspect.
    let current = ok(
        "anim.pose_eval",
        json!({"objects": ["Ball"]}),
        &engine,
        &mut state,
        &mut cfg,
    );
    approx(num(&current["frame"]), 6.0, 1e-9, "default frame");
    approx(
        num(&obj(&current, "Ball")["local_location"][0]),
        2.5,
        1e-4,
        "ball x at the current frame",
    );

    expect_err(
        "anim.pose_eval",
        json!({"frame": 3, "objects": ["MissingObject"]}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::NotFound,
    );

    // ================= anim.keyframe: validation errors =================
    expect_err(
        "anim.keyframe",
        json!({"object": "Cube"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    expect_err(
        "anim.keyframe",
        json!({"object": "Cube", "data_path": "location", "keys": [[1, 0.0]], "interpolation": "WONKY"}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    expect_err(
        "anim.keyframe",
        json!({"object": "Cube", "data_path": "[\"jaw_open\"]", "index": 2, "keys": [[1, 0.5]]}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    expect_err(
        "anim.keyframe",
        json!({"object": "Missing", "data_path": "location", "keys": [[1, 0.0]]}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::NotFound,
    );
    expect_err(
        "anim.keyframe",
        json!({"object": "Cube", "data_path": "location", "keys": []}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );
    expect_err(
        "anim.keyframe",
        json!({"object": "Cube", "data_path": "location", "keys": [[1]]}),
        &engine,
        &mut state,
        &mut cfg,
        ErrorCode::ValidationError,
    );

    // ================= layered action survives save/open =================
    let tmp_dir = std::path::PathBuf::from("/tmp/opencode");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let blend = tmp_dir.join(format!("ba_rs09_anim_{}.blend", std::process::id()));
    engine.file_save(&blend, false, false).unwrap();
    let reopened = engine.file_open(&blend, false).unwrap();
    assert!(
        reopened >= 2,
        "expected the animated fixture objects to survive save/open"
    );
    let saved_digest = digest(&engine);
    assert!(
        fcurves_of(&saved_digest, "Cube")
            .iter()
            .any(|fc| fc["data_path"] == "[\"jaw_open\"]" && fc["keys"].as_i64().unwrap() >= 2),
        "layered fcurves missing after reopen: {}",
        saved_digest["objects"]["Cube"]["fcurves"]
    );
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
        let scene_pose = pose(&engine, &mut state, &mut cfg, 1.0, &[], false);
        scene_pose_ms = Some(t0.elapsed());
        assert_eq!(scene_pose["count"].as_u64().unwrap() as usize, object_count);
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
        "RS09 timings: define_controls(create,2)={create_ms:?} define_controls(update,1)={update_ms:?} drive={drive_us}us keyframe(2 keys)={keyframe_ms:?} batch(16 keys)={batch_ms:?} pose_eval_test_scene={scene_pose_ms:?}"
    );
}
