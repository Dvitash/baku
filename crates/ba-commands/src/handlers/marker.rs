//! Timeline marker handlers: `marker.list`, `marker.add`, `marker.move`, `marker.remove`,
//! `marker.bind_camera` and `marker.shots`.
//!
//! Markers are read and edited through RNA paths (`scene.timeline_markers[i]`); adding and
//! removing go through `ba_anim_op_json` ("marker_add" / "marker_remove"), which mirror
//! `timeline_markers.new/remove`. Shots are resolved in `crate::shots` the way Blender
//! switches the render camera.

use crate::handlers::session::map_shim_err;
use crate::shots::{self, MAX_FRAME, Marker};
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

/// TimeMarker.name holds 63 bytes plus the terminator.
const MAX_NAME_BYTES: usize = 63;

fn invalid(message: impl Into<String>, hint: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(hint)
}

fn param_i32(params: &Value, key: &str) -> Result<Option<i32>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                invalid(
                    format!("'{key}' must be an integer"),
                    "Pass a whole frame number.",
                )
            }),
    }
}

fn check_frame(key: &str, frame: i64) -> Result<i32, CommandError> {
    if frame.abs() > MAX_FRAME as i64 {
        return Err(invalid(
            format!("'{key}' resolves to frame {frame}, outside Blender's range"),
            format!("Marker frames must lie within -{MAX_FRAME}..{MAX_FRAME}."),
        ));
    }
    Ok(frame as i32)
}

fn scene_i32(eng: &BlenderEngine, path: &str, default: i32) -> i32 {
    shots::rna_value(eng, path)
        .and_then(|v| v.as_i64())
        .map_or(default, |v| v as i32)
}

/// The marker named by 'name' (and 'index' when several markers share the name).
fn find_marker(eng: &BlenderEngine, params: &Value) -> Result<Marker, CommandError> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let markers = shots::read_markers(eng);
    if let Some(index) = params.get("index").and_then(Value::as_u64) {
        return markers
            .into_iter()
            .find(|m| m.index as u64 == index && m.name == name)
            .ok_or_else(|| {
                shots::not_found(
                    &format!("No timeline marker '{name}' at index {index}"),
                    "Run marker.list for the names and indices of the scene's markers.",
                )
            });
    }
    let matches: Vec<&Marker> = markers.iter().filter(|m| m.name == name).collect();
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => {
            let names: Vec<&str> = markers.iter().map(|m| m.name.as_str()).collect();
            Err(shots::not_found(
                &format!("No timeline marker named '{name}'"),
                if names.is_empty() {
                    "The scene has no timeline markers; create one with marker.add.".to_string()
                } else {
                    format!("Markers in the scene: {}.", names.join(", "))
                },
            ))
        }
        many => Err(invalid(
            format!("{} timeline markers are named '{name}'", many.len()),
            format!(
                "Pass 'index' as well to pick one (indices {:?}, see marker.list).",
                many.iter().map(|m| m.index).collect::<Vec<_>>()
            ),
        )
        .with_details(json!({"markers": many.iter().map(|m| m.to_json()).collect::<Vec<_>>()}))),
    }
}

fn marker_at(eng: &BlenderEngine, index: usize) -> Result<Marker, CommandError> {
    shots::read_markers(eng)
        .into_iter()
        .find(|m| m.index == index)
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("Timeline marker {index} vanished after the edit"),
            )
        })
}

fn check_object(eng: &BlenderEngine, name: &str) -> Result<(), CommandError> {
    if shots::rna_value(eng, &format!("{}.name", shots::data_item("objects", name))).is_none() {
        return Err(shots::not_found(
            &format!("Object '{name}' not found"),
            "Bind an existing object (usually a camera); scene.inspect lists the objects.",
        ));
    }
    Ok(())
}

fn bind(eng: &BlenderEngine, index: usize, camera: Option<&str>) -> Result<(), CommandError> {
    if let Some(cam) = camera {
        check_object(eng, cam)?;
    }
    let value = camera.map_or(Value::Null, |c| Value::String(c.to_string()));
    eng.rna_set_any_json(
        &format!("scene.timeline_markers[{index}].camera"),
        &value.to_string(),
    )
    .map(|_| ())
    .map_err(map_shim_err)
}

fn handle_list(ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    let markers = shots::read_markers(ctx.engine);
    Ok(json!({
        "markers": markers.iter().map(Marker::to_json).collect::<Vec<_>>(),
        "count": markers.len(),
    }))
}

fn handle_add(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    if name.len() > MAX_NAME_BYTES {
        return Err(invalid(
            format!("Marker name is {} bytes long", name.len()),
            format!("Blender keeps at most {MAX_NAME_BYTES} bytes of a marker name; shorten it."),
        ));
    }
    let frame = match param_i32(params, "frame")? {
        Some(f) => check_frame("frame", f as i64)?,
        None => scene_i32(eng, "scene.frame_current", 1),
    };
    let camera = params.get("camera").and_then(Value::as_str);
    if let Some(cam) = camera {
        check_object(eng, cam)?;
    }
    let raw = eng
        .anim_op_json(
            "marker_add",
            &json!({"name": name, "frame": frame}).to_string(),
        )
        .map_err(map_shim_err)?;
    let index = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v["index"].as_u64())
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("Unexpected marker_add reply: {raw}"),
            )
        })? as usize;
    bind(eng, index, camera)?;
    Ok(json!({
        "marker": marker_at(eng, index)?.to_json(),
        "count": shots::read_markers(eng).len(),
    }))
}

fn handle_move(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let marker = find_marker(eng, params)?;
    let target = match (param_i32(params, "frame")?, param_i32(params, "offset")?) {
        (Some(frame), None) => check_frame("frame", frame as i64)?,
        (None, Some(offset)) => check_frame("offset", marker.frame as i64 + offset as i64)?,
        _ => {
            return Err(invalid(
                "marker.move needs exactly one of 'frame' or 'offset'",
                "Pass {\"frame\": 48} to move the marker to frame 48, or {\"offset\": -6} to shift it.",
            ));
        }
    };
    eng.rna_set_i32(
        &format!("scene.timeline_markers[{}].frame", marker.index),
        target,
    )
    .map_err(map_shim_err)?;
    Ok(json!({
        "marker": marker_at(eng, marker.index)?.to_json(),
        "previous_frame": marker.frame,
    }))
}

fn handle_remove(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let marker = find_marker(eng, params)?;
    eng.anim_op_json("marker_remove", &json!({"index": marker.index}).to_string())
        .map_err(map_shim_err)?;
    Ok(json!({
        "removed": marker.to_json(),
        "count": shots::read_markers(eng).len(),
    }))
}

fn handle_bind_camera(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let marker = find_marker(eng, params)?;
    let camera = match params.get("camera") {
        Some(Value::String(c)) => Some(c.as_str()),
        Some(Value::Null) => None,
        _ => {
            return Err(invalid(
                "'camera' is required",
                "Pass an object name to bind, or null to unbind.",
            ));
        }
    };
    bind(eng, marker.index, camera)?;
    Ok(json!({
        "marker": marker_at(eng, marker.index)?.to_json(),
        "previous_camera": marker.camera,
    }))
}

fn handle_shots(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let start = match param_i32(params, "frame_start")? {
        Some(f) => f,
        None => scene_i32(eng, "scene.frame_start", 1),
    };
    let end = match param_i32(params, "frame_end")? {
        Some(f) => f,
        None => scene_i32(eng, "scene.frame_end", 250),
    };
    if end < start {
        return Err(invalid(
            format!("frame_end ({end}) must be >= frame_start ({start})"),
            "Swap the bounds or leave them unset to use the scene range.",
        ));
    }
    let (shots, skipped) = shots::scene_shots(eng, start, end);
    Ok(json!({
        "shots": shots.iter().map(shots::Shot::to_json).collect::<Vec<_>>(),
        "skipped": skipped
            .iter()
            .map(|s| {
                let mut m = s.marker.to_json();
                m["reason"] = json!(s.reason);
                m
            })
            .collect::<Vec<_>>(),
        "frame_start": start,
        "frame_end": end,
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("marker.list", handle_list);
    reg.register("marker.add", handle_add);
    reg.register("marker.move", handle_move);
    reg.register("marker.remove", handle_remove);
    reg.register("marker.bind_camera", handle_bind_camera);
    reg.register("marker.shots", handle_shots);
}
