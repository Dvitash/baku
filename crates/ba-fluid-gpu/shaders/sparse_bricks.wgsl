// sparse_bricks.wgsl
//
// O(1) page-table sparse 8x8x8 brick activity tracking and GPU indirect
// dispatch argument generation for the ba-fluid GPU pipeline.
//
// Standalone WGSL 1.0: no extensions, no 64-bit integers, no float atomics,
// no #include, no vec3<f32> in any array or struct. This file compiles on its
// own for Vulkan (Linux / RTX 5090), Metal (macOS / Apple M5) and DX12.
//
// ---------------------------------------------------------------------------
// Bricks
// ---------------------------------------------------------------------------
// The domain is diced into 8x8x8 voxel bricks. Brick (bx, by, bz) maps to the
// linear page-table index
//
//     b = bx + by * bricks_x + bz * bricks_x * bricks_y
//
// and to the compact 30-bit key
//
//     key = (bx & 1023) | ((by & 1023) << 10) | ((bz & 1023) << 20)
//
// which is what downstream passes receive through active_bricks[]. They unpack
// it with bx = key & 1023, by = (key >> 10) & 1023, bz = key >> 20. The three
// 10-bit fields cap the domain at 1024 bricks per axis (8192 voxels per axis).
//
// page_table[b] is either 0 (brick inactive this frame) or slot + 1, so the
// table stays zero-initialised and 0 can never be confused with slot 0.
//
// ---------------------------------------------------------------------------
// GpuSparseParams (64 B) field usage
//   grid_dims         = (nx, ny, nz, particle_count)
//                       nx/ny/nz are voxel counts per axis. For the liquid
//                       pass grid_dims.w is the particle count; for the gas
//                       pass it is unused (nx*ny*nz cells are visited).
//   brick_dims        = (bricks_x, bricks_y, bricks_z, 8)
//                       Brick counts per axis. If any of xyz is zero the
//                       shader derives ceil(n / 8) from grid_dims. brick_dims.w
//                       is the brick edge length (8) and is informational.
//   pool              = (max_active_bricks, data_stride_vec4,
//                        reserved, gas_threshold_bits)
//                       max_active_bricks: capacity of active_bricks[]; 0 means
//                         "use arrayLength(active_bricks)".
//                       data_stride_vec4: stride of data_in in vec4<f32> units,
//                         5 for GpuParticle (80 B), 1 for gas scalars (16 B).
//                         0 falls back to 5 for the liquid pass.
//                       reserved: must be 0. The liquid pass always flags the
//                         full 1-brick halo (26 neighbours) as specified.
//                       gas_threshold_bits: bitcast<f32>(x), the density / fuel
//                         / flame cutoff of the gas pass. 0 means "use
//                         GAS_DENSITY_THRESH".
//   domain_min_inv_dx = (min_x, min_y, min_z, inv_dx)
//
// ---------------------------------------------------------------------------
// data_in layout
//   Liquid: data_in[pid * stride + 0].xyz = position of particle pid
//           data_in[pid * stride + 4].w   = c2_flags.w (nonzero => active)
//   Gas:    data_in[cell] = (density, temperature_k, fuel, flame)
//
// ---------------------------------------------------------------------------
// Dispatch order (single command encoder)
//   1. clear_bricks           a 2D split of ceil(total_bricks / 64) workgroups
//                             (one invocation per brick index; see the note
//                             below on 2D dispatch linearization)
//   2. mark_liquid_bricks  or mark_gas_bricks
//                             ceil(particle_count / 64) resp.
//                             ceil(nx*ny*nz / 64) workgroups
//   3. compact_bricks         ceil(total_bricks / 64) workgroups
//   4. write_dispatch_args    exactly 1 workgroup of 1 invocation
//   5. indirect dispatch of brick consumers from dispatch_args
//
// Every brick/element entry point linearizes the global id as
//
//     linear = gid.x + gid.y * (num_workgroups.x * 64)
//
// so the host may split a dispatch wider than
// max_compute_workgroups_per_dimension over Y without dropping work: 64 * 65535
// elements per workgroup row and up to 65535 rows cover 512^3 voxels.
//
// counters[] slots used here: [4] active_brick_count, [5] overflow_flags.
// ---------------------------------------------------------------------------

const BRICK_AXIS: u32       = 8u;      // voxels per brick edge
const BRICK_AXIS_SHIFT: u32 = 3u;      // log2(BRICK_AXIS)
const BRICK_MASK: u32       = 1023u;   // 10-bit brick coordinate field

const DEFAULT_LIQUID_STRIDE: u32  = 5u;     // GpuParticle = 5 * 16 B
const DEFAULT_GAS_THRESH: f32     = 0.01;   // density / fuel / flame cutoff
const GAS_TEMP_THRESH: f32        = 315.0;  // kelvin, roughly 42 C
const OVERFLOW_ACTIVE_BRICKS: u32 = 4u;     // counters[5] bit: active pool full
const FLAG_MARK: u32              = 1u;     // brick_flags[]: brick is active
const FLAG_MAGNITUDE_MASK: u32    = 0x7fffffffu;

struct GpuSparseParams {
    grid_dims: vec4<u32>,          // nx, ny, nz, particle_count
    brick_dims: vec4<u32>,         // bricks_x, bricks_y, bricks_z, 8
    pool: vec4<u32>,               // max_active, data_stride, halo, thresh_bits
    domain_min_inv_dx: vec4<f32>,  // min_x, min_y, min_z, inv_dx
};

@group(0) @binding(0) var<uniform> params: GpuSparseParams;
@group(0) @binding(1) var<storage, read> data_in: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> brick_flags: array<atomic<u32>>;
@group(0) @binding(3) var<storage, read_write> page_table: array<u32>;
@group(0) @binding(4) var<storage, read_write> active_bricks: array<u32>;
@group(0) @binding(5) var<storage, read_write> counters: array<atomic<u32>>;
@group(0) @binding(6) var<storage, read_write> dispatch_args: array<u32>;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// Brick counts per axis: host-provided when valid, else ceil(n / 8).
fn brick_counts() -> vec3<u32> {
    let dims = params.grid_dims.xyz;
    let derived = (dims + vec3<u32>(BRICK_AXIS - 1u)) >> vec3<u32>(BRICK_AXIS_SHIFT);
    let given = params.brick_dims.xyz;
    let use_given = (given.x > 0u) & (given.y > 0u) & (given.z > 0u);
    return select(derived, given, use_given);
}

fn total_brick_count() -> u32 {
    let c = brick_counts();
    return c.x * c.y * c.z;
}

// Linear page-table index of an in-range brick coordinate.
fn brick_index(c: vec3<u32>, counts: vec3<u32>) -> u32 {
    return c.x + c.y * counts.x + c.z * counts.x * counts.y;
}

// Compact 30-bit key handed to downstream brick consumers.
fn brick_key(c: vec3<u32>) -> u32 {
    return (c.x & BRICK_MASK) | ((c.y & BRICK_MASK) << 10u) | ((c.z & BRICK_MASK) << 20u);
}

// data_in stride in vec4<f32> units, particle layout as the fallback.
fn liquid_stride() -> u32 {
    let s = params.pool.y;
    return select(DEFAULT_LIQUID_STRIDE, s, s > 0u);
}

fn gas_threshold() -> f32 {
    let bits = params.pool.w;
    return select(DEFAULT_GAS_THRESH, bitcast<f32>(bits), bits != 0u);
}

fn max_active_bricks() -> u32 {
    let cap = params.pool.x;
    return select(arrayLength(&active_bricks), min(cap, arrayLength(&active_bricks)), cap > 0u);
}

// Live particles: min(requested, what the bound buffer can hold).
fn liquid_element_count(stride: u32) -> u32 {
    let avail = arrayLength(&data_in) / stride;
    let requested = params.grid_dims.w;
    return select(avail, min(requested, avail), requested > 0u);
}

fn gas_element_count() -> u32 {
    let dims = params.grid_dims.xyz;
    let cells = dims.x * dims.y * dims.z;
    return min(cells, arrayLength(&data_in));
}

// Flags one brick, clamped to the brick grid and to the flags buffer.
fn mark_brick(c: vec3<i32>, counts: vec3<u32>, hi: vec3<i32>) {
    let in_range = (c.x >= 0) & (c.x <= hi.x)
                 & (c.y >= 0) & (c.y <= hi.y)
                 & (c.z >= 0) & (c.z <= hi.z);
    if (!in_range) {
        return;
    }
    let b = brick_index(vec3<u32>(u32(c.x), u32(c.y), u32(c.z)), counts);
    if (b < arrayLength(&brick_flags)) {
        atomicStore(&brick_flags[b], FLAG_MARK);
    }
}

// ---------------------------------------------------------------------------
// 1) clear_bricks
//    brick_flags[b] = 0 and page_table[b] = 0 for every brick b < total_bricks.
//    The invocation that owns brick 0 also zeroes counters[4], the active brick
//    count.
// ---------------------------------------------------------------------------
@compute @workgroup_size(64)
fn clear_bricks(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
    let counts = brick_counts();
    if ((counts.x == 0u) | (counts.y == 0u) | (counts.z == 0u)) {
        return;
    }

    let n = total_brick_count();
    let flags_len = min(n, arrayLength(&brick_flags));
    let table_len = min(n, arrayLength(&page_table));
    let b = gid.x + gid.y * (nwg.x * 64u);
    if (b < n) {
        if (b < flags_len) {
            atomicStore(&brick_flags[b], 0u);
        }
        if (b < table_len) {
            page_table[b] = 0u;
        }
    }

    if (b == 0u) {
        if (arrayLength(&counters) > 4u) {
            atomicStore(&counters[4], 0u);
        }
    }
}

// ---------------------------------------------------------------------------
// 2a) mark_liquid_bricks
//     Each active particle flags the brick containing its position plus the 26
//     bricks of its 1-brick neighbourhood (a 3x3x3 block), which gives
//     downstream kernels a conservative halo for trilinear interpolation and
//     neighbour lookups.
// ---------------------------------------------------------------------------
@compute @workgroup_size(64)
fn mark_liquid_bricks(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
    let stride = liquid_stride();
    let count = liquid_element_count(stride);
    if (count == 0u) { return; }

    let counts = brick_counts();
    if ((counts.x == 0u) | (counts.y == 0u) | (counts.z == 0u)) { return; }

    let dims_f = vec3<f32>(params.grid_dims.xyz);
    let origin = params.domain_min_inv_dx.xyz;
    let inv_dx = params.domain_min_inv_dx.w;
    let hi = vec3<i32>(counts) - vec3<i32>(1);
    let data_len = arrayLength(&data_in);

    let pid = gid.x + gid.y * (nwg.x * 64u);
    if (pid < count) {
        let base = pid * stride;
        if (base + 4u < data_len) {
            let pos = data_in[base].xyz;
            let flags = data_in[base + 4u].w;
            let is_active = (bitcast<u32>(flags) & FLAG_MAGNITUDE_MASK) != 0u;

            if (is_active) {
                let rel = (pos - origin) * inv_dx;
                // NaN-safe containment test: every component must pass.
                let inside = all(rel >= vec3<f32>(0.0)) & all(rel < dims_f);

                if (inside) {
                    let center = vec3<i32>(vec3<u32>(floor(rel)) >> vec3<u32>(BRICK_AXIS_SHIFT));
                    let center_ok = (center.x >= 0) & (center.x <= hi.x)
                                  & (center.y >= 0) & (center.y <= hi.y)
                                  & (center.z >= 0) & (center.z <= hi.z);

                    if (center_ok) {
                        for (var dz: i32 = -1; dz <= 1; dz = dz + 1) {
                            for (var dy: i32 = -1; dy <= 1; dy = dy + 1) {
                                for (var dx: i32 = -1; dx <= 1; dx = dx + 1) {
                                    mark_brick(center + vec3<i32>(dx, dy, dz), counts, hi);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 2b) mark_gas_bricks
//     A gas cell is active when density (x), fuel (z) or flame (w) exceed the
//     threshold, or when temperature (y) is above 315 K. The containing brick
//     and its six face-adjacent bricks are flagged so a brick can step its
//     border cells without a second dispatch.
// ---------------------------------------------------------------------------
@compute @workgroup_size(64)
fn mark_gas_bricks(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
    let count = gas_element_count();
    if (count == 0u) { return; }

    let counts = brick_counts();
    if ((counts.x == 0u) | (counts.y == 0u) | (counts.z == 0u)) { return; }

    let dims = params.grid_dims.xyz;
    let thresh = gas_threshold();
    let hi = vec3<i32>(counts) - vec3<i32>(1);

    let cell = gid.x + gid.y * (nwg.x * 64u);
    if (cell < count) {
        let s = data_in[cell];
        let hot = (s.x > thresh) | (s.z > thresh) | (s.w > thresh) | (s.y > GAS_TEMP_THRESH);

        if (hot) {
            let vx = cell % dims.x;
            let vy = (cell / dims.x) % dims.y;
            let vz = cell / (dims.x * dims.y);
            let center = vec3<i32>(vec3<u32>(vx, vy, vz) >> vec3<u32>(BRICK_AXIS_SHIFT));

            let center_ok = (center.x >= 0) & (center.x <= hi.x)
                          & (center.y >= 0) & (center.y <= hi.y)
                          & (center.z >= 0) & (center.z <= hi.z);

            if (center_ok) {
                mark_brick(center, counts, hi);
                // Six face-adjacent halo bricks.
                mark_brick(center + vec3<i32>(1, 0, 0), counts, hi);
                mark_brick(center + vec3<i32>(-1, 0, 0), counts, hi);
                mark_brick(center + vec3<i32>(0, 1, 0), counts, hi);
                mark_brick(center + vec3<i32>(0, -1, 0), counts, hi);
                mark_brick(center + vec3<i32>(0, 0, 1), counts, hi);
                mark_brick(center + vec3<i32>(0, 0, -1), counts, hi);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3) compact_bricks
//     Dense pass over the page table: every flagged brick reserves a slot in
//     active_bricks[] with one atomic, writes its 30-bit key, and gets its
//     page-table entry (slot + 1). Slots beyond capacity set counters[5] bit 2
//     instead of writing out of bounds.
// ---------------------------------------------------------------------------
@compute @workgroup_size(64)
fn compact_bricks(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
    let counts = brick_counts();
    if ((counts.x == 0u) | (counts.y == 0u) | (counts.z == 0u)) { return; }

    let plane = counts.x * counts.y;
    let n = min(total_brick_count(), arrayLength(&brick_flags));
    let table_len = arrayLength(&page_table);
    let cap = max_active_bricks();

    let b = gid.x + gid.y * (nwg.x * 64u);
    if (b < n) {
        if (atomicLoad(&brick_flags[b]) != 0u) {
            let slot = atomicAdd(&counters[4], 1u);
            if (slot < cap) {
                let bx = b % counts.x;
                let by = (b / counts.x) % counts.y;
                let bz = b / plane;
                active_bricks[slot] = brick_key(vec3<u32>(bx, by, bz));
                if (b < table_len) {
                    page_table[b] = slot + 1u;
                }
            } else {
                atomicOr(&counters[5], OVERFLOW_ACTIVE_BRICKS);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4) write_dispatch_args
//     dispatch_args = (x, y, 1, count). The launch is split over both dispatch
//     dimensions so neither one exceeds the 65535u per-dimension limit, and both
//     stay >= 1 so the indirect dispatch is always legal. dispatch_args[3]
//     carries the real brick count for shaders that early-out per invocation.
// ---------------------------------------------------------------------------
@compute @workgroup_size(1)
fn write_dispatch_args(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (any(gid != vec3<u32>(0u))) { return; }

    let args_len = arrayLength(&dispatch_args);
    if (args_len < 1u) { return; }

    let cap = max_active_bricks();
    let count = min(atomicLoad(&counters[4]), cap);

    // Split the launch over X and Y: a row holds at most 65535u workgroups, so
    // a 512x256x256 brick grid (or any larger one) never exceeds the
    // per-dimension limit. Both axes stay >= 1u, keeping the indirect dispatch
    // legal even for an empty pool.
    let y = max((count + 65534u) / 65535u, 1u);
    let x = max((count + y - 1u) / y, 1u);

    dispatch_args[0] = x;
    if (args_len > 1u) { dispatch_args[1] = y; }
    if (args_len > 2u) { dispatch_args[2] = 1u; }
    if (args_len > 3u) { dispatch_args[3] = count; }
}