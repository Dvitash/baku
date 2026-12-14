// =============================================================================
// pressure_solve.wgsl
// Standalone WGSL 1.0 compute shader shared by Liquids AND Gas/Smoke/Fire.
//
// Pressure projection on a collocated cell-centered velocity grid.
// Four entry points, all @workgroup_size(128):
//   1) compute_divergence
//   2) pressure_sor_red
//   3) pressure_sor_black
//   4) subtract_pressure_gradient
//
// Unit contract
// -------------
//   compute_divergence  -> grid_div[idx]      = div  [1/s]
//                          grid_pressure[idx] = warm start value (or 0)
//   pressure_sor_*      -> rhs = div * rest_density / dt  [Pa/m^2]
//                          solves laplacian(p) = rhs with p in Pa
//   subtract_pressure_gradient
//                       -> vel -= grad_p * (dt / rest_density)   [m/s]
//
// Boundary conditions
// -------------------
//   solid       (grid_obs_sdf[idx].w <= 0.0) -> Neumann   p_nb = 0.0, not in diag
//   air         (liquid mode only)           -> Dirichlet p_nb = 0.0,   in diag
//   open domain face                         -> Dirichlet p_nb = 0.0,   in diag
//   closed domain face                       -> Neumann   p_nb = 0.0, not in diag
//
// A Neumann (solid / closed wall) neighbour contributes NOTHING: 0.0 to sum_p and
// 0.0 to diag. Mirroring p_self into sum_p without incrementing diag is NOT a
// Neumann BC: it multiplies the row's effective gain by the number of wall faces
// and geometrically amplifies pressure in 1-voxel cracks. A row whose six
// neighbours are all Neumann has diag == 0 and no Dirichlet anchor, so SOR parks
// it at p = 0 instead of dividing by a degenerate diagonal.
//
// Portability: pure WGSL 1.0. No vendor extensions, no 64-bit integers, no
// float atomics, no #include, no vec3<f32> inside any struct or array.
// =============================================================================

struct PressureParams {
  grid_dims: vec4<u32>,   // nx, ny, nz, mode (0=liquid free-surface, 1=gas all-fluid)
  domain_dx: vec4<f32>,   // dx, inv_dx, dt, rest_density
  solver: vec4<f32>,      // sor_omega, max_speed, expansion_scale, pad
  flags: vec4<u32>,       // boundary_mask, parity (0=red, 1=black), warm_start (0/1), pad
};

@group(0) @binding(0) var<uniform> params: PressureParams;
@group(0) @binding(1) var<storage, read_write> grid_vel: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> grid_pressure: array<f32>;
@group(0) @binding(3) var<storage, read_write> grid_div: array<f32>;
@group(0) @binding(4) var<storage, read> grid_obs_sdf: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> grid_obs_vel: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read> grid_expansion: array<f32>;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------
const AIR_EPS: f32 = 1e-6;
const P_CLAMP_LO: f32 = -1.0e7;
const P_CLAMP_HI: f32 = 1.0e7;
const WARM_DAMP: f32 = 0.85;
const MIN_DENSITY: f32 = 1e-6;

// Boundary mask bits (params.flags.x)
const BMASK_OPEN_X: u32 = 1u;   // low  x face open
const BMASK_OPEN_Y: u32 = 2u;   // low  y face open
const BMASK_OPEN_Z: u32 = 4u;   // low  z face open
const BMASK_OPEN_XH: u32 = 8u;  // high x face open
const BMASK_OPEN_YH: u32 = 16u; // high y face open
const BMASK_OPEN_ZH: u32 = 32u; // high z face open

struct Dims {
  nx: u32,
  ny: u32,
  nz: u32,
  nxy: u32,
  count: u32,
  mode: u32,
};

fn get_dims() -> Dims {
  var d: Dims;
  d.nx = max(params.grid_dims.x, 1u);
  d.ny = max(params.grid_dims.y, 1u);
  d.nz = max(params.grid_dims.z, 1u);
  d.nxy = d.nx * d.ny;
  d.count = d.nxy * d.nz;
  d.mode = params.grid_dims.w;
  return d;
}

// cell_idx(x, y, z) = x + y * nx + z * nx * ny
fn cell_idx(x: u32, y: u32, z: u32, d: Dims) -> u32 {
  return x + y * d.nx + z * d.nxy;
}

fn in_bounds(x: i32, y: i32, z: i32, d: Dims) -> bool {
  return x >= 0 && y >= 0 && z >= 0 &&
         x < i32(d.nx) && y < i32(d.ny) && z < i32(d.nz);
}

fn is_solid(idx: u32) -> bool {
  return grid_obs_sdf[idx].w <= 0.0;
}

// Liquid mode: a cell holding no liquid is "air" (Dirichlet p = 0).
// Gas mode: every non-solid cell is fluid (all-fluid).
fn is_air(idx: u32, d: Dims) -> bool {
  if (d.mode == 0u) {
    return grid_vel[idx].w <= AIR_EPS;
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

fn cell_vel_axis(idx: u32, axis: u32) -> f32 {
  let v = grid_vel[idx];
  if (axis == 0u) { return v.x; }
  if (axis == 1u) { return v.y; }
  return v.z;
}

fn obs_face_vel(nidx: u32, axis: u32) -> f32 {
  let ov = grid_obs_vel[nidx];
  if (axis == 0u) { return ov.x; }
  if (axis == 1u) { return ov.y; }
  return ov.z;
}

// ---------------------------------------------------------------------------
// Pressure stencil sampling (shared by divergence, SOR and gradient kernels)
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
    if (open) {
      s.value = 0.0;      // Dirichlet, open domain face
      s.contributes = true;
    } else {
      s.value = 0.0;      // Neumann, closed domain wall: no flux, no diag term
      s.contributes = false;
    }
    return s;
  }
  let nidx = cell_idx(u32(x), u32(y), u32(z), d);
  if (is_solid(nidx)) {
    s.value = 0.0;        // Neumann against solid obstacle: no flux, no diag term
    s.contributes = false;
    return s;
  }
  if (is_air(nidx, d)) {
    s.value = 0.0;        // Dirichlet free surface
    s.contributes = true;
    return s;
  }
  s.value = grid_pressure[nidx];
  s.contributes = true;
  return s;
}

// Read-only variant of sample_p_nb, used by the gradient pass only.
//
// `subtract_pressure_gradient` has every thread WRITING `grid_vel`, so any
// neighbour test that reads `grid_vel[nidx].w` (that is `is_air`) races with
// those writes and can classify the same cell as fluid in one thread and air in
// another. It is also redundant: `compute_divergence` writes
// `grid_pressure[air] = 0.0`, the air fast-paths in the SOR sweeps never lift an
// air cell off zero and `grid_pressure` is not written by this pass, so air
// cells already carry the Dirichlet p = 0 value. Domain bounds and the
// (read-only) solid flag are the only tests needed.
fn sample_p_nb_ro(
  x: i32, y: i32, z: i32,
  d: Dims,
  axis: u32,
  high_side: bool,
) -> Pnb {
  var s: Pnb;
  if (!in_bounds(x, y, z, d)) {
    let open = select(face_open_low(axis), face_open_high(axis), high_side);
    if (open) {
      s.value = 0.0;        // Dirichlet, open domain face
      s.contributes = true;
    } else {
      s.value = 0.0;        // Neumann, closed domain wall
      s.contributes = false;
    }
    return s;
  }
  let nidx = cell_idx(u32(x), u32(y), u32(z), d);
  if (is_solid(nidx)) {
    s.value = 0.0;          // Neumann against solid obstacle
    s.contributes = false;
    return s;
  }
  s.value = grid_pressure[nidx]; // air already holds 0.0 (Dirichlet free surface)
  s.contributes = true;
  return s;
}

// Face velocity for the divergence stencil.
//   solid neighbor      -> obstacle velocity (moving wall drag / no-slip flux)
//   closed domain face  -> 0 (zero normal flux)
//   open domain face    -> cell velocity (free outflow)
//   air neighbor        -> cell velocity (free surface: an empty cell holds no
//                          meaningful velocity, so the wet cell keeps its flux)
//   fluid neighbor      -> the NEIGHBOUR's velocity
//
// Returning the local cell velocity for an interior fluid neighbour (instead of
// the neighbour's) made both faces of a collocated central difference identical,
// which cancelled every interior velocity difference and flattened the divergence
// field to (almost) zero: no pressure was ever built and the fluid never held its
// volume.
fn sample_face_vel(
  idx: u32,
  x: i32, y: i32, z: i32,
  d: Dims,
  axis: u32,
  high_side: bool,
) -> f32 {
  if (!in_bounds(x, y, z, d)) {
    let open = select(face_open_low(axis), face_open_high(axis), high_side);
    return select(0.0, cell_vel_axis(idx, axis), open);
  }
  let nidx = cell_idx(u32(x), u32(y), u32(z), d);
  if (is_solid(nidx)) {
    return obs_face_vel(nidx, axis);
  }
  if (is_air(nidx, d)) {
    return cell_vel_axis(idx, axis);
  }
  return cell_vel_axis(nidx, axis);
}

// ---------------------------------------------------------------------------
// 1) compute_divergence
// ---------------------------------------------------------------------------
@compute @workgroup_size(128)
fn compute_divergence(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let d = get_dims();
  let idx = gid.x + gid.y * (nwg.x * 128u);
  if (idx >= d.count) {
    return;
  }

  // --- Air-cell fast-path (liquid mode): an empty cell needs no projection, so
  // bail out before ANY integer div/mod or neighbour gather. On a 128^3 grid
  // most cells are empty air, so this removes ~90% of the idiv work and all of
  // the stencil's global traffic for them.
  if (params.grid_dims.w == 0u && grid_vel[idx].w <= 1e-6) {
    grid_div[idx] = 0.0;
    grid_pressure[idx] = 0.0;
    return;
  }

  let ix = i32(idx % d.nx);
  let iy = i32((idx / d.nx) % d.ny);
  let iz = i32(idx / d.nxy);

  let inv_dx = params.domain_dx.y;
  let expansion_scale = params.solver.z;

  // --- Solid cells are never projected. ---
  if (is_solid(idx)) {
    grid_div[idx] = 0.0;
    grid_pressure[idx] = 0.0;
    return;
  }

  // --- Pressure warm start / reset. ---
  if (params.flags.z == 0u) {
    grid_pressure[idx] = 0.0;
  } else {
    grid_pressure[idx] = clamp(grid_pressure[idx] * WARM_DAMP, P_CLAMP_LO, P_CLAMP_HI);
  }

  // --- Central-difference divergence, obstacle faces honored. ---
  let vx_p = sample_face_vel(idx, ix + 1, iy, iz, d, 0u, true);
  let vx_m = sample_face_vel(idx, ix - 1, iy, iz, d, 0u, false);
  let vy_p = sample_face_vel(idx, ix, iy + 1, iz, d, 1u, true);
  let vy_m = sample_face_vel(idx, ix, iy - 1, iz, d, 1u, false);
  let vz_p = sample_face_vel(idx, ix, iy, iz + 1, d, 2u, true);
  let vz_m = sample_face_vel(idx, ix, iy, iz - 1, d, 2u, false);

  // Collocated central difference spans two cells -> 0.5 * inv_dx.
  var div = (vx_p - vx_m + vy_p - vy_m + vz_p - vz_m) * (0.5 * inv_dx);

  // Volume expansion / added-mass source (gas expansion, liquid intake).
  div = div - grid_expansion[idx] * expansion_scale;

  grid_div[idx] = div;
}

// ---------------------------------------------------------------------------
// Red-Black SOR update (shared body)
// ---------------------------------------------------------------------------
fn sor_update(idx: u32, ix: i32, iy: i32, iz: i32, d: Dims) {
  if (is_solid(idx)) {
    grid_pressure[idx] = 0.0;
    return;
  }

  // Liquid air cells hold p = 0 (Dirichlet to the atmosphere).
  if (is_air(idx, d)) {
    grid_pressure[idx] = 0.0;
    return;
  }

  let p_self = grid_pressure[idx];
  let dx = params.domain_dx.x;
  let omega = params.solver.x;
  let dt = params.domain_dx.z;
  let rest_density = params.domain_dx.w;

  // rhs = div * rest_density / dt  [Pa/m^2], matching physical pressure in Pa.
  var rhs = 0.0;
  if (dt > 0.0) {
    rhs = grid_div[idx] * rest_density / dt;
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

  // No Dirichlet neighbour at all: the row is structurally singular (all six
  // faces are solid / closed walls), so park the pressure at 0.
  if (diag < 0.5) {
    grid_pressure[idx] = 0.0;
    return;
  }

  // (sum_nb p_nb - diag * p_self) / dx^2 = rhs
  // => p_new = (sum_p - rhs * dx^2) / diag
  let p_new = clamp((sum_p - rhs * dx * dx) / diag, P_CLAMP_LO, P_CLAMP_HI);
  let p_mixed = clamp(mix(p_self, p_new, omega), P_CLAMP_LO, P_CLAMP_HI);

  grid_pressure[idx] = p_mixed;
}

@compute @workgroup_size(128)
fn pressure_sor_red(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let d = get_dims();
  let idx = gid.x + gid.y * (nwg.x * 128u);
  if (idx >= d.count) {
    return;
  }
  // Air-cell fast-path (liquid mode): empty cells stay at p = 0 (the divergence
  // pass already wrote it), so skip the div/mod index decode and the whole
  // 6-neighbour stencil before touching them.
  if (params.grid_dims.w == 0u && grid_vel[idx].w <= 1e-6) {
    return;
  }
  let ix = i32(idx % d.nx);
  let iy = i32((idx / d.nx) % d.ny);
  let iz = i32(idx / d.nxy);
  if (((ix + iy + iz) & 1) != 0) {
    return;
  }
  sor_update(idx, ix, iy, iz, d);
}

@compute @workgroup_size(128)
fn pressure_sor_black(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let d = get_dims();
  let idx = gid.x + gid.y * (nwg.x * 128u);
  if (idx >= d.count) {
    return;
  }
  // Air-cell fast-path (liquid mode): see pressure_sor_red.
  if (params.grid_dims.w == 0u && grid_vel[idx].w <= 1e-6) {
    return;
  }
  let ix = i32(idx % d.nx);
  let iy = i32((idx / d.nx) % d.ny);
  let iz = i32(idx / d.nxy);
  if (((ix + iy + iz) & 1) != 1) {
    return;
  }
  sor_update(idx, ix, iy, iz, d);
}

// ---------------------------------------------------------------------------
// 4) subtract_pressure_gradient
// ---------------------------------------------------------------------------
// Central difference inside the fluid, one-sided where a Neumann face makes
// the central stencil degenerate, and exactly zero across an all-Neumann pair.
fn grad_component(
  ix: i32, iy: i32, iz: i32,
  d: Dims,
  p_self: f32,
  axis: u32,
) -> f32 {
  let inv_dx = params.domain_dx.y;

  var px: i32 = ix;
  var py: i32 = iy;
  var pz: i32 = iz;
  var mx: i32 = ix;
  var my: i32 = iy;
  var mz: i32 = iz;

  if (axis == 0u) {
    px = ix + 1;
    mx = ix - 1;
  } else if (axis == 1u) {
    py = iy + 1;
    my = iy - 1;
  } else {
    pz = iz + 1;
    mz = iz - 1;
  }

  // Read-only sampling: no `is_air` (it would read the neighbour `grid_vel.w`
  // that other threads in this very dispatch are writing).
  let sp = sample_p_nb_ro(px, py, pz, d, axis, true);
  let sm = sample_p_nb_ro(mx, my, mz, d, axis, false);

  if (sp.contributes && sm.contributes) {
    return (sp.value - sm.value) * (0.5 * inv_dx);
  }
  if (sp.contributes) {
    // Neumann on the minus side (p_nb == p_self) -> forward one-sided.
    return (sp.value - p_self) * inv_dx;
  }
  if (sm.contributes) {
    // Neumann on the plus side -> backward one-sided.
    return (p_self - sm.value) * inv_dx;
  }
  return 0.0;
}

// Re-enforce solid / closed-wall normal velocity BC on one axis component.
fn enforce_face_bc(
  ix: i32, iy: i32, iz: i32,
  d: Dims,
  axis: u32,
  vel: f32,
) -> f32 {
  var v = vel;

  var px: i32 = ix;
  var py: i32 = iy;
  var pz: i32 = iz;
  var mx: i32 = ix;
  var my: i32 = iy;
  var mz: i32 = iz;

  if (axis == 0u) {
    px = ix + 1;
    mx = ix - 1;
  } else if (axis == 1u) {
    py = iy + 1;
    my = iy - 1;
  } else {
    pz = iz + 1;
    mz = iz - 1;
  }

  // Minus side.
  if (!in_bounds(mx, my, mz, d)) {
    if (!face_open_low(axis)) {
      v = max(v, 0.0); // closed wall: no flux into -axis
    }
  } else {
    let nidx = cell_idx(u32(mx), u32(my), u32(mz), d);
    if (is_solid(nidx)) {
      let ov = obs_face_vel(nidx, axis);
      if (v < ov) {
        v = ov; // no penetration into the obstacle
      }
    }
  }

  // Plus side.
  if (!in_bounds(px, py, pz, d)) {
    if (!face_open_high(axis)) {
      v = min(v, 0.0); // closed wall: no flux into +axis
    }
  } else {
    let nidx = cell_idx(u32(px), u32(py), u32(pz), d);
    if (is_solid(nidx)) {
      let ov = obs_face_vel(nidx, axis);
      if (v > ov) {
        v = ov;
      }
    }
  }

  return v;
}

@compute @workgroup_size(128)
fn subtract_pressure_gradient(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let d = get_dims();
  let idx = gid.x + gid.y * (nwg.x * 128u);
  if (idx >= d.count) {
    return;
  }

  // Air-cell fast-path (liquid mode): empty cells keep their velocity and hold
  // p = 0, so skip the div/mod decode, the 6-neighbour gather and the BC work.
  if (params.grid_dims.w == 0u && grid_vel[idx].w <= 1e-6) {
    return;
  }

  // Solid cells carry obstacle velocity; they are never projected.
  if (is_solid(idx)) {
    return;
  }

  let ix = i32(idx % d.nx);
  let iy = i32((idx / d.nx) % d.ny);
  let iz = i32(idx / d.nxy);

  let dt = params.domain_dx.z;
  let rest_density = max(params.domain_dx.w, MIN_DENSITY);
  let max_speed = params.solver.y;

  let p_self = grid_pressure[idx];

  let gpx = grad_component(ix, iy, iz, d, p_self, 0u);
  let gpy = grad_component(ix, iy, iz, d, p_self, 1u);
  let gpz = grad_component(ix, iy, iz, d, p_self, 2u);

  // vel -= grad_p * (dt / rest_density)   [Pa -> Pa/m, then m/s]
  let scale = dt / rest_density;

  var v = grid_vel[idx];
  var vx = v.x - gpx * scale;
  var vy = v.y - gpy * scale;
  var vz = v.z - gpz * scale;

  // Re-enforce solid / boundary normal BCs.
  vx = enforce_face_bc(ix, iy, iz, d, 0u, vx);
  vy = enforce_face_bc(ix, iy, iz, d, 1u, vy);
  vz = enforce_face_bc(ix, iy, iz, d, 2u, vz);

  // Clamp the velocity magnitude to max_speed.
  let spd2 = vx * vx + vy * vy + vz * vz;
  if (max_speed > 0.0) {
    let ms2 = max_speed * max_speed;
    if (spd2 > ms2) {
      let inv = max_speed / sqrt(max(spd2, 1e-20));
      vx = vx * inv;
      vy = vy * inv;
      vz = vz * inv;
    }
  }

  v.x = vx;
  v.y = vy;
  v.z = vz;
  grid_vel[idx] = v;
}
