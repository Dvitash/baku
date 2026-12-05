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

/// Shared Python prelude for the rig snippets. Params arrive as a JSON document so
/// no user-controlled text is ever interpolated into Python source.
const PY_PRELUDE: &str = r#"
import bpy, json, math

P = json.loads(__BA_PARAMS__)

def fail(kind, message, **details):
    return {"ok": False, "error": {"kind": kind, "message": str(message), "details": details}}

def ok(value):
    return {"ok": True, "value": value}

def missing(name):
    return fail("not_found", "Object '%s' not found" % name, object=name,
                available=sorted(o.name for o in bpy.data.objects)[:50])

def number(value):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    f = float(value)
    if not math.isfinite(f) or abs(f) > 1e38:
        return None
    return f

def jsonable(value, digits=5):
    if value is None or isinstance(value, bool) or isinstance(value, str):
        return value
    if isinstance(value, float):
        if not math.isfinite(value):
            return None
        return round(value, digits)
    if isinstance(value, int):
        return value
    if hasattr(value, "__len__") and not isinstance(value, (str, bytes, bytearray)):
        try:
            return [jsonable(v, digits) for v in value]
        except Exception:
            return str(value)
    return str(value)

def remove_drivers_at(obj, data_path, index):
    ad = getattr(obj, "animation_data", None)
    if ad is None:
        return 0
    matches = [(fc.data_path, int(fc.array_index)) for fc in ad.drivers
               if fc.data_path == data_path and (index < 0 or fc.array_index == index)]
    for path, array_index in matches:
        obj.driver_remove(path, array_index)
    return len(matches)

def configure_variable(driver, spec, seen):
    name = str(spec["name"])
    if name in seen:
        return fail("validation", "Duplicate driver variable name '%s'" % name, variable=name)
    seen.add(name)
    var = driver.variables.new()
    var.name = name
    if not var.is_name_valid:
        return fail("validation", "Invalid driver variable name '%s'" % name, variable=name)
    var_type = str(spec.get("type") or "SINGLE_PROP")
    var.type = var_type
    target = bpy.data.objects.get(str(spec["target"]))
    if target is None:
        return missing(str(spec["target"]))
    first = var.targets[0]
    first.id = target
    if spec.get("bone_target"):
        first.bone_target = str(spec["bone_target"])
    if var_type == "SINGLE_PROP":
        data_path = spec.get("data_path")
        if not data_path:
            return fail("validation", "SINGLE_PROP variable '%s' requires a data_path" % name,
                        variable=name)
        first.data_path = str(data_path)
    elif var_type == "TRANSFORMS":
        first.transform_type = str(spec.get("transform_type") or "LOC_X")
        first.transform_space = str(spec.get("transform_space") or "WORLD_SPACE")
    else:
        target2_name = spec.get("target2")
        if not target2_name:
            return fail("validation", "%s variable '%s' requires target2 (a second object)" % (var_type, name),
                        variable=name, type=var_type)
        second = var.targets[1]
        second.id = bpy.data.objects.get(str(target2_name))
        if second.id is None:
            return missing(str(target2_name))
        if spec.get("bone_target2"):
            second.bone_target = str(spec["bone_target2"])
        space = str(spec.get("transform_space") or "WORLD_SPACE")
        first.transform_space = space
        second.transform_space = space
        if var_type == "ROTATION_DIFF" and spec.get("rotation_mode"):
            mode = str(spec["rotation_mode"])
            first.rotation_mode = mode
            second.rotation_mode = mode
    if spec.get("fallback") is not None:
        first.use_fallback_value = True
        first.fallback_value = float(spec["fallback"])
    return None

def control_snapshot(obj, name):
    data = obj.id_properties_ui(name).as_dict()
    return {
        "name": name,
        "value": jsonable(obj.get(name)),
        "default": jsonable(data.get("default")),
        "min": number(data.get("min")),
        "max": number(data.get("max")),
        "soft_min": number(data.get("soft_min")),
        "soft_max": number(data.get("soft_max")),
        "description": data.get("description"),
        "subtype": data.get("subtype"),
    }
"#;

/// Report which objects exist and which controls are already present.
const PY_CONTROLS_INSPECT: &str = r#"
def _op():
    obj = bpy.data.objects.get(P["object"])
    if obj is None:
        return ok({"exists": False, "object_type": None, "controls": {},
                   "available": sorted(o.name for o in bpy.data.objects)[:50]})
    controls = {}
    for name in P["names"]:
        is_new = name not in obj
        controls[name] = {"is_new": is_new,
                          "value": None if is_new else jsonable(obj.get(name))}
    return ok({"exists": True, "object_type": obj.type, "controls": controls,
               "available": sorted(o.name for o in bpy.data.objects)[:50]})
"#;

/// Apply an already-validated control plan (create object/props, set UI metadata).
const PY_CONTROLS_APPLY: &str = r#"
def _op():
    scene = bpy.context.scene
    obj = bpy.data.objects.get(P["object"])
    created_object = False
    if obj is None:
        if not P["create_empty_if_missing"]:
            return missing(P["object"])
        obj = bpy.data.objects.new(P["object"], None)
        obj.empty_display_type = "PLAIN_AXES"
        obj.empty_display_size = 0.5
        scene.collection.objects.link(obj)
        created_object = True

    for control in P["controls"]:
        name = control["name"]
        is_new = bool(control["is_new"])
        value = control["value"]
        if control.get("set_value", True):
            try:
                obj[name] = value
            except Exception as exc:
                return fail("validation", "Cannot set control '%s' on '%s': %s" % (name, obj.name, exc),
                            control=name, object=obj.name)

        ui_kwargs = {}
        if control.get("has_description"):
            ui_kwargs["description"] = control["description"]
        if control.get("has_subtype"):
            ui_kwargs["subtype"] = control["subtype"]
        if control.get("has_default") or is_new:
            ui_kwargs["default"] = value
        for key in ("min", "max", "soft_min", "soft_max", "step", "precision"):
            if control.get(key) is not None:
                ui_kwargs[key] = control[key]
        if ui_kwargs:
            try:
                obj.id_properties_ui(name).update(**ui_kwargs)
            except (TypeError, ValueError) as exc:
                if is_new:
                    try:
                        del obj[name]
                    except Exception:
                        pass
                return fail("validation",
                            "Invalid UI metadata for control '%s': %s" % (name, exc),
                            control=name, fields=sorted(ui_kwargs.keys()))

    obj.update_tag()
    snapshots = [control_snapshot(obj, control["name"]) for control in P["controls"]]
    return ok({"object": obj.name, "object_type": obj.type,
               "created_object": created_object, "controls": snapshots})
"#;

/// Pre-flight existence checks for the driven object and all variable targets.
const PY_DRIVE_CHECK: &str = r#"
def _op():
    driven = bpy.data.objects.get(P["object"])
    missing_targets = []
    for var in P["variables"]:
        if bpy.data.objects.get(str(var["target"])) is None:
            missing_targets.append({"variable": var["name"], "field": "target",
                                    "object": var["target"]})
        if var.get("target2") is not None and bpy.data.objects.get(str(var["target2"])) is None:
            missing_targets.append({"variable": var["name"], "field": "target2",
                                    "object": var["target2"]})
    return ok({"object_exists": driven is not None,
               "missing": missing_targets,
               "available": sorted(o.name for o in bpy.data.objects)[:50]})
"#;

/// Add/replace a driver and report the simple-expression guard outcome.
const PY_DRIVE_APPLY: &str = r#"
def _op():
    obj = bpy.data.objects.get(P["object"])
    if obj is None:
        return missing(P["object"])
    path = P["data_path"]
    index = int(P["index"])
    expression = P["expression"]
    context = {"object": obj.name, "data_path": path, "index": index}

    remove_drivers_at(obj, path, index)
    try:
        created = obj.driver_add(path, index) if index >= 0 else obj.driver_add(path)
    except (TypeError, ValueError) as exc:
        return fail("validation",
                    "Cannot add a driver at '%s' (index %d): %s" % (path, index, exc),
                    **context)

    if isinstance(created, list):
        array_length = len(created)
        remove_drivers_at(obj, path, -1)
        return fail("validation",
                    "'%s' is an array property; pass an explicit index from 0 to %d (got index %d)"
                    % (path, array_length - 1, index),
                    array_length=array_length, **context)

    driver = created.driver
    try:
        driver.type = "SCRIPTED"
        driver.expression = expression
        seen = set()
        for var_spec in P["variables"]:
            err = configure_variable(driver, var_spec, seen)
            if err is not None:
                remove_drivers_at(obj, path, index)
                return err
        is_simple = bool(driver.is_simple_expression)
        is_valid = bool(driver.is_valid)
        if not is_simple and not P["allow_python_expr"]:
            remove_drivers_at(obj, path, index)
            return fail("unsafe",
                        "Driver expression for '%s.%s[%d]' is not a simple expression and was removed. %s"
                        % (obj.name, path, index, P["unsafe_hint"]),
                        expression=expression, is_simple_expression=is_simple,
                        is_valid=is_valid, **context)
    except Exception as exc:
        remove_drivers_at(obj, path, index)
        return fail("blender",
                    "Failed to configure driver on '%s.%s[%d]': %s" % (obj.name, path, index, exc),
                    expression=expression, **context)

    obj.update_tag()
    return ok({"is_simple_expression": is_simple, "is_valid": is_valid,
               "variables_count": len(driver.variables)})
"#;

/// Remove drivers matching path/index, or every driver on the object.
const PY_UNDRIVE_APPLY: &str = r#"
def _op():
    obj = bpy.data.objects.get(P["object"])
    if obj is None:
        return missing(P["object"])
    ad = getattr(obj, "animation_data", None)
    fcurves = list(ad.drivers) if ad is not None else []
    if P["all"]:
        matches = list(fcurves)
    else:
        matches = [fc for fc in fcurves
                   if fc.data_path == P["data_path"]
                   and (int(P["index"]) < 0 or fc.array_index == int(P["index"]))]
    removed = [{"data_path": fc.data_path, "index": int(fc.array_index)} for fc in matches]
    for fc in matches:
        obj.driver_remove(fc.data_path, fc.array_index)
    obj.update_tag()
    remaining = len(obj.animation_data.drivers) if obj.animation_data is not None else 0
    return ok({"removed": removed, "remaining_count": remaining})
"#;

// TEMP_PY_ADAPTER: the single `ba_python_exec` call site shared by every `exec_*`
// adapter in this file. Delete together with the adapters once their SHIM_TODOs land.
fn run_temp_python(
    engine: &BlenderEngine,
    body: &str,
    payload: &Value,
) -> Result<Value, CommandError> {
    let text = serde_json::to_string(payload).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Cannot serialize shim payload: {e}"),
        )
    })?;
    let literal = serde_json::to_string(&text).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Cannot encode shim payload: {e}"),
        )
    })?;
    let program = format!(
        "{}\n{}\nresult = _op()\n",
        PY_PRELUDE.replace("__BA_PARAMS__", &literal),
        body
    );
    let raw = engine.python_exec(&program).map_err(map_shim_err)?;
    let outer: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Malformed reply from Blender python shim: {e}"),
        )
    })?;
    if outer.get("ok").and_then(Value::as_bool) != Some(true) {
        let tb = outer.get("traceback").and_then(Value::as_str).unwrap_or("");
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender python shim raised: {}", tb.trim()),
        )
        .with_details(json!({"traceback": tb})));
    }
    let res = outer.get("result").cloned().unwrap_or(Value::Null);
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(res.get("value").cloned().unwrap_or(Value::Null))
    } else {
        Err(py_error(&res))
    }
}

/// Execution step for `rig.define_controls`: read object type and which requested
/// controls already exist plus their current values. Selection/bounds decisions stay
/// in Rust; this adapter only reads Blender state.
// SHIM_TODO(ba_rig_control_inspect_json: int32_t ba_rig_control_inspect_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_control_inspect(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_CONTROLS_INSPECT, payload)
}

/// Execution step for `rig.define_controls`: create the control empty when needed and
/// apply an already-validated plan (values, UI metadata), returning control snapshots.
// SHIM_TODO(ba_rig_control_define_json: int32_t ba_rig_control_define_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_control_define(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_CONTROLS_APPLY, payload)
}

/// Execution step for `rig.drive`: confirm the driven object and every variable
/// target exist before any driver state is touched.
// SHIM_TODO(ba_rig_driver_check_json: int32_t ba_rig_driver_check_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_driver_check(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_DRIVE_CHECK, payload)
}

/// Execution step for `rig.drive`: replace the driver on one channel, attach variables
/// and report Blender's simple-expression/valid flags (guard decision stays in Rust).
// SHIM_TODO(ba_rig_driver_set_json: int32_t ba_rig_driver_set_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_driver_set(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_DRIVE_APPLY, payload)
}

/// Execution step for `rig.undrive`: remove matching driver F-curves, report what was
/// removed and how many remain. Matching rules are decided in Rust.
// SHIM_TODO(ba_rig_driver_remove_json: int32_t ba_rig_driver_remove_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_driver_remove(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_UNDRIVE_APPLY, payload)
}

fn py_error(res: &Value) -> CommandError {
    let err = res.get("error").cloned().unwrap_or(Value::Null);
    let kind = err.get("kind").and_then(Value::as_str).unwrap_or("");
    let code = match kind {
        "not_found" => ErrorCode::NotFound,
        "validation" => ErrorCode::ValidationError,
        "invalid_state" => ErrorCode::InvalidState,
        "unsafe" => ErrorCode::DriverUnsafe,
        _ => ErrorCode::BlenderError,
    };
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Blender operation failed")
        .to_string();
    let details = err.get("details").cloned().unwrap_or_else(|| json!({}));
    CommandError::new(code, message)
        .with_details(details)
        .with_hint(match kind {
            "not_found" => {
                "Check names with `scene.inspect`; objects can be created with `object.create`."
            }
            "unsafe" => DRIVER_UNSAFE_HINT,
            "invalid_state" => "Link the object into the current scene before rigging it.",
            _ => "Run `ba describe <command>` to check paths, indices and types.",
        })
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
        if let Some(value) = control.get(key) {
            if finite_number(value).is_none() {
                return Err(
                    validation(format!("Control '{name}' {key} must be a finite number"))
                        .with_details(json!({"control": name, key: value})),
                );
            }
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
    if let Some(value) = control.get("description") {
        if !value.is_string() {
            return Err(validation(format!(
                "Control '{name}' description must be a string"
            )));
        }
    }
    if let Some(value) = control.get("subtype") {
        if !value.is_string() {
            return Err(validation(format!(
                "Control '{name}' subtype must be a string"
            )));
        }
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
    if let (Some(lo), Some(hi)) = (min, max) {
        if lo > hi {
            return Err(
                validation(format!("Control '{name}' has min > max ({lo} > {hi})"))
                    .with_details(json!({"control": name, "min": lo, "max": hi})),
            );
        }
    }
    let soft_min = control.get("soft_min").and_then(finite_number);
    let soft_max = control.get("soft_max").and_then(finite_number);
    if let (Some(lo), Some(hi)) = (soft_min, soft_max) {
        if lo > hi {
            return Err(validation(format!(
                "Control '{name}' has soft_min > soft_max ({lo} > {hi})"
            ))
            .with_details(json!({"control": name, "soft_min": lo, "soft_max": hi})));
        }
    }
    if control.get("default").is_some() {
        if let Some(lo) = min {
            if value < lo {
                return Err(validation(format!(
                    "Control '{name}' default {value} is below min {lo}"
                ))
                .with_details(json!({"control": name, "default": value, "min": lo})));
            }
        }
        if let Some(hi) = max {
            if value > hi {
                return Err(validation(format!(
                    "Control '{name}' default {value} is above max {hi}"
                ))
                .with_details(json!({"control": name, "default": value, "max": hi})));
            }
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
        "created_object": applied.get("created_object").cloned().unwrap_or_else(|| json!(false)),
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
            if var_type == "ROTATION_DIFF" {
                if let Some(mode) = optional_str(spec, "rotation_mode") {
                    if !ROTATION_MODES.contains(&mode) {
                        return Err(validation(format!(
                            "Invalid rotation_mode '{mode}' for variable '{name}'"
                        ))
                        .with_details(json!({"variable": name, "allowed": ROTATION_MODES})));
                    }
                    entry.insert("rotation_mode".into(), json!(mode));
                }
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

/// `rig.drive`: attach a guarded driver, rejecting non-simple expressions.
pub fn handle_drive(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let object = required_str(params, "object")?;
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

    let check = exec_driver_check(
        ctx.engine,
        &json!({
            "object": object,
            "variables": variables.iter().map(|v| json!({
                "name": v.get("name"),
                "target": v.get("target"),
                "target2": v.get("target2"),
            })).collect::<Vec<_>>(),
        }),
    )?;
    let available = check.get("available").cloned().unwrap_or_else(|| json!([]));
    if check.get("object_exists").and_then(Value::as_bool) != Some(true) {
        return Err(object_not_found(
            object,
            &available,
            "Check the object name with `scene.inspect` before driving its properties.",
        ));
    }
    if let Some(missing) = check.get("missing").and_then(Value::as_array) {
        if let Some(first) = missing.first() {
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
    }

    let applied = exec_driver_set(
        ctx.engine,
        &json!({
            "object": object,
            "data_path": data_path,
            "index": index,
            "expression": expression,
            "variables": variables,
            "allow_python_expr": allow_python_expr,
            "unsafe_hint": DRIVER_UNSAFE_HINT,
        }),
    )?;
    Ok(json!({
        "object": object,
        "data_path": data_path,
        "index": index,
        "expression": expression,
        "is_simple_expression": applied.get("is_simple_expression").cloned().unwrap_or_else(|| json!(false)),
        "is_valid": applied.get("is_valid").cloned().unwrap_or_else(|| json!(false)),
        "variables_count": applied.get("variables_count").cloned().unwrap_or_else(|| json!(0)),
    }))
}

/// `rig.undrive`: remove drivers by path/index or all drivers on an object.
pub fn handle_undrive(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let object = required_str(params, "object")?;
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
        &json!({
            "object": object,
            "all": all,
            "data_path": data_path,
            "index": index,
        }),
    )?;
    let list = removed
        .get("removed")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(json!({
        "object": object,
        "removed": list,
        "removed_count": list.len(),
        "remaining_count": removed.get("remaining_count").cloned().unwrap_or_else(|| json!(0)),
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("rig.define_controls", handle_define_controls);
    reg.register("rig.drive", handle_drive);
    reg.register("rig.undrive", handle_undrive);
}
