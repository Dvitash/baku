// liquid_grid_update.wgsl
// Standalone WGSL 1.0 compute shader (no extensions, no includes, no 64-bit ints).
//
// Entry points:
//   1) grid_normalize_and_forces : fixed-point grid -> (velocity, mass), forces, surface tension,
//                                  adhesion / contact-angle Coulomb yield friction, boundaries, clamp.
//   2) grid_viscosity_rb        : red-black Gauss-Seidel implicit viscous diffusion with
//                                  power-law shear thinning + Bingham yield stress.
//
// Fixed point scales: mass 65536.0, velocity 4096.0.

// ---------------------------------------------------------------------------
// Structs (all 16-byte aligned, no bare vec3<f32> in structs/arrays)
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Bindings (6 used, within the 8-per-stage limit)
// ---------------------------------------------------------------------------

@group(0) @binding(0) var<uniform> params: GpuSimParams;
@group(0) @binding(1) var<storage, read> grid_fixed: array<i32>;
@group(0) @binding(2) var<storage, read_write> grid_vel: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> grid_vel_prev: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> grid_obs_sdf: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> grid_obs_vel: array<vec4<f32>>;
@group(0) @binding(6) var<storage, read_write> counters: array<atomic<u32>>;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const FIXED_POINT_MASS_SCALE: f32 = 65536.0;
const FIXED_POINT_VEL_SCALE: f32 = 4096.0;
const MASS_EPS: f32 = 1e-6;
const PI_F: f32 = 3.141592653589793;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn cell_idx(x: u32, y: u32, z: u32, nx: u32, ny: u32) -> u32 {
  return x + y * nx + z * nx * ny;
}

fn grid_size() -> u32 {
  return params.grid_dims.x * params.grid_dims.y * params.grid_dims.z;
}

// Deterministic 3D hash -> [0,1)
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

// Grip / gate helper (kept explicit for clarity).
fn gate_exp(vn: f32, detach_vel: f32) -> f32 {
  // vn > 0 -> exp(-vn / max(detach, 1e-3)), else 1.0
  return select(1.0, exp(-vn / max(detach_vel, 1e-3)), vn > 0.0);
}

// Safe neighbour mass fetch (returns 0.0 outside the domain).
fn fetch_mass(x: i32, y: i32, z: i32, nx: i32, ny: i32, nz: i32) -> f32 {
  if (x < 0 || y < 0 || z < 0 || x >= nx || y >= ny || z >= nz) {
    return 0.0;
  }
  let idx: u32 = u32(x) + u32(y) * u32(nx) + u32(z) * u32(nx) * u32(ny);
  return f32(grid_fixed[idx * 4u + 3u]) / FIXED_POINT_MASS_SCALE;
}

// Full symmetric strain-rate accumulator for grid_viscosity_rb. Every neighbour
// fetch feeds all three velocity components into the derivative taken along that
// neighbour's axis, so the off-diagonal (shear) terms are kept instead of being
// dropped, and vertical wall films shear / creep realistically.
struct StrainAccum {
  du_dx: f32,
  dv_dy: f32,
  dw_dz: f32,
  du_dy: f32,
  du_dz: f32,
  dv_dx: f32,
  dv_dz: f32,
  dw_dx: f32,
  dw_dy: f32,
};

fn strain_zero() -> StrainAccum {
  return StrainAccum(
    0.0, 0.0, 0.0,
    0.0, 0.0, 0.0,
    0.0, 0.0, 0.0
  );
}

// Signed neighbour contribution: sx/sy/sz carry +1 for the high side, -1 for the
// low side and 0 for the axes the neighbour does not move along.
fn strain_add(acc: StrainAccum, nv: vec3<f32>, sx: f32, sy: f32, sz: f32) -> StrainAccum {
  var s: StrainAccum = acc;
  s.du_dx = s.du_dx + nv.x * sx;
  s.dv_dx = s.dv_dx + nv.y * sx;
  s.dw_dx = s.dw_dx + nv.z * sx;
  s.du_dy = s.du_dy + nv.x * sy;
  s.dv_dy = s.dv_dy + nv.y * sy;
  s.dw_dy = s.dw_dy + nv.z * sy;
  s.du_dz = s.du_dz + nv.x * sz;
  s.dv_dz = s.dv_dz + nv.y * sz;
  s.dw_dz = s.dw_dz + nv.z * sz;
  return s;
}

// ---------------------------------------------------------------------------
// Entry 1: normalize fixed point grid, apply forces / tension / adhesion /
//          obstacles / boundaries / velocity clamp.
// ---------------------------------------------------------------------------

@compute @workgroup_size(64)
fn grid_normalize_and_forces(@builtin(global_invocation_id) gid: vec3<u32>) {
  let nx: u32 = params.grid_dims.x;
  let ny: u32 = params.grid_dims.y;
  let nz: u32 = params.grid_dims.z;
  let total: u32 = nx * ny * nz;

  if (gid.x >= nx || gid.y >= ny || gid.z >= nz) {
    return;
  }
  let idx: u32 = cell_idx(gid.x, gid.y, gid.z, nx, ny);
  if (idx >= total) {
    return;
  }

  let dx: f32 = params.domain_min_dx.w;
  let dt: f32 = params.gravity_dt.w;
  let rho: f32 = max(params.fluid_phys.x, 1.0);
  let max_speed: f32 = params.rheology.w;

  // ---- fixed point decode (matches liquid_p2g: [mx, my, mz, mass]) ----
  let base: u32 = idx * 4u;
  let mx_i: i32 = grid_fixed[base + 0u];
  let my_i: i32 = grid_fixed[base + 1u];
  let mz_i: i32 = grid_fixed[base + 2u];
  let m_i: i32 = grid_fixed[base + 3u];

  let mass: f32 = f32(m_i) / FIXED_POINT_MASS_SCALE;
  let momentum: vec3<f32> = vec3<f32>(
    f32(mx_i) / FIXED_POINT_VEL_SCALE,
    f32(my_i) / FIXED_POINT_VEL_SCALE,
    f32(mz_i) / FIXED_POINT_VEL_SCALE
  );

  if (mass <= MASS_EPS) {
    grid_vel[idx] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    grid_vel_prev[idx] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    return;
  }

  // Normalized P2G velocity BEFORE any external impulse.
  //
  // FLIP integrates  v_flip = p_vel + (v_pic - v_prev)  and the grid delta is what
  // carries the acceleration history, so this snapshot must be the pre-force
  // velocity. Storing the post-force velocity here (as the previous revision did,
  // at the end of this kernel) made the delta contain nothing but the pressure and
  // viscosity corrections and silently discarded every gravity / wind / vortex /
  // surface-tension / adhesion impulse accumulated below.
  var vel: vec3<f32> = momentum / mass;
  grid_vel_prev[idx] = vec4<f32>(vel, mass);

  // ---- gravity + wind ----
  let g: vec3<f32> = params.gravity_dt.xyz;
  let wind: vec3<f32> = params.force_field.xyz;
  vel = vel + (g + wind) * dt;

  // ---- procedural vortex around domain centre ----
  let vortex: f32 = params.force_field.w;
  if (abs(vortex) > 1e-6) {
    let dmin: vec3<f32> = params.domain_min_dx.xyz;
    let dmax: vec3<f32> = params.domain_max_inv_dx.xyz;
    let center: vec3<f32> = 0.5 * (dmin + dmax);
    let p: vec3<f32> = dmin + (vec3<f32>(f32(gid.x), f32(gid.y), f32(gid.z)) + vec3<f32>(0.5)) * dx;
    let r: vec3<f32> = p - center;
    let rxy: vec2<f32> = r.xy;
    let rxy_len: f32 = max(length(rxy), 1e-4);
    // tangential (swirl) direction in the XZ/XY plane, plus vertical pinch
    let swirl: vec3<f32> = vec3<f32>(-rxy.y, rxy.x, 0.0) / rxy_len;
    let falloff: f32 = 1.0 / (1.0 + 4.0 * dot(rxy, rxy) / max(dot(dmax - dmin, dmax - dmin), 1e-4));
    let pinch: f32 = -r.z * 0.5;
    vel = vel + (swirl * vortex * falloff + vec3<f32>(0.0, 0.0, pinch * vortex * falloff)) * dt;
  }

  // ---- Physical Surface Tension: narrow-band CSF curvature force ----
  let sigma: f32 = params.fluid_phys.w;
  if (sigma > 0.0) {
    let ix: i32 = i32(gid.x);
    let iy: i32 = i32(gid.y);
    let iz: i32 = i32(gid.z);
    let inx: i32 = i32(nx);
    let iny: i32 = i32(ny);
    let inz: i32 = i32(nz);

    let mL: f32 = fetch_mass(ix - 1, iy, iz, inx, iny, inz);
    let mR: f32 = fetch_mass(ix + 1, iy, iz, inx, iny, inz);
    let mD: f32 = fetch_mass(ix, iy - 1, iz, inx, iny, inz);
    let mU: f32 = fetch_mass(ix, iy + 1, iz, inx, iny, inz);
    let mB: f32 = fetch_mass(ix, iy, iz - 1, inx, iny, inz);
    let mF: f32 = fetch_mass(ix, iy, iz + 1, inx, iny, inz);

    // Determine whether this cell is in the narrow band (interface region).
    let interface_lo: f32 = 0.05;
    let interface_hi: f32 = 0.95;
    let is_band: bool =
      (mass > interface_lo && mass < interface_hi) ||
      ((mL > interface_lo) != (mR > interface_lo)) ||
      ((mD > interface_lo) != (mU > interface_lo)) ||
      ((mB > interface_lo) != (mF > interface_lo));

    if (is_band) {
      // Smoothed density gradient (central differences of mass).
      let grad: vec3<f32> = vec3<f32>(mR - mL, mU - mD, mF - mB) / max(2.0 * dx, 1e-6);
      let grad_len: f32 = length(grad);

      // Laplacian of mass -> curvature estimate (CSF: kappa ~ -lap / |grad|).
      let lap: f32 = (mL + mR + mD + mU + mB + mF - 6.0 * mass) / max(dx * dx, 1e-12);
      let kappa: f32 = select(0.0, -lap / grad_len, grad_len > 1e-5);

      // Surface normal points from liquid to air (down the density gradient).
      let n_surf: vec3<f32> = select(vec3<f32>(0.0, 0.0, 0.0), -grad / grad_len, grad_len > 1e-5);

      // CSF force per unit volume: F = sigma * kappa * n_surf * delta_s,
      // with delta_s ~ |grad| (diffuse interface approximation).
      let delta_s: f32 = clamp(grad_len * dx, 0.0, 4.0);
      var f_csf: vec3<f32> = sigma * kappa * n_surf * delta_s * dx;

      // Cohesion fallback when the gradient is degenerate (isolated droplet):
      // pull toward the local mass centroid of the 6-neighbourhood.
      //
      // Written as a RELATIVE displacement, never as an absolute coordinate
      // centroid: the old (mass * ix) terms made the pull depend on where the domain
      // sits in world/grid space (far-from-origin cells lost precision and a
      // perfectly symmetric neighbourhood could still pick up a spurious push), and
      // any remaining centroid offset was an origin artefact rather than a force.
      // With the displacement form a symmetric neighbourhood gives exactly 0.
      if (grad_len <= 1e-5) {
        let wsum: f32 = mL + mR + mD + mU + mB + mF + mass;
        if (wsum > MASS_EPS) {
          let disp: vec3<f32> = vec3<f32>(mR - mL, mU - mD, mF - mB) / max(wsum, 1e-6);
          f_csf = sigma * (disp * dx) * 4.0;
        }
      }

      // Stability clamp: never let the CSF impulse exceed a fraction of max_speed.
      let f_max: f32 = rho * max_speed * 4.0;
      let f_len: f32 = length(f_csf);
      if (f_len > f_max && f_len > 1e-12) {
        f_csf = f_csf * (f_max / f_len);
      }
      vel = vel + (f_csf / rho) * dt;
    }
  }

  // ---- Obstacle / wall adhesion + Coulomb yield friction ----
  let obs: vec4<f32> = grid_obs_sdf[idx];
  let obs_v: vec4<f32> = grid_obs_vel[idx];
  let n: vec3<f32> = obs.xyz;
  let d: f32 = obs.w;
  let v_wall: vec3<f32> = obs_v.xyz;

  let adhesion_strength: f32 = params.adhesion_a.x;
  let contact_cos: f32 = params.adhesion_a.y;
  let wall_friction: f32 = params.adhesion_a.z;
  let detach_vel: f32 = params.adhesion_a.w;
  let band_voxels: f32 = params.adhesion_b.y;
  let rivulet_aniso: f32 = params.adhesion_b.x;
  let pin_noise: f32 = params.adhesion_b.z;
  let kinetic_ratio: f32 = params.adhesion_b.w;
  let adhesion_yield: f32 = params.extra.z;

  if (adhesion_strength > 0.0 && d > 0.0 && d < band_voxels * dx) {
    let h_adh: f32 = max(band_voxels * dx, 1e-4);
    let t: f32 = clamp(1.0 - d / h_adh, 0.0, 1.0);
    let w_d: f32 = t * t;

    // Wetting factor from contact angle cosine.
    let W: f32 = 0.5 * (1.0 + contact_cos);

    // Adhesion (capillary) pressure.
    let p_adh: f32 = params.fluid_phys.x * adhesion_strength * W * w_d;

    // Relative velocity and normal speed.
    let v_rel0: vec3<f32> = vel - v_wall;
    let vn: f32 = dot(v_rel0, n);

    // Velocity-gated normal grip: full below detach speed, decays above.
    let grip: f32 = p_adh * gate_exp(vn, detach_vel);

    // Normal adhesion acceleration (bounded by half the max speed per step).
    let a_n: f32 = min(grip / rho * dt, 0.5 * max_speed);
    vel = vel - n * a_n;

    // Deterministic contact-line pinning noise.
    let pin_raw: f32 = hash3(i32(gid.x), i32(gid.y), i32(gid.z));
    let pin: f32 = pin_noise * (2.0 * pin_raw - 1.0);

    // Tangential relative velocity.
    let v_rel1: vec3<f32> = vel - v_wall;
    let vn1: f32 = dot(v_rel1, n);
    var v_t: vec3<f32> = v_rel1 - n * vn1;

    // Gravity-aligned rivulet anisotropy: project gravity onto wall tangent plane
    // so rivulets run cleanly down vertical/sloped walls under Z-up or Y-up gravity!
    let g_vec: vec3<f32> = params.gravity_dt.xyz;
    let n_unit: vec3<f32> = select(vec3<f32>(0.0, 0.0, 1.0), normalize(n), length(n) > 1e-6);
    let g_t: vec3<f32> = g_vec - n_unit * dot(g_vec, n_unit);
    let g_t_len: f32 = length(g_t);
    let riv_axis: vec3<f32> = select(vec3<f32>(0.0, 0.0, -1.0), g_t / g_t_len, g_t_len > 1e-6);
    let along: f32 = dot(v_t, riv_axis);
    let v_perp: vec3<f32> = v_t - riv_axis * along;
    // Anisotropic resistance: along-axis slip scaled up, across scaled down.
    let aniso_scale: f32 = clamp(rivulet_aniso, 0.0, 8.0);
    let v_t_eff: vec3<f32> = riv_axis * (along * (1.0 + aniso_scale)) + v_perp * (1.0 / (1.0 + aniso_scale));

    // Coulomb yield: static yield stress (base + wall-friction-weighted adhesion).
    let tau_y: f32 = (adhesion_yield + wall_friction * p_adh) * (1.0 + pin);
    let tau_y_clamped: f32 = max(tau_y, 0.0);
    let dv_y: f32 = tau_y_clamped * dt / max(rho * dx, 1e-4);

    if (length(v_t_eff) <= dv_y) {
      // STICK: static friction arrests all tangential slip.
      v_t = vec3<f32>(0.0);
    } else {
      // CREEP: kinetic friction reduces tangential slip.
      let tau_k: f32 = tau_y_clamped * clamp(kinetic_ratio, 0.0, 1.0);
      let dv_k: f32 = tau_k * dt / max(rho * dx, 1e-4);
      // Kinetic friction acts on the TRUE tangential velocity. The anisotropic
      // v_t_eff above only gates the static yield test; scaling it back into
      // momentum fabricated energy along the rivulet axis.
      let speed_t: f32 = length(v_t);
      let new_speed: f32 = max(speed_t - dv_k, 0.0);
      let dir_t: vec3<f32> = v_t / max(speed_t, 1e-12);
      v_t = dir_t * new_speed;
    }

    // Reconstruct: keep normal component, replace tangential with friction result.
    vel = v_wall + n * dot(vel - v_wall, n) + v_t;
  }

  // ---- Obstacle penetration enforcement (d <= 0) ----
  if (d <= 0.0) {
    let n_hat: vec3<f32> = select(vec3<f32>(0.0, 1.0, 0.0), normalize(n), length(n) > 1e-6);
    let v_rel2: vec3<f32> = vel - v_wall;
    let vn2: f32 = dot(v_rel2, n_hat);
    if (vn2 < 0.0) {
      // Project out inward normal velocity.
      var v_out: vec3<f32> = v_rel2 - n_hat * vn2;
      // Wall friction on the tangential part.
      let fr: f32 = clamp(wall_friction, 0.0, 1.0);
      v_out = v_out * (1.0 - fr);
      vel = v_wall + v_out;
    }
  }

  // ---- Domain boundary mask (bits 0..5 = x-/x+/y-/y+/z-/z+) ----
  let mask: u32 = params.bounds_flags.x;
  let margin: u32 = 2u; // 2-cell margin for B-spline safety
  var hit_wall: bool = false;

  // x-
  if ((mask & 1u) != 0u && gid.x < margin) {
    if (vel.x < 0.0) { vel.x = 0.0; }
    hit_wall = true;
  }
  // x+
  if ((mask & 2u) != 0u && gid.x + margin >= nx) {
    if (vel.x > 0.0) { vel.x = 0.0; }
    hit_wall = true;
  }
  // y-
  if ((mask & 4u) != 0u && gid.y < margin) {
    if (vel.y < 0.0) { vel.y = 0.0; }
    hit_wall = true;
  }
  // y+
  if ((mask & 8u) != 0u && gid.y + margin >= ny) {
    if (vel.y > 0.0) { vel.y = 0.0; }
    hit_wall = true;
  }
  // z-
  if ((mask & 16u) != 0u && gid.z < margin) {
    if (vel.z < 0.0) { vel.z = 0.0; }
    hit_wall = true;
  }
  // z+
  if ((mask & 32u) != 0u && gid.z + margin >= nz) {
    if (vel.z > 0.0) { vel.z = 0.0; }
    hit_wall = true;
  }

  // Optional wall tangential friction at boundaries.
  if (hit_wall) {
    let fr: f32 = clamp(wall_friction, 0.0, 1.0) * 0.25;
    vel = vel * (1.0 - fr);
  }

  // ---- Speed clamp ----
  let sp: f32 = length(vel);
  if (sp > max_speed && sp > 1e-12) {
    vel = vel * (max_speed / sp);
  }

  // NaN / Inf guard.
  if (!(dot(vel, vel) >= 0.0)) {
    vel = vec3<f32>(0.0);
  }

  // ---- Write back ----
  // Only the current velocity is written here: grid_vel_prev already holds the
  // pre-force snapshot taken above and must stay untouched.
  grid_vel[idx] = vec4<f32>(vel, mass);

  // ---- Counter: max speed (fixed point) ----
  // counters[7] (stuck particles) is owned by liquid_g2p.wgsl only: adding a
  // per-cell count here double-counted every wall cell and drowned the real
  // per-particle sticking statistic.
  let speed: f32 = length(vel);
  let speed_fixed: u32 = u32(clamp(speed * FIXED_POINT_VEL_SCALE, 0.0, 4294967040.0));
  atomicMax(&counters[6], speed_fixed);
}

// ---------------------------------------------------------------------------
// Entry 2: red-black Gauss-Seidel implicit viscous diffusion with
//          power-law shear thinning + Bingham yield stress.
// ---------------------------------------------------------------------------

@compute @workgroup_size(64)
fn grid_viscosity_rb(@builtin(global_invocation_id) gid: vec3<u32>) {
  let nx: u32 = params.grid_dims.x;
  let ny: u32 = params.grid_dims.y;
  let nz: u32 = params.grid_dims.z;
  let total: u32 = nx * ny * nz;

  if (gid.x >= nx || gid.y >= ny || gid.z >= nz) {
    return;
  }
  let idx: u32 = cell_idx(gid.x, gid.y, gid.z, nx, ny);
  if (idx >= total) {
    return;
  }

  // Empty-cell fast-path: an air cell has no liquid to diffuse, so bail out
  // before the obstacle SDF fetch and the 6-neighbour velocity gather.
  let v: vec4<f32> = grid_vel[idx];
  if (v.w <= MASS_EPS) {
    return;
  }

  // Red-black parity gate.
  let parity: u32 = (gid.x + gid.y + gid.z) & 1u;
  if (parity != (params.bounds_flags.y & 1u)) {
    return;
  }

  let mass: f32 = v.w;

  let obs: vec4<f32> = grid_obs_sdf[idx];
  if (obs.w <= 0.0) {
    return;
  }

  let dx: f32 = params.domain_min_dx.w;
  let dt: f32 = params.gravity_dt.w;
  let rho: f32 = max(params.fluid_phys.x, 1.0);
  let mu: f32 = max(params.fluid_phys.z, 0.0);
  let shear_n: f32 = params.rheology.x;
  let yield_stress: f32 = params.rheology.y;

  let ix: i32 = i32(gid.x);
  let iy: i32 = i32(gid.y);
  let iz: i32 = i32(gid.z);
  let inx: i32 = i32(nx);
  let iny: i32 = i32(ny);
  let inz: i32 = i32(nz);

  // ---- neighbour gather (position + active flags), 6-neighbourhood ----
  let oL: i32 = ix - 1;
  let oR: i32 = ix + 1;
  let oD: i32 = iy - 1;
  let oU: i32 = iy + 1;
  let oB: i32 = iz - 1;
  let oF: i32 = iz + 1;

  var vel_sum: vec3<f32> = vec3<f32>(0.0);
  var active_count: f32 = 0.0;

  // used for the full strain-rate tensor (diagonal + shear terms)
  var strain: StrainAccum = strain_zero();

  if (oL >= 0) {
    let ni: u32 = idx - 1u;
    let nv: vec4<f32> = grid_vel[ni];
    if (nv.w > MASS_EPS && grid_obs_sdf[ni].w > 0.0) {
      vel_sum = vel_sum + nv.xyz;
      strain = strain_add(strain, nv.xyz, -1.0, 0.0, 0.0);
      active_count = active_count + 1.0;
    }
  }
  if (oR < inx) {
    let ni: u32 = idx + 1u;
    let nv: vec4<f32> = grid_vel[ni];
    if (nv.w > MASS_EPS && grid_obs_sdf[ni].w > 0.0) {
      vel_sum = vel_sum + nv.xyz;
      strain = strain_add(strain, nv.xyz, 1.0, 0.0, 0.0);
      active_count = active_count + 1.0;
    }
  }
  if (oD >= 0) {
    let ni: u32 = idx - nx;
    let nv: vec4<f32> = grid_vel[ni];
    if (nv.w > MASS_EPS && grid_obs_sdf[ni].w > 0.0) {
      vel_sum = vel_sum + nv.xyz;
      strain = strain_add(strain, nv.xyz, 0.0, -1.0, 0.0);
      active_count = active_count + 1.0;
    }
  }
  if (oU < iny) {
    let ni: u32 = idx + nx;
    let nv: vec4<f32> = grid_vel[ni];
    if (nv.w > MASS_EPS && grid_obs_sdf[ni].w > 0.0) {
      vel_sum = vel_sum + nv.xyz;
      strain = strain_add(strain, nv.xyz, 0.0, 1.0, 0.0);
      active_count = active_count + 1.0;
    }
  }
  if (oB >= 0) {
    let ni: u32 = idx - nx * ny;
    let nv: vec4<f32> = grid_vel[ni];
    if (nv.w > MASS_EPS && grid_obs_sdf[ni].w > 0.0) {
      vel_sum = vel_sum + nv.xyz;
      strain = strain_add(strain, nv.xyz, 0.0, 0.0, -1.0);
      active_count = active_count + 1.0;
    }
  }
  if (oF < inz) {
    let ni: u32 = idx + nx * ny;
    let nv: vec4<f32> = grid_vel[ni];
    if (nv.w > MASS_EPS && grid_obs_sdf[ni].w > 0.0) {
      vel_sum = vel_sum + nv.xyz;
      strain = strain_add(strain, nv.xyz, 0.0, 0.0, 1.0);
      active_count = active_count + 1.0;
    }
  }

  if (active_count <= 0.0) {
    // No fluid neighbours: nothing to diffuse with, keep velocity.
    return;
  }

  let inv_2dx: f32 = 1.0 / max(2.0 * dx, 1e-6);

  // ---- full symmetric strain-rate tensor (central differences) ----
  let du_dx: f32 = strain.du_dx * inv_2dx;
  let dv_dy: f32 = strain.dv_dy * inv_2dx;
  let dw_dz: f32 = strain.dw_dz * inv_2dx;
  let du_dy: f32 = strain.du_dy * inv_2dx;
  let du_dz: f32 = strain.du_dz * inv_2dx;
  let dv_dx: f32 = strain.dv_dx * inv_2dx;
  let dv_dz: f32 = strain.dv_dz * inv_2dx;
  let dw_dx: f32 = strain.dw_dx * inv_2dx;
  let dw_dy: f32 = strain.dw_dy * inv_2dx;

  // Frobenius magnitude of the symmetric strain-rate tensor, i.e. the second
  // invariant written with engineering shear rates:
  //   gamma_dot^2 = du_dx^2 + dv_dy^2 + dw_dz^2
  //               + 0.5 * ((du_dy + dv_dx)^2 + (du_dz + dw_dx)^2 + (dv_dz + dw_dy)^2)
  let shear_xy: f32 = du_dy + dv_dx;
  let shear_xz: f32 = du_dz + dw_dx;
  let shear_yz: f32 = dv_dz + dw_dy;
  let gamma_dot: f32 = sqrt(
    du_dx * du_dx +
    dv_dy * dv_dy +
    dw_dz * dw_dz +
    0.5 * (shear_xy * shear_xy + shear_xz * shear_xz + shear_yz * shear_yz)
  );

  // ---- power-law shear thinning + Bingham yield ----
  let n_exp: f32 = shear_n - 1.0;
  let gamma_safe: f32 = max(gamma_dot, 0.1);
  var mu_eff: f32 = mu * pow(gamma_safe, n_exp);

  // Bingham: below the yield rate the material behaves as a rigid plug.
  let yield_rate: f32 = yield_stress / max(mu, 1e-6);
  if (gamma_dot < yield_rate && gamma_dot > 1e-9) {
    // Effective viscosity blows up -> near-rigid plug, capped for stability.
    mu_eff = mu * clamp(yield_rate / max(gamma_dot, 1e-6), 1.0, 1024.0);
  }

  let mu_eff_safe: f32 = clamp(mu_eff, 0.0, 1.0e6);

  // ---- diffusion coefficient ----
  let alpha: f32 = (mu_eff_safe / rho) * dt / max(dx * dx, 1e-12);

  // ---- red-black Gauss-Seidel update ----
  // The right-hand side is the CURRENT, post-force velocity (v = grid_vel[idx],
  // fetched above). grid_vel_prev now holds the strictly pre-force P2G velocity
  // that FLIP relies on, so reading it here would both smooth the wrong field and
  // force the earlier code to overwrite the FLIP snapshot. Neighbours come from
  // grid_vel as well, so this is a clean Gauss-Seidel smoothing sweep of the
  // post-force velocity that never touches grid_vel_prev.
  let vel_rhs: vec3<f32> = v.xyz;

  let denom: f32 = 1.0 + alpha * active_count;
  var vel_new: vec3<f32> = (vel_rhs + vel_sum * alpha) / max(denom, 1e-12);

  // Guard against divergence / NaN.
  if (!(dot(vel_new, vel_new) >= 0.0)) {
    vel_new = vel_rhs;
  }

  let new_speed: f32 = length(vel_new);
  let max_speed: f32 = params.rheology.w;
  if (new_speed > max_speed && new_speed > 1e-12) {
    vel_new = vel_new * (max_speed / new_speed);
  }

  grid_vel[idx] = vec4<f32>(vel_new, mass);
}
