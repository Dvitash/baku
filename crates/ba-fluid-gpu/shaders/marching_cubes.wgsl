// ============================================================================
// marching_cubes.wgsl
// Standalone WGSL 1.0 compute shader (portable: Vulkan / Metal / DX12)
//   Pass 1: classify_active_cells  -> compacts active MC cells + cube masks
//   Pass 2: extract_triangles      -> GPU Marching Cubes, smooth SDF-gradient
//                                     normals, trilinear motion-blur velocities
//
// Bindings (8 storage/uniform max, 0 workgroup memory):
//   0 uniform  GpuSurfaceParams
//   1 read     sdf_field   : array<f32>          (nx*ny*nz)
//   2 read     surf_vel    : array<vec4<f32>>    (per-node velocity, .xyz)
//   3 read     tri_table   : array<i32>          (256*16 flattened, -1 sentinel)
//   4 rw       active_cells: array<vec2<u32>>    (x=cell_idx, y=cube_mask)
//   5 rw       out_vertices: array<GpuMeshVertex> (48 B)
//   6 rw       out_indices : array<u32>
//   7 rw       counters    : array<atomic<u32>>  (8 entries)
//
// Corner order: 0=(0,0,0) 1=(1,0,0) 2=(1,1,0) 3=(0,1,0)
//               4=(0,0,1) 5=(1,0,1) 6=(1,1,1) 7=(0,1,1)
// Grid index:   cell_idx(x,y,z) = x + y*nx + z*nx*ny
// Dispatch:     both entry points use a flat 1D global_invocation_id.x
//               stride of 128 (num_workgroups.x * 128) and 128 threads per
//               workgroup; extract_triangles is sized on the GPU by
//               build_mc_dispatch (see mesher.rs) and launched indirectly.
// ============================================================================

struct GpuSurfaceParams {
  grid_dims: vec4<u32>,      // nx, ny, nz, active_cell_capacity
  domain_min_dx: vec4<f32>,  // min_x, min_y, min_z, dx
  kernel: vec4<f32>,        // iso_level, normal_eps_scale, vel_scale, reserved
  caps: vec4<u32>,          // max_vertices, max_triangles, max_cells, flags
};

struct GpuMeshVertex {
  pos: vec4<f32>,       // xyz world position, w = 1.0
  normal: vec4<f32>,    // xyz unit outward normal, w = 0.0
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

// ---------------------------------------------------------------------------
// Indexing helpers
// ---------------------------------------------------------------------------

fn cell_index(x: u32, y: u32, z: u32) -> u32 {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  return x + y * nx + z * nx * ny;
}

// Node (x, y, z) is the centre of the voxel that starts at that index, so it
// sits half a voxel past the grid corner. Keeping this +0.5 here and the
// matching -0.5 in world_to_grid makes the extracted mesh and every particle /
// collider coordinate share one frame with zero half-voxel offset.
fn node_world(x: u32, y: u32, z: u32) -> vec3<f32> {
  let d = params.domain_min_dx;
  return d.xyz + (vec3<f32>(f32(x), f32(y), f32(z)) + vec3<f32>(0.5)) * d.w;
}

// World position -> continuous node index (inverse of `node_world`).
fn world_to_grid(p: vec3<f32>) -> vec3<f32> {
  let d = params.domain_min_dx;
  let dx = max(d.w, 1e-9);
  return (p - d.xyz) / dx - vec3<f32>(0.5, 0.5, 0.5);
}

// Standard Marching Cubes corner offsets.
fn corner_offset(c: u32) -> vec3<u32> {
  var o = vec3<u32>(0u, 0u, 0u);
  if (c == 1u || c == 2u || c == 5u || c == 6u) { o.x = 1u; }
  if (c == 2u || c == 3u || c == 6u || c == 7u) { o.y = 1u; }
  if (c >= 4u) { o.z = 1u; }
  return o;
}

// Standard 12 cube edges connecting the corners above.
// 0:(0,1) 1:(1,2) 2:(2,3) 3:(3,0) 4:(4,5) 5:(5,6) 6:(6,7) 7:(7,4)
// 8:(0,4) 9:(1,5) 10:(2,6) 11:(3,7)
fn edge_corners(e: u32) -> vec2<u32> {
  if (e == 0u) { return vec2<u32>(0u, 1u); }
  if (e == 1u) { return vec2<u32>(1u, 2u); }
  if (e == 2u) { return vec2<u32>(2u, 3u); }
  if (e == 3u) { return vec2<u32>(3u, 0u); }
  if (e == 4u) { return vec2<u32>(4u, 5u); }
  if (e == 5u) { return vec2<u32>(5u, 6u); }
  if (e == 6u) { return vec2<u32>(6u, 7u); }
  if (e == 7u) { return vec2<u32>(7u, 4u); }
  if (e == 8u) { return vec2<u32>(0u, 4u); }
  if (e == 9u) { return vec2<u32>(1u, 5u); }
  if (e == 10u) { return vec2<u32>(2u, 6u); }
  if (e == 11u) { return vec2<u32>(3u, 7u); }
  return vec2<u32>(0u, 1u);
}

// Bounds-safe field fetch (never reads outside the storage buffer).
fn field_at(ix: u32, iy: u32, iz: u32) -> f32 {
  let n = arrayLength(&sdf_field);
  if (n == 0u) { return 1.0; }
  return sdf_field[min(cell_index(ix, iy, iz), n - 1u)];
}

// Bounds-safe velocity node fetch.
fn vel_node(ix: u32, iy: u32, iz: u32) -> vec3<f32> {
  let n = arrayLength(&surf_vel);
  if (n == 0u) { return vec3<f32>(0.0, 0.0, 0.0); }
  return surf_vel[min(cell_index(ix, iy, iz), n - 1u)].xyz;
}

// ---------------------------------------------------------------------------
// Trilinear sampling (SDF value and velocity)
// ---------------------------------------------------------------------------

fn sample_sdf(p: vec3<f32>) -> f32 {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  if (nx < 2u || ny < 2u || nz < 2u) { return field_at(0u, 0u, 0u); }

  let imax = vec3<u32>(nx - 1u, ny - 1u, nz - 1u);
  let g = world_to_grid(p);
  let gc = clamp(g, vec3<f32>(0.0, 0.0, 0.0),
                 vec3<f32>(f32(imax.x), f32(imax.y), f32(imax.z)));

  let i0 = min(vec3<u32>(gc), imax);
  let i1 = min(i0 + vec3<u32>(1u, 1u, 1u), imax);
  let f = gc - vec3<f32>(f32(i0.x), f32(i0.y), f32(i0.z));

  let c000 = field_at(i0.x, i0.y, i0.z);
  let c100 = field_at(i1.x, i0.y, i0.z);
  let c010 = field_at(i0.x, i1.y, i0.z);
  let c110 = field_at(i1.x, i1.y, i0.z);
  let c001 = field_at(i0.x, i0.y, i1.z);
  let c101 = field_at(i1.x, i0.y, i1.z);
  let c011 = field_at(i0.x, i1.y, i1.z);
  let c111 = field_at(i1.x, i1.y, i1.z);

  let c00 = mix(c000, c100, f.x);
  let c10 = mix(c010, c110, f.x);
  let c01 = mix(c001, c101, f.x);
  let c11 = mix(c011, c111, f.x);
  let c0 = mix(c00, c10, f.y);
  let c1 = mix(c01, c11, f.y);
  return mix(c0, c1, f.z);
}

fn sample_vel(p: vec3<f32>) -> vec3<f32> {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  if (nx < 2u || ny < 2u || nz < 2u) { return vel_node(0u, 0u, 0u); }

  let imax = vec3<u32>(nx - 1u, ny - 1u, nz - 1u);
  let g = world_to_grid(p);
  let gc = clamp(g, vec3<f32>(0.0, 0.0, 0.0),
                 vec3<f32>(f32(imax.x), f32(imax.y), f32(imax.z)));

  let i0 = min(vec3<u32>(gc), imax);
  let i1 = min(i0 + vec3<u32>(1u, 1u, 1u), imax);
  let f = gc - vec3<f32>(f32(i0.x), f32(i0.y), f32(i0.z));

  let v000 = vel_node(i0.x, i0.y, i0.z);
  let v100 = vel_node(i1.x, i0.y, i0.z);
  let v010 = vel_node(i0.x, i1.y, i0.z);
  let v110 = vel_node(i1.x, i1.y, i0.z);
  let v001 = vel_node(i0.x, i0.y, i1.z);
  let v101 = vel_node(i1.x, i0.y, i1.z);
  let v011 = vel_node(i0.x, i1.y, i1.z);
  let v111 = vel_node(i1.x, i1.y, i1.z);

  let v00 = mix(v000, v100, f.x);
  let v10 = mix(v010, v110, f.x);
  let v01 = mix(v001, v101, f.x);
  let v11 = mix(v011, v111, f.x);
  let v0 = mix(v00, v10, f.y);
  let v1 = mix(v01, v11, f.y);
  return mix(v0, v1, f.z);
}

// Central-difference gradient of the trilinear SDF, world space.
fn sdf_gradient(p: vec3<f32>) -> vec3<f32> {
  let h = max(params.domain_min_dx.w * max(params.kernel.y, 0.25), 1e-6);
  let hx = vec3<f32>(h, 0.0, 0.0);
  let hy = vec3<f32>(0.0, h, 0.0);
  let hz = vec3<f32>(0.0, 0.0, h);
  let gx = sample_sdf(p + hx) - sample_sdf(p - hx);
  let gy = sample_sdf(p + hy) - sample_sdf(p - hy);
  let gz = sample_sdf(p + hz) - sample_sdf(p - hz);
  return vec3<f32>(gx, gy, gz) / (2.0 * h);
}

// ---------------------------------------------------------------------------
// Pass 1: active-cell classification and compaction
// ---------------------------------------------------------------------------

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
  if (x >= nxm || y >= nym || z >= nzm) { return; }

  var mask = 0u;
  for (var i = 0u; i < 8u; i = i + 1u) {
    let o = corner_offset(i);
    let v = field_at(x + o.x, y + o.y, z + o.z);
    if (v < 0.0) { mask = mask | (1u << i); }
  }

  if (mask == 0u || mask == 255u) { return; }

  let s = atomicAdd(&counters[2], 1u);
  if (s < arrayLength(&active_cells)) {
    active_cells[s] = vec2<u32>(cell_index(x, y, z), mask);
  } else {
    atomicOr(&counters[5], 1u);
  }
}

// ---------------------------------------------------------------------------
// Pass 2: triangle extraction with smooth normals + motion-blur velocities
// ---------------------------------------------------------------------------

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

  // Count non-sentinel entries of this cube row (3 entries per triangle).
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

  // Reserve the cube's triangles with one atomic and derive the vertex range
  // from the reserved triangle range: vertices and indices can never disagree,
  // and the reservations of all cubes tile [0, total_tris) with no holes.
  let t_base = atomicAdd(&counters[1], tri_count);
  let v_base = t_base * 3u;

  // Exact overflow flags: bit 1 = vertex capacity, bit 2 = triangle capacity.
  // A base past either limit emits nothing (no out-of-bounds write).
  if (t_base >= max_t || v_base >= max_v) {
    if (t_base >= max_t) { atomicOr(&counters[5], 4u); }
    if (v_base >= max_v) { atomicOr(&counters[5], 2u); }
    return;
  }
  if (t_base + tri_count > max_t) { atomicOr(&counters[5], 4u); }
  if (v_base + v_need > max_v) { atomicOr(&counters[5], 2u); }

  // Emit only the part of the reservation that fits in BOTH buffers. The
  // written triangles are therefore always the contiguous prefix
  // 0..min(t_count, max_t): no unwritten holes between cubes and no stale
  // triangles left over from the previous frame inside the reported range.
  let emit_tris = min(tri_count, min(max_t - t_base, (max_v - v_base) / 3u));
  if (emit_tris == 0u) {
    return;
  }
  // Publish the live vertex prefix; clamped so it never names an unwritten slot
  // (cells that bailed above contribute nothing).
  atomicMax(&counters[0], min(v_base + emit_tris * 3u, max_v));

  let dx = max(params.domain_min_dx.w, 1e-9);

  for (var tri = 0u; tri < emit_tris; tri = tri + 1u) {
    // Local arrays are vec4-packed (16 B stride) for strict alignment.
    var p_tri: array<vec4<f32>, 3>;
    var v_tri: array<vec4<f32>, 3>;

    for (var j = 0u; j < 3u; j = j + 1u) {
      let raw = tri_table[row + tri * 3u + j];
      let e = u32(max(raw, 0));
      let ce = edge_corners(e);

      let oa = corner_offset(ce.x);
      let ob = corner_offset(ce.y);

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
      t = clamp(t, 0.0, 1.0);

      let p = mix(pa, pb, t);
      p_tri[j] = vec4<f32>(p, 1.0);
      v_tri[j] = vec4<f32>(sample_vel(p), 0.0);
    }

    let p0 = p_tri[0].xyz;
    let p1 = p_tri[1].xyz;
    let p2 = p_tri[2].xyz;

    // Geometric face normal (fallback) and outward orientation test.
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
        vec4<f32>(p, 1.0),
        vec4<f32>(normal, 0.0),
        vec4<f32>(v_tri[j].xyz, 0.0)
      );
      // Reverse winding so geometric face winding matches the outward
      // sdf_gradient normal for all 254 MC cases (front-face / cull correct).
      out_indices[(t_base + tri) * 3u + (2u - j)] = vi;
    }
  }
}
