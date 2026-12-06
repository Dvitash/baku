//! Procedural mesh commands: explicit mesh construction and ordered bmesh pipelines.
//!
//! `mesh.from_data` writes geometry through the direct C ABI (`ba_object_create` +
//! `ba_mesh_upload`) whenever no explicit edges, UVs, or shared mesh data are involved.
//! Anything `ba_mesh_upload` cannot express (loose edges, UV layers, replacing a shared
//! mesh datablock) falls back to a single isolated builder adapter.
//!
//! `mesh.bmesh_ops` validates the pipeline in Rust (command/op names, op count) and
//! executes the bmesh operations in one isolated adapter, because no bmesh C primitive
//! exists yet.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::HashSet;

use super::scene::{as_vec3, object_type, require_object, rna_key, rna_opt, round_vec3, shim_err};

const MAX_BMESH_OPS: usize = 128;

const BMESH_OPS: &[&str] = &[
    "subdivide",
    "extrude",
    "bevel",
    "smooth",
    "triangulate",
    "recalc_normals",
    "scale_verts",
    "transform",
    "noise_displace",
    "gaussian_deform",
    "merge_by_distance",
    "inset",
    "set_smooth_shading",
];

// ---------------------------------------------------------------------------
// Geometry helpers (shared with object.create)
// ---------------------------------------------------------------------------

pub(crate) struct MeshData {
    pub verts: Vec<[f64; 3]>,
    pub faces: Vec<Vec<u32>>,
    pub edges: Vec<[u32; 2]>,
}

/// Flatten geometry into `ba_mesh_upload` argument buffers (triangle/ngon soup).
pub(crate) fn mesh_flat(data: &MeshData) -> (Vec<f32>, Vec<i32>, Vec<i32>) {
    let mut verts = Vec::with_capacity(data.verts.len() * 3);
    for v in &data.verts {
        verts.push(v[0] as f32);
        verts.push(v[1] as f32);
        verts.push(v[2] as f32);
    }
    let mut face_verts = Vec::new();
    let mut face_sizes = Vec::with_capacity(data.faces.len());
    for face in &data.faces {
        face_sizes.push(face.len() as i32);
        for idx in face {
            face_verts.push(*idx as i32);
        }
    }
    (verts, face_verts, face_sizes)
}

/// Local-space bounding box (min/max/center/dimensions) in the daemon's JSON shape.
pub(crate) fn bbox_from_verts(verts: &[[f64; 3]]) -> Value {
    if verts.is_empty() {
        return json!({
            "min": [0.0, 0.0, 0.0],
            "max": [0.0, 0.0, 0.0],
            "center": [0.0, 0.0, 0.0],
            "dimensions": [0.0, 0.0, 0.0],
        });
    }
    let mut mins = [f64::INFINITY; 3];
    let mut maxs = [f64::NEG_INFINITY; 3];
    for v in verts {
        for i in 0..3 {
            mins[i] = mins[i].min(v[i]);
            maxs[i] = maxs[i].max(v[i]);
        }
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
    })
}

fn validation(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message)
        .with_hint("Run `ba describe <command>` to inspect the expected mesh fields.")
}

/// Validate edge/face indices before any C ABI or Blender call touches the data.
pub(crate) fn validate_topology(
    verts: &[[f64; 3]],
    edges: &[[i64; 2]],
    faces: &[Vec<i64>],
) -> Result<(), CommandError> {
    let vcount = verts.len();
    for (i, edge) in edges.iter().enumerate() {
        for value in edge {
            if *value < 0 || *value as usize >= vcount {
                return Err(validation(format!(
                    "edges[{i}] references vertex outside 0..{}",
                    vcount - 1
                ))
                .with_details(json!({
                    "index": i, "edge": edge, "vertex_count": vcount
                })));
            }
        }
        if edge[0] == edge[1] {
            return Err(validation(format!(
                "edges[{i}] is a self-loop ({}, {})",
                edge[0], edge[1]
            ))
            .with_details(json!({"index": i, "edge": edge})));
        }
    }
    for (i, face) in faces.iter().enumerate() {
        if face.len() < 3 {
            return Err(
                validation(format!("faces[{i}] must contain at least 3 vertices"))
                    .with_details(json!({"index": i, "length": face.len()})),
            );
        }
        let unique: HashSet<i64> = face.iter().copied().collect();
        if unique.len() != face.len() {
            return Err(
                validation(format!("faces[{i}] contains duplicate vertex indices"))
                    .with_details(json!({"index": i, "face": face})),
            );
        }
        for idx in face {
            if *idx < 0 || *idx as usize >= vcount {
                return Err(validation(format!(
                    "faces[{i}] references vertex {idx} outside 0..{}",
                    vcount - 1
                ))
                .with_details(json!({
                    "index": i, "vertex": idx, "vertex_count": vcount
                })));
            }
        }
    }
    Ok(())
}

fn parse_vertices(value: &Value) -> Result<Vec<[f64; 3]>, CommandError> {
    let rows = value
        .as_array()
        .ok_or_else(|| validation("'vertices' must be an array of [x, y, z] triplets"))?;
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let arr = row
            .as_array()
            .ok_or_else(|| validation(format!("vertices[{i}] must be a list of 3 numbers")))?;
        if arr.len() != 3 {
            return Err(validation(format!(
                "vertices[{i}] must have exactly 3 components, got {}",
                arr.len()
            ))
            .with_details(json!({"index": i, "length": arr.len()})));
        }
        let v = as_vec3(row)
            .ok_or_else(|| validation(format!("vertices[{i}] must contain only numbers")))?;
        out.push(v);
    }
    if out.is_empty() {
        return Err(validation("'vertices' must contain at least one vertex"));
    }
    Ok(out)
}

fn parse_edges(value: Option<&Value>) -> Result<Vec<[i64; 2]>, CommandError> {
    let Some(rows) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let arr = row
            .as_array()
            .ok_or_else(|| validation(format!("edges[{i}] must be a list of 2 indices")))?;
        if arr.len() != 2 {
            return Err(validation(format!(
                "edges[{i}] must have exactly 2 indices, got {}",
                arr.len()
            ))
            .with_details(json!({"index": i, "length": arr.len()})));
        }
        let a = arr[0]
            .as_i64()
            .ok_or_else(|| validation(format!("edges[{i}] must contain integers")))?;
        let b = arr[1]
            .as_i64()
            .ok_or_else(|| validation(format!("edges[{i}] must contain integers")))?;
        out.push([a, b]);
    }
    Ok(out)
}

fn parse_faces(value: Option<&Value>) -> Result<Vec<Vec<i64>>, CommandError> {
    let Some(rows) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let arr = row
            .as_array()
            .ok_or_else(|| validation(format!("faces[{i}] must be a list of vertex indices")))?;
        let face: Vec<i64> = arr
            .iter()
            .map(|v| {
                v.as_i64()
                    .ok_or_else(|| validation(format!("faces[{i}] must contain only integers")))
            })
            .collect::<Result<_, _>>()?;
        out.push(face);
    }
    Ok(out)
}

fn parse_uvs(value: Option<&Value>) -> Result<Vec<[f64; 2]>, CommandError> {
    let Some(rows) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let arr = row
            .as_array()
            .ok_or_else(|| validation(format!("uvs[{i}] must be a [u, v] pair")))?;
        if arr.len() != 2 {
            return Err(validation(format!(
                "uvs[{i}] must have exactly 2 components, got {}",
                arr.len()
            ))
            .with_details(json!({"index": i, "length": arr.len()})));
        }
        let u = arr[0]
            .as_f64()
            .ok_or_else(|| validation(format!("uvs[{i}] must contain numbers")))?;
        let v = arr[1]
            .as_f64()
            .ok_or_else(|| validation(format!("uvs[{i}] must contain numbers")))?;
        out.push([u, v]);
    }
    Ok(out)
}

fn count_unique_edges(faces: &[Vec<u32>]) -> usize {
    let mut set: HashSet<(u32, u32)> = HashSet::new();
    for face in faces {
        for i in 0..face.len() {
            let a = face[i];
            let b = face[(i + 1) % face.len()];
            set.insert(if a < b { (a, b) } else { (b, a) });
        }
    }
    set.len()
}

fn face_rows(faces: &[Vec<i64>]) -> Vec<Vec<u32>> {
    faces
        .iter()
        .map(|f| f.iter().map(|i| *i as u32).collect())
        .collect()
}

// ---------------------------------------------------------------------------
// Mesh builder adapter (loose edges / UVs / shared data)
// ---------------------------------------------------------------------------

/// Create or replace mesh geometry through Blender's data API.
///
pub(crate) fn build_mesh_object(
    engine: &BlenderEngine,
    existing: Option<&str>,
    name: &str,
    data: &MeshData,
    smooth: bool,
    uvs: &Value,
    uv_name: &str,
) -> Result<Value, CommandError> {
    let target = existing.unwrap_or(name);
    let payload = json!({
        "vertices": data.verts.iter().map(|v| json!(v)).collect::<Vec<_>>(),
        "edges": data.edges.iter().map(|e| json!([e[0], e[1]])).collect::<Vec<_>>(),
        "faces": data.faces,
        "smooth": smooth,
        "uvs": uvs,
        "uv_name": uv_name,
    });
    let raw = engine
        .mesh_build_json(target, &payload.to_string())
        .map_err(shim_err)?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid ba_mesh_build_json: {e}"),
        )
    })
}

/// Set smooth/flat shading on every polygon.
///
pub(crate) fn set_smooth(
    engine: &BlenderEngine,
    object: &str,
    smooth: bool,
) -> Result<(), CommandError> {
    engine.mesh_set_smooth(object, smooth).map_err(shim_err)
}

pub fn handle_from_data(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let engine = ctx.engine;
    let verts = parse_vertices(
        params
            .get("vertices")
            .ok_or_else(|| validation("mesh.from_data requires 'vertices'"))?,
    )?;
    let edges = parse_edges(params.get("edges"))?;
    let faces = parse_faces(params.get("faces"))?;
    validate_topology(&verts, &edges, &faces)?;
    let uvs = parse_uvs(params.get("uvs"))?;
    let loop_count: usize = faces.iter().map(Vec::len).sum();
    if !uvs.is_empty() && uvs.len() != verts.len() && uvs.len() != loop_count {
        return Err(validation(format!(
            "uvs has {} entries but must match either the vertex count ({}) or the loop count ({})",
            uvs.len(),
            verts.len(),
            loop_count
        ))
        .with_details(json!({
            "uv_count": uvs.len(),
            "vertex_count": verts.len(),
            "loop_count": loop_count,
        })));
    }
    let smooth = params
        .get("smooth")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let uv_name = params
        .get("uv_name")
        .and_then(Value::as_str)
        .unwrap_or("UVMap");
    let location = params
        .get("location")
        .map(|v| as_vec3(v).ok_or_else(|| validation("'location' must be a list of 3 numbers")))
        .transpose()?;

    let existing: Option<String> = if let Some(name) = params.get("object").and_then(Value::as_str)
    {
        let kind = require_object(engine, name)?;
        if kind != "MESH" {
            return Err(non_mesh_error(name, &kind));
        }
        Some(name.to_string())
    } else {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("Mesh");
        match object_type(engine, name) {
            Some(kind) => {
                if kind != "MESH" {
                    return Err(non_mesh_error(name, &kind));
                }
                Some(name.to_string())
            }
            None => None,
        }
    };

    let data = MeshData {
        verts,
        faces: face_rows(&faces),
        edges: edges.iter().map(|e| [e[0] as u32, e[1] as u32]).collect(),
    };
    let shared = existing
        .as_deref()
        .and_then(|name| rna_opt(engine, &format!("{}.data.users", rna_key(name))))
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        > 1;
    let needs_adapter = !uvs.is_empty() || !data.edges.is_empty() || shared;
    let target_name = existing.clone().unwrap_or_else(|| {
        params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Mesh")
            .to_string()
    });

    let (object_name, verts_out, edges_out, faces_out, uv_out, created) = if needs_adapter {
        let built = build_mesh_object(
            engine,
            existing.as_deref(),
            &target_name,
            &data,
            smooth,
            &json!(uvs),
            uv_name,
        )?;
        (
            built
                .get("object")
                .and_then(Value::as_str)
                .unwrap_or(&target_name)
                .to_string(),
            built.get("verts").and_then(Value::as_u64).unwrap_or(0) as usize,
            built.get("edges").and_then(Value::as_u64).unwrap_or(0) as usize,
            built.get("faces").and_then(Value::as_u64).unwrap_or(0) as usize,
            built.get("uvs").and_then(Value::as_u64).unwrap_or(0) as usize,
            built
                .get("created")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    } else {
        let created = existing.is_none();
        let actual = match &existing {
            Some(name) => name.clone(),
            None => engine
                .object_create("MESH", &target_name)
                .map_err(shim_err)?,
        };
        let (flat_verts, face_verts, face_sizes) = mesh_flat(&data);
        engine
            .mesh_upload(&actual, &flat_verts, &face_verts, &face_sizes, smooth)
            .map_err(shim_err)?;
        // ba_mesh_upload leaves faces smooth when smooth=0; force flat shading here.
        if !smooth {
            set_smooth(engine, &actual, false)?;
        }
        (
            actual,
            data.verts.len(),
            count_unique_edges(&data.faces),
            data.faces.len(),
            0,
            created,
        )
    };

    // 'location' places a newly created object; replacing geometry keeps the transform.
    if let Some(location) = location.filter(|_| created) {
        engine
            .object_transform(
                &object_name,
                Some([location[0] as f32, location[1] as f32, location[2] as f32]),
                None,
                None,
                false,
            )
            .map_err(shim_err)?;
    }
    engine.depsgraph_update().map_err(shim_err)?;
    Ok(json!({
        "object": object_name,
        "verts": verts_out,
        "edges": edges_out,
        "faces": faces_out,
        "uvs": uv_out,
        "created": created,
        "bbox": bbox_from_verts(&data.verts),
    }))
}

fn non_mesh_error(name: &str, kind: &str) -> CommandError {
    CommandError::new(
        ErrorCode::InvalidState,
        format!("Object '{name}' is a {kind} object, not a mesh"),
    )
    .with_hint("Use a mesh object, or create geometry with mesh.from_data / object.create.")
    .with_details(json!({"object": name, "type": kind}))
}

// ---------------------------------------------------------------------------
// mesh.bmesh_ops
// ---------------------------------------------------------------------------

/// Validate the ordered op list in Rust before touching geometry.
fn validate_ops(params: &Value) -> Result<Vec<Value>, CommandError> {
    let ops = params
        .get("ops")
        .and_then(Value::as_array)
        .ok_or_else(|| validation("mesh.bmesh_ops requires an 'ops' array"))?;
    if ops.is_empty() {
        return Err(validation("'ops' must contain at least one operation"));
    }
    if ops.len() > MAX_BMESH_OPS {
        return Err(validation(format!(
            "Too many ops ({}); maximum is {MAX_BMESH_OPS}",
            ops.len()
        ))
        .with_details(json!({"count": ops.len(), "max": MAX_BMESH_OPS})));
    }
    for (index, op) in ops.iter().enumerate() {
        let map = op
            .as_object()
            .ok_or_else(|| validation(format!("ops[{index}] must be an object")))?;
        let name = map
            .get("op")
            .or_else(|| map.get("type"))
            .and_then(Value::as_str);
        match name {
            Some(name) if BMESH_OPS.contains(&name) => {}
            Some(name) => {
                let mut available = BMESH_OPS.to_vec();
                available.sort_unstable();
                return Err(validation(format!("Unknown bmesh op '{name}'"))
                    .with_hint("Use one of the documented bmesh operations.")
                    .with_details(json!({
                        "op": name,
                        "available": available,
                        "index": index,
                    })));
            }
            None => {
                return Err(validation(format!(
                    "ops[{index}] requires an 'op' or 'type' discriminator"
                ))
                .with_details(json!({"index": index})));
            }
        }
    }
    Ok(ops.clone())
}

/// Execute the bmesh pipeline and write geometry back atomically.
///
fn apply_bmesh_ops(
    engine: &BlenderEngine,
    object: &str,
    ops: &[Value],
) -> Result<Value, CommandError> {
    let raw = engine
        .bmesh_ops_json(object, &Value::Array(ops.to_vec()).to_string())
        .map_err(shim_err)?;
    let mut val: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid ba_bmesh_ops_json: {e}"),
        )
    })?;
    let names: Vec<Value> = ops
        .iter()
        .filter_map(|o| {
            o.get("op")
                .or_else(|| o.get("type"))
                .and_then(Value::as_str)
        })
        .map(|s| json!(s))
        .collect();
    if let Some(obj) = val.as_object_mut() {
        obj.insert("ops_applied".into(), Value::Array(names));
    }
    Ok(val)
}

pub fn handle_bmesh_ops(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let name = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| validation("mesh.bmesh_ops requires 'object'"))?;
    let kind = require_object(ctx.engine, name)?;
    if kind != "MESH" {
        return Err(non_mesh_error(name, &kind));
    }
    let ops = validate_ops(params)?;
    let mut out = apply_bmesh_ops(ctx.engine, name, &ops)?;
    if let Some(obj) = out.as_object_mut()
        && let Some(bbox) = obj.get("bbox").cloned()
    {
        let rounded = round_bbox(&bbox);
        obj.insert("bbox".into(), rounded);
    }
    ctx.engine.depsgraph_update().map_err(shim_err)?;
    Ok(out)
}

fn round_bbox(bbox: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in ["min", "max", "center", "dimensions"] {
        let rounded = bbox
            .get(key)
            .and_then(as_vec3)
            .map(round_vec3)
            .unwrap_or_else(|| json!([0.0, 0.0, 0.0]));
        out.insert(key.to_string(), rounded);
    }
    Value::Object(out)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("mesh.from_data", handle_from_data);
    reg.register("mesh.bmesh_ops", handle_bmesh_ops);
}
