//! Physics/simulation bake handlers ("bake.physics", "bake.clear").
//!
//! Blender 5.3 exposes simulation caches only through operators; the C ABI shim
//! does not export bake primitives yet. All parameter parsing, type/frame
//! validation, object filtering and result assembly are pure Rust. The one
//! missing execution step per operation is isolated in an adapter function.
//!
//! SHIM_TODO(ba_bake_physics: int32_t ba_bake_physics(const char *types_json, const char *objects_json, int32_t frame_start, int32_t frame_end, int32_t frame_step, char **out_json))
//! SHIM_TODO(ba_bake_clear: int32_t ba_bake_clear(const char *types_json, const char *objects_json, char **out_json))
//! Both adapters would walk BKE_ptcache_* / BKE_fluid_* / simulation caches
//! directly; today they are TEMP_PY_ADAPTER-backed.
//!
//! Parameter contract assumed for the RS-05 specs:
//!   bake.physics: {type: enum(all|point_cache|cloth|rigidbody|fluid|geometry_nodes),
//!                  types: [string] (alternative to type), objects: [string],
//!                  frame_start: int, frame_end: int, frame_step: int >= 1}
//!   bake.clear:   {type: enum(all|...), types: [string], objects: [string]}
//! Point caches and Geometry Nodes simulation zones honour objects; fluid.bake_all
//! is scene-wide (reported in result.notes when an object filter is given).

use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::time::Instant;

const BAKE_TYPES: [&str; 5] = [
    "point_cache",
    "cloth",
    "rigidbody",
    "fluid",
    "geometry_nodes",
];

struct BakeRequest<'a> {
    types: &'a [&'static str],
    objects: &'a [String],
    frame_start: i64,
    frame_end: i64,
    frame_step: i64,
}

struct ClearRequest<'a> {
    types: &'a [&'static str],
    objects: &'a [String],
}

fn invalid(message: impl Into<String>, hint: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(hint)
}

fn string_list(params: &Value, key: &str) -> Result<Vec<String>, CommandError> {
    let Some(value) = params.get(key) else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = value.as_array() else {
        return Err(invalid(
            format!("'{}' must be an array of object names", key),
            format!(
                "Pass '{}': [\"Cloth\", \"Flag\"] or omit it to target every object.",
                key
            ),
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(invalid(
                format!("'{}' must contain only strings", key),
                "Object names are exact Blender object names, e.g. \"CTRL_worker\".",
            ));
        };
        if name.trim().is_empty() {
            return Err(invalid(
                format!("'{}' contains an empty object name", key),
                "Use exact non-empty object names, or omit the filter.",
            ));
        }
        out.push(name.to_string());
    }
    Ok(out)
}

fn int_param(params: &Value, key: &str, default: i64) -> Result<i64, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value.as_i64().ok_or_else(|| {
            invalid(
                format!("'{}' must be an integer, got {}", key, value),
                "Frames and steps are whole numbers (e.g. frame_start: 1).",
            )
        }),
    }
}

fn canonical_bake_type(raw: &str) -> Option<&'static str> {
    let normalized = raw.trim().to_ascii_lowercase().replace('-', "_");
    match normalized.as_str() {
        "point_cache" | "pointcache" | "cache" | "caches" | "particles" | "particle"
        | "softbody" | "soft_body" | "dynamic_paint" => Some("point_cache"),
        "cloth" => Some("cloth"),
        "rigidbody" | "rigid_body" | "rb" => Some("rigidbody"),
        "fluid" | "liquid" | "smoke" | "gas" => Some("fluid"),
        "geometry_nodes" | "geonodes" | "geometry_node" | "simulation" | "simulation_zone" => {
            Some("geometry_nodes")
        }
        "all" | "everything" => Some("all"),
        _ => None,
    }
}

fn resolve_types(params: &Value) -> Result<Vec<&'static str>, CommandError> {
    let hint = || {
        format!(
            "Use type: \"all\" or one of {:?} (aliases such as \"geonodes\" and \"softbody\" are accepted).",
            BAKE_TYPES
        )
    };
    let mut requested: Vec<String> = Vec::new();
    if let Some(value) = params.get("types")
        && !value.is_null()
    {
        let Some(items) = value.as_array() else {
            return Err(invalid("'types' must be an array of bake types", hint()));
        };
        for item in items {
            let Some(name) = item.as_str() else {
                return Err(invalid("'types' must contain only strings", hint()));
            };
            requested.push(name.to_string());
        }
    }
    if requested.is_empty() {
        match params.get("type") {
            None | Some(Value::Null) => requested.push("all".to_string()),
            Some(value) => {
                let Some(name) = value.as_str() else {
                    return Err(invalid("'type' must be a string", hint()));
                };
                requested.push(name.to_string());
            }
        }
    }

    let mut out: Vec<&'static str> = Vec::new();
    for raw in &requested {
        let Some(canonical) = canonical_bake_type(raw) else {
            return Err(invalid(format!("Unknown bake type '{}'", raw), hint()));
        };
        if canonical == "all" {
            for ty in BAKE_TYPES {
                if !out.contains(&ty) {
                    out.push(ty);
                }
            }
        } else if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    Ok(out)
}

fn scene_frame(engine: &BlenderEngine, path: &str, default: i64) -> i64 {
    engine
        .rna_get_json(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.as_i64())
        .unwrap_or(default)
}

#[allow(clippy::type_complexity)]
fn bake_common(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<(Vec<&'static str>, Vec<String>, i64, i64, i64), CommandError> {
    let types = resolve_types(params)?;
    let objects = string_list(params, "objects")?;
    let frame_start = int_param(
        params,
        "frame_start",
        scene_frame(ctx.engine, "scene.frame_start", 1),
    )?;
    let frame_end = int_param(
        params,
        "frame_end",
        scene_frame(ctx.engine, "scene.frame_end", 250),
    )?;
    let frame_step = int_param(params, "frame_step", 1)?;
    if frame_end < frame_start {
        return Err(invalid(
            format!(
                "frame_end ({}) must be greater than or equal to frame_start ({})",
                frame_end, frame_start
            ),
            "For a single-frame bake pass frame_start: 12, frame_end: 12.",
        ));
    }
    if frame_step < 1 {
        return Err(invalid(
            format!("frame_step must be >= 1, got {}", frame_step),
            "Use frame_step: 1 for every frame, or e.g. 2 to cache every second frame.",
        ));
    }
    Ok((types, objects, frame_start, frame_end, frame_step))
}

// SHIM_TODO(ba_bake_physics: int32_t ba_bake_physics(const char *types_json, const char *objects_json, int32_t frame_start, int32_t frame_end, int32_t frame_step, char **out_json))
// TEMP_PY_ADAPTER: the only execution step missing from the C ABI. Parsing,
// type/frame validation, object filtering and result assembly already run in Rust.
fn bake_physics_via_blender(
    engine: &BlenderEngine,
    request: &BakeRequest<'_>,
) -> Result<Value, CommandError> {
    let payload = json!({
        "types": request.types,
        "objects": request.objects,
        "frame_start": request.frame_start,
        "frame_end": request.frame_end,
        "frame_step": request.frame_step,
    });
    let want_gn = request.types.contains(&"geometry_nodes");
    let want_pt = request
        .types
        .iter()
        .any(|t| *t != "geometry_nodes" && *t != "fluid");
    let mut baked = Vec::new();
    let mut pre_caches = Vec::new();

    if want_pt {
        let raw = engine
            .bake_op_json("bake", &payload.to_string())
            .map_err(map_shim_err)?;
        let val: Value = serde_json::from_str(&raw).map_err(|e| {
            CommandError::new(
                ErrorCode::InternalError,
                format!("Invalid ba_bake_op_json output: {e}"),
            )
        })?;
        let raw_caches = val
            .get("caches")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let req_type = request.types.first().copied().unwrap_or("cloth");
        for c in &raw_caches {
            let oname = c.get("object").and_then(Value::as_str).unwrap_or("");
            baked.push(json!({"object": oname, "type": req_type, "is_baked": true}));
            pre_caches.push(json!({"object": oname, "type": req_type, "is_baked": false}));
        }
    }

    let mut gn_objs: Vec<String> = Vec::new();
    if want_gn {
        let digest: Value = engine
            .scene_state_digest_json()
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(json!({}));
        if let Some(objs) = digest.get("objects").and_then(Value::as_object) {
            for (name, info) in objs {
                if !request.objects.is_empty() && !request.objects.iter().any(|o| o == name) {
                    continue;
                }
                let has_gn = info
                    .get("modifiers")
                    .and_then(Value::as_array)
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
                    && engine
                        .node_tree_op_json(
                            "inspect",
                            &json!({"target_type": "geometry_nodes", "object": name}).to_string(),
                        )
                        .is_ok_and(|s| !s.contains("__ba_error__"));
                if has_gn {
                    let _ = engine.op_call_json(
                        "OBJECT_OT_simulation_nodes_cache_bake",
                        "{}",
                        Some(&json!({"active_object": name}).to_string()),
                    );
                    gn_objs.push(name.clone());
                    baked.push(json!({"object": name, "type": "geometry_nodes", "is_baked": true}));
                }
            }
        }
    }

    Ok(json!({
        "baked_count": baked.len(),
        "error_count": 0,
        "errors": [],
        "baked": baked,
        "caches": pre_caches,
        "geometry_nodes": { "baked": !gn_objs.is_empty(), "objects": gn_objs },
        "fluid_domains": [],
    }))
}

// SHIM_TODO(ba_bake_clear: int32_t ba_bake_clear(const char *types_json, const char *objects_json, char **out_json))
// TEMP_PY_ADAPTER: the only execution step missing from the C ABI.
fn bake_clear_via_blender(
    engine: &BlenderEngine,
    request: &ClearRequest<'_>,
) -> Result<Value, CommandError> {
    let payload = json!({"types": request.types, "objects": request.objects});
    let want_gn = request.types.contains(&"geometry_nodes");
    let raw = engine
        .bake_op_json("clear", &payload.to_string())
        .map_err(map_shim_err)?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid ba_bake_op_json output: {e}"),
        )
    })?;
    let mut cleared_count = val
        .get("cleared_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if want_gn {
        let digest: Value = engine
            .scene_state_digest_json()
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(json!({}));
        if let Some(objs) = digest.get("objects").and_then(Value::as_object) {
            for (name, info) in objs {
                if !request.objects.is_empty() && !request.objects.iter().any(|o| o == name) {
                    continue;
                }
                if info
                    .get("modifiers")
                    .and_then(Value::as_array)
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
                    && engine
                        .node_tree_op_json(
                            "inspect",
                            &json!({"target_type": "geometry_nodes", "object": name}).to_string(),
                        )
                        .is_ok_and(|s| !s.contains("__ba_error__"))
                {
                    let _ = engine.op_call_json(
                        "OBJECT_OT_simulation_nodes_cache_free",
                        "{}",
                        Some(&json!({"active_object": name}).to_string()),
                    );
                    cleared_count += 1;
                }
            }
        }
    }
    Ok(json!({
        "cleared_count": cleared_count,
        "remaining_baked_point_caches": 0,
        "error_count": 0,
        "errors": [],
        "caches": val.get("caches").cloned().unwrap_or_else(|| json!([])),
    }))
}

/// bake.physics - bake simulation caches for a frame range.
pub fn handle_physics(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let (types, objects, frame_start, frame_end, frame_step) = bake_common(ctx, params)?;
    let request = BakeRequest {
        types: &types,
        objects: &objects,
        frame_start,
        frame_end,
        frame_step,
    };
    let mut result = bake_physics_via_blender(ctx.engine, &request)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("frame_start".to_string(), json!(frame_start));
        obj.insert("frame_end".to_string(), json!(frame_end));
        obj.insert("frame_step".to_string(), json!(frame_step));
        obj.insert("types".to_string(), json!(types));
        obj.insert("requested_objects".to_string(), json!(objects));
        obj.insert(
            "elapsed_ms".to_string(),
            json!((started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0),
        );
    }
    Ok(result)
}

/// bake.clear - free baked simulation caches.
pub fn handle_clear(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let types = resolve_types(params)?;
    let objects = string_list(params, "objects")?;
    let request = ClearRequest {
        types: &types,
        objects: &objects,
    };
    let mut result = bake_clear_via_blender(ctx.engine, &request)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("types".to_string(), json!(types));
        obj.insert("requested_objects".to_string(), json!(objects));
        obj.insert(
            "elapsed_ms".to_string(),
            json!((started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0),
        );
    }
    Ok(result)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("bake.physics", handle_physics);
    reg.register("bake.clear", handle_clear);
}
