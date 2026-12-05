//! Animation handlers: keyframes, F-curve modifiers and evaluated poses.
//!
//! Key normalisation, component resolution, validation, batch expansion, ordering
//! and result shaping all happen in pure Rust. Blender-side execution that has no
//! C ABI primitive yet is isolated behind one adapter function per operation (the
//! `exec_*` functions below); each adapter is tagged SHIM_TODO + TEMP_PY_ADAPTER so
//! the lead can swap it for the C call and delete the matching Python constant.
//! No handler calls Python directly.
//
// SHIM_TODO(ba_anim_path_inspect_json: int32_t ba_anim_path_inspect_json(const char *payload_json, char **out_json));
// SHIM_TODO(ba_anim_keyframe_json:     int32_t ba_anim_keyframe_json(const char *payload_json, char **out_json));
// SHIM_TODO(ba_anim_fmodifier_json:    int32_t ba_anim_fmodifier_json(const char *payload_json, char **out_json));
// SHIM_TODO(ba_anim_pose_eval_json:    int32_t ba_anim_pose_eval_json(const char *payload_json, char **out_json));

use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const INTERPOLATIONS: [&str; 13] = [
    "CONSTANT", "LINEAR", "BEZIER", "SINE", "QUAD", "CUBIC", "QUART", "QUINT", "EXPO", "CIRC",
    "BACK", "BOUNCE", "ELASTIC",
];
const EASINGS: [&str; 4] = ["AUTO", "EASE_IN", "EASE_OUT", "EASE_IN_OUT"];
const FMODIFIER_TYPES: [&str; 5] = ["STEPPED", "NOISE", "CYCLES", "LIMITS", "GENERATOR"];

const PY_PRELUDE: &str = r#"
import bpy, json, math
from mathutils import Color, Euler, Matrix, Quaternion, Vector

P = json.loads(__BA_PARAMS__)

def fail(kind, message, **details):
    return {"ok": False, "error": {"kind": kind, "message": str(message), "details": details}}

def ok(value):
    return {"ok": True, "value": value}

def missing(name):
    return fail("not_found", "Object '%s' not found" % name, object=name,
                available=sorted(o.name for o in bpy.data.objects)[:50])

def jsonable(value, digits=5):
    if value is None or isinstance(value, bool) or isinstance(value, str):
        return value
    if isinstance(value, float):
        if not math.isfinite(value):
            return None
        return round(value, digits)
    if isinstance(value, int):
        return value
    if isinstance(value, (Vector, Euler, Color, Quaternion)):
        return [round(float(v), digits) for v in value]
    if isinstance(value, Matrix):
        return [[round(float(c), digits) for c in row] for row in value]
    if isinstance(value, (list, tuple)):
        return [jsonable(v, digits) for v in value]
    if hasattr(value, "__iter__") and not isinstance(value, (str, bytes, bytearray, dict)):
        try:
            return [jsonable(v, digits) for v in value]
        except Exception:
            return str(value)
    return str(value)

def custom_prop_key(path):
    if len(path) < 3 or not path.startswith("[") or not path.endswith("]"):
        return None
    inner = path[1:-1].strip()
    if len(inner) >= 2 and inner[0] == inner[-1] and inner[0] in "\"'":
        return inner[1:-1]
    return None

def is_array_like(value):
    return hasattr(value, "__len__") and not isinstance(value, (str, bytes, bytearray, dict))

def action_fcurves(action, slot):
    if action is None:
        return []
    if bool(getattr(action, "is_action_layered", False)):
        out = []
        handle = getattr(slot, "handle", None) if slot is not None else None
        for layer in action.layers:
            for strip in layer.strips:
                for bag in getattr(strip, "channelbags", ()):
                    if handle is not None and bag.slot_handle != handle:
                        continue
                    out.extend(bag.fcurves)
        return out
    return list(getattr(action, "fcurves", ()))

def object_fcurves(obj):
    ad = getattr(obj, "animation_data", None)
    if ad is None or ad.action is None:
        return []
    return action_fcurves(ad.action, getattr(ad, "action_slot", None))

def modifier_props(mod):
    skip = {"rna_type", "name", "type", "mute", "influence", "active",
            "show_expanded", "is_valid", "bl_rna"}
    props = {}
    for prop in mod.bl_rna.properties:
        if prop.identifier in skip or prop.is_readonly or bool(getattr(prop, "is_array", False)):
            continue
        if prop.type not in {"BOOLEAN", "INT", "FLOAT", "ENUM", "STRING"}:
            continue
        try:
            value = getattr(mod, prop.identifier)
        except (AttributeError, TypeError):
            continue
        if prop.type == "ENUM":
            props[prop.identifier] = str(value)
        elif prop.type == "INT":
            props[prop.identifier] = int(value)
        elif prop.type == "FLOAT":
            number = float(value)
            props[prop.identifier] = round(number, 6) if math.isfinite(number) else None
        elif prop.type == "BOOLEAN":
            props[prop.identifier] = bool(value)
        else:
            props[prop.identifier] = str(value)
    return props

def modifier_info(mod):
    return {"name": mod.name, "type": mod.type, "mute": bool(mod.mute),
            "influence": round(float(mod.influence), 6), "props": modifier_props(mod)}

def fcurve_info(fc, modifiers=None):
    selected = list(fc.modifiers) if modifiers is None else list(modifiers)
    return {"data_path": fc.data_path, "index": int(fc.array_index),
            "keyframe_count": len(fc.keyframe_points),
            "modifiers": [modifier_info(m) for m in selected]}

def set_path_value(obj, path, index, value):
    key = custom_prop_key(path)
    if key is not None:
        if index is not None and index >= 0:
            current = obj.get(key)
            values = list(current)
            values[index] = value
            obj[key] = values
        else:
            obj[key] = value
        return
    current = obj.path_resolve(path)
    if is_array_like(current):
        if index is None:
            raise ValueError("property is an array")
        current[index] = value
        return
    parts = path.split(".")
    target = obj
    for part in parts[:-1]:
        target = getattr(target, part)
    setattr(target, parts[-1], value)

def ensure_stepped(fc, frame_step, frame_offset):
    existing = [m for m in fc.modifiers if m.type == "STEPPED"]
    mod = existing[0] if existing else fc.modifiers.new(type="STEPPED")
    mod.frame_step = float(frame_step)
    mod.frame_offset = float(frame_offset)
    mod.mute = False
    mod.influence = 1.0

def configure_fcurves(obj, job):
    by_frame = {round(float(k["frame"]), 6): k for k in job["keys"]}
    touched = {int(i) for i in job["touched_indices"]}
    for fc in object_fcurves(obj):
        if fc.data_path != job["data_path"] or fc.array_index not in touched:
            continue
        for point in fc.keyframe_points:
            key = by_frame.get(round(float(point.co[0]), 6))
            if key is None:
                continue
            try:
                point.interpolation = key["interpolation"]
                if key["easing"]:
                    point.easing = key["easing"]
            except TypeError as exc:
                return fail("validation",
                            "Invalid interpolation/easing for '%s' on '%s': %s"
                            % (job["data_path"], obj.name, exc),
                            object=obj.name, data_path=job["data_path"])
        fc.update()
        if job["stepped"]:
            ensure_stepped(fc, job["frame_step"], job["frame_offset"])
    return None

def apply_modifier_props(mod, props):
    for key, value in props.items():
        prop = mod.bl_rna.properties.get(key)
        if prop is None:
            available = sorted(p.identifier for p in mod.bl_rna.properties
                               if not p.is_readonly and p.identifier not in {"rna_type"})
            return fail("validation",
                        "Unknown property '%s' for %s F-curve modifier" % (key, mod.type),
                        property=key, type=mod.type, available=available)
        if prop.is_readonly:
            return fail("validation",
                        "Property '%s' on %s F-curve modifier is read-only" % (key, mod.type),
                        property=key, type=mod.type)
        try:
            if prop.type == "BOOLEAN":
                coerced = bool(value)
            elif prop.type == "INT":
                coerced = int(value)
            elif prop.type == "FLOAT":
                coerced = float(value)
            elif prop.type == "STRING":
                coerced = str(value)
            else:
                coerced = value
            setattr(mod, key, coerced)
        except (TypeError, ValueError, AttributeError) as exc:
            details = {"property": key, "type": mod.type, "value": value}
            if prop.type == "ENUM":
                details["allowed"] = [item.identifier for item in prop.enum_items]
            return fail("validation",
                        "Invalid value for '%s' on %s F-curve modifier: %s" % (key, mod.type, exc),
                        **details)
    return None

def world_bbox_corners(obj):
    try:
        corners = [obj.matrix_world @ Vector(corner) for corner in obj.bound_box]
    except (AttributeError, TypeError, ValueError):
        return None
    if not corners:
        return None
    return [[round(float(c[axis]), 5) for axis in range(3)] for c in corners]

def custom_props(obj):
    skip = {"_RNA_UI", "cycles", "cycles_visibility"}
    props = {}
    for key in obj.keys():
        if key in skip or key.startswith("_"):
            continue
        try:
            props[key] = jsonable(obj[key])
        except Exception:
            props[key] = str(obj[key])
    return props
"#;

/// Inspect object existence, scene linkage and animatable path shapes.
const PY_INSPECT_PATHS: &str = r#"
def _op():
    scene = bpy.context.scene
    linked = {o.name for o in scene.objects}
    out = []
    for item in P["items"]:
        name = item["object"]
        path = item["path"]
        obj = bpy.data.objects.get(name)
        entry = {"object": name, "path": path, "exists": obj is not None}
        if obj is None:
            out.append(entry)
            continue
        entry["linked"] = name in linked
        entry["object_type"] = obj.type
        key = custom_prop_key(path)
        entry["custom"] = key is not None
        try:
            if key is not None:
                entry["custom_exists"] = key in obj
                current = obj.get(key)
            else:
                current = obj.path_resolve(path)
        except Exception as exc:
            entry["path_ok"] = False
            entry["message"] = ("Invalid animatable path '%s' on object '%s': %s"
                                % (path, obj.name, exc))
            out.append(entry)
            continue
        entry["path_ok"] = True
        entry["is_array"] = is_array_like(current)
        entry["length"] = len(current) if entry["is_array"] else 0
        out.append(entry)
    return ok({"scene": scene.name, "paths": out})
"#;

/// Insert the fully-resolved key plan and configure interpolation/stepped modifiers.
const PY_KEYFRAME_APPLY: &str = r#"
def _op():
    scene = bpy.context.scene
    previous = float(scene.frame_current) + float(getattr(scene, "frame_subframe", 0.0))
    paths_by_object = {}
    for job in P["jobs"]:
        paths = paths_by_object.setdefault(job["object"], [])
        if job["data_path"] not in paths:
            paths.append(job["data_path"])
    try:
        for job in P["jobs"]:
            obj = bpy.data.objects.get(job["object"])
            if obj is None:
                return missing(job["object"])
            for key in job["keys"]:
                try:
                    set_path_value(obj, job["data_path"], key["index"], key["value"])
                    kwargs = {"data_path": job["data_path"], "frame": key["frame"]}
                    if key["index"] is not None:
                        kwargs["index"] = key["index"]
                    obj.keyframe_insert(**kwargs)
                except Exception as exc:
                    return fail("validation",
                                "Cannot keyframe '%s' on '%s' at frame %s: %s"
                                % (job["data_path"], obj.name, key["frame"], exc),
                                object=obj.name, data_path=job["data_path"], frame=key["frame"])
            err = configure_fcurves(obj, job)
            if err is not None:
                return err
        report = {}
        for name, paths in paths_by_object.items():
            obj = bpy.data.objects.get(name)
            if obj is None:
                continue
            fcurves = [fcurve_info(fc) for fc in object_fcurves(obj) if fc.data_path in paths]
            ad = getattr(obj, "animation_data", None)
            action = getattr(ad, "action", None) if ad is not None else None
            report[name] = {"layered_action": bool(getattr(action, "is_action_layered", False)),
                            "fcurves": fcurves}
    finally:
        whole = int(math.floor(previous))
        scene.frame_set(whole, subframe=previous - whole)
    return ok({"previous_frame": previous, "objects": report})
"#;

/// Add/list/clear F-curve modifiers on an object's animated channels.
const PY_FMODIFIER_APPLY: &str = r#"
def _op():
    obj = bpy.data.objects.get(P["object"])
    if obj is None:
        return missing(P["object"])
    action = P["action"]
    name = P["name"]
    mod_type = P["type"]
    index = P["index"]
    fcurves = [fc for fc in object_fcurves(obj)
               if (P["data_path"] is None or fc.data_path == P["data_path"])
               and (index is None or index < 0 or fc.array_index == index)]
    removed = 0

    if action == "add":
        if not fcurves:
            return fail("not_found",
                        "No fcurves on '%s' match the requested filter" % obj.name,
                        object=obj.name, data_path=P["data_path"], index=index,
                        fcurves=sorted("%s[%d]" % (fc.data_path, fc.array_index)
                                       for fc in object_fcurves(obj)))
        for fc in fcurves:
            mod = None
            if name:
                mod = next((m for m in fc.modifiers if m.name == name), None)
                if mod is not None and mod.type != mod_type:
                    fc.modifiers.remove(mod)
                    mod = None
            if mod is None:
                mod = fc.modifiers.new(type=mod_type)
            if name:
                mod.name = name
            err = apply_modifier_props(mod, P["props"])
            if err is not None:
                return err
    elif action == "clear":
        for fc in fcurves:
            for mod in list(fc.modifiers):
                if name and mod.name != name:
                    continue
                if mod_type and mod.type != mod_type:
                    continue
                fc.modifiers.remove(mod)
                removed += 1

    reported = []
    for fc in fcurves:
        selected = [m for m in fc.modifiers
                    if (not name or m.name == name) and (not mod_type or m.type == mod_type)]
        reported.append(fcurve_info(fc, selected))
    return ok({"count": removed if action == "clear" else len(fcurves),
               "removed": removed, "fcurves": reported})
"#;

/// Evaluate the depsgraph at a (sub)frame and report world/local poses.
const PY_POSE_EVAL: &str = r#"
def _op():
    scene = bpy.context.scene
    names = P["objects"]
    if names:
        objects = []
        for name in names:
            obj = bpy.data.objects.get(name)
            if obj is None:
                return missing(name)
            objects.append(obj)
    else:
        objects = sorted(scene.objects, key=lambda o: o.name)
    previous = float(scene.frame_current) + float(getattr(scene, "frame_subframe", 0.0))
    whole = int(P["frame_whole"])
    subframe = float(P["frame_subframe"])
    evaluated = {}
    try:
        scene.frame_set(whole, subframe=subframe)
        depsgraph = bpy.context.evaluated_depsgraph_get()
        for obj in objects:
            ev = obj.evaluated_get(depsgraph)
            matrix = ev.matrix_world
            evaluated[obj.name] = {
                "type": ev.type,
                "location": jsonable(matrix.translation),
                "rotation_euler": jsonable(matrix.to_euler()),
                "scale": jsonable(matrix.to_scale()),
                "local_location": jsonable(ev.location),
                "local_rotation_euler": jsonable(ev.rotation_euler),
                "local_scale": jsonable(ev.scale),
                "matrix_world": [[round(float(c), 5) for c in row] for row in matrix],
                "world_bbox_corners": world_bbox_corners(ev),
                "custom_props": custom_props(ev),
            }
    finally:
        if not P["keep_frame"]:
            whole = int(math.floor(previous))
            scene.frame_set(whole, subframe=previous - whole)
    return ok({"previous_frame": previous, "objects": evaluated})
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

/// Execution step for `anim.keyframe`: report object existence/scene linkage and the
/// shape of each requested animatable path. Component/index decisions stay in Rust.
// SHIM_TODO(ba_anim_path_inspect_json: int32_t ba_anim_path_inspect_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_path_inspect(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_INSPECT_PATHS, payload)
}

/// Execution step for `anim.keyframe`: write an already-resolved key plan through
/// Blender's layered 5.x action API and configure interpolation/stepped modifiers.
// SHIM_TODO(ba_anim_keyframe_json: int32_t ba_anim_keyframe_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_keyframe(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_KEYFRAME_APPLY, payload)
}

/// Execution step for `anim.fmodifier`: add/list/clear F-curve modifiers and apply
/// already-validated RNA properties. Filtering/validation decisions stay in Rust.
// SHIM_TODO(ba_anim_fmodifier_json: int32_t ba_anim_fmodifier_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_fmodifier(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_FMODIFIER_APPLY, payload)
}

/// Execution step for `anim.pose_eval`: evaluate the depsgraph at a (sub)frame and
/// read world/local poses, bounds and custom properties. Frame restore logic is passed
/// in by Rust; arithmetic/shaping of the result happens in Rust.
// SHIM_TODO(ba_anim_pose_eval_json: int32_t ba_anim_pose_eval_json(const char *payload_json, char **out_json));
// TEMP_PY_ADAPTER
fn exec_pose_eval(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    run_temp_python(engine, PY_POSE_EVAL, payload)
}

fn py_error(res: &Value) -> CommandError {
    let err = res.get("error").cloned().unwrap_or(Value::Null);
    let kind = err.get("kind").and_then(Value::as_str).unwrap_or("");
    let code = match kind {
        "not_found" => ErrorCode::NotFound,
        "validation" => ErrorCode::ValidationError,
        "invalid_state" => ErrorCode::InvalidState,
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
            "not_found" => "Check the object name with `scene.inspect`; F-curve modifiers need existing keyframes.",
            "invalid_state" => "Object animations only apply once the object is linked into the current scene.",
            _ => "Run `ba describe <command>` to check paths, key formats and allowed values.",
        })
}

fn validation(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(
        "Run `ba describe <command>` to check required fields, units and allowed values.",
    )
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

#[derive(Clone)]
enum KeyValue {
    Scalar(f64),
    Vector(Vec<f64>),
}

#[derive(Clone)]
struct KeySpec {
    frame: f64,
    value: KeyValue,
    interpolation: String,
    easing: Option<String>,
}

struct JobInput {
    object: String,
    data_path: String,
    index: Option<i64>,
    keys: Vec<KeySpec>,
}

fn parse_interpolation(
    value: Option<&Value>,
    default: &str,
    context: &str,
) -> Result<String, CommandError> {
    let Some(raw) = value else {
        return Ok(default.to_string());
    };
    if raw.is_null() {
        return Ok(default.to_string());
    }
    let text = raw
        .as_str()
        .ok_or_else(|| validation(format!("{context} interpolation must be a string")))?;
    let upper = text.to_uppercase();
    if !INTERPOLATIONS.contains(&upper.as_str()) {
        return Err(validation(format!(
            "Invalid interpolation '{text}'; expected one of {INTERPOLATIONS:?}"
        ))
        .with_details(json!({"allowed": INTERPOLATIONS})));
    }
    Ok(upper)
}

fn parse_easing(value: Option<&Value>, context: &str) -> Result<Option<String>, CommandError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let text = raw
        .as_str()
        .ok_or_else(|| validation(format!("{context} easing must be a string")))?;
    let upper = text.to_uppercase();
    if !EASINGS.contains(&upper.as_str()) {
        return Err(validation(format!(
            "Invalid easing '{text}'; expected one of {EASINGS:?}"
        ))
        .with_details(json!({"allowed": EASINGS})));
    }
    Ok(Some(upper))
}

fn parse_keys(
    raw: &Value,
    default_interpolation: &str,
    object: &str,
    data_path: &str,
) -> Result<Vec<KeySpec>, CommandError> {
    let entries = match raw.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => {
            return Err(validation(format!(
                "Keys for '{data_path}' on '{object}' must be a non-empty list"
            ))
            .with_details(json!({"object": object, "data_path": data_path})));
        }
    };
    let mut keys = Vec::with_capacity(entries.len());
    for (position, entry) in entries.iter().enumerate() {
        let context = format!("Key #{position} for '{data_path}' on '{object}'");
        let (frame_value, value, interpolation, easing) = if entry.is_object() {
            let frame = entry.get("frame").ok_or_else(|| {
                validation(format!("{context} needs 'frame' and 'value'"))
                    .with_details(json!({"object": object, "data_path": data_path, "key": entry}))
            })?;
            let value = entry.get("value").ok_or_else(|| {
                validation(format!("{context} needs 'frame' and 'value'"))
                    .with_details(json!({"object": object, "data_path": data_path, "key": entry}))
            })?;
            (
                frame,
                value,
                entry.get("interpolation"),
                entry.get("easing"),
            )
        } else if let Some(items) = entry.as_array() {
            if items.len() < 2 {
                return Err(validation(format!(
                    "{context} must be [frame, value, interpolation?, easing?] or {{frame, value, ...}}"
                ))
                .with_details(json!({"object": object, "data_path": data_path, "key": entry})));
            }
            (&items[0], &items[1], items.get(2), items.get(3))
        } else {
            return Err(validation(format!(
                "{context} must be [frame, value, interpolation?, easing?] or {{frame, value, ...}}"
            ))
            .with_details(json!({"object": object, "data_path": data_path, "key": entry})));
        };

        let frame = finite_number(frame_value).ok_or_else(|| {
            validation(format!("{context} frame must be a finite number")).with_details(
                json!({"object": object, "data_path": data_path, "frame": frame_value}),
            )
        })?;
        let value = if let Some(items) = value.as_array() {
            if items.is_empty() {
                return Err(validation(format!("{context} has an empty value list"))
                    .with_details(json!({"object": object, "data_path": data_path})));
            }
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                let v = finite_number(item).ok_or_else(|| {
                    validation(format!("{context} must contain only numeric values")).with_details(
                        json!({"object": object, "data_path": data_path, "value": value}),
                    )
                })?;
                values.push(v);
            }
            KeyValue::Vector(values)
        } else {
            let v = finite_number(value).ok_or_else(|| {
                validation(format!("{context} value must be numeric or a numeric list"))
                    .with_details(json!({"object": object, "data_path": data_path, "value": value}))
            })?;
            KeyValue::Scalar(v)
        };
        let interpolation = parse_interpolation(interpolation, default_interpolation, &context)?;
        let easing = parse_easing(easing, &context)?;
        keys.push(KeySpec {
            frame,
            value,
            interpolation,
            easing,
        });
    }
    Ok(keys)
}

fn normalize_index(raw: Option<&Value>, context: &str) -> Result<Option<i64>, CommandError> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let index = value
                .as_i64()
                .ok_or_else(|| validation(format!("{context} index must be an integer")))?;
            Ok(if index < 0 { None } else { Some(index) })
        }
    }
}

fn parse_jobs(params: &Value, default_interpolation: &str) -> Result<Vec<JobInput>, CommandError> {
    let mut jobs = Vec::new();
    if let Some(batch) = params.get("batch") {
        if !batch.is_object() {
            return Err(validation(
                "'batch' must be a non-empty object of {object: {data_path: keys}}",
            )
            .with_details(json!({"batch": batch})));
        }
        let batch_map = batch.as_object().unwrap();
        if batch_map.is_empty() {
            return Err(validation(
                "'batch' must be a non-empty object of {object: {data_path: keys}}",
            ));
        }
        for (object_name, channels) in batch_map {
            let channel_map = channels.as_object().ok_or_else(|| {
                validation(format!(
                    "Batch entry for '{object_name}' must be a non-empty object of data paths"
                ))
            })?;
            if channel_map.is_empty() {
                return Err(validation(format!(
                    "Batch entry for '{object_name}' must be a non-empty object of data paths"
                )));
            }
            for (data_path, spec) in channel_map {
                let (raw_keys, index_raw, interpolation_raw) =
                    if spec.is_object() && spec.get("keys").is_some() {
                        (
                            spec.get("keys").unwrap(),
                            spec.get("index"),
                            spec.get("interpolation"),
                        )
                    } else {
                        (spec, None, None)
                    };
                let context = format!("'{data_path}' on '{object_name}'");
                let interpolation =
                    parse_interpolation(interpolation_raw, default_interpolation, &context)?;
                let index = normalize_index(index_raw, &context)?;
                let keys = parse_keys(raw_keys, &interpolation, object_name, data_path)?;
                jobs.push(JobInput {
                    object: object_name.clone(),
                    data_path: data_path.clone(),
                    index,
                    keys,
                });
            }
        }
        return Ok(jobs);
    }

    let object = required_str(params, "object")?.to_string();
    let data_path = required_str(params, "data_path")?.to_string();
    let index = normalize_index(params.get("index"), "Parameter")?;
    let keys = parse_keys(
        params.get("keys").unwrap_or(&Value::Null),
        default_interpolation,
        &object,
        &data_path,
    )?;
    jobs.push(JobInput {
        object,
        data_path,
        index,
        keys,
    });
    Ok(jobs)
}

fn component_indices(
    entry: &Value,
    value: &KeyValue,
    index: Option<usize>,
    object: &str,
    data_path: &str,
) -> Result<Vec<Option<usize>>, CommandError> {
    let is_array = entry
        .get("is_array")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let length = entry.get("length").and_then(Value::as_u64).unwrap_or(0) as usize;
    let custom = entry
        .get("custom")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match value {
        KeyValue::Vector(values) => {
            if index.is_some() {
                return Err(validation(format!(
                    "Provide either 'index' or a value list for '{data_path}', not both"
                ))
                .with_details(json!({"object": object, "data_path": data_path})));
            }
            if !is_array {
                if values.len() > 1 {
                    return Err(validation(format!(
                        "Property '{data_path}' on '{object}' is scalar; a value list is invalid"
                    ))
                    .with_details(json!({"object": object, "data_path": data_path})));
                }
                return Ok(vec![None]);
            }
            if values.len() > length {
                return Err(validation(format!(
                    "Value list for '{data_path}' on '{object}' has {} components but the property has {length}",
                    values.len()
                ))
                .with_details(json!({"object": object, "data_path": data_path, "components": values.len(), "length": length})));
            }
            Ok((0..values.len()).map(Some).collect())
        }
        KeyValue::Scalar(_) => {
            if custom {
                match index {
                    Some(idx) => {
                        if !is_array {
                            return Err(validation(format!(
                                "Custom property '{}' on '{object}' is scalar; index {idx} is invalid",
                                custom_prop_name(data_path)
                            ))
                            .with_details(json!({"object": object, "data_path": data_path, "index": idx})));
                        }
                        if idx >= length {
                            return Err(validation(format!(
                                "Index {idx} out of range for custom property '{}' ({length} components)",
                                custom_prop_name(data_path)
                            ))
                            .with_details(json!({"object": object, "data_path": data_path, "index": idx})));
                        }
                        Ok(vec![Some(idx)])
                    }
                    None => Ok(vec![if is_array { Some(0) } else { None }]),
                }
            } else if is_array {
                let idx = index.unwrap_or(0);
                if idx >= length {
                    return Err(validation(format!(
                        "Index {idx} out of range for '{data_path}' on '{object}' ({length} components)"
                    ))
                    .with_details(json!({"object": object, "data_path": data_path, "index": idx})));
                }
                Ok(vec![Some(idx)])
            } else {
                if let Some(idx) = index {
                    return Err(validation(format!(
                        "Property '{data_path}' on '{object}' is scalar; index {idx} is invalid"
                    ))
                    .with_details(
                        json!({"object": object, "data_path": data_path, "index": idx}),
                    ));
                }
                Ok(vec![None])
            }
        }
    }
}

fn custom_prop_name(data_path: &str) -> String {
    let trimmed = data_path.trim();
    if trimmed.len() >= 3 && trimmed.starts_with('[') && trimmed.ends_with(']') {
        return trimmed[1..trimmed.len() - 1]
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
    }
    data_path.to_string()
}

fn value_at(value: &KeyValue, component: Option<usize>) -> f64 {
    match value {
        KeyValue::Scalar(v) => *v,
        KeyValue::Vector(values) => values[component.unwrap_or(0)],
    }
}

/// `anim.keyframe`: single or batch keyframe insertion with stepped-on-2s support.
pub fn handle_keyframe(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let default_interpolation =
        parse_interpolation(params.get("interpolation"), "BEZIER", "Parameter")?;
    let stepped_param = optional_bool(params, "stepped_on_2s", false);
    let frame_step = match params.get("frame_step") {
        None | Some(Value::Null) => 2.0,
        Some(value) => {
            let step = finite_number(value)
                .ok_or_else(|| validation("frame_step must be a finite number >= 1"))?;
            if step < 1.0 {
                return Err(validation(format!(
                    "frame_step must be a finite number >= 1 (got {step})"
                ))
                .with_details(json!({"frame_step": step})));
            }
            step
        }
    };
    let frame_step_present = matches!(params.get("frame_step"), Some(value) if !value.is_null());
    let stepped = stepped_param || frame_step_present;
    let frame_offset = match params.get("frame_offset") {
        None | Some(Value::Null) => 1.0,
        Some(value) => finite_number(value)
            .ok_or_else(|| validation("frame_offset must be a finite number"))?,
    };
    let jobs = parse_jobs(params, &default_interpolation)?;

    let items: Vec<Value> = jobs
        .iter()
        .map(|job| json!({"object": job.object, "path": job.data_path}))
        .collect();
    let inspect = exec_path_inspect(ctx.engine, &json!({"items": items}))?;
    let inspected = inspect
        .get("paths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if inspected.len() != jobs.len() {
        return Err(CommandError::new(
            ErrorCode::InternalError,
            "Animation path inspection returned the wrong number of entries",
        ));
    }

    struct ResolvedJob {
        object: String,
        data_path: String,
        keys: Vec<Value>,
        touched: BTreeSet<i64>,
    }
    let mut resolved: Vec<ResolvedJob> = Vec::with_capacity(jobs.len());
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut frames: Vec<f64> = Vec::new();

    for (job, entry) in jobs.iter().zip(inspected.iter()) {
        if entry.get("exists").and_then(Value::as_bool) != Some(true) {
            return Err(CommandError::new(
                ErrorCode::NotFound,
                format!("Object '{}' not found", job.object),
            )
            .with_hint("Create the object first (e.g. `object.create`) and link it into the scene.")
            .with_details(json!({"object": job.object})));
        }
        if entry.get("linked").and_then(Value::as_bool) != Some(true) {
            let scene = inspect
                .get("scene")
                .and_then(Value::as_str)
                .unwrap_or("Scene");
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("Object '{}' is not linked into scene '{scene}'", job.object),
            )
            .with_hint("Link the object into the scene before keyframing it.")
            .with_details(json!({"object": job.object, "scene": scene})));
        }
        if entry.get("path_ok").and_then(Value::as_bool) != Some(true) {
            let message = entry
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Invalid animatable path");
            return Err(validation(message.to_string())
                .with_details(json!({"object": job.object, "data_path": job.data_path})));
        }
        let index = job.index.map(|i| i as usize);
        let mut records = Vec::new();
        let mut touched = BTreeSet::new();
        for key in &job.keys {
            let components =
                component_indices(entry, &key.value, index, &job.object, &job.data_path)?;
            frames.push(key.frame);
            for component in components {
                let value = value_at(&key.value, component);
                let idx = component.map(|c| c as i64);
                if let Some(c) = idx {
                    touched.insert(c);
                } else {
                    touched.insert(0);
                }
                records.push(json!({
                    "frame": key.frame,
                    "index": idx,
                    "value": value,
                    "interpolation": key.interpolation,
                    "easing": key.easing,
                }));
            }
        }
        *counts.entry(job.object.clone()).or_insert(0) += records.len();
        resolved.push(ResolvedJob {
            object: job.object.clone(),
            data_path: job.data_path.clone(),
            keys: records,
            touched,
        });
    }

    let apply_jobs: Vec<Value> = resolved
        .iter()
        .map(|job| {
            json!({
                "object": job.object,
                "data_path": job.data_path,
                "keys": job.keys,
                "touched_indices": job.touched.iter().copied().collect::<Vec<i64>>(),
                "stepped": stepped,
                "frame_step": frame_step,
                "frame_offset": frame_offset,
            })
        })
        .collect();
    let applied = exec_keyframe(ctx.engine, &json!({"jobs": apply_jobs}))?;
    let report = applied
        .get("objects")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut objects = Vec::new();
    for (name, count) in &counts {
        let info = report.get(name).cloned().unwrap_or_else(|| json!({}));
        objects.push(json!({
            "name": name,
            "keys_inserted": count,
            "layered_action": info.get("layered_action").cloned().unwrap_or_else(|| json!(false)),
            "fcurves": info.get("fcurves").cloned().unwrap_or_else(|| json!([])),
        }));
    }
    let frame_range = if frames.is_empty() {
        Value::Null
    } else {
        let lo = frames.iter().cloned().fold(f64::INFINITY, f64::min);
        let hi = frames.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        json!([round5(lo), round5(hi)])
    };
    let previous = applied
        .get("previous_frame")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok(json!({
        "keys_inserted": resolved.iter().map(|j| j.keys.len()).sum::<usize>(),
        "objects": objects,
        "frame_range": frame_range,
        "stepped": stepped,
        "stepped_frame_step": if stepped { json!(frame_step) } else { Value::Null },
        "previous_frame": round5(previous),
    }))
}

fn round5(value: f64) -> f64 {
    (value * 100000.0).round() / 100000.0
}

/// `anim.fmodifier`: add, list or clear F-curve modifiers.
pub fn handle_fmodifier(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let object = required_str(params, "object")?;
    let action = optional_str(params, "action")
        .unwrap_or("add")
        .to_lowercase();
    if !matches!(action.as_str(), "add" | "list" | "clear") {
        return Err(validation(format!(
            "Invalid action '{action}'; expected add, list, or clear"
        ))
        .with_details(json!({"action": action})));
    }
    let modifier_type = optional_str(params, "type").map(|s| s.to_string());
    if action == "add" {
        let Some(kind) = &modifier_type else {
            return Err(validation("'type' is required when action='add'")
                .with_details(json!({"available": FMODIFIER_TYPES})));
        };
        if !FMODIFIER_TYPES.contains(&kind.as_str()) {
            return Err(
                validation(format!("Invalid F-curve modifier type '{kind}'"))
                    .with_details(json!({"available": FMODIFIER_TYPES})),
            );
        }
    } else if let Some(kind) = &modifier_type {
        if !FMODIFIER_TYPES.contains(&kind.as_str()) {
            return Err(
                validation(format!("Invalid F-curve modifier type '{kind}'"))
                    .with_details(json!({"available": FMODIFIER_TYPES})),
            );
        }
    }
    let props = match params.get("props") {
        None | Some(Value::Null) => json!({}),
        Some(value) if value.is_object() => value.clone(),
        Some(value) => {
            return Err(
                validation("'props' must be an object of modifier RNA properties")
                    .with_details(json!({"props": value})),
            );
        }
    };
    let data_path = optional_str(params, "data_path");
    let index = params.get("index").and_then(Value::as_i64);
    let name = optional_str(params, "name");

    let result = exec_fmodifier(
        ctx.engine,
        &json!({
            "object": object,
            "action": action,
            "type": modifier_type,
            "name": name,
            "data_path": data_path,
            "index": index,
            "props": props,
        }),
    )?;
    Ok(json!({
        "object": object,
        "action": action,
        "count": result.get("count").cloned().unwrap_or_else(|| json!(0)),
        "removed": result.get("removed").cloned().unwrap_or_else(|| json!(0)),
        "fcurves": result.get("fcurves").cloned().unwrap_or_else(|| json!([])),
    }))
}

/// `anim.pose_eval`: evaluate the depsgraph and report poses/bounds/controls.
pub fn handle_pose_eval(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let frame_value = params
        .get("frame")
        .ok_or_else(|| validation("Parameter 'frame' is required"))?;
    let frame = finite_number(frame_value).ok_or_else(|| {
        validation("frame must be a finite number").with_details(json!({"frame": frame_value}))
    })?;
    let names: Option<Vec<String>> = match params.get("objects") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let list = value.as_array().ok_or_else(|| {
                validation("Parameter 'objects' must be an array of object names")
            })?;
            let mut names = Vec::with_capacity(list.len());
            for item in list {
                match item.as_str() {
                    Some(s) if !s.is_empty() => names.push(s.to_string()),
                    _ => {
                        return Err(validation(
                            "Parameter 'objects' must contain non-empty object names",
                        ));
                    }
                }
            }
            if names.is_empty() { None } else { Some(names) }
        }
    };
    let keep_frame = optional_bool(params, "keep_frame", false);

    let whole = frame.floor();
    let result = exec_pose_eval(
        ctx.engine,
        &json!({
            "frame_whole": whole as i64,
            "frame_subframe": frame - whole,
            "objects": names,
            "keep_frame": keep_frame,
        }),
    )?;
    let previous = result
        .get("previous_frame")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut objects = result
        .get("objects")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Bounding-box arithmetic is pure Rust: the adapter only returns world corners.
    for entry in objects.values_mut() {
        shape_world_bbox(entry);
    }
    let count = objects.len();
    Ok(json!({
        "frame": frame_value,
        "previous_frame": round5(previous),
        "restored_frame": if keep_frame { Value::Null } else { json!(round5(previous)) },
        "keep_frame": keep_frame,
        "count": count,
        "objects": objects,
    }))
}

fn shape_world_bbox(entry: &mut Value) {
    let bbox = match entry.get("world_bbox_corners") {
        Some(Value::Array(corners)) if !corners.is_empty() => {
            let mut points: Vec<[f64; 3]> = Vec::with_capacity(corners.len());
            for corner in corners {
                let Some(xyz) = corner.as_array() else {
                    points.clear();
                    break;
                };
                let (Some(x), Some(y), Some(z)) = (
                    xyz.first().and_then(Value::as_f64),
                    xyz.get(1).and_then(Value::as_f64),
                    xyz.get(2).and_then(Value::as_f64),
                ) else {
                    points.clear();
                    break;
                };
                points.push([x, y, z]);
            }
            if points.is_empty() {
                Value::Null
            } else {
                let mut min = [f64::INFINITY; 3];
                let mut max = [f64::NEG_INFINITY; 3];
                for point in &points {
                    for axis in 0..3 {
                        min[axis] = min[axis].min(point[axis]);
                        max[axis] = max[axis].max(point[axis]);
                    }
                }
                let center = [0, 1, 2].map(|axis| round5((min[axis] + max[axis]) / 2.0));
                json!({
                    "min": [round5(min[0]), round5(min[1]), round5(min[2])],
                    "max": [round5(max[0]), round5(max[1]), round5(max[2])],
                    "center": center,
                    "dimensions": [
                        round5(max[0] - min[0]),
                        round5(max[1] - min[1]),
                        round5(max[2] - min[2])
                    ],
                })
            }
        }
        _ => Value::Null,
    };
    if let Some(map) = entry.as_object_mut() {
        map.remove("world_bbox_corners");
        map.insert("world_bbox".into(), bbox);
    }
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("anim.keyframe", handle_keyframe);
    reg.register("anim.fmodifier", handle_fmodifier);
    reg.register("anim.pose_eval", handle_pose_eval);
}
