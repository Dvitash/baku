// =============================================================================
// liquid_p2g.wgsl
//
// Standalone WGSL 1.0 compute shader: MLS-MPM liquid particle-to-grid (P2G).
//
// Entry points:
//   clear_grid    @workgroup_size(128) - zeroes the fixed-point grid (4 lanes/cell).
//   p2g_scatter   @workgroup_size(128) - scatters active particles into 3x3x3 nodes.
//
// Portability contract (100% portable WGSL 1.0):
//   - No vendor extensions, no 64-bit integers, no float atomics, no includes.
//   - Strict 16-byte alignment; vec3<f32> is never stored (vec4 packing only).
//   - 4 storage bindings, well under the 8-binding-per-stage limit.
//
// Fixed-point layout per grid cell (array<atomic<i32>>, 4 lanes):
//   [cell*4 + 0] momentum X  * FIXED_POINT_VEL_SCALE
//   [cell*4 + 1] momentum Y  * FIXED_POINT_VEL_SCALE
//   [cell*4 + 2] momentum Z  * FIXED_POINT_VEL_SCALE
//   [cell*4 + 3] mass        * FIXED_POINT_MASS_SCALE
//
// Grid indexing: cell_idx(x, y, z) = x + y * nx + z * nx * ny
// =============================================================================

const FIXED_POINT_MASS_SCALE: f32 = 65536.0;
const FIXED_POINT_VEL_SCALE: f32  = 4096.0;

// Maximum absolute fixed-point momentum lane (keeps i32 atomics far from wrap).
const MOMENTUM_FIXED_LIMIT: f32 = 10000000.0;
// Maximum absolute fixed-point mass lane.
const MASS_FIXED_LIMIT: f32 = 10000000.0;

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
// Read-only obstacle SDF / collider volume (reserved for grid-boundary passes).
@group(0) @binding(3) var<storage, read> grid_obs_sdf: array<vec4<f32>>;

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------

// Rejects NaN and infinities without relying on non-portable intrinsics.
fn finite_or(x: f32, fallback: f32) -> f32 {
  if (x > -3.0e38 && x < 3.0e38) {
    return x;
  }
  return fallback;
}

// Quadratic B-spline weight for neighbour offset o (0, 1, 2) and fraction f.
// Matches: w0 = 0.5*(1.5-f)^2, w1 = 0.75-(f-1)^2, w2 = 0.5*(f-0.5)^2
// (valid stencil domain f in [0.5, 1.5), extended defensively to |d| < 1.5).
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

// Derivative d(wq)/d(f) for the same stencil.
fn dwq(o: i32, f: f32) -> f32 {
  let d = f - f32(o);
  let a = abs(d);
  if (a >= 1.5) {
    return 0.0;
  }
  if (a < 0.5) {
    return -2.0 * d;
  }
  return -(1.5 - a) * sign(d);
}

// -----------------------------------------------------------------------------
// clear_grid: zero every fixed-point lane of every cell.
// Dispatch: ceil_div(nx * ny * nz, 128) workgroups in X (1D).
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn clear_grid(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  if (nx == 0u || ny == 0u || nz == 0u) {
    return;
  }

  // Guard against u32 overflow of the flat cell count.
  if (ny > 0xFFFFFFFFu / nx) {
    return;
  }
  let nxy = nx * ny;
  if (nz > 0xFFFFFFFFu / nxy) {
    return;
  }
  let cells = nxy * nz;

  let idx = gid.x + gid.y * (nwg.x * 128u);
  if (idx >= cells) {
    return;
  }

  let b = idx * 4u;
  atomicStore(&grid_fixed[b], 0);
  atomicStore(&grid_fixed[b + 1u], 0);
  atomicStore(&grid_fixed[b + 2u], 0);
  atomicStore(&grid_fixed[b + 3u], 0);
}

// -----------------------------------------------------------------------------
// p2g_scatter: quadratic B-spline P2G with APIC affine velocity and a Tait
// weak-compressibility pressure stress term.
//
// For particle i with mass m, rest volume V, velocity v and affine matrix C:
//   gpos  = (x_i - domain_min) * inv_dx
//   base  = floor(gpos - 0.5),  fx = gpos - base
//   w     = quadratic B-spline weights, dw = their derivatives
//   dpos  = (node_offset - fx) * dx
//   v_apic = v + C * dpos
//   grad  = grad_x(w) (world units)
//   stress = -dt * 4 * inv_dx^2 * V * p_eos
//   p_eos  = max(0, K * (clamp(rho_ratio, 0.5, 4)^7 - 1))
//   momentum_node = (m * w) * v_apic + stress * grad
//   mass_node     = (m * w)
//
// All fixed-point lanes are clamped so momentum can never explode.
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn p2g_scatter(@builtin(global_invocation_id) gid: vec3<u32>) {
  let pid = gid.x;
  let declared_count = params.grid_dims.w;
  let storage_count = arrayLength(&particles);
  let count = min(declared_count, storage_count);
  if (pid >= count) {
    return;
  }

  let p = particles[pid];

  // Bit 0 of c2_flags.w marks an active particle.
  if ((bitcast<u32>(p.c2_flags.w) & 1u) == 0u) {
    return;
  }

  let nx = i32(params.grid_dims.x);
  let ny = i32(params.grid_dims.y);
  let nz = i32(params.grid_dims.z);
  if (nx <= 0 || ny <= 0 || nz <= 0) {
    return;
  }

  let inv_dx = clamp(finite_or(params.domain_max_inv_dx.w, 0.0), 0.0, 1.0e6);
  if (!(inv_dx > 1.0e-12)) {
    return;
  }
  let dx = 1.0 / inv_dx;
  let dt = clamp(finite_or(params.gravity_dt.w, 0.0), 0.0, 0.1);

  // --- Particle state (sanitised) -------------------------------------------
  let pmass = max(abs(finite_or(p.pos_mass.w, 0.0)), 0.0);
  let vol = clamp(abs(finite_or(p.vel_vol.w, 0.0)), 1.0e-9, 1.0e9);
  let ms = max(finite_or(params.rheology.w, 0.0), 0.0);

  var vel = vec3<f32>(
    finite_or(p.vel_vol.x, 0.0),
    finite_or(p.vel_vol.y, 0.0),
    finite_or(p.vel_vol.z, 0.0),
  );
  if (ms > 0.0) {
    vel = clamp(vel, vec3<f32>(-ms), vec3<f32>(ms));
  }

  let c0 = vec3<f32>(
    finite_or(p.c0_wet.x, 0.0),
    finite_or(p.c0_wet.y, 0.0),
    finite_or(p.c0_wet.z, 0.0),
  );
  let c1 = vec3<f32>(
    finite_or(p.c1_age.x, 0.0),
    finite_or(p.c1_age.y, 0.0),
    finite_or(p.c1_age.z, 0.0),
  );
  let c2 = vec3<f32>(
    finite_or(p.c2_flags.x, 0.0),
    finite_or(p.c2_flags.y, 0.0),
    finite_or(p.c2_flags.z, 0.0),
  );

  // --- Scale-invariant normalized mass (prevents i32 underflow at 128^3-512^3) ---
  let rest_rho = max(finite_or(params.fluid_phys.x, 1.0), 1.0e-6);
  let cell_rest_mass = max(rest_rho * dx * dx * dx, 1.0e-12);
  let inv_cell_rest_mass = 1.0 / cell_rest_mass;
  // --- Tait weak-compressibility pressure ------------------------------------
  let bulk = max(finite_or(params.fluid_phys.y, 0.0), 0.0);
  let rho_ratio = clamp((pmass / vol) / rest_rho, 0.5, 4.0);
  var p_eos = max(0.0, bulk * (pow(rho_ratio, 7.0) - 1.0));
  if (!(p_eos <= 1.0e7)) {
    p_eos = 0.0; // NaN or unbounded pressure: disable the stress for this particle.
  }

  var stress = -dt * 4.0 * inv_dx * inv_dx * vol * p_eos;
  stress = clamp(stress, -1.0e9, 0.0);
  if (!(stress <= 0.0)) {
    stress = 0.0; // NaN guard.
  }

  // --- Grid coordinates ------------------------------------------------------
  let dims_f = vec3<f32>(f32(nx), f32(ny), f32(nz));
  let rel = (p.pos_mass.xyz - params.domain_min_dx.xyz) * inv_dx;
  let gpos = clamp(rel, vec3<f32>(0.0), dims_f - vec3<f32>(1.0));
  let max_base = max(dims_f - vec3<f32>(3.0), vec3<f32>(0.0));
  let base_f = clamp(floor(gpos - vec3<f32>(0.5)), vec3<f32>(0.0), max_base);
  let base = vec3<i32>(base_f);
  // Keep the stencil fraction strictly inside [0.5, 1.5) for non-negative,
  // partition-of-unity weights.
  let fx = clamp(gpos - base_f, vec3<f32>(0.5), vec3<f32>(1.4999999));

  // --- Per-axis weights and derivatives --------------------------------------
  var wx: array<f32, 3>;
  var wy: array<f32, 3>;
  var wz: array<f32, 3>;
  var dwx: array<f32, 3>;
  var dwy: array<f32, 3>;
  var dwz: array<f32, 3>;

  for (var i: i32 = 0; i < 3; i = i + 1) {
    wx[i] = wq(i, fx.x);
    wy[i] = wq(i, fx.y);
    wz[i] = wq(i, fx.z);
    dwx[i] = dwq(i, fx.x);
    dwy[i] = dwq(i, fx.y);
    dwz[i] = dwq(i, fx.z);
  }

  // --- 3x3x3 scatter ---------------------------------------------------------
  for (var oz: i32 = 0; oz < 3; oz = oz + 1) {
    let zc = base.z + oz;
    if (zc < 0 || zc >= nz) {
      continue;
    }
    for (var oy: i32 = 0; oy < 3; oy = oy + 1) {
      let yc = base.y + oy;
      if (yc < 0 || yc >= ny) {
        continue;
      }
      for (var ox: i32 = 0; ox < 3; ox = ox + 1) {
        let xc = base.x + ox;
        if (xc < 0 || xc >= nx) {
          continue;
        }

        let w3 = wx[ox] * wy[oy] * wz[oz];
        if (!(w3 > 0.0)) {
          continue;
        }

        let mass_w = (pmass * inv_cell_rest_mass) * w3;

        let off = vec3<f32>(f32(ox), f32(oy), f32(oz));
        let dpos = (off - fx) * dx;

        // C * dpos, with C rows stored in c0_wet.xyz / c1_age.xyz / c2_flags.xyz.
        let apic = vec3<f32>(dot(c0, dpos), dot(c1, dpos), dot(c2, dpos));

        var vnode = vel + apic;
        if (ms > 0.0) {
          vnode = clamp(vnode, vec3<f32>(-ms), vec3<f32>(ms));
        }

        let grad = vec3<f32>(
          dwx[ox] * wy[oy] * wz[oz],
          wx[ox] * dwy[oy] * wz[oz],
          wx[ox] * wy[oy] * dwz[oz],
        ) * inv_dx;

        let mom = mass_w * vnode + (stress * inv_cell_rest_mass) * grad;

        let cell = u32(xc)
          + u32(yc) * params.grid_dims.x
          + u32(zc) * params.grid_dims.x * params.grid_dims.y;
        let b = cell * 4u;

        atomicAdd(&grid_fixed[b], i32(clamp(mom.x * FIXED_POINT_VEL_SCALE, -MOMENTUM_FIXED_LIMIT, MOMENTUM_FIXED_LIMIT)));
        atomicAdd(&grid_fixed[b + 1u], i32(clamp(mom.y * FIXED_POINT_VEL_SCALE, -MOMENTUM_FIXED_LIMIT, MOMENTUM_FIXED_LIMIT)));
        atomicAdd(&grid_fixed[b + 2u], i32(clamp(mom.z * FIXED_POINT_VEL_SCALE, -MOMENTUM_FIXED_LIMIT, MOMENTUM_FIXED_LIMIT)));
        atomicAdd(&grid_fixed[b + 3u], i32(clamp(mass_w * FIXED_POINT_MASS_SCALE, 0.0, MASS_FIXED_LIMIT)));
      }
    }
  }
}
