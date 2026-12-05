//! Scene inspection, deep object introspection, and pure-Rust health validation.
//!
//! `scene.inspect` has two data paths:
//! - default (rich): one embedded-Python data-gather call extracts Blender facts that
//!   the C ABI does not expose yet (collections, per-object modifier/constraint/material
//!   detail, evaluated bounds). All filtering, rounding, bbox math and shaping is Rust.
//! - compact: pure FFI over `ba_scene_inspect_json` + `ba_scene_state_digest_json` plus a
//!   couple of RNA reads. No Python and no per-object walk, so it stays sub-millisecond
//!   on 100+ object scenes. Detail arrays are omitted; counts are still reported.
//!
//! `scene.validate` rules are 100% Rust. It reads the C scene digest for objects, drivers
//! and transforms and one small Python fact gather (images/lights/mesh counts/samples).

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};

use super::session::map_shim_err;

// ---------------------------------------------------------------------------
// Shared helpers (also used by the objects and mesh handler modules)
// ---------------------------------------------------------------------------

/// Convert a `blender_sys::ShimError` into a protocol `CommandError`.
pub(crate) fn shim_err(e: blender_sys::ShimError) -> CommandError {
    map_shim_err(e)
}

/// Quote a Rust string as a Python string literal (JSON string literals are valid Python).
pub(crate) fn py_lit(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Run an embedded-Python shim snippet and return its `result` value.
///
/// The shim is a temporary stand-in for missing C ABI calls; see the SHIM_TODO
/// markers in the handlers. Python is only used to touch Blender data, never to
/// implement command semantics.
pub(crate) fn run_py(engine: &BlenderEngine, code: &str) -> Result<Value, CommandError> {
    let raw = engine.python_exec(code).map_err(shim_err)?;
    let payload: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("embedded Blender shim returned invalid JSON: {e}"),
        )
        .with_hint(
            "This is an internal bridge error; re-run the command and report it if it persists.",
        )
    })?;
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let traceback = payload
            .get("traceback")
            .and_then(Value::as_str)
            .unwrap_or("");
        let stderr = payload.get("stderr").and_then(Value::as_str).unwrap_or("");
        let summary = traceback
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .or_else(|| {
                let s = stderr.trim();
                if s.is_empty() { None } else { Some(s) }
            })
            .unwrap_or("Blender operation failed");
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender operation failed: {summary}"),
        )
        .with_hint("Inspect the object and parameters with `scene.inspect`, fix them, and retry.")
        .with_details(json!({"traceback": traceback})));
    }
    let result = payload.get("result").cloned().unwrap_or(Value::Null);
    if let Some(err) = result.get("ba_error") {
        let code = err
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("INVALID_STATE");
        let kind = match code {
            "NOT_FOUND" => ErrorCode::NotFound,
            "VALIDATION_ERROR" => ErrorCode::ValidationError,
            "INVALID_STATE" => ErrorCode::InvalidState,
            "DRIVER_UNSAFE" => ErrorCode::DriverUnsafe,
            _ => ErrorCode::BlenderError,
        };
        let mut out = CommandError::new(
            kind,
            err.get("message")
                .and_then(Value::as_str)
                .unwrap_or("Blender operation failed"),
        );
        if let Some(hint) = err.get("hint").and_then(Value::as_str) {
            out = out.with_hint(hint);
        }
        if let Some(details) = err.get("details")
            && !details.is_null()
        {
            out = out.with_details(details.clone());
        }
        return Err(out);
    }
    Ok(result)
}

/// RNA key syntax (`objects["Name"]`), escaping quotes and backslashes in the name.
pub(crate) fn rna_key(name: &str) -> String {
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    format!("objects[\"{escaped}\"]")
}

/// Read an RNA path, returning `None` when the path resolves to nothing or is invalid.
pub(crate) fn rna_opt(engine: &BlenderEngine, path: &str) -> Option<Value> {
    engine
        .rna_get_json(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
}

fn rna_of(engine: &BlenderEngine, path: &str) -> Result<Value, CommandError> {
    match rna_opt(engine, path) {
        Some(v) => Ok(v),
        None => Err(CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender RNA path did not resolve: {path}"),
        )
        .with_hint("The datablock may have been deleted or renamed; re-run `scene.inspect`.")),
    }
}

/// Round to five decimals, matching the daemon's stable JSON shape.
pub(crate) fn r5(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    let r = (x * 100_000.0).round() / 100_000.0;
    if r == 0.0 { 0.0 } else { r }
}

pub(crate) fn round_vec3(v: impl IntoIterator<Item = f64>) -> Value {
    Value::Array(v.into_iter().map(|x| json!(r5(x))).collect())
}

/// Recursively round floating-point JSON values to the daemon's five-decimal shape.
pub(crate) fn round_json_value(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if number.is_f64()
                && let Some(f) = number.as_f64()
            {
                *value = if f.is_finite() {
                    json!(r5(f))
                } else {
                    Value::Null
                };
            }
        }
        Value::Array(items) => {
            for item in items {
                round_json_value(item);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                round_json_value(item);
            }
        }
        _ => {}
    }
}

pub(crate) fn as_vec3(v: &Value) -> Option<[f64; 3]> {
    let arr = v.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    Some([arr[0].as_f64()?, arr[1].as_f64()?, arr[2].as_f64()?])
}

/// Read `objects["Name"].<prop>` as a 3-vector.
pub(crate) fn object_vec3(
    engine: &BlenderEngine,
    name: &str,
    prop: &str,
) -> Result<[f64; 3], CommandError> {
    let value = rna_of(engine, &format!("{}.{}", rna_key(name), prop))?;
    as_vec3(&value).ok_or_else(|| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender returned a non-vector value for {name}.{prop}"),
        )
    })
}

/// Read an object's world matrix (row-major 4x4).
pub(crate) fn object_world_matrix(
    engine: &BlenderEngine,
    name: &str,
) -> Result<[[f64; 4]; 4], CommandError> {
    let value = rna_of(engine, &format!("{}.matrix_world", rna_key(name)))?;
    matrix_from_flat(&value).ok_or_else(|| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender returned an invalid world matrix for '{name}'"),
        )
    })
}

/// Read an object's matrix_parent_inverse (row-major 4x4).
pub(crate) fn object_parent_inverse(
    engine: &BlenderEngine,
    name: &str,
) -> Result<[[f64; 4]; 4], CommandError> {
    let value = rna_of(engine, &format!("{}.matrix_parent_inverse", rna_key(name)))?;
    matrix_from_flat(&value).ok_or_else(|| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender returned an invalid parent inverse matrix for '{name}'"),
        )
    })
}

fn matrix_from_flat(value: &Value) -> Option<[[f64; 4]; 4]> {
    let flat: Vec<f64> = value.as_array()?.iter().filter_map(Value::as_f64).collect();
    if flat.len() != 16 {
        return None;
    }
    let mut m = [[0.0f64; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            m[r][c] = flat[c * 4 + r];
        }
    }
    Some(m)
}

/// Return the object type (`MESH`, `EMPTY`, ...) or `None` when it does not exist.
pub(crate) fn object_type(engine: &BlenderEngine, name: &str) -> Option<String> {
    rna_opt(engine, &format!("{}.type", rna_key(name))).and_then(|v| v.as_str().map(str::to_string))
}

/// Names of the objects currently in the file (bounded for error details).
pub(crate) fn available_objects(engine: &BlenderEngine) -> Vec<String> {
    let mut out: Vec<String> = engine
        .scene_inspect_json()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("objects").and_then(Value::as_array).cloned())
        .map(|rows| {
            rows.iter()
                .filter_map(|o| o.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out.truncate(50);
    out
}

/// Look up an object by name, producing an agent-friendly NOT_FOUND error.
pub(crate) fn require_object(engine: &BlenderEngine, name: &str) -> Result<String, CommandError> {
    match object_type(engine, name) {
        Some(t) => Ok(t),
        None => Err(
            CommandError::new(ErrorCode::NotFound, format!("Object '{name}' not found"))
                .with_hint(
                    "Run `scene.inspect` to list object names, or `object.create` to make one.",
                )
                .with_details(json!({"object": name, "available": available_objects(engine)})),
        ),
    }
}

/// Full 4x4 inverse (Gauss-Jordan), used for `matrix_parent_inverse` compensation.
pub(crate) fn invert4(m: [[f64; 4]; 4]) -> Option<[[f64; 4]; 4]> {
    let mut a = [[0.0f64; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            a[r][c] = m[r][c];
        }
        a[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        let mut pivot = col;
        for r in col + 1..4 {
            if a[r][col].abs() > a[pivot][col].abs() {
                pivot = r;
            }
        }
        if a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        let d = a[col][col];
        for c in 0..8 {
            a[col][c] /= d;
        }
        for r in 0..4 {
            if r == col {
                continue;
            }
            let f = a[r][col];
            for c in 0..8 {
                a[r][c] -= f * a[col][c];
            }
        }
    }
    let mut out = [[0.0f64; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = a[r][4 + c];
        }
    }
    Some(out)
}

/// Flatten a row-major matrix into Blender's column-major RNA float array.
pub(crate) fn matrix_to_rna(m: [[f64; 4]; 4]) -> Vec<f32> {
    let mut v = vec![0.0f32; 16];
    for r in 0..4 {
        for c in 0..4 {
            v[c * 4 + r] = m[r][c] as f32;
        }
    }
    v
}

pub(crate) fn mat4_mul(a: [[f64; 4]; 4], b: [[f64; 4]; 4]) -> [[f64; 4]; 4] {
    let mut out = [[0.0f64; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            let mut s = 0.0;
            for k in 0..4 {
                s += a[r][k] * b[k][c];
            }
            out[r][c] = s;
        }
    }
    out
}

pub(crate) fn identity4() -> [[f64; 4]; 4] {
    let mut m = [[0.0f64; 4]; 4];
    for (i, row) in m.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    m
}

/// Set `matrix_parent_inverse` on an object.
pub(crate) fn set_parent_inverse(
    engine: &BlenderEngine,
    name: &str,
    matrix: [[f64; 4]; 4],
) -> Result<(), CommandError> {
    engine
        .rna_set_f32_array(
            &format!("{}.matrix_parent_inverse", rna_key(name)),
            &matrix_to_rna(matrix),
        )
        .map_err(shim_err)
}

/// Compact per-object summary returned by mutating object commands.
///
/// SHIM_TODO(ba_object_summary_json: int32_t ba_object_summary_json(const char *name,
///           char **out_json))
// TEMP_PY_ADAPTER
pub(crate) fn object_summary(engine: &BlenderEngine, name: &str) -> Result<Value, CommandError> {
    let code = [
        "import bpy, json, math\n",
        "def _jv(v):\n",
        "    if v is None or isinstance(v, (bool, int, str)): return v\n",
        "    if isinstance(v, float): return v if math.isfinite(v) else None\n",
        "    if hasattr(v, 'to_dict'): return {k: _jv(x) for k, x in v.to_dict().items()}\n",
        "    try: return [_jv(x) for x in v]\n",
        "    except Exception: return str(v)\n",
        "name = ", &py_lit(name), "\n",
        "ob = bpy.data.objects.get(name)\n",
        "if ob is None:\n",
        "    result = {'ba_error': {'code': 'NOT_FOUND', 'message': \"Object '\" + name + \"' not found\"}}\n",
        "else:\n",
        "    row = {\n",
        "        'name': ob.name,\n",
        "        'type': ob.type,\n",
        "        'data': ob.data.name if ob.data is not None else None,\n",
        "        'location': [float(x) for x in ob.location],\n",
        "        'rotation_euler': [float(x) for x in ob.rotation_euler],\n",
        "        'rotation_mode': ob.rotation_mode,\n",
        "        'scale': [float(x) for x in ob.scale],\n",
        "        'parent': ob.parent.name if ob.parent is not None else None,\n",
        "        'collections': [c.name for c in ob.users_collection],\n",
        "        'hide_viewport': bool(ob.hide_viewport),\n",
        "        'hide_render': bool(ob.hide_render),\n",
        "        'custom_props': {k: _jv(ob[k]) for k in ob.keys() if not k.startswith('_')},\n",
        "    }\n",
        "    if ob.type == 'MESH' and ob.data is not None:\n",
        "        mesh = ob.data\n",
        "        row['vertices'] = len(mesh.vertices)\n",
        "        row['edges'] = len(mesh.edges)\n",
        "        row['polygons'] = len(mesh.polygons)\n",
        "        row['materials'] = [m.name if m is not None else None for m in mesh.materials]\n",
        "        row['smooth'] = all(p.use_smooth for p in mesh.polygons) if len(mesh.polygons) else False\n",
        "    result = row\n",
    ]
    .concat();
    run_py(engine, &code)
}

/// Convert a raw summary row into the public JSON shape (rounding + rotation degrees).
pub(crate) fn shape_object_summary(mut row: Value, primitive: Option<&str>) -> Value {
    if let Some(obj) = row.as_object_mut() {
        for key in ["location", "rotation_euler", "scale"] {
            if let Some(v) = obj.get(key).and_then(as_vec3) {
                obj.insert(key.to_string(), round_vec3(v));
            }
        }
        if let Some(rot) = obj.get("rotation_euler").and_then(as_vec3) {
            obj.insert(
                "rotation_degrees".to_string(),
                round_vec3(rot.iter().map(|v| v.to_degrees())),
            );
        }
        if let Some(props) = obj.get_mut("custom_props") {
            round_json_value(props);
        }
        if let Some(collections) = obj.get("collections").and_then(Value::as_array) {
            let first = collections
                .first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            obj.insert("collection".to_string(), Value::String(first));
        }
        if let Some(p) = primitive {
            obj.insert("primitive".to_string(), Value::String(p.to_string()));
        }
    }
    row
}

/// Bounding box payload (min/max/center/dimensions/corners) from eight world corners.
pub(crate) fn bbox_payload(corners: &[[f64; 3]]) -> Value {
    let mut mins = [f64::INFINITY; 3];
    let mut maxs = [f64::NEG_INFINITY; 3];
    for c in corners {
        for i in 0..3 {
            mins[i] = mins[i].min(c[i]);
            maxs[i] = maxs[i].max(c[i]);
        }
    }
    if corners.is_empty() {
        mins = [0.0; 3];
        maxs = [0.0; 3];
    }
    let center = [
        (mins[0] + maxs[0]) / 2.0,
        (mins[1] + maxs[1]) / 2.0,
        (mins[2] + maxs[2]) / 2.0,
    ];
    let dims = [maxs[0] - mins[0], maxs[1] - mins[1], maxs[2] - mins[2]];
    json!({
        "min": round_vec3(mins),
        "max": round_vec3(maxs),
        "center": round_vec3(center),
        "dimensions": round_vec3(dims),
        "corners": corners.iter().map(|c| round_vec3(*c)).collect::<Vec<_>>(),
    })
}

fn corners_from_json(value: &Value) -> Option<Vec<[f64; 3]>> {
    let rows = value.as_array()?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(as_vec3(row)?);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Shared Python prelude: imports and data-extraction helpers (no command logic).
const PY_PRELUDE: &str = r##"import bpy, json, math
from mathutils import Vector

def _jv(v):
    if v is None or isinstance(v, (bool, int, str)): return v
    if isinstance(v, float): return v if math.isfinite(v) else None
    if hasattr(v, 'to_dict'): return {k: _jv(x) for k, x in v.to_dict().items()}
    try: return [_jv(x) for x in v]
    except Exception: return str(v)

def _vec(v): return [float(x) for x in v]

def _bbox_corners(ob, dg):
    try:
        ev = ob.evaluated_get(dg)
        m = ev.matrix_world.copy()
        cs = [Vector(c) for c in ev.bound_box]
    except Exception:
        m = ob.matrix_world.copy()
        cs = [Vector(c) for c in ob.bound_box]
    if len(cs) != 8: cs = [Vector((0.0, 0.0, 0.0))] * 8
    return [_vec(m @ c) for c in cs]

def _mods(ob, detailed):
    out = []
    for m in ob.modifiers:
        row = {'name': m.name, 'type': m.type}
        if detailed:
            row['show_viewport'] = bool(m.show_viewport)
            row['show_render'] = bool(m.show_render)
        out.append(row)
    return out

def _cons(ob, detailed):
    out = []
    for c in ob.constraints:
        row = {'name': c.name, 'type': c.type}
        if detailed:
            t = getattr(c, 'target', None)
            row['target'] = t.name if t is not None else None
            st = getattr(c, 'subtarget', '') or ''
            row['subtarget'] = st or None
            row['influence'] = float(getattr(c, 'influence', 1.0))
            row['mute'] = bool(getattr(c, 'mute', False))
        out.append(row)
    return out

def _custom_props(ob, detailed):
    out = {}
    for k in ob.keys():
        if k.startswith('_'): continue
        if not detailed:
            out[k] = _jv(ob[k])
            continue
        entry = {'value': _jv(ob[k])}
        try: ui = ob.id_properties_ui(k).as_dict()
        except Exception: ui = {}
        for f in ('min', 'max', 'soft_min', 'soft_max', 'description', 'subtype', 'step', 'precision'):
            if ui.get(f) is not None: entry[f] = ui[f]
        if ui.get('default') is not None: entry['default'] = _jv(ui['default'])
        out[k] = entry
    return out
"##;

const PY_DRIVERS_AND_FCURVES: &str = r##"
def _drivers(ob):
    out = []
    sources = [(ob, 'object')]
    data = getattr(ob, 'data', None)
    if data is not None:
        sources.append((data, 'data'))
        shape_keys = getattr(data, 'shape_keys', None)
        if shape_keys is not None:
            sources.append((shape_keys, 'shape_keys'))
    for id_data, source in sources:
        ad = getattr(id_data, 'animation_data', None)
        if ad is None: continue
        for fcu in ad.drivers:
            drv = fcu.driver
            variables = []
            for var in drv.variables:
                targets = []
                for target in var.targets:
                    tid = getattr(target, 'id', None)
                    targets.append({'id_type': getattr(target, 'id_type', None),
                                    'id': tid.name if tid is not None else None,
                                    'data_path': getattr(target, 'data_path', None)})
                variables.append({'name': var.name, 'type': var.type, 'targets': targets})
            try: simple = bool(drv.is_simple_expression)
            except Exception: simple = False
            try: valid = bool(drv.is_valid)
            except Exception: valid = False
            out.append({'source': source,
                        'data_path': fcu.data_path or drv.data_path,
                        'index': int(fcu.array_index),
                        'expression': drv.expression or '',
                        'is_simple_expression': simple,
                        'is_valid': valid,
                        'variables': variables})
    return out

def _fcurves(ob):
    out = []
    ad = getattr(ob, 'animation_data', None)
    if not ad or not ad.action: return out
    action = ad.action
    fcurves = []
    if getattr(action, 'is_action_layered', False):
        slot = getattr(ad, 'action_slot', None)
        for layer in action.layers:
            for strip in layer.strips:
                for bag in getattr(strip, 'channelbags', ()):
                    if slot is None or bag.slot_handle == slot.handle:
                        fcurves.extend(bag.fcurves)
    else:
        fcurves = list(getattr(action, 'fcurves', ()))
    for fcu in fcurves:
        modifiers = []
        for m in fcu.modifiers:
            entry = {'type': m.type, 'mute': bool(getattr(m, 'mute', False))}
            for attr in ('frame_step', 'frame_offset', 'strength', 'scale', 'phase'):
                if hasattr(m, attr): entry[attr] = float(getattr(m, attr))
            modifiers.append(entry)
        out.append({'data_path': fcu.data_path, 'index': int(fcu.array_index),
                    'keyframe_count': len(fcu.keyframe_points), 'modifiers': modifiers})
    return out
"##;

fn scene_samples(engine: &BlenderEngine, engine_id: &str) -> Option<i64> {
    let path = if engine_id == "CYCLES" {
        "scene.cycles.samples"
    } else {
        "scene.eevee.taa_render_samples"
    };
    rna_opt(engine, path).and_then(|v| v.as_i64())
}

fn scene_world(engine: &BlenderEngine) -> Value {
    rna_opt(engine, "scene.world").unwrap_or(Value::Null)
}

fn filter_object_rows(rows: &mut Vec<Value>, params: &Value) {
    let type_filter: Option<Vec<String>> = match params.get("type_filter") {
        Some(Value::String(s)) => Some(vec![s.to_uppercase()]),
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_uppercase)
                .collect(),
        ),
        _ => None,
    };
    let prefix = params.get("name_prefix").and_then(Value::as_str);
    if let Some(types) = type_filter {
        rows.retain(|row| {
            row.get("type")
                .and_then(Value::as_str)
                .map(|t| types.iter().any(|wanted| wanted == &t.to_uppercase()))
                .unwrap_or(false)
        });
    }
    if let Some(prefix) = prefix {
        rows.retain(|row| {
            row.get("name")
                .and_then(Value::as_str)
                .map(|n| n.starts_with(prefix))
                .unwrap_or(false)
        });
    }
    if let Some(limit) = params.get("limit").and_then(Value::as_i64) {
        let limit = limit.max(0) as usize;
        rows.truncate(limit);
    }
}

// ---------------------------------------------------------------------------
// scene.inspect
// ---------------------------------------------------------------------------

/// Rich gather: scene-level facts plus one summary row per scene object.
///
/// SHIM_TODO(ba_scene_inspect_json_v2: int32_t ba_scene_inspect_json_v2(char **out_json)) -
/// replaces this data gather with a direct C++ scene walk.
// TEMP_PY_ADAPTER
fn gather_scene_full(engine: &BlenderEngine) -> Result<Value, CommandError> {
    let code = [
        PY_PRELUDE,
        "\nscene = bpy.context.scene\n",
        "objects = []\n",
        "for ob in scene.objects:\n",
        "    row = {'name': ob.name, 'type': ob.type,\n",
        "           'location': _vec(ob.location), 'rotation_euler': _vec(ob.rotation_euler),\n",
        "           'scale': _vec(ob.scale), 'parent': ob.parent.name if ob.parent is not None else None,\n",
        "           'hide_render': bool(ob.hide_render),\n",
        "           'modifiers': _mods(ob, False), 'constraints': _cons(ob, False),\n",
        "           'materials': [s.material.name if s.material is not None else None for s in ob.material_slots],\n",
        "           'custom_props': _custom_props(ob, False)}\n",
        "    objects.append(row)\n",
        "def _walk(coll, parent, out):\n",
        "    out.append({'name': coll.name, 'parent': parent, 'objects': [o.name for o in coll.objects]})\n",
        "    for child in coll.children: _walk(child, coll.name, out)\n",
        "collections = []\n",
        "_walk(scene.collection, None, collections)\n",
        "result = {'scene_name': scene.name,\n",
        "          'frame_current': int(scene.frame_current), 'frame_start': int(scene.frame_start),\n",
        "          'frame_end': int(scene.frame_end), 'fps': int(scene.render.fps),\n",
        "          'engine': scene.render.engine,\n",
        "          'resolution': [int(scene.render.resolution_x), int(scene.render.resolution_y),\n",
        "                          int(scene.render.resolution_percentage)],\n",
        "          'samples': int(scene.cycles.samples) if scene.render.engine == 'CYCLES' else int(scene.eevee.taa_render_samples),\n",
        "          'camera': scene.camera.name if scene.camera is not None else None,\n",
        "          'world': scene.world.name if scene.world is not None else None,\n",
        "          'collections': collections,\n",
        "          'materials': [m.name for m in bpy.data.materials],\n",
        "          'objects_total': len(scene.objects),\n",
        "          'objects': objects}\n",
    ]
    .concat();
    run_py(engine, &code)
}

/// Bounds-only gather for the selected objects.
///
/// SHIM_TODO(ba_scene_bounds_json: int32_t ba_scene_bounds_json(const char *names_json,
///           char **out_json)) - one depsgraph pass returning evaluated world bound-box
/// corners for the named objects.
// TEMP_PY_ADAPTER
fn gather_scene_bounds(engine: &BlenderEngine, names: &[String]) -> Result<Value, CommandError> {
    let names_json = json!(names).to_string();
    let code = [
        "import bpy, json\n",
        "from mathutils import Vector\n",
        "names = json.loads(",
        &py_lit(&names_json),
        ")\n",
        "dg = bpy.context.evaluated_depsgraph_get()\n",
        "out = {}\n",
        "for name in names:\n",
        "    ob = bpy.data.objects.get(name)\n",
        "    if ob is None: continue\n",
        "    try:\n",
        "        ev = ob.evaluated_get(dg)\n",
        "        m = ev.matrix_world.copy()\n",
        "        cs = [Vector(c) for c in ev.bound_box]\n",
        "    except Exception:\n",
        "        m = ob.matrix_world.copy()\n",
        "        cs = [Vector(c) for c in ob.bound_box]\n",
        "    if len(cs) != 8: cs = [Vector((0.0, 0.0, 0.0))] * 8\n",
        "    out[ob.name] = [[float(x) for x in (m @ c)] for c in cs]\n",
        "result = out\n",
    ]
    .concat();
    run_py(engine, &code)
}

/// Attach evaluated world bounding boxes to rows that already passed Rust-side filters.
fn attach_bounds(engine: &BlenderEngine, rows: &mut [Value]) -> Result<(), CommandError> {
    let names: Vec<String> = rows
        .iter()
        .filter_map(|row| row.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let bounds = gather_scene_bounds(engine, &names)?;
    for row in rows.iter_mut() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(corners) = bounds.get(&name).and_then(corners_from_json) {
            obj.insert("world_bbox".into(), bbox_payload(&corners));
        }
    }
    Ok(())
}

/// End offset (exclusive) of a JSON string token starting at its opening quote.
fn json_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Extract material names from the shim's scene digest without deserialising the whole
/// document (the digest is emitted deterministically and ends with its materials block).
fn digest_material_names(doc: &str) -> Option<Vec<String>> {
    let marker = "\"materials\":{";
    let start = doc.rfind(marker)? + marker.len();
    let bytes = doc.as_bytes();
    let mut i = start;
    let mut depth = 1usize;
    let mut names = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let end = json_string_end(bytes, i)?;
                if depth == 1 {
                    let token = &doc[i..end];
                    let name: String = serde_json::from_str(token).ok()?;
                    names.push(name);
                }
                i = end;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(names);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn scene_material_names(digest_raw: &str) -> Vec<String> {
    if let Some(mut names) = digest_material_names(digest_raw) {
        names.sort();
        return names;
    }
    let digest: Value = serde_json::from_str(digest_raw).unwrap_or(Value::Null);
    let mut names: Vec<String> = digest
        .get("materials")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// Compact fast path: pure FFI, no Python and no per-object walk.
fn gather_scene_compact(engine: &BlenderEngine, params: &Value) -> Result<Value, CommandError> {
    let base_raw = engine.scene_inspect_json().map_err(shim_err)?;
    let mut base: Value = serde_json::from_str(&base_raw).map_err(|e| {
        CommandError::new(ErrorCode::InternalError, format!("scene inspect JSON: {e}"))
    })?;
    let digest_raw = engine.scene_state_digest_json().map_err(shim_err)?;
    let engine_id = base
        .get("engine")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let include_bounds = params
        .get("include_bounds")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Reuse the parsed base rows (already the compact field set) and round vectors in place.
    let mut rows: Vec<Value> = match base.get_mut("objects").and_then(Value::as_array_mut) {
        Some(arr) => std::mem::take(arr),
        None => Vec::new(),
    };
    for row in rows.iter_mut() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        for key in ["location", "rotation_euler", "scale"] {
            if let Some(v) = obj.get(key).and_then(as_vec3) {
                obj.insert(key.into(), round_vec3(v));
            }
        }
        if let Some(props) = obj.get_mut("custom_props") {
            round_json_value(props);
        }
    }
    filter_object_rows(&mut rows, params);
    if include_bounds {
        attach_bounds(engine, &mut rows)?;
    }

    let materials = scene_material_names(&digest_raw);

    let mut out = Map::new();
    for key in [
        "scene_name",
        "frame_current",
        "frame_start",
        "frame_end",
        "fps",
        "engine",
        "resolution",
        "camera",
    ] {
        out.insert(
            key.to_string(),
            base.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    out.insert(
        "samples".into(),
        json!(scene_samples(engine, &engine_id).unwrap_or(0)),
    );
    out.insert("world".into(), scene_world(engine));
    out.insert("collections".into(), json!([]));
    out.insert("materials".into(), json!(materials));
    out.insert(
        "objects_total".into(),
        base.get("objects_total").cloned().unwrap_or(json!(0)),
    );
    out.insert("compact".into(), json!(true));
    out.insert("objects".into(), Value::Array(rows));
    Ok(Value::Object(out))
}

pub fn handle_inspect(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let compact = params
        .get("compact")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_bounds = params
        .get("include_bounds")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut out = if compact {
        gather_scene_compact(ctx.engine, params)?
    } else {
        let raw = gather_scene_full(ctx.engine)?;
        let mut rows: Vec<Value> = raw
            .get("objects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in rows.iter_mut() {
            if let Some(obj) = row.as_object_mut() {
                for key in ["location", "rotation_euler", "scale"] {
                    if let Some(v) = obj.get(key).and_then(as_vec3) {
                        obj.insert(key.to_string(), round_vec3(v));
                    }
                }
                if let Some(props) = obj.get_mut("custom_props") {
                    round_json_value(props);
                }
            }
        }
        filter_object_rows(&mut rows, params);
        if include_bounds {
            attach_bounds(ctx.engine, &mut rows)?;
        }
        let mut value = raw;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("objects".into(), Value::Array(rows));
        }
        value
    };
    if let Some(obj) = out.as_object_mut() {
        obj.entry("objects_total").or_insert(json!(0));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// scene.object_inspect
// ---------------------------------------------------------------------------

pub fn handle_object_inspect(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
        CommandError::new(
            ErrorCode::ValidationError,
            "scene.object_inspect requires 'name'",
        )
        .with_hint("Pass the exact object name, for example \"HeroHead\".")
    })?;
    require_object(ctx.engine, name)?;

    let requested_frame = params
        .get("frame")
        .and_then(Value::as_i64)
        .map(|f| f as i32);
    let previous_frame = ctx
        .engine
        .scene_inspect_json()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("frame_current").and_then(Value::as_i64))
        .unwrap_or(1) as i32;
    let changed = requested_frame.is_some_and(|f| f != previous_frame);
    if let Some(frame) = requested_frame
        && changed
    {
        ctx.engine.scene_set_frame(frame).map_err(shim_err)?;
    }
    let gathered = object_inspect_facts(ctx.engine, name);
    if changed {
        let _ = ctx.engine.scene_set_frame(previous_frame);
    }
    let mut out = gathered?;

    if let Some(obj) = out.as_object_mut() {
        let location = obj.get("location").and_then(as_vec3).unwrap_or([0.0; 3]);
        let rotation = obj
            .get("rotation_euler")
            .and_then(as_vec3)
            .unwrap_or([0.0; 3]);
        let scale = obj.get("scale").and_then(as_vec3).unwrap_or([1.0; 3]);
        let rotation_mode = obj.get("rotation_mode").cloned().unwrap_or(Value::Null);
        obj.insert(
            "transform".into(),
            json!({
                "location": round_vec3(location),
                "rotation_euler": round_vec3(rotation),
                "rotation_degrees": round_vec3(rotation.iter().map(|v| v.to_degrees())),
                "rotation_mode": rotation_mode,
                "scale": round_vec3(scale),
            }),
        );
        for key in ["location", "rotation_euler", "scale", "rotation_mode"] {
            obj.remove(key);
        }
        if let Some(corners) = obj.get("world_bbox").and_then(corners_from_json) {
            obj.insert("world_bbox".into(), bbox_payload(&corners));
        }
        if let Some(rows) = obj.get("world_matrix").and_then(Value::as_array).cloned() {
            let rounded: Vec<Value> = rows
                .iter()
                .map(|row| {
                    let vals: Vec<f64> = row
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_f64).collect())
                        .unwrap_or_default();
                    round_vec3(vals)
                })
                .collect();
            obj.insert("world_matrix".into(), Value::Array(rounded));
        }
    }
    round_json_value(&mut out);
    Ok(out)
}

/// Deep object facts (transform, bounds, mesh stats, custom-prop metadata, drivers, fcurves).
///
/// SHIM_TODO(ba_object_inspect_json: int32_t ba_object_inspect_json(const char *name,
///           char **out_json))
// TEMP_PY_ADAPTER
fn object_inspect_facts(engine: &BlenderEngine, name: &str) -> Result<Value, CommandError> {
    let code = [
        PY_PRELUDE,
        PY_DRIVERS_AND_FCURVES,
        "\nname = ", &py_lit(name), "\n",
        "scene = bpy.context.scene\n",
        "ob = bpy.data.objects.get(name)\n",
        "if ob is None:\n",
        "    result = {'ba_error': {'code': 'NOT_FOUND', 'message': \"Object '\" + name + \"' not found\"}}\n",
        "else:\n",
        "    dg = bpy.context.evaluated_depsgraph_get()\n",
        "    try: dg.update()\n",
        "    except Exception: pass\n",
        "    try:\n",
        "        ev = ob.evaluated_get(dg)\n",
        "        wm = [_vec(r) for r in ev.matrix_world]\n",
        "    except Exception:\n",
        "        wm = [_vec(r) for r in ob.matrix_world]\n",
        "    mesh = None\n",
        "    if ob.type == 'MESH' and ob.data is not None:\n",
        "        mesh = {'verts': len(ob.data.vertices), 'edges': len(ob.data.edges),\n",
        "                'polys': len(ob.data.polygons), 'has_uv': len(ob.data.uv_layers) > 0}\n",
        "    result = {'name': ob.name, 'type': ob.type, 'frame': int(scene.frame_current),\n",
        "              'parent': ob.parent.name if ob.parent is not None else None,\n",
        "              'hide_render': bool(ob.hide_render), 'hide_viewport': bool(ob.hide_viewport),\n",
        "              'location': _vec(ob.location), 'rotation_euler': _vec(ob.rotation_euler),\n",
        "              'rotation_mode': ob.rotation_mode, 'scale': _vec(ob.scale),\n",
        "              'world_matrix': wm, 'world_bbox': _bbox_corners(ob, dg), 'mesh': mesh,\n",
        "              'custom_props': _custom_props(ob, True),\n",
        "              'modifiers': _mods(ob, True), 'constraints': _cons(ob, True),\n",
        "              'materials': [s.material.name if s.material is not None else None for s in ob.material_slots],\n",
        "              'drivers': _drivers(ob), 'fcurves': _fcurves(ob)}\n",
    ]
    .concat();
    run_py(engine, &code)
}

// ---------------------------------------------------------------------------
// scene.validate (pure-Rust rules)
// ---------------------------------------------------------------------------

///
/// SHIM_TODO(ba_scene_validate_facts_json: int32_t ba_scene_validate_facts_json(char **out_json))
/// C++ fact gather for images, light energy, mesh element counts and render samples.
// TEMP_PY_ADAPTER
fn validate_facts(engine: &BlenderEngine) -> Result<Value, CommandError> {
    let code = [
        "import bpy, os\n",
        "scene = bpy.context.scene\n",
        "images = []\n",
        "for im in bpy.data.images:\n",
        "    if getattr(im, 'packed_file', None) is not None: continue\n",
        "    if im.source not in {'FILE', 'MOVIE', 'SEQUENCE', 'TILED'}: continue\n",
        "    fp = getattr(im, 'filepath', '') or ''\n",
        "    if not fp: continue\n",
        "    ap = os.path.abspath(bpy.path.abspath(fp))\n",
        "    images.append({'name': im.name, 'path': ap, 'exists': os.path.isfile(ap)})\n",
        "lights = {}\n",
        "meshes = {}\n",
        "for ob in scene.objects:\n",
        "    if ob.type == 'LIGHT' and ob.data is not None:\n",
        "        lights[ob.name] = float(getattr(ob.data, 'energy', 0.0))\n",
        "    elif ob.type == 'MESH' and ob.data is not None:\n",
        "        meshes[ob.name] = [len(ob.data.vertices), len(ob.data.polygons)]\n",
        "engine = scene.render.engine\n",
        "try:\n",
        "    samples = int(scene.cycles.samples) if engine == 'CYCLES' else int(scene.eevee.taa_render_samples)\n",
        "except Exception:\n",
        "    samples = 0\n",
        "result = {'engine': engine, 'samples': samples,\n",
        "          'resolution': [int(scene.render.resolution_x), int(scene.render.resolution_y),\n",
        "                          int(scene.render.resolution_percentage)],\n",
        "          'camera': scene.camera.name if scene.camera is not None else None,\n",
        "          'images': images, 'lights': lights, 'meshes': meshes}\n",
    ]
    .concat();
    run_py(engine, &code)
}

fn push_issue(
    issues: &mut Vec<Value>,
    severity: &str,
    code: &str,
    object: Option<&str>,
    message: String,
) {
    issues.push(json!({
        "severity": severity,
        "code": code,
        "object": object,
        "message": message,
    }));
}

pub fn handle_validate(
    ctx: &mut CommandContext<'_>,
    _params: &Value,
) -> Result<Value, CommandError> {
    ctx.engine.depsgraph_update().map_err(shim_err)?;
    let digest: Value = serde_json::from_str(
        &ctx.engine.scene_state_digest_json().map_err(shim_err)?,
    )
    .map_err(|e| CommandError::new(ErrorCode::InternalError, format!("scene digest JSON: {e}")))?;
    let facts = validate_facts(ctx.engine)?;
    let mut issues: Vec<Value> = Vec::new();

    let camera_name = facts.get("camera").and_then(Value::as_str);
    let objects = digest.get("objects").and_then(Value::as_object);

    match camera_name {
        None => push_issue(
            &mut issues,
            "error",
            "missing_camera",
            None,
            "Scene has no active camera; rendering will fail".to_string(),
        ),
        Some(cam) => {
            let cam_type = objects
                .and_then(|o| o.get(cam))
                .and_then(|row| row.get("type"))
                .and_then(Value::as_str);
            if cam_type != Some("CAMERA") {
                push_issue(
                    &mut issues,
                    "error",
                    "missing_camera",
                    Some(cam),
                    format!(
                        "Active camera '{cam}' is a {}, not a CAMERA object",
                        cam_type.unwrap_or("UNKNOWN")
                    ),
                );
            }
        }
    }

    if let Some(objects) = objects {
        for (name, row) in objects {
            if let Some(drivers) = row.get("drivers").and_then(Value::as_array) {
                for drv in drivers {
                    let path = drv.get("data_path").and_then(Value::as_str).unwrap_or("");
                    let index = drv.get("index").and_then(Value::as_i64).unwrap_or(0);
                    let label = format!("object:{path}[{index}]");
                    let simple = drv
                        .get("is_simple")
                        .or_else(|| drv.get("is_simple_expression"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !simple {
                        push_issue(
                            &mut issues,
                            "warning",
                            "non_simple_driver",
                            Some(name),
                            format!(
                                "Driver {label} uses a Python expression; it evaluates only with auto-exec enabled"
                            ),
                        );
                    }
                    let valid = drv.get("is_valid").and_then(Value::as_bool).unwrap_or(true);
                    if !valid {
                        let expression =
                            drv.get("expression").and_then(Value::as_str).unwrap_or("");
                        push_issue(
                            &mut issues,
                            "error",
                            "invalid_driver",
                            Some(name),
                            format!("Driver {label} is invalid: {expression:?}"),
                        );
                    }
                }
            }

            let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "LIGHT"
                && let Some(energy) = facts
                    .get("lights")
                    .and_then(|l| l.get(name))
                    .and_then(Value::as_f64)
                && energy <= 0.0
            {
                push_issue(
                    &mut issues,
                    "warning",
                    "zero_energy_light",
                    Some(name),
                    format!("Light '{name}' has energy {energy} and contributes no light"),
                );
            }
            if kind == "MESH"
                && let Some(stats) = facts.get("meshes").and_then(|m| m.get(name))
                && let Some(arr) = stats.as_array()
                && arr.len() >= 2
            {
                let verts = arr[0].as_u64().unwrap_or(0);
                let polys = arr[1].as_u64().unwrap_or(0);
                if verts == 0 && polys == 0 {
                    push_issue(
                        &mut issues,
                        "warning",
                        "empty_mesh",
                        Some(name),
                        format!("Mesh object '{name}' has no geometry"),
                    );
                }
            }

            if let Some(scale) = row.get("scale").and_then(as_vec3) {
                let axes: Vec<&str> = ["X", "Y", "Z"]
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| scale[*i].abs() <= 1e-8)
                    .map(|(_, a)| *a)
                    .collect();
                if !axes.is_empty() {
                    push_issue(
                        &mut issues,
                        "warning",
                        "zero_scale",
                        Some(name),
                        format!("Object '{name}' has zero scale on axis {}", axes.join(",")),
                    );
                }
            }
        }
    }

    if let Some(images) = facts.get("images").and_then(Value::as_array) {
        for image in images {
            let exists = image.get("exists").and_then(Value::as_bool).unwrap_or(true);
            if exists {
                continue;
            }
            let name = image.get("name").and_then(Value::as_str).unwrap_or("");
            let path = image.get("path").and_then(Value::as_str).unwrap_or("");
            push_issue(
                &mut issues,
                "warning",
                "missing_image",
                Some(name),
                format!("Image '{name}' points to a missing file: {path}"),
            );
        }
    }

    let resolution: Vec<i64> = facts
        .get("resolution")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    if resolution.len() == 3 && resolution.iter().any(|v| *v <= 0) {
        push_issue(
            &mut issues,
            "error",
            "invalid_resolution",
            None,
            format!(
                "Render resolution must be positive, got {}x{} at {}%",
                resolution[0], resolution[1], resolution[2]
            ),
        );
    }
    let samples = facts.get("samples").and_then(Value::as_i64).unwrap_or(0);
    let engine_id = facts
        .get("engine")
        .and_then(Value::as_str)
        .unwrap_or("BLENDER_EEVEE");
    if samples <= 0 {
        push_issue(
            &mut issues,
            "error",
            "invalid_samples",
            None,
            format!("Render samples for engine '{engine_id}' must be positive, got {samples}"),
        );
    }

    let error_count = issues
        .iter()
        .filter(|i| i.get("severity").and_then(Value::as_str) == Some("error"))
        .count();
    let warning_count = issues.len() - error_count;
    Ok(json!({
        "ok": error_count == 0,
        "error_count": error_count,
        "warning_count": warning_count,
        "issues": issues,
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("scene.inspect", handle_inspect);
    reg.register("scene.object_inspect", handle_object_inspect);
    reg.register("scene.validate", handle_validate);
}
