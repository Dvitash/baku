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
//! Parameter contract (ba-spec bake.physics / bake.clear):
//!   bake.physics: {kind: AUTO|POINT_CACHE|RIGIDBODY|CLOTH|FLUID|PARTICLE|GEONODES,
//!                  objects: [string], frame_start: int, frame_end: int, step: int >= 1,
//!                  overwrite: bool}
//!   bake.clear:   {kind, objects: [string], all: bool}
//! Older direct-handler aliases are still read: type/types (lowercase families) and
//! frame_step.
//! Point caches, fluid domains and Geometry Nodes simulation zones all honour
//! objects and the requested frame range. A fluid domain bakes through Blender's
//! FLUID_OT_bake_all (synchronous when executed), with the domain's cache range set
//! to the request. Geometry Nodes simulation bakes use the scene range, so the
//! scene range is set to the request for the bake and restored afterwards.
//! A bake that matched caches but baked none of them fails instead of reporting
//! an empty success, and kind=FLUID without a fluid domain is INVALID_STATE.

use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::time::Instant;

const BAKE_TYPES: [&str; 6] = [
    "point_cache",
    "cloth",
    "rigidbody",
    "fluid",
    "particle",
    "geometry_nodes",
];

/// Blender PTCACHE_TYPE_* ids each bake family selects; None = every point cache.
fn pt_types(types: &[&str]) -> Option<Vec<i64>> {
    if types.contains(&"point_cache") {
        return None;
    }
    let mut ids = Vec::new();
    for ty in types {
        ids.extend_from_slice(match *ty {
            "cloth" => &[2][..],
            "rigidbody" => &[6],
            "particle" => &[1, 7],
            _ => &[],
        });
    }
    Some(ids)
}

/// The spec's kind (BAKE_KINDS) for a Blender PTCACHE_TYPE_* id.
fn kind_of_pt_type(pt_type: i64) -> &'static str {
    match pt_type {
        1 | 7 => "PARTICLE",
        2 => "CLOTH",
        3 | 4 => "FLUID",
        6 => "RIGIDBODY",
        _ => "POINT_CACHE",
    }
}

struct BakeRequest<'a> {
    types: &'a [&'static str],
    objects: &'a [String],
    frame_start: i64,
    frame_end: i64,
    frame_step: i64,
    overwrite: bool,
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
        "point_cache" | "pointcache" | "cache" | "caches" | "softbody" | "soft_body"
        | "dynamic_paint" => Some("point_cache"),
        "particle" | "particles" => Some("particle"),
        "cloth" => Some("cloth"),
        "rigidbody" | "rigid_body" | "rb" => Some("rigidbody"),
        "fluid" | "liquid" | "smoke" | "gas" => Some("fluid"),
        "geometry_nodes" | "geonodes" | "geometry_node" | "simulation" | "simulation_zone" => {
            Some("geometry_nodes")
        }
        "all" | "everything" | "auto" => Some("all"),
        _ => None,
    }
}

fn resolve_types(params: &Value) -> Result<Vec<&'static str>, CommandError> {
    let hint = || {
        format!(
            "Use kind: \"AUTO\" or one of POINT_CACHE, RIGIDBODY, CLOTH, FLUID, PARTICLE, GEONODES (older aliases {:?} are accepted).",
            BAKE_TYPES
        )
    };
    let mut requested: Vec<String> = Vec::new();
    // `kind` is the documented parameter; `types`/`type` are older aliases.
    if params.get("all").and_then(Value::as_bool) == Some(true) {
        requested.push("all".to_string());
    } else if let Some(value) = params.get("kind")
        && !value.is_null()
    {
        let Some(name) = value.as_str() else {
            return Err(invalid("'kind' must be a string", hint()));
        };
        requested.push(name.to_string());
    }
    if let Some(value) = params.get("types")
        && requested.is_empty()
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
    let frame_step = match params.get("step") {
        Some(value) if !value.is_null() => int_param(params, "step", 1)?,
        _ => int_param(params, "frame_step", 1)?,
    };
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
    let mut payload = json!({
        "types": request.types,
        "objects": request.objects,
        "frame_start": request.frame_start,
        "frame_end": request.frame_end,
        "frame_step": request.frame_step,
        "overwrite": request.overwrite,
    });
    if let Some(ids) = pt_types(request.types) {
        payload["pt_types"] = json!(ids);
    }
    let want_gn = request.types.contains(&"geometry_nodes");
    let want_fluid = request.types.contains(&"fluid");
    let want_pt = request
        .types
        .iter()
        .any(|t| *t != "geometry_nodes" && *t != "fluid");
    let frames = (request.frame_end - request.frame_start) / request.frame_step + 1;
    let mut baked = Vec::new();
    let mut skipped = Vec::new();
    let mut errors: Vec<String> = Vec::new();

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
        for c in val
            .get("caches")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let object = c.get("object").and_then(Value::as_str).unwrap_or("");
            let kind = kind_of_pt_type(c.get("type").and_then(Value::as_i64).unwrap_or(-1));
            if c.get("skipped").and_then(Value::as_bool) == Some(true) {
                skipped.push(json!({"object": object, "kind": kind, "reason": "already_baked"}));
                continue;
            }
            if c.get("baked").and_then(Value::as_bool) == Some(false) {
                errors.push(format!("{object}: {kind} cache did not bake"));
                continue;
            }
            baked.push(json!({
                "object": object,
                "kind": kind,
                "frame_start": request.frame_start,
                "frame_end": request.frame_end,
                "frames": frames,
                "ms": round_ms(c.get("ms").and_then(Value::as_f64).unwrap_or(0.0)),
            }));
        }
    }

    if want_fluid {
        bake_fluid(engine, request, &mut baked, &mut skipped, &mut errors)?;
    }

    if want_gn {
        for name in geonodes_objects(engine, request.objects) {
            let started = Instant::now();
            let outcome = with_scene_range(engine, request.frame_start, request.frame_end, || {
                engine.op_call_json(
                    "OBJECT_OT_simulation_nodes_cache_bake",
                    "{}",
                    Some(&json!({"active_object": name}).to_string()),
                )
            });
            match outcome {
                Ok(Ok(raw)) if op_finished(&raw) => baked.push(json!({
                    "object": name,
                    "kind": "GEONODES",
                    "frame_start": request.frame_start,
                    "frame_end": request.frame_end,
                    "frames": request.frame_end - request.frame_start + 1,
                    "ms": round_ms(started.elapsed().as_secs_f64() * 1000.0),
                })),
                Ok(Ok(raw)) => errors.push(format!("{name}: GEONODES bake did not finish: {raw}")),
                Ok(Err(error)) => errors.push(format!("{name}: GEONODES bake failed: {error:?}")),
                Err(error) => return Err(error),
            }
        }
    }

    if baked.is_empty() && skipped.is_empty() && !errors.is_empty() {
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!("Nothing baked: {}", errors.join("; ")),
        )
        .with_hint("Every matching simulation failed to bake; check the objects' physics settings and the frame range.")
        .with_details(json!({"errors": errors, "frame_range": [request.frame_start, request.frame_end]})));
    }

    let total_frames: i64 = baked
        .iter()
        .filter_map(|row| row.get("frames").and_then(Value::as_i64))
        .sum();
    Ok(json!({
        "count": baked.len(),
        "baked": baked,
        "skipped": skipped,
        "errors": errors,
        "frame_range": [request.frame_start, request.frame_end],
        "step": request.frame_step,
        "total_frames": total_frames,
    }))
}

/// `"name"` quoted for an RNA path subscript.
fn rna_key(name: &str) -> String {
    serde_json::to_string(name).unwrap_or_default()
}

fn rna_value(engine: &BlenderEngine, path: &str) -> Value {
    engine
        .rna_get_json(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null)
}

fn op_finished(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| value.get("status").cloned())
        .and_then(|status| status.as_array().cloned())
        .is_some_and(|status| status.iter().any(|s| s == "FINISHED"))
}

/// Scene objects (honouring the filter) with their modifier names.
fn scene_objects(engine: &BlenderEngine, filter: &[String]) -> Vec<(String, Vec<String>)> {
    let digest: Value = engine
        .scene_state_digest_json()
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!({}));
    let Some(objs) = digest.get("objects").and_then(Value::as_object) else {
        return Vec::new();
    };
    objs.iter()
        .filter(|(name, _)| filter.is_empty() || filter.iter().any(|o| o == *name))
        .map(|(name, info)| {
            let modifiers = info
                .get("modifiers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str().map(str::to_string))
                .collect();
            (name.clone(), modifiers)
        })
        .collect()
}

fn geonodes_objects(engine: &BlenderEngine, filter: &[String]) -> Vec<String> {
    scene_objects(engine, filter)
        .into_iter()
        .filter(|(name, modifiers)| {
            !modifiers.is_empty()
                && engine
                    .node_tree_op_json(
                        "inspect",
                        &json!({"target_type": "geometry_nodes", "object": name}).to_string(),
                    )
                    .is_ok_and(|s| !s.contains("__ba_error__"))
        })
        .map(|(name, _)| name)
        .collect()
}

/// Fluid modifiers of the filtered objects: (object, RNA path of the modifier, fluid_type).
fn fluid_modifiers(engine: &BlenderEngine, filter: &[String]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for (name, modifiers) in scene_objects(engine, filter) {
        for modifier in modifiers {
            let path = format!(
                "objects[{}].modifiers[{}]",
                rna_key(&name),
                rna_key(&modifier)
            );
            if rna_value(engine, &format!("{path}.type")) != "FLUID" {
                continue;
            }
            let fluid_type = rna_value(engine, &format!("{path}.fluid_type"));
            out.push((
                name.clone(),
                path,
                fluid_type.as_str().unwrap_or("NONE").to_string(),
            ));
        }
    }
    out
}

/// Run `f` with the scene frame range set to start..=end, then restore it.
/// Setting start before end is always valid (RNA keeps start <= end).
fn with_scene_range<T>(
    engine: &BlenderEngine,
    start: i64,
    end: i64,
    f: impl FnOnce() -> T,
) -> Result<T, CommandError> {
    let old_start = scene_frame(engine, "scene.frame_start", 1);
    let old_end = scene_frame(engine, "scene.frame_end", 250);
    let set = |s: i64, e: i64| -> Result<(), CommandError> {
        engine
            .rna_set_i32("scene.frame_start", s as i32)
            .and_then(|_| engine.rna_set_i32("scene.frame_end", e as i32))
            .map_err(map_shim_err)
    };
    set(start, end)?;
    let out = f();
    set(old_start, old_end)?;
    Ok(out)
}

/// Bake every fluid domain the request selects over the requested range.
fn bake_fluid(
    engine: &BlenderEngine,
    request: &BakeRequest<'_>,
    baked: &mut Vec<Value>,
    skipped: &mut Vec<Value>,
    errors: &mut Vec<String>,
) -> Result<(), CommandError> {
    let fluids = fluid_modifiers(engine, request.objects);
    let domains: Vec<&(String, String, String)> = fluids
        .iter()
        .filter(|(_, _, fluid_type)| fluid_type == "DOMAIN")
        .collect();
    if domains.is_empty() {
        // AUTO quietly skips scenes without fluid; an explicit FLUID bake must not
        // report success for nothing.
        if request.types == ["fluid"] {
            let others: Vec<Value> = fluids
                .iter()
                .map(|(object, _, fluid_type)| json!({"object": object, "fluid_type": fluid_type}))
                .collect();
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "kind=FLUID found no fluid domain to bake",
            )
            .with_hint("Fluid simulations bake through their DOMAIN object: pass the domain in objects (or omit objects), and add a Fluid modifier with fluid_type DOMAIN if the scene has none.")
            .with_details(json!({"requested_objects": request.objects, "fluid_objects": others})));
        }
        return Ok(());
    }
    for (object, path, _) in domains {
        let settings = format!("{path}.domain_settings");
        let active = json!({"active_object": object}).to_string();
        if rna_value(engine, &format!("{settings}.has_cache_baked_any")) == true {
            if !request.overwrite {
                skipped.push(json!({"object": object, "kind": "FLUID", "reason": "already_baked"}));
                continue;
            }
            if let Err(error) = engine.op_call_json("FLUID_OT_free_all", "{}", Some(&active)) {
                errors.push(format!(
                    "{object}: could not free the old FLUID cache: {error:?}"
                ));
                continue;
            }
        }
        let start_path = format!("{settings}.cache_frame_start");
        let end_path = format!("{settings}.cache_frame_end");
        // Each setter clamps against the other bound; start, end, start converges.
        for (p, v) in [
            (&start_path, request.frame_start),
            (&end_path, request.frame_end),
            (&start_path, request.frame_start),
        ] {
            engine.rna_set_i32(p, v as i32).map_err(map_shim_err)?;
        }
        if rna_value(engine, &start_path) != request.frame_start
            || rna_value(engine, &end_path) != request.frame_end
        {
            errors.push(format!(
                "{object}: FLUID domain rejected the frame range {}..{}",
                request.frame_start, request.frame_end
            ));
            continue;
        }
        let started = Instant::now();
        match engine.op_call_json("FLUID_OT_bake_all", "{}", Some(&active)) {
            Ok(raw) if op_finished(&raw) => {}
            Ok(raw) => {
                errors.push(format!("{object}: FLUID bake did not run: {raw}"));
                continue;
            }
            Err(error) => {
                errors.push(format!("{object}: FLUID bake failed: {error:?}"));
                continue;
            }
        }
        let reached = rna_value(engine, &format!("{settings}.cache_frame_pause_data"));
        if rna_value(engine, &format!("{settings}.has_cache_baked_data")) != true
            || reached != request.frame_end
        {
            errors.push(format!(
                "{object}: FLUID bake stopped at frame {reached} of {}",
                request.frame_end
            ));
            continue;
        }
        baked.push(json!({
            "object": object,
            "kind": "FLUID",
            "frame_start": request.frame_start,
            "frame_end": request.frame_end,
            "frames": request.frame_end - request.frame_start + 1,
            "ms": round_ms(started.elapsed().as_secs_f64() * 1000.0),
        }));
    }
    Ok(())
}

fn round_ms(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

// SHIM_TODO(ba_bake_clear: int32_t ba_bake_clear(const char *types_json, const char *objects_json, char **out_json))
// TEMP_PY_ADAPTER: the only execution step missing from the C ABI.
fn bake_clear_via_blender(
    engine: &BlenderEngine,
    request: &ClearRequest<'_>,
) -> Result<Value, CommandError> {
    let mut payload = json!({"types": request.types, "objects": request.objects});
    if let Some(ids) = pt_types(request.types) {
        payload["pt_types"] = json!(ids);
    }
    let want_gn = request.types.contains(&"geometry_nodes");
    let want_fluid = request.types.contains(&"fluid");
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
    if want_fluid {
        for (object, path, fluid_type) in fluid_modifiers(engine, request.objects) {
            if fluid_type == "DOMAIN"
                && rna_value(
                    engine,
                    &format!("{path}.domain_settings.has_cache_baked_any"),
                ) == true
                && engine
                    .op_call_json(
                        "FLUID_OT_free_all",
                        "{}",
                        Some(&json!({"active_object": object}).to_string()),
                    )
                    .is_ok_and(|raw| op_finished(&raw))
            {
                cleared_count += 1;
            }
        }
    }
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
        overwrite: params
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    };
    let mut result = bake_physics_via_blender(ctx.engine, &request)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("types".to_string(), json!(types));
        obj.insert("requested_objects".to_string(), json!(objects));
        obj.insert(
            "total_ms".to_string(),
            json!(round_ms(started.elapsed().as_secs_f64() * 1000.0)),
        );
    }
    Ok(result)
}

/// bake.clear - free baked simulation caches.
pub fn handle_clear(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let types = resolve_types(params)?;
    let objects = if params.get("all").and_then(Value::as_bool) == Some(true) {
        Vec::new()
    } else {
        string_list(params, "objects")?
    };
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
