// gas_advect.wgsl — EmberGen-class 3D GPU smoke / fire / explosion advection & forcing.
// Standalone WGSL 1.0. No extensions, no 64-bit ints, no float atomics, no includes.
//
// Entry points (all @compute @workgroup_size(128)):
//   gas_emit_and_forces   — obstacle masking, emitter injection, combustion,
//                           radiative cooling, dissipation, buoyancy, wind, damping.
//   gas_vorticity         — curl, |omega| gradient, vorticity confinement.
//   gas_advect_forward    — 1st-order trilinear semi-Lagrangian backtrace (vel + scalars).
//   gas_advect_maccormack — 2nd-order MacCormack/BFECC predictor-corrector, single pass,
//                           with strict 8-corner min/max clamping (no ringing, no temp VRAM).

struct GpuGasParams {
  grid_dims: vec4<u32>,          // nx, ny, nz, emitter_count
  domain_min_dx: vec4<f32>,      // min_x, min_y, min_z, dx
  gravity_dt: vec4<f32>,         // gx, gy, gz, dt
  buoyancy_vort: vec4<f32>,      // buoyancy_alpha, buoyancy_beta, ambient_temp_k, vorticity_eps
  dissipation: vec4<f32>,        // density_diss, temp_cooling, fuel_diss, flame_diss
  combustion: vec4<f32>,         // ignition_temp_k, burn_rate, heat_release_k, soot_rate
  expansion_wind: vec4<f32>,     // expansion_rate, wind_x, wind_y, wind_z
  radiative: vec4<f32>,          // rad_cooling, vel_damping, maccormack_f32, time_s
  bounds_flags: vec4<u32>,       // boundary_mask (6 face bits), frame_index, substep_index, sor_parity
  sor_extra: vec4<f32>,          // sor_omega, max_speed, inv_dx, collider_count_f32
};

struct GpuGasEmitter {
  shape_flags: vec4<u32>,        // shape(0=sphere,1=box,2=cylinder,3=jet), active, seed, flags
  pos_radius: vec4<f32>,         // pos_x, pos_y, pos_z, radius
  extents_rate: vec4<f32>,       // ext_x, ext_y, ext_z, rate
  fields: vec4<f32>,             // density, temperature_k, fuel, jet_velocity
};

@group(0) @binding(0) var<uniform> params: GpuGasParams;
@group(0) @binding(1) var<storage, read> vel_in: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> vel_out: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> scalars_in: array<vec4<f32>>;      // x=density, y=temp_k, z=fuel, w=flame
@group(0) @binding(4) var<storage, read_write> scalars_out: array<vec4<f32>>;
@group(0) @binding(5) var<storage, read> emitters: array<GpuGasEmitter>;
@group(0) @binding(6) var<storage, read> grid_obs_sdf: array<vec4<f32>>;    // xyz = SDF gradient, w = SDF value
@group(0) @binding(7) var<storage, read_write> grid_expansion: array<f32>;

const WG_SIZE: u32 = 128u;
const MAX_TEMP_K: f32 = 8000.0;
const MIN_FUEL_IGN: f32 = 1e-4;
const EPS: f32 = 1e-8;

// ---------------------------------------------------------------------------
// Indexing
// ---------------------------------------------------------------------------

fn cell_index(x: u32, y: u32, z: u32, nx: u32, ny: u32) -> u32 {
  return x + y * nx + z * nx * ny;
}

fn idx_to_coord(idx: u32, nx: u32, ny: u32) -> vec3<u32> {
  let z = idx / (nx * ny);
  let rem = idx - z * nx * ny;
  let y = rem / nx;
  let x = rem - y * nx;
  return vec3<u32>(x, y, z);
}

fn clamp_coord(c: vec3<u32>, nx: u32, ny: u32, nz: u32) -> vec3<u32> {
  return vec3<u32>(
    min(c.x, nx - 1u),
    min(c.y, ny - 1u),
    min(c.z, nz - 1u),
  );
}

fn grid_pos(x: u32, y: u32, z: u32) -> vec3<f32> {
  return vec3<f32>(f32(x), f32(y), f32(z));
}

// ---------------------------------------------------------------------------
// Deterministic hashing (integer-only, portable across Vulkan / Metal / DX12)
// ---------------------------------------------------------------------------

fn hash_u32(v_in: u32) -> u32 {
  var v = v_in;
  v = v ^ (v >> 16u);
  v = v * 0x7feb352du;
  v = v ^ (v >> 15u);
  v = v * 0x846ca68bu;
  v = v ^ (v >> 16u);
  return v;
}

fn hash01(x: u32, y: u32, z: u32, seed: u32) -> f32 {
  var h = hash_u32(x ^ 0x9e3779b9u);
  h = hash_u32(h ^ (y + 0x85ebca6bu));
  h = hash_u32(h ^ (z + 0xc2b2ae35u));
  h = hash_u32(h ^ seed);
  return f32(h & 0x00ffffffu) * (1.0 / 16777216.0);
}

fn hash11_signed(x: u32, y: u32, z: u32, seed: u32) -> f32 {
  return hash01(x, y, z, seed) * 2.0 - 1.0;
}

fn smooth_hash11(x: u32, y: u32, z: u32, seed: u32) -> f32 {
  let fx = f32(x & 3u) * 0.25;
  let fy = f32(y & 3u) * 0.25;
  let fz = f32(z & 3u) * 0.25;
  let sx = fx * fx * (3.0 - 2.0 * fx);
  let sy = fy * fy * (3.0 - 2.0 * fy);
  let sz = fz * fz * (3.0 - 2.0 * fz);
  let bx = x >> 2u;
  let by = y >> 2u;
  let bz = z >> 2u;
  let c000 = hash11_signed(bx,      by,      bz,      seed);
  let c100 = hash11_signed(bx + 1u, by,      bz,      seed);
  let c010 = hash11_signed(bx,      by + 1u, bz,      seed);
  let c110 = hash11_signed(bx + 1u, by + 1u, bz,      seed);
  let c001 = hash11_signed(bx,      by,      bz + 1u, seed);
  let c101 = hash11_signed(bx + 1u, by,      bz + 1u, seed);
  let c011 = hash11_signed(bx,      by + 1u, bz + 1u, seed);
  let c111 = hash11_signed(bx + 1u, by + 1u, bz + 1u, seed);
  let c00 = mix(c000, c100, sx);
  let c10 = mix(c010, c110, sx);
  let c01 = mix(c001, c101, sx);
  let c11 = mix(c011, c111, sx);
  return mix(mix(c00, c10, sy), mix(c01, c11, sy), sz);
}

fn turb_vec(x: u32, y: u32, z: u32, seed: u32) -> vec3<f32> {
  let a = smooth_hash11(x, y, z, seed);
  let b = smooth_hash11(x + 17u, y + 53u, z + 97u, seed ^ 0x68bc21ebu);
  let c = smooth_hash11(x + 181u, y + 211u, z + 307u, seed ^ 0x02e5be93u);
  return vec3<f32>(a, b, c);
}

fn safe_normalize(v: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
  let len2 = dot(v, v);
  if (len2 <= 1e-20) {
    return fallback;
  }
  return v * inverseSqrt(len2);
}

fn is_solid(s: f32) -> bool {
  return s <= 0.0;
}

// ---------------------------------------------------------------------------
// Clamped velocity sampling (integer neighbourhood) — used by curl / vorticity.
// ---------------------------------------------------------------------------

fn sample_vel_clamped(xi: i32, yi: i32, zi: i32, nx: i32, ny: i32, nz: i32) -> vec3<f32> {
  let cx = clamp(xi, 0, nx - 1);
  let cy = clamp(yi, 0, ny - 1);
  let cz = clamp(zi, 0, nz - 1);
  let i = u32(cx) + u32(cy) * u32(nx) + u32(cz) * u32(nx) * u32(ny);
  return vel_in[i].xyz;
}

fn curl_mag_clamped(xi: i32, yi: i32, zi: i32, nx: i32, ny: i32, nz: i32, inv2dx: f32) -> f32 {
  let vxp = sample_vel_clamped(xi + 1, yi, zi, nx, ny, nz);
  let vxm = sample_vel_clamped(xi - 1, yi, zi, nx, ny, nz);
  let vyp = sample_vel_clamped(xi, yi + 1, zi, nx, ny, nz);
  let vym = sample_vel_clamped(xi, yi - 1, zi, nx, ny, nz);
  let vzp = sample_vel_clamped(xi, yi, zi + 1, nx, ny, nz);
  let vzm = sample_vel_clamped(xi, yi, zi - 1, nx, ny, nz);

  let dvy_dx = (vxp.y - vxm.y) * inv2dx;
  let dvz_dx = (vxp.z - vxm.z) * inv2dx;
  let dvx_dy = (vyp.x - vym.x) * inv2dx;
  let dvz_dy = (vyp.z - vym.z) * inv2dx;
  let dvx_dz = (vzp.x - vzm.x) * inv2dx;
  let dvy_dz = (vzp.y - vzm.y) * inv2dx;

  let omega = vec3<f32>(
    dvz_dy - dvy_dz,
    dvx_dz - dvz_dx,
    dvy_dx - dvx_dy,
  );
  return length(omega);
}

// ---------------------------------------------------------------------------
// Trilinear samplers over the cell-centred grid (clamped to interior cells).
// ---------------------------------------------------------------------------

fn sample_vel_trilinear(p: vec3<f32>, nx: u32, ny: u32, nz: u32) -> vec3<f32> {
  let hi_bound = vec3<f32>(f32(nx - 1u), f32(ny - 1u), f32(nz - 1u));
  let pc = clamp(p, vec3<f32>(0.0), hi_bound);
  let ic = vec3<u32>(u32(floor(pc.x)), u32(floor(pc.y)), u32(floor(pc.z)));
  let i0 = clamp_coord(ic, nx, ny, nz);
  let i1 = clamp_coord(ic + vec3<u32>(1u), nx, ny, nz);
  let t = pc - grid_pos(i0.x, i0.y, i0.z);

  let c000 = vel_in[cell_index(i0.x, i0.y, i0.z, nx, ny)].xyz;
  let c100 = vel_in[cell_index(i1.x, i0.y, i0.z, nx, ny)].xyz;
  let c010 = vel_in[cell_index(i0.x, i1.y, i0.z, nx, ny)].xyz;
  let c110 = vel_in[cell_index(i1.x, i1.y, i0.z, nx, ny)].xyz;
  let c001 = vel_in[cell_index(i0.x, i0.y, i1.z, nx, ny)].xyz;
  let c101 = vel_in[cell_index(i1.x, i0.y, i1.z, nx, ny)].xyz;
  let c011 = vel_in[cell_index(i0.x, i1.y, i1.z, nx, ny)].xyz;
  let c111 = vel_in[cell_index(i1.x, i1.y, i1.z, nx, ny)].xyz;

  let c00 = mix(c000, c100, t.x);
  let c10 = mix(c010, c110, t.x);
  let c01 = mix(c001, c101, t.x);
  let c11 = mix(c011, c111, t.x);
  let c0 = mix(c00, c10, t.y);
  let c1 = mix(c01, c11, t.y);
  return mix(c0, c1, t.z);
}

fn sample_scalars_trilinear(p: vec3<f32>, nx: u32, ny: u32, nz: u32) -> vec4<f32> {
  let hi_bound = vec3<f32>(f32(nx - 1u), f32(ny - 1u), f32(nz - 1u));
  let pc = clamp(p, vec3<f32>(0.0), hi_bound);
  let ic = vec3<u32>(u32(floor(pc.x)), u32(floor(pc.y)), u32(floor(pc.z)));
  let i0 = clamp_coord(ic, nx, ny, nz);
  let i1 = clamp_coord(ic + vec3<u32>(1u), nx, ny, nz);
  let t = pc - grid_pos(i0.x, i0.y, i0.z);

  let c000 = scalars_in[cell_index(i0.x, i0.y, i0.z, nx, ny)];
  let c100 = scalars_in[cell_index(i1.x, i0.y, i0.z, nx, ny)];
  let c010 = scalars_in[cell_index(i0.x, i1.y, i0.z, nx, ny)];
  let c110 = scalars_in[cell_index(i1.x, i1.y, i0.z, nx, ny)];
  let c001 = scalars_in[cell_index(i0.x, i0.y, i1.z, nx, ny)];
  let c101 = scalars_in[cell_index(i1.x, i0.y, i1.z, nx, ny)];
  let c011 = scalars_in[cell_index(i0.x, i1.y, i1.z, nx, ny)];
  let c111 = scalars_in[cell_index(i1.x, i1.y, i1.z, nx, ny)];

  let c00 = mix(c000, c100, t.x);
  let c10 = mix(c010, c110, t.x);
  let c01 = mix(c001, c101, t.x);
  let c11 = mix(c011, c111, t.x);
  let c0 = mix(c00, c10, t.y);
  let c1 = mix(c01, c11, t.y);
  return mix(c0, c1, t.z);
}

// 8-corner min/max neighbourhoods, used to clamp the MacCormack correction.
struct ScalarBounds {
  lo: vec4<f32>,
  hi: vec4<f32>,
};

struct VelBounds {
  lo: vec3<f32>,
  hi: vec3<f32>,
};

fn scalars_corner_bounds(p: vec3<f32>, nx: u32, ny: u32, nz: u32) -> ScalarBounds {
  let hi_bound = vec3<f32>(f32(nx - 1u), f32(ny - 1u), f32(nz - 1u));
  let pc = clamp(p, vec3<f32>(0.0), hi_bound);
  let ic = vec3<u32>(u32(floor(pc.x)), u32(floor(pc.y)), u32(floor(pc.z)));
  let i0 = clamp_coord(ic, nx, ny, nz);
  let i1 = clamp_coord(ic + vec3<u32>(1u), nx, ny, nz);

  let c000 = scalars_in[cell_index(i0.x, i0.y, i0.z, nx, ny)];
  let c100 = scalars_in[cell_index(i1.x, i0.y, i0.z, nx, ny)];
  let c010 = scalars_in[cell_index(i0.x, i1.y, i0.z, nx, ny)];
  let c110 = scalars_in[cell_index(i1.x, i1.y, i0.z, nx, ny)];
  let c001 = scalars_in[cell_index(i0.x, i0.y, i1.z, nx, ny)];
  let c101 = scalars_in[cell_index(i1.x, i0.y, i1.z, nx, ny)];
  let c011 = scalars_in[cell_index(i0.x, i1.y, i1.z, nx, ny)];
  let c111 = scalars_in[cell_index(i1.x, i1.y, i1.z, nx, ny)];

  var lo = min(min(min(c000, c100), min(c010, c110)), min(min(c001, c101), min(c011, c111)));
  var hi = max(max(max(c000, c100), max(c010, c110)), max(max(c001, c101), max(c011, c111)));

  var b: ScalarBounds;
  b.lo = lo;
  b.hi = hi;
  return b;
}

fn vel_corner_bounds(p: vec3<f32>, nx: u32, ny: u32, nz: u32) -> VelBounds {
  let hi_bound = vec3<f32>(f32(nx - 1u), f32(ny - 1u), f32(nz - 1u));
  let pc = clamp(p, vec3<f32>(0.0), hi_bound);
  let ic = vec3<u32>(u32(floor(pc.x)), u32(floor(pc.y)), u32(floor(pc.z)));
  let i0 = clamp_coord(ic, nx, ny, nz);
  let i1 = clamp_coord(ic + vec3<u32>(1u), nx, ny, nz);

  let c000 = vel_in[cell_index(i0.x, i0.y, i0.z, nx, ny)].xyz;
  let c100 = vel_in[cell_index(i1.x, i0.y, i0.z, nx, ny)].xyz;
  let c010 = vel_in[cell_index(i0.x, i1.y, i0.z, nx, ny)].xyz;
  let c110 = vel_in[cell_index(i1.x, i1.y, i0.z, nx, ny)].xyz;
  let c001 = vel_in[cell_index(i0.x, i0.y, i1.z, nx, ny)].xyz;
  let c101 = vel_in[cell_index(i1.x, i0.y, i1.z, nx, ny)].xyz;
  let c011 = vel_in[cell_index(i0.x, i1.y, i1.z, nx, ny)].xyz;
  let c111 = vel_in[cell_index(i1.x, i1.y, i1.z, nx, ny)].xyz;

  var lo = min(min(min(c000, c100), min(c010, c110)), min(min(c001, c101), min(c011, c111)));
  var hi = max(max(max(c000, c100), max(c010, c110)), max(max(c001, c101), max(c011, c111)));

  var b: VelBounds;
  b.lo = lo;
  b.hi = hi;
  return b;
}

// Push a sampled position out of a solid cell along the stored SDF gradient.
fn resolve_obstacle(p: vec3<f32>, nx: u32, ny: u32, nz: u32) -> vec3<f32> {
  let hi_bound = vec3<f32>(f32(nx - 1u), f32(ny - 1u), f32(nz - 1u));
  var q = clamp(p, vec3<f32>(0.0), hi_bound);
  let ic = vec3<u32>(u32(floor(q.x)), u32(floor(q.y)), u32(floor(q.z)));
  let i0 = clamp_coord(ic, nx, ny, nz);
  let sdf = grid_obs_sdf[cell_index(i0.x, i0.y, i0.z, nx, ny)];
  if (sdf.w > 0.0) {
    return q;
  }
  let n = safe_normalize(sdf.xyz, vec3<f32>(0.0, 1.0, 0.0));
  // Step out of the solid: surface distance (world meters converted to grid
  // cells) plus one cell of clearance.
  let inv_dx = 1.0 / max(params.domain_min_dx.w, EPS);
  q = q + n * ((max(-sdf.w, 0.0) * inv_dx) + 1.0);
  return clamp(q, vec3<f32>(0.0), hi_bound);
}

// ---------------------------------------------------------------------------
// 1) gas_emit_and_forces
// ---------------------------------------------------------------------------
@compute @workgroup_size(128)
fn gas_emit_and_forces(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  let cell_count = nx * ny * nz;
  let idx_flat = gid.x + gid.y * (nwg.x * WG_SIZE);
  if (idx_flat >= cell_count) {
    return;
  }
  let c = idx_to_coord(idx_flat, nx, ny);

  // --- Solid obstacle: fully masked out. ---
  if (is_solid(grid_obs_sdf[idx_flat].w)) {
    vel_out[idx_flat] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    scalars_out[idx_flat] = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    grid_expansion[idx_flat] = 0.0;
    return;
  }

  let dt = params.gravity_dt.w;
  let ambient = params.buoyancy_vort.z;
  let dx = params.domain_min_dx.w;
  let max_speed = params.sor_extra.y;
  let frame = params.bounds_flags.y;
  let substep = params.bounds_flags.z;

  let cell_center = params.domain_min_dx.xyz + (grid_pos(c.x, c.y, c.z) + vec3<f32>(0.5)) * dx;

  var vel = vel_in[idx_flat].xyz;
  var scal = scalars_in[idx_flat];
  var expansion = 0.0;

  // Gravity / buoyancy direction: up = normalize(-gravity).
  let up = safe_normalize(-params.gravity_dt.xyz, vec3<f32>(0.0, 0.0, 1.0));

  // --- Emitter injection with deterministic procedural turbulence. ---
  let emitter_count = params.grid_dims.w;
  let seed_base = hash_u32(frame * 73856093u ^ substep * 19349663u);
  let time_seed = hash_u32(u32(clamp(params.radiative.w * 60.0, 0.0, 4.0e9)) + 1u);
  var inject_density = 0.0;
  var inject_temp = 0.0;
  var inject_fuel = 0.0;
  var inject_vel = vec3<f32>(0.0);

  for (var e: u32 = 0u; e < emitter_count; e = e + 1u) {
    let em = emitters[e];
    if (em.shape_flags.y == 0u) {
      continue;
    }
    // A zero (or negative) emission rate injects nothing at all. Leaving such
    // an emitter in the loop still stamped its temperature through the `max`
    // below, so a "muted" fire emitter kept heating the whole neighbourhood.
    let rate = em.extents_rate.w;
    if (rate <= 0.0) {
      continue;
    }
    let shape = em.shape_flags.x;
    let em_seed = em.shape_flags.z ^ seed_base ^ time_seed;
    let center = em.pos_radius.xyz;
    let radius = max(em.pos_radius.w, EPS);
    let ext = max(em.extents_rate.xyz, vec3<f32>(EPS));
    let rel = cell_center - center;

    // Soft falloff in [0,1]: 1 at the emitter core, 0 outside its volume.
    var w = 0.0;
    if (shape == 0u) {
      // Sphere.
      let d = length(rel);
      w = clamp(1.0 - d / radius, 0.0, 1.0);
    } else if (shape == 1u) {
      // Box: normalized extents.
      let q = abs(rel) / ext;
      w = clamp(1.0 - max(q.x, max(q.y, q.z)), 0.0, 1.0);
    } else if (shape == 2u) {
      // Cylinder: y is the axis, xz the radial plane.
      let radial = length(vec2<f32>(rel.x, rel.z));
      let wr = clamp(1.0 - radial / radius, 0.0, 1.0);
      let wa = clamp(1.0 - abs(rel.y) / ext.y, 0.0, 1.0);
      w = wr * wa;
    } else {
      // Jet: widening cone along the emitter's signed axis, widest at the far
      // end of `extents_rate.xyz`. The host packs a Jet's extents as
      // `direction * plume_radius`, so the normalized extents are exactly its
      // axis: projecting `rel` onto them lets Z- and X-directed jets emit along
      // their own axis instead of always being measured along +Y (which made a
      // horizontal jet a near-empty slab).
      let dir = safe_normalize(em.extents_rate.xyz, up);
      let along = dot(rel, dir);
      let half_len = max(dot(ext, dir), EPS);
      let radial = length(rel - dir * along);
      let tc = clamp(along / half_len, 0.0, 1.0);
      let rad_at = mix(radius * 0.35, radius, tc);
      let wr = clamp(1.0 - radial / max(rad_at, EPS), 0.0, 1.0);
      let wa = clamp(1.0 - abs(along) / half_len, 0.0, 1.0);
      w = wr * wa;
    }

    if (w <= 0.0) {
      continue;
    }

    // Multi-octave coherent billowing turbulence + patchy FBM fuel/smoke pockets
    // (produces organic EmberGen tendrils instead of uniform spherical balloons).
    let tv = turb_vec(c.x, c.y, c.z, em_seed);
    let t2 = turb_vec(c.x * 2u + 7u, c.y * 2u + 13u, c.z * 2u + 29u, em_seed ^ 0x2545f491u);
    let swirl = tv * 0.65 + t2 * 0.35;
    let fbm_n = 0.5 + 0.5 * (0.65 * smooth_hash11(c.x, c.y, c.z, em_seed ^ 0x94d049bbu)
                           + 0.35 * smooth_hash11(c.x * 2u + 19u, c.y * 2u + 23u, c.z * 2u + 31u, em_seed ^ 0x51ed270bu));
    let puff = smoothstep(0.28, 0.85, fbm_n);

    let strength = w * rate * dt;
    inject_density = inject_density + em.fields.x * strength * puff;
    inject_temp = max(inject_temp, em.fields.y * w);
    inject_fuel = inject_fuel + em.fields.z * strength * puff;
    inject_vel = inject_vel + (up * em.fields.w * w + swirl * (em.fields.w * 0.25) * w) * (rate * dt);

    // Spherical blasts also get a radial explosive kick plus two-scale coherent
    // swirl, so the fireball erupts outward and upward into turbulent mushroom
    // plumes instead of a narrow candle pencil.
    if (shape == 0u) {
      let radial = safe_normalize(rel, up);
      let t3 = turb_vec(c.x * 2u + 41u, c.y * 2u + 79u, c.z * 2u + 131u, em_seed ^ 0x7f4a7c15u);
      inject_vel = inject_vel + (radial * (em.fields.w * 0.22 * w * puff) + (swirl * 0.6 + t3 * 0.4) * (em.fields.w * 1.45 * w)) * (rate * dt);
    }
  }

  scal.x = scal.x + inject_density;
  scal.y = max(scal.y, inject_temp);
  scal.z = scal.z + inject_fuel;

  // --- Physical combustion ---
  let ignition = params.combustion.x;
  let burn_rate = params.combustion.y;
  let heat_release = params.combustion.z;
  let soot_rate = params.combustion.w;
  let expansion_rate = params.expansion_wind.x;

  if (scal.y >= ignition && scal.z > MIN_FUEL_IGN) {
    let fuel = scal.z;
    let burned = min(fuel, fuel * burn_rate * dt);
    if (burned > 0.0) {
      scal.z = fuel - burned;
      scal.y = scal.y + burned * heat_release;
      scal.x = scal.x + burned * soot_rate;
      scal.w = clamp(scal.w + burned * 6.0, 0.0, 4.0);
      // Explosive volumetric divergence source (grid units per second).
      expansion = burned * expansion_rate / max(dt, 1e-4);
    }
  }

  // --- Radiative cooling: linear + Stefan-Boltzmann T^4 toward ambient. ---
  let rad_cooling = params.radiative.x;
  let temp_cooling = params.dissipation.y;
  let delta_t = scal.y - ambient;
  if (delta_t > 0.0) {
    let tn = clamp(scal.y / MAX_TEMP_K, 0.0, 1.0);
    let t4 = tn * tn * tn * tn;
    let sigma_term = 4.0 * rad_cooling * delta_t * t4;
    let linear_term = temp_cooling * delta_t;
    scal.y = max(ambient, scal.y - (sigma_term + linear_term) * dt);
  } else {
    scal.y = ambient;
  }

  // --- Dissipation of density / fuel / flame. ---
  let dens_keep = clamp(1.0 - params.dissipation.x * dt, 0.0, 1.0);
  let fuel_keep = clamp(1.0 - params.dissipation.z * dt, 0.0, 1.0);
  let flame_keep = clamp(1.0 - params.dissipation.w * dt, 0.0, 1.0);
  scal.x = max(scal.x * dens_keep, 0.0);
  scal.z = max(scal.z * fuel_keep, 0.0);
  scal.w = max(scal.w * flame_keep, 0.0);

  // --- Thermal buoyancy: (-alpha * rho + beta * (T - Ta)) * up ---
  let buoy_mag = -params.buoyancy_vort.x * scal.x + params.buoyancy_vort.y * (scal.y - ambient);
  var force = up * buoy_mag;

  // --- Wind ---
  force = force + params.expansion_wind.yzw;

  // --- Plume-wide coherent curl turbulence: hot/dense cells keep rolling into
  // crisp Kelvin-Helmholtz billows instead of rising as a smooth column. ---
  if (scal.x > 0.04 || scal.w > 0.04) {
    let p1 = turb_vec(c.x + 11u, c.y + 29u, c.z + 47u, 0x51ed270bu);
    let p2 = turb_vec(c.x * 2u + 5u, c.y * 2u + 17u, c.z * 2u + 37u, 0x9e3779b9u);
    force = force + (p1 * 0.7 + p2 * 0.3) * (params.buoyancy_vort.w * 0.35);
  }

  // --- Integrate forces, inject emitter momentum, damp. ---
  vel = vel + force * dt + inject_vel;
  vel = vel * clamp(1.0 - params.radiative.y * dt, 0.0, 1.0);

  // --- Scalar sanity clamps. ---
  scal.y = clamp(scal.y, ambient, MAX_TEMP_K);
  scal.x = max(scal.x, 0.0);
  scal.z = max(scal.z, 0.0);
  scal.w = max(scal.w, 0.0);

  // --- Speed clamp. ---
  let speed2 = dot(vel, vel);
  let ms2 = max_speed * max_speed;
  if (speed2 > ms2 && speed2 > EPS) {
    vel = vel * (max_speed * inverseSqrt(speed2));
  }

  // --- Boundary handling: one bit per *face*, set = closed wall. ---
  // bit0 = x-, bit1 = x+, bit2 = y-, bit3 = y+, bit4 = z-, bit5 = z+
  // (BoundaryMask::to_bitmask on the host). Testing the two faces of an axis
  // independently is what keeps `open_top()` venting through the ceiling while
  // the floor stays a solid wall; the old per-axis bits sealed the open face
  // too because "either face closed" collapsed both.
  let bmask = params.bounds_flags.x;
  if (c.x == 0u && (bmask & 1u) != 0u && vel.x < 0.0) { vel.x = 0.0; }
  if (c.x == nx - 1u && (bmask & 2u) != 0u && vel.x > 0.0) { vel.x = 0.0; }
  if (c.y == 0u && (bmask & 4u) != 0u && vel.y < 0.0) { vel.y = 0.0; }
  if (c.y == ny - 1u && (bmask & 8u) != 0u && vel.y > 0.0) { vel.y = 0.0; }
  if (c.z == 0u && (bmask & 16u) != 0u && vel.z < 0.0) { vel.z = 0.0; }
  if (c.z == nz - 1u && (bmask & 32u) != 0u && vel.z > 0.0) { vel.z = 0.0; }

  vel_out[idx_flat] = vec4<f32>(vel, 0.0);
  scalars_out[idx_flat] = scal;
  grid_expansion[idx_flat] = expansion;
}

// ---------------------------------------------------------------------------
// 2) gas_vorticity — curl, |omega| gradient, vorticity confinement.
// ---------------------------------------------------------------------------
@compute @workgroup_size(128)
fn gas_vorticity(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  let cell_count = nx * ny * nz;
  let idx_flat = gid.x + gid.y * (nwg.x * WG_SIZE);
  if (idx_flat >= cell_count) {
    return;
  }

  if (is_solid(grid_obs_sdf[idx_flat].w)) {
    vel_out[idx_flat] = vec4<f32>(0.0);
    return;
  }

  let nxi = i32(nx);
  let nyi = i32(ny);
  let nzi = i32(nz);
  let c = idx_to_coord(idx_flat, nx, ny);
  let xi = i32(c.x);
  let yi = i32(c.y);
  let zi = i32(c.z);

  let dx = params.domain_min_dx.w;
  let dt = params.gravity_dt.w;
  let eps = params.buoyancy_vort.w;
  let inv2dx = 1.0 / max(2.0 * dx, EPS);

  let vxp = sample_vel_clamped(xi + 1, yi, zi, nxi, nyi, nzi);
  let vxm = sample_vel_clamped(xi - 1, yi, zi, nxi, nyi, nzi);
  let vyp = sample_vel_clamped(xi, yi + 1, zi, nxi, nyi, nzi);
  let vym = sample_vel_clamped(xi, yi - 1, zi, nxi, nyi, nzi);
  let vzp = sample_vel_clamped(xi, yi, zi + 1, nxi, nyi, nzi);
  let vzm = sample_vel_clamped(xi, yi, zi - 1, nxi, nyi, nzi);

  let dvy_dx = (vxp.y - vxm.y) * inv2dx;
  let dvz_dx = (vxp.z - vxm.z) * inv2dx;
  let dvx_dy = (vyp.x - vym.x) * inv2dx;
  let dvz_dy = (vyp.z - vym.z) * inv2dx;
  let dvx_dz = (vzp.x - vzm.x) * inv2dx;
  let dvy_dz = (vzp.y - vzm.y) * inv2dx;

  let omega = vec3<f32>(
    dvz_dy - dvy_dz,
    dvx_dz - dvz_dx,
    dvy_dx - dvx_dy,
  );

  // Gradient of |omega| via central differences of the curl magnitude.
  let gxp = curl_mag_clamped(xi + 1, yi, zi, nxi, nyi, nzi, inv2dx);
  let gxm = curl_mag_clamped(xi - 1, yi, zi, nxi, nyi, nzi, inv2dx);
  let gyp = curl_mag_clamped(xi, yi + 1, zi, nxi, nyi, nzi, inv2dx);
  let gym = curl_mag_clamped(xi, yi - 1, zi, nxi, nyi, nzi, inv2dx);
  let gzp = curl_mag_clamped(xi, yi, zi + 1, nxi, nyi, nzi, inv2dx);
  let gzm = curl_mag_clamped(xi, yi, zi - 1, nxi, nyi, nzi, inv2dx);

  let grad = vec3<f32>(
    (gxp - gxm) * inv2dx,
    (gyp - gym) * inv2dx,
    (gzp - gzm) * inv2dx,
  );

  let nrm = safe_normalize(grad, vec3<f32>(0.0, 0.0, 0.0));
  let confine = eps * dx * cross(nrm, omega) * dt;

  var v = vel_in[idx_flat].xyz + confine;

  let max_speed = params.sor_extra.y;
  let s2 = dot(v, v);
  let ms2 = max_speed * max_speed;
  if (s2 > ms2 && s2 > EPS) {
    v = v * (max_speed * inverseSqrt(s2));
  }

  vel_out[idx_flat] = vec4<f32>(v, 0.0);
}

// ---------------------------------------------------------------------------
// 3) gas_advect_forward — 1st-order trilinear semi-Lagrangian.
// ---------------------------------------------------------------------------
@compute @workgroup_size(128)
fn gas_advect_forward(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  let cell_count = nx * ny * nz;
  let idx_flat = gid.x + gid.y * (nwg.x * WG_SIZE);
  if (idx_flat >= cell_count) {
    return;
  }
  let c = idx_to_coord(idx_flat, nx, ny);

  if (is_solid(grid_obs_sdf[idx_flat].w)) {
    vel_out[idx_flat] = vec4<f32>(0.0);
    scalars_out[idx_flat] = vec4<f32>(0.0);
    return;
  }

  let dt = params.gravity_dt.w;
  let inv_dx = 1.0 / max(params.domain_min_dx.w, EPS);

  let p0 = grid_pos(c.x, c.y, c.z);
  let v0 = vel_in[idx_flat].xyz;

  // Backtrace in grid space, then keep the sample point out of solids.
  let p_back = resolve_obstacle(p0 - v0 * dt * inv_dx, nx, ny, nz);

  let vel_s = sample_vel_trilinear(p_back, nx, ny, nz);
  let scal_s = sample_scalars_trilinear(p_back, nx, ny, nz);

  let ambient = params.buoyancy_vort.z;
  var s = scal_s;
  s.x = max(s.x, 0.0);
  s.y = clamp(s.y, ambient, MAX_TEMP_K);
  s.z = max(s.z, 0.0);
  s.w = clamp(s.w, 0.0, 4.0);

  vel_out[idx_flat] = vec4<f32>(vel_s, 0.0);
  scalars_out[idx_flat] = s;
}

// ---------------------------------------------------------------------------
// 4) gas_advect_maccormack — 2nd-order BFECC predictor-corrector, single pass.
//    phi_n lives in *_in, the predictor/corrector result goes to *_out.
// ---------------------------------------------------------------------------
@compute @workgroup_size(128)
fn gas_advect_maccormack(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
  let nx = params.grid_dims.x;
  let ny = params.grid_dims.y;
  let nz = params.grid_dims.z;
  let cell_count = nx * ny * nz;
  let idx_flat = gid.x + gid.y * (nwg.x * WG_SIZE);
  if (idx_flat >= cell_count) {
    return;
  }
  let c = idx_to_coord(idx_flat, nx, ny);

  if (is_solid(grid_obs_sdf[idx_flat].w)) {
    vel_out[idx_flat] = vec4<f32>(0.0);
    scalars_out[idx_flat] = vec4<f32>(0.0);
    return;
  }

  let dt = params.gravity_dt.w;
  let inv_dx = 1.0 / max(params.domain_min_dx.w, EPS);
  let blend = clamp(params.radiative.z, 0.0, 1.0);   // 0 = pure semi-Lagrangian, 1 = full BFECC

  let p0 = grid_pos(c.x, c.y, c.z);
  let vel_n = vel_in[idx_flat].xyz;
  let phi_n = scalars_in[idx_flat];

  // --- Predictor: backtrace from p0 and sample. ---
  let p_back = resolve_obstacle(p0 - vel_n * dt * inv_dx, nx, ny, nz);
  let phi_hat_v = sample_vel_trilinear(p_back, nx, ny, nz);
  let phi_hat_s = sample_scalars_trilinear(p_back, nx, ny, nz);

  // --- Backward trace from p_back using the sampled velocity. ---
  let p_fwd = resolve_obstacle(p_back + phi_hat_v * dt * inv_dx, nx, ny, nz);
  let phi_fwd_v = sample_vel_trilinear(p_fwd, nx, ny, nz);
  let phi_fwd_s = sample_scalars_trilinear(p_fwd, nx, ny, nz);

  // --- Error estimate: 0.5 * (phi_n - phi_fwd), applied to the predictor. ---
  let corr_v = (vel_n - phi_fwd_v) * 0.5;
  let corr_s = (phi_n - phi_fwd_s) * 0.5;

  var out_v = phi_hat_v + corr_v * blend;
  var out_s = phi_hat_s + corr_s * blend;

  // --- Strict 8-corner clamp around p_back: zero ringing, zero extra VRAM. ---
  let vb = vel_corner_bounds(p_back, nx, ny, nz);
  let sb = scalars_corner_bounds(p_back, nx, ny, nz);
  out_v = clamp(out_v, vb.lo, vb.hi);
  out_s = clamp(out_s, sb.lo, sb.hi);

  // --- Physical sanity clamps. ---
  let ambient = params.buoyancy_vort.z;
  out_s.x = max(out_s.x, 0.0);                   // density
  out_s.y = clamp(out_s.y, ambient, MAX_TEMP_K); // temperature_k
  out_s.z = max(out_s.z, 0.0);                   // fuel
  out_s.w = clamp(out_s.w, 0.0, 4.0);            // flame

  let max_speed = params.sor_extra.y;
  let s2 = dot(out_v, out_v);
  let ms2 = max_speed * max_speed;
  if (s2 > ms2 && s2 > EPS) {
    out_v = out_v * (max_speed * inverseSqrt(s2));
  }

  vel_out[idx_flat] = vec4<f32>(out_v, 0.0);
  scalars_out[idx_flat] = out_s;
}
