// whitewater.wgsl (V2 — MAC Staggered Grid Velocity Sampling)
// Standalone WGSL 1.0 compute shader: whitewater (spray / foam / bubble) step.

const FIXED_POINT_MASS_SCALE: f32 = 65536.0;
const FIXED_POINT_VEL_SCALE: f32 = 4096.0;

const WW_KIND_SPRAY: f32 = 0.5;
const WW_KIND_FOAM: f32 = 1.5;

const WW_F32_MAX: f32 = 3.402823e38;
const WW_U32_MAX_F: f32 = 4294967040.0;
const WW_RESTITUTION: f32 = 0.25;

struct GpuSimParams {
  grid_dims: vec4<u32>,
  domain_min_dx: vec4<f32>,
  domain_max_inv_dx: vec4<f32>,
  gravity_dt: vec4<f32>,
  fluid_phys: vec4<f32>,
  rheology: vec4<f32>,
  adhesion_a: vec4<f32>,
  adhesion_b: vec4<f32>,
  whitewater_cfg: vec4<f32>,
  force_field: vec4<f32>,
  bounds_flags: vec4<u32>,
  extra: vec4<f32>,
};

struct GpuWhitewater {
  pos_life: vec4<f32>,
  vel_kind: vec4<f32>,
  extra_meta: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: GpuSimParams;
@group(0) @binding(1) var<storage, read_write> whitewater: array<GpuWhitewater>;
@group(0) @binding(2) var<storage, read> grid_vel: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> grid_obs_sdf: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> counters: array<atomic<u32>>;

fn ww_is_finite(v: f32) -> bool {
  return (v == v) && (abs(v) < WW_F32_MAX);
}

fn ww_is_vec3_finite(v: vec3<f32>) -> bool {
  return ww_is_finite(v.x) && ww_is_finite(v.y) && ww_is_finite(v.z);
}

fn ww_cell_index(c: vec3<i32>, dims: vec3<u32>) -> u32 {
  let nx = max(dims.x, 1u);
  let ny = max(dims.y, 1u);
  let nz = max(dims.z, 1u);
  let cx = u32(clamp(c.x, 0, i32(nx) - 1));
  let cy = u32(clamp(c.y, 0, i32(ny) - 1));
  let cz = u32(clamp(c.z, 0, i32(nz) - 1));
  return cx + cy * nx + cz * nx * ny;
}

fn ww_face_index(x: u32, y: u32, z: u32, dims: vec3<u32>) -> u32 {
  let fx = dims.x + 1u;
  let fy = dims.y + 1u;
  return x + y * fx + z * fx * fy;
}

fn ww_bump_max_speed_fixed(speed: f32, scale: f32) {
  if (arrayLength(&counters) > 6u) {
    let fixed = u32(clamp(speed * scale, 0.0, WW_U32_MAX_F));
    atomicMax(&counters[6], fixed);
  }
}

@compute @workgroup_size(64)
fn step_whitewater(@builtin(global_invocation_id) gid: vec3<u32>) {
  let idx = gid.x;
  let requested = u32(clamp(params.whitewater_cfg.w, 0.0, WW_U32_MAX_F));
  let cap = min(requested, arrayLength(&whitewater));
  if (idx >= cap) {
    return;
  }

  var w = whitewater[idx];
  if (!(w.pos_life.w > 0.0)) {
    return;
  }

  let dt = params.gravity_dt.w;
  if (!(dt > 0.0) || !ww_is_finite(dt)) {
    return;
  }

  let life = w.pos_life.w - dt;
  if (!(life > 0.0)) {
    w.pos_life = vec4<f32>(w.pos_life.xyz, 0.0);
    w.vel_kind = vec4<f32>(vec3<f32>(0.0), w.vel_kind.w);
    whitewater[idx] = w;
    return;
  }

  let gravity = params.gravity_dt.xyz;
  let domain_min = params.domain_min_dx.xyz;
  let domain_max = params.domain_max_inv_dx.xyz;
  let dx = max(params.domain_min_dx.w, 1e-9);
  let inv_dx = select(1.0 / dx, params.domain_max_inv_dx.w, params.domain_max_inv_dx.w > 0.0);
  let dims = vec3<u32>(
    max(params.grid_dims.x, 1u),
    max(params.grid_dims.y, 1u),
    max(params.grid_dims.z, 1u),
  );

  var pos = w.pos_life.xyz;
  var vel = w.vel_kind.xyz;
  let kind = w.vel_kind.w;

  // Sample MAC face-averaged fluid velocity & cell density
  let cell0 = vec3<i32>(floor((pos - domain_min) * inv_dx));
  let cx = u32(clamp(cell0.x, 0, i32(dims.x) - 1));
  let cy = u32(clamp(cell0.y, 0, i32(dims.y) - 1));
  let cz = u32(clamp(cell0.z, 0, i32(dims.z) - 1));
  let f0 = ww_face_index(cx, cy, cz, dims);
  let fx1 = ww_face_index(cx + 1u, cy, cz, dims);
  let fy1 = ww_face_index(cx, cy + 1u, cz, dims);
  let fz1 = ww_face_index(cx, cy, cz + 1u, dims);
  let gv_len = arrayLength(&grid_vel);
  var fluid_vel = vec3<f32>(0.0);
  var fluid_den = 0.0;
  if (f0 < gv_len && fx1 < gv_len && fy1 < gv_len && fz1 < gv_len) {
    let g0 = grid_vel[f0];
    fluid_vel = vec3<f32>(
      0.5 * (g0.x + grid_vel[fx1].x),
      0.5 * (g0.y + grid_vel[fy1].y),
      0.5 * (g0.z + grid_vel[fz1].z),
    );
    fluid_den = clamp(g0.w, 0.0, 1.0);
  }

  if (kind < WW_KIND_SPRAY) {
    vel += gravity * dt;
    let air_drag = max(params.whitewater_cfg.z, 0.0);
    vel *= exp(-air_drag * dt);
    vel += params.force_field.xyz * dt;
  } else if (kind < WW_KIND_FOAM) {
    let blend = clamp(dt * 6.0 * max(fluid_den, 0.25), 0.0, 1.0);
    vel = mix(vel, fluid_vel, blend);
    vel += gravity * (0.3 * dt);
  } else {
    vel += (-0.6 * gravity) * dt;
    vel = mix(vel, fluid_vel, clamp(dt * 4.0, 0.0, 1.0));
  }

  if (!ww_is_vec3_finite(vel)) {
    vel = vec3<f32>(0.0);
  }

  let fp_scale = params.extra.w;
  let vel_scale = select(FIXED_POINT_VEL_SCALE, fp_scale, fp_scale > 0.0);
  let max_speed = max(params.rheology.w, 0.0);
  let speed = length(vel);
  var clamped_speed = speed;
  if (speed > max_speed && speed > 1e-20) {
    vel *= max_speed / speed;
    clamped_speed = max_speed;
  }
  ww_bump_max_speed_fixed(clamped_speed, vel_scale);

  pos += vel * dt;
  if (!ww_is_vec3_finite(pos)) {
    w.pos_life = vec4<f32>(w.pos_life.xyz, 0.0);
    w.vel_kind = vec4<f32>(vec3<f32>(0.0), kind);
    whitewater[idx] = w;
    return;
  }

  let cell1 = vec3<i32>(floor((pos - domain_min) * inv_dx));
  let sdf_idx = ww_cell_index(cell1, dims);
  if (sdf_idx < arrayLength(&grid_obs_sdf)) {
    let s = grid_obs_sdf[sdf_idx];
    let d = s.w;
    let raw_n = s.xyz;
    let n_len = length(raw_n);
    let normal = select(vec3<f32>(0.0, 1.0, 0.0), raw_n / max(n_len, 1e-6), n_len > 1e-6);

    let margin = 0.1 * dx;
    if (d < margin) {
      pos += normal * (margin - d);
      let sticky = params.adhesion_a.x > 0.0;
      let vn = dot(vel, normal);
      if (sticky) {
        let fric = clamp(params.adhesion_a.z * dt, 0.0, 1.0);
        vel *= (1.0 - fric);
        if (vn < 0.0) {
          vel -= normal * vn;
        }
      } else if (vn < 0.0) {
        vel -= normal * ((1.0 + WW_RESTITUTION) * vn);
      }
    }
  }

  if (!ww_is_vec3_finite(pos) || !ww_is_vec3_finite(vel) ||
      pos.x < domain_min.x || pos.y < domain_min.y || pos.z < domain_min.z ||
      pos.x > domain_max.x || pos.y > domain_max.y || pos.z > domain_max.z) {
    w.pos_life = vec4<f32>(pos, 0.0);
    w.vel_kind = vec4<f32>(vel, kind);
    whitewater[idx] = w;
    return;
  }

  w.pos_life = vec4<f32>(pos, life);
  w.vel_kind = vec4<f32>(vel, kind);
  whitewater[idx] = w;
}