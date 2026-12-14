//! Hybrid APIC/FLIP liquid solver: MLS-MPM P2G, fixed-point grid, implicit
//! viscosity, Red-Black SOR pressure projection, G2P advection with wall
//! adhesion, whitewater emission and Morton sorting.
//!
//! [`GpuLiquidSolver`] owns every buffer, pipeline and bind group of the liquid
//! pipeline and binds the standalone WGSL shaders exactly as they are written
//! (no string splicing, no uniform re-interpretation):
//!
//! * `shaders/liquid_p2g.wgsl` — `clear_grid`, `p2g_scatter`
//!   - `@binding(0)` uniform `GpuSimParams`
//!   - `@binding(1)` storage read `array<GpuParticle>`
//!   - `@binding(2)` storage read-write `array<atomic<i32>>` fixed-point grid
//!   - `@binding(3)` storage read `array<vec4<f32>>` obstacle SDF
//! * `shaders/liquid_grid_update.wgsl` — `grid_normalize_and_forces`,
//!   `grid_viscosity_rb`
//!   - `@binding(0)` uniform `GpuSimParams`
//!   - `@binding(1)` storage read `array<i32>` fixed-point grid
//!   - `@binding(2)` storage read-write `array<vec4<f32>>` velocity + mass
//!   - `@binding(3)` storage read-write `array<vec4<f32>>` previous velocity
//!   - `@binding(4)` storage read `array<vec4<f32>>` obstacle SDF
//!   - `@binding(5)` storage read `array<vec4<f32>>` obstacle velocity
//!   - `@binding(6)` storage read-write `array<atomic<u32>>` counters
//! * `shaders/pressure_solve.wgsl` — `compute_divergence`,
//!   `pressure_sor_red`, `pressure_sor_black`, `subtract_pressure_gradient`
//!   - `@binding(0)` uniform `GpuPressureParams`
//!   - `@binding(1)` storage read-write velocity
//!   - `@binding(2)` storage read-write pressure
//!   - `@binding(3)` storage read-write divergence
//!   - `@binding(4)` storage read obstacle SDF
//!   - `@binding(5)` storage read obstacle velocity
//!   - `@binding(6)` storage read volumetric expansion
//! * `shaders/liquid_g2p.wgsl` — `g2p_advect`
//!   - `@binding(0)` uniform `GpuSimParams`
//!   - `@binding(1)` storage read-write `array<GpuParticle>`
//!   - `@binding(2)` storage read grid velocity
//!   - `@binding(3)` storage read previous grid velocity
//!   - `@binding(4)` storage read obstacle SDF
//!   - `@binding(5)` storage read obstacle velocity
//!   - `@binding(6)` storage read-write `array<GpuWhitewater>`
//!   - `@binding(7)` storage read-write counters
//! * `shaders/whitewater.wgsl` — `step_whitewater`
//!   - `@binding(0)` uniform `GpuSimParams`
//!   - `@binding(1)` storage read-write whitewater
//!   - `@binding(2)` storage read grid velocity
//!   - `@binding(3)` storage read obstacle SDF
//!   - `@binding(4)` storage read-write counters
//! * `shaders/morton_sort.wgsl` — `compute_morton_keys`,
//!   `bitonic_sort_step`, `reorder_particles`
//!   - `@binding(0)` uniform `GpuSortParams`
//!   - `@binding(1)` storage read particles in
//!   - `@binding(2)` storage read-write particles out
//!   - `@binding(3)` storage read-write `array<vec2<u32>>` keys
//! * `shaders/collider_sdf.wgsl` — `voxelize_colliders`
//!   - `@binding(0)` uniform `GpuColliderParams`
//!   - `@binding(1)` storage read `array<GpuColliderPrim>`
//!   - `@binding(2)` storage read-write obstacle SDF
//!   - `@binding(3)` storage read-write obstacle velocity
//!
//! # One encoder, one submit
//!
//! A frame is split into CFL-adaptive substeps and **every** substep is encoded
//! into one [`wgpu::CommandEncoder`] that is submitted once. The next substep
//! therefore always sees exactly the buffers the previous one wrote.
//!
//! Uniform data is the exception: `Queue::write_buffer` executes *before* the
//! whole submission, so a single uniform block cannot carry a different
//! `substep_index` (or Red-Black parity) per pass. This module therefore
//! allocates a per-substep uniform slab and binds a distinct aligned slot for
//! every substep. The Red-Black passes are the sharpest case:
//!
//! * viscosity parity is `substep_index & 1` in `grid_viscosity_rb`, so each
//!   substep owns three `GpuSimParams` slots (exact index, parity 0, parity 1)
//!   and the sweeps alternate the parity slots *inside* the single encoder;
//! * pressure parity is `flags.y`, so the `compute_divergence`/SOR/gradient
//!   passes bind two pre-written `GpuPressureParams` slots (parity 0 and 1) and
//!   alternate them across the SOR sweeps.
//!
//! # Flat versus lattice dispatch
//!
//! The pressure, whitewater, sorting and particle passes consume a flat
//! `global_invocation_id.x` cell/particle index. The grid-update entry points
//! and `collider_sdf.wgsl` index the lattice as `x + y * nx + z * nx * ny` and
//! use `gid.x/y/z` as the voxel coordinate, so they are dispatched as
//! `(pad_nx / 64, ny, nz)` workgroups. The X resolution is padded up to a
//! multiple of the 64-wide workgroup so those entries see one invocation per
//! voxel with no out-of-lattice spill; the padding columns are ghost cells with
//! no particle mass, so they never carry fluid. Every flat pass linearizes
//! `gid.x + gid.y * num_workgroups.x * 64`, so a grid too large for one
//! dispatch dimension is launched as a 2D `(x, y, 1)` grid instead.
//!
use std::mem::size_of;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Instant;

use bytemuck::{bytes_of, cast_slice};

use crate::collider::{Collider, ColliderShape, SDF_FAR, voxelize_triangle_meshes_cpu};
use crate::config::{BoundaryMask, DomainConfig, LiquidConfig, SolverMode};
use crate::error::{FluidError, FluidResult};
use crate::gpu_context::GpuContext;
use crate::types::{
    FIXED_POINT_VEL_SCALE, GpuColliderParams, GpuColliderPrim, GpuCounters, GpuParticle,
    GpuPressureParams, GpuSimParams, GpuSortParams, GpuWhitewater,
};

/// Compute workgroup size of the lattice, whitewater, collider and Morton
/// entry points this solver dispatches.
const WORKGROUP_SIZE: u32 = 64;

/// Compute workgroup size of the flat grid and particle entry points:
/// liquid_p2g.wgsl (clear_grid, p2g_scatter), pressure_solve.wgsl (all four
/// entry points) and liquid_g2p.wgsl (g2p_advect).
///
/// 128 threads per group halves the dispatch count of the cell-heavy passes
/// while still fitting every supported adapter (256 threads per group min).
const GRID_WORKGROUP_SIZE: u32 = 128;

/// Frames between two Morton re-sorts. The particle order is amortized across
/// frames instead of being rebuilt after every substep.
const SORT_INTERVAL_FRAMES: u32 = 4;

/// Upper bound on analytic collider primitives packed into one upload.
const MAX_LIQUID_COLLIDERS: usize = 4_096;

/// Storage buffers a single compute stage must be able to bind.
///
/// The widest layout of the pipeline is `liquid_g2p.wgsl` (bindings 1..=7, i.e.
/// seven storage buffers); the WebGPU baseline guarantees eight. Requiring the
/// baseline here turns a downlevel adapter into a clean
/// [`FluidError::GpuUnavailable`] instead of a panic deep inside pipeline
/// validation.
const MIN_STORAGE_BUFFERS: u32 = 8;

/// Bytes per particle, derived from the WGSL layout (5 x `vec4<f32>`).
const PARTICLE_STRIDE: u64 = size_of::<GpuParticle>() as u64;
/// Bytes per whitewater particle (3 x `vec4<f32>`).
const WHITEWATER_STRIDE: u64 = size_of::<GpuWhitewater>() as u64;
/// Bytes per `vec2<u32>` Morton key.
const KEY_STRIDE: u64 = 8;

/// FNV-1a 64-bit offset basis (collider fingerprint).
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

const _: () = assert!(WORKGROUP_SIZE == 64);
const _: () = assert!(GRID_WORKGROUP_SIZE == 128);
const _: () = assert!(PARTICLE_STRIDE == 80);
const _: () = assert!(WHITEWATER_STRIDE == 48);

/// Per-frame timing, occupancy and health reported by
/// [`GpuLiquidSolver::step_frame`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StepStats {
    /// Substeps executed for the frame (CFL-clamped to the configured range).
    pub substeps: u32,
    /// Live particles in the GPU particle buffer after the last substep.
    pub particle_count: u32,
    /// Whitewater particles emitted during the frame (`counters[3]`). The live
    /// pool, including survivors of earlier frames, is reported by
    /// [`GpuLiquidSolver::read_whitewater`].
    pub whitewater_count: u32,
    /// Wall-contacted particles reported stuck, accumulated over the frame.
    pub stuck_particles: u32,
    /// Highest particle / grid speed observed during the frame, in m/s.
    pub max_speed: f32,
    /// Wall-clock time of the whole call (encode, submit and read-back), in ms.
    pub step_ms: f64,
    /// Overflow bits set by the shaders (`counters[5]`, e.g. bit 1 = whitewater).
    pub overflow_flags: u32,
}

/// Bind-group layouts of every distinct binding signature.
struct LiquidLayouts {
    /// Four bindings of `liquid_p2g.wgsl`.
    p2g: wgpu::BindGroupLayout,
    /// Seven bindings of `liquid_grid_update.wgsl`.
    grid: wgpu::BindGroupLayout,
    /// Eight bindings of `liquid_g2p.wgsl`.
    g2p: wgpu::BindGroupLayout,
    /// Five bindings of `whitewater.wgsl`.
    whitewater: wgpu::BindGroupLayout,
    /// Seven bindings of `pressure_solve.wgsl`.
    pressure: wgpu::BindGroupLayout,
    /// Four bindings of `morton_sort.wgsl`.
    sort: wgpu::BindGroupLayout,
    /// Four bindings of `collider_sdf.wgsl`.
    collider: wgpu::BindGroupLayout,
}

/// Every compute pipeline of the liquid solver.
struct LiquidPipelines {
    clear_grid: wgpu::ComputePipeline,
    p2g_scatter: wgpu::ComputePipeline,
    grid_normalize: wgpu::ComputePipeline,
    grid_viscosity: wgpu::ComputePipeline,
    divergence: wgpu::ComputePipeline,
    sor_red: wgpu::ComputePipeline,
    sor_black: wgpu::ComputePipeline,
    subtract_gradient: wgpu::ComputePipeline,
    g2p_advect: wgpu::ComputePipeline,
    whitewater: wgpu::ComputePipeline,
    morton_keys: wgpu::ComputePipeline,
    morton_step: wgpu::ComputePipeline,
    morton_reorder: wgpu::ComputePipeline,
    collider_voxelize: wgpu::ComputePipeline,
}

/// Uniform slabs rewritten once per frame (and per substep for the simulation
/// block).
struct LiquidUniforms {
    /// `max_substeps * 3` `GpuSimParams` slots.
    sim: wgpu::Buffer,
    /// Two `GpuPressureParams` slots (Red-Black parity).
    pressure: wgpu::Buffer,
    /// One `GpuSortParams` slot for the key/reorder passes plus one per
    /// bitonic step.
    sort: wgpu::Buffer,
    /// One `GpuColliderParams` slot.
    collider: wgpu::Buffer,
}

/// Dense per-cell & MAC face fields of the liquid grid.
struct GridBuffers {
    /// Fixed-point MAC face momentum + mass + cell mass (`8 x atomic<i32>` per face-cell).
    fixed: wgpu::Buffer,
    /// MAC staggered velocity `(u, v, w, cell_mass)` on `(nx+1, ny+1, nz+1)`.
    vel: wgpu::Buffer,
    /// Strict pre-force velocity snapshot `(u0, v0, w0, valid_bits)` for FLIP.
    vel_prev: wgpu::Buffer,
    /// Frozen post-force, pre-viscosity RHS `(u_rhs, v_rhs, w_rhs, cell_mass)` for backward-Euler viscosity.
    vel_rhs: wgpu::Buffer,
    /// Pressure in pascals (`f32` per cell).
    pressure: wgpu::Buffer,
    /// Velocity divergence in 1/s (`f32` per cell).
    divergence: wgpu::Buffer,
    /// Volumetric expansion source (`f32` per cell; shared with pressure kernel).
    expansion: wgpu::Buffer,
    /// Obstacle field `(normal.xyz, signed_distance)` per cell.
    obs_sdf: wgpu::Buffer,
    /// Obstacle surface velocity `(v.xyz, packed_wall_material)` per cell.
    obs_vel: wgpu::Buffer,
}

/// Pre-built bind groups, all bound to fixed buffer ranges so they stay valid
/// for the whole lifetime of the solver.
struct LiquidBindings {
    /// One per substep (exact uniform slot).
    p2g: Vec<wgpu::BindGroup>,
    /// Three per substep (exact slot, parity 0, parity 1).
    grid: Vec<wgpu::BindGroup>,
    /// One per substep.
    g2p: Vec<wgpu::BindGroup>,
    /// One per substep.
    whitewater: Vec<wgpu::BindGroup>,
    /// Red-Black pressure parity 0 / 1.
    pressure: [wgpu::BindGroup; 2],
    /// Sort slot 0 (keys/reorder) followed by one per bitonic step.
    sort: Vec<wgpu::BindGroup>,
    /// Analytic collider voxelization.
    collider: wgpu::BindGroup,
}
/// Hybrid APIC/FLIP GPU liquid solver.
///
/// Construct one per simulation domain with [`GpuLiquidSolver::new`], push
/// particles with [`GpuLiquidSolver::append_particles`], upload obstacles with
/// [`GpuLiquidSolver::upload_colliders`] and call
/// [`GpuLiquidSolver::step_frame`] once per rendered frame. The device is owned
/// by the shared [`GpuContext`], so several solvers can run on one GPU.
pub struct GpuLiquidSolver {
    ctx: Arc<GpuContext>,
    domain: DomainConfig,
    liquid: LiquidConfig,
    /// Real (unpadded) grid resolution (physical boundary == grid boundary!).
    real_dims: [u32; 3],
    /// Physical cell grid resolution `[nx, ny, nz]` (no phantom X padding).
    dims: [u32; 3],
    /// Staggered MAC face grid dimensions `[nx + 1, ny + 1, nz + 1]`.
    face_dims: [u32; 3],
    /// Number of cells in the cell grid.
    cells: u32,
    /// Uniform cell size in meters.
    dx: f32,
    /// `1 / dx`.
    inv_dx: f32,
    /// Two-dimensional `(x, y)` dispatch size of cell-centered flat passes (`nx*ny*nz`).
    cell_groups: (u32, u32),
    /// Two-dimensional `(x, y)` dispatch size of MAC face flat passes (`(nx+1)*(ny+1)*(nz+1)`).
    face_groups: (u32, u32),
    /// X workgroup count of cell-centered lattice passes (collider voxelization).
    lattice_x_groups: u32,
    /// X workgroup count of MAC face lattice passes (normalize/forces & viscosity).
    face_lattice_x_groups: u32,
    /// Per-substep uniform slot stride (multiple of the device alignment).
    uniform_stride: u64,
    max_substeps: u32,
    max_particles: u32,
    /// `max_particles` rounded up to a power of two (Morton padding), or `1`
    /// when `liquid.enable_morton_sort` is off and no sort is ever dispatched.
    padded_capacity: u32,
    closed_mask: u32,
    open_mask: u32,
    pipelines: LiquidPipelines,
    uniforms: LiquidUniforms,
    grid: GridBuffers,
    binds: LiquidBindings,
    particles: wgpu::Buffer,
    sort_scratch: wgpu::Buffer,
    sort_keys: wgpu::Buffer,
    whitewater: wgpu::Buffer,
    whitewater_capacity: u32,
    counters: wgpu::Buffer,
    collider_prims: wgpu::Buffer,
    collider_count: u32,
    collider_signature: u64,
    colliders_dirty: bool,
    cpu_band: bool,
    particle_count: u32,
    default_particle_volume: f32,
    pressure_initialized: bool,
    last_max_speed: f32,
    last_stats: StepStats,
}

impl GpuLiquidSolver {
    /// Creates the liquid solver and every GPU resource it needs.
    ///
    /// # Errors
    ///
    /// * [`FluidError::InvalidConfig`] for an invalid [`DomainConfig`], a
    ///   gas-only mode, a grid or particle capacity that a flat dispatch would
    ///   truncate on this adapter, or a field larger than one storage-buffer
    ///   binding.
    /// * [`FluidError::MemoryBudgetExceeded`] when the real buffer pool is
    ///   larger than `domain.memory_budget.max_vram_bytes`.
    /// * [`FluidError::GpuUnavailable`] when the adapter cannot bind the
    ///   pipeline's storage-buffer count (downlevel devices).
    /// * [`FluidError::GpuExecution`] when a shader or pipeline is rejected by
    ///   the device.
    pub fn new(ctx: Arc<GpuContext>, domain: DomainConfig) -> FluidResult<Self> {
        domain.validate()?;
        if matches!(domain.mode, SolverMode::Gas) {
            return Err(FluidError::InvalidConfig(
                "liquid solver requires SolverMode::Liquid or SolverMode::Coupled".to_string(),
            ));
        }

        let real_dims = domain.resolution;
        let dx = domain.voxel_size();
        if !dx.is_finite() || dx <= 0.0 {
            return Err(FluidError::InvalidConfig(format!(
                "voxel size {dx} must be finite and > 0"
            )));
        }

        // Use exact physical dimensions (no phantom X-padding that shifts high-X boundaries).
        // Every WGSL shader guards `gid.x >= dims.x` cleanly.
        let dims = real_dims;
        let face_dims = [
            dims[0].saturating_add(1),
            dims[1].saturating_add(1),
            dims[2].saturating_add(1),
        ];

        let cells_u64 = u64::from(dims[0])
            .checked_mul(u64::from(dims[1]))
            .and_then(|value| value.checked_mul(u64::from(dims[2])))
            .ok_or_else(|| FluidError::InvalidConfig("cell count overflows u64".to_string()))?;
        let face_cells_u64 = u64::from(face_dims[0])
            .checked_mul(u64::from(face_dims[1]))
            .and_then(|value| value.checked_mul(u64::from(face_dims[2])))
            .ok_or_else(|| {
                FluidError::InvalidConfig("face cell count overflows u64".to_string())
            })?;
        let cells = u32::try_from(cells_u64).map_err(|_| {
            FluidError::InvalidConfig(format!(
                "grid of {cells_u64} cells does not fit a 32-bit cell index"
            ))
        })?;
        if cells == 0 {
            return Err(FluidError::InvalidConfig(
                "grid must contain at least one cell".to_string(),
            ));
        }

        check_storage_buffers(&ctx)?;

        let limits = ctx.device.limits();
        let max_workgroups = limits.max_compute_workgroups_per_dimension.max(1);
        let cell_groups = check_workgroups_2d(
            cells_u64,
            "liquid grid",
            max_workgroups,
            GRID_WORKGROUP_SIZE,
        )?;
        let face_groups = check_workgroups_2d(
            face_cells_u64,
            "liquid MAC face grid",
            max_workgroups,
            GRID_WORKGROUP_SIZE,
        )?;

        let lattice_x_groups = dims[0].div_ceil(WORKGROUP_SIZE).max(1);
        let face_lattice_x_groups = face_dims[0].div_ceil(WORKGROUP_SIZE).max(1);
        if face_lattice_x_groups > max_workgroups
            || face_dims[1] > max_workgroups
            || face_dims[2] > max_workgroups
        {
            return Err(FluidError::InvalidConfig(format!(
                "grid {dims:?} needs a {face_lattice_x_groups}x{}x{} face lattice dispatch but the \
                 device allows {max_workgroups} workgroups per dimension",
                face_dims[1], face_dims[2]
            )));
        }

        let max_particles = domain.liquid.max_particles;
        check_workgroups(
            u64::from(max_particles),
            "liquid particle capacity",
            max_workgroups,
        )?;
        // Morton sorting is optional: when it is disabled the solver never
        // allocates the scratch/order buffers nor dispatches a bitonic network,
        // so neither the power-of-two padding nor its dispatch width may reject
        // a domain that is otherwise perfectly runnable.
        let sort_enabled = domain.liquid.enable_morton_sort;
        let padded_capacity = if sort_enabled {
            let padded = max_particles.checked_next_power_of_two().ok_or_else(|| {
                FluidError::InvalidConfig("particle capacity overflows a power of two".to_string())
            })?;
            check_workgroups(u64::from(padded), "Morton sort padding", max_workgroups)?;
            padded
        } else {
            1
        };
        let sort_slots = bitonic_step_count(padded_capacity) + 1;

        let whitewater_capacity = if domain.liquid.whitewater.enabled {
            domain.liquid.whitewater.max_particles
        } else {
            0
        };
        let whitewater_elements = whitewater_capacity.max(1);
        if whitewater_capacity > 0 {
            check_workgroups(
                u64::from(whitewater_elements),
                "liquid whitewater capacity",
                max_workgroups,
            )?;
        }

        let uniform_stride = uniform_slot_stride(&limits);
        let max_substeps = domain.max_substeps.max(1);

        let particle_bytes = u64::from(max_particles) * PARTICLE_STRIDE;
        // The sort ping-pong and the Morton key array only exist when sorting is
        // enabled; otherwise one element keeps the buffers bindable and the
        // resident-byte accounting honest.
        let scratch_bytes = if sort_enabled {
            particle_bytes
        } else {
            PARTICLE_STRIDE
        };
        let key_bytes = if sort_enabled {
            u64::from(padded_capacity) * KEY_STRIDE
        } else {
            KEY_STRIDE
        };
        let whitewater_bytes = u64::from(whitewater_elements) * WHITEWATER_STRIDE;
        let cell_vec_bytes = cells_u64 * 16;
        let cell_scalar_bytes = cells_u64 * 4;
        let face_vec_bytes = face_cells_u64 * 16;
        let face_fixed_bytes = face_cells_u64 * 32;

        let uniform_bytes = u64::from(max_substeps)
            .saturating_mul(3)
            .saturating_mul(uniform_stride)
            .saturating_add(2 * uniform_stride)
            .saturating_add(u64::from(sort_slots).saturating_mul(uniform_stride))
            .saturating_add(uniform_stride);

        let collider_bytes = u64::try_from(MAX_LIQUID_COLLIDERS)
            .unwrap_or(u64::MAX)
            .saturating_mul(size_of::<GpuColliderPrim>() as u64);

        // One storage field must fit a single storage binding.
        let largest_binding = face_fixed_bytes
            .max(face_vec_bytes)
            .max(cell_vec_bytes)
            .max(cell_scalar_bytes)
            .max(particle_bytes)
            .max(whitewater_bytes)
            .max(key_bytes);
        if largest_binding > limits.max_storage_buffer_binding_size {
            return Err(FluidError::InvalidConfig(format!(
                "a {largest_binding}-byte liquid field exceeds the adapter's \
                 {}-byte storage-buffer binding limit",
                limits.max_storage_buffer_binding_size
            )));
        }

        let resident_bytes = face_fixed_bytes
            .saturating_add(face_vec_bytes.saturating_mul(3))
            .saturating_add(cell_vec_bytes.saturating_mul(2))
            .saturating_add(cell_scalar_bytes.saturating_mul(3))
            .saturating_add(particle_bytes)
            .saturating_add(scratch_bytes)
            .saturating_add(key_bytes)
            .saturating_add(whitewater_bytes)
            .saturating_add(collider_bytes)
            .saturating_add(uniform_bytes)
            .saturating_add(size_of::<GpuCounters>() as u64);
        let budget = domain.memory_budget.max_vram_bytes;
        if resident_bytes > budget {
            return Err(FluidError::MemoryBudgetExceeded {
                requested_bytes: resident_bytes,
                budget_bytes: budget,
                context: format!(
                    "liquid solver grid {dims:?} ({cells} cells) and {max_particles} particles"
                ),
            });
        }

        let device = &ctx.device;
        let storage = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_SRC
            | wgpu::BufferUsages::COPY_DST;
        let uniform = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;

        let make =
            |label: &str, size: u64, usage: wgpu::BufferUsages| -> FluidResult<wgpu::Buffer> {
                create_buffer(device, label, size, usage, limits.max_buffer_size)
            };

        let grid = GridBuffers {
            fixed: make("ba-fluid liquid grid_fixed", face_fixed_bytes, storage)?,
            vel: make("ba-fluid liquid grid_vel", face_vec_bytes, storage)?,
            vel_prev: make("ba-fluid liquid grid_vel_prev", face_vec_bytes, storage)?,
            vel_rhs: make("ba-fluid liquid grid_vel_rhs", face_vec_bytes, storage)?,
            pressure: make("ba-fluid liquid grid_pressure", cell_scalar_bytes, storage)?,
            divergence: make(
                "ba-fluid liquid grid_divergence",
                cell_scalar_bytes,
                storage,
            )?,
            expansion: make("ba-fluid liquid grid_expansion", cell_scalar_bytes, storage)?,
            obs_sdf: make("ba-fluid liquid grid_obs_sdf", cell_vec_bytes, storage)?,
            obs_vel: make("ba-fluid liquid grid_obs_vel", cell_vec_bytes, storage)?,
        };

        let uniforms = LiquidUniforms {
            sim: make(
                "ba-fluid liquid sim uniforms",
                u64::from(max_substeps)
                    .saturating_mul(3)
                    .saturating_mul(uniform_stride),
                uniform,
            )?,
            pressure: make(
                "ba-fluid liquid pressure uniforms",
                2 * uniform_stride,
                uniform,
            )?,
            sort: make(
                "ba-fluid liquid sort uniforms",
                u64::from(sort_slots).saturating_mul(uniform_stride),
                uniform,
            )?,
            collider: make("ba-fluid liquid collider uniform", uniform_stride, uniform)?,
        };

        let particles = make("ba-fluid liquid particles", particle_bytes, storage)?;
        let sort_scratch = make("ba-fluid liquid sort scratch", scratch_bytes, storage)?;
        let sort_keys = make("ba-fluid liquid sort keys", key_bytes, storage)?;
        let whitewater = make("ba-fluid liquid whitewater", whitewater_bytes, storage)?;
        let counters = make(
            "ba-fluid liquid counters",
            size_of::<GpuCounters>() as u64,
            storage,
        )?;
        let collider_prims = make("ba-fluid liquid collider prims", collider_bytes, storage)?;

        let layouts = create_layouts(device);
        let pipelines = create_pipelines(device, &ctx, &layouts)?;

        let (closed_mask, open_mask) = boundary_masks(domain.boundaries);

        let bind_ctx = BindingContext {
            particles: &particles,
            sort_scratch: &sort_scratch,
            sort_keys: &sort_keys,
            whitewater: &whitewater,
            counters: &counters,
            collider_prims: &collider_prims,
            grid: &grid,
            uniforms: &uniforms,
            stride: uniform_stride,
        };
        let binds = create_bindings(device, &layouts, max_substeps, sort_slots, &bind_ctx);

        let mut solver = Self {
            ctx,
            liquid: domain.liquid,
            domain,
            real_dims,
            dims,
            face_dims,
            cells,
            dx,
            inv_dx: 1.0 / dx,
            cell_groups,
            face_groups,
            lattice_x_groups,
            face_lattice_x_groups,
            uniform_stride,
            max_substeps,
            max_particles,
            padded_capacity,
            closed_mask,
            open_mask,
            pipelines,
            uniforms,
            grid,
            binds,
            particles,
            sort_scratch,
            sort_keys,
            whitewater,
            whitewater_capacity,
            counters,
            collider_prims,
            collider_count: 0,
            collider_signature: FNV_OFFSET,
            colliders_dirty: true,
            cpu_band: false,
            particle_count: 0,
            default_particle_volume: dx * dx * dx,
            pressure_initialized: false,
            last_max_speed: 0.0,
            last_stats: StepStats::default(),
        };
        solver.reset()?;
        Ok(solver)
    }

    /// The validated domain configuration this solver runs.
    #[must_use]
    pub fn config(&self) -> &DomainConfig {
        &self.domain
    }

    /// Particle capacity of the GPU particle buffer.
    #[must_use]
    pub fn max_particles(&self) -> u32 {
        self.max_particles
    }

    /// A read-only view of the GPU particle buffer (80-byte [`GpuParticle`]s).
    #[must_use]
    pub fn particle_buffer(&self) -> &wgpu::Buffer {
        &self.particles
    }

    /// Number of particles currently uploaded (active prefix of the buffer).
    #[must_use]
    pub fn particle_count(&self) -> u32 {
        self.particle_count
    }

    /// Statistics of the last completed [`GpuLiquidSolver::step_frame`].
    #[must_use]
    pub fn last_stats(&self) -> StepStats {
        self.last_stats
    }

    /// Uploads (or removes) the obstacle set and, for triangle meshes, their
    /// CPU-rasterized narrow-band SDF.
    ///
    /// Disabled colliders and triangle meshes produce no [`GpuColliderPrim`]:
    /// meshes travel through [`voxelize_triangle_meshes_cpu`] instead, and the
    /// analytic pass unions the two fields on the next step. The GPU work itself
    /// happens in the first substep of the next [`GpuLiquidSolver::step_frame`].
    ///
    /// # Errors
    ///
    /// * [`FluidError::InvalidGeometry`] from [`Collider::validate`].
    /// * [`FluidError::InvalidConfig`] when more analytic primitives are
    ///   supplied than the solver's primitive capacity.
    pub fn upload_colliders(&mut self, colliders: &[Collider]) -> FluidResult<()> {
        let prims = pack_colliders(colliders)?;
        if prims.is_empty() {
            self.queue().write_buffer(
                &self.collider_prims,
                0,
                cast_slice(&[GpuColliderPrim::default()]),
            );
        } else {
            self.queue()
                .write_buffer(&self.collider_prims, 0, cast_slice(&prims));
        }
        self.collider_count = u32::try_from(prims.len()).unwrap_or(u32::MAX);

        // Rasterizing the mesh band costs one full-grid allocation, so only do
        // it when the collider set actually carries a triangle mesh.
        let has_mesh = colliders.iter().any(|collider| {
            collider.enabled && matches!(&collider.shape, ColliderShape::TriangleMesh(_))
        });
        let real_cells = u64::from(self.real_dims[0])
            .saturating_mul(u64::from(self.real_dims[1]))
            .saturating_mul(u64::from(self.real_dims[2]));
        let mut band_valid = false;
        if has_mesh {
            let (sdf, velocity, any_mesh) = voxelize_triangle_meshes_cpu(&self.domain, colliders);
            band_valid = any_mesh
                && u64::try_from(sdf.len()).unwrap_or(u64::MAX) == real_cells
                && u64::try_from(velocity.len()).unwrap_or(u64::MAX) == real_cells;
            if band_valid {
                self.write_padded_band(&sdf, &velocity)?;
            }
        }
        self.cpu_band = band_valid;
        self.collider_signature = collider_signature(colliders);
        self.colliders_dirty = true;
        Ok(())
    }

    /// Appends particles to the GPU buffer and returns the **new total**.
    ///
    /// Each particle is sanitized before upload: non-finite positions,
    /// velocities and APIC rows are zeroed, a non-positive or non-finite mass
    /// becomes `1.0`, a non-positive volume becomes one voxel (`dx^3`), and the
    /// activity flag is mirrored into both lanes the shaders disagree about
    /// (`c2_flags.x` is read as a float flag by `liquid_g2p.wgsl`, while
    /// `liquid_p2g.wgsl` bitcasts `c2_flags.w`).
    ///
    /// The fastest appended particle also raises `last_max_speed`, which is the
    /// characteristic speed of the next frame's CFL substep count. Without it a
    /// brand-new high-speed jet would step frame 0 with a single substep (the
    /// previous frame measured 0 m/s) and tunnel straight through thin walls.
    ///
    /// # Errors
    ///
    /// [`FluidError::BufferOverflow`] when the particles do not fit in
    /// `liquid.max_particles`.
    pub fn append_particles(&mut self, new_particles: &[GpuParticle]) -> FluidResult<u32> {
        if new_particles.is_empty() {
            return Ok(self.particle_count);
        }
        let needed = u64::from(self.particle_count)
            .saturating_add(u64::try_from(new_particles.len()).unwrap_or(u64::MAX));
        if needed > u64::from(self.max_particles) {
            return Err(FluidError::BufferOverflow {
                kind: "particles",
                needed,
                capacity: u64::from(self.max_particles),
            });
        }

        let mut packed = Vec::with_capacity(new_particles.len());
        let mut batch_max_speed = 0.0f32;
        for particle in new_particles {
            let particle = normalize_particle(*particle, self.default_particle_volume);
            batch_max_speed = batch_max_speed.max(particle_speed(&particle));
            packed.push(particle);
        }
        let offset = u64::from(self.particle_count) * PARTICLE_STRIDE;
        self.queue()
            .write_buffer(&self.particles, offset, cast_slice(&packed));
        self.particle_count = u32::try_from(needed).unwrap_or(self.max_particles);
        self.last_max_speed = self.last_max_speed.max(batch_max_speed);
        Ok(self.particle_count)
    }

    /// Advances the simulation by one frame.
    ///
    /// The frame is split into `min_substeps..=max_substeps` CFL-clamped
    /// substeps; every substep is encoded into one [`wgpu::CommandEncoder`] and
    /// the whole frame is submitted once, with one counter read-back.
    ///
    /// # Errors
    ///
    /// * [`FluidError::InvalidConfig`] for a non-finite `time_s` or a degenerate
    ///   frame delta.
    /// * [`FluidError::InvalidGeometry`] from [`Collider::validate`] when the
    ///   collider set changed.
    /// * [`FluidError::GpuExecution`] if a device poll or read-back fails.
    pub fn step_frame(
        &mut self,
        frame_index: u32,
        time_s: f32,
        colliders: &[Collider],
    ) -> FluidResult<StepStats> {
        let started = Instant::now();
        if !time_s.is_finite() {
            return Err(FluidError::InvalidConfig(format!(
                "time_s={time_s} must be finite"
            )));
        }
        if collider_signature(colliders) != self.collider_signature {
            self.upload_colliders(colliders)?;
        }

        let frame_dt = self.domain.frame_dt();
        if !frame_dt.is_finite() || frame_dt <= 0.0 {
            return Err(FluidError::InvalidConfig(format!(
                "frame delta {frame_dt} must be finite and > 0"
            )));
        }
        let substeps = self.substep_count(frame_dt);
        let dt = frame_dt / substeps as f32;
        let padded = padded_particle_count(self.particle_count).min(self.padded_capacity);

        // All uniform writes below land before the single submission, so every
        // slot is fully specified for every pass of every substep.
        self.write_sim_uniforms(substeps, frame_index, time_s, dt);
        self.write_pressure_uniforms(dt);
        // The Morton order is rebuilt only on re-sort frames, so those are the
        // only frames whose bitonic uniform slots have to be rewritten.
        if frame_index.is_multiple_of(SORT_INTERVAL_FRAMES) {
            self.write_sort_uniforms(self.particle_count, padded);
        }
        if self.colliders_dirty {
            self.write_collider_uniform();
        }

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("ba-fluid-gpu liquid frame"),
            });
        self.encode_frame(&mut encoder, frame_index, substeps, padded);
        self.queue().submit(Some(encoder.finish()));

        self.colliders_dirty = false;
        if self.liquid.pressure_iters > 0 {
            self.pressure_initialized = true;
        }
        let counters = self.read_counters()?;
        let max_speed = sanitize_speed(counters.max_speed_fixed);
        let stats = StepStats {
            substeps,
            particle_count: self.particle_count,
            whitewater_count: counters.whitewater_count.min(self.whitewater_capacity),
            stuck_particles: counters.stuck_particle_count,
            max_speed,
            step_ms: started.elapsed().as_secs_f64() * 1000.0,
            overflow_flags: counters.overflow_flags,
        };
        self.last_max_speed = max_speed;
        self.last_stats = stats;
        Ok(stats)
    }

    /// Resets every simulation field, the particle/whitewater pools and the
    /// obstacle set. The configuration and the GPU allocations are kept.
    ///
    /// # Errors
    ///
    /// [`FluidError::GpuExecution`] when the reset pass cannot be encoded or the
    /// far-field obstacle initialization fails.
    pub fn reset(&mut self) -> FluidResult<()> {
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("ba-fluid-gpu liquid reset"),
            });
        for buffer in [
            &self.particles,
            &self.sort_scratch,
            &self.sort_keys,
            &self.whitewater,
            &self.grid.fixed,
            &self.grid.vel,
            &self.grid.vel_prev,
            &self.grid.vel_rhs,
            &self.grid.pressure,
            &self.grid.divergence,
            &self.grid.expansion,
            &self.grid.obs_vel,
            &self.counters,
            &self.collider_prims,
        ] {
            encoder.clear_buffer(buffer, 0, None);
        }
        self.queue().submit(Some(encoder.finish()));

        self.write_obs_far()?;
        self.particle_count = 0;
        self.collider_count = 0;
        self.collider_signature = FNV_OFFSET;
        self.colliders_dirty = true;
        self.cpu_band = false;
        self.pressure_initialized = false;
        self.last_max_speed = 0.0;
        self.last_stats = StepStats::default();
        Ok(())
    }

    /// Reads the active particle prefix back to the host.
    ///
    /// # Errors
    ///
    /// [`FluidError::GpuExecution`] when the buffer cannot be mapped.
    pub fn read_particles(&self) -> FluidResult<Vec<GpuParticle>> {
        if self.particle_count == 0 {
            return Ok(Vec::new());
        }
        self.ctx.read_buffer_typed::<GpuParticle>(
            &self.particles,
            usize::try_from(self.particle_count).unwrap_or(usize::MAX),
        )
    }

    /// Reads the live whitewater particles back to the host.
    ///
    /// Dead slots (`pos_life.w <= 0`) are filtered out, so the result length is
    /// the number of spray / foam / bubble particles still alive.
    ///
    /// # Errors
    ///
    /// [`FluidError::GpuExecution`] when the buffer cannot be mapped.
    pub fn read_whitewater(&self) -> FluidResult<Vec<GpuWhitewater>> {
        if self.whitewater_capacity == 0 {
            return Ok(Vec::new());
        }
        let values = self.ctx.read_buffer_typed::<GpuWhitewater>(
            &self.whitewater,
            usize::try_from(self.whitewater_capacity).unwrap_or(usize::MAX),
        )?;
        Ok(values
            .into_iter()
            .filter(|particle| particle.pos_life[3] > 0.0 && particle.pos_life[3].is_finite())
            .collect())
    }
}
impl GpuLiquidSolver {
    /// Queue shared by every submission of this solver.
    fn queue(&self) -> &wgpu::Queue {
        &self.ctx.queue
    }

    /// CFL-clamped number of substeps for one frame.
    ///
    /// The characteristic speed is the previous frame's measured maximum
    /// (`counters[6]`, which `grid_normalize_and_forces` and `g2p_advect` both
    /// raise), floored at 1 mm/s so a fluid at rest still gets a finite CFL step
    /// and never forces the maximum substep count.
    fn substep_count(&self, frame_dt: f32) -> u32 {
        let speed = self.last_max_speed.max(1.0e-3);
        let dt_cfl = self.domain.cfl * self.dx / speed;
        let requested = if dt_cfl.is_finite() && dt_cfl > 0.0 {
            let needed = (frame_dt / dt_cfl).ceil();
            if needed.is_finite() {
                needed.max(1.0)
            } else {
                self.max_substeps as f32
            }
        } else {
            self.max_substeps as f32
        };
        let requested = if requested >= self.max_substeps as f32 {
            self.max_substeps
        } else {
            u32::try_from(requested as u64).unwrap_or(self.max_substeps)
        };
        requested
            .clamp(self.domain.min_substeps, self.max_substeps)
            .max(1)
    }

    /// Writes the three `GpuSimParams` slots of every substep:
    ///   slot 0: exact substep (with bit 16 set on the final substep for distinct stuck count)
    ///   slot 1: Red-Black viscosity parity 0 (red)
    ///   slot 2: Red-Black viscosity parity 1 (black)
    fn write_sim_uniforms(&self, substeps: u32, frame_index: u32, time_s: f32, dt: f32) {
        let queue = self.queue();
        for substep in 0..substeps {
            let substep_time = time_s + dt * substep as f32;
            let base = u64::from(substep) * 3 * self.uniform_stride;
            let is_last = u32::from(substep + 1 == substeps);
            let exact = self.sim_params(substep | (is_last << 16), frame_index, substep_time, dt);
            queue.write_buffer(&self.uniforms.sim, base, bytes_of(&exact));
            let even = self.sim_params(0, frame_index, substep_time, dt);
            queue.write_buffer(
                &self.uniforms.sim,
                base + self.uniform_stride,
                bytes_of(&even),
            );
            let odd = self.sim_params(1, frame_index, substep_time, dt);
            queue.write_buffer(
                &self.uniforms.sim,
                base + 2 * self.uniform_stride,
                bytes_of(&odd),
            );
        }
    }

    /// `GpuSimParams` for one substep (field order matches the WGSL blocks).
    fn sim_params(
        &self,
        substep_index: u32,
        frame_index: u32,
        time_s: f32,
        dt: f32,
    ) -> GpuSimParams {
        let adhesion = &self.liquid.adhesion;
        let adhesion_strength = if adhesion.enabled {
            adhesion.strength
        } else {
            0.0
        };
        let contact_cos = adhesion.contact_angle_deg.to_radians().cos();
        let whitewater = &self.liquid.whitewater;
        let max_whitewater = self.whitewater_capacity as f32;

        GpuSimParams {
            grid_dims: [
                self.dims[0],
                self.dims[1],
                self.dims[2],
                self.particle_count,
            ],
            domain_min_dx: [
                self.domain.domain_min[0],
                self.domain.domain_min[1],
                self.domain.domain_min[2],
                self.dx,
            ],
            domain_max_inv_dx: [
                self.domain.domain_max[0],
                self.domain.domain_max[1],
                self.domain.domain_max[2],
                self.inv_dx,
            ],
            gravity_dt: [
                self.domain.gravity[0],
                self.domain.gravity[1],
                self.domain.gravity[2],
                dt,
            ],
            fluid_phys: [
                self.liquid.rest_density,
                self.liquid.bulk_modulus,
                self.liquid.viscosity,
                self.liquid.surface_tension,
            ],
            rheology: [
                self.liquid.shear_thinning_index,
                self.liquid.yield_stress,
                self.liquid.flip_ratio,
                self.domain.max_speed,
            ],
            adhesion_a: [
                adhesion_strength,
                contact_cos,
                adhesion.wall_friction,
                adhesion.detach_velocity,
            ],
            adhesion_b: [
                adhesion.rivulet_anisotropy,
                adhesion.band_voxels,
                adhesion.pin_noise,
                adhesion.kinetic_friction_ratio,
            ],
            whitewater_cfg: [
                whitewater.velocity_threshold,
                whitewater.crest_threshold,
                whitewater.air_drag,
                max_whitewater,
            ],
            force_field: [
                self.domain.wind[0],
                self.domain.wind[1],
                self.domain.wind[2],
                self.domain.vortex_strength,
            ],
            bounds_flags: [
                self.closed_mask,
                substep_index,
                frame_index,
                self.max_particles,
            ],
            extra: [
                time_s,
                self.liquid.sor_omega,
                adhesion.yield_stress,
                FIXED_POINT_VEL_SCALE,
            ],
        }
    }

    /// Writes the Red-Black pressure slots (parity 0 and 1) for one substep.
    fn write_pressure_uniforms(&self, dt: f32) {
        let queue = self.queue();
        for parity in 0..2u32 {
            let params = self.pressure_params(dt, parity);
            queue.write_buffer(
                &self.uniforms.pressure,
                u64::from(parity) * self.uniform_stride,
                bytes_of(&params),
            );
        }
    }

    /// `GpuPressureParams` for one Red-Black parity (`mode = 0`: liquid MAC free-surface).
    fn pressure_params(&self, dt: f32, parity: u32) -> GpuPressureParams {
        GpuPressureParams {
            grid_dims: [self.dims[0], self.dims[1], self.dims[2], 0],
            domain_dx: [self.dx, self.inv_dx, dt, self.liquid.rest_density],
            solver: [self.liquid.sor_omega, self.domain.max_speed, 0.12, 0.0],
            flags: [
                self.open_mask,
                parity,
                u32::from(self.pressure_initialized),
                0,
            ],
        }
    }

    /// Writes the Morton key slot and every bitonic step slot of this frame.
    fn write_sort_uniforms(&self, count: u32, padded: u32) {
        if count <= 1 || !self.liquid.enable_morton_sort {
            return;
        }
        let queue = self.queue();
        let keys = GpuSortParams {
            counts: [count, padded, 0, 0],
            domain_min_inv_dx: [
                self.domain.domain_min[0],
                self.domain.domain_min[1],
                self.domain.domain_min[2],
                self.inv_dx,
            ],
            grid_dims: [self.dims[0], self.dims[1], self.dims[2], 0],
        };
        queue.write_buffer(&self.uniforms.sort, 0, bytes_of(&keys));
        for (index, (k_stage, j_step)) in bitonic_steps(padded).into_iter().enumerate() {
            let params = GpuSortParams {
                counts: [count, padded, k_stage, j_step],
                ..keys
            };
            queue.write_buffer(
                &self.uniforms.sort,
                u64::try_from(index + 1).unwrap_or(u64::MAX) * self.uniform_stride,
                bytes_of(&params),
            );
        }
    }

    /// Writes the obstacle voxelization uniform block.
    fn write_collider_uniform(&self) {
        let params = GpuColliderParams {
            grid_dims: [
                self.dims[0],
                self.dims[1],
                self.dims[2],
                self.collider_count,
            ],
            domain_min_dx: [
                self.domain.domain_min[0],
                self.domain.domain_min[1],
                self.domain.domain_min[2],
                self.dx,
            ],
            flags: [u32::from(self.cpu_band), 0, 0, 0],
        };
        self.queue()
            .write_buffer(&self.uniforms.collider, 0, bytes_of(&params));
    }

    /// Encodes every pass of every substep into one command encoder.
    ///
    /// The whole substep loop runs inside a single compute pass; only the
    /// Morton sort closes it, because the copy that back-propagates the sorted
    /// order has to be recorded on the encoder itself. The order is rebuilt at
    /// `substep == 0` of every [`SORT_INTERVAL_FRAMES`]-th frame instead of
    /// after every substep.
    fn encode_frame(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        frame_index: u32,
        substeps: u32,
        padded: u32,
    ) {
        let cells = (self.cell_groups.0, self.cell_groups.1, 1);
        let faces = (self.face_groups.0, self.face_groups.1, 1);
        let collider_lattice = (
            self.lattice_x_groups,
            self.dims[1].max(1),
            self.dims[2].max(1),
        );
        let face_lattice = (
            self.face_lattice_x_groups,
            self.face_dims[1].max(1),
            self.face_dims[2].max(1),
        );
        let particles = (
            self.particle_count.div_ceil(GRID_WORKGROUP_SIZE).max(1),
            1,
            1,
        );
        let whitewater = (
            self.whitewater_capacity.div_ceil(WORKGROUP_SIZE).max(1),
            1,
            1,
        );

        let sort_now = self.liquid.enable_morton_sort
            && self.particle_count > 1
            && frame_index.is_multiple_of(SORT_INTERVAL_FRAMES);

        encoder.clear_buffer(&self.counters, 0, Some(size_of::<GpuCounters>() as u64));

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("ba-fluid-gpu liquid substeps"),
            timestamp_writes: None,
        });

        for substep in 0..substeps {
            // Obstacles are voxelized once per frame on cell centers (nx, ny, nz).
            if substep == 0 && self.colliders_dirty {
                dispatch(
                    &mut pass,
                    "liquid-collider-sdf",
                    &self.pipelines.collider_voxelize,
                    &self.binds.collider,
                    collider_lattice,
                );
            }

            let sim_index = usize::try_from(substep)
                .unwrap_or(usize::MAX)
                .min(self.binds.p2g.len().saturating_sub(1));
            dispatch(
                &mut pass,
                "liquid-clear-grid",
                &self.pipelines.clear_grid,
                &self.binds.p2g[sim_index],
                faces,
            );
            dispatch(
                &mut pass,
                "liquid-p2g",
                &self.pipelines.p2g_scatter,
                &self.binds.p2g[sim_index],
                particles,
            );

            let grid_index = sim_index
                .saturating_mul(3)
                .min(self.binds.grid.len().saturating_sub(3));
            dispatch(
                &mut pass,
                "liquid-grid-normalize",
                &self.pipelines.grid_normalize,
                &self.binds.grid[grid_index],
                face_lattice,
            );

            // True Red-Black PAIRS for frozen-RHS backward-Euler implicit viscosity.
            let red_slot = (grid_index + 1).min(self.binds.grid.len().saturating_sub(1));
            let black_slot = (grid_index + 2).min(self.binds.grid.len().saturating_sub(1));
            for _ in 0..self.liquid.viscosity_iters {
                dispatch(
                    &mut pass,
                    "liquid-grid-viscosity-red",
                    &self.pipelines.grid_viscosity,
                    &self.binds.grid[red_slot],
                    face_lattice,
                );
                dispatch(
                    &mut pass,
                    "liquid-grid-viscosity-black",
                    &self.pipelines.grid_viscosity,
                    &self.binds.grid[black_slot],
                    face_lattice,
                );
            }

            if self.liquid.pressure_iters > 0 {
                dispatch(
                    &mut pass,
                    "liquid-divergence",
                    &self.pipelines.divergence,
                    &self.binds.pressure[0],
                    cells,
                );
                for _ in 0..self.liquid.pressure_iters {
                    dispatch(
                        &mut pass,
                        "liquid-sor-red",
                        &self.pipelines.sor_red,
                        &self.binds.pressure[0],
                        cells,
                    );
                    dispatch(
                        &mut pass,
                        "liquid-sor-black",
                        &self.pipelines.sor_black,
                        &self.binds.pressure[1],
                        cells,
                    );
                }
                dispatch(
                    &mut pass,
                    "liquid-pressure-gradient",
                    &self.pipelines.subtract_gradient,
                    &self.binds.pressure[0],
                    faces,
                );
            }

            dispatch(
                &mut pass,
                "liquid-g2p",
                &self.pipelines.g2p_advect,
                &self.binds.g2p[sim_index],
                particles,
            );

            if self.whitewater_capacity > 0 {
                dispatch(
                    &mut pass,
                    "liquid-whitewater",
                    &self.pipelines.whitewater,
                    &self.binds.whitewater[sim_index],
                    whitewater,
                );
            }

            if sort_now && substep == 0 {
                // The sort ends in a buffer copy, so the fused pass has to be
                // closed and reopened around it.
                drop(pass);
                self.encode_sort(encoder, padded);
                pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("ba-fluid-gpu liquid substeps (post-sort)"),
                    timestamp_writes: None,
                });
            }
        }

        drop(pass);
    }

    /// Encodes `compute_morton_keys -> bitonic steps -> reorder -> copy back`.
    ///
    /// Keys, every bitonic step and the reorder share one compute pass, so the
    /// only encoder-level command between them is the single copy back into
    /// the particle buffer.
    fn encode_sort(&self, encoder: &mut wgpu::CommandEncoder, padded: u32) {
        let groups = (padded.div_ceil(WORKGROUP_SIZE).max(1), 1, 1);
        let reorder_groups = (self.particle_count.div_ceil(WORKGROUP_SIZE).max(1), 1, 1);
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("ba-fluid-gpu liquid morton sort"),
                timestamp_writes: None,
            });
            dispatch(
                &mut pass,
                "liquid-morton-keys",
                &self.pipelines.morton_keys,
                &self.binds.sort[0],
                groups,
            );
            for index in 0..bitonic_steps(padded).len() {
                let binding = index + 1;
                if let Some(bind) = self.binds.sort.get(binding) {
                    dispatch(
                        &mut pass,
                        "liquid-morton-step",
                        &self.pipelines.morton_step,
                        bind,
                        groups,
                    );
                }
            }
            dispatch(
                &mut pass,
                "liquid-morton-reorder",
                &self.pipelines.morton_reorder,
                &self.binds.sort[0],
                reorder_groups,
            );
        }
        let bytes = u64::from(self.particle_count).saturating_mul(PARTICLE_STRIDE);
        if bytes > 0 {
            encoder.copy_buffer_to_buffer(&self.sort_scratch, 0, &self.particles, 0, bytes);
        }
    }

    /// Reads the 32-byte counter block back to the host.
    fn read_counters(&self) -> FluidResult<GpuCounters> {
        let values = self
            .ctx
            .read_buffer_typed::<GpuCounters>(&self.counters, 1)?;
        values.into_iter().next().ok_or_else(|| {
            FluidError::GpuExecution("liquid counter read-back returned no element".to_string())
        })
    }

    /// Fills the obstacle field with the analytic far field (`+SDF_FAR`).
    fn write_obs_far(&self) -> FluidResult<()> {
        const CHUNK_CELLS: usize = 65_536;
        let total = usize::try_from(self.cells).map_err(|_| {
            FluidError::GpuExecution("cell count does not fit the host address space".to_string())
        })?;
        let chunk: Vec<[f32; 4]> = vec![[0.0, 0.0, 1.0, SDF_FAR]; CHUNK_CELLS.min(total)];
        let mut written = 0usize;
        while written < total {
            let count = CHUNK_CELLS.min(total - written);
            let offset = u64::try_from(written)
                .unwrap_or(u64::MAX)
                .saturating_mul(16);
            self.queue()
                .write_buffer(&self.grid.obs_sdf, offset, cast_slice(&chunk[..count]));
            written += count;
        }
        Ok(())
    }

    /// Copies a real-resolution CPU SDF band into the padded internal grid.
    fn write_padded_band(&self, sdf: &[[f32; 4]], velocity: &[[f32; 4]]) -> FluidResult<()> {
        let nx = usize::try_from(self.real_dims[0]).unwrap_or(0);
        let ny = usize::try_from(self.real_dims[1]).unwrap_or(0);
        let nz = usize::try_from(self.real_dims[2]).unwrap_or(0);
        let pad_x = usize::try_from(self.dims[0]).unwrap_or(nx);
        let real_cells = nx.saturating_mul(ny).saturating_mul(nz);
        if nx == 0 || ny == 0 || nz == 0 || sdf.len() < real_cells || velocity.len() < real_cells {
            return Err(FluidError::InvalidGeometry(
                "CPU collider band does not match the domain resolution".to_string(),
            ));
        }

        if pad_x == nx {
            self.queue()
                .write_buffer(&self.grid.obs_sdf, 0, cast_slice(&sdf[..real_cells]));
            self.queue()
                .write_buffer(&self.grid.obs_vel, 0, cast_slice(&velocity[..real_cells]));
            return Ok(());
        }

        let total = usize::try_from(self.cells).map_err(|_| {
            FluidError::GpuExecution("cell count does not fit the host address space".to_string())
        })?;
        let mut padded_sdf: Vec<[f32; 4]> = vec![[0.0, 0.0, 1.0, SDF_FAR]; total];
        let mut padded_vel: Vec<[f32; 4]> = vec![[0.0f32; 4]; total];
        for z in 0..nz {
            for y in 0..ny {
                let src = (z * ny + y) * nx;
                let dst = (z * ny + y) * pad_x;
                if src + nx > real_cells || dst + pad_x > total {
                    continue;
                }
                padded_sdf[dst..dst + nx].copy_from_slice(&sdf[src..src + nx]);
                padded_vel[dst..dst + nx].copy_from_slice(&velocity[src..src + nx]);
                // Ghost columns edge-clamp the last real column. Leaving them
                // at `SDF_FAR` would let the shader's trilinear / min reads at
                // the +X seam see empty space and push fluid out of the grid.
                let edge_sdf = sdf[src + nx - 1];
                let edge_vel = velocity[src + nx - 1];
                for cell in &mut padded_sdf[dst + nx..dst + pad_x] {
                    *cell = edge_sdf;
                }
                for cell in &mut padded_vel[dst + nx..dst + pad_x] {
                    *cell = edge_vel;
                }
            }
        }
        self.queue()
            .write_buffer(&self.grid.obs_sdf, 0, cast_slice(&padded_sdf));
        self.queue()
            .write_buffer(&self.grid.obs_vel, 0, cast_slice(&padded_vel));
        Ok(())
    }
}
/// References needed to build every bind group once.
struct BindingContext<'a> {
    particles: &'a wgpu::Buffer,
    sort_scratch: &'a wgpu::Buffer,
    sort_keys: &'a wgpu::Buffer,
    whitewater: &'a wgpu::Buffer,
    counters: &'a wgpu::Buffer,
    collider_prims: &'a wgpu::Buffer,
    grid: &'a GridBuffers,
    uniforms: &'a LiquidUniforms,
    stride: u64,
}

/// Bind-group entry for a uniform buffer.
fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

/// Bind-group entry for a storage buffer.
fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

/// Bind-group entry for the whole of `buffer` at offset zero.
fn storage_binding<'a>(binding: u32, buffer: &'a wgpu::Buffer) -> wgpu::BindGroupEntry<'a> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: 0,
            size: None,
        }),
    }
}

/// Bind-group entry for one exact-size uniform slot.
fn uniform_binding<'a>(
    binding: u32,
    buffer: &'a wgpu::Buffer,
    offset: u64,
    size: u64,
) -> wgpu::BindGroupEntry<'a> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset,
            size: Some(non_zero_size(size)),
        }),
    }
}

/// Non-zero binding size; the call sites pass compile-time struct sizes.
fn non_zero_size(bytes: u64) -> NonZeroU64 {
    NonZeroU64::new(bytes).expect("uniform block sizes are non-zero constants")
}

/// Creates one GPU buffer with a checked size.
fn create_buffer(
    device: &wgpu::Device,
    label: &str,
    size: u64,
    usage: wgpu::BufferUsages,
    max_buffer_size: u64,
) -> FluidResult<wgpu::Buffer> {
    if size == 0 {
        return Err(FluidError::InvalidConfig(format!(
            "{label} would be a zero-byte buffer"
        )));
    }
    if size > max_buffer_size {
        return Err(FluidError::InvalidConfig(format!(
            "{label} needs {size} bytes but the adapter allows {max_buffer_size}"
        )));
    }
    Ok(device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    }))
}

/// Rejects an adapter that cannot bind the pipeline's widest storage-block set.
///
/// The widest bind-group layout of the liquid pipeline is `liquid_g2p.wgsl`
/// (bindings 1..=7, seven storage buffers). Downlevel devices expose as few as
/// four, which would otherwise surface as an opaque pipeline-validation panic
/// deep inside `wgpu`.
fn check_storage_buffers(ctx: &GpuContext) -> FluidResult<()> {
    let available = ctx.summary.max_storage_buffers;
    if available < MIN_STORAGE_BUFFERS {
        return Err(FluidError::GpuUnavailable(format!(
            "the liquid solver needs {MIN_STORAGE_BUFFERS} storage buffers per shader stage, \
             but adapter '{}' only exposes {available}",
            ctx.summary.name
        )));
    }
    Ok(())
}

/// Converts an item count into a checked one-dimensional dispatch size.
fn check_workgroups(items: u64, what: &str, max_workgroups: u32) -> FluidResult<u32> {
    let groups = items.div_ceil(u64::from(WORKGROUP_SIZE)).max(1);
    if groups > u64::from(max_workgroups) {
        return Err(FluidError::InvalidConfig(format!(
            "{what} pass needs {groups} workgroups but the device allows \
             {max_workgroups} per dispatch dimension"
        )));
    }
    Ok(u32::try_from(groups).unwrap_or(max_workgroups))
}

/// Converts an item count into a checked 2D dispatch size `(x, y)`.
///
/// One dispatch dimension tops out at the adapter's workgroup limit, so a large
/// grid is split over Y and then packed tight along X. The caller dispatches
/// the pair as `(x, y, 1)`.
fn check_workgroups_2d(
    items: u64,
    what: &str,
    max_workgroups: u32,
    workgroup: u32,
) -> FluidResult<(u32, u32)> {
    let groups = items.div_ceil(u64::from(workgroup)).max(1);
    let limit = u64::from(max_workgroups.max(1));
    if groups <= limit {
        return Ok((u32::try_from(groups).unwrap_or(max_workgroups), 1));
    }
    let y = groups.div_ceil(limit);
    if y > limit {
        return Err(FluidError::InvalidConfig(format!(
            "{what} pass needs {groups} workgroups, over the device's {limit}x{limit} \
             two-dimensional dispatch limit"
        )));
    }
    let x = groups.div_ceil(y);
    Ok((
        u32::try_from(x).unwrap_or(max_workgroups),
        u32::try_from(y).unwrap_or(max_workgroups),
    ))
}

/// Slot stride of a uniform slab, aligned to the device requirement.
fn uniform_slot_stride(limits: &wgpu::Limits) -> u64 {
    let align = u64::from(limits.min_uniform_buffer_offset_alignment.max(1));
    let floor = 256u64.max(align);
    floor.div_ceil(align) * align
}

/// Converts [`BoundaryMask`] into the two bit layouts the shaders expect.
///
/// The returned pair is `(closed, open)`:
/// * `closed` is the per-face closed mask used by `liquid_grid_update.wgsl`
///   and `liquid_g2p.wgsl` (`bit0 = x-`, `bit1 = x+`, `bit2 = y-`,
///   `bit3 = y+`, `bit4 = z-`, `bit5 = z+`);
/// * `open` is the per-face open mask used by `pressure_solve.wgsl`
///   (`bit0 = x-`, `bit1 = y-`, `bit2 = z-`, `bit3 = x+`, `bit4 = y+`,
///   `bit5 = z+`).
fn boundary_masks(boundaries: BoundaryMask) -> (u32, u32) {
    let closed = boundaries.to_bitmask();
    let mut open = 0u32;
    if !boundaries.x_min_closed {
        open |= 1 << 0;
    }
    if !boundaries.y_min_closed {
        open |= 1 << 1;
    }
    if !boundaries.z_min_closed {
        open |= 1 << 2;
    }
    if !boundaries.x_max_closed {
        open |= 1 << 3;
    }
    if !boundaries.y_max_closed {
        open |= 1 << 4;
    }
    if !boundaries.z_max_closed {
        open |= 1 << 5;
    }
    (closed, open)
}

/// Number of bitonic compare-and-swap passes needed for `padded` elements.
fn bitonic_step_count(padded: u32) -> u32 {
    let stages = 31 - padded.max(1).leading_zeros();
    stages.saturating_mul(stages + 1) / 2
}

/// `(k_stage, j_step)` pairs of a full ascending bitonic network.
///
/// The network is `k = 2, 4, ... padded` and `j = k/2 ... 1`, which is the
/// sequence documented by `morton_sort.wgsl` (its comment stops one stage early;
/// the final `k = padded` stage is what produces a fully ordered array).
fn bitonic_steps(padded: u32) -> Vec<(u32, u32)> {
    let mut steps = Vec::new();
    if padded <= 1 {
        return steps;
    }
    let mut k = 2u32;
    while k <= padded {
        let mut j = k / 2;
        while j >= 1 {
            steps.push((k, j));
            j /= 2;
        }
        match k.checked_mul(2) {
            Some(next) => k = next,
            None => break,
        }
    }
    steps
}

/// Smallest power-of-two sort width that covers `count` particles.
fn padded_particle_count(count: u32) -> u32 {
    count.max(1).checked_next_power_of_two().unwrap_or(u32::MAX)
}

/// Speed of one (already sanitized) particle in m/s.
///
/// Fresh emissions carry their velocity in `vel_vol.xyz` in m/s, which is
/// exactly the unit `counters[6]` reports after a step, so the two can be
/// compared directly when seeding the CFL characteristic speed.
fn particle_speed(particle: &GpuParticle) -> f32 {
    let [vx, vy, vz] = [
        particle.vel_vol[0],
        particle.vel_vol[1],
        particle.vel_vol[2],
    ];
    let speed = (vx * vx + vy * vy + vz * vz).sqrt();
    if speed.is_finite() {
        speed.max(0.0)
    } else {
        0.0
    }
}

/// Decodes `counters[6]` (fixed-point speed, `FIXED_POINT_VEL_SCALE` units).
fn sanitize_speed(fixed: u32) -> f32 {
    let speed = fixed as f32 / FIXED_POINT_VEL_SCALE;
    if speed.is_finite() && speed >= 0.0 {
        speed
    } else {
        0.0
    }
}

/// FNV-1a over `bytes`, continuing from `hash`.
fn fnv_bytes(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Stable fingerprint of a collider set (geometry, motion and overrides).
///
/// Analytic primitives are hashed as their exact GPU layout, which already
/// carries their linear/angular velocity. Triangle meshes produce no primitive,
/// so their vertex positions **and** triangle indices are hashed here, and the
/// rigid-body velocities are mixed in for every collider: a rotating or sliding
/// mesh must re-voxelize its band (surface velocity is baked into
/// `grid_obs_vel`), and a pure index/velocity edit would otherwise reuse a
/// stale band.
fn collider_signature(colliders: &[Collider]) -> u64 {
    let mut hash = FNV_OFFSET;
    for collider in colliders {
        hash = fnv_bytes(hash, collider.id.as_bytes());
        hash = fnv_bytes(hash, &[u8::from(collider.enabled)]);
        for component in collider.linear_velocity {
            hash = fnv_bytes(hash, &component.to_le_bytes());
        }
        for component in collider.angular_velocity {
            hash = fnv_bytes(hash, &component.to_le_bytes());
        }
        if let Some(prim) = collider.to_gpu_prim() {
            hash = fnv_bytes(hash, cast_slice(&[prim]));
        }
        if let crate::collider::ColliderShape::TriangleMesh(mesh) = &collider.shape {
            hash = fnv_bytes(hash, &(mesh.vertices.len() as u64).to_le_bytes());
            hash = fnv_bytes(hash, &(mesh.triangles.len() as u64).to_le_bytes());
            for vertex in &mesh.vertices {
                for component in vertex {
                    hash = fnv_bytes(hash, &component.to_le_bytes());
                }
            }
            for triangle in &mesh.triangles {
                for index in triangle {
                    hash = fnv_bytes(hash, &index.to_le_bytes());
                }
            }
        }
    }
    hash
}

/// Validates `colliders` and packs the analytic ones into their GPU layout.
fn pack_colliders(colliders: &[Collider]) -> FluidResult<Vec<GpuColliderPrim>> {
    let mut prims = Vec::new();
    for collider in colliders {
        collider.validate()?;
        if let Some(prim) = collider.to_gpu_prim() {
            prims.push(prim);
        }
    }
    if prims.len() > MAX_LIQUID_COLLIDERS {
        return Err(FluidError::InvalidConfig(format!(
            "{} analytic colliders exceed the {MAX_LIQUID_COLLIDERS}-primitive capacity",
            prims.len()
        )));
    }
    Ok(prims)
}

/// Sanitizes one uploaded particle and mirrors its active flag into both lanes
/// the shaders disagree about.
fn normalize_particle(mut particle: GpuParticle, default_volume: f32) -> GpuParticle {
    for component in 0..3 {
        if !particle.pos_mass[component].is_finite() {
            particle.pos_mass[component] = 0.0;
        }
        if !particle.vel_vol[component].is_finite() {
            particle.vel_vol[component] = 0.0;
        }
        if !particle.c0_wet[component].is_finite() {
            particle.c0_wet[component] = 0.0;
        }
        if !particle.c1_age[component].is_finite() {
            particle.c1_age[component] = 0.0;
        }
        if !particle.c2_flags[component].is_finite() {
            particle.c2_flags[component] = 0.0;
        }
    }

    let mass = particle.pos_mass[3];
    if !mass.is_finite() || mass <= 0.0 {
        particle.pos_mass[3] = 1.0;
    }
    let volume = particle.vel_vol[3];
    if !volume.is_finite() || volume <= 0.0 {
        particle.vel_vol[3] = default_volume;
    }

    let wetness = particle.c0_wet[3];
    particle.c0_wet[3] = if wetness.is_finite() {
        wetness.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let age = particle.c1_age[3];
    particle.c1_age[3] = if age.is_finite() { age.max(0.0) } else { 0.0 };

    // All shaders consistently test bit 0 of `bitcast<u32>(c2_flags.w)`; keep c2_flags[0..3] for APIC C row 2.
    let flags = particle.c2_flags[3].to_bits();
    let active = (flags & 1) != 0;
    particle.c2_flags[3] = f32::from_bits(if active { flags | 1 } else { flags & !1 });
    particle
}

/// Records one dispatch (pipeline, bind group, workgroup counts) into the
/// long-lived compute pass of the frame.
///
/// The label becomes a debug group instead of a pass label, so a capture still
/// shows one named scope per dispatch.
fn dispatch(
    pass: &mut wgpu::ComputePass<'_>,
    label: &str,
    pipeline: &wgpu::ComputePipeline,
    bind_group: &wgpu::BindGroup,
    groups: (u32, u32, u32),
) {
    pass.push_debug_group(label);
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    pass.dispatch_workgroups(groups.0, groups.1, groups.2);
    pass.pop_debug_group();
}

/// Bind-group layouts of every pass, matching the shader binding lists exactly.
fn create_layouts(device: &wgpu::Device) -> LiquidLayouts {
    let p2g = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ba-fluid-gpu liquid p2g layout"),
        entries: &[
            uniform_entry(0),
            storage_entry(1, true),
            storage_entry(2, false),
            storage_entry(3, true),
        ],
    });
    let grid = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ba-fluid-gpu liquid grid layout"),
        entries: &[
            uniform_entry(0),
            storage_entry(1, true),
            storage_entry(2, false),
            storage_entry(3, false),
            storage_entry(4, true),
            storage_entry(5, true),
            storage_entry(6, false),
            storage_entry(7, false),
        ],
    });
    let g2p = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ba-fluid-gpu liquid g2p layout"),
        entries: &[
            uniform_entry(0),
            storage_entry(1, false),
            storage_entry(2, true),
            storage_entry(3, true),
            storage_entry(4, true),
            storage_entry(5, true),
            storage_entry(6, false),
            storage_entry(7, false),
        ],
    });
    let whitewater = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ba-fluid-gpu liquid whitewater layout"),
        entries: &[
            uniform_entry(0),
            storage_entry(1, false),
            storage_entry(2, true),
            storage_entry(3, true),
            storage_entry(4, false),
        ],
    });
    let pressure = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ba-fluid-gpu liquid pressure layout"),
        entries: &[
            uniform_entry(0),
            storage_entry(1, false),
            storage_entry(2, false),
            storage_entry(3, false),
            storage_entry(4, true),
            storage_entry(5, true),
            storage_entry(6, true),
        ],
    });
    let sort = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ba-fluid-gpu liquid sort layout"),
        entries: &[
            uniform_entry(0),
            storage_entry(1, true),
            storage_entry(2, false),
            storage_entry(3, false),
        ],
    });
    let collider = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("ba-fluid-gpu liquid collider layout"),
        entries: &[
            uniform_entry(0),
            storage_entry(1, true),
            storage_entry(2, false),
            storage_entry(3, false),
        ],
    });
    LiquidLayouts {
        p2g,
        grid,
        g2p,
        whitewater,
        pressure,
        sort,
        collider,
    }
}

/// Compiles one WGSL source, reporting a device validation error as data.
fn compile_module(ctx: &GpuContext, label: &str, wgsl: &str) -> FluidResult<wgpu::ShaderModule> {
    let scope = ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let module = ctx.create_shader(label, wgsl);
    if let Some(error) = pollster::block_on(scope.pop()) {
        return Err(FluidError::GpuExecution(format!(
            "shader {label} failed to compile: {error}"
        )));
    }
    Ok(module)
}

/// Single-group pipeline layout for one bind-group layout.
fn pipeline_layout(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    })
}

/// Creates the compute pipeline for one entry point of `module`.
fn build_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    entry: &str,
) -> FluidResult<wgpu::ComputePipeline> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        module,
        entry_point: Some(entry),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    });
    if let Some(error) = pollster::block_on(scope.pop()) {
        return Err(FluidError::GpuExecution(format!(
            "pipeline {label} (entry point {entry}) was rejected: {error}"
        )));
    }
    Ok(pipeline)
}

/// Compiles every shader and builds every compute pipeline.
fn create_pipelines(
    device: &wgpu::Device,
    ctx: &GpuContext,
    layouts: &LiquidLayouts,
) -> FluidResult<LiquidPipelines> {
    let p2g_module = compile_module(ctx, "liquid_p2g", crate::shaders::LIQUID_P2G)?;
    let grid_module = compile_module(
        ctx,
        "liquid_grid_update",
        crate::shaders::LIQUID_GRID_UPDATE,
    )?;
    let pressure_module = compile_module(ctx, "pressure_solve", crate::shaders::PRESSURE_SOLVE)?;
    let g2p_module = compile_module(ctx, "liquid_g2p", crate::shaders::LIQUID_G2P)?;
    let whitewater_module = compile_module(ctx, "whitewater", crate::shaders::WHITEWATER)?;
    let sort_module = compile_module(ctx, "morton_sort", crate::shaders::MORTON_SORT)?;
    let collider_module = compile_module(ctx, "collider_sdf", crate::shaders::COLLIDER_SDF)?;

    let p2g_layout = pipeline_layout(device, "ba-fluid-gpu liquid p2g", &layouts.p2g);
    let grid_layout = pipeline_layout(device, "ba-fluid-gpu liquid grid", &layouts.grid);
    let g2p_layout = pipeline_layout(device, "ba-fluid-gpu liquid g2p", &layouts.g2p);
    let whitewater_layout = pipeline_layout(
        device,
        "ba-fluid-gpu liquid whitewater",
        &layouts.whitewater,
    );
    let pressure_layout =
        pipeline_layout(device, "ba-fluid-gpu liquid pressure", &layouts.pressure);
    let sort_layout = pipeline_layout(device, "ba-fluid-gpu liquid sort", &layouts.sort);
    let collider_layout =
        pipeline_layout(device, "ba-fluid-gpu liquid collider", &layouts.collider);

    Ok(LiquidPipelines {
        clear_grid: build_pipeline(
            device,
            "liquid-clear-grid",
            &p2g_layout,
            &p2g_module,
            "clear_grid",
        )?,
        p2g_scatter: build_pipeline(
            device,
            "liquid-p2g-scatter",
            &p2g_layout,
            &p2g_module,
            "p2g_scatter",
        )?,
        grid_normalize: build_pipeline(
            device,
            "liquid-grid-normalize-and-forces",
            &grid_layout,
            &grid_module,
            "grid_normalize_and_forces",
        )?,
        grid_viscosity: build_pipeline(
            device,
            "liquid-grid-viscosity-rb",
            &grid_layout,
            &grid_module,
            "grid_viscosity_rb",
        )?,
        divergence: build_pipeline(
            device,
            "liquid-compute-divergence",
            &pressure_layout,
            &pressure_module,
            "compute_divergence",
        )?,
        sor_red: build_pipeline(
            device,
            "liquid-pressure-sor-red",
            &pressure_layout,
            &pressure_module,
            "pressure_sor_red",
        )?,
        sor_black: build_pipeline(
            device,
            "liquid-pressure-sor-black",
            &pressure_layout,
            &pressure_module,
            "pressure_sor_black",
        )?,
        subtract_gradient: build_pipeline(
            device,
            "liquid-subtract-pressure-gradient",
            &pressure_layout,
            &pressure_module,
            "subtract_pressure_gradient",
        )?,
        g2p_advect: build_pipeline(
            device,
            "liquid-g2p-advect",
            &g2p_layout,
            &g2p_module,
            "g2p_advect",
        )?,
        whitewater: build_pipeline(
            device,
            "liquid-step-whitewater",
            &whitewater_layout,
            &whitewater_module,
            "step_whitewater",
        )?,
        morton_keys: build_pipeline(
            device,
            "liquid-compute-morton-keys",
            &sort_layout,
            &sort_module,
            "compute_morton_keys",
        )?,
        morton_step: build_pipeline(
            device,
            "liquid-bitonic-sort-step",
            &sort_layout,
            &sort_module,
            "bitonic_sort_step",
        )?,
        morton_reorder: build_pipeline(
            device,
            "liquid-reorder-particles",
            &sort_layout,
            &sort_module,
            "reorder_particles",
        )?,
        collider_voxelize: build_pipeline(
            device,
            "liquid-voxelize-colliders",
            &collider_layout,
            &collider_module,
            "voxelize_colliders",
        )?,
    })
}

/// Builds every bind group once, at fixed buffer offsets.
fn create_bindings(
    device: &wgpu::Device,
    layouts: &LiquidLayouts,
    max_substeps: u32,
    sort_slots: u32,
    buffers: &BindingContext<'_>,
) -> LiquidBindings {
    let sim_size = size_of::<GpuSimParams>() as u64;
    let pressure_size = size_of::<GpuPressureParams>() as u64;
    let sort_size = size_of::<GpuSortParams>() as u64;
    let collider_size = size_of::<GpuColliderParams>() as u64;

    let substeps = usize::try_from(max_substeps).unwrap_or(1).max(1);
    let mut p2g = Vec::with_capacity(substeps);
    let mut grid = Vec::with_capacity(substeps * 3);
    let mut g2p = Vec::with_capacity(substeps);
    let mut whitewater = Vec::with_capacity(substeps);

    for substep in 0..substeps {
        let base = u64::try_from(substep).unwrap_or(0) * 3 * buffers.stride;
        for slot in 0..3 {
            let offset = base + u64::try_from(slot).unwrap_or(0) * buffers.stride;
            let grid_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("ba-fluid-gpu liquid grid bind"),
                layout: &layouts.grid,
                entries: &[
                    uniform_binding(0, &buffers.uniforms.sim, offset, sim_size),
                    storage_binding(1, &buffers.grid.fixed),
                    storage_binding(2, &buffers.grid.vel),
                    storage_binding(3, &buffers.grid.vel_prev),
                    storage_binding(4, &buffers.grid.obs_sdf),
                    storage_binding(5, &buffers.grid.obs_vel),
                    storage_binding(6, buffers.counters),
                    storage_binding(7, &buffers.grid.vel_rhs),
                ],
            });
            grid.push(grid_bind);

            if slot == 0 {
                p2g.push(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("ba-fluid-gpu liquid p2g bind"),
                    layout: &layouts.p2g,
                    entries: &[
                        uniform_binding(0, &buffers.uniforms.sim, offset, sim_size),
                        storage_binding(1, buffers.particles),
                        storage_binding(2, &buffers.grid.fixed),
                        storage_binding(3, &buffers.grid.obs_sdf),
                    ],
                }));
                g2p.push(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("ba-fluid-gpu liquid g2p bind"),
                    layout: &layouts.g2p,
                    entries: &[
                        uniform_binding(0, &buffers.uniforms.sim, offset, sim_size),
                        storage_binding(1, buffers.particles),
                        storage_binding(2, &buffers.grid.vel),
                        storage_binding(3, &buffers.grid.vel_prev),
                        storage_binding(4, &buffers.grid.obs_sdf),
                        storage_binding(5, &buffers.grid.obs_vel),
                        storage_binding(6, buffers.whitewater),
                        storage_binding(7, buffers.counters),
                    ],
                }));
                whitewater.push(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("ba-fluid-gpu liquid whitewater bind"),
                    layout: &layouts.whitewater,
                    entries: &[
                        uniform_binding(0, &buffers.uniforms.sim, offset, sim_size),
                        storage_binding(1, buffers.whitewater),
                        storage_binding(2, &buffers.grid.vel),
                        storage_binding(3, &buffers.grid.obs_sdf),
                        storage_binding(4, buffers.counters),
                    ],
                }));
            }
        }
    }

    let pressure_bind = |parity: u32| {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ba-fluid-gpu liquid pressure bind"),
            layout: &layouts.pressure,
            entries: &[
                uniform_binding(
                    0,
                    &buffers.uniforms.pressure,
                    u64::from(parity) * buffers.stride,
                    pressure_size,
                ),
                storage_binding(1, &buffers.grid.vel),
                storage_binding(2, &buffers.grid.pressure),
                storage_binding(3, &buffers.grid.divergence),
                storage_binding(4, &buffers.grid.obs_sdf),
                storage_binding(5, &buffers.grid.obs_vel),
                storage_binding(6, &buffers.grid.expansion),
            ],
        })
    };
    let pressure = [pressure_bind(0), pressure_bind(1)];

    let mut sort = Vec::with_capacity(usize::try_from(sort_slots).unwrap_or(1));
    for slot in 0..sort_slots {
        sort.push(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ba-fluid-gpu liquid sort bind"),
            layout: &layouts.sort,
            entries: &[
                uniform_binding(
                    0,
                    &buffers.uniforms.sort,
                    u64::from(slot) * buffers.stride,
                    sort_size,
                ),
                storage_binding(1, buffers.particles),
                storage_binding(2, buffers.sort_scratch),
                storage_binding(3, buffers.sort_keys),
            ],
        }));
    }

    let collider = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("ba-fluid-gpu liquid collider bind"),
        layout: &layouts.collider,
        entries: &[
            uniform_binding(0, &buffers.uniforms.collider, 0, collider_size),
            storage_binding(1, buffers.collider_prims),
            storage_binding(2, &buffers.grid.obs_sdf),
            storage_binding(3, &buffers.grid.obs_vel),
        ],
    });

    LiquidBindings {
        p2g,
        grid,
        g2p,
        whitewater,
        pressure,
        sort,
        collider,
    }
}

/// Measures exact MAC pressure-projection divergence convergence on the real GPU
/// using the shipped `pressure_solve.wgsl` compute shader on a longitudinal
/// sinusoidal velocity wave `u(x) = sin(2*pi * x / wave_period_cells)` in an
/// all-fluid MAC domain (`mode = 2`, open `z_max` gauge anchor, closed X/Y/Z_min).
///
/// Returns `(initial_div_l2, residual_div_l2)`. With algebraically compatible
/// `D_mac * G_mac == L_7pt`, a 4-cell wave (`k*dx = pi/2`) converges to
/// `residual / initial < 1e-4` (whereas collocated central-diff stalls at 50%!).
pub fn measure_mac_pressure_wave_residual(
    ctx: Arc<GpuContext>,
    res: [u32; 3],
    wave_period_cells: u32,
    sor_iters: u32,
) -> FluidResult<(f64, f64)> {
    let [nx, ny, nz] = res;
    let dx = 1.0f32 / nx.max(1) as f32;
    let inv_dx = 1.0 / dx;
    let dt = 1.0f32 / 24.0;
    let rho = 1000.0f32;
    let fx = nx + 1;
    let fy = ny + 1;
    let fz = nz + 1;
    let cells = (nx * ny * nz) as usize;
    let face_cells = (fx * fy * fz) as usize;

    let mut vel_init = vec![[0.0f32; 4]; face_cells];
    let period = f32::from(u16::try_from(wave_period_cells.max(2)).unwrap_or(4));
    for iz in 0..nz {
        for iy in 0..ny {
            for ix in 0..=nx {
                let u = (std::f32::consts::TAU * ix as f32 / period).sin();
                let fi = (ix + iy * fx + iz * fx * fy) as usize;
                vel_init[fi][0] = u;
                if ix < nx {
                    vel_init[fi][3] = 1.0;
                }
            }
        }
    }

    let obs_sdf = vec![[0.0f32, 0.0, 1.0, SDF_FAR]; cells];
    let obs_vel = vec![[0.0f32; 4]; cells];
    let expansion = vec![0.0f32; cells];
    let zeros_f32 = vec![0.0f32; cells];

    let device = &ctx.device;
    let storage =
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST;
    let uniform_usage = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;

    let make_init = |label: &str, bytes: &[u8], usage: wgpu::BufferUsages| {
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: (bytes.len() as u64).max(4),
            usage,
            mapped_at_creation: false,
        });
        ctx.queue.write_buffer(&buf, 0, bytes);
        buf
    };

    let vel_buf = make_init("wave-vel", cast_slice(&vel_init), storage);
    let press_buf = make_init("wave-press", cast_slice(&zeros_f32), storage);
    let div_buf = make_init("wave-div", cast_slice(&zeros_f32), storage);
    let sdf_buf = make_init("wave-sdf", cast_slice(&obs_sdf), storage);
    let obs_v_buf = make_init("wave-obsv", cast_slice(&obs_vel), storage);
    let exp_buf = make_init("wave-exp", cast_slice(&expansion), storage);

    // Open z_max (bit 5 = 32) as Dirichlet p=0 gauge anchor; X/Y/Z_min closed.
    let params = GpuPressureParams {
        grid_dims: [nx, ny, nz, 2], // mode 2 = all-fluid MAC
        domain_dx: [dx, inv_dx, dt, rho],
        solver: [1.72, 100.0, 0.0, 0.0],
        flags: [32, 0, 0, 0],
    };
    let params_buf = make_init("wave-params", bytes_of(&params), uniform_usage);

    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("wave-pressure-layout"),
        entries: &[
            uniform_entry(0),
            storage_entry(1, false),
            storage_entry(2, false),
            storage_entry(3, false),
            storage_entry(4, true),
            storage_entry(5, true),
            storage_entry(6, true),
        ],
    });
    let module = compile_module(&ctx, "pressure_solve", crate::shaders::PRESSURE_SOLVE)?;
    let pl = pipeline_layout(device, "wave-pressure-pl", &layout);
    let p_div = build_pipeline(device, "wave-div", &pl, &module, "compute_divergence")?;
    let p_red = build_pipeline(device, "wave-red", &pl, &module, "pressure_sor_red")?;
    let p_blk = build_pipeline(device, "wave-blk", &pl, &module, "pressure_sor_black")?;
    let p_sub = build_pipeline(
        device,
        "wave-sub",
        &pl,
        &module,
        "subtract_pressure_gradient",
    )?;
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("wave-bind"),
        layout: &layout,
        entries: &[
            uniform_binding(0, &params_buf, 0, size_of::<GpuPressureParams>() as u64),
            storage_binding(1, &vel_buf),
            storage_binding(2, &press_buf),
            storage_binding(3, &div_buf),
            storage_binding(4, &sdf_buf),
            storage_binding(5, &obs_v_buf),
            storage_binding(6, &exp_buf),
        ],
    });

    let cell_wg = (cells as u32).div_ceil(GRID_WORKGROUP_SIZE).max(1);
    let face_wg = (face_cells as u32).div_ceil(GRID_WORKGROUP_SIZE).max(1);

    // 1. Measure initial divergence L2 norm
    {
        let mut enc = device.create_command_encoder(&Default::default());
        let mut pass = enc.begin_compute_pass(&Default::default());
        dispatch(&mut pass, "div0", &p_div, &bind, (cell_wg, 1, 1));
        drop(pass);
        ctx.queue.submit(Some(enc.finish()));
    }
    let div0 = ctx.read_buffer_typed::<f32>(&div_buf, cells)?;
    let init_l2 = div0
        .iter()
        .map(|&v| f64::from(v) * f64::from(v))
        .sum::<f64>()
        .sqrt();

    // 2. Run SOR pairs + subtract MAC gradient + re-evaluate divergence
    {
        let mut enc = device.create_command_encoder(&Default::default());
        let mut pass = enc.begin_compute_pass(&Default::default());
        for _ in 0..sor_iters {
            dispatch(&mut pass, "red", &p_red, &bind, (cell_wg, 1, 1));
            dispatch(&mut pass, "blk", &p_blk, &bind, (cell_wg, 1, 1));
        }
        dispatch(&mut pass, "sub", &p_sub, &bind, (face_wg, 1, 1));
        dispatch(&mut pass, "div1", &p_div, &bind, (cell_wg, 1, 1));
        drop(pass);
        ctx.queue.submit(Some(enc.finish()));
    }
    let div1 = ctx.read_buffer_typed::<f32>(&div_buf, cells)?;
    let res_l2 = div1
        .iter()
        .map(|&v| f64::from(v) * f64::from(v))
        .sum::<f64>()
        .sqrt();

    Ok((init_l2, res_l2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundary_masks_match_shader_bits() {
        let (closed, open) = boundary_masks(BoundaryMask::all_closed());
        assert_eq!(closed, 0b11_1111);
        assert_eq!(open, 0);

        let (closed, open) = boundary_masks(BoundaryMask::open_top());
        assert_eq!(closed, 0b01_1111);
        assert_eq!(open, 1 << 5);

        let (closed, open) = boundary_masks(BoundaryMask::open_sides_and_top());
        assert_eq!(closed, 1 << 4);
        assert_eq!(open, (1 << 0) | (1 << 1) | (1 << 3) | (1 << 4) | (1 << 5));
    }

    #[test]
    fn bitonic_network_covers_every_stage() {
        assert_eq!(bitonic_steps(1), Vec::new());
        assert_eq!(
            bitonic_steps(8),
            vec![(2, 1), (4, 2), (4, 1), (8, 4), (8, 2), (8, 1)]
        );
        assert_eq!(bitonic_step_count(8), 6);
        assert_eq!(bitonic_step_count(1), 0);
        assert_eq!(bitonic_step_count(524_288), 190);
        assert_eq!(bitonic_steps(8).len() as u32, bitonic_step_count(8));
    }

    #[test]
    fn workgroup_splitting_covers_large_grids() {
        // One dimension is enough while the cell count fits the device limit.
        assert_eq!(
            check_workgroups_2d(64, "grid", 65_535, GRID_WORKGROUP_SIZE).unwrap(),
            (1, 1)
        );
        assert_eq!(
            check_workgroups_2d(3_000_000, "grid", 65_535, GRID_WORKGROUP_SIZE).unwrap(),
            (23_438, 1)
        );

        // 192^3 and 512^3 cells exceed one dimension and spread over Y.
        for cells in [192u64.pow(3), 256u64.pow(3), 512u64.pow(3)] {
            let (x, y) = check_workgroups_2d(cells, "grid", 65_535, GRID_WORKGROUP_SIZE).unwrap();
            assert!(x <= 65_535 && y <= 65_535);
            let covered = u64::from(x) * u64::from(y) * u64::from(GRID_WORKGROUP_SIZE);
            assert!(covered >= cells);
            assert!(covered - u64::from(y) * u64::from(GRID_WORKGROUP_SIZE) < cells);
        }
    }
    #[test]
    fn sort_padding_rounds_up() {
        assert_eq!(padded_particle_count(0), 1);
        assert_eq!(padded_particle_count(1), 1);
        assert_eq!(padded_particle_count(3), 4);
        assert_eq!(padded_particle_count(1024), 1024);
        assert_eq!(padded_particle_count(1025), 2048);
    }

    #[test]
    fn normalized_particles_preserve_apic_row2_and_flag_bit() {
        let active = GpuParticle {
            pos_mass: [1.0, 2.0, 3.0, 0.0],
            c2_flags: [0.25, -0.5, 0.75, f32::from_bits(1)],
            ..GpuParticle::default()
        };
        let active = normalize_particle(active, 0.125);
        assert!((active.pos_mass[3] - 1.0).abs() < f32::EPSILON);
        assert!((active.vel_vol[3] - 0.125).abs() < f32::EPSILON);
        assert!((active.c2_flags[0] - 0.25).abs() < f32::EPSILON);
        assert_eq_bit(&active);

        let inactive = normalize_particle(GpuParticle::default(), 0.125);
        assert_eq!(inactive.c2_flags[0], 0.0);
        assert_eq!(inactive.c2_flags[3], 0.0);
        assert_eq!(inactive.c2_flags[3].to_bits() & 1, 0);

        let dirty = GpuParticle {
            pos_mass: [f32::NAN, 0.0, 0.0, f32::INFINITY],
            c0_wet: [0.0, 0.0, 0.0, 7.0],
            ..GpuParticle::default()
        };
        let dirty = normalize_particle(dirty, 0.5);
        assert_eq!(dirty.pos_mass[0], 0.0);
        assert_eq!(dirty.pos_mass[3], 1.0);
        assert!((dirty.c0_wet[3] - 1.0).abs() < f32::EPSILON);
    }

    fn assert_eq_bit(particle: &GpuParticle) {
        assert_eq!(particle.c2_flags[3].to_bits() & 1, 1);
    }

    #[test]
    fn fixed_point_speed_decodes() {
        assert!((sanitize_speed(4096 * 5) - 5.0).abs() < 1.0e-4);
        assert_eq!(sanitize_speed(0), 0.0);
    }
}
