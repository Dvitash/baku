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

use crate::handlers::scene::{rna_key, rna_opt};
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

fn exec_path_inspect(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut paths = Vec::with_capacity(items.len());
    let mut scene_name = "Scene".to_string();
    for item in &items {
        let obj = item.get("object").and_then(Value::as_str).unwrap_or("");
        let dp = item.get("path").and_then(Value::as_str).unwrap_or("");
        let raw = engine
            .anim_op_json(
                "path_inspect",
                &json!({"object": obj, "data_path": dp}).to_string(),
            )
            .map_err(map_shim_err)?;
        let val: Value = serde_json::from_str(&raw).map_err(|e| {
            CommandError::new(
                ErrorCode::InternalError,
                format!("Invalid path_inspect JSON: {e}"),
            )
        })?;
        if let Some(s) = val.get("scene").and_then(Value::as_str) {
            scene_name = s.to_string();
        }
        paths.push(val);
    }
    Ok(json!({"scene": scene_name, "paths": paths}))
}

fn exec_keyframe(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let jobs = payload
        .get("jobs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut tracks = Vec::new();
    for job in &jobs {
        let obj = job.get("object").and_then(Value::as_str).unwrap_or("");
        let dp = job.get("data_path").and_then(Value::as_str).unwrap_or("");
        let stepped = job.get("stepped").and_then(Value::as_bool).unwrap_or(false);
        let frame_step = job.get("frame_step").and_then(Value::as_f64);
        let frame_offset = job.get("frame_offset").and_then(Value::as_f64);
        let keys = job
            .get("keys")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // Group keys by index
        let mut by_idx: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
        for k in keys {
            let idx = k.get("index").and_then(Value::as_i64).unwrap_or(0);
            by_idx.entry(idx).or_default().push(k);
        }
        for (idx, idx_keys) in by_idx {
            let mut tr = json!({
                "object": obj,
                "data_path": dp,
                "index": idx,
                "keys": idx_keys,
            });
            if stepped {
                if let Some(fs) = frame_step {
                    tr["stepped_frame_step"] = json!(fs);
                }
                if let Some(fo) = frame_offset {
                    tr["stepped_frame_offset"] = json!(fo);
                }
            }
            tracks.push(tr);
        }
    }
    // The depsgraph skips objects disabled in viewports (hide_viewport), so the frame
    // re-evaluation in the shim would leave their keyed properties stale. Enable them for
    // the insertion and evaluation, then restore the flag.
    let mut hidden: Vec<String> = Vec::new();
    for job in &jobs {
        let obj = job.get("object").and_then(Value::as_str).unwrap_or("");
        let path = format!("{}.hide_viewport", rna_key(obj));
        if !hidden.iter().any(|h| h == obj) && rna_opt(engine, &path) == Some(Value::Bool(true)) {
            engine.rna_set_bool(&path, false).map_err(map_shim_err)?;
            hidden.push(obj.to_string());
        }
    }
    // Without hidden objects the frame re-evaluation is left to the next command that needs
    // it (evaluate: false); hidden ones are evaluated now, while enabled.
    let evaluate = !hidden.is_empty();
    let result = engine
        .anim_op_json(
            "keyframe",
            &json!({"tracks": tracks, "evaluate": evaluate}).to_string(),
        )
        .map_err(map_shim_err);
    for obj in &hidden {
        engine
            .rna_set_bool(&format!("{}.hide_viewport", rna_key(obj)), true)
            .map_err(map_shim_err)?;
    }
    let raw = result?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid keyframe JSON: {e}"),
        )
    })
}

fn exec_fmodifier(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let raw = engine
        .anim_op_json("fmodifier", &payload.to_string())
        .map_err(|e| {
            map_shim_err(e)
                .with_hint("Check object names and F-modifier properties with scene.inspect.")
        })?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid fmodifier JSON: {e}"),
        )
    })
}

fn exec_pose_eval(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let raw = engine
        .anim_op_json("pose_eval", &payload.to_string())
        .map_err(|e| map_shim_err(e).with_hint("Check object names with scene.inspect."))?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid pose_eval JSON: {e}"),
        )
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

/// `anim.keyframe`: single or batch keyframe insertion with optional stepped timing.
pub fn handle_keyframe(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let default_interpolation =
        parse_interpolation(params.get("interpolation"), "BEZIER", "Parameter")?;
    let include_all_fcurves = optional_bool(params, "include_all_fcurves", false);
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
    let stepped = frame_step_present;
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
    crate::eval::mark_if_deferred(ctx.state, &applied, crate::eval::Pending::NewFrame);
    let report = applied
        .get("objects")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut touched_by_obj: BTreeMap<String, BTreeSet<(String, i64)>> = BTreeMap::new();
    for job in &resolved {
        let set = touched_by_obj.entry(job.object.clone()).or_default();
        for &idx in &job.touched {
            set.insert((job.data_path.clone(), idx));
        }
    }
    let mut objects = Vec::new();
    for (name, count) in &counts {
        let info = report.get(name).cloned().unwrap_or_else(|| json!({}));
        let all_fcurves = info
            .get("fcurves")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let fcurves = if include_all_fcurves {
            all_fcurves
        } else {
            let touched = touched_by_obj.get(name);
            all_fcurves
                .into_iter()
                .filter(|fc| {
                    let dp = fc.get("data_path").and_then(Value::as_str).unwrap_or("");
                    let idx = fc.get("index").and_then(Value::as_i64).unwrap_or(0);
                    touched.is_some_and(|set| set.contains(&(dp.to_string(), idx)))
                })
                .collect()
        };
        objects.push(json!({
            "name": name,
            "keys_inserted": count,
            "layered_action": info.get("layered_action").cloned().unwrap_or(Value::Bool(false)),
            "fcurves": fcurves,
        }));
    }
    let (frame_start, frame_end) = if frames.is_empty() {
        (Value::Null, Value::Null)
    } else {
        let lo = frames.iter().cloned().fold(f64::INFINITY, f64::min);
        let hi = frames.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        (json!(round5(lo)), json!(round5(hi)))
    };
    let previous = applied
        .get("previous_frame")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok(json!({
        "keys_inserted": resolved.iter().map(|j| j.keys.len()).sum::<usize>(),
        "objects": objects,
        "frame_start": frame_start,
        "frame_end": frame_end,
        "stepped": stepped,
        "frame_step": if stepped { json!(frame_step) } else { Value::Null },
        "frame_offset": if stepped { json!(frame_offset) } else { Value::Null },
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
    } else if let Some(kind) = &modifier_type
        && !FMODIFIER_TYPES.contains(&kind.as_str())
    {
        return Err(
            validation(format!("Invalid F-curve modifier type '{kind}'"))
                .with_details(json!({"available": FMODIFIER_TYPES})),
        );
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
    // Like scene.object_inspect, no frame means the scene's current frame.
    let frame_value = match params.get("frame") {
        Some(value) => value.clone(),
        None => {
            let frame = crate::handlers::scene::rna_opt(ctx.engine, "scene.frame_current")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let subframe = crate::handlers::scene::rna_opt(ctx.engine, "scene.frame_subframe")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            json!(round5(frame + subframe))
        }
    };
    let frame = finite_number(&frame_value).ok_or_else(|| {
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
    let by_name = result
        .get("objects")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Bounding-box arithmetic is pure Rust: the adapter only returns world corners.
    let objects: Vec<Value> = by_name
        .into_iter()
        .map(|(name, mut entry)| {
            shape_world_bbox(&mut entry);
            if let Some(entry) = entry.as_object_mut() {
                entry.insert("name".into(), json!(name));
            }
            entry
        })
        .collect();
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
