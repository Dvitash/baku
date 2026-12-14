// =============================================================================
// liquid_p2g.wgsl (V2 — True Staggered MAC APIC P2G, Half-Voxel Wall Aligned)
//
// Standalone WGSL 1.0 compute shader (Vulkan / Metal / DX12 portable).
// No vendor extensions, no 64-bit integers, no float atomics, no includes.
//
// Entry points:
//   clear_grid   @workgroup_size(128) - zeroes the MAC fixed-point grid (8 lanes/face-cell).
//   p2g_scatter  @workgroup_size(128) - scatters active particles onto:
//     * cell-centered mass at (i+0.5, j+0.5, k+0.5), EXCLUDING solid cells (0% wall dump!)
//     * MAC U-faces at (i, j+0.5, k+0.5)
//     * MAC V-faces at (i+0.5, j, k+0.5)
//     * MAC W-faces at (i+0.5, j+0.5, k)
//
// Face grid dimensions: fx = nx + 1, fy = ny + 1, fz = nz + 1
// Face index: fidx(x, y, z) = x + y * fx + z * fx * fy
// Fixed-point layout (8 atomic<i32> lanes per face-cell):
//   [fidx*8 + 0] U-face momentum * P2G_VEL_SCALE
//   [fidx*8 + 1] U-face mass     * P2G_MASS_SCALE
//   [fidx*8 + 2] V-face momentum * P2G_VEL_SCALE
//   [fidx*8 + 3] V-face mass     * P2G_MASS_SCALE
//   [fidx*8 + 4] W-face momentum * P2G_VEL_SCALE
//   [fidx*8 + 5] W-face mass     * P2G_MASS_SCALE
//   [fidx*8 + 6] cell mass       * P2G_MASS_SCALE
//   [fidx*8 + 7] cell volume     * P2G_MASS_SCALE
// =============================================================================

const P2G_MASS_SCALE: f32 = 65536.0;
const P2G_VEL_SCALE: f32  = 16384.0;

const MOMENTUM_FIXED_LIMIT: f32 = 40000000.0;
const MASS_FIXED_LIMIT: f32     = 40000000.0;

struct GpuParticle {
  pos_mass: vec4<f32>,   // xyz = world position, w = mass
  vel_vol:  vec4<f32>,   // xyz = velocity,       w = rest volume
  c0_wet:   vec4<f32>,   // xyz = affine C row 0, w = wetness
  c1_age:   vec4<f32>,   // xyz = affine C row 1, w = age
  c2_flags: vec4<f32>,   // xyz = affine C row 2, w = bitcast<u32> flags (bit 0 = active)
};

struct GpuSimParams {
  grid_dims:          vec4<u32>,  // nx, ny, nz, particle_count
  domain_min_dx:      vec4<f32>,  // min_x, min_y, min_z, dx
  domain_max_inv_dx:  vec4<f32>,  // max_x, max_y, max_z, inv_dx
  gravity_dt:         vec4<f32>,  // gx, gy, gz, dt
  fluid_phys:         vec4<f32>,  // rest_density, bulk_modulus, viscosity, surface_tension
  rheology:           vec4<f32>,  // shear_thinning_n, yield_stress, flip_ratio, max_speed
  adhesion_a:         vec4<f32>,  // adhesion_strength, contact_angle_cos, wall_friction, detach_velocity
  adhesion_b:         vec4<f32>,  // rivulet_aniso, band_voxels, pin_noise, kinetic_friction_ratio
  whitewater_cfg:     vec4<f32>,  // emit_vel_thresh, emit_crest_thresh, air_drag, max_whitewater_f32
  force_field:        vec4<f32>,  // wind_x, wind_y, wind_z, vortex_strength
  bounds_flags:       vec4<u32>,  // boundary_mask, substep_index, frame_index, max_particles
  extra:              vec4<f32>,  // time_s, sor_omega, adhesion_yield_stress, fixed_point_scale
};

@group(0) @binding(0) var<uniform> params: GpuSimParams;
@group(0) @binding(1) var<storage, read> particles: array<GpuParticle>;
@group(0) @binding(2) var<storage, read_write> grid_fixed: array<atomic<i32>>;
@group(0) @binding(3) var<storage, read> grid_obs_sdf: array<vec4<f32>>;

fn finite_or(x: f32, fallback: f32) -> f32 {
  if (x > -3.0e38 && x < 3.0e38) {
    return x;
  }
  return fallback;
}

fn wq(o: i32, f: f32) -> f32 {
  let d = f - f32(o);
  let a = abs(d);
  if (a >= 1.5) {
    return 0.0;
  }
  if (a < 0.5) {
    return 0.75 - d * d;
  }
  let t = 1.5 - a;
  return 0.5 * t * t;
}

fn cell_is_solid(xc: i32, yc: i32, zc: i32, nx: i32, ny: i32, nz: i32) -> bool {
  if (xc < 0 || yc < 0 || zc < 0 || xc >= nx || yc >= ny || zc >= nz) {
    return true;
  }
  let ci = u32(xc) + u32(yc) * u32(nx) + u32(zc) * u32(nx) * u32(ny);
  if (ci >= arrayLength(&grid_obs_sdf)) {
    return true;
  }
  return grid_obs_sdf[ci].w <= 0.0;
}

fn face_idx(x: u32, y: u32, z: u32, fx: u32, fy: u32) -> u32 {
  return x + y * fx + z * fx * fy;
}

// -----------------------------------------------------------------------------
// clear_grid: zero every fixed-point lane of every MAC face-cell.
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn clear_grid(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  if (nx == 0u || ny == 0u || nz == 0u) {
    return;
  }
  let fx = nx + 1u;
  let fy = ny + 1u;
  let fz = nz + 1u;
  let face_cells = fx * fy * fz;
  let max_cells = arrayLength(&grid_fixed) / 8u;
  let count = min(face_cells, max_cells);

  let idx = gid.x + gid.y * (nwg.x * 128u);
  if (idx >= count) {
    return;
  }

  let b = idx * 8u;
  atomicStore(&grid_fixed[b + 0u], 0);
  atomicStore(&grid_fixed[b + 1u], 0);
  atomicStore(&grid_fixed[b + 2u], 0);
  atomicStore(&grid_fixed[b + 3u], 0);
  atomicStore(&grid_fixed[b + 4u], 0);
  atomicStore(&grid_fixed[b + 5u], 0);
  atomicStore(&grid_fixed[b + 6u], 0);
  atomicStore(&grid_fixed[b + 7u], 0);
}

// -----------------------------------------------------------------------------
// p2g_scatter: Half-voxel aligned, solid-excluding staggered MAC APIC scatter.
// No broken Tait EOS stress: incompressibility is enforced by compatible MAC
// pressure projection.
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn p2g_scatter(@builtin(global_invocation_id) gid: vec3<u32>) {
  let pid = gid.x;
  let count = min(params.grid_dims.w, arrayLength(&particles));
  if (pid >= count) {
    return;
  }

  let p = particles[pid];
  if ((bitcast<u32>(p.c2_flags.w) & 1u) == 0u) {
    return;
  }

  let nx = i32(params.grid_dims.x);
  let ny = i32(params.grid_dims.y);
  let nz = i32(params.grid_dims.z);
  if (nx <= 0 || ny <= 0 || nz <= 0) {
    return;
  }
  let fx_dim = u32(nx + 1);
  let fy_dim = u32(ny + 1);

  let inv_dx = clamp(finite_or(params.domain_max_inv_dx.w, 0.0), 0.0, 1.0e6);
  if (!(inv_dx > 1.0e-12)) {
    return;
  }
  let dx = 1.0 / inv_dx;

  let pmass = max(abs(finite_or(p.pos_mass.w, 0.0)), 0.0);
  let pvol = clamp(abs(finite_or(p.vel_vol.w, 0.0)), 1.0e-12, 1.0e9);
  if (!(pmass > 0.0)) {
    return;
  }

  let ms = max(finite_or(params.rheology.w, 0.0), 0.0);
  var vel = vec3<f32>(
    finite_or(p.vel_vol.x, 0.0),
    finite_or(p.vel_vol.y, 0.0),
    finite_or(p.vel_vol.z, 0.0),
  );
  if (ms > 0.0) {
    vel = clamp(vel, vec3<f32>(-ms), vec3<f32>(ms));
  }

  let c0 = vec3<f32>(finite_or(p.c0_wet.x, 0.0), finite_or(p.c0_wet.y, 0.0), finite_or(p.c0_wet.z, 0.0));
  let c1 = vec3<f32>(finite_or(p.c1_age.x, 0.0), finite_or(p.c1_age.y, 0.0), finite_or(p.c1_age.z, 0.0));
  let c2 = vec3<f32>(finite_or(p.c2_flags.x, 0.0), finite_or(p.c2_flags.y, 0.0), finite_or(p.c2_flags.z, 0.0));

  let rest_rho = max(finite_or(params.fluid_phys.x, 1.0), 1.0e-6);
  let cell_vol = max(dx * dx * dx, 1.0e-15);
  let cell_rest_mass = max(rest_rho * cell_vol, 1.0e-12);
  let m_norm = pmass / cell_rest_mass;
  let v_norm = clamp(pvol / cell_vol, 0.0, 8.0);

  // Continuous grid coordinate relative to domain_min (cell 0 spans [0, 1]).
  let rel = (p.pos_mass.xyz - params.domain_min_dx.xyz) * inv_dx;

  // --- Cell-centered B-spline coordinates: cell (i) center is at i + 0.5 ---
  let dims_c = vec3<f32>(f32(nx), f32(ny), f32(nz));
  let gp_c = clamp(rel - vec3<f32>(0.5), vec3<f32>(0.0), dims_c - vec3<f32>(1.0));
  let max_base_c = max(dims_c - vec3<f32>(3.0), vec3<f32>(0.0));
  let base_cf = clamp(floor(gp_c - vec3<f32>(0.5)), vec3<f32>(0.0), max_base_c);
  let base_c = vec3<i32>(base_cf);
  let frac_c = clamp(gp_c - base_cf, vec3<f32>(0.5), vec3<f32>(1.4999999));

  var wxc: array<f32, 3>;
  var wyc: array<f32, 3>;
  var wzc: array<f32, 3>;
  for (var i: i32 = 0; i < 3; i = i + 1) {
    wxc[i] = wq(i, frac_c.x);
    wyc[i] = wq(i, frac_c.y);
    wzc[i] = wq(i, frac_c.z);
  }

  // --- Face-centered B-spline coordinates: face (i) is at i ---
  let dims_f = vec3<f32>(f32(nx + 1), f32(ny + 1), f32(nz + 1));
  let gp_f = clamp(rel, vec3<f32>(0.0), dims_f - vec3<f32>(1.0));
  let max_base_f = max(dims_f - vec3<f32>(3.0), vec3<f32>(0.0));
  let base_ff = clamp(floor(gp_f - vec3<f32>(0.5)), vec3<f32>(0.0), max_base_f);
  let base_f = vec3<i32>(base_ff);
  let frac_f = clamp(gp_f - base_ff, vec3<f32>(0.5), vec3<f32>(1.4999999));

  var wxf: array<f32, 3>;
  var wyf: array<f32, 3>;
  var wzf: array<f32, 3>;
  for (var i: i32 = 0; i < 3; i = i + 1) {
    wxf[i] = wq(i, frac_f.x);
    wyf[i] = wq(i, frac_f.y);
    wzf[i] = wq(i, frac_f.z);
  }

  // -------------------------------------------------------------------------
  // 1) Cell-centered mass & volume scatter (solid-excluding + renormalized!)
  //    Guarantees resting wall particles dump 0.0% weight onto solid cells.
  // -------------------------------------------------------------------------
  var w_cell_sum: f32 = 0.0;
  for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
    let zc = base_c.z + oz;
    if (zc < 0 || zc >= nz) { continue; }
    for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
      let yc = base_c.y + oy;
      if (yc < 0 || yc >= ny) { continue; }
      for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
        let xc = base_c.x + ox;
        if (xc < 0 || xc >= nx) { continue; }
        if (cell_is_solid(xc, yc, zc, nx, ny, nz)) { continue; }
        w_cell_sum = w_cell_sum + wxc[ox] * wyc[oy] * wzc[oz];
      }
    }
  }
  if (w_cell_sum > 1e-6) {
    let inv_ws = 1.0 / w_cell_sum;
    for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
      let zc = base_c.z + oz;
      if (zc < 0 || zc >= nz) { continue; }
      for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
        let yc = base_c.y + oy;
        if (yc < 0 || yc >= ny) { continue; }
        for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
          let xc = base_c.x + ox;
          if (xc < 0 || xc >= nx) { continue; }
          if (cell_is_solid(xc, yc, zc, nx, ny, nz)) { continue; }
          let w3 = wxc[ox] * wyc[oy] * wzc[oz] * inv_ws;
          if (!(w3 > 0.0)) { continue; }
          let fi = face_idx(u32(xc), u32(yc), u32(zc), fx_dim, fy_dim);
          let b = fi * 8u;
          atomicAdd(&grid_fixed[b + 6u], i32(clamp(round(m_norm * w3 * P2G_MASS_SCALE), 0.0, MASS_FIXED_LIMIT)));
          atomicAdd(&grid_fixed[b + 7u], i32(clamp(round(v_norm * w3 * P2G_MASS_SCALE), 0.0, MASS_FIXED_LIMIT)));
        }
      }
    }
  }

  // -------------------------------------------------------------------------
  // 2) MAC U-face scatter: (base_f.x + ox, base_c.y + oy, base_c.z + oz)
  //    Valid if at least one adjacent cell (x-1, y, z) or (x, y, z) is non-solid.
  // -------------------------------------------------------------------------
  var wu_sum: f32 = 0.0;
  for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
    let zc = base_c.z + oz;
    if (zc < 0 || zc >= nz) { continue; }
    for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
      let yc = base_c.y + oy;
      if (yc < 0 || yc >= ny) { continue; }
      for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
        let xf = base_f.x + ox;
        if (xf < 0 || xf > nx) { continue; }
        let s_lo = cell_is_solid(xf - 1, yc, zc, nx, ny, nz);
        let s_hi = cell_is_solid(xf, yc, zc, nx, ny, nz);
        if (s_lo && s_hi) { continue; }
        wu_sum = wu_sum + wxf[ox] * wyc[oy] * wzc[oz];
      }
    }
  }
  if (wu_sum > 1e-6) {
    let inv_wu = 1.0 / wu_sum;
    for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
      let zc = base_c.z + oz;
      if (zc < 0 || zc >= nz) { continue; }
      for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
        let yc = base_c.y + oy;
        if (yc < 0 || yc >= ny) { continue; }
        for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
          let xf = base_f.x + ox;
          if (xf < 0 || xf > nx) { continue; }
          let s_lo = cell_is_solid(xf - 1, yc, zc, nx, ny, nz);
          let s_hi = cell_is_solid(xf, yc, zc, nx, ny, nz);
          if (s_lo && s_hi) { continue; }
          let w3 = wxf[ox] * wyc[oy] * wzc[oz] * inv_wu;
          if (!(w3 > 0.0)) { continue; }
          let dpos = vec3<f32>(
            f32(ox) - frac_f.x,
            f32(oy) - frac_c.y,
            f32(oz) - frac_c.z,
          ) * dx;
          var u_node = vel.x + dot(c0, dpos);
          if (ms > 0.0) { u_node = clamp(u_node, -ms, ms); }
          let mw = m_norm * w3;
          let fi = face_idx(u32(xf), u32(yc), u32(zc), fx_dim, fy_dim);
          let b = fi * 8u;
          atomicAdd(&grid_fixed[b + 0u], i32(clamp(round(mw * u_node * P2G_VEL_SCALE), -MOMENTUM_FIXED_LIMIT, MOMENTUM_FIXED_LIMIT)));
          atomicAdd(&grid_fixed[b + 1u], i32(clamp(round(mw * P2G_MASS_SCALE), 0.0, MASS_FIXED_LIMIT)));
        }
      }
    }
  }

  // -------------------------------------------------------------------------
  // 3) MAC V-face scatter: (base_c.x + ox, base_f.y + oy, base_c.z + oz)
  // -------------------------------------------------------------------------
  var wv_sum: f32 = 0.0;
  for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
    let zc = base_c.z + oz;
    if (zc < 0 || zc >= nz) { continue; }
    for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
      let yf = base_f.y + oy;
      if (yf < 0 || yf > ny) { continue; }
      for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
        let xc = base_c.x + ox;
        if (xc < 0 || xc >= nx) { continue; }
        let s_lo = cell_is_solid(xc, yf - 1, zc, nx, ny, nz);
        let s_hi = cell_is_solid(xc, yf, zc, nx, ny, nz);
        if (s_lo && s_hi) { continue; }
        wv_sum = wv_sum + wxc[ox] * wyf[oy] * wzc[oz];
      }
    }
  }
  if (wv_sum > 1e-6) {
    let inv_wv = 1.0 / wv_sum;
    for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
      let zc = base_c.z + oz;
      if (zc < 0 || zc >= nz) { continue; }
      for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
        let yf = base_f.y + oy;
        if (yf < 0 || yf > ny) { continue; }
        for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
          let xc = base_c.x + ox;
          if (xc < 0 || xc >= nx) { continue; }
          let s_lo = cell_is_solid(xc, yf - 1, zc, nx, ny, nz);
          let s_hi = cell_is_solid(xc, yf, zc, nx, ny, nz);
          if (s_lo && s_hi) { continue; }
          let w3 = wxc[ox] * wyf[oy] * wzc[oz] * inv_wv;
          if (!(w3 > 0.0)) { continue; }
          let dpos = vec3<f32>(
            f32(ox) - frac_c.x,
            f32(oy) - frac_f.y,
            f32(oz) - frac_c.z,
          ) * dx;
          var v_node = vel.y + dot(c1, dpos);
          if (ms > 0.0) { v_node = clamp(v_node, -ms, ms); }
          let mw = m_norm * w3;
          let fi = face_idx(u32(xc), u32(yf), u32(zc), fx_dim, fy_dim);
          let b = fi * 8u;
          atomicAdd(&grid_fixed[b + 2u], i32(clamp(round(mw * v_node * P2G_VEL_SCALE), -MOMENTUM_FIXED_LIMIT, MOMENTUM_FIXED_LIMIT)));
          atomicAdd(&grid_fixed[b + 3u], i32(clamp(round(mw * P2G_MASS_SCALE), 0.0, MASS_FIXED_LIMIT)));
        }
      }
    }
  }

  // -------------------------------------------------------------------------
  // 4) MAC W-face scatter: (base_c.x + ox, base_c.y + oy, base_f.z + oz)
  // -------------------------------------------------------------------------
  var ww_sum: f32 = 0.0;
  for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
    let zf = base_f.z + oz;
    if (zf < 0 || zf > nz) { continue; }
    for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
      let yc = base_c.y + oy;
      if (yc < 0 || yc >= ny) { continue; }
      for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
        let xc = base_c.x + ox;
        if (xc < 0 || xc >= nx) { continue; }
        let s_lo = cell_is_solid(xc, yc, zf - 1, nx, ny, nz);
        let s_hi = cell_is_solid(xc, yc, zf, nx, ny, nz);
        if (s_lo && s_hi) { continue; }
        ww_sum = ww_sum + wxc[ox] * wyc[oy] * wzf[oz];
      }
    }
  }
  if (ww_sum > 1e-6) {
    let inv_ww = 1.0 / ww_sum;
    for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
      let zf = base_f.z + oz;
      if (zf < 0 || zf > nz) { continue; }
      for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
        let yc = base_c.y + oy;
        if (yc < 0 || yc >= ny) { continue; }
        for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
          let xc = base_c.x + ox;
          if (xc < 0 || xc >= nx) { continue; }
          let s_lo = cell_is_solid(xc, yc, zf - 1, nx, ny, nz);
          let s_hi = cell_is_solid(xc, yc, zf, nx, ny, nz);
          if (s_lo && s_hi) { continue; }
          let w3 = wxc[ox] * wyc[oy] * wzf[oz] * inv_ww;
          if (!(w3 > 0.0)) { continue; }
          let dpos = vec3<f32>(
            f32(ox) - frac_c.x,
            f32(oy) - frac_c.y,
            f32(oz) - frac_f.z,
          ) * dx;
          var w_node = vel.z + dot(c2, dpos);
          if (ms > 0.0) { w_node = clamp(w_node, -ms, ms); }
          let mw = m_norm * w3;
          let fi = face_idx(u32(xc), u32(yc), u32(zf), fx_dim, fy_dim);
          let b = fi * 8u;
          atomicAdd(&grid_fixed[b + 4u], i32(clamp(round(mw * w_node * P2G_VEL_SCALE), -MOMENTUM_FIXED_LIMIT, MOMENTUM_FIXED_LIMIT)));
          atomicAdd(&grid_fixed[b + 5u], i32(clamp(round(mw * P2G_MASS_SCALE), 0.0, MASS_FIXED_LIMIT)));
        }
      }
    }
  }
}