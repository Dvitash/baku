// collider_sdf.wgsl
// GPU narrow-band obstacle SDF + moving-collider velocity voxelization.
//
// Standalone WGSL 1.0 (portable across Vulkan / Metal / DX12).
// No vendor extensions, no #include, no 64-bit integers, no float atomics.
//
// For every voxel center p in the fluid domain this pass computes:
//   * exact signed distance (negative inside) to the UNION of analytic collider primitives
//   * outward unit normal n at the closest surface point
//   * rigid-body surface velocity v = v_lin + omega x (p - center)
//
// Union semantics: d_union = min_i d_i. Ties are resolved by the first winning
// primitive (strictly-less comparison), giving deterministic results.
//
// Bindings:
//   0: ColliderParams (uniform)
//   1: GpuColliderPrim[] (read)
//   2: grid_obs_sdf vec4<f32>[] (normal.xyz, signed distance .w)
//   3: grid_obs_vel vec4<f32>[] (surface velocity.xyz, adhesion .w)

struct GpuColliderPrim {
  kind_flags: vec4<u32>,   // kind, flags, pad, pad
  p0: vec4<f32>,           // center / plane sample / capsule A ; .w = radius
  p1: vec4<f32>,           // box half-extents / capsule B ; .w = plane offset or cylinder half-height
  vel_lin: vec4<f32>,      // vx, vy, vz ; .w = wall adhesion coefficient
  vel_ang_adh: vec4<f32>,  // wx, wy, wz ; .w = pad
};

struct ColliderParams {
  grid_dims: vec4<u32>,     // nx, ny, nz, prim_count
  domain_min_dx: vec4<f32>, // min_x, min_y, min_z, dx
  flags: vec4<u32>,         // preserve_base_sdf (0 = overwrite, 1 = union), pad, pad, pad
};

@group(0) @binding(0) var<uniform> params: ColliderParams;
@group(0) @binding(1) var<storage, read> prims: array<GpuColliderPrim>;
@group(0) @binding(2) var<storage, read_write> grid_obs_sdf: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> grid_obs_vel: array<vec4<f32>>;

const SDF_FAR: f32 = 1e6;
const LEN_EPS: f32 = 1e-20;
const RADIUS_EPS: f32 = 1e-6;

// Normalize that never produces NaN for degenerate directions.
fn safe_normalize(v: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
  let len2 = dot(v, v);
  if (len2 < 1e-20) {
    return fallback;
  }
  return v * inverseSqrt(len2);
}

// ---------------------------------------------------------------------------
// kind 0 : Plane.  Outward unit normal n = normalize(p0.xyz), offset = p1.w.
//   d = dot(p, n) - offset
// ---------------------------------------------------------------------------
fn sdf_plane(p: vec3<f32>, prim: GpuColliderPrim) -> vec4<f32> {
  let n = safe_normalize(prim.p0.xyz, vec3<f32>(0.0, 1.0, 0.0));
  let d = dot(p, n) - prim.p1.w;
  return vec4<f32>(n, d);
}

// ---------------------------------------------------------------------------
// kind 1 : Axis-aligned Box.  center = p0.xyz, half-extents = p1.xyz.
//   q = abs(p - c) - h
//   d = length(max(q, 0)) + min(max(q.x, max(q.y, q.z)), 0)
// Exact both inside and outside; analytic face/edge/corner normal.
// ---------------------------------------------------------------------------
fn sdf_box(p: vec3<f32>, prim: GpuColliderPrim) -> vec4<f32> {
  let c = prim.p0.xyz;
  let h = max(prim.p1.xyz, vec3<f32>(RADIUS_EPS));
  let rel = p - c;
  let q = abs(rel) - h;

  let outside = max(q, vec3<f32>(0.0));
  let d_out = length(outside);
  let d_in = min(max(q.x, max(q.y, q.z)), 0.0);
  let d = d_out + d_in;

  var n: vec3<f32>;
  if (d_out > 1e-7) {
    // Outside: gradient of length(max(q,0)) is the blurred corner direction.
    let sg = vec3<f32>(
      select(-1.0, 1.0, rel.x >= 0.0),
      select(-1.0, 1.0, rel.y >= 0.0),
      select(-1.0, 1.0, rel.z >= 0.0),
    );
    n = safe_normalize(outside * sg, vec3<f32>(0.0, 1.0, 0.0));
  } else {
    // Inside / on surface: nearest face wins (largest component of q).
    if (q.x >= q.y && q.x >= q.z) {
      n = vec3<f32>(select(-1.0, 1.0, rel.x >= 0.0), 0.0, 0.0);
    } else if (q.y >= q.z) {
      n = vec3<f32>(0.0, select(-1.0, 1.0, rel.y >= 0.0), 0.0);
    } else {
      n = vec3<f32>(0.0, 0.0, select(-1.0, 1.0, rel.z >= 0.0));
    }
  }
  return vec4<f32>(n, d);
}

// ---------------------------------------------------------------------------
// kind 2 : Sphere.  center = p0.xyz, radius = p0.w.
// ---------------------------------------------------------------------------
fn sdf_sphere(p: vec3<f32>, prim: GpuColliderPrim) -> vec4<f32> {
  let c = prim.p0.xyz;
  let r = max(prim.p0.w, RADIUS_EPS);
  let rel = p - c;
  let dist = length(rel);
  let n = safe_normalize(rel, vec3<f32>(0.0, 1.0, 0.0));
  return vec4<f32>(n, dist - r);
}

// ---------------------------------------------------------------------------
// kind 3 : Capsule.  segment A = p0.xyz, B = p1.xyz, radius = p0.w.
// ---------------------------------------------------------------------------
fn sdf_capsule(p: vec3<f32>, prim: GpuColliderPrim) -> vec4<f32> {
  let a = prim.p0.xyz;
  let b = prim.p1.xyz;
  let r = max(prim.p0.w, RADIUS_EPS);

  let ba = b - a;
  let pa = p - a;
  let ba_len2 = max(dot(ba, ba), LEN_EPS);
  let h = clamp(dot(pa, ba) / ba_len2, 0.0, 1.0);
  let closest = a + ba * h;
  let rel = p - closest;
  let dist = length(rel);
  let n = safe_normalize(rel, vec3<f32>(0.0, 1.0, 0.0));
  return vec4<f32>(n, dist - r);
}

// ---------------------------------------------------------------------------
// kind 4 : Z-aligned Cylinder.  center = p0.xyz, radius = p0.w, half-height = p1.w.
//   q = (length(rel.xy) - r, abs(rel.z) - hh)
//   d = length(max(q, 0)) + min(max(q.x, q.y), 0)
// ---------------------------------------------------------------------------
fn sdf_cylinder(p: vec3<f32>, prim: GpuColliderPrim) -> vec4<f32> {
  let c = prim.p0.xyz;
  let r = max(prim.p0.w, RADIUS_EPS);
  let hh = max(prim.p1.w, RADIUS_EPS);
  let rel = p - c;

  let radial_len = length(rel.xy);
  let qx = radial_len - r;
  let qy = abs(rel.z) - hh;
  let q = vec2<f32>(qx, qy);
  let outside = max(q, vec2<f32>(0.0));
  let d = length(outside) + min(max(q.x, q.y), 0.0);

  // Unit radial direction in the XY plane (zero-length safe).
  let radial_dir2 = select(
    vec2<f32>(1.0, 0.0),
    rel.xy / max(radial_len, RADIUS_EPS),
    radial_len > RADIUS_EPS,
  );
  let axial_sign = select(-1.0, 1.0, rel.z >= 0.0);

  var n: vec3<f32>;
  if (q.x > 0.0 && q.y > 0.0) {
    // Rounded rim: blend radial and axial components weighted by penetration.
    let comb = vec3<f32>(radial_dir2.x * q.x, radial_dir2.y * q.x, axial_sign * q.y);
    n = safe_normalize(comb, vec3<f32>(0.0, 0.0, 1.0));
  } else if (q.x > q.y) {
    // Side wall dominant.
    n = vec3<f32>(radial_dir2.x, radial_dir2.y, 0.0);
  } else {
    // Cap dominant.
    n = vec3<f32>(0.0, 0.0, axial_sign);
  }
  return vec4<f32>(n, d);
}

// ---------------------------------------------------------------------------
// Primitive dispatcher. Returns vec4(normal.xyz, signed_distance).
// Unknown kinds return the far field so they never win the union.
// ---------------------------------------------------------------------------
fn evaluate_prim(kind: u32, prim: GpuColliderPrim, p: vec3<f32>) -> vec4<f32> {
  switch (kind) {
    case 0u: {
      return sdf_plane(p, prim);
    }
    case 1u: {
      return sdf_box(p, prim);
    }
    case 2u: {
      return sdf_sphere(p, prim);
    }
    case 3u: {
      return sdf_capsule(p, prim);
    }
    case 4u: {
      return sdf_cylinder(p, prim);
    }
    default: {
      return vec4<f32>(0.0, 1.0, 0.0, SDF_FAR);
    }
  }
}

// Rotation reference point of a primitive. Planes use the closest surface point
// so the lever arm stays tangential; solid primitives rotate about p0.xyz.
fn rotation_reference(kind: u32, prim: GpuColliderPrim, p: vec3<f32>, n: vec3<f32>) -> vec3<f32> {
  if (kind == 0u) {
    let offset = prim.p1.w;
    return p - n * (dot(p, n) - offset);
  }
  return prim.p0.xyz;
}

@compute @workgroup_size(64)
fn voxelize_colliders(@builtin(global_invocation_id) gid: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  let prim_count = params.grid_dims.w;

  if (gid.x >= nx || gid.y >= ny || gid.z >= nz) {
    return;
  }
  let cell_idx = gid.x + gid.y * nx + gid.z * nx * ny;
  let cell_count = nx * ny * nz;
  if (cell_idx >= cell_count) {
    return;
  }

  let dx = params.domain_min_dx.w;
  let origin = params.domain_min_dx.xyz;
  let p = origin + (vec3<f32>(f32(gid.x), f32(gid.y), f32(gid.z)) + vec3<f32>(0.5)) * dx;

  let preserve = params.flags.x != 0u;

  var best_sdf: vec4<f32>;
  var best_vel: vec4<f32>;
  if (preserve) {
    best_sdf = grid_obs_sdf[cell_idx];
    best_vel = grid_obs_vel[cell_idx];
    // A non-positive/non-finite far field from a previous pass is normalized to +SDF_FAR.
    if (!(best_sdf.w < SDF_FAR)) {
      best_sdf = vec4<f32>(0.0, 0.0, 1.0, SDF_FAR);
      best_vel = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
  } else {
    best_sdf = vec4<f32>(0.0, 0.0, 1.0, SDF_FAR);
    best_vel = vec4<f32>(0.0, 0.0, 0.0, 0.0);
  }

  let available = arrayLength(&prims);
  var count = prim_count;
  if (count > available) {
    count = available;
  }

  for (var i: u32 = 0u; i < count; i = i + 1u) {
    let prim = prims[i];
    let kind = prim.kind_flags.x;

    let sd = evaluate_prim(kind, prim, p);
    var d = sd.w;
    var n = sd.xyz;

    // Reject non-finite distances defensively (degenerate collider data).
    // The negated <= test also catches NaN, which compares false.
    if (!(abs(d) <= 1e30)) {
      continue;
    }

    // Keep a sane normal even on exact surface hits.
    let n_len2 = dot(n, n);
    if (n_len2 < 0.5) {
      if (kind == 1u) {
        n = vec3<f32>(0.0, 1.0, 0.0);
      } else if (kind == 4u) {
        n = vec3<f32>(0.0, 0.0, 1.0);
      } else {
        n = safe_normalize(p - prim.p0.xyz, vec3<f32>(0.0, 1.0, 0.0));
      }
    } else {
      n = n * inverseSqrt(n_len2);
    }

    // Strict union: only a strictly closer surface replaces the current best.
    if (d < best_sdf.w) {
      let pivot = rotation_reference(kind, prim, p, n);
      let v = prim.vel_lin.xyz + cross(prim.vel_ang_adh.xyz, p - pivot);
      best_sdf = vec4<f32>(n, d);
      best_vel = vec4<f32>(v, prim.vel_lin.w);
    }
  }

  // Ordinary (non-atomic) stores: each invocation owns exactly one cell.
  grid_obs_sdf[cell_idx] = best_sdf;
  grid_obs_vel[cell_idx] = best_vel;
}
