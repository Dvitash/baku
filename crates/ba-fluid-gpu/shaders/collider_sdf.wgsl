// collider_sdf.wgsl
// GPU narrow-band obstacle SDF + moving-collider velocity & wall-material ABI voxelization.
//
// Standalone WGSL 1.0 (portable across Vulkan / Metal / DX12).
// No vendor extensions, no #include, no 64-bit integers, no float atomics.
//
// For every voxel center p = origin + (i + 0.5) * dx in the fluid domain:
//   * exact signed distance (negative inside) to the UNION of analytic collider primitives
//   * outward unit normal n at the closest surface point
//   * rigid-body surface velocity v = v_lin + omega x (p - center)
//   * packed wall-material flags & overrides in obs_vel.w (bitcast<f32>(u32)):
//       bit 0      : has_wall (1 = collider wrote this cell)
//       bit 1      : sticky (1 = sticky wall, 0 = non-sticky)
//       bit 2      : has_adhesion_override (vel_lin.w >= 0)
//       bit 3      : has_friction_override (vel_ang_adh.w >= 0)
//       bits 4..16 : 13-bit adhesion override * 10.0  (0..819.1)
//       bits 17..29: 13-bit friction override * 100.0 (0..81.91)
//       bits 30..31: 0 (exponent <= 0x7F -> never NaN/Inf)
//
// Bindings:
//   0: ColliderParams (uniform)
//   1: GpuColliderPrim[] (read)
//   2: grid_obs_sdf vec4<f32>[] (normal.xyz, signed distance .w)
//   3: grid_obs_vel vec4<f32>[] (surface velocity.xyz, packed wall material .w)

struct GpuColliderPrim {
  kind_flags: vec4<u32>,   // kind, flags (bit0=sticky, bit1=moving), pad, pad
  p0: vec4<f32>,           // center / plane normal / capsule A ; .w = radius
  p1: vec4<f32>,           // box half-extents / capsule B ; .w = plane offset or cylinder half-height
  vel_lin: vec4<f32>,      // vx, vy, vz ; .w = adhesion override (< 0 = domain default)
  vel_ang_adh: vec4<f32>,  // wx, wy, wz ; .w = friction override (< 0 = domain default)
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

fn safe_normalize(v: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
  let len2 = dot(v, v);
  if (len2 < 1e-20) {
    return fallback;
  }
  return v * inverseSqrt(len2);
}

fn pack_wall_material(prim: GpuColliderPrim) -> f32 {
  var bits: u32 = 1u; // bit 0: valid collider
  if ((prim.kind_flags.y & 1u) != 0u) {
    bits = bits | 2u; // bit 1: sticky
  }
  let adh = prim.vel_lin.w;
  if (adh >= 0.0 && adh <= 1e6) {
    bits = bits | 4u;
    let q = u32(clamp(round(adh * 20.0), 0.0, 8191.0));
    bits = bits | ((q & 8191u) << 4u);
  }
  let fric = prim.vel_ang_adh.w;
  if (fric >= 0.0 && fric <= 1e6) {
    bits = bits | 8u;
    let q = u32(clamp(round(fric * 100.0), 0.0, 8191.0));
    bits = bits | ((q & 8191u) << 17u);
  }
  return bitcast<f32>(bits);
}

fn sdf_plane(p: vec3<f32>, prim: GpuColliderPrim) -> vec4<f32> {
  let n = safe_normalize(prim.p0.xyz, vec3<f32>(0.0, 1.0, 0.0));
  let d = dot(p, n) - prim.p1.w;
  return vec4<f32>(n, d);
}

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
    let sg = vec3<f32>(
      select(-1.0, 1.0, rel.x >= 0.0),
      select(-1.0, 1.0, rel.y >= 0.0),
      select(-1.0, 1.0, rel.z >= 0.0),
    );
    n = safe_normalize(outside * sg, vec3<f32>(0.0, 1.0, 0.0));
  } else {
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

fn sdf_sphere(p: vec3<f32>, prim: GpuColliderPrim) -> vec4<f32> {
  let c = prim.p0.xyz;
  let r = max(prim.p0.w, RADIUS_EPS);
  let rel = p - c;
  let dist = length(rel);
  let n = safe_normalize(rel, vec3<f32>(0.0, 1.0, 0.0));
  return vec4<f32>(n, dist - r);
}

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

  let radial_dir2 = select(
    vec2<f32>(1.0, 0.0),
    rel.xy / max(radial_len, RADIUS_EPS),
    radial_len > RADIUS_EPS,
  );
  let axial_sign = select(-1.0, 1.0, rel.z >= 0.0);

  var n: vec3<f32>;
  if (q.x > 0.0 && q.y > 0.0) {
    let comb = vec3<f32>(radial_dir2.x * q.x, radial_dir2.y * q.x, axial_sign * q.y);
    n = safe_normalize(comb, vec3<f32>(0.0, 0.0, 1.0));
  } else if (q.x > q.y) {
    n = vec3<f32>(radial_dir2.x, radial_dir2.y, 0.0);
  } else {
    n = vec3<f32>(0.0, 0.0, axial_sign);
  }
  return vec4<f32>(n, d);
}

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
    let d = sd.w;
    var n = sd.xyz;

    if (!(abs(d) <= 1e30)) {
      continue;
    }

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

    if (d < best_sdf.w) {
      let pivot = rotation_reference(kind, prim, p, n);
      let v = prim.vel_lin.xyz + cross(prim.vel_ang_adh.xyz, p - pivot);
      let mat_packed = pack_wall_material(prim);
      best_sdf = vec4<f32>(n, d);
      best_vel = vec4<f32>(v, mat_packed);
    }
  }

  grid_obs_sdf[cell_idx] = best_sdf;
  grid_obs_vel[cell_idx] = best_vel;
}