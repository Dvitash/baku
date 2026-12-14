// =============================================================================
// liquid_grid_update.wgsl (V2 — MAC Staggered Grid Forces, Balanced CSF,
// Per-Collider Sticky Wall Material ABI, & Frozen-RHS Backward-Euler Viscosity)
//
// Standalone WGSL 1.0 compute shader (Vulkan / Metal / DX12 portable).
// 8 bindings (1 uniform + 7 storage, within WebGPU 8-storage limit):
//   0: uniform GpuSimParams
//   1: read    grid_fixed    : array<i32>       (8 lanes per face-cell)
//   2: rw      grid_vel      : array<vec4<f32>> (u, v, w, cell_mass) on (nx+1, ny+1, nz+1)
//   3: rw      grid_vel_prev : array<vec4<f32>> (u0, v0, w0, valid_bits) PRE-FORCE snapshot
//   4: read    grid_obs_sdf  : array<vec4<f32>> (nx, ny, nz) cell-centered
//   5: read    grid_obs_vel  : array<vec4<f32>> (nx, ny, nz) cell-centered (.w = packed mat)
//   6: rw      counters      : array<atomic<u32>>
//   7: rw      grid_vel_rhs  : array<vec4<f32>> (u_rhs, v_rhs, w_rhs, cell_mass) FROZEN RHS
// =============================================================================

struct GpuSimParams {
  grid_dims: vec4<u32>,          // nx, ny, nz, particle_count
  domain_min_dx: vec4<f32>,      // min_x, min_y, min_z, dx
  domain_max_inv_dx: vec4<f32>,  // max_x, max_y, max_z, inv_dx
  gravity_dt: vec4<f32>,         // gx, gy, gz, dt
  fluid_phys: vec4<f32>,         // rest_density, bulk_modulus, viscosity, surface_tension
  rheology: vec4<f32>,           // shear_thinning_n, yield_stress, flip_ratio, max_speed
  adhesion_a: vec4<f32>,         // adhesion_strength, contact_angle_cos, wall_friction, detach_velocity
  adhesion_b: vec4<f32>,         // rivulet_aniso, band_voxels, pin_noise, kinetic_friction_ratio
  whitewater_cfg: vec4<f32>,     // emit_vel_thresh, emit_crest_thresh, air_drag, max_whitewater_f32
  force_field: vec4<f32>,        // wind_x, wind_y, wind_z, vortex_strength
  bounds_flags: vec4<u32>,       // boundary_mask, substep_index, frame_index, max_particles
  extra: vec4<f32>,              // time_s, sor_omega, adhesion_yield_stress, fixed_point_scale
};

@group(0) @binding(0) var<uniform> params: GpuSimParams;
@group(0) @binding(1) var<storage, read> grid_fixed: array<i32>;
@group(0) @binding(2) var<storage, read_write> grid_vel: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> grid_vel_prev: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> grid_obs_sdf: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> grid_obs_vel: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> counters: array<atomic<u32>>;
@group(0) @binding(7) var<storage, read_write> grid_vel_rhs: array<vec4<f32>>;

const P2G_MASS_SCALE: f32 = 65536.0;
const P2G_VEL_SCALE: f32  = 16384.0;
const COUNTER_VEL_SCALE: f32 = 4096.0;
const MASS_EPS: f32 = 1e-6;

fn cell_idx(x: u32, y: u32, z: u32, nx: u32, ny: u32) -> u32 {
  return x + y * nx + z * nx * ny;
}

fn face_idx(x: u32, y: u32, z: u32, fx: u32, fy: u32) -> u32 {
  return x + y * fx + z * fx * fy;
}

fn hash3(x: i32, y: i32, z: i32) -> f32 {
  var h: u32 = u32(x) * 0x8da6b343u;
  h = h ^ (u32(y) * 0xd8163841u);
  h = h ^ (u32(z) * 0xcb1ab31fu);
  h = h ^ (h >> 13u);
  h = h * 0x9e3779b1u;
  h = h ^ (h >> 15u);
  h = h * 0x85ebca6bu;
  h = h ^ (h >> 13u);
  return f32(h >> 8u) * (1.0 / 16777216.0);
}

fn gate_exp(vn: f32, detach_vel: f32) -> f32 {
  return select(1.0, exp(-vn / max(detach_vel, 1e-3)), vn > 0.0);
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

fn obs_sdf_clamped(ix: i32, iy: i32, iz: i32, nx: i32, ny: i32, nz: i32) -> vec4<f32> {
  let cx = u32(clamp(ix, 0, nx - 1));
  let cy = u32(clamp(iy, 0, ny - 1));
  let cz = u32(clamp(iz, 0, nz - 1));
  return grid_obs_sdf[cell_idx(cx, cy, cz, u32(nx), u32(ny))];
}

fn obs_vel_clamped(ix: i32, iy: i32, iz: i32, nx: i32, ny: i32, nz: i32) -> vec4<f32> {
  let cx = u32(clamp(ix, 0, nx - 1));
  let cy = u32(clamp(iy, 0, ny - 1));
  let cz = u32(clamp(iz, 0, nz - 1));
  return grid_obs_vel[cell_idx(cx, cy, cz, u32(nx), u32(ny))];
}

fn is_cell_solid(ix: i32, iy: i32, iz: i32, nx: i32, ny: i32, nz: i32) -> bool {
  if (ix < 0 || iy < 0 || iz < 0 || ix >= nx || iy >= ny || iz >= nz) {
    return false;
  }
  return grid_obs_sdf[cell_idx(u32(ix), u32(iy), u32(iz), u32(nx), u32(ny))].w <= 0.0;
}

// Clamped colour field C in [0, 1] at cell (ix, iy, iz) from fixed-point cell mass.
fn fetch_color(ix: i32, iy: i32, iz: i32, nx: i32, ny: i32, nz: i32, fx: u32, fy: u32) -> f32 {
  if (ix < 0 || iy < 0 || iz < 0 || ix >= nx || iy >= ny || iz >= nz) {
    return 0.0;
  }
  let fi = face_idx(u32(ix), u32(iy), u32(iz), fx, fy);
  let m = f32(grid_fixed[fi * 8u + 6u]) / P2G_MASS_SCALE;
  return clamp(m, 0.0, 1.0);
}

// Outward unit normal n_out = -grad(C) / |grad(C)| evaluated on the face
// between cell A and cell B along `axis` (0=x, 1=y, 2=z), returning component
// along `axis` for exact div(n_out) curvature.
// On any flat 1D declining profile C(x) = [1, 0.8, 0], n_out is constant (+1,0,0)
// on both +x and -x faces so div(n_out) === 0.0 identically!
fn face_normal_axis_component(
  ax: i32, ay: i32, az: i32,
  bx: i32, by: i32, bz: i32,
  axis: u32,
  nx: i32, ny: i32, nz: i32,
  fx: u32, fy: u32,
) -> f32 {
  let ca = fetch_color(ax, ay, az, nx, ny, nz, fx, fy);
  let cb = fetch_color(bx, by, bz, nx, ny, nz, fx, fy);
  let gn = cb - ca; // normal derivative * dx

  var gt1: f32 = 0.0;
  var gt2: f32 = 0.0;
  if (axis == 0u) {
    let c_yp = 0.5 * (fetch_color(ax, ay + 1, az, nx, ny, nz, fx, fy) + fetch_color(bx, by + 1, bz, nx, ny, nz, fx, fy));
    let c_ym = 0.5 * (fetch_color(ax, ay - 1, az, nx, ny, nz, fx, fy) + fetch_color(bx, by - 1, bz, nx, ny, nz, fx, fy));
    let c_zp = 0.5 * (fetch_color(ax, ay, az + 1, nx, ny, nz, fx, fy) + fetch_color(bx, by, bz + 1, nx, ny, nz, fx, fy));
    let c_zm = 0.5 * (fetch_color(ax, ay, az - 1, nx, ny, nz, fx, fy) + fetch_color(bx, by, bz - 1, nx, ny, nz, fx, fy));
    gt1 = 0.5 * (c_yp - c_ym);
    gt2 = 0.5 * (c_zp - c_zm);
  } else if (axis == 1u) {
    let c_xp = 0.5 * (fetch_color(ax + 1, ay, az, nx, ny, nz, fx, fy) + fetch_color(bx + 1, by, bz, nx, ny, nz, fx, fy));
    let c_xm = 0.5 * (fetch_color(ax - 1, ay, az, nx, ny, nz, fx, fy) + fetch_color(bx - 1, by, bz, nx, ny, nz, fx, fy));
    let c_zp = 0.5 * (fetch_color(ax, ay, az + 1, nx, ny, nz, fx, fy) + fetch_color(bx, by, bz + 1, nx, ny, nz, fx, fy));
    let c_zm = 0.5 * (fetch_color(ax, ay, az - 1, nx, ny, nz, fx, fy) + fetch_color(bx, by, bz - 1, nx, ny, nz, fx, fy));
    gt1 = 0.5 * (c_xp - c_xm);
    gt2 = 0.5 * (c_zp - c_zm);
  } else {
    let c_xp = 0.5 * (fetch_color(ax + 1, ay, az, nx, ny, nz, fx, fy) + fetch_color(bx + 1, by, bz, nx, ny, nz, fx, fy));
    let c_xm = 0.5 * (fetch_color(ax - 1, ay, az, nx, ny, nz, fx, fy) + fetch_color(bx - 1, by, bz, nx, ny, nz, fx, fy));
    let c_yp = 0.5 * (fetch_color(ax, ay + 1, az, nx, ny, nz, fx, fy) + fetch_color(bx, by + 1, bz, nx, ny, nz, fx, fy));
    let c_ym = 0.5 * (fetch_color(ax, ay - 1, az, nx, ny, nz, fx, fy) + fetch_color(bx, by - 1, bz, nx, ny, nz, fx, fy));
    gt1 = 0.5 * (c_xp - c_xm);
    gt2 = 0.5 * (c_yp - c_ym);
  }

  let g2 = gn * gn + gt1 * gt1 + gt2 * gt2;
  if (g2 < 1e-8) {
    return 0.0;
  }
  // Outward unit normal n_out = -grad(C) / |grad(C)| -> component is -gn / |g|
  return -gn * inverseSqrt(g2);
}

// Balanced CSF curvature kappa = div(n_out) [1/m] at cell (ix, iy, iz).
// Positive for a convex liquid drop (+2/R); identically 0 on any flat interface.
fn cell_curvature(ix: i32, iy: i32, iz: i32, nx: i32, ny: i32, nz: i32, fx: u32, fy: u32, inv_dx: f32) -> f32 {
  if (ix < 0 || iy < 0 || iz < 0 || ix >= nx || iy >= ny || iz >= nz) {
    return 0.0;
  }
  let nx_p = face_normal_axis_component(ix, iy, iz, ix + 1, iy, iz, 0u, nx, ny, nz, fx, fy);
  let nx_m = face_normal_axis_component(ix - 1, iy, iz, ix, iy, iz, 0u, nx, ny, nz, fx, fy);
  let ny_p = face_normal_axis_component(ix, iy, iz, ix, iy + 1, iz, 1u, nx, ny, nz, fx, fy);
  let ny_m = face_normal_axis_component(ix, iy - 1, iz, ix, iy, iz, 1u, nx, ny, nz, fx, fy);
  let nz_p = face_normal_axis_component(ix, iy, iz, ix, iy, iz + 1, 2u, nx, ny, nz, fx, fy);
  let nz_m = face_normal_axis_component(ix, iy, iz - 1, ix, iy, iz, 2u, nx, ny, nz, fx, fy);
  let div_n = (nx_p - nx_m + ny_p - ny_m + nz_p - nz_m) * inv_dx;
  return clamp(div_n, -2.0 * inv_dx, 2.0 * inv_dx);
}

// ---------------------------------------------------------------------------
// Entry 1: grid_normalize_and_forces (dispatched over face grid fx x fy x fz)
// ---------------------------------------------------------------------------
@compute @workgroup_size(64)
fn grid_normalize_and_forces(@builtin(global_invocation_id) gid: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  let fx = nx + 1u;
  let fy = ny + 1u;
  let fz = nz + 1u;

  if (gid.x >= fx || gid.y >= fy || gid.z >= fz) {
    return;
  }
  let fidx = face_idx(gid.x, gid.y, gid.z, fx, fy);
  let base = fidx * 8u;

  let dx = max(params.domain_min_dx.w, 1e-6);
  let inv_dx = 1.0 / dx;
  let dt = max(params.gravity_dt.w, 0.0);
  let rho = max(params.fluid_phys.x, 1.0);
  let max_speed = params.rheology.w;

  let inx = i32(nx);
  let iny = i32(ny);
  let inz = i32(nz);
  let ix = i32(gid.x);
  let iy = i32(gid.y);
  let iz = i32(gid.z);

  // ---- Decode MAC face momenta & masses ----
  let mmx = f32(grid_fixed[base + 1u]) / P2G_MASS_SCALE;
  let mmy = f32(grid_fixed[base + 3u]) / P2G_MASS_SCALE;
  let mmz = f32(grid_fixed[base + 5u]) / P2G_MASS_SCALE;
  let m_cell = select(0.0, f32(grid_fixed[base + 6u]) / P2G_MASS_SCALE, gid.x < nx && gid.y < ny && gid.z < nz);

  let u_valid = (gid.y < ny && gid.z < nz) && (mmx > MASS_EPS);
  let v_valid = (gid.x < nx && gid.z < nz) && (mmy > MASS_EPS);
  let w_valid = (gid.x < nx && gid.y < ny) && (mmz > MASS_EPS);
  let c_valid = m_cell > MASS_EPS;

  if (!u_valid && !v_valid && !w_valid && !c_valid) {
    grid_vel[fidx] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    grid_vel_prev[fidx] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    grid_vel_rhs[fidx] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    return;
  }

  var u = select(0.0, (f32(grid_fixed[base + 0u]) / P2G_VEL_SCALE) / max(mmx, MASS_EPS), u_valid);
  var v = select(0.0, (f32(grid_fixed[base + 2u]) / P2G_VEL_SCALE) / max(mmy, MASS_EPS), v_valid);
  var w = select(0.0, (f32(grid_fixed[base + 4u]) / P2G_VEL_SCALE) / max(mmz, MASS_EPS), w_valid);

  // Store STRICT PRE-FORCE snapshot in grid_vel_prev (never touched by viscosity/pressure!)
  var vbits: u32 = 0u;
  if (u_valid) { vbits = vbits | 1u; }
  if (v_valid) { vbits = vbits | 2u; }
  if (w_valid) { vbits = vbits | 4u; }
  if (c_valid) { vbits = vbits | 8u; }
  grid_vel_prev[fidx] = vec4<f32>(u, v, w, bitcast<f32>(vbits));

  // ---- Gravity + Wind ----
  let g = params.gravity_dt.xyz;
  let wind = params.force_field.xyz;
  let body = (g + wind) * dt;
  if (u_valid) { u = u + body.x; }
  if (v_valid) { v = v + body.y; }
  if (w_valid) { w = w + body.z; }

  // ---- Procedural Vortex ----
  let vortex = params.force_field.w;
  if (abs(vortex) > 1e-6) {
    let dmin = params.domain_min_dx.xyz;
    let dmax = params.domain_max_inv_dx.xyz;
    let center = 0.5 * (dmin + dmax);
    let diag2 = max(dot(dmax - dmin, dmax - dmin), 1e-4);
    let p = dmin + (vec3<f32>(f32(gid.x), f32(gid.y), f32(gid.z)) + vec3<f32>(0.5)) * dx;
    let r = p - center;
    let rxy = r.xy;
    let rxy_len = max(length(rxy), 1e-4);
    let swirl = vec3<f32>(-rxy.y, rxy.x, 0.0) / rxy_len;
    let falloff = 1.0 / (1.0 + 4.0 * dot(rxy, rxy) / diag2);
    let pinch = -r.z * 0.5;
    if (u_valid) { u = u + swirl.x * vortex * falloff * dt; }
    if (v_valid) { v = v + swirl.y * vortex * falloff * dt; }
    if (w_valid) { w = w + pinch * vortex * falloff * dt; }
  }

  // ---- Balanced-Force CSF Surface Tension (Exact div(n_out) & Inward Sign!) ----
  // Face force density: F_f = sigma * kappa_f * (C_hi - C_lo) / dx  [N/m^3]
  // Convex drop (kappa > 0, C_lo = 1, C_hi = 0) => F_f < 0 (pulls INWARD!).
  // Flat profile => kappa === 0 => F_f === 0!
  let sigma = params.fluid_phys.w;
  if (sigma > 0.0 && dt > 0.0) {
    // Capillary acceleration safety limit (keeps explicit CSF stable at any dx)
    let dv_cap = min(max_speed * 0.15, sqrt(max(sigma / (rho * dx), 0.0)) * 2.0);
    if (u_valid && ix > 0 && ix < inx) {
      let c_lo = fetch_color(ix - 1, iy, iz, inx, iny, inz, fx, fy);
      let c_hi = fetch_color(ix, iy, iz, inx, iny, inz, fx, fy);
      let dc = c_hi - c_lo;
      if (abs(dc) > 1e-4) {
        let k_lo = cell_curvature(ix - 1, iy, iz, inx, iny, inz, fx, fy, inv_dx);
        let k_hi = cell_curvature(ix, iy, iz, inx, iny, inz, fx, fy, inv_dx);
        let kf = 0.5 * (k_lo + k_hi);
        let dv = clamp((sigma * kf * dc * inv_dx / rho) * dt, -dv_cap, dv_cap);
        u = u + dv;
      }
    }
    if (v_valid && iy > 0 && iy < iny) {
      let c_lo = fetch_color(ix, iy - 1, iz, inx, iny, inz, fx, fy);
      let c_hi = fetch_color(ix, iy, iz, inx, iny, inz, fx, fy);
      let dc = c_hi - c_lo;
      if (abs(dc) > 1e-4) {
        let k_lo = cell_curvature(ix, iy - 1, iz, inx, iny, inz, fx, fy, inv_dx);
        let k_hi = cell_curvature(ix, iy, iz, inx, iny, inz, fx, fy, inv_dx);
        let kf = 0.5 * (k_lo + k_hi);
        let dv = clamp((sigma * kf * dc * inv_dx / rho) * dt, -dv_cap, dv_cap);
        v = v + dv;
      }
    }
    if (w_valid && iz > 0 && iz < inz) {
      let c_lo = fetch_color(ix, iy, iz - 1, inx, iny, inz, fx, fy);
      let c_hi = fetch_color(ix, iy, iz, inx, iny, inz, fx, fy);
      let dc = c_hi - c_lo;
      if (abs(dc) > 1e-4) {
        let k_lo = cell_curvature(ix, iy, iz - 1, inx, iny, inz, fx, fy, inv_dx);
        let k_hi = cell_curvature(ix, iy, iz, inx, iny, inz, fx, fy, inv_dx);
        let kf = 0.5 * (k_lo + k_hi);
        let dv = clamp((sigma * kf * dc * inv_dx / rho) * dt, -dv_cap, dv_cap);
        w = w + dv;
      }
    }
  }

  // ---- Per-Collider Wall Adhesion & Contact-Angle Coulomb Yield Pinning ----
  let obs = obs_sdf_clamped(ix, iy, iz, inx, iny, inz);
  let obs_v = obs_vel_clamped(ix, iy, iz, inx, iny, inz);
  let dom_adh = params.adhesion_a.x;
  let contact_cos = params.adhesion_a.y;
  let dom_fric = params.adhesion_a.z;
  let detach_vel = params.adhesion_a.w;
  let rivulet_aniso = params.adhesion_b.x;
  let band_voxels = params.adhesion_b.y;
  let pin_noise = params.adhesion_b.z;
  let kinetic_ratio = params.adhesion_b.w;
  let adhesion_yield = params.extra.z;

  let wm = decode_wall_mat(obs_v.w, dom_adh, dom_fric);
  let n_wall = select(vec3<f32>(0.0, 0.0, 1.0), normalize(obs.xyz), length(obs.xyz) > 1e-6);
  let d_wall = obs.w;
  let v_wall = obs_v.xyz;

  if (wm.sticky && wm.adhesion > 0.0 && d_wall > 0.0 && d_wall < band_voxels * dx) {
    let h_adh = max(band_voxels * dx, 1e-4);
    let t = clamp(1.0 - d_wall / h_adh, 0.0, 1.0);
    let w_d = t * t;
    let wetting = 0.5 * (1.0 + contact_cos);

    // Dimensionally consistent capillary adhesion pressure [Pa = (kg/m^3)*(m/s^2)*m]
    let p_adh = rho * wm.adhesion * dx * wetting * w_d;
    var vel3 = vec3<f32>(u, v, w);
    let v_rel0 = vel3 - v_wall;
    let vn = dot(v_rel0, n_wall);
    let grip_acc = wm.adhesion * wetting * w_d * gate_exp(vn, detach_vel);
    let dv_n = min(grip_acc * dt, 0.5 * max_speed);
    vel3 = vel3 - n_wall * dv_n;

    let pin_raw = hash3(ix, iy, iz);
    let pin = pin_noise * (2.0 * pin_raw - 1.0);
    let v_rel1 = vel3 - v_wall;
    let vn1 = dot(v_rel1, n_wall);
    var v_t = v_rel1 - n_wall * vn1;

    let g_t = g - n_wall * dot(g, n_wall);
    let g_t_len = length(g_t);
    let riv_axis = select(vec3<f32>(0.0, 0.0, -1.0), g_t / g_t_len, g_t_len > 1e-6);
    let along = dot(v_t, riv_axis);
    let v_perp = v_t - riv_axis * along;
    let aniso = clamp(rivulet_aniso, 0.0, 8.0);
    let v_t_eff = riv_axis * (along * (1.0 + aniso)) + v_perp * (1.0 / (1.0 + aniso));

    // Yield stress in Pa (base yield + Coulomb friction * capillary pressure)
    let tau_y = max((adhesion_yield + wm.friction * p_adh) * (1.0 + pin), 0.0);
    let dv_y = tau_y * dt / max(rho * dx, 1e-4);

    if (length(v_t_eff) <= dv_y) {
      v_t = vec3<f32>(0.0);
    } else {
      let tau_k = tau_y * clamp(kinetic_ratio, 0.0, 1.0);
      let dv_k = tau_k * dt / max(rho * dx, 1e-4);
      let sp_t = length(v_t);
      v_t = (v_t / max(sp_t, 1e-12)) * max(sp_t - dv_k, 0.0);
    }

    vel3 = v_wall + n_wall * dot(vel3 - v_wall, n_wall) + v_t;
    if (u_valid) { u = vel3.x; }
    if (v_valid) { v = vel3.y; }
    if (w_valid) { w = vel3.z; }
  }

  // ---- Exact MAC Solid Face & Domain Boundary Normal Velocity Enforcement ----
  let mask = params.bounds_flags.x;
  // X-face (between ix-1 and ix)
  if (gid.y < ny && gid.z < nz) {
    let s_lo = is_cell_solid(ix - 1, iy, iz, inx, iny, inz);
    let s_hi = is_cell_solid(ix, iy, iz, inx, iny, inz);
    if (s_lo || s_hi) {
      let sv = select(obs_vel_clamped(ix, iy, iz, inx, iny, inz).x, obs_vel_clamped(ix - 1, iy, iz, inx, iny, inz).x, s_lo);
      u = sv;
    } else if ((gid.x == 0u && (mask & 1u) != 0u) || (gid.x == nx && (mask & 2u) != 0u)) {
      u = 0.0;
    }
  }
  // Y-face (between iy-1 and iy)
  if (gid.x < nx && gid.z < nz) {
    let s_lo = is_cell_solid(ix, iy - 1, iz, inx, iny, inz);
    let s_hi = is_cell_solid(ix, iy, iz, inx, iny, inz);
    if (s_lo || s_hi) {
      let sv = select(obs_vel_clamped(ix, iy, iz, inx, iny, inz).y, obs_vel_clamped(ix, iy - 1, iz, inx, iny, inz).y, s_lo);
      v = sv;
    } else if ((gid.y == 0u && (mask & 4u) != 0u) || (gid.y == ny && (mask & 8u) != 0u)) {
      v = 0.0;
    }
  }
  // Z-face (between iz-1 and iz)
  if (gid.x < nx && gid.y < ny) {
    let s_lo = is_cell_solid(ix, iy, iz - 1, inx, iny, inz);
    let s_hi = is_cell_solid(ix, iy, iz, inx, iny, inz);
    if (s_lo || s_hi) {
      let sv = select(obs_vel_clamped(ix, iy, iz, inx, iny, inz).z, obs_vel_clamped(ix, iy, iz - 1, inx, iny, inz).z, s_lo);
      w = sv;
    } else if ((gid.z == 0u && (mask & 16u) != 0u) || (gid.z == nz && (mask & 32u) != 0u)) {
      w = 0.0;
    }
  }

  // ---- Speed clamp & NaN guard ----
  if (max_speed > 0.0) {
    u = clamp(u, -max_speed, max_speed);
    v = clamp(v, -max_speed, max_speed);
    w = clamp(w, -max_speed, max_speed);
  }
  if (!(u == u)) { u = 0.0; }
  if (!(v == v)) { v = 0.0; }
  if (!(w == w)) { w = 0.0; }

  let out_v = vec4<f32>(u, v, w, m_cell);
  grid_vel[fidx] = out_v;
  // FROZEN post-force, pre-viscosity RHS for backward-Euler Red-Black viscosity!
  grid_vel_rhs[fidx] = out_v;

  let spd = sqrt(u * u + v * v + w * w);
  let speed_fixed = u32(clamp(spd * COUNTER_VEL_SCALE, 0.0, 4294967040.0));
  atomicMax(&counters[6], speed_fixed);
}

// ---------------------------------------------------------------------------
// Entry 2: grid_viscosity_rb — True Frozen-RHS Backward-Euler Implicit Viscosity
//
// Solves (I - (mu_eff / rho) * dt * L) u = u_rhs on MAC faces via Red-Black
// Gauss-Seidel. Missing/air neighbours apply zero-traction Neumann (v_nb = v_self)
// so constant translation produces ZERO spurious strain; solid wall neighbours
// enforce no-slip wall velocity v_wall!
// ---------------------------------------------------------------------------
fn face_valid_bit(fi: u32, bit: u32) -> bool {
  return (bitcast<u32>(grid_vel_prev[fi].w) & bit) != 0u;
}

fn solve_face_visc_axis(
  gx: i32, gy: i32, gz: i32,
  axis: u32,
  rhs_val: f32,
  self_val: f32,
  alpha: f32,
  nx: i32, ny: i32, nz: i32,
  fx: u32, fy: u32, fz: u32,
) -> f32 {
  let valid_bit = 1u << axis;
  var sum_nb: f32 = 0.0;
  var diag_nb: f32 = 0.0;

  let max_x = select(nx, nx + 1, axis == 0u);
  let max_y = select(ny, ny + 1, axis == 1u);
  let max_z = select(nz, nz + 1, axis == 2u);

  // 6 face neighbours along ±x, ±y, ±z
  var offsets: array<vec3<i32>, 6>;
  offsets[0] = vec3<i32>(-1, 0, 0);
  offsets[1] = vec3<i32>( 1, 0, 0);
  offsets[2] = vec3<i32>( 0,-1, 0);
  offsets[3] = vec3<i32>( 0, 1, 0);
  offsets[4] = vec3<i32>( 0, 0,-1);
  offsets[5] = vec3<i32>( 0, 0, 1);

  for (var k: u32 = 0u; k < 6u; k = k + 1u) {
    let o = offsets[k];
    let sx = gx + o.x;
    let sy = gy + o.y;
    let sz = gz + o.z;
    if (sx < 0 || sy < 0 || sz < 0 || sx >= max_x || sy >= max_y || sz >= max_z) {
      continue;
    }
    // Check if neighbour face lies inside solid (no-slip wall shear!)
    let c_lo_solid = select(
      select(is_cell_solid(sx, sy, sz - 1, nx, ny, nz), is_cell_solid(sx, sy - 1, sz, nx, ny, nz), axis == 1u),
      is_cell_solid(sx - 1, sy, sz, nx, ny, nz),
      axis == 0u,
    );
    let c_hi_solid = is_cell_solid(sx, sy, sz, nx, ny, nz);
    if (c_lo_solid || c_hi_solid) {
      // No-slip coupling to solid wall velocity
      let ov = obs_vel_clamped(sx, sy, sz, nx, ny, nz);
      let wall_v = select(select(ov.z, ov.y, axis == 1u), ov.x, axis == 0u);
      sum_nb = sum_nb + wall_v;
      diag_nb = diag_nb + 1.0;
      continue;
    }

    let nfi = face_idx(u32(sx), u32(sy), u32(sz), fx, fy);
    if (face_valid_bit(nfi, valid_bit)) {
      let nv = grid_vel[nfi];
      let val = select(select(nv.z, nv.y, axis == 1u), nv.x, axis == 0u);
      sum_nb = sum_nb + val;
      diag_nb = diag_nb + 1.0;
    }
    // Air neighbour: zero-traction Neumann (contributes 0 to sum_nb and diag_nb)
  }

  if (diag_nb <= 0.0) {
    return rhs_val;
  }
  let denom = 1.0 + alpha * diag_nb;
  let u_new = (rhs_val + alpha * sum_nb) / max(denom, 1e-12);
  return select(self_val, u_new, u_new == u_new);
}

@compute @workgroup_size(64)
fn grid_viscosity_rb(@builtin(global_invocation_id) gid: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  let fx = nx + 1u;
  let fy = ny + 1u;
  let fz = nz + 1u;

  if (gid.x >= fx || gid.y >= fy || gid.z >= fz) {
    return;
  }
  if (((gid.x + gid.y + gid.z) & 1u) != (params.bounds_flags.y & 1u)) {
    return;
  }

  let fidx = face_idx(gid.x, gid.y, gid.z, fx, fy);
  let vbits = bitcast<u32>(grid_vel_prev[fidx].w);
  if ((vbits & 7u) == 0u) {
    return;
  }

  let mu = max(params.fluid_phys.z, 0.0);
  if (mu <= 1e-12) {
    return;
  }

  let dx = max(params.domain_min_dx.w, 1e-6);
  let dt = max(params.gravity_dt.w, 0.0);
  let rho = max(params.fluid_phys.x, 1.0);
  let shear_n = params.rheology.x;
  let yield_stress = params.rheology.y;
  let max_speed = params.rheology.w;

  let cur = grid_vel[fidx];
  let rhs = grid_vel_rhs[fidx];

  let ix = i32(gid.x);
  let iy = i32(gid.y);
  let iz = i32(gid.z);
  let inx = i32(nx);
  let iny = i32(ny);
  let inz = i32(nz);

  // Estimate shear rate from valid neighbouring velocities (missing/air uses self
  // so uniform translation ALWAYS has gamma_dot == 0!).
  let inv_2dx = 0.5 / dx;
  var du_dx = 0.0; var du_dy = 0.0; var du_dz = 0.0;
  var dv_dx = 0.0; var dv_dy = 0.0; var dv_dz = 0.0;
  var dw_dx = 0.0; var dw_dy = 0.0; var dw_dz = 0.0;

  let v_xm = select(cur.xyz, grid_vel[face_idx(u32(max(ix - 1, 0)), gid.y, gid.z, fx, fy)].xyz, ix > 0 && (bitcast<u32>(grid_vel_prev[face_idx(u32(max(ix - 1, 0)), gid.y, gid.z, fx, fy)].w) & 7u) != 0u);
  let v_xp = select(cur.xyz, grid_vel[face_idx(min(gid.x + 1u, fx - 1u), gid.y, gid.z, fx, fy)].xyz, gid.x + 1u < fx && (bitcast<u32>(grid_vel_prev[face_idx(min(gid.x + 1u, fx - 1u), gid.y, gid.z, fx, fy)].w) & 7u) != 0u);
  let v_ym = select(cur.xyz, grid_vel[face_idx(gid.x, u32(max(iy - 1, 0)), gid.z, fx, fy)].xyz, iy > 0 && (bitcast<u32>(grid_vel_prev[face_idx(gid.x, u32(max(iy - 1, 0)), gid.z, fx, fy)].w) & 7u) != 0u);
  let v_yp = select(cur.xyz, grid_vel[face_idx(gid.x, min(gid.y + 1u, fy - 1u), gid.z, fx, fy)].xyz, gid.y + 1u < fy && (bitcast<u32>(grid_vel_prev[face_idx(gid.x, min(gid.y + 1u, fy - 1u), gid.z, fx, fy)].w) & 7u) != 0u);
  let v_zm = select(cur.xyz, grid_vel[face_idx(gid.x, gid.y, u32(max(iz - 1, 0)), fx, fy)].xyz, iz > 0 && (bitcast<u32>(grid_vel_prev[face_idx(gid.x, gid.y, u32(max(iz - 1, 0)), fx, fy)].w) & 7u) != 0u);
  let v_zp = select(cur.xyz, grid_vel[face_idx(gid.x, gid.y, min(gid.z + 1u, fz - 1u), fx, fy)].xyz, gid.z + 1u < fz && (bitcast<u32>(grid_vel_prev[face_idx(gid.x, gid.y, min(gid.z + 1u, fz - 1u), fx, fy)].w) & 7u) != 0u);

  du_dx = (v_xp.x - v_xm.x) * inv_2dx;
  dv_dx = (v_xp.y - v_xm.y) * inv_2dx;
  dw_dx = (v_xp.z - v_xm.z) * inv_2dx;
  du_dy = (v_yp.x - v_ym.x) * inv_2dx;
  dv_dy = (v_yp.y - v_ym.y) * inv_2dx;
  dw_dy = (v_yp.z - v_ym.z) * inv_2dx;
  du_dz = (v_zp.x - v_zm.x) * inv_2dx;
  dv_dz = (v_zp.y - v_zm.y) * inv_2dx;
  dw_dz = (v_zp.z - v_zm.z) * inv_2dx;

  let s_xy = du_dy + dv_dx;
  let s_xz = du_dz + dw_dx;
  let s_yz = dv_dz + dw_dy;
  let gamma_dot = sqrt(
    2.0 * (du_dx * du_dx + dv_dy * dv_dy + dw_dz * dw_dz) +
    (s_xy * s_xy + s_xz * s_xz + s_yz * s_yz)
  );

  // Smooth regularized Herschel-Bulkley / Carreau rheology (no sharp jumps)
  let gamma_e = sqrt(gamma_dot * gamma_dot + 0.04);
  var mu_eff = mu * pow(gamma_e, shear_n - 1.0) + yield_stress / gamma_e;
  mu_eff = clamp(mu_eff, mu * 0.1, min(mu * 64.0 + yield_stress * 10.0, 1.0e5));

  let alpha = (mu_eff / rho) * dt / max(dx * dx, 1e-12);

  var u_new = cur.x;
  var v_new = cur.y;
  var w_new = cur.z;

  if ((vbits & 1u) != 0u && gid.y < ny && gid.z < nz && !is_cell_solid(ix - 1, iy, iz, inx, iny, inz) && !is_cell_solid(ix, iy, iz, inx, iny, inz)) {
    u_new = solve_face_visc_axis(ix, iy, iz, 0u, rhs.x, cur.x, alpha, inx, iny, inz, fx, fy, fz);
  }
  if ((vbits & 2u) != 0u && gid.x < nx && gid.z < nz && !is_cell_solid(ix, iy - 1, iz, inx, iny, inz) && !is_cell_solid(ix, iy, iz, inx, iny, inz)) {
    v_new = solve_face_visc_axis(ix, iy, iz, 1u, rhs.y, cur.y, alpha, inx, iny, inz, fx, fy, fz);
  }
  if ((vbits & 4u) != 0u && gid.x < nx && gid.y < ny && !is_cell_solid(ix, iy, iz - 1, inx, iny, inz) && !is_cell_solid(ix, iy, iz, inx, iny, inz)) {
    w_new = solve_face_visc_axis(ix, iy, iz, 2u, rhs.z, cur.z, alpha, inx, iny, inz, fx, fy, fz);
  }

  if (max_speed > 0.0) {
    u_new = clamp(u_new, -max_speed, max_speed);
    v_new = clamp(v_new, -max_speed, max_speed);
    w_new = clamp(w_new, -max_speed, max_speed);
  }

  grid_vel[fidx] = vec4<f32>(u_new, v_new, w_new, cur.w);
}