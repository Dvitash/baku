// ============================================================================
// morton_sort.wgsl — GPU Morton Z-order spatial particle sorting
// ----------------------------------------------------------------------------
// Standalone, portable WGSL 1.0 compute shader (Linux Vulkan, macOS Metal,
// Windows DX12). No vendor extensions, no 64-bit integers, no float atomics,
// no includes.
//
// Pipeline (dispatched from the host):
//   1) compute_morton_keys — one dispatch, workgroup_count.x = ceil(padded/64)
//   2) bitonic_sort_step   — dispatched once per (k_stage, j_step) pair:
//                            for k = 2,4,8,... < padded:
//                              for j = k/2, k/4, ... 1:
//                                counts.z = k, counts.w = j
//   3) reorder_particles   — one dispatch, gathers payloads into sorted order
//
// Determinism: keys are (morton30, orig_idx) compared lexicographically, so
// equal Morton codes are ordered by original particle index. A bitonic network
// over a total order is a deterministic permutation — identical results on
// every backend, every run.
// ============================================================================

// ----------------------------------------------------------------------------
// Shared structs (byte-compatible with the host-side Rust mirrors)
// ----------------------------------------------------------------------------

// 80 bytes.
struct GpuParticle {
  pos_mass: vec4<f32>,   // pos.xyz, mass
  vel_vol: vec4<f32>,    // vel.xyz, volume
  c0_wet: vec4<f32>,     // color.rgb, wetness
  c1_age: vec4<f32>,     // age, temperature, phase, foam
  c2_flags: vec4<f32>,   // flags.a, flags.b, reserved, reserved
};

// 48 bytes, 16-byte aligned: 3 * vec4 = 48.
struct SortParams {
  counts: vec4<u32>,            // particle_count, padded_pow2, k_stage, j_step
  domain_min_inv_dx: vec4<f32>, // min_x, min_y, min_z, inv_dx
  grid_dims: vec4<u32>,         // nx, ny, nz, pad
};

// ----------------------------------------------------------------------------
// Bindings (4 of the 8 permitted storage/uniform slots)
// ----------------------------------------------------------------------------

@group(0) @binding(0) var<uniform> params: SortParams;
@group(0) @binding(1) var<storage, read> particles_in: array<GpuParticle>;
@group(0) @binding(2) var<storage, read_write> particles_out: array<GpuParticle>;
@group(0) @binding(3) var<storage, read_write> keys: array<vec2<u32>>; // x = morton30, y = orig_idx

// ----------------------------------------------------------------------------
// Constants
// ----------------------------------------------------------------------------

const EMPTY_KEY: u32 = 0xFFFFFFFFu;
const MORTON_MAX_COORD: u32 = 1023u;   // (1 << 10) - 1, 10 bits per axis
const MORTON_MASK: u32 = 0x3FFFFFFFu;  // 30 valid bits

// ----------------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------------

// Clamped, NaN-safe quantization of one world-space axis to a 10-bit grid cell.
// The result is always in [0, min(dim - 1, 1023)].
fn grid_coord(component: f32, domain_min: f32, inv_dx: f32, dim: u32) -> u32 {
  let dim_safe: u32 = max(dim, 1u);
  let hi_u: u32 = min(dim_safe - 1u, MORTON_MAX_COORD);
  let hi: f32 = f32(hi_u);

  var t: f32 = (component - domain_min) * inv_dx;

  // NaN would poison clamp(); treat it as the domain minimum. +/- infinity is
  // absorbed correctly by clamp() itself.
  if (!(t == t)) {
    t = 0.0;
  }

  t = clamp(t, 0.0, hi);
  // t is non-negative and <= an exactly representable integer, so u32() == floor.
  let c: u32 = u32(t);
  return min(c, hi_u);
}

// Spreads the low 10 bits of `n` into every third bit (bits 0,3,6,...,27).
fn part1by2(n_in: u32) -> u32 {
  var n: u32 = n_in & 0x000003FFu;
  n = (n | (n << 16u)) & 0x030000FFu;
  n = (n | (n << 8u)) & 0x0300F00Fu;
  n = (n | (n << 4u)) & 0x030C30C3u;
  n = (n | (n << 2u)) & 0x09249249u;
  return n;
}

// 30-bit Morton (Z-order) code:
//   x -> bits 0,3,6,...,  y -> bits 1,4,7,...,  z -> bits 2,5,8,...
fn morton30(cx: u32, cy: u32, cz: u32) -> u32 {
  let mx: u32 = part1by2(cx);
  let my: u32 = part1by2(cy);
  let mz: u32 = part1by2(cz);
  return (mx | (my << 1u) | (mz << 2u)) & MORTON_MASK;
}

// Lexicographic ordering on (morton30, orig_idx): true when a sorts after b.
fn key_greater(a: vec2<u32>, b: vec2<u32>) -> bool {
  if (a.x != b.x) {
    return a.x > b.x;
  }
  return a.y > b.y;
}

// ----------------------------------------------------------------------------
// Pass 1 — compute Morton keys and the identity permutation
// ----------------------------------------------------------------------------

@compute @workgroup_size(64)
fn compute_morton_keys(@builtin(global_invocation_id) gid: vec3<u32>) {
  let idx: u32 = gid.x;
  let particle_count: u32 = params.counts.x;
  let padded: u32 = params.counts.y;

  if (idx >= padded) {
    return;
  }

  var key: u32 = EMPTY_KEY;

  if (idx < particle_count) {
    let pos: vec3<f32> = particles_in[idx].pos_mass.xyz;

    let min_v: vec3<f32> = params.domain_min_inv_dx.xyz;
    let inv_dx: f32 = params.domain_min_inv_dx.w;
    let dims: vec3<u32> = params.grid_dims.xyz;

    let cx: u32 = grid_coord(pos.x, min_v.x, inv_dx, dims.x);
    let cy: u32 = grid_coord(pos.y, min_v.y, inv_dx, dims.y);
    let cz: u32 = grid_coord(pos.z, min_v.z, inv_dx, dims.z);

    key = morton30(cx, cy, cz);
  }

  // Padding slots get EMPTY_KEY plus their own index, which keeps the network a
  // total order and sends the placeholders to the tail of an ascending pass.
  keys[idx] = vec2<u32>(key, idx);
}

// ----------------------------------------------------------------------------
// Pass 2 — one bitonic compare-and-swap step
// ----------------------------------------------------------------------------

@compute @workgroup_size(64)
fn bitonic_sort_step(@builtin(global_invocation_id) gid: vec3<u32>) {
  let idx: u32 = gid.x;
  let padded: u32 = params.counts.y;
  let k_stage: u32 = params.counts.z;
  let j_step: u32 = params.counts.w;

  if (idx >= padded) {
    return;
  }
  if (j_step == 0u) {
    return; // degenerate dispatch: nothing to compare
  }

  let ixj: u32 = idx ^ j_step;

  // Only the lower element of each compare pair performs the swap.
  if (ixj <= idx) {
    return;
  }
  if (ixj >= padded) {
    return; // unreachable for power-of-two sizes; kept as a hard guard
  }

  // Direction: ascending inside the first half of the k-block, descending in
  // the second half.
  let ascending: bool = (idx & k_stage) == 0u;

  let ka: vec2<u32> = keys[idx];
  let kb: vec2<u32> = keys[ixj];

  // select(false_value, true_value, condition)
  //   ascending  -> swap when ka sorts after kb (push the smaller element down)
  //   descending -> swap when kb sorts after ka (push the larger element down)
  let need_swap: bool = select(
    key_greater(kb, ka),
    key_greater(ka, kb),
    ascending,
  );

  if (need_swap) {
    keys[idx] = kb;
    keys[ixj] = ka;
  }
}

// ----------------------------------------------------------------------------
// Pass 3 — gather particles into Morton order
// ----------------------------------------------------------------------------

@compute @workgroup_size(64)
fn reorder_particles(@builtin(global_invocation_id) gid: vec3<u32>) {
  let idx: u32 = gid.x;
  let particle_count: u32 = params.counts.x;

  if (idx >= particle_count) {
    return;
  }

  let src: u32 = keys[idx].y;
  if (src >= particle_count) {
    return; // a padding placeholder landed here; leave the slot untouched
  }

  particles_out[idx] = particles_in[src];
}