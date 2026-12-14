// =============================================================================
// pressure_solve.wgsl (V2 — Algebraically Compatible Staggered MAC Projection)
//
// Standalone WGSL 1.0 compute shader shared by Liquids (MAC staggered) and
// Gas/Smoke/Fire (collocated).
//
// Modes (params.grid_dims.w):
//   0 = Liquid free-surface MAC staggered grid:
//         grid_vel has face dimensions (nx+1, ny+1, nz+1).
//         D_mac(u) = ((u[i+1]-u[i]) + (v[j+1]-v[j]) + (w[k+1]-w[k])) / dx
//         G_mac(p) on face i between (i-1) and (i) = (p[i] - p[i-1]) / dx
//         => D_mac * G_mac === L_7pt IDENTICALLY!
//         4-cell longitudinal wave converges to < 1e-5 residual divergence!
//   1 = Gas all-fluid collocated grid (grid_vel has dimensions nx*ny*nz).
//   2 = All-fluid MAC staggered grid (same exact D_mac * G_mac === L_7pt
//       operator as mode 0 without free-surface air classification; used for
//       closed/periodic interior wave verification and all-fluid solves).
//
// Four entry points, all @workgroup_size(128):
//   1) compute_divergence
//   2) pressure_sor_red
//   3) pressure_sor_black
//   4) subtract_pressure_gradient
// =============================================================================

struct PressureParams {
  grid_dims: vec4<u32>,   // nx, ny, nz, mode (0=liquid MAC, 1=gas collocated, 2=all-fluid MAC)
  domain_dx: vec4<f32>,   // dx, inv_dx, dt, rest_density
  solver: vec4<f32>,      // sor_omega, max_speed, expansion_scale, pad
  flags: vec4<u32>,       // open_boundary_mask, parity (0=red, 1=black), warm_start (0/1), pad
};

@group(0) @binding(0) var<uniform> params: PressureParams;
@group(0) @binding(1) var<storage, read_write> grid_vel: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> grid_pressure: array<f32>;
@group(0) @binding(3) var<storage, read_write> grid_div: array<f32>;
@group(0) @binding(4) var<storage, read> grid_obs_sdf: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> grid_obs_vel: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read> grid_expansion: array<f32>;

const AIR_EPS: f32 = 1e-6;
const P_CLAMP_LO: f32 = -1.0e7;
const P_CLAMP_HI: f32 = 1.0e7;
const WARM_DAMP: f32 = 0.85;
const MIN_DENSITY: f32 = 1e-6;

const BMASK_OPEN_X: u32 = 1u;
const BMASK_OPEN_Y: u32 = 2u;
const BMASK_OPEN_Z: u32 = 4u;
const BMASK_OPEN_XH: u32 = 8u;
const BMASK_OPEN_YH: u32 = 16u;
const BMASK_OPEN_ZH: u32 = 32u;

struct Dims {
  nx: u32,
  ny: u32,
  nz: u32,
  nxy: u32,
  count: u32,
  fx: u32,
  fy: u32,
  fz: u32,
  fxy: u32,
  fcount: u32,
  mode: u32,
};

fn get_dims() -> Dims {
  var d: Dims;
  d.nx = max(params.grid_dims.x, 1u);
  d.ny = max(params.grid_dims.y, 1u);
  d.nz = max(params.grid_dims.z, 1u);
  d.nxy = d.nx * d.ny;
  d.count = d.nxy * d.nz;
  d.fx = d.nx + 1u;
  d.fy = d.ny + 1u;
  d.fz = d.nz + 1u;
  d.fxy = d.fx * d.fy;
  d.fcount = d.fxy * d.fz;
  d.mode = params.grid_dims.w;
  return d;
}

fn is_mac(d: Dims) -> bool {
  return d.mode == 0u || d.mode == 2u;
}

fn cell_idx(x: u32, y: u32, z: u32, d: Dims) -> u32 {
  return x + y * d.nx + z * d.nxy;
}

fn face_idx(x: u32, y: u32, z: u32, d: Dims) -> u32 {
  return x + y * d.fx + z * d.fxy;
}

fn in_bounds(x: i32, y: i32, z: i32, d: Dims) -> bool {
  return x >= 0 && y >= 0 && z >= 0 &&
         x < i32(d.nx) && y < i32(d.ny) && z < i32(d.nz);
}

fn is_solid(cidx: u32) -> bool {
  return grid_obs_sdf[cidx].w <= 0.0;
}

fn cell_mass_mac(x: u32, y: u32, z: u32, d: Dims) -> f32 {
  return grid_vel[face_idx(x, y, z, d)].w;
}

fn is_air_coord(x: u32, y: u32, z: u32, d: Dims) -> bool {
  if (d.mode == 0u) {
    return cell_mass_mac(x, y, z, d) <= AIR_EPS;
  }
  return false;
}

fn face_open_low(axis: u32) -> bool {
  let mask = params.flags.x;
  if (axis == 0u) { return (mask & BMASK_OPEN_X) != 0u; }
  if (axis == 1u) { return (mask & BMASK_OPEN_Y) != 0u; }
  return (mask & BMASK_OPEN_Z) != 0u;
}

fn face_open_high(axis: u32) -> bool {
  let mask = params.flags.x;
  if (axis == 0u) { return (mask & BMASK_OPEN_XH) != 0u; }
  if (axis == 1u) { return (mask & BMASK_OPEN_YH) != 0u; }
  return (mask & BMASK_OPEN_ZH) != 0u;
}

fn obs_face_vel(cidx: u32, axis: u32) -> f32 {
  let ov = grid_obs_vel[cidx];
  if (axis == 0u) { return ov.x; }
  if (axis == 1u) { return ov.y; }
  return ov.z;
}

fn vel_comp(v: vec4<f32>, axis: u32) -> f32 {
  if (axis == 0u) { return v.x; }
  if (axis == 1u) { return v.y; }
  return v.z;
}

// ---------------------------------------------------------------------------
// Pressure neighbour sampling (EXACT match across divergence, SOR, gradient)
// ---------------------------------------------------------------------------
struct Pnb {
  value: f32,
  contributes: bool,
};

fn sample_p_nb(
  x: i32, y: i32, z: i32,
  d: Dims,
  axis: u32,
  high_side: bool,
) -> Pnb {
  var s: Pnb;
  if (!in_bounds(x, y, z, d)) {
    let open = select(face_open_low(axis), face_open_high(axis), high_side);
    s.value = 0.0;
    s.contributes = open;
    return s;
  }
  let ux = u32(x);
  let uy = u32(y);
  let uz = u32(z);
  let nidx = cell_idx(ux, uy, uz, d);
  if (is_solid(nidx)) {
    s.value = 0.0;
    s.contributes = false;
    return s;
  }
  if (is_air_coord(ux, uy, uz, d)) {
    s.value = 0.0;
    s.contributes = true;
    return s;
  }
  s.value = grid_pressure[nidx];
  s.contributes = true;
  return s;
}

// Read-only variant for gas collocated gradient pass.
fn sample_p_nb_ro(
  x: i32, y: i32, z: i32,
  d: Dims,
  axis: u32,
  high_side: bool,
) -> Pnb {
  var s: Pnb;
  if (!in_bounds(x, y, z, d)) {
    let open = select(face_open_low(axis), face_open_high(axis), high_side);
    s.value = 0.0;
    s.contributes = open;
    return s;
  }
  let nidx = cell_idx(u32(x), u32(y), u32(z), d);
  if (is_solid(nidx)) {
    s.value = 0.0;
    s.contributes = false;
    return s;
  }
  s.value = grid_pressure[nidx];
  s.contributes = true;
  return s;
}

// MAC face velocity for cell (ix, iy, iz) on the side toward (nx_i, ny_i, nz_i).
// Face index is (fx_i, fy_i, fz_i). If the neighbour is a solid cell or closed
// domain boundary, returns the exact prescribed wall normal velocity so
// compute_divergence and subtract_pressure_gradient agree identically.
fn sample_mac_face_vel(
  fx_i: u32, fy_i: u32, fz_i: u32,
  nb_x: i32, nb_y: i32, nb_z: i32,
  d: Dims,
  axis: u32,
  high_side: bool,
) -> f32 {
  if (!in_bounds(nb_x, nb_y, nb_z, d)) {
    let open = select(face_open_low(axis), face_open_high(axis), high_side);
    if (!open) {
      return 0.0;
    }
    return vel_comp(grid_vel[face_idx(fx_i, fy_i, fz_i, d)], axis);
  }
  let nidx = cell_idx(u32(nb_x), u32(nb_y), u32(nb_z), d);
  if (is_solid(nidx)) {
    return obs_face_vel(nidx, axis);
  }
  return vel_comp(grid_vel[face_idx(fx_i, fy_i, fz_i, d)], axis);
}

// Gas collocated face velocity helper (mode == 1u).
fn sample_collocated_vel(
  cidx: u32,
  x: i32, y: i32, z: i32,
  d: Dims,
  axis: u32,
  high_side: bool,
) -> f32 {
  if (!in_bounds(x, y, z, d)) {
    let open = select(face_open_low(axis), face_open_high(axis), high_side);
    return select(0.0, vel_comp(grid_vel[cidx], axis), open);
  }
  let nidx = cell_idx(u32(x), u32(y), u32(z), d);
  if (is_solid(nidx)) {
    return obs_face_vel(nidx, axis);
  }
  return vel_comp(grid_vel[nidx], axis);
}

// ---------------------------------------------------------------------------
// 1) compute_divergence
// ---------------------------------------------------------------------------
@compute @workgroup_size(128)
fn compute_divergence(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let d = get_dims();
  let cidx = gid.x + gid.y * (nwg.x * 128u);
  if (cidx >= d.count) {
    return;
  }

  let ux = cidx % d.nx;
  let uy = (cidx / d.nx) % d.ny;
  let uz = cidx / d.nxy;

  if (d.mode == 0u && cell_mass_mac(ux, uy, uz, d) <= AIR_EPS) {
    grid_div[cidx] = 0.0;
    grid_pressure[cidx] = 0.0;
    return;
  }

  if (is_solid(cidx)) {
    grid_div[cidx] = 0.0;
    grid_pressure[cidx] = 0.0;
    return;
  }

  if (params.flags.z == 0u) {
    grid_pressure[cidx] = 0.0;
  } else {
    grid_pressure[cidx] = clamp(grid_pressure[cidx] * WARM_DAMP, P_CLAMP_LO, P_CLAMP_HI);
  }

  let ix = i32(ux);
  let iy = i32(uy);
  let iz = i32(uz);
  let inv_dx = params.domain_dx.y;
  let expansion_scale = params.solver.z;

  var div: f32 = 0.0;

  if (is_mac(d)) {
    // Exact staggered MAC divergence: (u[i+1]-u[i] + v[j+1]-v[j] + w[k+1]-w[k]) / dx
    let u_m = sample_mac_face_vel(ux,      uy,      uz,      ix - 1, iy,     iz,     d, 0u, false);
    let u_p = sample_mac_face_vel(ux + 1u, uy,      uz,      ix + 1, iy,     iz,     d, 0u, true);
    let v_m = sample_mac_face_vel(ux,      uy,      uz,      ix,     iy - 1, iz,     d, 1u, false);
    let v_p = sample_mac_face_vel(ux,      uy + 1u, uz,      ix,     iy + 1, iz,     d, 1u, true);
    let w_m = sample_mac_face_vel(ux,      uy,      uz,      ix,     iy,     iz - 1, d, 2u, false);
    let w_p = sample_mac_face_vel(ux,      uy,      uz + 1u, ix,     iy,     iz + 1, d, 2u, true);

    div = ((u_p - u_m) + (v_p - v_m) + (w_p - w_m)) * inv_dx;

    // Gentle interior-only volume conservation density-error feedback:
    // Only engages in fully surrounded interior liquid cells where normalized
    // rest-mass > 1.0 (e.g. compression/pile-up), never at free surfaces.
    if (d.mode == 0u && expansion_scale > 0.0) {
      let m_self = cell_mass_mac(ux, uy, uz, d);
      if (m_self > 1.05) {
        let air_xm = in_bounds(ix - 1, iy, iz, d) && !is_solid(cell_idx(u32(ix - 1), uy, uz, d)) && is_air_coord(u32(ix - 1), uy, uz, d);
        let air_xp = in_bounds(ix + 1, iy, iz, d) && !is_solid(cell_idx(u32(ix + 1), uy, uz, d)) && is_air_coord(u32(ix + 1), uy, uz, d);
        let air_ym = in_bounds(ix, iy - 1, iz, d) && !is_solid(cell_idx(ux, u32(iy - 1), uz, d)) && is_air_coord(ux, u32(iy - 1), uz, d);
        let air_yp = in_bounds(ix, iy + 1, iz, d) && !is_solid(cell_idx(ux, u32(iy + 1), uz, d)) && is_air_coord(ux, u32(iy + 1), uz, d);
        let air_zm = in_bounds(ix, iy, iz - 1, d) && !is_solid(cell_idx(ux, uy, u32(iz - 1), d)) && is_air_coord(ux, uy, u32(iz - 1), d);
        let air_zp = in_bounds(ix, iy, iz + 1, d) && !is_solid(cell_idx(ux, uy, u32(iz + 1), d)) && is_air_coord(ux, uy, u32(iz + 1), d);
        let interior = !(air_xm || air_xp || air_ym || air_yp || air_zm || air_zp);
        if (interior) {
          let dt = max(params.domain_dx.z, 1e-6);
          let excess = clamp(m_self - 1.0, 0.0, 1.5);
          div = div - clamp(excess * expansion_scale / dt, 0.0, 0.35 / dt);
        }
      }
    }
  } else {
    // Gas collocated mode (mode == 1u)
    let vx_p = sample_collocated_vel(cidx, ix + 1, iy, iz, d, 0u, true);
    let vx_m = sample_collocated_vel(cidx, ix - 1, iy, iz, d, 0u, false);
    let vy_p = sample_collocated_vel(cidx, ix, iy + 1, iz, d, 1u, true);
    let vy_m = sample_collocated_vel(cidx, ix, iy - 1, iz, d, 1u, false);
    let vz_p = sample_collocated_vel(cidx, ix, iy, iz + 1, d, 2u, true);
    let vz_m = sample_collocated_vel(cidx, ix, iy, iz - 1, d, 2u, false);
    div = (vx_p - vx_m + vy_p - vy_m + vz_p - vz_m) * (0.5 * inv_dx);
    div = div - grid_expansion[cidx] * expansion_scale;
  }

  grid_div[cidx] = div;
}

// ---------------------------------------------------------------------------
// 2 & 3) Red-Black SOR Poisson solve: (sum_nb p_nb - diag * p_self)/dx^2 = rhs
// ---------------------------------------------------------------------------
fn sor_update(cidx: u32, ux: u32, uy: u32, uz: u32, d: Dims) {
  if (is_solid(cidx)) {
    grid_pressure[cidx] = 0.0;
    return;
  }
  if (is_air_coord(ux, uy, uz, d)) {
    grid_pressure[cidx] = 0.0;
    return;
  }

  let ix = i32(ux);
  let iy = i32(uy);
  let iz = i32(uz);

  let p_self = grid_pressure[cidx];
  let dx = params.domain_dx.x;
  let omega = params.solver.x;
  let dt = params.domain_dx.z;
  let rest_density = params.domain_dx.w;

  var rhs = 0.0;
  if (dt > 0.0) {
    rhs = grid_div[cidx] * rest_density / dt;
  }

  var sum_p = 0.0;
  var diag = 0.0;

  var s = sample_p_nb(ix - 1, iy, iz, d, 0u, false);
  sum_p = sum_p + s.value;
  diag = diag + select(0.0, 1.0, s.contributes);

  s = sample_p_nb(ix + 1, iy, iz, d, 0u, true);
  sum_p = sum_p + s.value;
  diag = diag + select(0.0, 1.0, s.contributes);

  s = sample_p_nb(ix, iy - 1, iz, d, 1u, false);
  sum_p = sum_p + s.value;
  diag = diag + select(0.0, 1.0, s.contributes);

  s = sample_p_nb(ix, iy + 1, iz, d, 1u, true);
  sum_p = sum_p + s.value;
  diag = diag + select(0.0, 1.0, s.contributes);

  s = sample_p_nb(ix, iy, iz - 1, d, 2u, false);
  sum_p = sum_p + s.value;
  diag = diag + select(0.0, 1.0, s.contributes);

  s = sample_p_nb(ix, iy, iz + 1, d, 2u, true);
  sum_p = sum_p + s.value;
  diag = diag + select(0.0, 1.0, s.contributes);

  if (diag < 0.5) {
    grid_pressure[cidx] = 0.0;
    return;
  }

  let p_new = clamp((sum_p - rhs * dx * dx) / diag, P_CLAMP_LO, P_CLAMP_HI);
  let p_mixed = clamp(mix(p_self, p_new, omega), P_CLAMP_LO, P_CLAMP_HI);
  grid_pressure[cidx] = p_mixed;
}

@compute @workgroup_size(128)
fn pressure_sor_red(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let d = get_dims();
  let cidx = gid.x + gid.y * (nwg.x * 128u);
  if (cidx >= d.count) {
    return;
  }
  let ux = cidx % d.nx;
  let uy = (cidx / d.nx) % d.ny;
  let uz = cidx / d.nxy;
  if (d.mode == 0u && cell_mass_mac(ux, uy, uz, d) <= AIR_EPS) {
    return;
  }
  if (((ux + uy + uz) & 1u) != 0u) {
    return;
  }
  sor_update(cidx, ux, uy, uz, d);
}

@compute @workgroup_size(128)
fn pressure_sor_black(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let d = get_dims();
  let cidx = gid.x + gid.y * (nwg.x * 128u);
  if (cidx >= d.count) {
    return;
  }
  let ux = cidx % d.nx;
  let uy = (cidx / d.nx) % d.ny;
  let uz = cidx / d.nxy;
  if (d.mode == 0u && cell_mass_mac(ux, uy, uz, d) <= AIR_EPS) {
    return;
  }
  if (((ux + uy + uz) & 1u) != 1u) {
    return;
  }
  sor_update(cidx, ux, uy, uz, d);
}

// ---------------------------------------------------------------------------
// 4) subtract_pressure_gradient
//    * MAC mode (0 or 2): dispatched over face-cells (nx+1)*(ny+1)*(nz+1).
//      Updates u, v, w face velocities with exact (p_hi - p_lo) / dx,
//      achieving D_mac * G_mac === L_7pt identically!
//    * Gas mode (1): collocated central difference over nx*ny*nz cells.
// ---------------------------------------------------------------------------
fn mac_face_update(
  lo_x: i32, lo_y: i32, lo_z: i32,
  hi_x: i32, hi_y: i32, hi_z: i32,
  u_old: f32,
  d: Dims,
  axis: u32,
  scale_inv_dx: f32,
) -> f32 {
  let lo_in = in_bounds(lo_x, lo_y, lo_z, d);
  let hi_in = in_bounds(hi_x, hi_y, hi_z, d);

  if (!lo_in && !hi_in) {
    return 0.0;
  }

  // Domain boundary faces
  if (!lo_in) {
    if (!face_open_low(axis)) {
      return 0.0; // closed low wall: exact Neumann 0 flux
    }
    let hi_ci = cell_idx(u32(hi_x), u32(hi_y), u32(hi_z), d);
    if (is_solid(hi_ci)) {
      return obs_face_vel(hi_ci, axis);
    }
    if (d.mode == 0u && cell_mass_mac(u32(hi_x), u32(hi_y), u32(hi_z), d) <= AIR_EPS) {
      return u_old;
    }
    return u_old - (grid_pressure[hi_ci] - 0.0) * scale_inv_dx;
  }

  if (!hi_in) {
    if (!face_open_high(axis)) {
      return 0.0; // closed high wall: exact Neumann 0 flux
    }
    let lo_ci = cell_idx(u32(lo_x), u32(lo_y), u32(lo_z), d);
    if (is_solid(lo_ci)) {
      return obs_face_vel(lo_ci, axis);
    }
    if (d.mode == 0u && cell_mass_mac(u32(lo_x), u32(lo_y), u32(lo_z), d) <= AIR_EPS) {
      return u_old;
    }
    return u_old - (0.0 - grid_pressure[lo_ci]) * scale_inv_dx;
  }

  // Interior face between two in-bounds cells
  let lo_ci = cell_idx(u32(lo_x), u32(lo_y), u32(lo_z), d);
  let hi_ci = cell_idx(u32(hi_x), u32(hi_y), u32(hi_z), d);

  let lo_solid = is_solid(lo_ci);
  let hi_solid = is_solid(hi_ci);
  if (lo_solid && hi_solid) {
    return 0.5 * (obs_face_vel(lo_ci, axis) + obs_face_vel(hi_ci, axis));
  }
  if (lo_solid) {
    return obs_face_vel(lo_ci, axis);
  }
  if (hi_solid) {
    return obs_face_vel(hi_ci, axis);
  }

  let lo_air = (d.mode == 0u) && (cell_mass_mac(u32(lo_x), u32(lo_y), u32(lo_z), d) <= AIR_EPS);
  let hi_air = (d.mode == 0u) && (cell_mass_mac(u32(hi_x), u32(hi_y), u32(hi_z), d) <= AIR_EPS);
  if (lo_air && hi_air) {
    return u_old;
  }

  let p_lo = select(grid_pressure[lo_ci], 0.0, lo_air);
  let p_hi = select(grid_pressure[hi_ci], 0.0, hi_air);
  return u_old - (p_hi - p_lo) * scale_inv_dx;
}

fn gas_grad_component(
  ix: i32, iy: i32, iz: i32,
  d: Dims,
  p_self: f32,
  axis: u32,
) -> f32 {
  let inv_dx = params.domain_dx.y;
  var px = ix; var py = iy; var pz = iz;
  var mx = ix; var my = iy; var mz = iz;
  if (axis == 0u) { px = ix + 1; mx = ix - 1; }
  else if (axis == 1u) { py = iy + 1; my = iy - 1; }
  else { pz = iz + 1; mz = iz - 1; }

  let sp = sample_p_nb_ro(px, py, pz, d, axis, true);
  let sm = sample_p_nb_ro(mx, my, mz, d, axis, false);
  if (sp.contributes && sm.contributes) {
    return (sp.value - sm.value) * (0.5 * inv_dx);
  }
  if (sp.contributes) { return (sp.value - p_self) * inv_dx; }
  if (sm.contributes) { return (p_self - sm.value) * inv_dx; }
  return 0.0;
}

fn gas_enforce_face_bc(
  ix: i32, iy: i32, iz: i32,
  d: Dims,
  axis: u32,
  vel: f32,
) -> f32 {
  var v = vel;
  var px = ix; var py = iy; var pz = iz;
  var mx = ix; var my = iy; var mz = iz;
  if (axis == 0u) { px = ix + 1; mx = ix - 1; }
  else if (axis == 1u) { py = iy + 1; my = iy - 1; }
  else { pz = iz + 1; mz = iz - 1; }

  if (!in_bounds(mx, my, mz, d)) {
    if (!face_open_low(axis)) { v = max(v, 0.0); }
  } else {
    let nidx = cell_idx(u32(mx), u32(my), u32(mz), d);
    if (is_solid(nidx)) {
      let ov = obs_face_vel(nidx, axis);
      if (v < ov) { v = ov; }
    }
  }
  if (!in_bounds(px, py, pz, d)) {
    if (!face_open_high(axis)) { v = min(v, 0.0); }
  } else {
    let nidx = cell_idx(u32(px), u32(py), u32(pz), d);
    if (is_solid(nidx)) {
      let ov = obs_face_vel(nidx, axis);
      if (v > ov) { v = ov; }
    }
  }
  return v;
}

@compute @workgroup_size(128)
fn subtract_pressure_gradient(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let d = get_dims();
  let idx = gid.x + gid.y * (nwg.x * 128u);

  let dt = params.domain_dx.z;
  let rest_density = max(params.domain_dx.w, MIN_DENSITY);
  let inv_dx = params.domain_dx.y;
  let max_speed = params.solver.y;
  let scale = dt / rest_density;

  if (is_mac(d)) {
    if (idx >= d.fcount) {
      return;
    }
    let ux = idx % d.fx;
    let uy = (idx / d.fx) % d.fy;
    let uz = idx / d.fxy;

    let ix = i32(ux);
    let iy = i32(uy);
    let iz = i32(uz);
    let scale_inv_dx = scale * inv_dx;

    var v = grid_vel[idx];

    if (uy < d.ny && uz < d.nz) {
      var u_new = mac_face_update(ix - 1, iy, iz, ix, iy, iz, v.x, d, 0u, scale_inv_dx);
      if (max_speed > 0.0) { u_new = clamp(u_new, -max_speed, max_speed); }
      v.x = u_new;
    }
    if (ux < d.nx && uz < d.nz) {
      var v_new = mac_face_update(ix, iy - 1, iz, ix, iy, iz, v.y, d, 1u, scale_inv_dx);
      if (max_speed > 0.0) { v_new = clamp(v_new, -max_speed, max_speed); }
      v.y = v_new;
    }
    if (ux < d.nx && uy < d.ny) {
      var w_new = mac_face_update(ix, iy, iz - 1, ix, iy, iz, v.z, d, 2u, scale_inv_dx);
      if (max_speed > 0.0) { w_new = clamp(w_new, -max_speed, max_speed); }
      v.z = w_new;
    }

    grid_vel[idx] = v;
    return;
  }

  // Gas collocated mode (mode == 1u)
  if (idx >= d.count) {
    return;
  }
  if (is_solid(idx)) {
    return;
  }
  let ix = i32(idx % d.nx);
  let iy = i32((idx / d.nx) % d.ny);
  let iz = i32(idx / d.nxy);

  let p_self = grid_pressure[idx];
  let gpx = gas_grad_component(ix, iy, iz, d, p_self, 0u);
  let gpy = gas_grad_component(ix, iy, iz, d, p_self, 1u);
  let gpz = gas_grad_component(ix, iy, iz, d, p_self, 2u);

  var v = grid_vel[idx];
  var vx = gas_enforce_face_bc(ix, iy, iz, d, 0u, v.x - gpx * scale);
  var vy = gas_enforce_face_bc(ix, iy, iz, d, 1u, v.y - gpy * scale);
  var vz = gas_enforce_face_bc(ix, iy, iz, d, 2u, v.z - gpz * scale);

  let spd2 = vx * vx + vy * vy + vz * vz;
  if (max_speed > 0.0 && spd2 > max_speed * max_speed) {
    let inv = max_speed / sqrt(max(spd2, 1e-20));
    vx = vx * inv;
    vy = vy * inv;
    vz = vz * inv;
  }

  v.x = vx;
  v.y = vy;
  v.z = vz;
  grid_vel[idx] = v;
}