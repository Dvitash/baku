// whitewater.wgsl
// Standalone WGSL 1.0 compute shader: whitewater (spray / foam / bubble) step.
// No vendor extensions, no 64-bit ints, no float atomics, no includes.
//
// Entry point: step_whitewater  (@workgroup_size(64))
//
// Responsibilities:
//   * lifetime decay / deactivation
//   * spray : ballistic gravity + exponential air drag + wind
//   * foam  : advect with fluid surface velocity + mild gravity
//   * bubble: buoyant rise (-0.6 * g) + fluid drag
//   * speed clamping, then advection (pos += vel * dt) BEFORE the collision test
//   * obstacle SDF push-out with sticky damping or 0.25 restitution bounce
//   * domain exit deactivation, non-finite guards
//
// counters[3] is the per-frame whitewater ring cursor owned by liquid_g2p.wgsl.
// Nothing in this pass may decrement it: a mid-frame decrement lets the next
// emission overwrite droplets that are still alive.

const FIXED_POINT_MASS_SCALE: f32 = 65536.0;
const FIXED_POINT_VEL_SCALE: f32 = 4096.0;

const WW_KIND_SPRAY: f32 = 0.5;
const WW_KIND_FOAM: f32 = 1.5;

const WW_F32_MAX: f32 = 3.402823e38;
const WW_U32_MAX_F: f32 = 4294967040.0;
const WW_RESTITUTION: f32 = 0.25;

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

// 48 B. Third field is `extra_meta`: `meta` is a WGSL reserved keyword.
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

// ---------------------------------------------------------------------------
// Helpers (declared before first use: WGSL declaration-before-use rule)
// ---------------------------------------------------------------------------

fn ww_is_finite(v: f32) -> bool {
  // NaN fails the self-comparison; +/-Inf fails the magnitude bound.
  return (v == v) && (abs(v) < WW_F32_MAX);
}

fn ww_is_vec3_finite(v: vec3<f32>) -> bool {
  return ww_is_finite(v.x) && ww_is_finite(v.y) && ww_is_finite(v.z);
}

// cell_idx(x, y, z) = x + y * nx + z * nx * ny
fn ww_cell_index(c: vec3<i32>, dims: vec3<u32>) -> u32 {
  let nx = max(dims.x, 1u);
  let ny = max(dims.y, 1u);
  let nz = max(dims.z, 1u);
  let cx = u32(clamp(c.x, 0, i32(nx) - 1));
  let cy = u32(clamp(c.y, 0, i32(ny) - 1));
  let cz = u32(clamp(c.z, 0, i32(nz) - 1));
  return cx + cy * nx + cz * nx * ny;
}

// counters[6] = max_speed_fixed (fixed point, FIXED_POINT_VEL_SCALE units).
fn ww_bump_max_speed_fixed(speed: f32, scale: f32) {
  if (arrayLength(&counters) > 6u) {
    let fixed = u32(clamp(speed * scale, 0.0, WW_U32_MAX_F));
    atomicMax(&counters[6], fixed);
  }
}

// ---------------------------------------------------------------------------
// Main kernel
// ---------------------------------------------------------------------------

@compute @workgroup_size(64)
fn step_whitewater(@builtin(global_invocation_id) gid: vec3<u32>) {
  let idx = gid.x;

  let requested = u32(clamp(params.whitewater_cfg.w, 0.0, WW_U32_MAX_F));
  let cap = min(requested, arrayLength(&whitewater));
  if (idx >= cap) {
    return;
  }

  var w = whitewater[idx];

  // Already dead: nothing to integrate.
  if (!(w.pos_life.w > 0.0)) {
    return;
  }

  let dt = params.gravity_dt.w;
  if (!(dt > 0.0) || !ww_is_finite(dt)) {
    return;
  }

  // --- lifetime -------------------------------------------------------------
  var life = w.pos_life.w - dt;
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

  // --- sample fluid velocity / density at the particle cell -----------------
  let cell0 = vec3<i32>(floor((pos - domain_min) * inv_dx));
  let cell0_idx = ww_cell_index(cell0, dims);
  var fluid = vec4<f32>(0.0, 0.0, 0.0, 0.0);
  if (cell0_idx < arrayLength(&grid_vel)) {
    fluid = grid_vel[cell0_idx];
  }
  let fluid_vel = fluid.xyz;
  let fluid_den = clamp(fluid.w, 0.0, 1.0);

  // --- per-kind integration -------------------------------------------------
  if (kind < WW_KIND_SPRAY) {
    // Spray: ballistic gravity + exponential air drag + wind field.
    vel += gravity * dt;
    let air_drag = max(params.whitewater_cfg.z, 0.0);
    let drag = exp(-air_drag * dt);
    vel *= drag;
    vel += params.force_field.xyz * dt;
  } else if (kind < WW_KIND_FOAM) {
    // Foam: advect with the fluid surface velocity + mild gravity.
    let blend = clamp(dt * 6.0 * max(fluid_den, 0.25), 0.0, 1.0);
    vel = mix(vel, fluid_vel, blend);
    vel += gravity * (0.3 * dt);
  } else {
    // Bubble: buoyant rise (-0.6 * g), damped toward the fluid velocity.
    vel += (-0.6 * gravity) * dt;
    let blend = clamp(dt * 4.0, 0.0, 1.0);
    vel = mix(vel, fluid_vel, blend);
  }

  // --- velocity sanity guard ------------------------------------------------
  if (!ww_is_vec3_finite(vel)) {
    vel = vec3<f32>(0.0);
  }

  // --- speed clamp ----------------------------------------------------------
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

  // --- advect with the clamped velocity -------------------------------------
  // Integration runs BEFORE the obstacle collision and the domain-exit test:
  // previously the particle only ever received a velocity and never moved, so
  // spray, foam and bubbles stayed welded to the surface they were emitted from.
  pos += vel * dt;
  if (!ww_is_vec3_finite(pos)) {
    w.pos_life = vec4<f32>(w.pos_life.xyz, 0.0);
    w.vel_kind = vec4<f32>(vec3<f32>(0.0), kind);
    whitewater[idx] = w;
    return;
  }

  // --- obstacle collision ---------------------------------------------------
  let cell1 = vec3<i32>(floor((pos - domain_min) * inv_dx));
  let sdf_idx = ww_cell_index(cell1, dims);
  if (sdf_idx < arrayLength(&grid_obs_sdf)) {
    let s = grid_obs_sdf[sdf_idx];
    let d = s.w;
    let raw_n = s.xyz;
    let n_len = length(raw_n);
    let up = vec3<f32>(0.0, 1.0, 0.0);
    // select(false_value, true_value, condition)
    let normal = select(up, raw_n / max(n_len, 1e-6), n_len > 1e-6);

    let margin = 0.1 * dx;
    if (d < margin) {
      // Push the particle out of the obstacle along the SDF gradient.
      pos += normal * (margin - d);

      let sticky = params.adhesion_a.x > 0.0;
      let vn = dot(vel, normal);
      if (sticky) {
        // Sticky damping: tangential wall friction + kill inward normal motion.
        let fric = clamp(params.adhesion_a.z * dt, 0.0, 1.0);
        vel *= (1.0 - fric);
        if (vn < 0.0) {
          vel -= normal * vn;
        }
      } else {
        // Elastic bounce with 0.25 restitution.
        if (vn < 0.0) {
          vel -= normal * ((1.0 + WW_RESTITUTION) * vn);
        }
      }
    }
  }

  // --- non-finite guard -----------------------------------------------------
  if (!ww_is_vec3_finite(pos) || !ww_is_vec3_finite(vel)) {
    w.pos_life = vec4<f32>(w.pos_life.xyz, 0.0);
    w.vel_kind = vec4<f32>(vec3<f32>(0.0), kind);
    whitewater[idx] = w;
    return;
  }

  // --- domain exit ----------------------------------------------------------
  if (pos.x < domain_min.x || pos.y < domain_min.y || pos.z < domain_min.z ||
      pos.x > domain_max.x || pos.y > domain_max.y || pos.z > domain_max.z) {
    w.pos_life = vec4<f32>(pos, 0.0);
    w.vel_kind = vec4<f32>(vel, kind);
    whitewater[idx] = w;
    return;
  }

  // --- write back -----------------------------------------------------------
  w.pos_life = vec4<f32>(pos, life);
  w.vel_kind = vec4<f32>(vel, kind);
  whitewater[idx] = w;
}