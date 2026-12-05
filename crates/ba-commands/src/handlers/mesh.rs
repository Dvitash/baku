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

use super::scene::{
    as_vec3, object_type, py_lit, require_object, rna_key, rna_opt, round_vec3, run_py, shim_err,
};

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
/// SHIM_TODO(ba_mesh_build_from_data: int32_t ba_mesh_build_from_data(const char *obj_name,
///           const char *data_json, char **out_json)) - direct C++ mesh write supporting
/// loose edges, UV layers and un-sharing of used data.
// TEMP_PY_ADAPTER
pub(crate) fn build_mesh_object(
    engine: &BlenderEngine,
    existing: Option<&str>,
    name: &str,
    data: &MeshData,
    smooth: bool,
    uvs: &Value,
    uv_name: &str,
) -> Result<Value, CommandError> {
    let payload = json!({
        "existing": existing,
        "name": name,
        "vertices": data.verts.iter().map(|v| json!(v)).collect::<Vec<_>>(),
        "edges": data.edges.iter().map(|e| json!([e[0], e[1]])).collect::<Vec<_>>(),
        "faces": data.faces,
        "smooth": smooth,
        "uvs": uvs,
        "uv_name": uv_name,
    });
    // Execution step only: from_pydata + UV layer + data-block swap.
    let code = [
        "import bpy, json\n",
        "p = json.loads(", &py_lit(&payload.to_string()), ")\n",
        "verts = [tuple(float(x) for x in v) for v in p['vertices']]\n",
        "edges = [tuple(int(i) for i in e) for e in p.get('edges') or []]\n",
        "faces = [tuple(int(i) for i in f) for f in p.get('faces') or []]\n",
        "existing = p.get('existing')\n",
        "ob = bpy.data.objects.get(existing) if existing else None\n",
        "created = ob is None\n",
        "mats = []\n",
        "old = None\n",
        "old_name = None\n",
        "if created:\n",
        "    mesh = bpy.data.meshes.new(p['name'])\n",
        "else:\n",
        "    old = ob.data\n",
        "    old_name = old.name\n",
        "    mats = [m for m in old.materials]\n",
        "    mesh = bpy.data.meshes.new(old_name + '_data')\n",
        "try:\n",
        "    mesh.from_pydata(verts, edges, faces)\n",
        "except Exception as exc:\n",
        "    bpy.data.meshes.remove(mesh)\n",
        "    result = {'ba_error': {'code': 'VALIDATION_ERROR', 'message': 'Invalid mesh topology: ' + str(exc)}}\n",
        "    raise SystemExit\n",
        "mesh.update()\n",
        "for material in mats:\n",
        "    mesh.materials.append(material)\n",
        "smooth = bool(p.get('smooth', False))\n",
        "if smooth and len(mesh.polygons):\n",
        "    mesh.polygons.foreach_set('use_smooth', [True] * len(mesh.polygons))\n",
        "    mesh.update()\n",
        "uv_written = 0\n",
        "uvs = p.get('uvs') or []\n",
        "if uvs:\n",
        "    layer = mesh.uv_layers.new(name=p.get('uv_name') or 'UVMap')\n",
        "    values = [(float(u[0]), float(u[1])) for u in uvs]\n",
        "    if len(values) == len(mesh.vertices):\n",
        "        for li, loop in enumerate(mesh.loops):\n",
        "            layer.data[li].uv = values[loop.vertex_index]\n",
        "        uv_written = len(values)\n",
        "    else:\n",
        "        for li, uv in enumerate(values):\n",
        "            layer.data[li].uv = uv\n",
        "        uv_written = len(values)\n",
        "mesh.update()\n",
        "if created:\n",
        "    ob = bpy.data.objects.new(p['name'], mesh)\n",
        "    bpy.context.scene.collection.objects.link(ob)\n",
        "else:\n",
        "    ob.data = mesh\n",
        "    if old.users == 0:\n",
        "        bpy.data.meshes.remove(old)\n",
        "        try:\n",
        "            mesh.name = old_name\n",
        "        except Exception:\n",
        "            pass\n",
        "result = {'object': ob.name, 'verts': len(mesh.vertices), 'edges': len(mesh.edges),\n",
        "          'faces': len(mesh.polygons), 'uvs': uv_written, 'created': created}\n",
    ]
    .concat();
    run_py(engine, &code)
}

/// Set smooth/flat shading on every polygon.
///
/// SHIM_TODO(ba_mesh_set_smooth: int32_t ba_mesh_set_smooth(const char *obj_name, int32_t smooth))
// TEMP_PY_ADAPTER
pub(crate) fn set_smooth(
    engine: &BlenderEngine,
    object: &str,
    smooth: bool,
) -> Result<(), CommandError> {
    let flag = if smooth { "True" } else { "False" };
    let code = [
        "import bpy, json\n",
        "ob = bpy.data.objects[", &py_lit(object), "]\n",
        "if ob.type != 'MESH':\n",
        "    result = {'ba_error': {'code': 'INVALID_STATE',\n",
        "        'message': \"smooth requires a MESH object, '\" + ob.name + \"' is \" + ob.type}}\n",
        "else:\n",
        "    n = len(ob.data.polygons)\n",
        "    if n:\n",
        "        ob.data.polygons.foreach_set('use_smooth', [", flag, "] * n)\n",
        "    ob.data.update()\n",
        "    result = {'smooth': ", flag, "}\n",
    ]
    .concat();
    run_py(engine, &code).map(|_| ())
}

// ---------------------------------------------------------------------------
// mesh.from_data
// ---------------------------------------------------------------------------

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

    if let Some(location) = location {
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
/// SHIM_TODO(ba_bmesh_ops_json: int32_t ba_bmesh_ops_json(const char *obj_name,
///           const char *ops_json, char **out_json))
// TEMP_PY_ADAPTER
fn apply_bmesh_ops(
    engine: &BlenderEngine,
    object: &str,
    ops: &[Value],
) -> Result<Value, CommandError> {
    // Execution step only: the bmesh operation implementations and selection resolution.
    let code = [
        "import bpy, bmesh, json, math\n",
        "import mathutils.noise as mnoise\n",
        "from mathutils import Euler, Matrix, Vector\n",
        "obj_name = ", &py_lit(object), "\n",
        "ops = json.loads(", &py_lit(&Value::Array(ops.to_vec()).to_string()), ")\n",
        r##"
class _BaErr(Exception):
    def __init__(self, code, message):
        self.code = code
        self.message = message

_AXIS_MASK = {
    'x': (1.0, 0.0, 0.0),
    'y': (0.0, 1.0, 0.0),
    'z': (0.0, 0.0, 1.0),
    'xy': (1.0, 1.0, 0.0),
    'xz': (1.0, 0.0, 1.0),
    'yz': (0.0, 1.0, 1.0),
    'xyz': (1.0, 1.0, 1.0),
}

def _vec(value, default=(0.0, 0.0, 0.0)):
    if value is None:
        return Vector(default)
    return Vector((float(value[0]), float(value[1]), float(value[2])))

def _lookup(collection):
    collection.ensure_lookup_table()
    return list(collection)

def _gather(items, idxs, kind):
    out = []
    for idx in idxs:
        if idx < 0 or idx >= len(items):
            raise _BaErr('VALIDATION_ERROR',
                         "selection %s index %d out of range (0..%d)" % (kind, idx, len(items) - 1))
        out.append(items[idx])
    return out

def _bad_selection(kind):
    raise _BaErr('VALIDATION_ERROR',
                 "selection must contain '%s', 'indices', 'verts', 'edges' or 'faces'" % kind)

def _resolve_verts(bm, selection):
    verts = _lookup(bm.verts)
    if selection is None or selection == 'all':
        return verts
    if isinstance(selection, dict):
        if 'verts' in selection:
            return _gather(verts, [int(i) for i in selection['verts']], 'verts')
        if 'faces' in selection:
            faces = _gather(_lookup(bm.faces), [int(i) for i in selection['faces']], 'faces')
            seen = {}
            for f in faces:
                for v in f.verts:
                    seen[v] = None
            return list(seen)
        if 'edges' in selection:
            edges = _gather(_lookup(bm.edges), [int(i) for i in selection['edges']], 'edges')
            seen = {}
            for e in edges:
                for v in e.verts:
                    seen[v] = None
            return list(seen)
        if 'indices' in selection:
            return _gather(verts, [int(i) for i in selection['indices']], 'verts')
    raise _bad_selection('verts')

def _resolve_edges(bm, selection):
    edges = _lookup(bm.edges)
    if selection is None or selection == 'all':
        return edges
    if isinstance(selection, dict):
        if 'edges' in selection:
            return _gather(edges, [int(i) for i in selection['edges']], 'edges')
        if 'faces' in selection:
            faces = _gather(_lookup(bm.faces), [int(i) for i in selection['faces']], 'faces')
            seen = {}
            for f in faces:
                for e in f.edges:
                    seen[e] = None
            return list(seen)
        if 'verts' in selection:
            wanted = set(_gather(_lookup(bm.verts), [int(i) for i in selection['verts']], 'verts'))
            return [e for e in edges if e.verts[0] in wanted and e.verts[1] in wanted]
        if 'indices' in selection:
            return _gather(edges, [int(i) for i in selection['indices']], 'edges')
    raise _bad_selection('edges')

def _resolve_faces(bm, selection):
    faces = _lookup(bm.faces)
    if selection is None or selection == 'all':
        return faces
    if isinstance(selection, dict):
        if 'faces' in selection:
            return _gather(faces, [int(i) for i in selection['faces']], 'faces')
        if 'edges' in selection:
            wanted = set(_gather(_lookup(bm.edges), [int(i) for i in selection['edges']], 'edges'))
            return [f for f in faces if any(e in wanted for e in f.edges)]
        if 'verts' in selection:
            wanted = set(_gather(_lookup(bm.verts), [int(i) for i in selection['verts']], 'verts'))
            return [f for f in faces if all(v in wanted for v in f.verts)]
        if 'indices' in selection:
            return _gather(faces, [int(i) for i in selection['indices']], 'faces')
    raise _bad_selection('faces')

def _op_subdivide(bm, params):
    edges = _resolve_edges(bm, params.get('selection'))
    if not edges:
        return
    kwargs = {
        'edges': edges,
        'cuts': int(params.get('cuts', 1)),
        'use_grid_fill': bool(params.get('use_grid_fill', True)),
        'smooth': float(params.get('smoothness', 0.0)),
    }
    fractal = float(params.get('fractal', 0.0))
    if fractal > 0.0:
        kwargs['fractal'] = fractal
        kwargs['seed'] = int(params.get('seed', 0))
    bmesh.ops.subdivide_edges(bm, **kwargs)

def _op_extrude(bm, params):
    selection = params.get('selection')
    geom = []
    sel_is_edge_vert = isinstance(selection, dict) and ('edges' in selection or 'verts' in selection)
    if sel_is_edge_vert and 'faces' not in selection:
        if 'edges' in selection:
            geom = _resolve_edges(bm, selection)
        else:
            geom = _resolve_verts(bm, selection)
    else:
        geom = _resolve_faces(bm, selection)
        if not geom and selection is None and len(bm.edges):
            geom = _lookup(bm.edges)
    if not geom:
        return
    result = bmesh.ops.extrude_face_region(bm, geom=geom)
    new_verts = [g for g in result.get('geom', ()) if isinstance(g, bmesh.types.BMVert)]
    offset = _vec(params.get('offset'))
    scale = float(params.get('scale', 1.0))
    for vert in new_verts:
        vert.co += offset
    if scale != 1.0 and new_verts:
        center = Vector((0.0, 0.0, 0.0))
        for vert in new_verts:
            center += vert.co
        center /= len(new_verts)
        for vert in new_verts:
            vert.co = center + (vert.co - center) * scale

def _op_bevel(bm, params):
    affect = str(params.get('affect', 'EDGES'))
    selection = params.get('selection')
    geom = _resolve_edges(bm, selection) if affect == 'EDGES' else _resolve_verts(bm, selection)
    if not geom:
        return
    bmesh.ops.bevel(bm, geom=geom, offset=float(params.get('offset', 0.05)),
                    offset_type='OFFSET', segments=int(params.get('segments', 1)),
                    profile=float(params.get('profile', 0.5)), affect=affect,
                    clamp_overlap=bool(params.get('clamp_overlap', True)))

def _op_smooth(bm, params):
    verts = _resolve_verts(bm, params.get('selection'))
    if not verts:
        return
    factor = float(params.get('factor', 0.5))
    for _ in range(int(params.get('iterations', 1))):
        bmesh.ops.smooth_vert(bm, verts=verts, factor=factor,
                              use_axis_x=True, use_axis_y=True, use_axis_z=True)

def _op_triangulate(bm, params):
    faces = _resolve_faces(bm, params.get('selection'))
    if not faces:
        return
    bmesh.ops.triangulate(bm, faces=faces,
                          quad_method=str(params.get('quad_method', 'BEAUTY')),
                          ngon_method=str(params.get('ngon_method', 'BEAUTY')))

def _op_recalc_normals(bm, params):
    faces = _resolve_faces(bm, params.get('selection'))
    if faces:
        bmesh.ops.recalc_face_normals(bm, faces=faces)

def _op_scale_verts(bm, params):
    verts = _resolve_verts(bm, params.get('selection'))
    if not verts:
        return
    center = _vec(params.get('center'))
    raw_scale = params.get('scale', 1.0)
    if isinstance(raw_scale, (list, tuple)):
        factors = [float(raw_scale[0]), float(raw_scale[1]), float(raw_scale[2])]
    else:
        factors = [float(raw_scale)] * 3
    mask = _AXIS_MASK.get(str(params.get('axis_mask', 'xyz')), (1.0, 1.0, 1.0))
    fx = 1.0 + (factors[0] - 1.0) * mask[0]
    fy = 1.0 + (factors[1] - 1.0) * mask[1]
    fz = 1.0 + (factors[2] - 1.0) * mask[2]
    for vert in verts:
        delta = vert.co - center
        vert.co = center + Vector((delta.x * fx, delta.y * fy, delta.z * fz))

def _op_transform(bm, params):
    verts = _resolve_verts(bm, params.get('selection'))
    if not verts:
        return
    translate = _vec(params.get('translate'))
    rotation = _vec(params.get('rotate_degrees'))
    raw_scale = params.get('scale', 1.0)
    if isinstance(raw_scale, (list, tuple)):
        scale = Vector((float(raw_scale[0]), float(raw_scale[1]), float(raw_scale[2])))
    else:
        scale = Vector((float(raw_scale),) * 3)
    rot = Euler((math.radians(rotation.x), math.radians(rotation.y), math.radians(rotation.z)), 'XYZ')
    scale_mat = Matrix.Diagonal((*scale, 1.0))
    mat = Matrix.Translation(translate) @ rot.to_matrix().to_4x4() @ scale_mat
    bmesh.ops.transform(bm, matrix=mat, verts=verts)

def _noise_value(point, octaves):
    if octaves <= 1:
        return float(mnoise.noise(point))
    return float(mnoise.multi_fractal(point, 1.0, 2.0, float(octaves)))

def _op_noise_displace(bm, params):
    verts = _resolve_verts(bm, params.get('selection'))
    if not verts:
        return
    bm.normal_update()
    strength = float(params.get('strength', 0.1))
    frequency = float(params.get('scale', 1.0))
    octaves = int(params.get('octaves', 1))
    seed = int(params.get('seed', 0))
    along_normal = bool(params.get('along_normal', True))
    direction = _vec(params.get('direction'), (0.0, 0.0, 1.0))
    if direction.length == 0.0:
        direction = Vector((0.0, 0.0, 1.0))
    direction.normalize()
    offset = Vector((seed * 17.31, seed * 29.77, seed * 43.19))
    for vert in verts:
        value = _noise_value(vert.co * frequency + offset, octaves)
        disp = vert.normal if along_normal else direction
        vert.co += disp * (strength * value)

def _op_gaussian_deform(bm, params):
    verts = _resolve_verts(bm, params.get('selection'))
    if not verts:
        return
    bm.normal_update()
    center = _vec(params.get('center'))
    radius = float(params.get('radius', 0.5))
    offset = _vec(params.get('offset'))
    delta = float(params.get('delta', 0.0))
    along_normal = bool(params.get('along_normal', True))
    sigma = max(radius * 0.5, 1e-6)
    cutoff = sigma * 4.0
    for vert in verts:
        distance = (vert.co - center).length
        if distance > cutoff:
            continue
        weight = math.exp(-(distance * distance) / (2.0 * sigma * sigma))
        vert.co += offset * weight
        if delta != 0.0:
            direction = vert.normal if along_normal else Vector((0.0, 0.0, 1.0))
            vert.co += direction * (delta * weight)

def _op_merge_by_distance(bm, params):
    verts = _resolve_verts(bm, params.get('selection'))
    if not verts:
        return
    bmesh.ops.remove_doubles(bm, verts=verts, dist=float(params.get('distance', 0.0001)))

def _op_inset(bm, params):
    faces = _resolve_faces(bm, params.get('selection'))
    if not faces:
        return
    kwargs = {
        'thickness': float(params.get('thickness', 0.05)),
        'depth': float(params.get('depth', 0.0)),
        'use_even_offset': bool(params.get('use_even_offset', False)),
    }
    if bool(params.get('individual', True)):
        bmesh.ops.inset_individual(bm, faces=faces, **kwargs)
    else:
        bmesh.ops.inset_region(bm, faces=faces, **kwargs)

def _op_set_smooth_shading(bm, params):
    smooth = bool(params.get('smooth', True))
    for face in _resolve_faces(bm, params.get('selection')):
        face.smooth = smooth

_OPS = {
    'subdivide': _op_subdivide,
    'extrude': _op_extrude,
    'bevel': _op_bevel,
    'smooth': _op_smooth,
    'triangulate': _op_triangulate,
    'recalc_normals': _op_recalc_normals,
    'scale_verts': _op_scale_verts,
    'transform': _op_transform,
    'noise_displace': _op_noise_displace,
    'gaussian_deform': _op_gaussian_deform,
    'merge_by_distance': _op_merge_by_distance,
    'inset': _op_inset,
    'set_smooth_shading': _op_set_smooth_shading,
}

def _bbox(points):
    if not points:
        return {'min': [0.0, 0.0, 0.0], 'max': [0.0, 0.0, 0.0],
                'center': [0.0, 0.0, 0.0], 'dimensions': [0.0, 0.0, 0.0]}
    lo = Vector((min(float(p[0]) for p in points), min(float(p[1]) for p in points),
                 min(float(p[2]) for p in points)))
    hi = Vector((max(float(p[0]) for p in points), max(float(p[1]) for p in points),
                 max(float(p[2]) for p in points)))
    center = (lo + hi) * 0.5
    size = hi - lo
    return {'min': [float(x) for x in lo], 'max': [float(x) for x in hi],
            'center': [float(x) for x in center], 'dimensions': [float(x) for x in size]}

def _run():
    ob = bpy.data.objects.get(obj_name)
    if ob is None:
        raise _BaErr('NOT_FOUND', "Object '" + obj_name + "' not found")
    if ob.type != 'MESH' or ob.data is None:
        raise _BaErr('INVALID_STATE', "Object '" + obj_name + "' is a " + ob.type + " object, not a mesh")
    mesh = ob.data
    bm = bmesh.new()
    applied = []
    try:
        bm.from_mesh(mesh)
        bm.verts.ensure_lookup_table()
        bm.edges.ensure_lookup_table()
        bm.faces.ensure_lookup_table()
        for index, op_params in enumerate(ops):
            op_name = op_params.get('op') or op_params.get('type')
            fn = _OPS.get(op_name)
            if fn is None:
                raise _BaErr('VALIDATION_ERROR', "Unknown bmesh op '" + str(op_name) + "'")
            try:
                fn(bm, op_params)
            except _BaErr:
                raise
            except Exception as exc:
                raise _BaErr('BLENDER_ERROR', "bmesh op '" + str(op_name) + "' failed: " + str(exc))
            applied.append(op_name)
        bm.normal_update()
        points = [v.co for v in bm.verts]
        bbox = _bbox(points)
        counts = (len(bm.verts), len(bm.edges), len(bm.faces))
        bm.to_mesh(mesh)
    finally:
        bm.free()
    mesh.update()
    return {'object': ob.name, 'verts': counts[0], 'edges': counts[1], 'faces': counts[2],
            'bbox': bbox, 'ops_applied': applied}

try:
    result = _run()
except _BaErr as exc:
    result = {'ba_error': {'code': exc.code, 'message': exc.message}}
"##,
    ]
    .concat();
    run_py(engine, &code)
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
