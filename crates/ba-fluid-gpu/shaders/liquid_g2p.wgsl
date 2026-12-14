// =============================================================================
// liquid_g2p.wgsl
// Standalone portable WGSL 1.0 compute shader (Linux Vulkan / macOS Metal / DX12).
// No includes, no vendor extensions, no 64-bit integers, no float atomics.
// No vec3<f32> inside structs or arrays: vec4<f32> packing only.
//
// Liquid FLIP/APIC particle advection (G2P):
//   * 3x3x3 quadratic B-spline gather of grid velocity (PIC) and previous grid
//     velocity (FLIP delta)
//   * APIC affine matrix C = 4 * inv_dx^2 * sum(w * outer(v_grid, x_grid - x_p))
//   * FLIP/XSPH blend, speed clamp, two swept half-step advection with
//     obstacle SDF push-out (thin-wall tunneling protection)
//   * particle-level wall adhesion micro-sticking (wetness, stuck counter)
//   * closed / open domain face handling, NaN/Inf guards
//   * deterministic secondary whitewater (spray + foam) emission
//
// Entry point: g2p_advect   (workgroup_size 128)
// Grid index : cell_idx(x, y, z) = x + y * nx + z * nx * ny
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
  bounds_flags:      vec4<u32>,   // boundary_mask, substep_index, frame_index, max_particles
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

// -----------------------------------------------------------------------------
// numeric guards (portable: no reliance on isnan/isinf lowering differences)
// -----------------------------------------------------------------------------
fn finite_f32(x: f32) -> bool {
  return (x == x) && (abs(x) < 3.0e38);
}

fn finite_v3(v: vec3<f32>) -> bool {
  return finite_f32(v.x) && finite_f32(v.y) && finite_f32(v.z);
}

fn finite_v4(v: vec4<f32>) -> bool {
  return finite_f32(v.x) && finite_f32(v.y) && finite_f32(v.z) && finite_f32(v.w);
}

fn finite_mat3(m: mat3x3<f32>) -> bool {
  return finite_v3(m[0]) && finite_v3(m[1]) && finite_v3(m[2]);
}

fn mat3_frobenius(m: mat3x3<f32>) -> f32 {
  let c0 = m[0];
  let c1 = m[1];
  let c2 = m[2];
  return sqrt(max(dot(c0, c0) + dot(c1, c1) + dot(c2, c2), 0.0));
}

// -----------------------------------------------------------------------------
// domain helpers
// -----------------------------------------------------------------------------
fn grid_inv_dx() -> f32 {
  let dx = max(params.domain_min_dx.w, 1.0e-9);
  let stored = params.domain_max_inv_dx.w;
  return select(1.0 / dx, stored, stored > 0.0);
}

fn world_to_grid(pos: vec3<f32>) -> vec3<f32> {
  let inv_dx = grid_inv_dx();
  return (pos - params.domain_min_dx.xyz) * inv_dx;
}

// cell_idx(x, y, z) = x + y * nx + z * nx * ny, clamped to the grid.
fn grid_index_clamped(x: i32, y: i32, z: i32) -> u32 {
  let nx = max(i32(params.grid_dims.x), 1);
  let ny = max(i32(params.grid_dims.y), 1);
  let nz = max(i32(params.grid_dims.z), 1);
  let cx = clamp(x, 0, nx - 1);
  let cy = clamp(y, 0, ny - 1);
  let cz = clamp(z, 0, nz - 1);
  let ux = u32(cx);
  let uy = u32(cy);
  let uz = u32(cz);
  return ux + uy * u32(nx) + uz * u32(nx) * u32(ny);
}

// -----------------------------------------------------------------------------
// quadratic (P2) B-spline weights for one axis, particle at fractional offset t
// -----------------------------------------------------------------------------
fn bspline_weights(t: f32) -> vec3<f32> {
  let u = clamp(t, 0.5, 1.5);
  let d0 = 1.5 - u;
  let d1 = u - 1.0;
  let d2 = u - 0.5;
  let w0 = 0.5 * d0 * d0;
  let w1 = 0.75 - d1 * d1;
  let w2 = 0.5 * d2 * d2;
  return vec3<f32>(max(w0, 0.0), max(w1, 0.0), max(w2, 0.0));
}

// -----------------------------------------------------------------------------
// deterministic integer hash (whitewater spray thinning / jitter, no RNG state)
// -----------------------------------------------------------------------------
fn hash_u32(v: u32) -> u32 {
  var x = v;
  x = x ^ (x >> 16u);
  x = x * 2146121005u;
  x = x ^ (x >> 15u);
  x = x * 2221713035u;
  x = x ^ (x >> 16u);
  return x;
}

// -----------------------------------------------------------------------------
// trilinear obstacle SDF sampling (grid space)
// -----------------------------------------------------------------------------
fn sample_sdf_gp(gp_in: vec3<f32>) -> f32 {
  var gp = gp_in;
  if (!finite_v3(gp)) {
    gp = vec3<f32>(0.0);
  }
  gp = clamp(gp, vec3<f32>(-1.0e6), vec3<f32>(1.0e6));

  let f = floor(gp);
  let t = clamp(gp - f, vec3<f32>(0.0), vec3<f32>(1.0));
  let b = vec3<i32>(f);

  let c000 = grid_obs_sdf[grid_index_clamped(b.x,     b.y,     b.z)].w;
  let c100 = grid_obs_sdf[grid_index_clamped(b.x + 1, b.y,     b.z)].w;
  let c010 = grid_obs_sdf[grid_index_clamped(b.x,     b.y + 1, b.z)].w;
  let c110 = grid_obs_sdf[grid_index_clamped(b.x + 1, b.y + 1, b.z)].w;
  let c001 = grid_obs_sdf[grid_index_clamped(b.x,     b.y,     b.z + 1)].w;
  let c101 = grid_obs_sdf[grid_index_clamped(b.x + 1, b.y,     b.z + 1)].w;
  let c011 = grid_obs_sdf[grid_index_clamped(b.x,     b.y + 1, b.z + 1)].w;
  let c111 = grid_obs_sdf[grid_index_clamped(b.x + 1, b.y + 1, b.z + 1)].w;

  let c00 = mix(c000, c100, t.x);
  let c10 = mix(c010, c110, t.x);
  let c01 = mix(c001, c101, t.x);
  let c11 = mix(c011, c111, t.x);
  let c0 = mix(c00, c10, t.y);
  let c1 = mix(c01, c11, t.y);
  return mix(c0, c1, t.z);
}

// Voxel (i, j, k) stores its sample at the CELL CENTER domain_min + (i + 0.5) * dx
// (see collider_sdf.wgsl), so a world position maps to the continuous grid
// coordinate world_to_grid(pos) - 0.5: without the half-cell shift the trilinear
// stencil is offset by half a voxel and every collider is hit half a cell early on
// one side and half a cell late on the other (particles resting inside the wall,
// or hovering next to it).
fn sample_sdf_world(pos: vec3<f32>) -> f32 {
  return sample_sdf_gp(world_to_grid(pos) - vec3<f32>(0.5));
}

// -----------------------------------------------------------------------------
// trilinear obstacle velocity sampling (grid space)
// -----------------------------------------------------------------------------
fn sample_obsvel_gp(gp_in: vec3<f32>) -> vec3<f32> {
  var gp = gp_in;
  if (!finite_v3(gp)) {
    gp = vec3<f32>(0.0);
  }
  gp = clamp(gp, vec3<f32>(-1.0e6), vec3<f32>(1.0e6));

  let f = floor(gp);
  let t = clamp(gp - f, vec3<f32>(0.0), vec3<f32>(1.0));
  let b = vec3<i32>(f);

  let c000 = grid_obs_vel[grid_index_clamped(b.x,     b.y,     b.z)];
  let c100 = grid_obs_vel[grid_index_clamped(b.x + 1, b.y,     b.z)];
  let c010 = grid_obs_vel[grid_index_clamped(b.x,     b.y + 1, b.z)];
  let c110 = grid_obs_vel[grid_index_clamped(b.x + 1, b.y + 1, b.z)];
  let c001 = grid_obs_vel[grid_index_clamped(b.x,     b.y,     b.z + 1)];
  let c101 = grid_obs_vel[grid_index_clamped(b.x + 1, b.y,     b.z + 1)];
  let c011 = grid_obs_vel[grid_index_clamped(b.x,     b.y + 1, b.z + 1)];
  let c111 = grid_obs_vel[grid_index_clamped(b.x + 1, b.y + 1, b.z + 1)];

  let c00 = mix(c000, c100, t.x);
  let c10 = mix(c010, c110, t.x);
  let c01 = mix(c001, c101, t.x);
  let c11 = mix(c011, c111, t.x);
  let c0 = mix(c00, c10, t.y);
  let c1 = mix(c01, c11, t.y);
  return mix(c0, c1, t.z).xyz;
}

fn sample_obsvel_world(pos: vec3<f32>) -> vec3<f32> {
  // Same cell-center shift as sample_sdf_world, so the wall velocity and the SDF
  // normal are gathered from the very same voxels.
  return sample_obsvel_gp(world_to_grid(pos) - vec3<f32>(0.5));
}

// obstacle surface normal in world space from the SDF gradient (points away
// from the solid, i.e. toward increasing distance)
fn sdf_normal_world(pos: vec3<f32>) -> vec3<f32> {
  let dx = max(params.domain_min_dx.w, 1.0e-6);
  let e = dx;
  let gx = sample_sdf_world(pos + vec3<f32>(e, 0.0, 0.0))
         - sample_sdf_world(pos - vec3<f32>(e, 0.0, 0.0));
  let gy = sample_sdf_world(pos + vec3<f32>(0.0, e, 0.0))
         - sample_sdf_world(pos - vec3<f32>(0.0, e, 0.0));
  let gz = sample_sdf_world(pos + vec3<f32>(0.0, 0.0, e))
         - sample_sdf_world(pos - vec3<f32>(0.0, 0.0, e));
  let g = vec3<f32>(gx, gy, gz);
  let gl = length(g);
  let valid = gl > 1.0e-9;
  let inv_gl = select(0.0, 1.0 / max(gl, 1.0e-9), valid);
  let n = g * inv_gl;
  return select(vec3<f32>(0.0, 1.0, 0.0), n, valid);
}

// -----------------------------------------------------------------------------
// main kernel
// -----------------------------------------------------------------------------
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

  // ---------------------------------------------------------------- read state
  var pos = p.pos_mass.xyz;
  var vel = p.vel_vol.xyz;

  if (!finite_v3(pos)) {
    pos = 0.5 * (domain_min + domain_max);
  }
  if (!finite_v3(vel)) {
    vel = vec3<f32>(0.0);
  }

  var gp = world_to_grid(pos);
  if (!finite_v3(gp)) {
    gp = vec3<f32>(0.0);
  }
  gp = clamp(gp, vec3<f32>(-2.0), vec3<f32>(f32(nx) + 2.0, f32(ny) + 2.0, f32(nz) + 2.0));

  // -------------------------------------------------- 3x3x3 B-spline gather (adjoint to liquid_p2g)
  let dims_f = vec3<f32>(f32(nx), f32(ny), f32(nz));
  let gp_clamped = clamp(gp, vec3<f32>(0.0), dims_f - vec3<f32>(1.0));
  let max_base = max(dims_f - vec3<f32>(3.0), vec3<f32>(0.0));
  let base_f = clamp(floor(gp_clamped - vec3<f32>(0.5)), vec3<f32>(0.0), max_base);
  let base = vec3<i32>(base_f);
  let fx = clamp(gp_clamped - base_f, vec3<f32>(0.5), vec3<f32>(1.4999999));
  let wx = bspline_weights(fx.x);
  let wy = bspline_weights(fx.y);
  let wz = bspline_weights(fx.z);

  var v_pic = vec3<f32>(0.0);
  var v_prev = vec3<f32>(0.0);
  var w_sum = 0.0;
  var c_mat = mat3x3<f32>(vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0));

  for (var kz: i32 = 0; kz < 3; kz = kz + 1) {
    for (var ky: i32 = 0; ky < 3; ky = ky + 1) {
      for (var kx: i32 = 0; kx < 3; kx = kx + 1) {
        let w = wx[kx] * wy[ky] * wz[kz];
        if (w <= 1.0e-9) {
          continue;
        }
        let ix = base.x + kx;
        let iy = base.y + ky;
        let iz = base.z + kz;
        let ci = grid_index_clamped(ix, iy, iz);

        let vg4 = grid_vel[ci];
        let vp4 = grid_vel_prev[ci];
        let vg = select(vec3<f32>(0.0), vg4.xyz, finite_v4(vg4));
        let vp = select(vec3<f32>(0.0), vp4.xyz, finite_v4(vp4));

        let dpos_grid = vec3<f32>(f32(kx), f32(ky), f32(kz)) - fx;
        let dpos = dpos_grid * dx;

        v_pic = v_pic + w * vg;
        v_prev = v_prev + w * vp;
        // portable outer product (naga/Metal/DX12 safe): columns are vg * dpos[j]
        let op = mat3x3<f32>(vg * dpos.x, vg * dpos.y, vg * dpos.z);
        c_mat = c_mat + w * op;
        w_sum = w_sum + w;
      }
    }
  }

  if (w_sum > 1.0e-8) {
    let inv_w = 1.0 / w_sum;
    v_pic = v_pic * inv_w;
    v_prev = v_prev * inv_w;
    c_mat = c_mat * (4.0 * inv_dx * inv_dx * inv_w);
  } else {
    v_pic = vel;
    v_prev = vel;
    c_mat = mat3x3<f32>(vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0));
  }

  if (!finite_v3(v_pic)) {
    v_pic = vel;
  }
  if (!finite_v3(v_prev)) {
    v_prev = v_pic;
  }
  if (!finite_mat3(c_mat)) {
    c_mat = mat3x3<f32>(vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0));
  }

  // ------------------------------------------------------- FLIP / PIC blend
  let p_vel = vel;
  let flip = clamp(params.rheology.z, 0.0, 0.95);
  let v_flip = p_vel + (v_pic - v_prev);
  var v_new = mix(v_pic, v_flip, flip);
  if (!finite_v3(v_new)) {
    v_new = vec3<f32>(0.0);
  }

  let max_speed = max(params.rheology.w, 0.0);
  if (max_speed > 1.0e-6) {
    let spd = length(v_new);
    v_new = select(v_new, v_new * (max_speed / max(spd, 1.0e-9)), spd > max_speed);
  } else {
    v_new = clamp(v_new, vec3<f32>(-1.0e6), vec3<f32>(1.0e6));
  }

  // ---------------------------------------------- obstacle field at particle
  let sdf_now = sample_sdf_world(pos);
  let obs_vel_now = sample_obsvel_world(pos);

  // ------------------------------------------------ wall adhesion micro-stick
  var wetness = clamp(p.c0_wet.w, 0.0, 1.0);
  let adhesion_strength = max(params.adhesion_a.x, 0.0);
  let wall_friction = clamp(params.adhesion_a.z, 0.0, 1.0);
  let detach_vel = max(params.adhesion_a.w, 0.0);
  let adhesion_band = max(params.adhesion_b.y, 0.0) * dx;
  var stuck = false;

  if (adhesion_strength > 1.0e-6 && adhesion_band > 1.0e-9 && sdf_now < adhesion_band) {
    let band_t = clamp(1.0 - max(sdf_now, 0.0) / adhesion_band, 0.0, 1.0);
    let adhesive = clamp(adhesion_strength * band_t, 0.0, 1.0);
    let n_wall = sdf_normal_world(pos);

    // bleed tangential kinetic energy into the wall film (micro-sticking)
    let v_rel = v_new - obs_vel_now;
    let vn = dot(v_rel, n_wall);
    let vt = v_rel - n_wall * vn;
    v_new = v_new - vt * clamp(0.25 * adhesive + wall_friction * adhesive * 0.5, 0.0, 0.999);

    // normal hold: resist both inward impact bounce and outward separation below detach_vel
    if (vn < 0.0) {
      v_new = v_new - n_wall * vn * clamp(adhesive, 0.0, 0.99);
    } else if (detach_vel > 1.0e-5 && vn < detach_vel) {
      let hold = clamp(adhesive * exp(-vn / detach_vel), 0.0, 0.95);
      v_new = v_new - n_wall * vn * hold;
    }

    wetness = clamp(wetness + 0.08 * band_t + 0.12 * adhesive, 0.0, 1.0);

    if (length(v_new - obs_vel_now) < detach_vel) {
      // below the detachment threshold the droplet is held by the film
      v_new = mix(v_new, obs_vel_now, clamp(0.5 * adhesive, 0.0, 0.9));
      stuck = true;
    }
  } else {
    wetness = clamp(wetness * 0.97, 0.0, 1.0);
  }

  if (stuck) {
    atomicAdd(&counters[7], 1u);
  }

  // ------------------------------------------ two swept half-step advection
  var new_pos = pos;
  let half_dt = 0.5 * dt;
  let skin = 0.15 * dx;

  for (var step: i32 = 0; step < 2; step = step + 1) {
    if (half_dt <= 0.0) {
      break;
    }
    new_pos = new_pos + v_new * half_dt;

    // swept clamp against the obstacle SDF (prevents thin-wall tunneling)
    let s = sample_sdf_world(new_pos);
    if (s < skin) {
      let n = sdf_normal_world(new_pos);
      new_pos = new_pos + n * (skin - s);

      let wv = sample_obsvel_world(new_pos);
      let v_rel = v_new - wv;
      let vn = dot(v_rel, n);
      if (vn < 0.0) {
        // remove the inward component: slide along the wall
        v_new = v_new - n * vn;
      }
      let v_rel2 = v_new - wv;
      let vt = v_rel2 - n * dot(v_rel2, n);
      v_new = v_new - vt * (wall_friction * 0.5);
    }

    if (!finite_v3(new_pos)) {
      new_pos = pos;
      break;
    }
    if (!finite_v3(v_new)) {
      v_new = vec3<f32>(0.0);
    }
  }

  // final safety resolve after the second half step
  let sdf_post = sample_sdf_world(new_pos);
  if (finite_f32(sdf_post) && sdf_post < skin) {
    let n_post = sdf_normal_world(new_pos);
    let pushed = new_pos + n_post * (skin - sdf_post);
    new_pos = select(new_pos, pushed, finite_v3(pushed));
  }

  // -------------------------------------------------- domain face handling
  let margin = 1.5 * dx;
  let inside_min = domain_min + vec3<f32>(margin);
  let inside_max = domain_max - vec3<f32>(margin);
  let mask = params.bounds_flags.x;

  // Six INDEPENDENT boundary bits, one per face:
  //   bit0 = x_min, bit1 = x_max, bit2 = y_min, bit3 = y_max, bit4 = z_min, bit5 = z_max.
  // Each face is tested on its own. ORing the low and high bit of an axis (the
  // previous form) made a partially closed axis behave as fully closed, so a mask
  // such as the floor-closed / ceiling-open BoundaryMask::open_top() clamped and
  // killed the normal velocity at the OPEN ceiling and liquid could never leave.
  let closed_x_min = (mask & 1u) != 0u;
  let closed_x_max = (mask & 2u) != 0u;
  let closed_y_min = (mask & 4u) != 0u;
  let closed_y_max = (mask & 8u) != 0u;
  let closed_z_min = (mask & 16u) != 0u;
  let closed_z_max = (mask & 32u) != 0u;
  var deactivate = false;

  if (closed_x_min) {
    if (new_pos.x < inside_min.x) {
      new_pos.x = inside_min.x;
      v_new.x = max(v_new.x, 0.0); // no flux into the wall
    }
  } else if (!(new_pos.x > domain_min.x - dx)) {
    deactivate = true;
  }
  if (closed_x_max) {
    if (new_pos.x > inside_max.x) {
      new_pos.x = inside_max.x;
      v_new.x = min(v_new.x, 0.0);
    }
  } else if (!(new_pos.x < domain_max.x + dx)) {
    deactivate = true;
  }

  if (closed_y_min) {
    if (new_pos.y < inside_min.y) {
      new_pos.y = inside_min.y;
      v_new.y = max(v_new.y, 0.0);
    }
  } else if (!(new_pos.y > domain_min.y - dx)) {
    deactivate = true;
  }
  if (closed_y_max) {
    if (new_pos.y > inside_max.y) {
      new_pos.y = inside_max.y;
      v_new.y = min(v_new.y, 0.0);
    }
  } else if (!(new_pos.y < domain_max.y + dx)) {
    deactivate = true;
  }

  if (closed_z_min) {
    if (new_pos.z < inside_min.z) {
      new_pos.z = inside_min.z;
      v_new.z = max(v_new.z, 0.0);
    }
  } else if (!(new_pos.z > domain_min.z - dx)) {
    deactivate = true;
  }
  if (closed_z_max) {
    if (new_pos.z > inside_max.z) {
      new_pos.z = inside_max.z;
      v_new.z = min(v_new.z, 0.0);
    }
  } else if (!(new_pos.z < domain_max.z + dx)) {
    deactivate = true;
  }

  // ------------------------------------------------------- final sanitizing
  if (!finite_v3(new_pos)) {
    new_pos = pos;
  }
  if (!finite_v3(v_new)) {
    v_new = vec3<f32>(0.0);
  }
  if (!finite_f32(dt)) {
    deactivate = true;
  }

  if (max_speed > 1.0e-6) {
    let spd_final = length(v_new);
    v_new = select(v_new, v_new * (max_speed / max(spd_final, 1.0e-9)), spd_final > max_speed);
  } else {
    v_new = clamp(v_new, vec3<f32>(-1.0e6), vec3<f32>(1.0e6));
  }

  // -------------------------------------------------------- speed statistics
  let speed_meas = length(v_new);
  // counters[6] is fixed point in FIXED_POINT_VEL_SCALE (4096) units, the same
  // encoding grid_normalize_and_forces publishes and sanitize_speed decodes.
  let speed_fixed = u32(clamp(speed_meas * 4096.0, 0.0, 1.0e8));
  atomicMax(&counters[6], speed_fixed);

  // ------------------------------------------------- secondary whitewater
  let ww_cap_f = params.whitewater_cfg.w;
  if (ww_cap_f > 0.0) {
    let ww_len = arrayLength(&whitewater);
    let cap = min(u32(clamp(ww_cap_f, 0.0, 1.0e9)), ww_len);
    if (cap > 0u) {
      let emit_vel = max(params.whitewater_cfg.x, 0.0);
      let crest_vel = max(params.whitewater_cfg.y, 0.0);
      let spd_w = length(v_new);

      let surf_d = sample_sdf_world(new_pos);
      let near_surface = abs(surf_d) < 3.0 * dx;

      // velocity gradient magnitude (APIC affine part) as shear / divergence proxy
      let grad_speed = mat3_frobenius(c_mat) * dx * 0.25;
      let dv_grid = length(v_pic - v_prev);
      let high_diff = (grad_speed > max(crest_vel, 1.0e-6)) || (dv_grid > max(crest_vel, 1.0e-6));

      let seed = hash_u32(pid * 747796405u
                        + params.bounds_flags.z * 2891336453u
                        + params.bounds_flags.y * 277803737u);
      // deterministic thinning so the spray stays sparse without any RNG state
      let emit_gate = (seed & 1u) == 0u;

      if (spd_w > emit_vel && (near_surface || high_diff) && emit_gate && (spd_w > 1.0e-4)) {
        // Foam fills the low-speed tail of the emission window on a wet or
        // near-surface body; faster fragments stay spray (kind 0.0). The old test
        // (`spd_w < crest_vel` inside a `spd_w > emit_vel` guard) was dead whenever
        // crest_vel <= emit_vel, so kind 1.0 droplets were never emitted.
        let is_foam: bool =
          (spd_w < emit_vel * 1.45) &&
          (crest_vel > 0.0) &&
          (wetness > 0.1 || near_surface);
        let slot = atomicAdd(&counters[3], 1u);
        if (slot < cap) {
          let jx = f32(seed & 255u) * (1.0 / 255.0) - 0.5;
          let jy = f32((seed >> 8u) & 255u) * (1.0 / 255.0) - 0.5;
          let jz = f32((seed >> 16u) & 255u) * (1.0 / 255.0) - 0.5;
          let jitter = vec3<f32>(jx, jy, jz);
          let spread = jitter * (0.5 * dx);

          // ONE lifetime value feeds both slots: `pos_life.w` is the remaining life
          // and `extra_meta.y` is the initial lifetime (`types::GpuWhitewater::meta`
          // documents y = initial lifetime, used to normalize the fade). The old code
          // stored wetness there, so spray and foam faded against an unrelated number
          // and every emission looked like it lived a different time than it did.
          let ww_life: f32 = select(1.8f, 0.9f, is_foam);
          var ww: GpuWhitewater;
          ww.pos_life = vec4<f32>(new_pos + spread, ww_life);
          ww.vel_kind = vec4<f32>(
            v_new * 0.9 + jitter * (0.15 * spd_w),
            select(0.0f, 1.0f, is_foam)
          );
          ww.extra_meta = vec4<f32>(
            max(dx * 0.6, 1.0e-4),
            ww_life,
            select(0.0f, 1.0f, is_foam),
            f32(seed & 1023u) * (1.0 / 1023.0)
          );
          whitewater[slot] = ww;
        } else {
          // strictly clamp the counter back to the cap and flag the overflow
          atomicMin(&counters[3], cap);
          atomicOr(&counters[5], 2u);
        }
      }
    }
  }

  // ------------------------------------------------------------- write back
  // Bit 1 mirrors the current wall-stick state (`types::GpuParticle` documents
  // bit0 = active, bit1 = stuck), so the stick state reaches the host through the
  // particle buffer instead of being write-only statistics.
  flags = select(flags & ~2u, flags | 2u, stuck);

  if (deactivate) {
    flags = flags & ~1u;
  }

  let c_lim = vec3<f32>(200.0);
  let c_row0 = clamp(vec3<f32>(c_mat[0].x, c_mat[1].x, c_mat[2].x), -c_lim, c_lim);
  let c_row1 = clamp(vec3<f32>(c_mat[0].y, c_mat[1].y, c_mat[2].y), -c_lim, c_lim);
  let c_row2 = clamp(vec3<f32>(c_mat[0].z, c_mat[1].z, c_mat[2].z), -c_lim, c_lim);

  p.pos_mass = vec4<f32>(new_pos, p.pos_mass.w);
  p.vel_vol = vec4<f32>(v_new, p.vel_vol.w);
  p.c0_wet = vec4<f32>(c_row0, clamp(wetness, 0.0, 1.0));
  p.c1_age = vec4<f32>(c_row1, max(p.c1_age.w, 0.0) + dt);
  p.c2_flags = vec4<f32>(c_row2, bitcast<f32>(flags));
  particles[pid] = p;
}
