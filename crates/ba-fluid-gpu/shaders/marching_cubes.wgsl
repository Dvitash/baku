// ============================================================================
// marching_cubes.wgsl (V2 — Canonical Edge Orientation & Exact Grid Edge ID
// Packing for Guaranteed 0-Open-Loop Watertight Indexed Meshes!)
//
// Standalone WGSL 1.0 compute shader (portable: Vulkan / Metal / DX12)
//   Pass 1: classify_active_cells -> compacts active MC cells + cube masks
//   Pass 2: extract_triangles     -> canonical edge order + exact grid edge ID
//                                    packed in out_vertices[vi].pos.w + smooth
//                                    SDF-gradient normals + trilinear velocity
// ============================================================================

struct GpuSurfaceParams {
  grid_dims: vec4<u32>,      // nx, ny, nz, active_cell_capacity
  domain_min_dx: vec4<f32>,  // min_x, min_y, min_z, dx
  kernel: vec4<f32>,        // iso_level, normal_eps_scale, vel_scale, reserved
  caps: vec4<u32>,          // max_vertices, max_triangles, max_cells, flags
};

struct GpuMeshVertex {
  pos: vec4<f32>,       // xyz world position, w = bitcast<f32>(0x20000000 | canonical_edge_id)
  normal: vec4<f32>,    // xyz unit outward SDF-gradient normal, w = 0.0
  velocity: vec4<f32>,  // xyz world velocity (motion blur), w = 0.0
};

@group(0) @binding(0) var<uniform> params: GpuSurfaceParams;
@group(0) @binding(1) var<storage, read> sdf_field: array<f32>;
@group(0) @binding(2) var<storage, read> surf_vel: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> tri_table: array<i32>;
@group(0) @binding(4) var<storage, read_write> active_cells: array<vec2<u32>>;
@group(0) @binding(5) var<storage, read_write> out_vertices: array<GpuMeshVertex>;
@group(0) @binding(6) var<storage, read_write> out_indices: array<u32>;
@group(0) @binding(7) var<storage, read_write> counters: array<atomic<u32>>;

// Tag bit 29 marks a valid canonical grid edge ID in pos.w (bits 30..31 = 0 -> never NaN/Inf).
const EDGE_ID_TAG: u32 = 0x20000000u;

fn cell_index(x: u32, y: u32, z: u32) -> u32 {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  return x + y * nx + z * nx * ny;
}

fn node_world(x: u32, y: u32, z: u32) -> vec3<f32> {
  let d = params.domain_min_dx;
  return d.xyz + (vec3<f32>(f32(x), f32(y), f32(z)) + vec3<f32>(0.5)) * d.w;
}

fn world_to_grid(p: vec3<f32>) -> vec3<f32> {
  let d = params.domain_min_dx;
  let dx = max(d.w, 1e-9);
  return (p - d.xyz) / dx - vec3<f32>(0.5, 0.5, 0.5);
}

fn corner_offset(c: u32) -> vec3<u32> {
  var o = vec3<u32>(0u, 0u, 0u);
  if (c == 1u || c == 2u || c == 5u || c == 6u) { o.x = 1u; }
  if (c == 2u || c == 3u || c == 6u || c == 7u) { o.y = 1u; }
  if (c >= 4u) { o.z = 1u; }
  return o;
}

// Canonicalized 12 cube edges: ALWAYS ordered (lo -> hi) along +X (axis 0),
// +Y (axis 1), or +Z (axis 2), so adjacent cubes evaluate BIT-IDENTICAL
// endpoints, interpolation factor t, position, normal, velocity, and edge_id!
// Returns vec3<u32>(lo_corner, hi_corner, axis).
fn edge_canonical(e: u32) -> vec3<u32> {
  // X-edges (axis 0): 0:(0->1), 2:(3->2), 4:(4->5), 6:(7->6)
  if (e == 0u)  { return vec3<u32>(0u, 1u, 0u); }
  if (e == 2u)  { return vec3<u32>(3u, 2u, 0u); }
  if (e == 4u)  { return vec3<u32>(4u, 5u, 0u); }
  if (e == 6u)  { return vec3<u32>(7u, 6u, 0u); }
  // Y-edges (axis 1): 1:(1->2), 3:(0->3), 5:(5->6), 7:(4->7)
  if (e == 1u)  { return vec3<u32>(1u, 2u, 1u); }
  if (e == 3u)  { return vec3<u32>(0u, 3u, 1u); }
  if (e == 5u)  { return vec3<u32>(5u, 6u, 1u); }
  if (e == 7u)  { return vec3<u32>(4u, 7u, 1u); }
  // Z-edges (axis 2): 8:(0->4), 9:(1->5), 10:(2->6), 11:(3->7)
  if (e == 8u)  { return vec3<u32>(0u, 4u, 2u); }
  if (e == 9u)  { return vec3<u32>(1u, 5u, 2u); }
  if (e == 10u) { return vec3<u32>(2u, 6u, 2u); }
  if (e == 11u) { return vec3<u32>(3u, 7u, 2u); }
  return vec3<u32>(0u, 1u, 0u);
}

fn field_at(ix: u32, iy: u32, iz: u32) -> f32 {
  let n = arrayLength(&sdf_field);
  if (n == 0u) { return 1.0; }
  return sdf_field[min(cell_index(ix, iy, iz), n - 1u)];
}

fn vel_node(ix: u32, iy: u32, iz: u32) -> vec3<f32> {
  let n = arrayLength(&surf_vel);
  if (n == 0u) { return vec3<f32>(0.0, 0.0, 0.0); }
  return surf_vel[min(cell_index(ix, iy, iz), n - 1u)].xyz;
}

fn sample_sdf(p: vec3<f32>) -> f32 {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  if (nx < 2u || ny < 2u || nz < 2u) { return field_at(0u, 0u, 0u); }

  let imax = vec3<u32>(nx - 1u, ny - 1u, nz - 1u);
  let g = world_to_grid(p);
  let gc = clamp(g, vec3<f32>(0.0), vec3<f32>(f32(imax.x), f32(imax.y), f32(imax.z)));

  let i0 = min(vec3<u32>(gc), imax);
  let i1 = min(i0 + vec3<u32>(1u, 1u, 1u), imax);
  let f = gc - vec3<f32>(f32(i0.x), f32(i0.y), f32(i0.z));

  let c00 = mix(field_at(i0.x, i0.y, i0.z), field_at(i1.x, i0.y, i0.z), f.x);
  let c10 = mix(field_at(i0.x, i1.y, i0.z), field_at(i1.x, i1.y, i0.z), f.x);
  let c01 = mix(field_at(i0.x, i0.y, i1.z), field_at(i1.x, i0.y, i1.z), f.x);
  let c11 = mix(field_at(i0.x, i1.y, i1.z), field_at(i1.x, i1.y, i1.z), f.x);
  return mix(mix(c00, c10, f.y), mix(c01, c11, f.y), f.z);
}

fn sample_vel(p: vec3<f32>) -> vec3<f32> {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  if (nx < 2u || ny < 2u || nz < 2u) { return vel_node(0u, 0u, 0u); }

  let imax = vec3<u32>(nx - 1u, ny - 1u, nz - 1u);
  let g = world_to_grid(p);
  let gc = clamp(g, vec3<f32>(0.0), vec3<f32>(f32(imax.x), f32(imax.y), f32(imax.z)));

  let i0 = min(vec3<u32>(gc), imax);
  let i1 = min(i0 + vec3<u32>(1u, 1u, 1u), imax);
  let f = gc - vec3<f32>(f32(i0.x), f32(i0.y), f32(i0.z));

  let v00 = mix(vel_node(i0.x, i0.y, i0.z), vel_node(i1.x, i0.y, i0.z), f.x);
  let v10 = mix(vel_node(i0.x, i1.y, i0.z), vel_node(i1.x, i1.y, i0.z), f.x);
  let v01 = mix(vel_node(i0.x, i0.y, i1.z), vel_node(i1.x, i0.y, i1.z), f.x);
  let v11 = mix(vel_node(i0.x, i1.y, i1.z), vel_node(i1.x, i1.y, i1.z), f.x);
  return mix(mix(v00, v10, f.y), mix(v01, v11, f.y), f.z);
}

fn sdf_gradient(p: vec3<f32>) -> vec3<f32> {
  let h = max(params.domain_min_dx.w * max(params.kernel.y, 0.25), 1e-6);
  let gx = sample_sdf(p + vec3<f32>(h, 0.0, 0.0)) - sample_sdf(p - vec3<f32>(h, 0.0, 0.0));
  let gy = sample_sdf(p + vec3<f32>(0.0, h, 0.0)) - sample_sdf(p - vec3<f32>(0.0, h, 0.0));
  let gz = sample_sdf(p + vec3<f32>(0.0, 0.0, h)) - sample_sdf(p - vec3<f32>(0.0, 0.0, h));
  return vec3<f32>(gx, gy, gz) / (2.0 * h);
}

@compute @workgroup_size(128)
fn classify_active_cells(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  if (nx < 2u || ny < 2u || nz < 2u) { return; }

  let nxm = nx - 1u;
  let nym = ny - 1u;
  let nzm = nz - 1u;
  let total = nxm * nym * nzm;
  let linear = gid.x + gid.y * (nwg.x * 128u);
  if (linear >= total) { return; }

  let x = linear % nxm;
  let y = (linear / nxm) % nym;
  let z = linear / (nxm * nym);

  var mask = 0u;
  for (var i = 0u; i < 8u; i = i + 1u) {
    let o = corner_offset(i);
    if (field_at(x + o.x, y + o.y, z + o.z) < 0.0) {
      mask = mask | (1u << i);
    }
  }
  if (mask == 0u || mask == 255u) { return; }

  let s = atomicAdd(&counters[2], 1u);
  if (s < arrayLength(&active_cells)) {
    active_cells[s] = vec2<u32>(cell_index(x, y, z), mask);
  } else {
    atomicOr(&counters[5], 1u);
  }
}

@compute @workgroup_size(128)
fn extract_triangles(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let idx = gid.x + gid.y * (nwg.x * 128u);
  let active_n = min(atomicLoad(&counters[2]), arrayLength(&active_cells));
  if (idx >= active_n) { return; }

  let packed = active_cells[idx];
  let ci = packed.x;
  let mask = packed.y & 255u;
  if (mask == 0u || mask == 255u) { return; }

  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  if (nx < 2u || ny < 2u || nz < 2u) { return; }

  let x = ci % nx;
  let y = (ci / nx) % ny;
  let z = ci / (nx * ny);
  if (x >= nx - 1u || y >= ny - 1u || z >= nz - 1u) { return; }

  let row = mask * 16u;
  let table_len = arrayLength(&tri_table);
  var entries = 0u;
  for (var k = 0u; k < 16u; k = k + 1u) {
    let ti = row + k;
    if (ti >= table_len) { break; }
    if (tri_table[ti] < 0) { break; }
    entries = entries + 1u;
  }
  let tri_count = entries / 3u;
  if (tri_count == 0u) { return; }

  let v_need = tri_count * 3u;
  let max_v = min(params.caps.x, arrayLength(&out_vertices));
  let max_t = min(params.caps.y, arrayLength(&out_indices) / 3u);

  let t_base = atomicAdd(&counters[1], tri_count);
  let v_base = t_base * 3u;

  if (t_base >= max_t || v_base >= max_v) {
    if (t_base >= max_t) { atomicOr(&counters[5], 4u); }
    if (v_base >= max_v) { atomicOr(&counters[5], 2u); }
    return;
  }
  if (t_base + tri_count > max_t) { atomicOr(&counters[5], 4u); }
  if (v_base + v_need > max_v) { atomicOr(&counters[5], 2u); }

  let emit_tris = min(tri_count, min(max_t - t_base, (max_v - v_base) / 3u));
  if (emit_tris == 0u) { return; }
  atomicMax(&counters[0], min(v_base + emit_tris * 3u, max_v));

  let dx = max(params.domain_min_dx.w, 1e-9);

  for (var tri = 0u; tri < emit_tris; tri = tri + 1u) {
    var p_tri: array<vec4<f32>, 3>;
    var v_tri: array<vec4<f32>, 3>;
    var e_ids: array<u32, 3>;

    for (var j = 0u; j < 3u; j = j + 1u) {
      let raw = tri_table[row + tri * 3u + j];
      let e = u32(max(raw, 0));
      let ce = edge_canonical(e);

      let oa = corner_offset(ce.x);
      let ob = corner_offset(ce.y);
      let axis = ce.z;

      let ax = x + oa.x;
      let ay = y + oa.y;
      let az = z + oa.z;
      let bx = x + ob.x;
      let by = y + ob.y;
      let bz = z + ob.z;

      let fa = field_at(ax, ay, az);
      let fb = field_at(bx, by, bz);

      let pa = node_world(ax, ay, az);
      let pb = node_world(bx, by, bz);

      let denom = fa - fb;
      var t = 0.5;
      if (abs(denom) > 1e-12) { t = fa / denom; }
      // Keep strictly away from 0.0/1.0 so vertices never collapse onto grid corners
      t = clamp(t, 1e-4, 0.9999);

      let p = mix(pa, pb, t);
      // Exact canonical grid edge ID: unique across all 4 cubes sharing this edge!
      let eid = (cell_index(ax, ay, az) * 3u + axis) | EDGE_ID_TAG;
      e_ids[j] = eid;
      p_tri[j] = vec4<f32>(p, bitcast<f32>(eid));
      v_tri[j] = vec4<f32>(sample_vel(p), 0.0);
    }

    let p0 = p_tri[0].xyz;
    let p1 = p_tri[1].xyz;
    let p2 = p_tri[2].xyz;

    var face_n = vec3<f32>(0.0, 0.0, 1.0);
    let fn_raw = cross(p1 - p0, p2 - p0);
    let fn_len = length(fn_raw);
    if (fn_len > 1e-20) { face_n = fn_raw / fn_len; }

    let centroid = (p0 + p1 + p2) * (1.0 / 3.0);
    let cgrad = sdf_gradient(centroid);
    let cgl = length(cgrad);
    if (cgl > 1e-8) {
      if (dot(face_n, cgrad) < 0.0) { face_n = -face_n; }
    } else {
      let epsn = max(dx * 0.5, 1e-6);
      let so = sample_sdf(centroid + face_n * epsn) - sample_sdf(centroid - face_n * epsn);
      if (so < 0.0) { face_n = -face_n; }
    }

    for (var j = 0u; j < 3u; j = j + 1u) {
      let p = p_tri[j].xyz;
      var normal = face_n;
      let grad = sdf_gradient(p);
      let gl = length(grad);
      if (gl > 1e-8) { normal = grad / gl; }

      let vi = v_base + tri * 3u + j;
      out_vertices[vi] = GpuMeshVertex(
        vec4<f32>(p, bitcast<f32>(e_ids[j])),
        vec4<f32>(normal, 0.0),
        vec4<f32>(v_tri[j].xyz, 0.0)
      );
      out_indices[(t_base + tri) * 3u + (2u - j)] = vi;
    }
  }
}