// =============================================================================
// liquid_g2p.wgsl (V2 — Adjoint Staggered MAC APIC/FLIP Gather, Substep-Invariant
// Time-Rate Wall Adhesion, Per-Collider Sticky ABI, Distinct Stuck Count)
//
// Standalone portable WGSL 1.0 compute shader (Vulkan / Metal / DX12).
// =============================================================================

struct GpuParticle {
  pos_mass: vec4<f32>,
  vel_vol:  vec4<f32>,
  c0_wet:   vec4<f32>,
  c1_age:   vec4<f32>,
  c2_flags: vec4<f32>,
};

struct GpuWhitewater {
  pos_life: vec4<f32>,
  vel_kind: vec4<f32>,
  extra_meta: vec4<f32>,
};

struct GpuSimParams {
  grid_dims:         vec4<u32>,   // nx, ny, nz, particle_count
  domain_min_dx:     vec4<f32>,   // min_x, min_y, min_z, dx
  domain_max_inv_dx: vec4<f32>,   // max_x, max_y, max_z, inv_dx
  gravity_dt:        vec4<f32>,   // gx, gy, gz, dt
  fluid_phys:        vec4<f32>,   // rest_density, bulk_modulus, viscosity, surface_tension
  rheology:          vec4<f32>,   // shear_thinning_n, yield_stress, flip_ratio, max_speed
  adhesion_a:        vec4<f32>,   // adhesion_strength, contact_angle_cos, wall_friction, detach_velocity
  adhesion_b:        vec4<f32>,   // rivulet_aniso, band_voxels, pin_noise, kinetic_friction_ratio
  whitewater_cfg:    vec4<f32>,   // emit_vel_thresh, emit_crest_thresh, air_drag, max_whitewater_f32
  force_field:       vec4<f32>,   // wind_x, wind_y, wind_z, vortex_strength
  bounds_flags:      vec4<u32>,   // boundary_mask, substep_index | (is_last<<16), frame_index, max_particles
  extra:             vec4<f32>,   // time_s, sor_omega, adhesion_yield_stress, fixed_point_scale
};

@group(0) @binding(0) var<uniform> params: GpuSimParams;
@group(0) @binding(1) var<storage, read_write> particles: array<GpuParticle>;
@group(0) @binding(2) var<storage, read> grid_vel: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> grid_vel_prev: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> grid_obs_sdf: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> grid_obs_vel: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> whitewater: array<GpuWhitewater>;
@group(0) @binding(7) var<storage, read_write> counters: array<atomic<u32>>;

fn finite_f32(x: f32) -> bool {
  return (x == x) && (abs(x) < 3.0e38);
}

fn finite_v3(v: vec3<f32>) -> bool {
  return finite_f32(v.x) && finite_f32(v.y) && finite_f32(v.z);
}

fn finite_v4(v: vec4<f32>) -> bool {
  return finite_f32(v.x) && finite_f32(v.y) && finite_f32(v.z) && finite_f32(v.w);
}

fn grid_inv_dx() -> f32 {
  let dx = max(params.domain_min_dx.w, 1.0e-9);
  let stored = params.domain_max_inv_dx.w;
  return select(1.0 / dx, stored, stored > 0.0);
}

fn world_to_grid(pos: vec3<f32>) -> vec3<f32> {
  return (pos - params.domain_min_dx.xyz) * grid_inv_dx();
}

fn cell_index_clamped(x: i32, y: i32, z: i32) -> u32 {
  let nx = max(i32(params.grid_dims.x), 1);
  let ny = max(i32(params.grid_dims.y), 1);
  let nz = max(i32(params.grid_dims.z), 1);
  let cx = u32(clamp(x, 0, nx - 1));
  let cy = u32(clamp(y, 0, ny - 1));
  let cz = u32(clamp(z, 0, nz - 1));
  return cx + cy * u32(nx) + cz * u32(nx) * u32(ny);
}

fn face_index_clamped(x: i32, y: i32, z: i32) -> u32 {
  let fx = max(i32(params.grid_dims.x) + 1, 2);
  let fy = max(i32(params.grid_dims.y) + 1, 2);
  let fz = max(i32(params.grid_dims.z) + 1, 2);
  let cx = u32(clamp(x, 0, fx - 1));
  let cy = u32(clamp(y, 0, fy - 1));
  let cz = u32(clamp(z, 0, fz - 1));
  return cx + cy * u32(fx) + cz * u32(fx) * u32(fy);
}

fn bspline_weights(t: f32) -> vec3<f32> {
  let u = clamp(t, 0.5, 1.5);
  let d0 = 1.5 - u;
  let d1 = u - 1.0;
  let d2 = u - 0.5;
  return vec3<f32>(max(0.5 * d0 * d0, 0.0), max(0.75 - d1 * d1, 0.0), max(0.5 * d2 * d2, 0.0));
}

fn hash_u32(v: u32) -> u32 {
  var x = v;
  x = x ^ (x >> 16u);
  x = x * 2146121005u;
  x = x ^ (x >> 15u);
  x = x * 2221713035u;
  x = x ^ (x >> 16u);
  return x;
}

struct WallMat {
  sticky: bool,
  adhesion: f32,
  friction: f32,
};

fn decode_wall_mat(packed_f: f32, dom_adh: f32, dom_fric: f32) -> WallMat {
  let bits = bitcast<u32>(packed_f);
  let has_wall = (bits & 1u) != 0u;
  var wm: WallMat;
  if (!has_wall) {
    wm.sticky = dom_adh > 0.0;
    wm.adhesion = dom_adh;
    wm.friction = dom_fric;
    return wm;
  }
  let sticky = (bits & 2u) != 0u;
  let has_adh = (bits & 4u) != 0u;
  let has_fric = (bits & 8u) != 0u;
  let adh_q = f32((bits >> 4u) & 8191u) * 0.05;
  let fric_q = f32((bits >> 17u) & 8191u) * 0.01;

  wm.sticky = sticky || (has_adh && adh_q > 0.0);
  if (has_adh) {
    wm.adhesion = adh_q;
  } else if (sticky) {
    wm.adhesion = dom_adh;
  } else {
    wm.adhesion = 0.0;
  }
  wm.friction = select(dom_fric, fric_q, has_fric);
  return wm;
}

fn sample_sdf_gp(gp_in: vec3<f32>) -> f32 {
  var gp = select(vec3<f32>(0.0), gp_in, finite_v3(gp_in));
  gp = clamp(gp, vec3<f32>(-1.0e6), vec3<f32>(1.0e6));
  let f = floor(gp);
  let t = clamp(gp - f, vec3<f32>(0.0), vec3<f32>(1.0));
  let b = vec3<i32>(f);

  let c000 = grid_obs_sdf[cell_index_clamped(b.x,     b.y,     b.z)].w;
  let c100 = grid_obs_sdf[cell_index_clamped(b.x + 1, b.y,     b.z)].w;
  let c010 = grid_obs_sdf[cell_index_clamped(b.x,     b.y + 1, b.z)].w;
  let c110 = grid_obs_sdf[cell_index_clamped(b.x + 1, b.y + 1, b.z)].w;
  let c001 = grid_obs_sdf[cell_index_clamped(b.x,     b.y,     b.z + 1)].w;
  let c101 = grid_obs_sdf[cell_index_clamped(b.x + 1, b.y,     b.z + 1)].w;
  let c011 = grid_obs_sdf[cell_index_clamped(b.x,     b.y + 1, b.z + 1)].w;
  let c111 = grid_obs_sdf[cell_index_clamped(b.x + 1, b.y + 1, b.z + 1)].w;

  let c00 = mix(c000, c100, t.x);
  let c10 = mix(c010, c110, t.x);
  let c01 = mix(c001, c101, t.x);
  let c11 = mix(c011, c111, t.x);
  return mix(mix(c00, c10, t.y), mix(c01, c11, t.y), t.z);
}

fn sample_sdf_world(pos: vec3<f32>) -> f32 {
  return sample_sdf_gp(world_to_grid(pos) - vec3<f32>(0.5));
}

fn sample_obsvel_world(pos: vec3<f32>) -> vec3<f32> {
  var gp = world_to_grid(pos) - vec3<f32>(0.5);
  gp = select(vec3<f32>(0.0), gp, finite_v3(gp));
  gp = clamp(gp, vec3<f32>(-1.0e6), vec3<f32>(1.0e6));
  let f = floor(gp);
  let t = clamp(gp - f, vec3<f32>(0.0), vec3<f32>(1.0));
  let b = vec3<i32>(f);

  let c000 = grid_obs_vel[cell_index_clamped(b.x,     b.y,     b.z)].xyz;
  let c100 = grid_obs_vel[cell_index_clamped(b.x + 1, b.y,     b.z)].xyz;
  let c010 = grid_obs_vel[cell_index_clamped(b.x,     b.y + 1, b.z)].xyz;
  let c110 = grid_obs_vel[cell_index_clamped(b.x + 1, b.y + 1, b.z)].xyz;
  let c001 = grid_obs_vel[cell_index_clamped(b.x,     b.y,     b.z + 1)].xyz;
  let c101 = grid_obs_vel[cell_index_clamped(b.x + 1, b.y,     b.z + 1)].xyz;
  let c011 = grid_obs_vel[cell_index_clamped(b.x,     b.y + 1, b.z + 1)].xyz;
  let c111 = grid_obs_vel[cell_index_clamped(b.x + 1, b.y + 1, b.z + 1)].xyz;

  let c00 = mix(c000, c100, t.x);
  let c10 = mix(c010, c110, t.x);
  let c01 = mix(c001, c101, t.x);
  let c11 = mix(c011, c111, t.x);
  return mix(mix(c00, c10, t.y), mix(c01, c11, t.y), t.z);
}

// Nearest-cell fetch for packed wall-material bits (never interpolated!).
fn sample_wall_mat_world(pos: vec3<f32>, dom_adh: f32, dom_fric: f32) -> WallMat {
  let gp = world_to_grid(pos);
  let ci = cell_index_clamped(i32(floor(gp.x)), i32(floor(gp.y)), i32(floor(gp.z)));
  return decode_wall_mat(grid_obs_vel[ci].w, dom_adh, dom_fric);
}

fn sdf_normal_world(pos: vec3<f32>) -> vec3<f32> {
  let e = max(params.domain_min_dx.w, 1.0e-6);
  let gx = sample_sdf_world(pos + vec3<f32>(e, 0.0, 0.0)) - sample_sdf_world(pos - vec3<f32>(e, 0.0, 0.0));
  let gy = sample_sdf_world(pos + vec3<f32>(0.0, e, 0.0)) - sample_sdf_world(pos - vec3<f32>(0.0, e, 0.0));
  let gz = sample_sdf_world(pos + vec3<f32>(0.0, 0.0, e)) - sample_sdf_world(pos - vec3<f32>(0.0, 0.0, e));
  let g = vec3<f32>(gx, gy, gz);
  let gl = length(g);
  return select(vec3<f32>(0.0, 1.0, 0.0), g / max(gl, 1.0e-9), gl > 1.0e-9);
}

@compute @workgroup_size(128)
fn g2p_advect(@builtin(global_invocation_id) gid: vec3<u32>) {
  let pid = gid.x;
  let nx = i32(params.grid_dims.x);
  let ny = i32(params.grid_dims.y);
  let nz = i32(params.grid_dims.z);
  if (nx < 2 || ny < 2 || nz < 2) {
    return;
  }

  let particle_count = min(params.grid_dims.w, u32(arrayLength(&particles)));
  if (pid >= particle_count) {
    return;
  }

  var p = particles[pid];
  let flags_in = bitcast<u32>(p.c2_flags.w);
  if ((flags_in & 1u) == 0u) {
    return;
  }
  var flags = flags_in;

  let dx = max(params.domain_min_dx.w, 1.0e-9);
  let inv_dx = grid_inv_dx();
  let dt = max(params.gravity_dt.w, 0.0);
  let domain_min = params.domain_min_dx.xyz;
  let domain_max = params.domain_max_inv_dx.xyz;

  var pos = select(0.5 * (domain_min + domain_max), p.pos_mass.xyz, finite_v3(p.pos_mass.xyz));
  var vel = select(vec3<f32>(0.0), p.vel_vol.xyz, finite_v3(p.vel_vol.xyz));

  // ---- Adjoint Staggered MAC 3x3x3 B-spline Gather ----
  let rel = world_to_grid(pos);

  let dims_c = vec3<f32>(f32(nx), f32(ny), f32(nz));
  let gp_c = clamp(rel - vec3<f32>(0.5), vec3<f32>(0.0), dims_c - vec3<f32>(1.0));
  let max_base_c = max(dims_c - vec3<f32>(3.0), vec3<f32>(0.0));
  let base_cf = clamp(floor(gp_c - vec3<f32>(0.5)), vec3<f32>(0.0), max_base_c);
  let base_c = vec3<i32>(base_cf);
  let frac_c = clamp(gp_c - base_cf, vec3<f32>(0.5), vec3<f32>(1.4999999));
  let wxc = bspline_weights(frac_c.x);
  let wyc = bspline_weights(frac_c.y);
  let wzc = bspline_weights(frac_c.z);

  let dims_f = vec3<f32>(f32(nx + 1), f32(ny + 1), f32(nz + 1));
  let gp_f = clamp(rel, vec3<f32>(0.0), dims_f - vec3<f32>(1.0));
  let max_base_f = max(dims_f - vec3<f32>(3.0), vec3<f32>(0.0));
  let base_ff = clamp(floor(gp_f - vec3<f32>(0.5)), vec3<f32>(0.0), max_base_f);
  let base_f = vec3<i32>(base_ff);
  let frac_f = clamp(gp_f - base_ff, vec3<f32>(0.5), vec3<f32>(1.4999999));
  let wxf = bspline_weights(frac_f.x);
  let wyf = bspline_weights(frac_f.y);
  let wzf = bspline_weights(frac_f.z);

  // Gather U-faces -> v_pic.x, v_prev.x, c_row0
  var up = 0.0; var up0 = 0.0; var wu_sum = 0.0; var c_row0 = vec3<f32>(0.0);
  for (var kz: i32 = 0; kz < 3; kz = kz + 1) {
    for (var ky: i32 = 0; ky < 3; ky = ky + 1) {
      for (var kx: i32 = 0; kx < 3; kx = kx + 1) {
        let w = wxf[kx] * wyc[ky] * wzc[kz];
        if (w <= 1e-9) { continue; }
        let fi = face_index_clamped(base_f.x + kx, base_c.y + ky, base_c.z + kz);
        let vp4 = grid_vel_prev[fi];
        if ((bitcast<u32>(vp4.w) & 1u) == 0u) { continue; }
        let ug = grid_vel[fi].x;
        let u0 = vp4.x;
        if (!finite_f32(ug) || !finite_f32(u0)) { continue; }
        let dpos = vec3<f32>(f32(kx) - frac_f.x, f32(ky) - frac_c.y, f32(kz) - frac_c.z) * dx;
        up = up + w * ug;
        up0 = up0 + w * u0;
        c_row0 = c_row0 + (w * ug) * dpos;
        wu_sum = wu_sum + w;
      }
    }
  }

  // Gather V-faces -> v_pic.y, v_prev.y, c_row1
  var vp_y = 0.0; var vp0_y = 0.0; var wv_sum = 0.0; var c_row1 = vec3<f32>(0.0);
  for (var kz: i32 = 0; kz < 3; kz = kz + 1) {
    for (var ky: i32 = 0; ky < 3; ky = ky + 1) {
      for (var kx: i32 = 0; kx < 3; kx = kx + 1) {
        let w = wxc[kx] * wyf[ky] * wzc[kz];
        if (w <= 1e-9) { continue; }
        let fi = face_index_clamped(base_c.x + kx, base_f.y + ky, base_c.z + kz);
        let vp4 = grid_vel_prev[fi];
        if ((bitcast<u32>(vp4.w) & 2u) == 0u) { continue; }
        let vg = grid_vel[fi].y;
        let v0 = vp4.y;
        if (!finite_f32(vg) || !finite_f32(v0)) { continue; }
        let dpos = vec3<f32>(f32(kx) - frac_c.x, f32(ky) - frac_f.y, f32(kz) - frac_c.z) * dx;
        vp_y = vp_y + w * vg;
        vp0_y = vp0_y + w * v0;
        c_row1 = c_row1 + (w * vg) * dpos;
        wv_sum = wv_sum + w;
      }
    }
  }

  // Gather W-faces -> v_pic.z, v_prev.z, c_row2
  var wp = 0.0; var wp0 = 0.0; var ww_sum = 0.0; var c_row2 = vec3<f32>(0.0);
  for (var kz: i32 = 0; kz < 3; kz = kz + 1) {
    for (var ky: i32 = 0; ky < 3; ky = ky + 1) {
      for (var kx: i32 = 0; kx < 3; kx = kx + 1) {
        let w = wxc[kx] * wyc[ky] * wzf[kz];
        if (w <= 1e-9) { continue; }
        let fi = face_index_clamped(base_c.x + kx, base_c.y + ky, base_f.z + kz);
        let vp4 = grid_vel_prev[fi];
        if ((bitcast<u32>(vp4.w) & 4u) == 0u) { continue; }
        let wg = grid_vel[fi].z;
        let w0 = vp4.z;
        if (!finite_f32(wg) || !finite_f32(w0)) { continue; }
        let dpos = vec3<f32>(f32(kx) - frac_c.x, f32(ky) - frac_c.y, f32(kz) - frac_f.z) * dx;
        wp = wp + w * wg;
        wp0 = wp0 + w * w0;
        c_row2 = c_row2 + (w * wg) * dpos;
        ww_sum = ww_sum + w;
      }
    }
  }

  let apic_scale = 4.0 * inv_dx * inv_dx;
  let v_pic = vec3<f32>(
    select(vel.x, up / max(wu_sum, 1e-8), wu_sum > 1e-8),
    select(vel.y, vp_y / max(wv_sum, 1e-8), wv_sum > 1e-8),
    select(vel.z, wp / max(ww_sum, 1e-8), ww_sum > 1e-8),
  );
  let v_prev = vec3<f32>(
    select(vel.x, up0 / max(wu_sum, 1e-8), wu_sum > 1e-8),
    select(vel.y, vp0_y / max(wv_sum, 1e-8), wv_sum > 1e-8),
    select(vel.z, wp0 / max(ww_sum, 1e-8), ww_sum > 1e-8),
  );
  c_row0 = select(vec3<f32>(0.0), c_row0 * (apic_scale / max(wu_sum, 1e-8)), wu_sum > 0.5);
  c_row1 = select(vec3<f32>(0.0), c_row1 * (apic_scale / max(wv_sum, 1e-8)), wv_sum > 0.5);
  c_row2 = select(vec3<f32>(0.0), c_row2 * (apic_scale / max(ww_sum, 1e-8)), ww_sum > 0.5);

  // ---- APIC / FLIP Blend ----
  let flip = clamp(params.rheology.z, 0.0, 0.95);
  let v_flip = vel + (v_pic - v_prev);
  var v_new = mix(v_pic, v_flip, flip);
  if (!finite_v3(v_new)) {
    v_new = vec3<f32>(0.0);
  }

  let max_speed = max(params.rheology.w, 0.0);
  if (max_speed > 1.0e-6) {
    let spd = length(v_new);
    v_new = select(v_new, v_new * (max_speed / max(spd, 1.0e-9)), spd > max_speed);
  }

  // ---- Substep-Invariant Time-Rate Wall Adhesion & Per-Collider Sticky ABI ----
  let sdf_now = sample_sdf_world(pos);
  let obs_vel_now = sample_obsvel_world(pos);
  let dom_adh = max(params.adhesion_a.x, 0.0);
  let dom_fric = clamp(params.adhesion_a.z, 0.0, 100.0);
  let wm = sample_wall_mat_world(pos, dom_adh, dom_fric);

  var wetness = clamp(p.c0_wet.w, 0.0, 1.0);
  let detach_vel = max(params.adhesion_a.w, 0.0);
  let adhesion_band = max(params.adhesion_b.y, 0.0) * dx;
  var stuck = false;

  if (wm.sticky && wm.adhesion > 1.0e-6 && adhesion_band > 1.0e-9 && sdf_now < adhesion_band) {
    let band_t = clamp(1.0 - max(sdf_now, 0.0) / adhesion_band, 0.0, 1.0);
    let n_wall = sdf_normal_world(pos);
    let v_rel = v_new - obs_vel_now;
    let vn = dot(v_rel, n_wall);
    let vt = v_rel - n_wall * vn;

    // Continuous time-rate viscous wall drag: exp(-k * dt) -> invariant to substep count!
    let k_drag = (1.5 + 4.0 * wm.friction) * min(wm.adhesion * 0.12, 6.0) * band_t;
    let drag_factor = exp(-k_drag * dt);
    v_new = v_new - vt * (1.0 - drag_factor);

    // Normal grip below detach_vel (time-rate exponential)
    let k_norm = min(wm.adhesion * 0.5, 25.0) * band_t;
    let norm_hold = 1.0 - exp(-k_norm * dt);
    if (vn < 0.0) {
      v_new = v_new - n_wall * vn * norm_hold;
    } else if (detach_vel > 1.0e-5 && vn < detach_vel) {
      let hold = norm_hold * exp(-vn / detach_vel);
      v_new = v_new - n_wall * vn * hold;
    }

    // Time-rate wetting accumulation
    wetness = clamp(wetness + (4.0 * band_t) * dt, 0.0, 1.0);

    if (length(v_new - obs_vel_now) < detach_vel) {
      let stick_hold = 1.0 - exp(-min(wm.adhesion * 0.6, 30.0) * band_t * dt);
      v_new = mix(v_new, obs_vel_now, stick_hold);
      stuck = true;
    }
  } else {
    wetness = clamp(wetness * exp(-0.8 * dt), 0.0, 1.0);
  }

  // Count distinct stuck particles on the final substep of the frame (bit 16 of bounds_flags.y)
  let is_last_substep = (params.bounds_flags.y & 65536u) != 0u;
  if (stuck && is_last_substep) {
    atomicAdd(&counters[7], 1u);
  }

  // ---- Two Swept Half-Step Advections with Exact Wall Skin ----
  var new_pos = pos;
  let half_dt = 0.5 * dt;
  let skin = 0.15 * dx;
  let fric_rate = clamp(wm.friction, 0.0, 10.0);

  for (var step: i32 = 0; step < 2; step = step + 1) {
    if (half_dt <= 0.0) { break; }
    new_pos = new_pos + v_new * half_dt;

    let s = sample_sdf_world(new_pos);
    if (s < skin) {
      let n = sdf_normal_world(new_pos);
      new_pos = new_pos + n * (skin - s);

      let wv = sample_obsvel_world(new_pos);
      let v_rel = v_new - wv;
      let vn = dot(v_rel, n);
      if (vn < 0.0) {
        v_new = v_new - n * vn;
      }
      let v_rel2 = v_new - wv;
      let vt = v_rel2 - n * dot(v_rel2, n);
      let slip_decay = exp(-fric_rate * 8.0 * half_dt);
      v_new = v_new - vt * (1.0 - slip_decay);
    }

    if (!finite_v3(new_pos)) { new_pos = pos; break; }
    if (!finite_v3(v_new)) { v_new = vec3<f32>(0.0); }
  }

  let sdf_post = sample_sdf_world(new_pos);
  if (finite_f32(sdf_post) && sdf_post < skin) {
    let n_post = sdf_normal_world(new_pos);
    let pushed = new_pos + n_post * (skin - sdf_post);
    new_pos = select(new_pos, pushed, finite_v3(pushed));
  }

  // ---- Domain Face Handling (6 Independent Bits) ----
  let margin = 1.5 * dx;
  let inside_min = domain_min + vec3<f32>(margin);
  let inside_max = domain_max - vec3<f32>(margin);
  let mask = params.bounds_flags.x;
  var deactivate = false;

  if ((mask & 1u) != 0u) {
    if (new_pos.x < inside_min.x) { new_pos.x = inside_min.x; v_new.x = max(v_new.x, 0.0); }
  } else if (!(new_pos.x > domain_min.x - dx)) { deactivate = true; }
  if ((mask & 2u) != 0u) {
    if (new_pos.x > inside_max.x) { new_pos.x = inside_max.x; v_new.x = min(v_new.x, 0.0); }
  } else if (!(new_pos.x < domain_max.x + dx)) { deactivate = true; }

  if ((mask & 4u) != 0u) {
    if (new_pos.y < inside_min.y) { new_pos.y = inside_min.y; v_new.y = max(v_new.y, 0.0); }
  } else if (!(new_pos.y > domain_min.y - dx)) { deactivate = true; }
  if ((mask & 8u) != 0u) {
    if (new_pos.y > inside_max.y) { new_pos.y = inside_max.y; v_new.y = min(v_new.y, 0.0); }
  } else if (!(new_pos.y < domain_max.y + dx)) { deactivate = true; }

  if ((mask & 16u) != 0u) {
    if (new_pos.z < inside_min.z) { new_pos.z = inside_min.z; v_new.z = max(v_new.z, 0.0); }
  } else if (!(new_pos.z > domain_min.z - dx)) { deactivate = true; }
  if ((mask & 32u) != 0u) {
    if (new_pos.z > inside_max.z) { new_pos.z = inside_max.z; v_new.z = min(v_new.z, 0.0); }
  } else if (!(new_pos.z < domain_max.z + dx)) { deactivate = true; }

  if (!finite_v3(new_pos)) { new_pos = pos; }
  if (!finite_v3(v_new)) { v_new = vec3<f32>(0.0); }
  if (!finite_f32(dt)) { deactivate = true; }

  if (max_speed > 1.0e-6) {
    let spd_final = length(v_new);
    v_new = select(v_new, v_new * (max_speed / max(spd_final, 1.0e-9)), spd_final > max_speed);
  }

  let speed_fixed = u32(clamp(length(v_new) * 4096.0, 0.0, 1.0e8));
  atomicMax(&counters[6], speed_fixed);

  // ---- Secondary Whitewater ----
  let ww_cap_f = params.whitewater_cfg.w;
  if (ww_cap_f > 0.0) {
    let cap = min(u32(clamp(ww_cap_f, 0.0, 1.0e9)), arrayLength(&whitewater));
    if (cap > 0u) {
      let emit_vel = max(params.whitewater_cfg.x, 0.0);
      let crest_vel = max(params.whitewater_cfg.y, 0.0);
      let spd_w = length(v_new);
      let surf_d = sample_sdf_world(new_pos);
      let near_surface = abs(surf_d) < 3.0 * dx;
      let c_frob = sqrt(max(dot(c_row0, c_row0) + dot(c_row1, c_row1) + dot(c_row2, c_row2), 0.0));
      let grad_speed = c_frob * dx * 0.25;
      let dv_grid = length(v_pic - v_prev);
      let high_diff = (grad_speed > max(crest_vel, 1.0e-6)) || (dv_grid > max(crest_vel, 1.0e-6));

      let seed = hash_u32(pid * 747796405u + params.bounds_flags.z * 2891336453u + (params.bounds_flags.y & 65535u) * 277803737u);
      if (spd_w > emit_vel && (near_surface || high_diff) && ((seed & 1u) == 0u) && spd_w > 1.0e-4) {
        let is_foam = (spd_w < emit_vel * 1.45) && (crest_vel > 0.0) && (wetness > 0.1 || near_surface);
        let slot = atomicAdd(&counters[3], 1u);
        if (slot < cap) {
          let jx = f32(seed & 255u) * (1.0 / 255.0) - 0.5;
          let jy = f32((seed >> 8u) & 255u) * (1.0 / 255.0) - 0.5;
          let jz = f32((seed >> 16u) & 255u) * (1.0 / 255.0) - 0.5;
          let jitter = vec3<f32>(jx, jy, jz);
          let ww_life = select(1.8f, 0.9f, is_foam);
          var ww: GpuWhitewater;
          ww.pos_life = vec4<f32>(new_pos + jitter * (0.5 * dx), ww_life);
          ww.vel_kind = vec4<f32>(v_new * 0.9 + jitter * (0.15 * spd_w), select(0.0f, 1.0f, is_foam));
          ww.extra_meta = vec4<f32>(max(dx * 0.6, 1.0e-4), ww_life, select(0.0f, 1.0f, is_foam), f32(seed & 1023u) * (1.0 / 1023.0));
          whitewater[slot] = ww;
        } else {
          atomicMin(&counters[3], cap);
          atomicOr(&counters[5], 2u);
        }
      }
    }
  }

  flags = select(flags & ~2u, flags | 2u, stuck);
  if (deactivate) {
    flags = flags & ~1u;
  }

  let c_lim = vec3<f32>(200.0);
  p.pos_mass = vec4<f32>(new_pos, p.pos_mass.w);
  p.vel_vol = vec4<f32>(v_new, p.vel_vol.w);
  p.c0_wet = vec4<f32>(clamp(c_row0, -c_lim, c_lim), clamp(wetness, 0.0, 1.0));
  p.c1_age = vec4<f32>(clamp(c_row1, -c_lim, c_lim), max(p.c1_age.w, 0.0) + dt);
  p.c2_flags = vec4<f32>(clamp(c_row2, -c_lim, c_lim), bitcast<f32>(flags));
  particles[pid] = p;
}