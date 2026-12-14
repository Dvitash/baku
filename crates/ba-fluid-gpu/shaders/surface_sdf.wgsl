// =============================================================================
// surface_sdf.wgsl
//
// Houdini / ILM-grade ANISOTROPIC liquid surface SDF reconstruction with a
// narrow-band, curvature-normalized bilateral smoothing pass.
//
// Standalone WGSL 1.0 (WebGPU core, 100% portable across Linux Vulkan,
// macOS Metal and Windows DX12):
//   * no vendor extensions, no 64-bit integers, no float atomics, no #include
//   * one uniform + five storage bindings (well below the 8-per-stage limit)
//   * no vec3 inside any struct; every GPU struct is explicit vec4 packed
//
// Pipeline (one 128-thread 1-D dispatch per pass, all recorded into a single
// compute pass, in this order):
//   1. clear_surface           dispatch(ceil(cell_count   / 128))
//   2. splat_particles_sdf     dispatch(ceil(particle_cnt / 128))
//   3. finalize_sdf            dispatch(ceil(cell_count   / 128))
//   4. smooth_sdf_narrow_band  dispatch(ceil(cell_count   / 128))  optional,
//      run N times with sdf_a / sdf_b ping-ponged by the host (one Jacobi step
//      per dispatch, so the host controls the iteration count explicitly).
//
// Every entry point declares 128 threads per workgroup, so each dispatch is half
// the workgroups (and half the scheduling overhead) of the earlier 64-thread
// layout. The smoothing pass exits immediately on cells outside the +/-2 band.
//
// Grid indexing follows the shared contract form:
//   cell_idx(x, y, z) = x + y * nx + z * nx * ny
//
// The reconstructed field is a density SDF, not a euclidean distance field:
//   phi = iso_level - sum_i k_i        (negative inside, positive outside)
// which is what marching cubes consumes, and which the smoothing pass
// renormalizes by |grad phi| so the amplitude at the iso-surface is preserved.
// =============================================================================

// -----------------------------------------------------------------------------
// Fixed-point scales (shared with liquid_p2g.wgsl / liquid_grid_update.wgsl).
// -----------------------------------------------------------------------------
const FIXED_POINT_MASS_SCALE: f32 = 65536.0;
const FIXED_POINT_VEL_SCALE: f32 = 4096.0;
const INV_MASS_SCALE: f32 = 1.0 / 65536.0;
const INV_VEL_SCALE: f32 = 1.0 / 4096.0;

// Splat budget: never touch more than +/- 3 voxels per axis per particle, so a
// particle costs at most 343 cell visits even with the most elongated kernel.
const MAX_SPLAT_EXTENT_VOXELS: f32 = 3.0;

// Minimum kernel radius in voxels; keeps the ellipsoid well conditioned.
const MIN_KERNEL_RADIUS_VOXELS: f32 = 0.5;

// Gain on the normalized deviatoric strain magnitude before mapping it onto the
// [1 .. aniso_kr] aspect range. 1.25 saturates (crisp sheets, no metaballs) as
// soon as the local velocity gradient is more than ~80% shear.
const ANISO_GAIN: f32 = 1.25;

// How strongly the APIC stretch axis is pulled toward the velocity direction.
const VELOCITY_AXIS_BLEND: f32 = 0.35;

// Narrow-band half width of the smoothing pass, in field units.
const NARROW_BAND_HALF_WIDTH: f32 = 2.5;

// The correction fades out between these two |phi| values so the band edge
// blends into the copied far field without a visible seam.
const NARROW_BAND_TAPER_START: f32 = 1.2;

// Curvature gain and hard per-pass step limit (field units). Together with the
// 50% magnitude clamp below, a cell can never flip sign and never loses more
// than half of |phi| in one pass, so thin tendrils, rims and single-voxel
// droplets survive any number of iterations.
const CURVATURE_GAIN: f32 = 1.0;
const MAX_CORRECTION: f32 = 0.25;

// |grad phi| floor used when normalizing the Laplacian (avoids a division by 0
// on flat regions where the discrete gradient cancels exactly).
const MIN_GRADIENT_MAG: f32 = 0.15;

// Bilateral kernels. The range sigma is in field units; the velocity sigma is
// scale free (relative to |v|) with an absolute floor so a resting body of
// fluid still smooths.
const SIGMA_RANGE: f32 = 0.6;
const SIGMA_VELOCITY: f32 = 1.0;
const VELOCITY_FLOOR_SQ: f32 = 0.25;

// Neighbour weights never drop below this floor: it keeps the 7-point stencil
// connected across the narrow-band boundary (no stair-step seam at |phi| 2.5).
const MIN_NEIGHBOR_WEIGHT: f32 = 0.05;

const WEIGHT_EPS: f32 = 1e-4;

// Portable finiteness bound. `abs(x) <= FINITE_LIMIT` is false for NaN and for
// +-Inf and true for every finite f32 below 3e38, so it replaces isNan/isInf
// with plain comparisons that every backend lowers identically.
const FINITE_LIMIT: f32 = 3.0e38;
const VEL_MOMENTUM_LIMIT: f32 = 1.5e7;
const STRAIN_ITERATIONS: u32 = 3u;

// -----------------------------------------------------------------------------
// Shared GPU structs (standalone copies of the contract layouts, 16 B aligned).
// GpuParticle = 80 B, GpuSurfaceParams = 64 B.
// -----------------------------------------------------------------------------
struct GpuParticle {
  pos_mass: vec4<f32>,   // xyz = world position (m), w = mass (kg)
  vel_vol: vec4<f32>,    // xyz = velocity (m/s),   w = volume ratio
  c0_wet: vec4<f32>,     // xyz = APIC C row 0,     w = wetness / adhesion
  c1_age: vec4<f32>,     // xyz = APIC C row 1,     w = age (s)
  c2_flags: vec4<f32>,   // xyz = APIC C row 2,     w = flags bitcast
};

struct GpuSurfaceParams {
  grid_dims: vec4<u32>,       // nx, ny, nz, particle_count
  domain_min_dx: vec4<f32>,   // min_x, min_y, min_z, dx
  kernel: vec4<f32>,          // particle_radius_vox, iso_level, aniso_kr, smooth_weight
  caps: vec4<u32>,            // max_vertices, max_triangles, use_anisotropic (0/1), pass_index
};

@group(0) @binding(0) var<uniform> params: GpuSurfaceParams;
@group(0) @binding(1) var<storage, read> particles: array<GpuParticle>;
@group(0) @binding(2) var<storage, read_write> sdf_fixed: array<atomic<i32>>;
@group(0) @binding(3) var<storage, read_write> sdf_a: array<f32>;
@group(0) @binding(4) var<storage, read_write> sdf_b: array<f32>;
@group(0) @binding(5) var<storage, read_write> surf_vel: array<vec4<f32>>;

// -----------------------------------------------------------------------------
// Indexing helpers (shared contract layout).
// -----------------------------------------------------------------------------

// cell_idx(x, y, z) = x + y * nx + z * nx * ny
fn cell_index(x: u32, y: u32, z: u32, nx: u32, ny: u32) -> u32 {
  return x + y * nx + z * nx * ny;
}

// Inverse of cell_index, for a flat 1-D dispatch.
fn cell_coord(idx: u32, nx: u32, ny: u32) -> vec3<u32> {
  let plane: u32 = nx * ny;
  let z: u32 = idx / plane;
  let rem: u32 = idx - z * plane;
  let y: u32 = rem / nx;
  let x: u32 = rem - y * nx;
  return vec3<u32>(x, y, z);
}

// Cells covered by the smallest of the grid size and the bound storage buffers;
// protects against a host that binds a buffer shorter than the grid.
fn surface_cell_count(nx: u32, ny: u32, nz: u32) -> u32 {
  let grid_cells: u32 = nx * ny * nz;
  let by_a: u32 = arrayLength(&sdf_a);
  let by_b: u32 = arrayLength(&sdf_b);
  let by_vel: u32 = arrayLength(&surf_vel);
  let by_fixed: u32 = arrayLength(&sdf_fixed) / 4u;
  let m0: u32 = min(grid_cells, by_a);
  let m1: u32 = min(by_b, by_vel);
  return min(min(m0, m1), by_fixed);
}

// -----------------------------------------------------------------------------
// Numeric helpers.
// -----------------------------------------------------------------------------

fn safe_dir(v: vec3<f32>) -> vec3<f32> {
  let l2: f32 = dot(v, v);
  if (!(l2 > 1e-12)) {
    return vec3<f32>(0.0, 0.0, 0.0);
  }
  return v * inverseSqrt(l2);
}

fn sanitize_vel(v: vec3<f32>) -> vec3<f32> {
  if (!all(abs(v) <= vec3<f32>(FINITE_LIMIT))) {
    return vec3<f32>(0.0, 0.0, 0.0);
  }
  return v;
}

fn sanitize_sdf(v: f32) -> f32 {
  // A cleared cell holds +1.0; that is the neutral value used for garbage reads.
  if (!(abs(v) <= FINITE_LIMIT)) {
    return 1.0;
  }
  return v;
}

// Fixed-point velocity * weight contribution of one (particle, cell) pair.
fn fixed_velocity(component: f32, w: f32) -> i32 {
  let q: f32 = round(component * w * FIXED_POINT_VEL_SCALE);
  return i32(clamp(q, -VEL_MOMENTUM_LIMIT, VEL_MOMENTUM_LIMIT));
}

// Symmetric part of the APIC affine velocity matrix C (the strain-rate tensor).
fn symmetric_strain(p: GpuParticle) -> mat3x3<f32> {
  let c: mat3x3<f32> = mat3x3<f32>(p.c0_wet.xyz, p.c1_age.xyz, p.c2_flags.xyz);
  return (c + transpose(c)) * 0.5;
}

// Deviatoric (traceless) part: pure shear + stretch, with isotropic expansion
// removed so a uniformly expanding parcel does not become anisotropic.
fn deviatoric(m: mat3x3<f32>) -> mat3x3<f32> {
  let tr: f32 = (m[0][0] + m[1][1] + m[2][2]) * (1.0 / 3.0);
  let t: mat3x3<f32> = mat3x3<f32>(
    vec3<f32>(tr, 0.0, 0.0),
    vec3<f32>(0.0, tr, 0.0),
    vec3<f32>(0.0, 0.0, tr),
  );
  return m - t;
}

// Principal stretch axis of the symmetric strain tensor via shifted power
// iteration. The Gershgorin shift makes the deviator positive semi-definite, so
// power iteration converges to the largest algebraic eigenvalue, i.e. the
// direction the fluid is being stretched along. Seeded by the particle velocity.
// Returns (unit axis in .xyz, anisotropy amount 0..1 in .w).
fn principal_stretch_axis(strain: mat3x3<f32>, seed: vec3<f32>) -> vec4<f32> {
  let dev: mat3x3<f32> = deviatoric(strain);
  let d0: vec3<f32> = dev[0];
  let d1: vec3<f32> = dev[1];
  let d2: vec3<f32> = dev[2];

  let frob: f32 = sqrt(dot(d0, d0) + dot(d1, d1) + dot(d2, d2));
  let r0: f32 = abs(d0.x) + abs(d0.y) + abs(d0.z);
  let r1: f32 = abs(d1.x) + abs(d1.y) + abs(d1.z);
  let r2: f32 = abs(d2.x) + abs(d2.y) + abs(d2.z);
  let shift: f32 = max(r0, max(r1, r2)) + 1e-8;

  var it: vec3<f32> = seed;
  if (dot(it, it) > 1e-8) {
    it = safe_dir(it);
  } else {
    // No usable velocity: fall back to the dominant diagonal of the deviator.
    it = vec3<f32>(1.0, 0.0, 0.0);
    let a0: f32 = abs(d0.x);
    let a1: f32 = abs(d1.y);
    let a2: f32 = abs(d2.z);
    if (a1 > a0 && a1 >= a2) {
      it = vec3<f32>(0.0, 1.0, 0.0);
    } else if (a2 > a0 && a2 > a1) {
      it = vec3<f32>(0.0, 0.0, 1.0);
    }
  }

  for (var i: u32 = 0u; i < STRAIN_ITERATIONS; i = i + 1u) {
    let m: vec3<f32> = vec3<f32>(dot(d0, it), dot(d1, it), dot(d2, it)) + shift * it;
    let next: vec3<f32> = safe_dir(m);
    if (dot(next, next) > 0.5) {
      it = next;
    }
  }

  // Anisotropy amount: deviator Frobenius norm over its Gershgorin radius, which
  // maps [0 .. 1] from perfectly isotropic (pure dilation) to pure shear.
  let aniso: f32 = clamp(ANISO_GAIN * frob / shift, 0.0, 1.0);
  return vec4<f32>(it, aniso);
}

// -----------------------------------------------------------------------------
// Pass 1/4: clear_surface
// Zeroes the fixed-point accumulation, seeds both SDF buffers with the cleared
// out-of-fluid value and zeroes the surface velocity field.
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn clear_surface(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx: u32 = params.grid_dims.x;
  let ny: u32 = params.grid_dims.y;
  let nz: u32 = params.grid_dims.z;
  if (nx == 0u || ny == 0u || nz == 0u) {
    return;
  }

  let idx: u32 = gid.x + gid.y * (nwg.x * 128u);
  let cell_count: u32 = surface_cell_count(nx, ny, nz);
  if (idx >= cell_count) {
    return;
  }

  let base: u32 = idx * 4u;
  atomicStore(&sdf_fixed[base + 0u], 0);
  atomicStore(&sdf_fixed[base + 1u], 0);
  atomicStore(&sdf_fixed[base + 2u], 0);
  atomicStore(&sdf_fixed[base + 3u], 0);

  sdf_a[idx] = 1.0;
  sdf_b[idx] = 1.0;
  surf_vel[idx] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
}

// -----------------------------------------------------------------------------
// Pass 2/4: splat_particles_sdf
// Splats the cubic kernel k(r) = max(0, 1 - r^2)^3 for every active particle
// (pid < params.grid_dims.w, active flag bit set, mass > 0, finite position).
//   * isotropic: r = |d| / radius
//   * anisotropic (caps.z != 0): ellipsoid whose long axis is the APIC strain
//     principal stretch axis blended with the velocity direction, aspect ratio
//     clamped to kernel.z (aniso_kr, default 4). The semi axes follow
//     long * short^2 = radius^3 so kernel volume is conserved: sheets and rims
//     flatten crisply instead of bulging into metaballs, and no splat exceeds
//     the +/- 3 voxel dispatch budget.
// Weight goes to sdf_fixed[cell*4 + 0] (65536 = 1.0); velocity * weight goes to
// sdf_fixed[cell*4 + 1..3] (4096 = 1.0).
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn splat_particles_sdf(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx: u32 = params.grid_dims.x;
  let ny: u32 = params.grid_dims.y;
  let nz: u32 = params.grid_dims.z;
  if (nx == 0u || ny == 0u || nz == 0u) {
    return;
  }

  let pid: u32 = gid.x + gid.y * (nwg.x * 128u);
  let active_count: u32 = min(params.grid_dims.w, arrayLength(&particles));
  if (pid >= active_count) {
    return;
  }

  let p: GpuParticle = particles[pid];
  // Bit 0 of c2_flags.w marks an active particle. Deactivated / escaped
  // particles keep stale positions and masses, so splatting them would carve
  // phantom surface geometry into the SDF forever.
  if ((bitcast<u32>(p.c2_flags.w) & 1u) == 0u) {
    return;
  }
  let ppos: vec3<f32> = p.pos_mass.xyz;
  let pmass: f32 = p.pos_mass.w;
  if (!(pmass > 0.0)) {
    return;
  }
  if (!all(abs(ppos) <= vec3<f32>(FINITE_LIMIT))) {
    return;
  }

  let dx: f32 = max(params.domain_min_dx.w, 1e-6);
  let inv_dx: f32 = 1.0 / dx;
  let origin: vec3<f32> = params.domain_min_dx.xyz;
  let base_radius: f32 = max(params.kernel.x, MIN_KERNEL_RADIUS_VOXELS);
  let max_aspect: f32 = max(params.kernel.z, 1.0);
  let pvel: vec3<f32> = sanitize_vel(p.vel_vol.xyz);

  var axis: vec3<f32> = vec3<f32>(0.0, 0.0, 1.0);
  var aspect: f32 = 1.0;

  if (params.caps.z != 0u) {
    let pa: vec4<f32> = principal_stretch_axis(symmetric_strain(p), pvel);
    let stretch_dir: vec3<f32> = safe_dir(pa.xyz);
    if (dot(stretch_dir, stretch_dir) > 0.5) {
      var a: vec3<f32> = stretch_dir;
      let vdir: vec3<f32> = safe_dir(pvel);
      if (dot(a, vdir) < 0.0) {
        a = -a;
      }
      let mixed: vec3<f32> = safe_dir(a + vdir * VELOCITY_AXIS_BLEND);
      if (dot(mixed, mixed) > 0.5) {
        axis = mixed;
      } else {
        axis = a;
      }
      let amount: f32 = clamp(pa.w, 0.0, 1.0);
      if (amount > 0.02) {
        aspect = clamp(1.0 + (max_aspect - 1.0) * amount, 1.0, max_aspect);
      }
    }
  }

  // Volume-conserving semi axes: long * short^2 = base_radius^3.
  var long_r: f32 = base_radius * sqrt(aspect);
  var short_r: f32 = base_radius * sqrt(base_radius / max(long_r, 1e-4));
  if (long_r > MAX_SPLAT_EXTENT_VOXELS) {
    long_r = MAX_SPLAT_EXTENT_VOXELS;
    short_r = min(base_radius * sqrt(base_radius / long_r), base_radius);
  }
  long_r = clamp(long_r, 0.05, MAX_SPLAT_EXTENT_VOXELS);
  short_r = clamp(short_r, 0.05, long_r);

  let inv_long2: f32 = 1.0 / (long_r * long_r);
  let inv_short2: f32 = 1.0 / (short_r * short_r);

  // Particle position in cell-centre index space (cell 0 centre = 0.0).
  let pf: vec3<f32> = (ppos - origin) * inv_dx - vec3<f32>(0.5);
  if (!all(abs(pf) <= vec3<f32>(FINITE_LIMIT))) {
    return;
  }

  let ext: i32 = i32(min(ceil(long_r), MAX_SPLAT_EXTENT_VOXELS));
  let centre: vec3<i32> = vec3<i32>(i32(floor(pf.x)), i32(floor(pf.y)), i32(floor(pf.z)));
  let hi: vec3<i32> = vec3<i32>(i32(nx) - 1, i32(ny) - 1, i32(nz) - 1);

  for (var oz: i32 = -ext; oz <= ext; oz = oz + 1) {
    let cz: i32 = centre.z + oz;
    if (cz < 0 || cz > hi.z) {
      continue;
    }
    for (var oy: i32 = -ext; oy <= ext; oy = oy + 1) {
      let cy: i32 = centre.y + oy;
      if (cy < 0 || cy > hi.y) {
        continue;
      }
      for (var ox: i32 = -ext; ox <= ext; ox = ox + 1) {
        let cx: i32 = centre.x + ox;
        if (cx < 0 || cx > hi.x) {
          continue;
        }

        let d: vec3<f32> = vec3<f32>(pf.x - f32(cx), pf.y - f32(cy), pf.z - f32(cz));
        let par: f32 = dot(d, axis);
        let perp: vec3<f32> = d - axis * par;
        let r2: f32 = par * par * inv_long2 + dot(perp, perp) * inv_short2;
        if (!(r2 < 1.0)) {
          continue;
        }

        let t: f32 = 1.0 - r2;
        let w: f32 = t * t * t;
        if (!(w > 0.0)) {
          continue;
        }

        let cell: u32 = cell_index(u32(cx), u32(cy), u32(cz), nx, ny);
        let base: u32 = cell * 4u;
        let wi: i32 = i32(clamp(round(w * FIXED_POINT_MASS_SCALE), 0.0, FIXED_POINT_MASS_SCALE));

        atomicAdd(&sdf_fixed[base + 0u], wi);
        atomicAdd(&sdf_fixed[base + 1u], fixed_velocity(pvel.x, w));
        atomicAdd(&sdf_fixed[base + 2u], fixed_velocity(pvel.y, w));
        atomicAdd(&sdf_fixed[base + 3u], fixed_velocity(pvel.z, w));
      }
    }
  }
}

// -----------------------------------------------------------------------------
// Pass 3/4: finalize_sdf
// Density -> signed field: phi = iso_level - weight (negative INSIDE the fluid,
// positive OUTSIDE, exactly zero on the isosurface), plus the weight-normalized
// surface velocity (mean particle velocity over the local kernel support).
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn finalize_sdf(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx: u32 = params.grid_dims.x;
  let ny: u32 = params.grid_dims.y;
  let nz: u32 = params.grid_dims.z;
  if (nx == 0u || ny == 0u || nz == 0u) {
    return;
  }

  let idx: u32 = gid.x + gid.y * (nwg.x * 128u);
  let cell_count: u32 = surface_cell_count(nx, ny, nz);
  if (idx >= cell_count) {
    return;
  }

  let base: u32 = idx * 4u;
  let weight: f32 = f32(atomicLoad(&sdf_fixed[base + 0u])) * INV_MASS_SCALE;
  let momentum: vec3<f32> = vec3<f32>(
    f32(atomicLoad(&sdf_fixed[base + 1u])),
    f32(atomicLoad(&sdf_fixed[base + 2u])),
    f32(atomicLoad(&sdf_fixed[base + 3u])),
  ) * INV_VEL_SCALE;

  let inv_weight: f32 = 1.0 / max(weight, WEIGHT_EPS);
  let sdf_value: f32 = params.kernel.y - weight;

  sdf_a[idx] = sdf_value;
  surf_vel[idx] = vec4<f32>(momentum * inv_weight, clamp(weight, 0.0, 1.0));
}

// -----------------------------------------------------------------------------
// Bilateral neighbour weight for the 7-point stencil.
//   * range term: rejects neighbours whose field value differs strongly, which
//     keeps thin sheets, rims, filaments and separate droplets from bleeding
//     into each other.
//   * velocity term: rejects neighbours moving with a different velocity, which
//     keeps breaking crests and diverging sheets sharp while a coherent pool
//     smooths fully.
// Never returns 0, so the stencil stays connected across the narrow-band edge.
// -----------------------------------------------------------------------------
fn neighbor_weight(centre: f32, sample_value: f32, centre_vel: vec3<f32>, sample_vel: vec3<f32>) -> f32 {
  let dr: f32 = sample_value - centre;
  let range_w: f32 = exp(-(dr * dr) / (2.0 * SIGMA_RANGE * SIGMA_RANGE));

  let dv: vec3<f32> = sample_vel - centre_vel;
  let denom: f32 = 2.0 * SIGMA_VELOCITY * SIGMA_VELOCITY * (dot(centre_vel, centre_vel) + VELOCITY_FLOOR_SQ);
  let vel_w: f32 = exp(-dot(dv, dv) / max(denom, 1e-6));

  let w: f32 = range_w * vel_w;
  if (!(w <= 1.0)) {
    return MIN_NEIGHBOR_WEIGHT;
  }
  return max(w, MIN_NEIGHBOR_WEIGHT);
}

// -----------------------------------------------------------------------------
// Pass 4/4: smooth_sdf_narrow_band
// Reads sdf_a, writes sdf_b. Only cells with |phi| < 2.5 are filtered; the far
// field is copied verbatim, so glossy pools smooth cleanly while thin tendrils
// and droplets keep their volume.
//
// Fast path first: a cell whose |phi| is already beyond 2.0 (>= 95% of a liquid
// grid is empty air and deep bulk) is copied through before any neighbour
// lookup, coordinate decode, velocity fetch or gradient evaluation. Those cells
// only cost one load and one store, which is what makes extra Jacobi iterations
// affordable at 128 threads per workgroup.
//
// The isotropic 7-point stencil is a bilateral Laplacian:
//   acc_d / acc_w  ~  (1/6) * laplacian(phi)      (range/velocity weighted)
// and the result is divided by |grad phi| before it is applied. That turns plain
// amplitude diffusion into curvature flow: curvature peaks relax, but the
// signed-distance amplitude near the iso-surface is preserved, so the surface
// neither shrinks nor rounds off. The correction is limited three ways (global
// step cap, 50% of |phi|, smooth_weight) and the |phi| taper at the band edge
// hides the transition into the copied far field.
// -----------------------------------------------------------------------------
@compute @workgroup_size(128)
fn smooth_sdf_narrow_band(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx: u32 = params.grid_dims.x;
  let ny: u32 = params.grid_dims.y;
  let nz: u32 = params.grid_dims.z;
  if (nx == 0u || ny == 0u || nz == 0u) {
    return;
  }

  let idx: u32 = gid.x + gid.y * (nwg.x * 128u);
  let cell_count: u32 = surface_cell_count(nx, ny, nz);
  if (idx >= cell_count) {
    return;
  }

  // Immediate early exit for the bulk of the volume: one load, one store and no
  // neighbour lookup, so ~95% of the grid (empty air and deep bulk) costs
  // nothing. A NaN centre fails the comparison and falls through to the guarded
  // path below, which copies it through unchanged.
  let c: f32 = sdf_a[idx];
  if (abs(c) > 2.0) {
    sdf_b[idx] = c;
    return;
  }

  let centre: f32 = c;
  let smooth_weight: f32 = clamp(params.kernel.w, 0.0, 1.0);

  // Remaining far field (and NaN garbage): copy through untouched.
  if (!(abs(centre) < NARROW_BAND_HALF_WIDTH) || !(smooth_weight > 0.0)) {
    sdf_b[idx] = centre;
    return;
  }

  let co: vec3<u32> = cell_coord(idx, nx, ny);
  let xm: u32 = max(co.x, 1u) - 1u;
  let xp: u32 = min(co.x + 1u, nx - 1u);
  let ym: u32 = max(co.y, 1u) - 1u;
  let yp: u32 = min(co.y + 1u, ny - 1u);
  let zm: u32 = max(co.z, 1u) - 1u;
  let zp: u32 = min(co.z + 1u, nz - 1u);

  let i_xm: u32 = cell_index(xm, co.y, co.z, nx, ny);
  let i_xp: u32 = cell_index(xp, co.y, co.z, nx, ny);
  let i_ym: u32 = cell_index(co.x, ym, co.z, nx, ny);
  let i_yp: u32 = cell_index(co.x, yp, co.z, nx, ny);
  let i_zm: u32 = cell_index(co.x, co.y, zm, nx, ny);
  let i_zp: u32 = cell_index(co.x, co.y, zp, nx, ny);

  let v_xm: f32 = sanitize_sdf(sdf_a[i_xm]);
  let v_xp: f32 = sanitize_sdf(sdf_a[i_xp]);
  let v_ym: f32 = sanitize_sdf(sdf_a[i_ym]);
  let v_yp: f32 = sanitize_sdf(sdf_a[i_yp]);
  let v_zm: f32 = sanitize_sdf(sdf_a[i_zm]);
  let v_zp: f32 = sanitize_sdf(sdf_a[i_zp]);

  let cvel: vec3<f32> = sanitize_vel(surf_vel[idx].xyz);

  let w_xm: f32 = neighbor_weight(centre, v_xm, cvel, sanitize_vel(surf_vel[i_xm].xyz));
  let w_xp: f32 = neighbor_weight(centre, v_xp, cvel, sanitize_vel(surf_vel[i_xp].xyz));
  let w_ym: f32 = neighbor_weight(centre, v_ym, cvel, sanitize_vel(surf_vel[i_ym].xyz));
  let w_yp: f32 = neighbor_weight(centre, v_yp, cvel, sanitize_vel(surf_vel[i_yp].xyz));
  let w_zm: f32 = neighbor_weight(centre, v_zm, cvel, sanitize_vel(surf_vel[i_zm].xyz));
  let w_zp: f32 = neighbor_weight(centre, v_zp, cvel, sanitize_vel(surf_vel[i_zp].xyz));

  let acc_w: f32 = w_xm + w_xp + w_ym + w_yp + w_zm + w_zp;
  if (!(acc_w > 0.0)) {
    sdf_b[idx] = centre;
    return;
  }

  // Weighted mean deviation ~ (1/6) * laplacian(phi).
  let acc_d: f32 = w_xm * (v_xm - centre) + w_xp * (v_xp - centre)
    + w_ym * (v_ym - centre) + w_yp * (v_yp - centre)
    + w_zm * (v_zm - centre) + w_zp * (v_zp - centre);
  let mean_dev: f32 = acc_d / acc_w;

  // Discrete gradient in voxel units, used for the curvature normalization.
  let grad: vec3<f32> = vec3<f32>(
    0.5 * (v_xp - v_xm),
    0.5 * (v_yp - v_ym),
    0.5 * (v_zp - v_zm),
  );
  let grad_mag: f32 = max(length(grad), MIN_GRADIENT_MAG);

  var correction: f32 = mean_dev * CURVATURE_GAIN / grad_mag;

  // Limiter 1: hard per-pass step cap.
  correction = clamp(correction, -MAX_CORRECTION, MAX_CORRECTION);

  // Limiter 2: never lose more than half of |phi| -> no sign flip, no dissolve.
  let magnitude_limit: f32 = 0.5 * abs(centre);
  correction = clamp(correction, -magnitude_limit, magnitude_limit);

  // Limiter 3: smooth taper into the copied far field. smoothstep needs low <
  // high, so the hermite ramp is evaluated explicitly.
  let band: f32 = abs(centre);
  let ramp: f32 = clamp(
    (NARROW_BAND_HALF_WIDTH - band) / (NARROW_BAND_HALF_WIDTH - NARROW_BAND_TAPER_START),
    0.0,
    1.0,
  );
  let taper: f32 = ramp * ramp * (3.0 - 2.0 * ramp);

  var result: f32 = centre + correction * smooth_weight * taper;
  if (!(abs(result) <= FINITE_LIMIT)) {
    result = centre;
  }
  sdf_b[idx] = result;
}
