//! Rigging handlers: typed custom-property controls and guarded drivers.
//!
//! All validation, decision logic, error mapping and result shaping is pure Rust.
//! Blender-side execution that has no C ABI primitive yet is isolated behind one
//! adapter function per operation (the `exec_*` functions below); each adapter is
//! tagged SHIM_TODO + TEMP_PY_ADAPTER so the lead can replace it with the C call
//! and delete the matching Python constant. No handler calls Python directly.
//
// SHIM_TODO(ba_rig_control_inspect_json: int32_t ba_rig_control_inspect_json(const char *payload_json, char **out_json));
// SHIM_TODO(ba_rig_control_define_json:  int32_t ba_rig_control_define_json(const char *payload_json, char **out_json));
// SHIM_TODO(ba_rig_driver_check_json:    int32_t ba_rig_driver_check_json(const char *payload_json, char **out_json));
// SHIM_TODO(ba_rig_driver_set_json:      int32_t ba_rig_driver_set_json(const char *payload_json, char **out_json));
// SHIM_TODO(ba_rig_driver_remove_json:   int32_t ba_rig_driver_remove_json(const char *payload_json, char **out_json));

use crate::handlers::python::shim_value;
use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

const DRIVER_UNSAFE_HINT: &str = "Rewrite the expression using only arithmetic (+ - * / % **), \
comparisons, if/else, math functions and declared driver variables (e.g. 'jaw_open * -0.45'), \
or pass allow_python_expr=true to opt in to unsafe Python expressions, which require Python \
auto-execution when the .blend is loaded.";

/// `ChannelDriver.expression` is `char[256]`: 255 bytes plus the terminating NUL. Longer
/// expressions are silently truncated by Blender and usually become a SyntaxError.
const DRIVER_EXPRESSION_MAX_BYTES: usize = 255;

const DRIVER_EXPRESSION_LIMIT_HINT: &str = "Shorten the expression: move repeated sub-terms into \
driver variables or intermediate custom properties (each driven by its own driver), or split the \
logic across several drivers.";

const DRIVER_INVALID_HINT: &str = "Fix the expression: it must be a valid Python expression that \
only uses declared driver variables, math functions and the driver namespace. The driver was not \
kept.";

/// Compiles a driver expression with Blender's Python and lists bare names that are neither
/// declared variables nor in the driver namespace / builtins (a likely NameError).
const DRIVER_EXPR_CHECK_PY: &str = r#"import ast as _ast, builtins as _builtins
_expr = params['expression']
try:
    compile(_expr, '<driver expression>', 'eval')
    _names = {n.id for n in _ast.walk(_ast.parse(_expr, mode='eval')) if isinstance(n, _ast.Name)}
    _known = set(params['variables']) | set(bpy.app.driver_namespace) | set(dir(_builtins)) | {'frame', 'self', 'depsgraph'}
    result = {'compile_error': None, 'unknown_names': sorted(_names - _known)}
except SyntaxError as _e:
    _where = ' (column %d)' % _e.offset if _e.offset else ''
    result = {'compile_error': 'SyntaxError: %s%s' % (_e.msg, _where), 'unknown_names': []}
result['autoexec'] = bool(bpy.app.autoexec)
"#;

/// Outcome of [`check_expression_python`].
struct ExprCheck {
    compile_error: Option<String>,
    /// Bare names that are not declared variables, driver-namespace entries or builtins.
    unknown_names: Vec<String>,
    /// Python auto-execution enabled (otherwise Blender restricts Python drivers).
    autoexec: bool,
}

const UI_NUMERIC_KEYS: [&str; 6] = ["min", "max", "soft_min", "soft_max", "step", "precision"];

const DRIVER_VAR_TYPES: [&str; 4] = ["SINGLE_PROP", "TRANSFORMS", "LOC_DIFF", "ROTATION_DIFF"];
const TRANSFORM_TYPES: [&str; 11] = [
    "LOC_X",
    "LOC_Y",
    "LOC_Z",
    "ROT_X",
    "ROT_Y",
    "ROT_Z",
    "ROT_W",
    "SCALE_X",
    "SCALE_Y",
    "SCALE_Z",
    "SCALE_AVG",
];
const TRANSFORM_SPACES: [&str; 2] = ["WORLD_SPACE", "LOCAL_SPACE"];
const ROTATION_MODES: [&str; 8] = [
    "AUTO",
    "XYZ",
    "XZY",
    "YXZ",
    "YZX",
    "ZXY",
    "ZYX",
    "QUATERNION",
];

fn scene_objects_list(engine: &BlenderEngine) -> Result<Vec<String>, CommandError> {
    let raw = engine.scene_state_digest_json().map_err(map_shim_err)?;
    let val: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    let mut names: Vec<String> = val
        .get("objects")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    Ok(names)
}

fn exec_control_inspect(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let object = payload.get("object").and_then(Value::as_str).unwrap_or("");
    let names: Vec<String> = payload
        .get("names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let available = scene_objects_list(engine)?;
    if !available.iter().any(|n| n == object) {
        return Ok(json!({
            "exists": false,
            "available": available.into_iter().take(50).collect::<Vec<_>>(),
            "controls": {},
        }));
    }
    let raw = engine
        .custom_props_op_json("inspect", object, "{}")
        .map_err(map_shim_err)?;
    let existing: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    let mut controls = Map::new();
    for name in &names {
        if let Some(info) = existing.get(name) {
            controls.insert(
                name.clone(),
                json!({
                    "is_new": false,
                    "value": info.get("value").cloned().unwrap_or(Value::Null),
                }),
            );
        } else {
            controls.insert(name.clone(), json!({"is_new": true, "value": Value::Null}));
        }
    }
    Ok(json!({
        "exists": true,
        "available": available.into_iter().take(50).collect::<Vec<_>>(),
        "controls": Value::Object(controls),
    }))
}

fn exec_control_define(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let object = payload.get("object").and_then(Value::as_str).unwrap_or("");
    let create_empty = payload
        .get("create_empty_if_missing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let available = scene_objects_list(engine)?;
    let mut created_object = false;
    let mut actual_name = object.to_string();
    if !available.iter().any(|n| n == object) {
        if !create_empty {
            return Err(object_not_found(
                object,
                &json!(available),
                "Pass create_empty_if_missing=true.",
            ));
        }
        actual_name = engine
            .object_create("EMPTY", object)
            .map_err(map_shim_err)?;
        created_object = true;
    }
    let plan = payload
        .get("controls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut apply_map = Map::new();
    for item in &plan {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let mut spec = Map::new();
        if item
            .get("set_value")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            spec.insert(
                "default".into(),
                item.get("value").cloned().unwrap_or(json!(0.0)),
            );
        } else if let Some(v) = item.get("value")
            && !v.is_null()
        {
            spec.insert("default".into(), v.clone());
        }
        for key in [
            "min",
            "max",
            "soft_min",
            "soft_max",
            "step",
            "precision",
            "description",
            "subtype",
        ] {
            if let Some(v) = item.get(key) {
                spec.insert(key.into(), v.clone());
            }
        }
        apply_map.insert(name.to_string(), Value::Object(spec));
    }
    engine
        .custom_props_op_json("apply", &actual_name, &Value::Object(apply_map).to_string())
        .map_err(map_shim_err)?;

    let raw = engine
        .custom_props_op_json("inspect", &actual_name, "{}")
        .map_err(map_shim_err)?;
    let inspected: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    let obj_type = engine
        .rna_get_json(&format!("objects[\"{actual_name}\"].type"))
        .ok()
        .and_then(|s| serde_json::from_str::<String>(&s).ok())
        .unwrap_or_else(|| "EMPTY".to_string());
    let mut snapshots = Vec::new();
    for item in &plan {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let info = inspected.get(name).cloned().unwrap_or(json!({}));
        let mut snap = info.as_object().cloned().unwrap_or_default();
        snap.insert("name".into(), json!(name));
        snapshots.push(Value::Object(snap));
    }
    Ok(json!({
        "object": actual_name,
        "object_type": obj_type,
        "created_object": created_object,
        "controls": snapshots,
    }))
}

fn exec_driver_check(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let exists = |name: &str| super::scene::object_type(engine, name).is_some();
    let object = payload.get("object").and_then(Value::as_str).unwrap_or("");
    let object_exists = exists(object);
    let mut missing = Vec::new();
    if let Some(vars) = payload.get("variables").and_then(Value::as_array) {
        for v in vars {
            let vname = v.get("name").and_then(Value::as_str).unwrap_or("?");
            if let Some(t) = v.get("target").and_then(Value::as_str)
                && !exists(t)
            {
                missing.push(json!({"variable": vname, "field": "target", "object": t}));
            }
            if let Some(t2) = v.get("target2").and_then(Value::as_str)
                && !exists(t2)
            {
                missing.push(json!({"variable": vname, "field": "target2", "object": t2}));
            }
        }
    }
    // The scene's object names only go into the error details.
    let available = if object_exists && missing.is_empty() {
        Vec::new()
    } else {
        scene_objects_list(engine)?
    };
    Ok(json!({
        "object_exists": object_exists,
        "missing": missing,
        "available": available.into_iter().take(50).collect::<Vec<_>>(),
    }))
}

/// Whether the driver's value, and so its validity after evaluation, can depend on state a
/// pending evaluation would change: anything but custom properties of objects without
/// animation data.
fn variables_read_evaluated(engine: &BlenderEngine, variables: &[Value]) -> bool {
    variables.iter().any(|v| {
        let custom_prop = v
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("SINGLE_PROP")
            == "SINGLE_PROP"
            && v.get("data_path")
                .and_then(Value::as_str)
                .is_some_and(|p| p.starts_with("[\"") && p.ends_with("\"]") && !p.contains("]["));
        let animated = ["target", "target2"].iter().any(|key| {
            v.get(*key).and_then(Value::as_str).is_some_and(|t| {
                super::scene::rna_opt(
                    engine,
                    &format!("{}.animation_data", super::scene::rna_key(t)),
                )
                .is_some_and(|a| !a.is_null())
            })
        });
        !custom_prop || animated
    })
}

fn exec_driver_set(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    match engine.driver_op_json("set", &payload.to_string()) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|e| {
            CommandError::new(
                ErrorCode::InternalError,
                format!("Invalid driver set JSON: {e}"),
            )
        }),
        Err(e) if e.code == blender_sys::BA_ERR_DRIVER_UNSAFE => Err(CommandError::new(
            ErrorCode::DriverUnsafe,
            format!("{} (pass allow_python_expr=true to opt in)", e.message),
        )
        .with_hint(DRIVER_UNSAFE_HINT)
        .with_details(json!({
            "object": payload.get("object"),
            "data_path": payload.get("data_path"),
            "expression": payload.get("expression"),
            "is_simple_expression": false,
        }))),
        Err(e) => Err(map_shim_err(e)
            .with_hint("Check object name, data_path, index, and expression syntax.")),
    }
}

fn exec_driver_remove(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let raw = engine
        .driver_op_json("remove", &payload.to_string())
        .map_err(|e| map_shim_err(e).with_hint("Check object names with scene.inspect."))?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid driver remove JSON: {e}"),
        )
    })
}

/// Human-readable driver path, e.g. `Jaw.rotation_euler[0]` (no index suffix for -1).
fn driver_label(object: &str, data_path: &str, index: i64) -> String {
    if index >= 0 {
        format!("{object}.{data_path}[{index}]")
    } else {
        format!("{object}.{data_path}")
    }
}

/// Reject expressions Blender would truncate (`ChannelDriver.expression` is `char[256]`).
fn check_expression_length(label: &str, expression: &str) -> Result<(), CommandError> {
    let bytes = expression.len();
    if bytes <= DRIVER_EXPRESSION_MAX_BYTES {
        return Ok(());
    }
    let chars = expression.chars().count();
    let size = if chars == bytes {
        format!("{bytes} characters")
    } else {
        format!("{bytes} bytes as UTF-8 ({chars} characters)")
    };
    Err(CommandError::new(
        ErrorCode::ValidationError,
        format!(
            "Driver expression for {label} is {size}, over Blender's limit of \
             {DRIVER_EXPRESSION_MAX_BYTES} (ChannelDriver.expression is char[256] including the \
             terminating NUL); Blender would truncate it into an invalid driver"
        ),
    )
    .with_hint(DRIVER_EXPRESSION_LIMIT_HINT)
    .with_details(json!({
        "driver": label,
        "expression_bytes": bytes,
        "expression_chars": chars,
        "max_bytes": DRIVER_EXPRESSION_MAX_BYTES,
    })))
}

/// Compile `expression` with Blender's Python.
fn check_expression_python(
    engine: &BlenderEngine,
    expression: &str,
    variables: &[Value],
) -> Result<ExprCheck, CommandError> {
    let names: Vec<&str> = variables
        .iter()
        .filter_map(|v| v.get("name").and_then(Value::as_str))
        .collect();
    let out = shim_value(
        engine,
        DRIVER_EXPR_CHECK_PY,
        json!({"expression": expression, "variables": names}),
        "<rig.drive expression check>",
        "Driver expression check",
        10_000,
    )?;
    let compile_error = out
        .get("compile_error")
        .and_then(Value::as_str)
        .map(str::to_string);
    let unknown_names = out
        .get("unknown_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(ExprCheck {
        compile_error,
        unknown_names,
        autoexec: out.get("autoexec").and_then(Value::as_bool).unwrap_or(true),
    })
}

fn invalid_expression(label: &str, expression: &str, compile_error: &str) -> CommandError {
    CommandError::new(
        ErrorCode::ValidationError,
        format!("Driver expression for {label} does not compile: {compile_error}"),
    )
    .with_hint(DRIVER_INVALID_HINT)
    .with_details(json!({
        "driver": label,
        "expression": expression,
        "compile_error": compile_error,
    }))
}

/// Driver validity after depsgraph evaluation (`DRIVER_FLAG_INVALID` cleared), read back from
/// the object's driver list. `None` when the driver is not found.
fn driver_is_valid_after_eval(
    engine: &BlenderEngine,
    object: &str,
    data_path: &str,
    index: i64,
) -> Result<Option<bool>, CommandError> {
    engine.depsgraph_update().map_err(map_shim_err)?;
    let raw = engine
        .inspect_op_json("object_detail", &json!({"name": object}).to_string())
        .map_err(map_shim_err)?;
    let detail: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid object_detail JSON: {e}"),
        )
    })?;
    Ok(detail
        .get("drivers")
        .and_then(Value::as_array)
        .and_then(|drivers| {
            drivers.iter().find(|d| {
                d.get("source").and_then(Value::as_str) == Some("object")
                    && d.get("data_path").and_then(Value::as_str) == Some(data_path)
                    && d.get("index").and_then(Value::as_i64) == Some(index)
            })
        })
        .and_then(|d| d.get("is_valid").and_then(Value::as_bool)))
}

fn validation(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(
        "Run `ba describe <command>` to check required fields, units and allowed values.",
    )
}

fn object_not_found(name: &str, available: &Value, hint: &str) -> CommandError {
    CommandError::new(ErrorCode::NotFound, format!("Object '{name}' not found"))
        .with_hint(hint)
        .with_details(json!({"object": name, "available": available}))
}

fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, CommandError> {
    match params.get(key).and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(validation(format!(
            "Parameter '{key}' is required and must be a non-empty string"
        ))),
    }
}

fn optional_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

fn optional_bool(params: &Value, key: &str, default: bool) -> bool {
    params.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn finite_number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|f| f.is_finite())
}

fn is_control_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_reserved_control(name: &str) -> bool {
    name == "_RNA_UI" || name == "_RNA_UI_" || name.starts_with("_RNA_")
}

fn check_control_fields(name: &str, control: &Value) -> Result<(), CommandError> {
    if let Some(default) = control.get("default") {
        let ok = matches!(
            default,
            Value::Number(_) | Value::Bool(_) | Value::String(_)
        ) && !(default.is_number() && finite_number(default).is_none());
        if !ok {
            return Err(validation(format!(
                "Control '{name}' default must be a finite number, boolean or string"
            ))
            .with_details(json!({"control": name, "default": default})));
        }
    }
    for key in ["min", "max", "soft_min", "soft_max", "step"] {
        if let Some(value) = control.get(key)
            && finite_number(value).is_none()
        {
            return Err(
                validation(format!("Control '{name}' {key} must be a finite number"))
                    .with_details(json!({"control": name, key: value})),
            );
        }
    }
    if let Some(value) = control.get("precision") {
        let ok = value.as_u64().map(|v| v <= 6).unwrap_or(false);
        if !ok {
            return Err(validation(format!(
                "Control '{name}' precision must be an integer from 0 to 6"
            ))
            .with_details(json!({"control": name, "precision": value})));
        }
    }
    if let Some(value) = control.get("description")
        && !value.is_string()
    {
        return Err(validation(format!(
            "Control '{name}' description must be a string"
        )));
    }
    if let Some(value) = control.get("subtype")
        && !value.is_string()
    {
        return Err(validation(format!(
            "Control '{name}' subtype must be a string"
        )));
    }
    Ok(())
}

fn validate_bounds(name: &str, control: &Value, value: &Value) -> Result<(), CommandError> {
    let numeric = finite_number(value);
    let bounds_requested = UI_NUMERIC_KEYS
        .iter()
        .any(|key| control.get(*key).map(|v| !v.is_null()).unwrap_or(false));
    if numeric.is_none() {
        if bounds_requested {
            return Err(validation(format!(
                "Control '{name}' has a non-numeric value; min/max/soft_min/soft_max/step/precision only apply to numeric controls"
            ))
            .with_details(json!({"control": name})));
        }
        return Ok(());
    }
    let value = numeric.unwrap();
    let min = control.get("min").and_then(finite_number);
    let max = control.get("max").and_then(finite_number);
    if let (Some(lo), Some(hi)) = (min, max)
        && lo > hi
    {
        return Err(
            validation(format!("Control '{name}' has min > max ({lo} > {hi})"))
                .with_details(json!({"control": name, "min": lo, "max": hi})),
        );
    }
    let soft_min = control.get("soft_min").and_then(finite_number);
    let soft_max = control.get("soft_max").and_then(finite_number);
    if let (Some(lo), Some(hi)) = (soft_min, soft_max)
        && lo > hi
    {
        return Err(validation(format!(
            "Control '{name}' has soft_min > soft_max ({lo} > {hi})"
        ))
        .with_details(json!({"control": name, "soft_min": lo, "soft_max": hi})));
    }
    if control.get("default").is_some() {
        if let Some(lo) = min
            && value < lo
        {
            return Err(validation(format!(
                "Control '{name}' default {value} is below min {lo}"
            ))
            .with_details(json!({"control": name, "default": value, "min": lo})));
        }
        if let Some(hi) = max
            && value > hi
        {
            return Err(validation(format!(
                "Control '{name}' default {value} is above max {hi}"
            ))
            .with_details(json!({"control": name, "default": value, "max": hi})));
        }
    }
    Ok(())
}

/// `rig.define_controls`: bulk create/update typed custom-property controls.
pub fn handle_define_controls(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let object = required_str(params, "object")?;
    let create_empty = optional_bool(params, "create_empty_if_missing", false);
    let controls = params
        .get("controls")
        .and_then(Value::as_array)
        .ok_or_else(|| validation("Parameter 'controls' must be a non-empty array"))?;
    if controls.is_empty() {
        return Err(validation("Parameter 'controls' must be a non-empty array"));
    }

    let mut names: Vec<String> = Vec::with_capacity(controls.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for control in controls {
        let raw_name = control
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| validation("Each control needs a non-empty string 'name'"))?;
        let name = raw_name.trim().to_string();
        if name.is_empty() {
            return Err(validation("Control name must not be empty"));
        }
        if !is_control_name(&name) {
            return Err(validation(format!(
                "Invalid control name '{name}': use a Python identifier (letters, digits, underscore; cannot start with a digit)"
            ))
            .with_details(json!({"control": name})));
        }
        if is_reserved_control(&name) {
            return Err(
                validation(format!("Control name '{name}' is reserved by Blender"))
                    .with_details(json!({"control": name})),
            );
        }
        if !seen.insert(name.clone()) {
            return Err(
                validation(format!("Duplicate control name '{name}' in one request"))
                    .with_details(json!({"control": name})),
            );
        }
        check_control_fields(&name, control)?;
        names.push(name);
    }

    let inspect = exec_control_inspect(ctx.engine, &json!({"object": object, "names": names}))?;
    let exists = inspect
        .get("exists")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let available = inspect
        .get("available")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if !exists && !create_empty {
        return Err(object_not_found(
            object,
            &available,
            "Pass create_empty_if_missing=true to create a control empty, or check the name with `scene.inspect`.",
        ));
    }

    let mut plan: Vec<Value> = Vec::with_capacity(controls.len());
    for (control, name) in controls.iter().zip(names.iter()) {
        let is_new = if exists {
            inspect
                .get("controls")
                .and_then(|c| c.get(name))
                .and_then(|c| c.get("is_new"))
                .and_then(Value::as_bool)
                .unwrap_or(true)
        } else {
            true
        };
        let current = inspect
            .get("controls")
            .and_then(|c| c.get(name))
            .and_then(|c| c.get("value"))
            .cloned()
            .unwrap_or(Value::Null);
        let has_default = control.get("default").is_some();
        let value = if is_new {
            control
                .get("default")
                .cloned()
                .unwrap_or_else(|| json!(0.0))
        } else if has_default {
            control.get("default").cloned().unwrap_or(Value::Null)
        } else {
            current
        };
        validate_bounds(name, control, &value)?;

        let mut entry = Map::new();
        entry.insert("name".into(), json!(name));
        entry.insert("value".into(), value);
        entry.insert("is_new".into(), json!(is_new));
        entry.insert("has_default".into(), json!(has_default));
        entry.insert("set_value".into(), json!(is_new || has_default));
        if let Some(v) = control.get("description") {
            entry.insert("has_description".into(), json!(true));
            entry.insert("description".into(), v.clone());
        }
        if let Some(v) = control.get("subtype") {
            entry.insert("has_subtype".into(), json!(true));
            entry.insert("subtype".into(), v.clone());
        }
        for key in ["min", "max", "soft_min", "soft_max", "step", "precision"] {
            if let Some(v) = control.get(key) {
                entry.insert(key.into(), v.clone());
            }
        }
        plan.push(Value::Object(entry));
    }

    let applied = exec_control_define(
        ctx.engine,
        &json!({
            "object": object,
            "create_empty_if_missing": create_empty,
            "controls": plan,
        }),
    )?;
    let snapshots = applied
        .get("controls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut created = Vec::new();
    let mut updated = Vec::new();
    for (snapshot, is_new) in snapshots.iter().zip(plan.iter()) {
        let name = snapshot.get("name").cloned().unwrap_or(Value::Null);
        if is_new
            .get("is_new")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            created.push(name);
        } else {
            updated.push(name);
        }
    }
    Ok(json!({
        "object": applied.get("object").cloned().unwrap_or_else(|| json!(object)),
        "object_type": applied.get("object_type").cloned().unwrap_or(Value::Null),
        "created_object": applied.get("created_object").cloned().unwrap_or(Value::Bool(false)),
        "created": created,
        "updated": updated,
        "controls": snapshots,
    }))
}

fn parse_variables(params: &Value) -> Result<Vec<Value>, CommandError> {
    let Some(raw) = params.get("variables") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let list = raw
        .as_array()
        .ok_or_else(|| validation("Parameter 'variables' must be an array"))?;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(list.len());
    for spec in list {
        let name = required_str(spec, "name")?;
        if !seen.insert(name.to_string()) {
            return Err(
                validation(format!("Duplicate driver variable name '{name}'"))
                    .with_details(json!({"variable": name})),
            );
        }
        let var_type = optional_str(spec, "type").unwrap_or("SINGLE_PROP");
        if !DRIVER_VAR_TYPES.contains(&var_type) {
            return Err(
                validation(format!("Invalid driver variable type '{var_type}'"))
                    .with_details(json!({"variable": name, "allowed": DRIVER_VAR_TYPES})),
            );
        }
        let target = required_str(spec, "target")?;
        let target2 = optional_str(spec, "target2");

        let mut entry = Map::new();
        entry.insert("name".into(), json!(name));
        entry.insert("type".into(), json!(var_type));
        entry.insert("target".into(), json!(target));
        if let Some(t2) = target2 {
            entry.insert("target2".into(), json!(t2));
        }
        if let Some(id_type) = optional_str(spec, "id_type").filter(|t| *t != "OBJECT") {
            if var_type != "SINGLE_PROP" {
                return Err(validation(format!(
                    "Variable '{name}': {var_type} reads objects; id_type {id_type} needs type SINGLE_PROP"
                )));
            }
            entry.insert("id_type".into(), json!(id_type));
        }
        if let Some(v) = spec.get("bone_target") {
            if !v.is_string() {
                return Err(validation(format!(
                    "Variable '{name}' bone_target must be a string"
                )));
            }
            entry.insert("bone_target".into(), v.clone());
        }
        if let Some(v) = spec.get("bone_target2") {
            if !v.is_string() {
                return Err(validation(format!(
                    "Variable '{name}' bone_target2 must be a string"
                )));
            }
            entry.insert("bone_target2".into(), v.clone());
        }

        if var_type == "SINGLE_PROP" {
            let data_path = optional_str(spec, "data_path").filter(|s| !s.is_empty());
            match data_path {
                Some(p) => {
                    entry.insert("data_path".into(), json!(p));
                }
                None => {
                    return Err(validation(format!(
                        "SINGLE_PROP variable '{name}' requires a data_path"
                    ))
                    .with_details(json!({"variable": name})));
                }
            }
        }
        if var_type == "TRANSFORMS" {
            let transform_type = optional_str(spec, "transform_type").unwrap_or("LOC_X");
            if !TRANSFORM_TYPES.contains(&transform_type) {
                return Err(validation(format!(
                    "Invalid transform_type '{transform_type}' for variable '{name}'"
                ))
                .with_details(json!({"variable": name, "allowed": TRANSFORM_TYPES})));
            }
            entry.insert("transform_type".into(), json!(transform_type));
        }
        if var_type != "SINGLE_PROP" {
            let space = optional_str(spec, "transform_space").unwrap_or("WORLD_SPACE");
            if !TRANSFORM_SPACES.contains(&space) {
                return Err(validation(format!(
                    "Invalid transform_space '{space}' for variable '{name}'"
                ))
                .with_details(json!({"variable": name, "allowed": TRANSFORM_SPACES})));
            }
            entry.insert("transform_space".into(), json!(space));
        }
        if matches!(var_type, "LOC_DIFF" | "ROTATION_DIFF") {
            let Some(t2) = target2 else {
                return Err(validation(format!(
                    "{var_type} variable '{name}' requires target2 (a second object)"
                ))
                .with_details(json!({"variable": name, "type": var_type})));
            };
            entry.insert("target2".into(), json!(t2));
            if var_type == "ROTATION_DIFF"
                && let Some(mode) = optional_str(spec, "rotation_mode")
            {
                if !ROTATION_MODES.contains(&mode) {
                    return Err(validation(format!(
                        "Invalid rotation_mode '{mode}' for variable '{name}'"
                    ))
                    .with_details(json!({"variable": name, "allowed": ROTATION_MODES})));
                }
                entry.insert("rotation_mode".into(), json!(mode));
            }
        }
        if let Some(fallback) = spec.get("fallback") {
            if finite_number(fallback).is_none() {
                return Err(validation(format!(
                    "Variable '{name}' fallback must be a finite number"
                )));
            }
            entry.insert("fallback".into(), fallback.clone());
        }
        out.push(Value::Object(entry));
    }
    Ok(out)
}

/// The driver owner of rig.drive / rig.undrive: `object`, or `owner` {id_type, name}. Returns
/// the shim payload fields, a label for messages, and the object name when it is an object.
fn driver_owner(params: &Value) -> Result<(Value, String, Option<String>), CommandError> {
    match (params.get("object").and_then(Value::as_str), params.get("owner")) {
        (Some(object), None) => Ok((json!({"object": object}), object.to_string(), Some(object.to_string()))),
        (None, Some(owner)) => {
            let id_type = owner.get("id_type").and_then(Value::as_str).unwrap_or("OBJECT");
            let name = owner.get("name").and_then(Value::as_str).unwrap_or_default();
            let object = (id_type == "OBJECT").then(|| name.to_string());
            Ok((json!({"id_type": id_type, "name": name}), format!("{id_type}:{name}"), object))
        }
        _ => Err(validation("Give exactly one of 'object' and 'owner'")
            .with_hint("object names an object; owner {id_type, name} any other datablock (MATERIAL, NODETREE, WORLD, LIGHT, SCENE, KEY, ...).")),
    }
}

fn with_owner(owner: &Value, extra: Value) -> Value {
    let mut out = owner.clone();
    if let (Some(o), Some(e)) = (out.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    out
}

/// `rig.drive`: attach a guarded driver, rejecting non-simple expressions.
pub fn handle_drive(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let (owner, owner_label, owner_object) = driver_owner(params)?;
    let object = owner_label.as_str();
    let data_path = required_str(params, "data_path")?;
    let index = params.get("index").and_then(Value::as_i64).unwrap_or(-1);
    if index < -1 {
        return Err(validation(
            "Parameter 'index' must be -1 or a non-negative integer",
        ));
    }
    let expression = required_str(params, "expression")?;
    let allow_python_expr = optional_bool(params, "allow_python_expr", false);
    let variables = parse_variables(params)?;
    let label = driver_label(object, data_path, index);
    check_expression_length(&label, expression)?;

    // Objects are checked here for their name lists; other datablocks by the shim.
    let check = exec_driver_check(
        ctx.engine,
        &json!({
            "object": owner_object,
            "variables": variables.iter().filter(|v| v.get("id_type").and_then(Value::as_str).unwrap_or("OBJECT") == "OBJECT").map(|v| json!({
                "name": v.get("name"),
                "target": v.get("target"),
                "target2": v.get("target2"),
            })).collect::<Vec<_>>(),
        }),
    )?;
    let available = check.get("available").cloned().unwrap_or_else(|| json!([]));
    if owner_object.is_some() && check.get("object_exists").and_then(Value::as_bool) != Some(true) {
        return Err(object_not_found(
            object,
            &available,
            "Check the object name with `scene.inspect` before driving its properties.",
        ));
    }
    if let Some(missing) = check.get("missing").and_then(Value::as_array)
        && let Some(first) = missing.first()
    {
        let var = first.get("variable").and_then(Value::as_str).unwrap_or("?");
        let field = first
            .get("field")
            .and_then(Value::as_str)
            .unwrap_or("target");
        let target = first.get("object").and_then(Value::as_str).unwrap_or("?");
        return Err(CommandError::new(
                ErrorCode::NotFound,
                format!("Driver variable '{var}' {field} object '{target}' not found"),
            )
            .with_hint("Create the target object first (e.g. `rig.define_controls` with create_empty_if_missing=true).")
            .with_details(json!({"missing": missing, "available": available})));
    }

    // A Python expression that does not compile is rejected before touching the driver.
    if allow_python_expr
        && let Some(compile_error) =
            check_expression_python(ctx.engine, expression, &variables)?.compile_error
    {
        return Err(invalid_expression(&label, expression, &compile_error));
    }

    if ctx.state.eval_pending.is_some() && variables_read_evaluated(ctx.engine, &variables) {
        crate::eval::flush(ctx.engine, ctx.state)?;
    }
    // evaluate: false leaves the depsgraph to the next command that needs it; the shim then
    // evaluates the new driver alone and reports is_valid_after_eval.
    let applied = match exec_driver_set(
        ctx.engine,
        &with_owner(
            &owner,
            json!({
                "data_path": data_path,
                "index": index,
                "expression": expression,
                "variables": variables,
                "allow_python_expr": allow_python_expr,
                "unsafe_hint": DRIVER_UNSAFE_HINT,
                "evaluate": false,
            }),
        ),
    ) {
        Ok(applied) => applied,
        // Not a simple expression: report a syntax error as such instead of "unsafe".
        Err(err) if err.code == ErrorCode::DriverUnsafe => {
            if let Ok(ExprCheck {
                compile_error: Some(compile_error),
                ..
            }) = check_expression_python(ctx.engine, expression, &variables)
            {
                return Err(invalid_expression(&label, expression, &compile_error));
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    };

    // Blender flags drivers that fail to evaluate (Python errors, math errors) only on stderr;
    // read the flag back after evaluation and drop the driver instead of reporting success.
    let applied_index = applied
        .get("index")
        .and_then(Value::as_i64)
        .unwrap_or(index.max(0));
    crate::eval::mark_if_deferred(ctx.state, &applied, crate::eval::Pending::Tagged);
    let evaluated = match applied.get("is_valid_after_eval").and_then(Value::as_bool) {
        Some(valid) => Some(valid),
        None => driver_is_valid_after_eval(ctx.engine, object, data_path, applied_index)?,
    };
    let is_valid = evaluated.unwrap_or_else(|| {
        applied
            .get("is_valid")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    let is_simple = applied
        .get("is_simple_expression")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut python_blocked = false;
    if !is_valid {
        let check = check_expression_python(ctx.engine, expression, &variables).ok();
        let unknown = check
            .as_ref()
            .map(|c| c.unknown_names.clone())
            .unwrap_or_default();
        // Without auto-execution Blender refuses (and flags invalid) any Python driver outside its
        // restricted namespace. That is the documented cost of allow_python_expr, not a broken
        // expression: keep the driver and report it, unless a name is plainly undeclared.
        python_blocked =
            !is_simple && unknown.is_empty() && check.as_ref().is_some_and(|c| !c.autoexec);
    }
    // The driver's actual owner and path: a path into an embedded node tree moved it there.
    let final_owner = applied.get("owner").cloned().unwrap_or(Value::Null);
    let final_path = applied
        .get("data_path")
        .and_then(Value::as_str)
        .unwrap_or(data_path)
        .to_string();
    let final_payload = match (final_owner.get("id_type"), final_owner.get("name")) {
        (Some(t), Some(n)) => json!({"id_type": t, "name": n}),
        _ => owner.clone(),
    };
    if !is_valid && !python_blocked {
        exec_driver_remove(
            ctx.engine,
            &with_owner(
                &final_payload,
                json!({"all": false, "data_path": final_path, "index": applied_index}),
            ),
        )?;
        let unknown = check_expression_python(ctx.engine, expression, &variables)
            .map(|c| c.unknown_names)
            .unwrap_or_default();
        let mut message = format!(
            "Driver {label} is invalid after evaluation: Blender could not evaluate {expression:?}"
        );
        if !unknown.is_empty() {
            message.push_str(&format!(
                " (names not declared as driver variables: {})",
                unknown.join(", ")
            ));
        }
        message.push_str("; the driver was removed");
        return Err(CommandError::new(ErrorCode::BlenderError, message)
            .with_hint(DRIVER_INVALID_HINT)
            .with_details(json!({
                "driver": label,
                "expression": expression,
                "is_simple_expression": applied.get("is_simple_expression"),
                "unknown_names": unknown,
                "driver_flag_invalid": true,
            })));
    }
    let mut out = json!({
        "owner": final_owner,
        "data_path": final_path,
        "index": index,
        "expression": expression,
        "is_simple_expression": is_simple,
        "is_valid": is_valid,
        "python_blocked": python_blocked,
        "variables_count": applied.get("variables_count").cloned().unwrap_or_else(|| json!(0)),
    });
    if let Some(object) = applied.get("object") {
        out["object"] = object.clone();
    }
    Ok(out)
}

/// `rig.undrive`: remove drivers by path/index or all drivers on an object.
pub fn handle_undrive(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let (owner, object, _) = driver_owner(params)?;
    let all = optional_bool(params, "all", false);
    let data_path = optional_str(params, "data_path").filter(|s| !s.is_empty());
    let index = params.get("index").and_then(Value::as_i64).unwrap_or(-1);
    if index < -1 {
        return Err(validation(
            "Parameter 'index' must be -1 or a non-negative integer",
        ));
    }
    if !all && data_path.is_none() {
        return Err(
            validation("Either data_path or all=true is required to remove drivers")
                .with_hint("Pass {\"all\": true} to remove every driver on the object.")
                .with_details(json!({"object": object})),
        );
    }

    let removed = exec_driver_remove(
        ctx.engine,
        &with_owner(
            &owner,
            json!({
                "all": all,
                "data_path": data_path,
                "index": index,
            }),
        ),
    )?;
    let list = removed
        .get("removed")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = json!({
        "owner": removed.get("owner").cloned().unwrap_or(Value::Null),
        "removed": list,
        "removed_count": list.len(),
        "remaining_count": removed.get("remaining_count").cloned().unwrap_or_else(|| json!(0)),
    });
    if let Some(object) = removed.get("object") {
        out["object"] = object.clone();
    }
    Ok(out)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("rig.define_controls", handle_define_controls);
    reg.register("rig.drive", handle_drive);
    reg.register("rig.undrive", handle_undrive);
}
