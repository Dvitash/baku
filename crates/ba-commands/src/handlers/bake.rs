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

fn last_traceback_line(tb: &str) -> &str {
    tb.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Blender shim failed without a traceback")
}

/// Run a temporary in-process Python shim body and return its "result" value.
///
/// TEMP_PY_ADAPTER trampoline: this is the only function in RS-12 that calls
/// blender_sys::BlenderEngine::python_exec. It exists solely for the four
/// operation adapters below and disappears when their ba_* primitives land.
pub(crate) fn run_python(
    engine: &BlenderEngine,
    code: &str,
    what: &str,
) -> Result<Value, CommandError> {
    let raw = engine.python_exec(code).map_err(map_shim_err)?;
    let wrapper: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("{}: Python shim returned invalid JSON: {}", what, e),
        )
        .with_hint("This is a blender-agent bug; report it with the command parameters.")
        .with_details(json!({"raw_prefix": raw.chars().take(500).collect::<String>()}))
    })?;
    if wrapper.get("ok").and_then(Value::as_bool) != Some(true) {
        let traceback = wrapper
            .get("traceback")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let detail = last_traceback_line(traceback);
        let mut message = format!("{} failed in Blender: {}", what, detail);
        if message.chars().count() > 600 {
            message = message.chars().take(600).collect::<String>();
            message.push_str("...");
        }
        return Err(CommandError::new(ErrorCode::BlenderError, message)
            .with_hint(
                "Check that the objects and simulation caches named in the request exist. \
                 The full Blender traceback is in details.traceback.",
            )
            .with_details(json!({
                "traceback": traceback.chars().take(4000).collect::<String>(),
                "stdout": wrapper.get("stdout").cloned().unwrap_or(Value::Null),
                "stderr": wrapper.get("stderr").cloned().unwrap_or(Value::Null),
            })));
    }
    Ok(wrapper.get("result").cloned().unwrap_or(Value::Null))
}

/// Prefix a Python shim body with an embedded JSON payload.
pub(crate) fn python_with_payload(payload: &Value, body: &str) -> String {
    let mut code = String::with_capacity(body.len() + 256);
    code.push_str("import bpy, json, time\nP = json.loads(");
    // Double-encode: the payload becomes a Python string literal containing JSON.
    let json_text = serde_json::to_string(payload).unwrap_or_else(|_| "null".to_string());
    code.push_str(&serde_json::to_string(&json_text).unwrap_or_else(|_| "\"null\"".to_string()));
    code.push_str(")\n");
    code.push_str(body);
    code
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
    if let Some(value) = params.get("types") {
        if !value.is_null() {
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

// TEMP_PY_ADAPTER(ba_bake_physics): Python body for bake_physics_via_blender.
const BAKE_BODY: &str = r#"
scene = bpy.context.scene
frame_start = int(P["frame_start"])
frame_end = int(P["frame_end"])
frame_step = max(1, int(P["frame_step"]))
want = set(P["types"])
obj_filter = list(P["objects"])
obj_set = set(obj_filter)
notes = []

def ok_object(name):
    return not obj_set or name in obj_set

def point_cache_targets():
    targets = []
    for ob in bpy.data.objects:
        if not ok_object(ob.name):
            continue
        for ps in getattr(ob, "particle_systems", []):
            targets.append(("particles", ob.name, ps.name, ps.point_cache))
        for mod in ob.modifiers:
            if mod.type == "CLOTH":
                targets.append(("cloth", ob.name, mod.name, mod.point_cache))
            elif mod.type == "SOFT_BODY":
                targets.append(("softbody", ob.name, mod.name, mod.point_cache))
            elif mod.type == "DYNAMIC_PAINT":
                targets.append(("dynamic_paint", ob.name, mod.name, mod.point_cache))
    world = scene.rigidbody_world
    if world is not None and (not obj_set or any(o.name in obj_set for o in world.collection.objects)):
        targets.append(("rigidbody", "<scene>", "RigidBodyWorld", world.point_cache))
    return targets

def selected_kind(kind):
    return "point_cache" in want or kind in want

def fluid_domains():
    # Fluid baking is scene-wide in Blender 5.3; list every domain so the
    # report never hides work that bake_all will perform.
    domains = []
    for ob in bpy.data.objects:
        for mod in ob.modifiers:
            if mod.type == "FLUID" and getattr(mod, "fluid_type", "") == "DOMAIN":
                domains.append((ob.name, mod.domain_settings))
    return domains

def simulation_objects():
    result = []
    for ob in bpy.data.objects:
        if not ok_object(ob.name):
            continue
        for mod in ob.modifiers:
            if mod.type != "NODES" or getattr(mod, "node_group", None) is None:
                continue
            if any(n.bl_idname in ("GeometryNodeSimulationOutput", "GeometryNodeSimulationInput")
                   for n in mod.node_group.nodes):
                result.append(ob.name)
                break
    return result

baked = []
errors = []
caches = []

for kind, owner, cache_name, pc in point_cache_targets():
    if not selected_kind(kind):
        continue
    caches.append({
        "type": kind,
        "object": owner,
        "cache": cache_name,
        "frame_start": int(pc.frame_start),
        "frame_end": int(pc.frame_end),
        "is_baked": bool(pc.is_baked),
        "info": pc.info,
    })

for kind, owner, cache_name, pc in point_cache_targets():
    if not selected_kind(kind):
        continue
    try:
        pc.frame_start = frame_start
        pc.frame_end = frame_end
        try:
            pc.frame_step = frame_step
        except Exception:
            pass
        with bpy.context.temp_override(point_cache=pc):
            bpy.ops.ptcache.bake(bake=True)
        baked.append({
            "type": kind,
            "object": owner,
            "cache": cache_name,
            "frame_start": int(pc.frame_start),
            "frame_end": int(pc.frame_end),
            "is_baked": bool(pc.is_baked),
            "info": pc.info,
        })
    except Exception as exc:
        errors.append({
            "type": kind,
            "object": owner,
            "cache": cache_name,
            "error": "%s: %s" % (type(exc).__name__, exc),
        })

fluid_report = []
if "fluid" in want:
    domains = fluid_domains()
    if domains:
        for owner, domain in domains:
            domain.cache_frame_start = frame_start
            domain.cache_frame_end = frame_end
        try:
            bpy.ops.fluid.bake_all()
            for owner, domain in domains:
                fluid_report.append({
                    "type": "fluid",
                    "object": owner,
                    "cache": "fluid",
                    "frame_start": int(domain.cache_frame_start),
                    "frame_end": int(domain.cache_frame_end),
                    "is_baked": bool(domain.has_cache_baked_data),
                    "has_data": bool(domain.has_cache_baked_data),
                    "has_mesh": bool(domain.has_cache_baked_mesh),
                })
            baked.extend(fluid_report)
        except Exception as exc:
            errors.append({
                "type": "fluid",
                "object": ",".join(owner for owner, _ in domains),
                "cache": "fluid",
                "error": "%s: %s" % (type(exc).__name__, exc),
            })
        if obj_set:
            notes.append("fluid.bake_all bakes every fluid domain in the scene; "
                         "the object filter applies to point caches and Geometry Nodes zones.")
    else:
        notes.append("No fluid domains found in the scene.")

gn_objects = []
gn_baked = False
if "geometry_nodes" in want:
    gn_objects = simulation_objects()
    if gn_objects:
        scene.frame_start = frame_start
        scene.frame_end = frame_end
        try:
            scene.frame_step = frame_step
        except Exception:
            pass
        try:
            if obj_set:
                bpy.ops.object.select_all(action="DESELECT")
                for name in gn_objects:
                    bpy.data.objects[name].select_set(True)
                bpy.context.view_layer.objects.active = bpy.data.objects[gn_objects[0]]
                bpy.ops.object.simulation_nodes_cache_bake(selected=True)
            else:
                bpy.ops.object.simulation_nodes_cache_bake(selected=False)
            gn_baked = True
            for name in gn_objects:
                baked.append({
                    "type": "geometry_nodes",
                    "object": name,
                    "cache": "simulation",
                    "frame_start": frame_start,
                    "frame_end": frame_end,
                    "is_baked": True,
                    "info": "simulation_nodes_cache_bake FINISHED",
                })
        except Exception as exc:
            errors.append({
                "type": "geometry_nodes",
                "object": ",".join(gn_objects),
                "cache": "simulation",
                "error": "%s: %s" % (type(exc).__name__, exc),
            })
    else:
        notes.append("No Geometry Nodes simulation zones found in the scene.")

result = {
    "frame_start": frame_start,
    "frame_end": frame_end,
    "frame_step": frame_step,
    "types": sorted(want),
    "object_filter": obj_filter,
    "baked": baked,
    "baked_count": len(baked),
    "errors": errors,
    "error_count": len(errors),
    "caches": caches,
    "fluid_domains": fluid_report,
    "geometry_nodes": {"objects": gn_objects, "baked": gn_baked},
    "notes": notes,
    "elapsed_ms": round((time.perf_counter() - _started) * 1000.0, 3),
}
"#;

// TEMP_PY_ADAPTER(ba_bake_clear): Python body for bake_clear_via_blender.
const CLEAR_BODY: &str = r#"
scene = bpy.context.scene
want = set(P["types"])
obj_filter = list(P["objects"])
obj_set = set(obj_filter)
notes = []

def ok_object(name):
    return not obj_set or name in obj_set

def point_cache_targets():
    targets = []
    for ob in bpy.data.objects:
        if not ok_object(ob.name):
            continue
        for ps in getattr(ob, "particle_systems", []):
            targets.append(("particles", ob.name, ps.name, ps.point_cache))
        for mod in ob.modifiers:
            if mod.type == "CLOTH":
                targets.append(("cloth", ob.name, mod.name, mod.point_cache))
            elif mod.type == "SOFT_BODY":
                targets.append(("softbody", ob.name, mod.name, mod.point_cache))
            elif mod.type == "DYNAMIC_PAINT":
                targets.append(("dynamic_paint", ob.name, mod.name, mod.point_cache))
    world = scene.rigidbody_world
    if world is not None and (not obj_set or any(o.name in obj_set for o in world.collection.objects)):
        targets.append(("rigidbody", "<scene>", "RigidBodyWorld", world.point_cache))
    return targets

def selected_kind(kind):
    return "point_cache" in want or kind in want

def fluid_domains():
    domains = []
    for ob in bpy.data.objects:
        if not ok_object(ob.name):
            continue
        for mod in ob.modifiers:
            if mod.type == "FLUID" and getattr(mod, "fluid_type", "") == "DOMAIN":
                domains.append((ob.name, mod.domain_settings, ob))
    return domains

def simulation_objects():
    result = []
    for ob in bpy.data.objects:
        if not ok_object(ob.name):
            continue
        for mod in ob.modifiers:
            if mod.type != "NODES" or getattr(mod, "node_group", None) is None:
                continue
            if any(n.bl_idname in ("GeometryNodeSimulationOutput", "GeometryNodeSimulationInput")
                   for n in mod.node_group.nodes):
                result.append(ob)
                break
    return result

cleared = []
errors = []

for kind, owner, cache_name, pc in point_cache_targets():
    if not selected_kind(kind):
        continue
    try:
        with bpy.context.temp_override(point_cache=pc):
            bpy.ops.ptcache.free_bake()
        cleared.append({
            "type": kind,
            "object": owner,
            "cache": cache_name,
            "is_baked": bool(pc.is_baked),
            "info": pc.info,
        })
    except Exception as exc:
        errors.append({
            "type": kind,
            "object": owner,
            "cache": cache_name,
            "error": "%s: %s" % (type(exc).__name__, exc),
        })

if "fluid" in want:
    domains = fluid_domains()
    if domains:
        try:
            if obj_set:
                for owner, domain, ob in domains:
                    with bpy.context.temp_override(object=ob, active_object=ob):
                        for op_name in ("free_data", "free_mesh", "free_noise",
                                        "free_particles", "free_guides"):
                            try:
                                getattr(bpy.ops.fluid, op_name)()
                            except Exception:
                                pass
                    cleared.append({
                        "type": "fluid",
                        "object": owner,
                        "cache": "fluid",
                        "is_baked": bool(domain.has_cache_baked_data),
                        "info": "fluid cache freed",
                    })
            else:
                bpy.ops.fluid.free_all()
                for owner, domain, ob in domains:
                    cleared.append({
                        "type": "fluid",
                        "object": owner,
                        "cache": "fluid",
                        "is_baked": bool(domain.has_cache_baked_data),
                        "info": "fluid cache freed",
                    })
        except Exception as exc:
            errors.append({
                "type": "fluid",
                "object": ",".join(owner for owner, _, _ in domains),
                "cache": "fluid",
                "error": "%s: %s" % (type(exc).__name__, exc),
            })
    else:
        notes.append("No fluid domains found in the scene.")

if "geometry_nodes" in want:
    sims = simulation_objects()
    if sims:
        try:
            if obj_set:
                bpy.ops.object.select_all(action="DESELECT")
                for ob in sims:
                    ob.select_set(True)
                bpy.context.view_layer.objects.active = sims[0]
                bpy.ops.object.simulation_nodes_cache_delete(selected=True)
            else:
                bpy.ops.object.simulation_nodes_cache_delete(selected=False)
            for ob in sims:
                cleared.append({
                    "type": "geometry_nodes",
                    "object": ob.name,
                    "cache": "simulation",
                    "is_baked": False,
                    "info": "simulation cache deleted",
                })
        except Exception as exc:
            errors.append({
                "type": "geometry_nodes",
                "object": ",".join(ob.name for ob in sims),
                "cache": "simulation",
                "error": "%s: %s" % (type(exc).__name__, exc),
            })
    else:
        notes.append("No Geometry Nodes simulation zones found in the scene.")

remaining = sum(1 for _, _, _, pc in point_cache_targets() if pc.is_baked)

result = {
    "types": sorted(want),
    "object_filter": obj_filter,
    "cleared": cleared,
    "cleared_count": len(cleared),
    "errors": errors,
    "error_count": len(errors),
    "remaining_baked_point_caches": remaining,
    "notes": notes,
    "elapsed_ms": round((time.perf_counter() - _started) * 1000.0, 3),
}
"#;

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
    let body = format!("_started = time.perf_counter()\n{}", BAKE_BODY);
    let code = python_with_payload(&payload, &body);
    run_python(engine, &code, "bake.physics")
}

// SHIM_TODO(ba_bake_clear: int32_t ba_bake_clear(const char *types_json, const char *objects_json, char **out_json))
// TEMP_PY_ADAPTER: the only execution step missing from the C ABI.
fn bake_clear_via_blender(
    engine: &BlenderEngine,
    request: &ClearRequest<'_>,
) -> Result<Value, CommandError> {
    let payload = json!({"types": request.types, "objects": request.objects});
    let body = format!("_started = time.perf_counter()\n{}", CLEAR_BODY);
    let code = python_with_payload(&payload, &body);
    run_python(engine, &code, "bake.clear")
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
