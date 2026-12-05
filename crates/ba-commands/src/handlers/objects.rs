//! Object CRUD, transforms, duplication, joining, and headless bmesh metadata.
//!
//! Creation uses direct C ABI primitives where possible:
//! - mesh primitives are generated in Rust and uploaded with `ba_mesh_upload`
//! - empties/cameras/lights/text are created with `ba_object_create` and configured via
//!   `ba_rna_*`
//! - transforms use `ba_object_transform` / `ba_object_set_parent`; look-at and
//!   keep-transform reparenting are computed in Rust and applied through RNA
//!
//! Missing C primitives (monkey topology, curve splines, duplicates, bmesh join, smooth
//! shading, collection moves, custom-property batches, mesh transform bake, orphan purge)
//! are isolated in one small adapter per operation, marked SHIM_TODO with the exact C
//! signature and TEMP_PY_ADAPTER. All validation, defaults and result shaping stay in
//! Rust; the adapter only performs the missing Blender execution step.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

use super::mesh::{MeshData, build_mesh_object, mesh_flat, set_smooth, validate_topology};
use super::scene::{
    as_vec3, identity4, invert4, mat4_mul, object_parent_inverse, object_summary,
    object_world_matrix, py_lit, require_object, rna_key, rna_opt, round_vec3, run_py,
    shape_object_summary, shim_err,
};

const MESH_PRIMITIVES: &[&str] = &[
    "cube",
    "ico_sphere",
    "uv_sphere",
    "cylinder",
    "cone",
    "torus",
    "plane",
    "grid",
    "monkey",
    "mesh",
];

const ALL_TYPES: &[&str] = &[
    "cube",
    "ico_sphere",
    "uv_sphere",
    "cylinder",
    "cone",
    "torus",
    "plane",
    "grid",
    "monkey",
    "empty",
    "camera",
    "light",
    "curve",
    "text",
    "mesh",
];

const LIGHT_TYPES: &[&str] = &["POINT", "SUN", "SPOT", "AREA"];
const CUSTOM_PROP_META: &[&str] = &[
    "description",
    "min",
    "max",
    "soft_min",
    "soft_max",
    "default",
    "step",
    "precision",
    "subtype",
];

// ---------------------------------------------------------------------------
// Small parsing helpers
// ---------------------------------------------------------------------------

fn validation(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(
        "Run `ba describe <command>` (or `ba commands`) to inspect the parameter schema.",
    )
}

fn require_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, CommandError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| validation(format!("'{key}' is required and must be a string")))
}

fn opt_vec3(params: &Value, key: &str) -> Result<Option<[f64; 3]>, CommandError> {
    match params.get(key) {
        None => Ok(None),
        Some(value) => as_vec3(value)
            .map(Some)
            .ok_or_else(|| validation(format!("'{key}' must be a list of exactly 3 numbers"))),
    }
}

fn rotation_from_params(params: &Value) -> Result<Option<[f64; 3]>, CommandError> {
    let euler = params.get("rotation_euler");
    let degrees = params.get("rotation_degrees");
    if euler.is_some() && degrees.is_some() {
        return Err(
            validation("Provide either rotation_euler or rotation_degrees, not both")
                .with_details(json!({"rotation_euler": euler, "rotation_degrees": degrees})),
        );
    }
    if let Some(value) = degrees {
        let v = as_vec3(value)
            .ok_or_else(|| validation("'rotation_degrees' must be a list of exactly 3 numbers"))?;
        return Ok(Some(v.map(f64::to_radians)));
    }
    match euler {
        Some(value) => Ok(Some(as_vec3(value).ok_or_else(|| {
            validation("'rotation_euler' must be a list of exactly 3 numbers (radians)")
        })?)),
        None => Ok(None),
    }
}

fn f32v(v: [f64; 3]) -> [f32; 3] {
    [v[0] as f32, v[1] as f32, v[2] as f32]
}

fn pnum(params: &Value, key: &str, default: f64) -> f64 {
    params.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn pint(params: &Value, key: &str, default: i64) -> i64 {
    params
        .get(key)
        .and_then(Value::as_i64)
        .or_else(|| {
            params
                .get(key)
                .and_then(Value::as_f64)
                .map(|f| f.round() as i64)
        })
        .unwrap_or(default)
}

// ---------------------------------------------------------------------------
// Vector / quaternion / matrix math (Blender conventions: quat = w,x,y,z)
// ---------------------------------------------------------------------------

type V3 = [f64; 3];
type M3 = [[f64; 3]; 3];

fn v_add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn v_sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn v_scale(a: V3, s: f64) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn v_dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn v_cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn v_len(a: V3) -> f64 {
    v_dot(a, a).sqrt()
}
fn v_norm(a: V3) -> Option<V3> {
    let l = v_len(a);
    if l < 1e-12 {
        return None;
    }
    Some(v_scale(a, 1.0 / l))
}

fn mat3_from_quat(q: [f64; 4]) -> M3 {
    let [w, x, y, z] = q;
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
        ],
        [
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
        ],
        [
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

fn quat_from_mat3(m: M3) -> [f64; 4] {
    let trace = m[0][0] + m[1][1] + m[2][2];
    let mut q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [
            0.25 * s,
            (m[2][1] - m[1][2]) / s,
            (m[0][2] - m[2][0]) / s,
            (m[1][0] - m[0][1]) / s,
        ]
    } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt() * 2.0;
        [
            (m[2][1] - m[1][2]) / s,
            0.25 * s,
            (m[0][1] + m[1][0]) / s,
            (m[0][2] + m[2][0]) / s,
        ]
    } else if m[1][1] > m[2][2] {
        let s = (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt() * 2.0;
        [
            (m[0][2] - m[2][0]) / s,
            (m[0][1] + m[1][0]) / s,
            0.25 * s,
            (m[1][2] + m[2][1]) / s,
        ]
    } else {
        let s = (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt() * 2.0;
        [
            (m[1][0] - m[0][1]) / s,
            (m[0][2] + m[2][0]) / s,
            (m[1][2] + m[2][1]) / s,
            0.25 * s,
        ]
    };
    quat_normalize(&mut q);
    q
}

fn quat_normalize(q: &mut [f64; 4]) {
    let l = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if l > 1e-12 {
        for v in q.iter_mut() {
            *v /= l;
        }
    } else {
        *q = [1.0, 0.0, 0.0, 0.0];
    }
}

fn quat_mul(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0] * b[0] - a[1] * b[1] - a[2] * b[2] - a[3] * b[3],
        a[0] * b[1] + a[1] * b[0] + a[2] * b[3] - a[3] * b[2],
        a[0] * b[2] - a[1] * b[3] + a[2] * b[0] + a[3] * b[1],
        a[0] * b[3] + a[1] * b[2] - a[2] * b[1] + a[3] * b[0],
    ]
}

fn quat_conj(q: [f64; 4]) -> [f64; 4] {
    [q[0], -q[1], -q[2], -q[3]]
}

fn rot_axis(axis: char, angle: f64) -> M3 {
    let (s, c) = angle.sin_cos();
    match axis {
        'X' => [[1.0, 0.0, 0.0], [0.0, c, -s], [0.0, s, c]],
        'Y' => [[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]],
        _ => [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]],
    }
}

fn mat3_mul(a: M3, b: M3) -> M3 {
    let mut out = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

fn euler_to_quat(e: V3, order: &str) -> [f64; 4] {
    let mut m = [[1.0f64, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    // Blender applies the axes in string order: "XYZ" = Rz * Ry * Rx.
    for (idx, axis) in order.chars().enumerate() {
        let angle = match axis {
            'X' => e[0],
            'Y' => e[1],
            _ => e[2],
        };
        let _ = idx;
        m = mat3_mul(rot_axis(axis, angle), m);
    }
    quat_from_mat3(m)
}

fn clamp_unit(v: f64) -> f64 {
    v.max(-1.0).min(1.0)
}

fn mat3_to_euler(m: M3, order: &str) -> V3 {
    let (m11, m12, m13) = (m[0][0], m[0][1], m[0][2]);
    let (m21, m22, m23) = (m[1][0], m[1][1], m[1][2]);
    let (m31, m32, m33) = (m[2][0], m[2][1], m[2][2]);
    match order {
        "XZY" => {
            let z = clamp_unit(-m12).asin();
            if m12.abs() < 0.999_999_9 {
                [m32.atan2(m22), m13.atan2(m11), z]
            } else {
                [0.0, (-m31).atan2(m33), z]
            }
        }
        "YXZ" => {
            let x = clamp_unit(-m23).asin();
            if m23.abs() < 0.999_999_9 {
                [x, m13.atan2(m33), m21.atan2(m22)]
            } else {
                [x, (-m31).atan2(m11), 0.0]
            }
        }
        "YZX" => {
            let z = clamp_unit(m21).asin();
            if m21.abs() < 0.999_999_9 {
                [(-m31).atan2(m11), (-m23).atan2(m22), z]
            } else {
                [0.0, m32.atan2(m33), z]
            }
        }
        "ZXY" => {
            let x = clamp_unit(m32).asin();
            if m32.abs() < 0.999_999_9 {
                [x, (-m31).atan2(m33), (-m12).atan2(m22)]
            } else {
                [x, 0.0, m13.atan2(m11)]
            }
        }
        "ZYX" => {
            let y = clamp_unit(-m31).asin();
            if m31.abs() < 0.999_999_9 {
                [m32.atan2(m33), y, m21.atan2(m11)]
            } else {
                [(-m23).atan2(m22), y, 0.0]
            }
        }
        _ => {
            let y = clamp_unit(m13).asin();
            if m13.abs() < 0.999_999_9 {
                [(-m23).atan2(m33), y, (-m12).atan2(m11)]
            } else {
                [m32.atan2(m22), y, 0.0]
            }
        }
    }
}

fn axis_vector(axis: &str) -> Option<V3> {
    match axis {
        "-Z" => Some([0.0, 0.0, -1.0]),
        "Z" => Some([0.0, 0.0, 1.0]),
        "-Y" => Some([0.0, -1.0, 0.0]),
        "Y" => Some([0.0, 1.0, 0.0]),
        "-X" => Some([-1.0, 0.0, 0.0]),
        "X" => Some([1.0, 0.0, 0.0]),
        _ => None,
    }
}

fn mat3_from_cols(x: V3, y: V3, z: V3) -> M3 {
    [[x[0], y[0], z[0]], [x[1], y[1], z[1]], [x[2], y[2], z[2]]]
}

fn mat3_transpose(m: M3) -> M3 {
    [
        [m[0][0], m[1][0], m[2][0]],
        [m[0][1], m[1][1], m[2][1]],
        [m[0][2], m[1][2], m[2][2]],
    ]
}

fn look_quat(dir: V3, track: &str, up: &str) -> Option<[f64; 4]> {
    let t_local = axis_vector(track)?;
    let u_local = axis_vector(up)?;
    let target = v_norm(dir)?;
    if v_len(v_cross(t_local, u_local)) < 1e-9 {
        return None;
    }
    let mut world_up = [0.0, 0.0, 1.0];
    if v_dot(target, world_up).abs() > 0.9999 {
        world_up = [0.0, 1.0, 0.0];
    }
    let u1 = v_norm(v_sub(u_local, v_scale(t_local, v_dot(u_local, t_local))))?;
    let z1 = v_cross(t_local, u1);
    let u2 = v_norm(v_sub(world_up, v_scale(target, v_dot(world_up, target))))?;
    let z2 = v_cross(target, u2);
    let source = mat3_from_cols(t_local, u1, z1);
    let dest = mat3_from_cols(target, u2, z2);
    let rotation = mat3_mul(dest, mat3_transpose(source));
    Some(quat_from_mat3(rotation))
}

fn quat_from_axis_angle(v: [f64; 4]) -> [f64; 4] {
    let angle = v[0];
    let mut axis = [v[1], v[2], v[3]];
    if v_len(axis) < 1e-12 {
        axis = [0.0, 0.0, 1.0];
    }
    let n = v_norm(axis).unwrap_or([0.0, 0.0, 1.0]);
    let (s, c) = (angle / 2.0).sin_cos();
    [c, n[0] * s, n[1] * s, n[2] * s]
}

fn axis_angle_from_quat(q: [f64; 4]) -> [f64; 4] {
    let w = clamp_unit(q[0]);
    let angle = 2.0 * w.acos();
    let s = (1.0 - w * w).sqrt();
    if s < 1e-9 {
        [0.0, 0.0, 0.0, 1.0]
    } else {
        [angle, q[1] / s, q[2] / s, q[3] / s]
    }
}

fn decompose(m: [[f64; 4]; 4]) -> (V3, [f64; 4], V3) {
    let t = [m[0][3], m[1][3], m[2][3]];
    let mut c0 = [m[0][0], m[1][0], m[2][0]];
    let mut c1 = [m[0][1], m[1][1], m[2][1]];
    let c2 = [m[0][2], m[1][2], m[2][2]];
    let mut s = [v_len(c0), v_len(c1), v_len(c2)];
    let det = v_dot(c0, v_cross(c1, c2));
    if det < 0.0 {
        s[0] = -s[0];
        c0 = v_scale(c0, -1.0);
    }
    if s[0] == 0.0 {
        c0 = [1.0, 0.0, 0.0];
    } else {
        c0 = v_scale(c0, 1.0 / s[0].abs());
    }
    if s[1] == 0.0 {
        c1 = [0.0, 1.0, 0.0];
    } else {
        c1 = v_scale(c1, 1.0 / s[1]);
    }
    let c2n = if s[2] == 0.0 {
        v_cross(c0, c1)
    } else {
        v_scale(c2, 1.0 / s[2])
    };
    let q = quat_from_mat3(mat3_from_cols(c0, c1, c2n));
    (t, q, s)
}

// ---------------------------------------------------------------------------
// Rotation application
// ---------------------------------------------------------------------------

fn rotation_mode(engine: &BlenderEngine, name: &str) -> Result<String, CommandError> {
    Ok(rna_opt(engine, &format!("{}.rotation_mode", rna_key(name)))
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "XYZ".to_string()))
}

fn set_rotation_quat(
    engine: &BlenderEngine,
    name: &str,
    mode: &str,
    q: [f64; 4],
) -> Result<(), CommandError> {
    match mode {
        "QUATERNION" => {
            let v = [q[0] as f32, q[1] as f32, q[2] as f32, q[3] as f32];
            engine
                .rna_set_f32_array(&format!("{}.rotation_quaternion", rna_key(name)), &v)
                .map_err(shim_err)
        }
        "AXIS_ANGLE" => {
            let aa = axis_angle_from_quat(q);
            let v = [aa[0] as f32, aa[1] as f32, aa[2] as f32, aa[3] as f32];
            engine
                .rna_set_f32_array(&format!("{}.rotation_axis_angle", rna_key(name)), &v)
                .map_err(shim_err)
        }
        other => {
            let e = mat3_to_euler(mat3_from_quat(q), other);
            engine
                .object_transform(name, None, Some(f32v(e)), None, false)
                .map_err(shim_err)
        }
    }
}

fn current_rotation_quat(
    engine: &BlenderEngine,
    name: &str,
    mode: &str,
) -> Result<[f64; 4], CommandError> {
    match mode {
        "QUATERNION" => {
            let v = rna_opt(engine, &format!("{}.rotation_quaternion", rna_key(name)))
                .and_then(|v| {
                    v.as_array()
                        .map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>())
                })
                .filter(|v| v.len() == 4)
                .unwrap_or_else(|| vec![1.0, 0.0, 0.0, 0.0]);
            Ok([v[0], v[1], v[2], v[3]])
        }
        "AXIS_ANGLE" => {
            let v = rna_opt(engine, &format!("{}.rotation_axis_angle", rna_key(name)))
                .and_then(|v| {
                    v.as_array()
                        .map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>())
                })
                .filter(|v| v.len() == 4)
                .unwrap_or_else(|| vec![0.0, 0.0, 0.0, 1.0]);
            Ok(quat_from_axis_angle([v[0], v[1], v[2], v[3]]))
        }
        other => {
            let e = super::scene::object_vec3(engine, name, "rotation_euler")?;
            Ok(euler_to_quat(e, other))
        }
    }
}

fn apply_decomposed(
    engine: &BlenderEngine,
    name: &str,
    mode: &str,
    world: [[f64; 4]; 4],
) -> Result<(), CommandError> {
    let (t, q, s) = decompose(world);
    engine
        .object_transform(name, Some(f32v(t)), None, Some(f32v(s)), false)
        .map_err(shim_err)?;
    set_rotation_quat(engine, name, mode, q)
}

// ---------------------------------------------------------------------------
// RNA helpers for creation
// ---------------------------------------------------------------------------

fn rna_set_str(engine: &BlenderEngine, path: &str, value: &str) -> Result<(), CommandError> {
    engine.rna_set_str(path, value).map_err(shim_err)
}

fn rna_set_bool(engine: &BlenderEngine, path: &str, value: bool) -> Result<(), CommandError> {
    engine.rna_set_bool(path, value).map_err(shim_err)
}

fn rna_set_f64(engine: &BlenderEngine, path: &str, value: f64) -> Result<(), CommandError> {
    engine.rna_set_f64(path, value).map_err(shim_err)
}

fn configure_camera(engine: &BlenderEngine, name: &str, p: &Value) -> Result<(), CommandError> {
    let data = format!("{}.data", rna_key(name));
    let kind = p
        .get("camera_type")
        .and_then(Value::as_str)
        .unwrap_or("PERSP");
    rna_set_str(engine, &format!("{data}.type"), kind)?;
    rna_set_f64(engine, &format!("{data}.lens"), pnum(p, "lens", 50.0))?;
    rna_set_f64(
        engine,
        &format!("{data}.sensor_width"),
        pnum(p, "sensor_width", 36.0),
    )?;
    rna_set_f64(
        engine,
        &format!("{data}.clip_start"),
        pnum(p, "clip_start", 0.1),
    )?;
    rna_set_f64(
        engine,
        &format!("{data}.clip_end"),
        pnum(p, "clip_end", 1000.0),
    )?;
    if let Some(scale) = p.get("ortho_scale").and_then(Value::as_f64) {
        rna_set_f64(engine, &format!("{data}.ortho_scale"), scale)?;
    }
    Ok(())
}

fn configure_light(engine: &BlenderEngine, name: &str, p: &Value) -> Result<(), CommandError> {
    let data = format!("{}.data", rna_key(name));
    let kind = p
        .get("light_type")
        .and_then(Value::as_str)
        .unwrap_or("POINT");
    if !LIGHT_TYPES.contains(&kind) {
        return Err(validation(format!(
            "Unsupported light_type '{kind}'; use one of {LIGHT_TYPES:?}"
        )));
    }
    rna_set_str(engine, &format!("{data}.type"), kind)?;
    if let Some(color) = p.get("color").and_then(Value::as_array) {
        let rgb: Vec<f32> = color
            .iter()
            .take(3)
            .filter_map(Value::as_f64)
            .map(|v| v as f32)
            .collect();
        if rgb.len() == 3 {
            engine
                .rna_set_f32_array(&format!("{data}.color"), &rgb)
                .map_err(shim_err)?;
        }
    }
    let default_energy = if kind == "SUN" { 3.0 } else { 1000.0 };
    rna_set_f64(
        engine,
        &format!("{data}.energy"),
        pnum(p, "energy", default_energy),
    )?;
    match kind {
        "POINT" | "SPOT" => {
            let soft = pnum(
                p,
                "shadow_soft_size",
                pnum(p, "size", pnum(p, "radius", 0.25)),
            );
            rna_set_f64(engine, &format!("{data}.shadow_soft_size"), soft)?;
            if kind == "SPOT" {
                rna_set_f64(
                    engine,
                    &format!("{data}.spot_size"),
                    pnum(p, "spot_size_degrees", 45.0).to_radians(),
                )?;
                rna_set_f64(
                    engine,
                    &format!("{data}.spot_blend"),
                    pnum(p, "spot_blend", 0.15),
                )?;
            }
        }
        "AREA" => {
            rna_set_f64(engine, &format!("{data}.size"), pnum(p, "size", 1.0))?;
            if let Some(size_y) = p.get("size_y").and_then(Value::as_f64) {
                rna_set_str(engine, &format!("{data}.shape"), "RECTANGLE")?;
                rna_set_f64(engine, &format!("{data}.size_y"), size_y)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn configure_text(engine: &BlenderEngine, name: &str, p: &Value) -> Result<(), CommandError> {
    let data = format!("{}.data", rna_key(name));
    let body = p.get("text").and_then(Value::as_str).unwrap_or("Text");
    rna_set_str(engine, &format!("{data}.body"), body)?;
    if let Some(size) = p.get("size").and_then(Value::as_f64) {
        rna_set_f64(engine, &format!("{data}.size"), size)?;
    }
    rna_set_f64(engine, &format!("{data}.extrude"), pnum(p, "extrude", 0.0))?;
    rna_set_str(
        engine,
        &format!("{data}.align_x"),
        p.get("align_x").and_then(Value::as_str).unwrap_or("LEFT"),
    )?;
    Ok(())
}

/// Build a curve spline on an existing curve object.
///
/// SHIM_TODO(ba_curve_build: int32_t ba_curve_build(const char *obj_name, const char *params_json))
// TEMP_PY_ADAPTER
fn build_curve(engine: &BlenderEngine, name: &str, p: &Value) -> Result<(), CommandError> {
    let code = [
        "import bpy, json, math\n",
        "name = ",
        &py_lit(name),
        "\n",
        "p = json.loads(",
        &py_lit(&p.to_string()),
        ")\n",
        "ob = bpy.data.objects[name]\n",
        "curve = ob.data\n",
        "curve.dimensions = '3D'\n",
        "points = p.get('points')\n",
        "if points:\n",
        "    spline = curve.splines.new('POLY')\n",
        "    spline.points.add(len(points) - 1)\n",
        "    for point, co in zip(spline.points, points):\n",
        "        point.co = (float(co[0]), float(co[1]), float(co[2]), 1.0)\n",
        "    spline.use_cyclic_u = bool(p.get('cyclic', False))\n",
        "else:\n",
        "    radius = float(p.get('radius', 1.0))\n",
        "    spline = curve.splines.new('BEZIER')\n",
        "    spline.bezier_points.add(3)\n",
        "    for idx, bp in enumerate(spline.bezier_points):\n",
        "        angle = 2.0 * math.pi * idx / 4.0\n",
        "        bp.co = (radius * math.cos(angle), radius * math.sin(angle), 0.0)\n",
        "        bp.handle_left_type = 'AUTO'\n",
        "        bp.handle_right_type = 'AUTO'\n",
        "    spline.use_cyclic_u = True\n",
        "if p.get('extrude'):\n",
        "    curve.bevel_depth = float(p['extrude'])\n",
        "result = {'ok': True}\n",
    ]
    .concat();
    run_py(engine, &code).map(|_| ())
}

/// Extract Blender's monkey topology as vertex/face arrays.
///
/// SHIM_TODO(ba_mesh_primitive_monkey: int32_t ba_mesh_primitive_monkey(const char *params_json,
///           char **out_json)) - native C++ monkey topology.
// TEMP_PY_ADAPTER
fn monkey_mesh(engine: &BlenderEngine, p: &Value) -> Result<MeshData, CommandError> {
    let code = [
        "import bmesh, json, math\n",
        "from mathutils import Vector\n",
        "p = json.loads(",
        &py_lit(&p.to_string()),
        ")\n",
        "bm = bmesh.new()\n",
        "bmesh.ops.create_monkey(bm)\n",
        "size = float(p.get('size', 1.0))\n",
        "if size != 1.0:\n",
        "    bmesh.ops.scale(bm, vec=Vector((size, size, size)), verts=list(bm.verts))\n",
        "bm.verts.ensure_lookup_table()\n",
        "idx = {v: i for i, v in enumerate(bm.verts)}\n",
        "verts = [[float(c) for c in v.co] for v in bm.verts]\n",
        "faces = [[idx[l.vert] for l in f.loops] for f in bm.faces]\n",
        "bm.free()\n",
        "result = {'verts': verts, 'faces': faces}\n",
    ]
    .concat();
    let value = run_py(engine, &code)?;
    let verts = value
        .get("verts")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(as_vec3).collect::<Vec<[f64; 3]>>())
        .unwrap_or_default();
    let faces = value
        .get("faces")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    row.as_array().map(|ids| {
                        ids.iter()
                            .filter_map(|i| i.as_u64().map(|v| v as u32))
                            .collect::<Vec<u32>>()
                    })
                })
                .filter(|f| f.len() >= 3)
                .collect::<Vec<Vec<u32>>>()
        })
        .unwrap_or_default();
    Ok(MeshData {
        verts,
        faces,
        edges: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Primitive generators (pure Rust; dimensions in metres)
// ---------------------------------------------------------------------------

fn push_quad(faces: &mut Vec<Vec<u32>>, a: u32, b: u32, c: u32, d: u32) {
    faces.push(vec![a, b, c, d]);
}

fn cube_mesh(size: f64) -> MeshData {
    let h = size / 2.0;
    let verts = vec![
        [-h, -h, -h],
        [h, -h, -h],
        [h, h, -h],
        [-h, h, -h],
        [-h, -h, h],
        [h, -h, h],
        [h, h, h],
        [-h, h, h],
    ];
    let mut faces = Vec::with_capacity(6);
    push_quad(&mut faces, 0, 3, 2, 1);
    push_quad(&mut faces, 4, 5, 6, 7);
    push_quad(&mut faces, 0, 1, 5, 4);
    push_quad(&mut faces, 1, 2, 6, 5);
    push_quad(&mut faces, 2, 3, 7, 6);
    push_quad(&mut faces, 3, 0, 4, 7);
    MeshData {
        verts,
        faces,
        edges: Vec::new(),
    }
}

fn plane_mesh(size: f64) -> MeshData {
    let h = size / 2.0;
    let verts = vec![[-h, -h, 0.0], [h, -h, 0.0], [h, h, 0.0], [-h, h, 0.0]];
    MeshData {
        verts,
        faces: vec![vec![0, 1, 2, 3]],
        edges: Vec::new(),
    }
}

fn grid_mesh(size: f64, seg_x: usize, seg_y: usize) -> MeshData {
    let mut verts = Vec::with_capacity((seg_x + 1) * (seg_y + 1));
    for iy in 0..=seg_y {
        let y = -size / 2.0 + size * iy as f64 / seg_y as f64;
        for ix in 0..=seg_x {
            let x = -size / 2.0 + size * ix as f64 / seg_x as f64;
            verts.push([x, y, 0.0]);
        }
    }
    let mut faces = Vec::with_capacity(seg_x * seg_y);
    let row = (seg_x + 1) as u32;
    for iy in 0..seg_y as u32 {
        for ix in 0..seg_x as u32 {
            let a = iy * row + ix;
            push_quad(&mut faces, a, a + 1, a + 1 + row, a + row);
        }
    }
    MeshData {
        verts,
        faces,
        edges: Vec::new(),
    }
}

fn uv_sphere_mesh(radius: f64, segments: usize, rings: usize) -> MeshData {
    let seg = segments.max(3);
    let ring = rings.max(3);
    let mut verts = Vec::with_capacity(seg * (ring - 1) + 2);
    verts.push([0.0, 0.0, radius]);
    for i in 1..ring {
        let phi = std::f64::consts::PI * i as f64 / ring as f64;
        let z = radius * phi.cos();
        let r = radius * phi.sin();
        for j in 0..seg {
            let theta = std::f64::consts::TAU * j as f64 / seg as f64;
            verts.push([r * theta.cos(), r * theta.sin(), z]);
        }
    }
    let south = verts.len() as u32;
    verts.push([0.0, 0.0, -radius]);

    let mut faces = Vec::with_capacity(seg * ring);
    let row = seg as u32;
    for j in 0..seg as u32 {
        let next = (j + 1) % row;
        faces.push(vec![0, 1 + j, 1 + next]);
    }
    for i in 0..(ring - 2) as u32 {
        let base = 1 + i * row;
        let next_base = base + row;
        for j in 0..row {
            let next = (j + 1) % row;
            push_quad(
                &mut faces,
                base + j,
                next_base + j,
                next_base + next,
                base + next,
            );
        }
    }
    let last_base = 1 + (ring - 2) as u32 * row;
    for j in 0..row {
        let next = (j + 1) % row;
        faces.push(vec![south, last_base + next, last_base + j]);
    }
    MeshData {
        verts,
        faces,
        edges: Vec::new(),
    }
}

fn ico_sphere_mesh(radius: f64, subdivisions: i64) -> MeshData {
    let t = (1.0 + 5.0f64.sqrt()) / 2.0;
    let mut verts: Vec<V3> = vec![
        [-1.0, t, 0.0],
        [1.0, t, 0.0],
        [-1.0, -t, 0.0],
        [1.0, -t, 0.0],
        [0.0, -1.0, t],
        [0.0, 1.0, t],
        [0.0, -1.0, -t],
        [0.0, 1.0, -t],
        [t, 0.0, -1.0],
        [t, 0.0, 1.0],
        [-t, 0.0, -1.0],
        [-t, 0.0, 1.0],
    ];
    for v in verts.iter_mut() {
        if let Some(n) = v_norm(*v) {
            *v = v_scale(n, radius);
        }
    }
    let mut faces: Vec<[u32; 3]> = vec![
        [0, 11, 5],
        [0, 5, 1],
        [0, 1, 7],
        [0, 7, 10],
        [0, 10, 11],
        [1, 5, 9],
        [5, 11, 4],
        [11, 10, 2],
        [10, 7, 6],
        [7, 1, 8],
        [3, 9, 4],
        [3, 4, 2],
        [3, 2, 6],
        [3, 6, 8],
        [3, 8, 9],
        [4, 9, 5],
        [2, 4, 11],
        [6, 2, 10],
        [8, 6, 7],
        [9, 8, 1],
    ];
    // Orient every face outward before subdividing.
    for face in faces.iter_mut() {
        let a = verts[face[0] as usize];
        let b = verts[face[1] as usize];
        let c = verts[face[2] as usize];
        if v_dot(v_cross(v_sub(b, a), v_sub(c, a)), a) < 0.0 {
            face.swap(1, 2);
        }
    }
    let levels = (subdivisions.max(1) - 1) as usize;
    for _ in 0..levels {
        let mut cache: std::collections::HashMap<(u32, u32), u32> =
            std::collections::HashMap::new();
        let mut next = Vec::with_capacity(faces.len() * 4);
        let add_mid = |a: u32,
                       b: u32,
                       verts: &mut Vec<V3>,
                       cache: &mut std::collections::HashMap<(u32, u32), u32>|
         -> u32 {
            let key = if a < b { (a, b) } else { (b, a) };
            if let Some(idx) = cache.get(&key) {
                return *idx;
            }
            let mid = v_scale(v_add(verts[a as usize], verts[b as usize]), 0.5);
            let n = v_norm(mid).unwrap_or([0.0, 0.0, 1.0]);
            let idx = verts.len() as u32;
            verts.push(v_scale(n, radius));
            cache.insert(key, idx);
            idx
        };
        for f in &faces {
            let a = f[0];
            let b = f[1];
            let c = f[2];
            let ab = add_mid(a, b, &mut verts, &mut cache);
            let bc = add_mid(b, c, &mut verts, &mut cache);
            let ca = add_mid(c, a, &mut verts, &mut cache);
            next.push([a, ab, ca]);
            next.push([b, bc, ab]);
            next.push([c, ca, bc]);
            next.push([ab, bc, ca]);
        }
        faces = next;
    }
    MeshData {
        verts,
        faces: faces.iter().map(|f| vec![f[0], f[1], f[2]]).collect(),
        edges: Vec::new(),
    }
}

fn cylinder_mesh(radius: f64, depth: f64, segments: usize) -> MeshData {
    let seg = segments.max(3);
    let h = depth / 2.0;
    let mut verts = Vec::with_capacity(seg * 2);
    for z in [-h, h] {
        for j in 0..seg {
            let theta = std::f64::consts::TAU * j as f64 / seg as f64;
            verts.push([radius * theta.cos(), radius * theta.sin(), z]);
        }
    }
    let mut faces = Vec::with_capacity(seg + 2);
    for j in 0..seg as u32 {
        let next = (j + 1) % seg as u32;
        push_quad(&mut faces, j, next, seg as u32 + next, seg as u32 + j);
    }
    let mut bottom: Vec<u32> = (0..seg as u32).collect();
    bottom.reverse();
    faces.push(bottom);
    faces.push((seg as u32..2 * seg as u32).collect());
    MeshData {
        verts,
        faces,
        edges: Vec::new(),
    }
}

fn cone_mesh(radius: f64, radius2: f64, depth: f64, segments: usize) -> MeshData {
    let seg = segments.max(3);
    let h = depth / 2.0;
    let mut verts = Vec::new();
    for j in 0..seg {
        let theta = std::f64::consts::TAU * j as f64 / seg as f64;
        verts.push([radius * theta.cos(), radius * theta.sin(), -h]);
    }
    let mut faces = Vec::new();
    if radius2 <= 0.0 {
        let apex = verts.len() as u32;
        verts.push([0.0, 0.0, h]);
        for j in 0..seg as u32 {
            let next = (j + 1) % seg as u32;
            faces.push(vec![j, next, apex]);
        }
        let mut bottom: Vec<u32> = (0..seg as u32).collect();
        bottom.reverse();
        faces.push(bottom);
    } else {
        for j in 0..seg {
            let theta = std::f64::consts::TAU * j as f64 / seg as f64;
            verts.push([radius2 * theta.cos(), radius2 * theta.sin(), h]);
        }
        for j in 0..seg as u32 {
            let next = (j + 1) % seg as u32;
            push_quad(&mut faces, j, next, seg as u32 + next, seg as u32 + j);
        }
        let mut bottom: Vec<u32> = (0..seg as u32).collect();
        bottom.reverse();
        faces.push(bottom);
        faces.push((seg as u32..2 * seg as u32).collect());
    }
    MeshData {
        verts,
        faces,
        edges: Vec::new(),
    }
}

fn torus_mesh(major: f64, minor: f64, useg: usize, vseg: usize) -> MeshData {
    let useg = useg.max(3);
    let vseg = vseg.max(3);
    let mut verts = Vec::with_capacity(useg * vseg);
    for i in 0..useg {
        let theta = std::f64::consts::TAU * i as f64 / useg as f64;
        let (ct, st) = theta.sin_cos();
        for j in 0..vseg {
            let phi = std::f64::consts::TAU * j as f64 / vseg as f64;
            let ring = major + minor * phi.cos();
            verts.push([ring * ct, ring * st, minor * phi.sin()]);
        }
    }
    let mut faces = Vec::with_capacity(useg * vseg);
    for i in 0..useg as u32 {
        let ni = (i + 1) % useg as u32;
        for j in 0..vseg as u32 {
            let nj = (j + 1) % vseg as u32;
            push_quad(
                &mut faces,
                i * vseg as u32 + j,
                i * vseg as u32 + nj,
                ni * vseg as u32 + nj,
                ni * vseg as u32 + j,
            );
        }
    }
    MeshData {
        verts,
        faces,
        edges: Vec::new(),
    }
}

fn explicit_mesh(p: &Value) -> Result<MeshData, CommandError> {
    let verts_json = p.get("vertices").and_then(Value::as_array).ok_or_else(|| {
        validation("object.create type='mesh' requires params.vertices")
            .with_details(json!({"type": "mesh"}))
    })?;
    let mut verts = Vec::with_capacity(verts_json.len());
    for (i, v) in verts_json.iter().enumerate() {
        let vec = as_vec3(v).ok_or_else(|| {
            validation(format!("params.vertices[{i}] must be a list of 3 numbers"))
        })?;
        verts.push(vec);
    }
    if verts.is_empty() {
        return Err(validation(
            "params.vertices must contain at least one vertex",
        ));
    }
    let mut edges: Vec<[i64; 2]> = Vec::new();
    if let Some(rows) = p.get("edges").and_then(Value::as_array) {
        for (i, row) in rows.iter().enumerate() {
            let ids = row.as_array().ok_or_else(|| {
                validation(format!("params.edges[{i}] must be a list of 2 integers"))
            })?;
            if ids.len() != 2 {
                return Err(validation(format!(
                    "params.edges[{i}] must have exactly 2 indices"
                )));
            }
            edges.push([
                ids[0]
                    .as_i64()
                    .ok_or_else(|| validation("edges must contain integers"))?,
                ids[1]
                    .as_i64()
                    .ok_or_else(|| validation("edges must contain integers"))?,
            ]);
        }
    }
    let mut raw_faces: Vec<Vec<i64>> = Vec::new();
    if let Some(rows) = p.get("faces").and_then(Value::as_array) {
        for (i, row) in rows.iter().enumerate() {
            let ids = row.as_array().ok_or_else(|| {
                validation(format!(
                    "params.faces[{i}] must be a list of vertex indices"
                ))
            })?;
            let face: Vec<i64> = ids
                .iter()
                .map(|v| {
                    v.as_i64()
                        .ok_or_else(|| validation("faces must contain integers"))
                })
                .collect::<Result<_, _>>()?;
            raw_faces.push(face);
        }
    }
    validate_topology(&verts, &edges, &raw_faces)?;
    Ok(MeshData {
        verts,
        faces: raw_faces
            .into_iter()
            .map(|f| f.into_iter().map(|i| i as u32).collect())
            .collect(),
        edges: edges
            .into_iter()
            .map(|e| [e[0] as u32, e[1] as u32])
            .collect(),
    })
}

fn primitive_mesh(engine: &BlenderEngine, kind: &str, p: &Value) -> Result<MeshData, CommandError> {
    Ok(match kind {
        "cube" => cube_mesh(pnum(p, "size", 2.0)),
        "plane" => plane_mesh(pnum(p, "size", 2.0)),
        "grid" => {
            let segments = pint(p, "segments", 10).clamp(1, 512) as usize;
            let rings = pint(p, "rings", segments as i64).clamp(1, 512) as usize;
            grid_mesh(pnum(p, "size", 2.0), segments, rings)
        }
        "uv_sphere" => uv_sphere_mesh(
            pnum(p, "radius", 1.0),
            pint(p, "segments", 32).clamp(3, 512) as usize,
            pint(p, "rings", 16).clamp(3, 512) as usize,
        ),
        "ico_sphere" => ico_sphere_mesh(
            pnum(p, "radius", 1.0),
            pint(p, "subdivisions", 2).clamp(1, 6),
        ),
        "cylinder" => cylinder_mesh(
            pnum(p, "radius", 1.0),
            pnum(p, "depth", 2.0),
            pint(p, "segments", 32).clamp(3, 512) as usize,
        ),
        "cone" => cone_mesh(
            pnum(p, "radius", 1.0),
            pnum(p, "radius2", 0.0).max(0.0),
            pnum(p, "depth", 2.0),
            pint(p, "segments", 32).clamp(3, 512) as usize,
        ),
        "torus" => torus_mesh(
            pnum(p, "major_radius", 1.0),
            pnum(p, "minor_radius", 0.25),
            pint(p, "segments", 48).clamp(3, 512) as usize,
            pint(p, "rings", 12).clamp(3, 512) as usize,
        ),
        "monkey" => monkey_mesh(engine, p)?,
        "mesh" => explicit_mesh(p)?,
        other => {
            return Err(validation(format!(
                "Unknown object type '{other}'; use one of {ALL_TYPES:?}"
            )));
        }
    })
}

fn default_name(kind: &str) -> &'static str {
    match kind {
        "cube" => "Cube",
        "ico_sphere" => "Icosphere",
        "uv_sphere" => "Sphere",
        "cylinder" => "Cylinder",
        "cone" => "Cone",
        "torus" => "Torus",
        "plane" => "Plane",
        "grid" => "Grid",
        "monkey" => "Monkey",
        "empty" => "Empty",
        "camera" => "Camera",
        "light" => "Light",
        "curve" => "Curve",
        "text" => "Text",
        _ => "Mesh",
    }
}

/// Move an object into a collection, creating the collection when missing.
///
/// SHIM_TODO(ba_object_move_to_collection: int32_t ba_object_move_to_collection(const char *obj_name,
///           const char *coll_name, char **out_coll_name))
// TEMP_PY_ADAPTER
fn move_to_collection(
    engine: &BlenderEngine,
    object: &str,
    collection: &str,
) -> Result<(), CommandError> {
    let code = [
        "import bpy, json\n",
        "obj = bpy.data.objects[",
        &py_lit(object),
        "]\n",
        "name = ",
        &py_lit(collection),
        "\n",
        "scene = bpy.context.scene\n",
        "coll = bpy.data.collections.get(name)\n",
        "if coll is None:\n",
        "    coll = bpy.data.collections.new(name)\n",
        "    scene.collection.children.link(coll)\n",
        "for current in list(obj.users_collection):\n",
        "    current.objects.unlink(obj)\n",
        "coll.objects.link(obj)\n",
        "result = {'collection': coll.name}\n",
    ]
    .concat();
    run_py(engine, &code).map(|_| ())
}

// ---------------------------------------------------------------------------
// Custom properties
// ---------------------------------------------------------------------------

struct CustomProp {
    key: String,
    value: Value,
    meta: Value,
    numeric_fast: bool,
}

fn plan_custom_props(props: &Value) -> Result<Vec<CustomProp>, CommandError> {
    let obj = props.as_object().ok_or_else(|| {
        validation("'custom_props' must be an object of name -> value").with_hint(
            "Pass {\"jaw_open\": 0.0} or {\"jaw_open\": {\"value\": 0.0, \"min\": 0.0}}.",
        )
    })?;
    let mut planned = Vec::new();
    for (key, raw) in obj {
        if key.is_empty() {
            return Err(validation("Invalid custom property name: ''"));
        }
        let (value, meta) = if let Some(map) = raw.as_object() {
            if map.contains_key("value") || map.contains_key("default") {
                let value = map
                    .get("value")
                    .or_else(|| map.get("default"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let meta: serde_json::Map<String, Value> = map
                    .iter()
                    .filter(|(k, _)| k.as_str() != "value")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                (value, Value::Object(meta))
            } else {
                (raw.clone(), json!({}))
            }
        } else {
            (raw.clone(), json!({}))
        };
        if let Some(meta_map) = meta.as_object()
            && !meta_map.is_empty()
        {
            let unknown: Vec<&str> = meta_map
                .keys()
                .map(String::as_str)
                .filter(|k| !CUSTOM_PROP_META.contains(k))
                .collect();
            if !unknown.is_empty() {
                return Err(validation(format!(
                    "Unknown custom property metadata keys: {unknown:?}"
                ))
                .with_details(json!({"key": key, "allowed": CUSTOM_PROP_META})));
            }
        }
        let numeric_fast = value.is_number()
            && value.as_i64().is_none()
            && value.as_u64().is_none()
            && meta.as_object().is_some_and(|m| m.is_empty());
        planned.push(CustomProp {
            key: key.clone(),
            value,
            meta,
            numeric_fast,
        });
    }
    Ok(planned)
}

fn apply_custom_props(
    engine: &BlenderEngine,
    object: &str,
    planned: &[CustomProp],
) -> Result<(), CommandError> {
    if planned.is_empty() {
        return Ok(());
    }
    if planned.iter().all(|p| p.numeric_fast) {
        for prop in planned {
            let value = prop.value.as_f64().unwrap_or(0.0);
            engine
                .custom_prop_set_f64(object, &prop.key, value)
                .map_err(shim_err)?;
        }
        return Ok(());
    }
    let items: Vec<Value> = planned
        .iter()
        .map(|p| json!({"key": p.key, "value": p.value, "meta": p.meta}))
        .collect();
    // SHIM_TODO(ba_object_custom_props_apply_json: int32_t ba_object_custom_props_apply_json(
    //           const char *obj_name, const char *items_json, char **out_json))
    // TEMP_PY_ADAPTER
    let code = [
        "import bpy, json\n",
        "ob = bpy.data.objects[", &py_lit(object), "]\n",
        "items = json.loads(", &py_lit(&Value::Array(items).to_string()), ")\n",
        "def _apply():\n",
        "    for item in items:\n",
        "        key = item['key']\n",
        "        value = item['value']\n",
        "        meta = item['meta']\n",
        "        if value is None:\n",
        "            if key in ob: del ob[key]\n",
        "            continue\n",
        "        ob[key] = value\n",
        "        if meta:\n",
        "            try:\n",
        "                ob.id_properties_ui(key).update(**meta)\n",
        "            except (TypeError, ValueError) as exc:\n",
        "                return {'ba_error': {'code': 'VALIDATION_ERROR',\n",
        "                    'message': \"Invalid metadata for custom property '\" + key + \"': \" + str(exc),\n",
        "                    'details': {'key': key, 'metadata': meta}}}\n",
        "    return {'ok': True}\n",
        "result = _apply()\n",
    ]
    .concat();
    run_py(engine, &code).map(|_| ())
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub fn handle_create(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let kind = require_str(params, "type")?;
    if !ALL_TYPES.contains(&kind) {
        return Err(validation(format!(
            "Unknown object type '{kind}'; use one of {ALL_TYPES:?}"
        )));
    }
    let primitive = params.get("params").cloned().unwrap_or_else(|| json!({}));
    let requested = params.get("name").and_then(Value::as_str);
    if let Some(name) = requested
        && super::scene::object_type(ctx.engine, name).is_some()
    {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Object '{name}' already exists; choose another name or delete it first"),
        )
        .with_hint("Pass a unique 'name' or omit it to let Blender auto-suffix the default name.")
        .with_details(json!({"object": name})));
    }
    let name = requested
        .map(str::to_string)
        .unwrap_or_else(|| default_name(kind).to_string());
    if let Some(parent) = params.get("parent").and_then(Value::as_str) {
        require_object(ctx.engine, parent)?;
    }
    let rotation = rotation_from_params(params)?;
    let location = opt_vec3(params, "location")?.unwrap_or([0.0, 0.0, 0.0]);
    let scale = opt_vec3(params, "scale")?.unwrap_or([1.0, 1.0, 1.0]);
    let smooth = params
        .get("smooth")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let engine = ctx.engine;

    let actual = if MESH_PRIMITIVES.contains(&kind) {
        let data = primitive_mesh(engine, kind, &primitive)?;
        if !data.edges.is_empty() {
            let built = build_mesh_object(engine, None, &name, &data, smooth, &json!([]), "UVMap")?;
            built
                .get("object")
                .and_then(Value::as_str)
                .unwrap_or(&name)
                .to_string()
        } else {
            let created = engine.object_create("MESH", &name).map_err(shim_err)?;
            let (verts, face_verts, face_sizes) = mesh_flat(&data);
            engine
                .mesh_upload(&created, &verts, &face_verts, &face_sizes, smooth)
                .map_err(shim_err)?;
            // ba_mesh_upload currently leaves faces smooth when smooth=0, so force flat shading.
            if !smooth {
                set_smooth(engine, &created, false)?;
            }
            created
        }
    } else {
        match kind {
            "empty" => {
                let created = engine.object_create("EMPTY", &name).map_err(shim_err)?;
                rna_set_str(
                    engine,
                    &format!("{}.empty_display_type", rna_key(&created)),
                    primitive
                        .get("empty_display_type")
                        .and_then(Value::as_str)
                        .unwrap_or("PLAIN_AXES"),
                )?;
                rna_set_f64(
                    engine,
                    &format!("{}.empty_display_size", rna_key(&created)),
                    pnum(&primitive, "empty_display_size", 1.0),
                )?;
                created
            }
            "camera" => {
                let created = engine.object_create("CAMERA", &name).map_err(shim_err)?;
                configure_camera(engine, &created, &primitive)?;
                created
            }
            "light" => {
                let created = engine.object_create("LIGHT", &name).map_err(shim_err)?;
                configure_light(engine, &created, &primitive)?;
                created
            }
            "text" => {
                let created = engine.object_create("FONT", &name).map_err(shim_err)?;
                configure_text(engine, &created, &primitive)?;
                created
            }
            "curve" => {
                let created = engine.object_create("CURVE", &name).map_err(shim_err)?;
                build_curve(engine, &created, &primitive)?;
                created
            }
            _ => unreachable!("kind validated above"),
        }
    };

    // Requested transform is the object's world transform (parent inverse compensates).
    engine
        .object_transform(
            &actual,
            Some(f32v(location)),
            rotation.map(f32v),
            Some(f32v(scale)),
            false,
        )
        .map_err(shim_err)?;
    engine.depsgraph_update().map_err(shim_err)?;

    if let Some(parent) = params.get("parent").and_then(Value::as_str) {
        engine
            .object_set_parent(&actual, Some(parent))
            .map_err(shim_err)?;
        let parent_world = object_world_matrix(engine, parent)?;
        let inverse = invert4(parent_world).ok_or_else(|| {
            CommandError::new(
                ErrorCode::InvalidState,
                format!("Parent '{parent}' has a non-invertible world matrix"),
            )
            .with_hint("Clear the parent's zero scale, then retry.")
        })?;
        super::scene::set_parent_inverse(engine, &actual, inverse)?;
    }
    if let Some(collection) = params.get("collection").and_then(Value::as_str) {
        move_to_collection(engine, &actual, collection)?;
    }
    engine.depsgraph_update().map_err(shim_err)?;
    let row = object_summary(engine, &actual)?;
    Ok(shape_object_summary(row, Some(kind)))
}

pub fn handle_transform(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let name = require_str(params, "name")?;
    require_object(ctx.engine, name)?;
    let delta = params
        .get("delta")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let location = opt_vec3(params, "location")?;
    let scale = opt_vec3(params, "scale")?;
    let rotation = rotation_from_params(params)?;
    let engine = ctx.engine;

    if let Some(loc) = location {
        engine
            .object_transform(name, Some(f32v(loc)), None, None, delta)
            .map_err(shim_err)?;
    }
    if let Some(s) = scale {
        engine
            .object_transform(name, None, None, Some(f32v(s)), delta)
            .map_err(shim_err)?;
    }
    if let Some(r) = rotation {
        let mode = rotation_mode(engine, name)?;
        match mode.as_str() {
            "QUATERNION" => {
                let q = if delta {
                    let current = current_rotation_quat(engine, name, &mode)?;
                    let e = mat3_to_euler(mat3_from_quat(current), "XYZ");
                    euler_to_quat(v_add(e, r), "XYZ")
                } else {
                    euler_to_quat(r, "XYZ")
                };
                set_rotation_quat(engine, name, &mode, q)?;
            }
            "AXIS_ANGLE" => {
                let q = if delta {
                    let current = current_rotation_quat(engine, name, &mode)?;
                    let e = mat3_to_euler(mat3_from_quat(current), "XYZ");
                    euler_to_quat(v_add(e, r), "XYZ")
                } else {
                    euler_to_quat(r, "XYZ")
                };
                set_rotation_quat(engine, name, &mode, q)?;
            }
            _ => {
                engine
                    .object_transform(name, None, Some(f32v(r)), None, delta)
                    .map_err(shim_err)?;
            }
        }
    }

    if let Some(target) = opt_vec3(params, "look_at")? {
        engine.depsgraph_update().map_err(shim_err)?;
        let world = object_world_matrix(engine, name)?;
        let origin = [world[0][3], world[1][3], world[2][3]];
        let direction = v_sub(target, origin);
        if v_len(direction) < 1e-9 {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "look_at target coincides with the object's origin",
            )
            .with_hint("Move the object or choose a different look_at point.")
            .with_details(json!({"object": name, "look_at": target})));
        }
        let track = params
            .get("track_axis")
            .and_then(Value::as_str)
            .unwrap_or("-Z");
        let up = params.get("up_axis").and_then(Value::as_str).unwrap_or("Y");
        let world_q = look_quat(direction, track, up).ok_or_else(|| {
            validation("track_axis and up_axis must be different axes")
                .with_details(json!({"track_axis": track, "up_axis": up}))
        })?;
        let mode = rotation_mode(engine, name)?;
        let parent = rna_opt(engine, &format!("{}.parent", rna_key(name)))
            .and_then(|v| v.as_str().map(str::to_string));
        let local_q = match parent {
            Some(parent) => {
                let base = mat4_mul(
                    object_world_matrix(engine, &parent)?,
                    object_parent_inverse(engine, name)?,
                );
                let (_, base_q, _) = decompose(base);
                quat_mul(quat_conj(base_q), world_q)
            }
            None => world_q,
        };
        set_rotation_quat(engine, name, &mode, local_q)?;
    }

    let mut applied = false;
    if params
        .get("apply_transform")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let kind = super::scene::object_type(engine, name).unwrap_or_default();
        if kind != "MESH" {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("apply_transform requires a MESH object, '{name}' is {kind}"),
            )
            .with_hint("Only mesh geometry can be baked; convert or pick a mesh object.")
            .with_details(json!({"object": name, "type": kind})));
        }
        apply_transform_content(engine, name)?;
        applied = true;
    }
    engine.depsgraph_update().map_err(shim_err)?;

    let kind = super::scene::object_type(engine, name).unwrap_or_default();
    let location = super::scene::object_vec3(engine, name, "location")?;
    let rotation_euler = super::scene::object_vec3(engine, name, "rotation_euler")?;
    let rotation_mode = rotation_mode(engine, name)?;
    let scale = super::scene::object_vec3(engine, name, "scale")?;
    let world = object_world_matrix(engine, name)?;
    Ok(json!({
        "name": name,
        "type": kind,
        "location": round_vec3(location),
        "rotation_euler": round_vec3(rotation_euler),
        "rotation_degrees": round_vec3(rotation_euler.iter().map(|v| v.to_degrees())),
        "rotation_mode": rotation_mode,
        "scale": round_vec3(scale),
        "matrix_world": matrix_rows(world),
        "applied": applied,
    }))
}

fn matrix_rows(m: [[f64; 4]; 4]) -> Value {
    Value::Array((0..4).map(|r| round_vec3(m[r])).collect())
}

/// Bake the local basis matrix into mesh vertices and reset the transform.
///
/// SHIM_TODO(ba_object_apply_transform: int32_t ba_object_apply_transform(const char *obj_name))
/// bakes the local basis into mesh vertices and resets loc/rot/scale/deltas.
// TEMP_PY_ADAPTER
fn apply_transform_content(engine: &BlenderEngine, name: &str) -> Result<(), CommandError> {
    let code = [
        "import bpy, json\n",
        "from mathutils import Matrix\n",
        "ob = bpy.data.objects[",
        &py_lit(name),
        "]\n",
        "if ob.data.users > 1:\n",
        "    ob.data = ob.data.copy()\n",
        "ob.data.transform(ob.matrix_basis.copy())\n",
        "ob.data.update()\n",
        "ob.matrix_basis = Matrix.Identity(4)\n",
        "ob.delta_location = (0.0, 0.0, 0.0)\n",
        "ob.delta_rotation_euler = (0.0, 0.0, 0.0)\n",
        "ob.delta_rotation_quaternion = (1.0, 0.0, 0.0, 0.0)\n",
        "ob.delta_scale = (1.0, 1.0, 1.0)\n",
        "result = {'applied': True}\n",
    ]
    .concat();
    run_py(engine, &code).map(|_| ())
}

pub fn handle_set(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let name = require_str(params, "name")?;
    require_object(ctx.engine, name)?;
    let engine = ctx.engine;
    engine.depsgraph_update().map_err(shim_err)?;
    let mut current = name.to_string();

    if let Some(new_name) = params.get("new_name").and_then(Value::as_str)
        && new_name != current
    {
        if super::scene::object_type(engine, new_name).is_some() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("Object '{new_name}' already exists"),
            )
            .with_hint("Choose a name that is not in use.")
            .with_details(json!({"object": new_name})));
        }
        engine
            .rna_set_str(&format!("{}.name", rna_key(&current)), new_name)
            .map_err(shim_err)?;
        current = new_name.to_string();
    }

    if let Some(parent_value) = params.get("parent") {
        let keep = params
            .get("keep_transform")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let world = if keep {
            Some(object_world_matrix(engine, &current)?)
        } else {
            None
        };
        match parent_value.as_str() {
            Some(parent) => {
                require_object(engine, parent)?;
                if parent == current {
                    return Err(CommandError::new(
                        ErrorCode::InvalidState,
                        "An object cannot be parented to itself",
                    )
                    .with_hint("Choose a different parent object.")
                    .with_details(json!({"object": current})));
                }
                let mut node = Some(parent.to_string());
                let mut depth = 0;
                while let Some(pid) = node {
                    if pid == current {
                        return Err(CommandError::new(
                            ErrorCode::InvalidState,
                            format!("Parenting '{current}' to '{parent}' would create a cycle"),
                        )
                        .with_hint("Unparent one of the objects in the chain first.")
                        .with_details(json!({"object": current, "parent": parent})));
                    }
                    depth += 1;
                    if depth > 1024 {
                        break;
                    }
                    node = rna_opt(engine, &format!("{}.parent", rna_key(&pid)))
                        .and_then(|v| v.as_str().map(str::to_string));
                }
                engine
                    .object_set_parent(&current, Some(parent))
                    .map_err(shim_err)?;
                let inverse = if keep {
                    let parent_world = object_world_matrix(engine, parent)?;
                    invert4(parent_world).ok_or_else(|| {
                        CommandError::new(
                            ErrorCode::InvalidState,
                            format!("Parent '{parent}' has a non-invertible world matrix"),
                        )
                        .with_hint("Clear the parent's zero scale, then retry.")
                    })?
                } else {
                    identity4()
                };
                super::scene::set_parent_inverse(engine, &current, inverse)?;
            }
            None if parent_value.is_null() => {
                engine.object_set_parent(&current, None).map_err(shim_err)?;
                super::scene::set_parent_inverse(engine, &current, identity4())?;
            }
            None => {
                return Err(validation("'parent' must be an object name or null"));
            }
        }
        if let Some(world) = world {
            let mode = rotation_mode(engine, &current)?;
            apply_decomposed(engine, &current, &mode, world)?;
        }
    }

    if let Some(collection) = params.get("collection").and_then(Value::as_str) {
        move_to_collection(engine, &current, collection)?;
    }
    if let Some(value) = params.get("hide_viewport").and_then(Value::as_bool) {
        rna_set_bool(
            engine,
            &format!("{}.hide_viewport", rna_key(&current)),
            value,
        )?;
    }
    if let Some(value) = params.get("hide_render").and_then(Value::as_bool) {
        rna_set_bool(engine, &format!("{}.hide_render", rna_key(&current)), value)?;
    }
    if let Some(smooth) = params.get("smooth").and_then(Value::as_bool) {
        let kind = super::scene::object_type(engine, &current).unwrap_or_default();
        if kind != "MESH" {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("smooth requires a MESH object, '{current}' is {kind}"),
            )
            .with_hint("Smooth shading only applies to mesh geometry.")
            .with_details(json!({"object": current, "type": kind})));
        }
        set_smooth(engine, &current, smooth)?;
    }
    if let Some(props) = params.get("custom_props") {
        let planned = plan_custom_props(props)?;
        apply_custom_props(engine, &current, &planned)?;
    }

    engine.depsgraph_update().map_err(shim_err)?;
    let row = object_summary(engine, &current)?;
    Ok(shape_object_summary(row, None))
}

pub fn handle_delete(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let engine = ctx.engine;
    let mut names: Vec<String> = Vec::new();
    if let Some(name) = params.get("name").and_then(Value::as_str) {
        names.push(name.to_string());
    }
    if let Some(list) = params.get("names").and_then(Value::as_array) {
        for name in list {
            if let Some(name) = name.as_str() {
                names.push(name.to_string());
            }
        }
    }
    if names.is_empty() {
        return Err(validation("object.delete requires 'name' or 'names'")
            .with_hint("Pass a single 'name' or a non-empty 'names' list.")
            .with_details(json!({"params": params})));
    }
    let mut unique: Vec<String> = Vec::new();
    for name in names {
        if !unique.contains(&name) {
            unique.push(name);
        }
    }
    let mut missing: Vec<String> = Vec::new();
    for name in &unique {
        if super::scene::object_type(engine, name).is_none() {
            missing.push(name.clone());
        }
    }
    if !missing.is_empty() {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Object(s) not found: {}", missing.join(", ")),
        )
        .with_hint("Run `scene.inspect` to list object names.")
        .with_details(json!({
            "missing": missing,
            "available": super::scene::available_objects(engine),
        })));
    }
    let purge = params
        .get("purge_orphans")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    for name in &unique {
        engine.object_delete(name, purge).map_err(shim_err)?;
    }
    let purged = if purge { purge_orphans(engine)? } else { 0 };
    engine.depsgraph_update().map_err(shim_err)?;
    Ok(json!({
        "deleted": unique,
        "count": unique.len(),
        "purged": purged,
    }))
}

/// Purge datablocks that are no longer referenced.
///
/// SHIM_TODO(ba_orphans_purge: int32_t ba_orphans_purge(int32_t recursive, int32_t *out_count))
// TEMP_PY_ADAPTER
fn purge_orphans(engine: &BlenderEngine) -> Result<i64, CommandError> {
    let code = [
        "import bpy\n",
        "count = bpy.data.orphans_purge(do_local_ids=True, do_linked_ids=True, do_recursive=True)\n",
        "result = {'purged': int(count or 0)}\n",
    ]
    .concat();
    Ok(run_py(engine, &code)?
        .get("purged")
        .and_then(Value::as_i64)
        .unwrap_or(0))
}

pub fn handle_duplicate(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let name = require_str(params, "name")?;
    require_object(ctx.engine, name)?;
    let new_name = params.get("new_name").and_then(Value::as_str);
    if let Some(candidate) = new_name
        && super::scene::object_type(ctx.engine, candidate).is_some()
    {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Object '{candidate}' already exists"),
        )
        .with_hint("Choose an unused 'new_name' or omit it to let Blender auto-suffix.")
        .with_details(json!({"object": candidate})));
    }
    let linked = params
        .get("linked")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let location = opt_vec3(params, "location")?;
    let offset = opt_vec3(params, "offset")?;
    let engine = ctx.engine;
    let mut out = duplicate_object(engine, name, new_name, linked, location, offset)?;
    if let Some(obj) = out.as_object_mut()
        && let Some(loc) = obj.get("location").and_then(as_vec3)
    {
        obj.insert("location".into(), round_vec3(loc));
    }
    engine.depsgraph_update().map_err(shim_err)?;
    Ok(out)
}

/// Duplicate an object (deep or linked) into the source collections.
///
/// SHIM_TODO(ba_object_duplicate: int32_t ba_object_duplicate(const char *name, const char *new_name,
///           int32_t linked, const float *loc3, const float *offset3, char **out_json))
// TEMP_PY_ADAPTER
fn duplicate_object(
    engine: &BlenderEngine,
    name: &str,
    new_name: Option<&str>,
    linked: bool,
    location: Option<[f64; 3]>,
    offset: Option<[f64; 3]>,
) -> Result<Value, CommandError> {
    let loc_json = location.map(|v| json!(v)).unwrap_or(Value::Null);
    let off_json = offset.map(|v| json!(v)).unwrap_or(Value::Null);
    // Execution step only: Object.copy(), data copy and collection linking.
    let code = [
        "import bpy, json\n",
        "name = ", &py_lit(name), "\n",
        "new_name = ", &py_lit(new_name.unwrap_or("")), "\n",
        "linked = ", if linked { "True" } else { "False" }, "\n",
        "loc = json.loads(", &py_lit(&loc_json.to_string()), ")\n",
        "off = json.loads(", &py_lit(&off_json.to_string()), ")\n",
        "source = bpy.data.objects.get(name)\n",
        "if source is None:\n",
        "    result = {'ba_error': {'code': 'NOT_FOUND', 'message': \"Object '\" + name + \"' not found\"}}\n",
        "elif new_name and bpy.data.objects.get(new_name) is not None:\n",
        "    result = {'ba_error': {'code': 'INVALID_STATE', 'message': \"Object '\" + new_name + \"' already exists\"}}\n",
        "else:\n",
        "    dup = source.copy()\n",
        "    if not linked and dup.data is not None:\n",
        "        dup.data = dup.data.copy()\n",
        "    if new_name:\n",
        "        dup.name = new_name\n",
        "    if loc is not None:\n",
        "        dup.location = loc\n",
        "    if off is not None:\n",
        "        dup.location = [float(dup.location[i]) + float(off[i]) for i in range(3)]\n",
        "    collections = list(source.users_collection) or [bpy.context.scene.collection]\n",
        "    for coll in collections:\n",
        "        coll.objects.link(dup)\n",
        "    row = {'name': dup.name, 'source': name, 'type': dup.type, 'linked': linked,\n",
        "           'data': dup.data.name if dup.data is not None else None,\n",
        "           'location': [float(x) for x in dup.location]}\n",
        "    if dup.type == 'MESH' and dup.data is not None:\n",
        "        row['vertices'] = len(dup.data.vertices)\n",
        "        row['polygons'] = len(dup.data.polygons)\n",
        "    result = row\n",
    ]
    .concat();
    run_py(engine, &code)
}

pub fn handle_join(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let target = require_str(params, "target")?;
    let target_type = require_object(ctx.engine, target)?;
    if target_type != "MESH" {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("object.join target must be a MESH object, '{target}' is {target_type}"),
        )
        .with_hint("Pick a mesh object as the join target.")
        .with_details(json!({"target": target, "type": target_type})));
    }
    let sources_json = params
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            validation("object.join requires a non-empty 'sources' array of mesh object names")
        })?;
    let mut sources: Vec<String> = Vec::new();
    for item in sources_json {
        let name = item
            .as_str()
            .ok_or_else(|| validation("'sources' must contain only object names"))?;
        if name == target {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "object.join sources must not include the target",
            )
            .with_hint("Remove the target from 'sources'.")
            .with_details(json!({"target": target, "sources": sources_json})));
        }
        let kind = require_object(ctx.engine, name)?;
        if kind != "MESH" {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("object.join sources must be MESH objects, '{name}' is {kind}"),
            )
            .with_hint("Only mesh objects can be merged.")
            .with_details(json!({"source": name, "type": kind})));
        }
        if !sources.contains(&name.to_string()) {
            sources.push(name.to_string());
        }
    }
    if sources.is_empty() {
        return Err(validation(
            "object.join requires at least one source object",
        ));
    }
    let remove_sources = params
        .get("remove_sources")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let engine = ctx.engine;
    let out = join_objects(engine, target, &sources, remove_sources)?;
    engine.depsgraph_update().map_err(shim_err)?;
    Ok(out)
}

/// Merge mesh objects into the target in the target's local space.
///
/// SHIM_TODO(ba_object_join: int32_t ba_object_join(const char *target,
///           const char *sources_json, int32_t remove_sources, char **out_json))
// TEMP_PY_ADAPTER
fn join_objects(
    engine: &BlenderEngine,
    target: &str,
    sources: &[String],
    remove_sources: bool,
) -> Result<Value, CommandError> {
    // Execution step only: bmesh merge, material slot remap and optional source removal.
    let code = [
        "import bpy, bmesh, json\n",
        "target_name = ", &py_lit(target), "\n",
        "source_names = json.loads(", &py_lit(&json!(sources).to_string()), ")\n",
        "remove_sources = ", if remove_sources { "True" } else { "False" }, "\n",
        "def _err(code, message):\n",
        "    return {'ba_error': {'code': code, 'message': message}}\n",
        "def _world(ob):\n",
        "    if not ob.hide_viewport:\n",
        "        return ob.matrix_world.copy()\n",
        "    world = ob.matrix_basis.copy()\n",
        "    node = ob\n",
        "    while node.parent is not None:\n",
        "        world = node.parent.matrix_basis @ node.matrix_parent_inverse @ world\n",
        "        node = node.parent\n",
        "    return world\n",
        "target = bpy.data.objects.get(target_name)\n",
        "if target is None:\n",
        "    result = _err('NOT_FOUND', \"Object '\" + target_name + \"' not found\")\n",
        "elif target.type != 'MESH':\n",
        "    result = _err('INVALID_STATE', \"object.join target must be a MESH object, '\" + target.name + \"' is \" + target.type)\n",
        "elif getattr(target.data, 'shape_keys', None):\n",
        "    result = _err('INVALID_STATE', \"Cannot join into '\" + target.name + \"': shape keys are not supported\")\n",
        "else:\n",
        "    resolved = []\n",
        "    failure = None\n",
        "    for name in source_names:\n",
        "        src = bpy.data.objects.get(name)\n",
        "        if src is None:\n",
        "            failure = _err('NOT_FOUND', \"Object '\" + name + \"' not found\"); break\n",
        "        if src is target:\n",
        "            failure = _err('INVALID_STATE', 'object.join sources must not include the target'); break\n",
        "        if src.type != 'MESH':\n",
        "            failure = _err('INVALID_STATE', \"object.join sources must be MESH objects, '\" + src.name + \"' is \" + src.type); break\n",
        "        if getattr(src.data, 'shape_keys', None):\n",
        "            failure = _err('INVALID_STATE', \"Cannot join '\" + src.name + \"': shape keys are not supported\"); break\n",
        "        resolved.append(src)\n",
        "    if failure is not None:\n",
        "        result = failure\n",
        "    else:\n",
        "        if target.data.users > 1:\n",
        "            target.data = target.data.copy()\n",
        "        material_slots = {}\n",
        "        for idx, material in enumerate(target.data.materials):\n",
        "            if material is not None:\n",
        "                material_slots.setdefault(material.as_pointer(), idx)\n",
        "        combined = bmesh.new()\n",
        "        try:\n",
        "            combined.from_mesh(target.data)\n",
        "            for src in resolved:\n",
        "                slot_map = {}\n",
        "                for idx, material in enumerate(src.data.materials):\n",
        "                    if material is None:\n",
        "                        slot_map[idx] = 0\n",
        "                        continue\n",
        "                    key = material.as_pointer()\n",
        "                    if key not in material_slots:\n",
        "                        target.data.materials.append(material)\n",
        "                        material_slots[key] = len(target.data.materials) - 1\n",
        "                    slot_map[idx] = material_slots[key]\n",
        "                relative = _world(target).inverted() @ _world(src)\n",
        "                src_bm = bmesh.new()\n",
        "                tmp_mesh = bpy.data.meshes.new('_ba_join_tmp')\n",
        "                try:\n",
        "                    src_bm.from_mesh(src.data)\n",
        "                    src_bm.transform(relative)\n",
        "                    for face in src_bm.faces:\n",
        "                        face.material_index = slot_map.get(face.material_index, 0)\n",
        "                    src_bm.to_mesh(tmp_mesh)\n",
        "                finally:\n",
        "                    src_bm.free()\n",
        "                try:\n",
        "                    combined.from_mesh(tmp_mesh)\n",
        "                finally:\n",
        "                    bpy.data.meshes.remove(tmp_mesh)\n",
        "            combined.to_mesh(target.data)\n",
        "        finally:\n",
        "            combined.free()\n",
        "        target.data.update()\n",
        "        if remove_sources:\n",
        "            for src in resolved:\n",
        "                bpy.data.objects.remove(src, do_unlink=True)\n",
        "        result = {'target': target.name, 'joined': source_names,\n",
        "                  'removed_sources': remove_sources,\n",
        "                  'vertices': len(target.data.vertices), 'edges': len(target.data.edges),\n",
        "                  'polygons': len(target.data.polygons),\n",
        "                  'materials': [m.name for m in target.data.materials if m is not None]}\n",
    ]
    .concat();
    run_py(engine, &code)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("object.create", handle_create);
    reg.register("object.transform", handle_transform);
    reg.register("object.set", handle_set);
    reg.register("object.delete", handle_delete);
    reg.register("object.duplicate", handle_duplicate);
    reg.register("object.join", handle_join);
}
