//! GPU surface extraction: anisotropic PCA splatting, narrow-band SDF smoothing
//! and Marching Cubes, followed by CPU-side welding and Taubin smoothing.
//!
//! The mesher drives the two standalone WGSL shaders shipped with this crate
//! and matches their bindings and entry points exactly:
//!
//! `shaders/surface_sdf.wgsl`
//! - `@binding(0)` uniform `GpuSurfaceParams`
//! - `@binding(1)` read `array<GpuParticle>`
//! - `@binding(2)` read-write `array<atomic<i32>>` (4 lanes per voxel)
//! - `@binding(3)` read-write `array<f32>` (`sdf_a`)
//! - `@binding(4)` read-write `array<f32>` (`sdf_b`)
//! - `@binding(5)` read-write `array<vec4<f32>>` (surface velocity)
//! - entry points: `clear_surface`, `splat_particles_sdf`, `finalize_sdf`,
//!   `smooth_sdf_narrow_band`
//!
//! `shaders/marching_cubes.wgsl`
//! - `@binding(0)` uniform `GpuSurfaceParams` (reinterpreted field layout)
//! - `@binding(1)` read `array<f32>` (final SDF)
//! - `@binding(2)` read `array<vec4<f32>>` (surface velocity)
//! - `@binding(3)` read `array<i32>` (256 x 16 triangle table)
//! - `@binding(4)` read-write `array<vec2<u32>>` (active cells)
//! - `@binding(5)` read-write `array<GpuMeshVertex>`
//! - `@binding(6)` read-write `array<u32>` (indices)
//! - `@binding(7)` read-write `array<atomic<u32>>` (8 counters)
//! - entry points: `classify_active_cells`, `extract_triangles`
//!
//! Host pipeline per [`GpuMesher::extract`] call: `clear_surface` ->
//! `splat_particles_sdf` -> `finalize_sdf` -> `smooth_sdf_narrow_band` x
//! `meshing.sdf_smoothing_iters` with `sdf_a` / `sdf_b` ping-ponged ->
//! `classify_active_cells` -> active-cell counter readback ->
//! `extract_triangles` -> exact-slice mesh readback -> [`FluidMesh::taubin_smooth`].
//!
//! Both shaders take a flat one-dimensional `global_invocation_id.x` dispatch, so
//! a single pass covers at most `64 * max_compute_workgroups_per_dimension`
//! items. [`GpuMesher::new`] rejects grids that would not fit, and every
//! dispatch is bounds-checked, so work is never silently dropped.

use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bytemuck::{bytes_of, pod_read_unaligned};

use crate::config::DomainConfig;
use crate::error::{FluidError, FluidResult};
use crate::gpu_context::GpuContext;
use crate::types::{GpuCounters, GpuMeshVertex, GpuParticle, GpuSurfaceParams};

/// Compute workgroup size declared by every entry point of both meshing shaders.
const WORKGROUP_SIZE: u32 = 64;

/// Bytes per [`GpuMeshVertex`] (48).
const VERTEX_STRIDE: u64 = size_of::<GpuMeshVertex>() as u64;
/// Bytes per 32-bit index (4).
const INDEX_STRIDE: u64 = size_of::<u32>() as u64;
/// Bytes per [`GpuParticle`] (80).
const PARTICLE_STRIDE: u64 = size_of::<GpuParticle>() as u64;
/// Bytes per [`GpuCounters`] (32).
const COUNTERS_BYTES: u64 = size_of::<GpuCounters>() as u64;
/// Bytes per Marching Cubes triangle row (3 corners x 4 bytes).
const TRIANGLE_BYTES: usize = 3 * size_of::<u32>();
/// Entries in the flattened Marching Cubes triangle table (256 cases x 16).
const TRI_TABLE_ENTRIES: u64 = 256 * 16;

/// Upper bound on how long a blocking read-back waits for the GPU.
const READBACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Fixed-point accumulation bytes per voxel (`array<atomic<i32>>`, 4 lanes).
const SDF_FIXED_STRIDE: u64 = 16;
/// Scalar SDF bytes per voxel (`sdf_a` and `sdf_b` are 4 bytes each).
const SDF_SCALAR_STRIDE: u64 = 4;
/// Surface velocity bytes per voxel (`array<vec4<f32>>`).
const SURF_VEL_STRIDE: u64 = 16;
/// Active-cell bytes per voxel (`array<vec2<u32>>`).
const ACTIVE_CELL_STRIDE: u64 = 8;

/// Counter bit set by `classify_active_cells` when the active-cell list is full.
const COUNTER_ACTIVE_OVERFLOW: u32 = 1;
/// Counter bit set by `extract_triangles` when the vertex buffer is full.
const COUNTER_VERTEX_OVERFLOW: u32 = 2;
/// Counter bit set by `extract_triangles` when the index buffer is full.
const COUNTER_TRIANGLE_OVERFLOW: u32 = 4;
/// CPU-side fluid surface mesh produced by [`GpuMesher::extract`].
///
/// Positions, normals, velocities and indices are parallel CPU arrays; indices
/// address `positions` / `normals` / `velocities` and every three consecutive
/// indices form one triangle.
#[derive(Debug, Clone, Default)]
pub struct FluidMesh {
    /// World-space vertex positions in meters.
    pub positions: Vec<[f32; 3]>,
    /// Unit vertex normals (recomputed after smoothing).
    pub normals: Vec<[f32; 3]>,
    /// World-space vertex velocities in m/s, for motion blur.
    pub velocities: Vec<[f32; 3]>,
    /// Triangle indices (counter-clockwise, outward facing).
    pub indices: Vec<u32>,
    /// Number of Marching Cubes cells that straddled the isosurface.
    pub active_cells: u32,
    /// The GPU vertex buffer filled up; the mesh is a safe partial result.
    pub vertex_overflow: bool,
    /// The GPU index buffer filled up; the mesh is a safe partial result.
    pub triangle_overflow: bool,
    /// Wall-clock extraction time (GPU passes, read-back, welding, smoothing).
    pub extract_ms: f64,
}

impl FluidMesh {
    /// Number of vertices in this mesh.
    #[must_use]
    pub fn vertex_count(&self) -> usize {
        self.positions.len()
    }

    /// Number of triangles in this mesh.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// True when the mesh holds no renderable triangle.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.positions.is_empty() || self.indices.len() < 3
    }

    /// Weld coincident vertices, then apply Taubin `lambda` / `mu` volume
    /// preserving Laplacian smoothing and recompute smooth vertex normals.
    ///
    /// Marching Cubes emits one vertex per triangle corner, so welding through a
    /// quantized spatial hash turns the triangle soup into a connected indexed
    /// mesh before any topology-aware filter runs. Taubin smoothing alternates a
    /// positive Laplacian step (`lambda`, shrinkage) with a negative one (`mu`,
    /// expansion), which removes voxel stair-stepping while preserving volume.
    ///
    /// `iters` is clamped to 64; non-finite factors fall back to the classical
    /// `lambda = 0.5` / `mu = -0.53` and are clamped to `[-1.5, 1.5]`.
    pub fn taubin_smooth(&mut self, iters: u32, lambda: f32, mu: f32) {
        self.weld();

        if self.positions.is_empty() {
            self.normals.clear();
            return;
        }

        let iterations = iters.min(64);
        if iterations > 0 && !self.indices.is_empty() {
            let lambda = sanitize_factor(lambda, 0.5);
            let mu = sanitize_factor(mu, -0.53);
            let adjacency = self.adjacency();
            let mut scratch: Vec<[f32; 3]> = Vec::with_capacity(self.positions.len());
            for _ in 0..iterations {
                laplacian_step(&self.positions, &adjacency, lambda, &mut scratch);
                laplacian_step(&scratch, &adjacency, mu, &mut self.positions);
            }
        }

        self.recompute_normals();
    }

    /// Merge vertices whose quantized positions collide, averaging position and
    /// velocity, then drop the triangles that collapsed in the process.
    fn weld(&mut self) {
        if self.positions.is_empty() {
            self.normals.clear();
            self.velocities.clear();
            self.indices.clear();
            return;
        }

        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for p in &self.positions {
            lo[0] = lo[0].min(p[0]);
            lo[1] = lo[1].min(p[1]);
            lo[2] = lo[2].min(p[2]);
            hi[0] = hi[0].max(p[0]);
            hi[1] = hi[1].max(p[1]);
            hi[2] = hi[2].max(p[2]);
        }

        let ex = hi[0] - lo[0];
        let ey = hi[1] - lo[1];
        let ez = hi[2] - lo[2];
        let diagonal = (ex * ex + ey * ey + ez * ez).sqrt();
        let mut quantum = diagonal * 1e-6;
        if !quantum.is_finite() || quantum < 1e-7 {
            quantum = 1e-7;
        }
        let inv_quantum = 1.0 / quantum;

        let source_count = self.positions.len();
        let has_velocity = self.velocities.len() == source_count;

        let mut lookup: HashMap<(i64, i64, i64), u32> = HashMap::with_capacity(source_count);
        let mut remap: Vec<u32> = vec![0; source_count];
        let mut position_sums: Vec<[f64; 3]> = Vec::with_capacity(source_count);
        let mut velocity_sums: Vec<[f64; 3]> = Vec::with_capacity(source_count);
        let mut weights: Vec<u32> = Vec::with_capacity(source_count);

        for (i, p) in self.positions.iter().enumerate() {
            let key = quantized_key(*p, inv_quantum);
            let slot = *lookup.entry(key).or_insert_with(|| {
                let slot = position_sums.len() as u32;
                position_sums.push([0.0; 3]);
                velocity_sums.push([0.0; 3]);
                weights.push(0);
                slot
            });

            remap[i] = slot;
            let target = slot as usize;

            let position_sum = &mut position_sums[target];
            position_sum[0] += f64::from(p[0]);
            position_sum[1] += f64::from(p[1]);
            position_sum[2] += f64::from(p[2]);

            if has_velocity {
                let velocity = self.velocities[i];
                let velocity_sum = &mut velocity_sums[target];
                velocity_sum[0] += f64::from(velocity[0]);
                velocity_sum[1] += f64::from(velocity[1]);
                velocity_sum[2] += f64::from(velocity[2]);
            }

            weights[target] += 1;
        }

        let welded = position_sums.len();
        let mut positions: Vec<[f32; 3]> = Vec::with_capacity(welded);
        let mut velocities: Vec<[f32; 3]> = Vec::with_capacity(welded);
        for ((position_sum, velocity_sum), weight) in
            position_sums.iter().zip(&velocity_sums).zip(&weights)
        {
            let w = f64::from((*weight).max(1));
            positions.push([
                (position_sum[0] / w) as f32,
                (position_sum[1] / w) as f32,
                (position_sum[2] / w) as f32,
            ]);
            velocities.push(if has_velocity {
                [
                    (velocity_sum[0] / w) as f32,
                    (velocity_sum[1] / w) as f32,
                    (velocity_sum[2] / w) as f32,
                ]
            } else {
                [0.0; 3]
            });
        }

        let mut indices: Vec<u32> = Vec::with_capacity(self.indices.len());
        for triangle in self.indices.as_chunks::<3>().0 {
            let a = remap.get(triangle[0] as usize).copied();
            let b = remap.get(triangle[1] as usize).copied();
            let c = remap.get(triangle[2] as usize).copied();
            let (Some(a), Some(b), Some(c)) = (a, b, c) else {
                continue;
            };
            if a != b && b != c && a != c {
                indices.push(a);
                indices.push(b);
                indices.push(c);
            }
        }

        self.positions = positions;
        self.velocities = velocities;
        self.normals = Vec::new();
        self.indices = indices;
    }

    /// Unique undirected vertex adjacency derived from the index buffer.
    fn adjacency(&self) -> Vec<Vec<u32>> {
        let vertex_count = self.positions.len();
        let mut adjacency: Vec<Vec<u32>> = vec![Vec::new(); vertex_count];
        let mut seen: HashSet<(u32, u32)> = HashSet::with_capacity(self.indices.len());

        for triangle in self.indices.as_chunks::<3>().0 {
            let corners = [
                (triangle[0], triangle[1]),
                (triangle[1], triangle[2]),
                (triangle[2], triangle[0]),
            ];
            for (a, b) in corners {
                if a == b {
                    continue;
                }
                let key = if a < b { (a, b) } else { (b, a) };
                if seen.insert(key) {
                    if let Some(first) = adjacency.get_mut(a as usize) {
                        first.push(b);
                    }
                    if let Some(second) = adjacency.get_mut(b as usize) {
                        second.push(a);
                    }
                }
            }
        }

        adjacency
    }

    /// Area-weighted smooth normals from the (smoothed) triangle geometry.
    fn recompute_normals(&mut self) {
        let mut normals: Vec<[f32; 3]> = vec![[0.0; 3]; self.positions.len()];

        for triangle in self.indices.as_chunks::<3>().0 {
            let a = triangle[0] as usize;
            let b = triangle[1] as usize;
            let c = triangle[2] as usize;
            let (Some(&pa), Some(&pb), Some(&pc)) = (
                self.positions.get(a),
                self.positions.get(b),
                self.positions.get(c),
            ) else {
                continue;
            };

            let face = cross(sub(pb, pa), sub(pc, pa));
            for corner in [a, b, c] {
                if let Some(normal) = normals.get_mut(corner) {
                    normal[0] += face[0];
                    normal[1] += face[1];
                    normal[2] += face[2];
                }
            }
        }

        for normal in &mut normals {
            let length =
                (normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2]).sqrt();
            if length > 1e-20 && length.is_finite() {
                normal[0] /= length;
                normal[1] /= length;
                normal[2] /= length;
            } else {
                *normal = [0.0, 0.0, 1.0];
            }
        }

        self.normals = normals;
    }
}
/// Quantize a position onto the welding lattice.
fn quantized_key(p: [f32; 3], inv_quantum: f32) -> (i64, i64, i64) {
    let axis = |value: f32| -> i64 {
        let scaled = f64::from(value) * f64::from(inv_quantum);
        if scaled.is_finite() {
            scaled.round().clamp(-9.0e15, 9.0e15) as i64
        } else {
            0
        }
    };
    (axis(p[0]), axis(p[1]), axis(p[2]))
}

/// Clamp a Taubin step factor to a stable range, replacing non-finite values.
fn sanitize_factor(value: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(-1.5, 1.5)
    } else {
        fallback
    }
}

/// One `p + factor * (mean(neighbours) - p)` Jacobi step.
fn laplacian_step(
    source: &[[f32; 3]],
    adjacency: &[Vec<u32>],
    factor: f32,
    target: &mut Vec<[f32; 3]>,
) {
    target.clear();
    target.reserve(source.len());
    let factor = f64::from(factor);

    for (i, p) in source.iter().enumerate() {
        let neighbours: &[u32] = match adjacency.get(i) {
            Some(list) => list.as_slice(),
            None => &[],
        };
        if neighbours.is_empty() {
            target.push(*p);
            continue;
        }

        let mut sum = [0.0_f64; 3];
        let mut used = 0_u32;
        for &neighbour in neighbours {
            if let Some(q) = source.get(neighbour as usize) {
                sum[0] += f64::from(q[0]);
                sum[1] += f64::from(q[1]);
                sum[2] += f64::from(q[2]);
                used += 1;
            }
        }
        if used == 0 {
            target.push(*p);
            continue;
        }

        let inv = 1.0 / f64::from(used);
        let px = f64::from(p[0]);
        let py = f64::from(p[1]);
        let pz = f64::from(p[2]);
        target.push([
            (px + factor * (sum[0] * inv - px)) as f32,
            (py + factor * (sum[1] * inv - py)) as f32,
            (pz + factor * (sum[2] * inv - pz)) as f32,
        ]);
    }
}

/// Component-wise difference.
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// Cross product (an area-weighted face normal before normalization).
fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Replace NaN / infinite components produced by a degraded GPU buffer.
fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

/// Bind group layout entry for a uniform buffer.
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

/// Bind group layout entry for a storage buffer.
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

/// Bind group entry covering a whole buffer.
fn buffer_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

/// Map `size` bytes of `buffer`, copy them out and unmap again.
fn map_and_read(device: &wgpu::Device, buffer: &wgpu::Buffer, size: u64) -> FluidResult<Vec<u8>> {
    if size == 0 {
        return Ok(Vec::new());
    }

    let (sender, receiver) = mpsc::channel();
    buffer
        .slice(0..size)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });

    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|err| {
            FluidError::GpuExecution(format!("device poll failed during read-back: {err}"))
        })?;

    match receiver.recv_timeout(READBACK_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return Err(FluidError::GpuExecution(format!(
                "mapping {size} bytes of a GPU buffer failed: {error:?}"
            )));
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err(FluidError::GpuExecution(format!(
                "timed out after {READBACK_TIMEOUT:?} waiting for a {size}-byte GPU read-back"
            )));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(FluidError::GpuExecution(
                "GPU buffer mapping callback was dropped before completion".into(),
            ));
        }
    }

    let view = match buffer.slice(0..size).get_mapped_range() {
        Ok(view) => view,
        Err(err) => {
            buffer.unmap();
            return Err(FluidError::GpuExecution(format!(
                "mapped range access failed: {err}"
            )));
        }
    };
    let bytes = view.to_vec();
    drop(view);
    buffer.unmap();
    Ok(bytes)
}
/// GPU Marching Cubes surface extractor bound to one [`DomainConfig`].
pub struct GpuMesher {
    ctx: Arc<GpuContext>,
    config: DomainConfig,
    nx: u32,
    ny: u32,
    nz: u32,
    dx: f32,
    cells: u64,
    active_capacity: u64,
    max_vertices: u64,
    max_triangles: u64,
    max_workgroups: u32,
    sdf_fixed: wgpu::Buffer,
    sdf_a: wgpu::Buffer,
    sdf_b: wgpu::Buffer,
    surf_vel: wgpu::Buffer,
    tri_table: wgpu::Buffer,
    active_cells: wgpu::Buffer,
    out_vertices: wgpu::Buffer,
    out_indices: wgpu::Buffer,
    counters: wgpu::Buffer,
    params_buf: wgpu::Buffer,
    mc_params_buf: wgpu::Buffer,
    counters_staging: wgpu::Buffer,
    readback: Option<wgpu::Buffer>,
    readback_capacity: u64,
    surface_layout: wgpu::BindGroupLayout,
    mc_layout: wgpu::BindGroupLayout,
    clear_pipeline: wgpu::ComputePipeline,
    splat_pipeline: wgpu::ComputePipeline,
    finalize_pipeline: wgpu::ComputePipeline,
    smooth_pipeline: wgpu::ComputePipeline,
    classify_pipeline: wgpu::ComputePipeline,
    extract_pipeline: wgpu::ComputePipeline,
}

impl GpuMesher {
    /// Create the mesher's GPU buffers and pipelines for `config`.
    ///
    /// Returns [`FluidError::MemoryBudgetExceeded`] when the SDF, cell, mesh and
    /// read-back buffers would not fit `config.memory_budget.max_vram_bytes`, and
    /// [`FluidError::InvalidConfig`] when the grid cannot be covered by the
    /// shaders' one-dimensional dispatch.
    pub fn new(ctx: Arc<GpuContext>, config: DomainConfig) -> FluidResult<Self> {
        config.validate()?;

        let [nx, ny, nz] = config.resolution;
        if nx < 2 || ny < 2 || nz < 2 {
            return Err(FluidError::InvalidConfig(format!(
                "surface extraction needs at least 2 voxels per axis (got {nx}x{ny}x{nz})"
            )));
        }

        let dx = config.voxel_size();
        let device = &ctx.device;
        let limits = device.limits();
        if limits.max_storage_buffers_per_shader_stage < 7 {
            return Err(FluidError::GpuUnavailable(format!(
                "Marching Cubes needs 7 storage buffers per compute stage, device allows {}",
                limits.max_storage_buffers_per_shader_stage
            )));
        }

        let cells = u64::from(nx) * u64::from(ny) * u64::from(nz);
        let active_capacity = u64::from(nx - 1) * u64::from(ny - 1) * u64::from(nz - 1);
        let max_vertices = u64::from(config.meshing.max_vertices);
        let max_triangles = u64::from(config.meshing.max_triangles);
        let max_workgroups = limits.max_compute_workgroups_per_dimension.max(1);

        let cell_groups = cells.div_ceil(u64::from(WORKGROUP_SIZE));
        if cell_groups > u64::from(max_workgroups) {
            return Err(FluidError::InvalidConfig(format!(
                "resolution {nx}x{ny}x{nz} needs {cell_groups} workgroups for the surface passes but \
                 the device allows {max_workgroups} per dispatch dimension"
            )));
        }

        let sdf_fixed_bytes = cells * SDF_FIXED_STRIDE;
        let sdf_scalar_bytes = cells * SDF_SCALAR_STRIDE;
        let surf_vel_bytes = cells * SURF_VEL_STRIDE;
        let active_bytes = active_capacity * ACTIVE_CELL_STRIDE;
        let vertex_bytes = max_vertices * VERTEX_STRIDE;
        let index_bytes = max_triangles * 3 * INDEX_STRIDE;
        let tri_table_bytes = TRI_TABLE_ENTRIES * size_of::<i32>() as u64;
        let readback_bytes = vertex_bytes + index_bytes;

        let total_bytes = sdf_fixed_bytes
            + sdf_scalar_bytes * 2
            + surf_vel_bytes
            + active_bytes
            + vertex_bytes
            + index_bytes
            + tri_table_bytes
            + COUNTERS_BYTES
            + readback_bytes;

        let budget_bytes = config.memory_budget.max_vram_bytes;
        if total_bytes > budget_bytes {
            return Err(FluidError::MemoryBudgetExceeded {
                requested_bytes: total_bytes,
                budget_bytes,
                context: format!("surface meshing {nx}x{ny}x{nz}"),
            });
        }

        let bindings: [(&'static str, u64); 8] = [
            ("SDF accumulation buffer", sdf_fixed_bytes),
            ("SDF field buffer", sdf_scalar_bytes),
            ("surface velocity buffer", surf_vel_bytes),
            ("active cell buffer", active_bytes),
            ("mesh vertex buffer", vertex_bytes),
            ("mesh index buffer", index_bytes),
            ("triangle table buffer", tri_table_bytes),
            ("read-back staging buffer", readback_bytes),
        ];
        for (kind, needed) in bindings {
            if needed > limits.max_storage_buffer_binding_size {
                return Err(FluidError::BufferOverflow {
                    kind,
                    needed,
                    capacity: limits.max_storage_buffer_binding_size,
                });
            }
            if needed > limits.max_buffer_size {
                return Err(FluidError::BufferOverflow {
                    kind,
                    needed,
                    capacity: limits.max_buffer_size,
                });
            }
        }

        let storage_usage = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC;
        let make_buffer = |label: &'static str, size: u64, usage: wgpu::BufferUsages| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size.max(4),
                usage,
                mapped_at_creation: false,
            })
        };

        let sdf_fixed = make_buffer("fluid-mesher-sdf-fixed", sdf_fixed_bytes, storage_usage);
        let sdf_a = make_buffer("fluid-mesher-sdf-a", sdf_scalar_bytes, storage_usage);
        let sdf_b = make_buffer("fluid-mesher-sdf-b", sdf_scalar_bytes, storage_usage);
        let surf_vel = make_buffer(
            "fluid-mesher-surface-velocity",
            surf_vel_bytes,
            storage_usage,
        );
        let tri_table = make_buffer(
            "fluid-mesher-triangle-table",
            tri_table_bytes,
            storage_usage,
        );
        let active_cells = make_buffer("fluid-mesher-active-cells", active_bytes, storage_usage);
        let out_vertices = make_buffer("fluid-mesher-vertices", vertex_bytes, storage_usage);
        let out_indices = make_buffer("fluid-mesher-indices", index_bytes, storage_usage);
        let counters = make_buffer("fluid-mesher-counters", COUNTERS_BYTES, storage_usage);
        let params_buf = make_buffer(
            "fluid-mesher-surface-params",
            size_of::<GpuSurfaceParams>() as u64,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let mc_params_buf = make_buffer(
            "fluid-mesher-marching-cubes-params",
            size_of::<GpuSurfaceParams>() as u64,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        );
        let counters_staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fluid-mesher-counters-readback"),
            size: COUNTERS_BYTES,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tri_table_source = crate::mc_tables::tri_table_flat();
        let tri_table_slice: &[i32] = &tri_table_source[..];
        if tri_table_slice.len() < TRI_TABLE_ENTRIES as usize {
            return Err(FluidError::InvalidState(format!(
                "Marching Cubes table has {} entries, expected {}",
                tri_table_slice.len(),
                TRI_TABLE_ENTRIES
            )));
        }
        ctx.queue
            .write_buffer(&tri_table, 0, bytemuck::cast_slice(tri_table_slice));
        ctx.queue
            .write_buffer(&counters, 0, bytes_of(&GpuCounters::default()));

        let surface_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fluid-mesher-surface-layout"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, false),
                storage_entry(3, false),
                storage_entry(4, false),
                storage_entry(5, false),
            ],
        });
        let mc_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fluid-mesher-marching-cubes-layout"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, false),
                storage_entry(5, false),
                storage_entry(6, false),
                storage_entry(7, false),
            ],
        });

        let surface_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("surface_sdf.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/surface_sdf.wgsl").into()),
        });
        let mc_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("marching_cubes.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/marching_cubes.wgsl").into()),
        });

        let surface_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("fluid-mesher-surface-pipeline-layout"),
                bind_group_layouts: &[Some(&surface_layout)],
                immediate_size: 0,
            });
        let mc_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fluid-mesher-marching-cubes-pipeline-layout"),
            bind_group_layouts: &[Some(&mc_layout)],
            immediate_size: 0,
        });

        let make_pipeline = |label: &'static str,
                             layout: &wgpu::PipelineLayout,
                             module: &wgpu::ShaderModule,
                             entry: &'static str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };

        let clear_pipeline = make_pipeline(
            "fluid-mesher-clear-surface",
            &surface_pipeline_layout,
            &surface_module,
            "clear_surface",
        );
        let splat_pipeline = make_pipeline(
            "fluid-mesher-splat-particles",
            &surface_pipeline_layout,
            &surface_module,
            "splat_particles_sdf",
        );
        let finalize_pipeline = make_pipeline(
            "fluid-mesher-finalize-sdf",
            &surface_pipeline_layout,
            &surface_module,
            "finalize_sdf",
        );
        let smooth_pipeline = make_pipeline(
            "fluid-mesher-smooth-sdf",
            &surface_pipeline_layout,
            &surface_module,
            "smooth_sdf_narrow_band",
        );
        let classify_pipeline = make_pipeline(
            "fluid-mesher-classify-cells",
            &mc_pipeline_layout,
            &mc_module,
            "classify_active_cells",
        );
        let extract_pipeline = make_pipeline(
            "fluid-mesher-extract-triangles",
            &mc_pipeline_layout,
            &mc_module,
            "extract_triangles",
        );

        Ok(Self {
            ctx,
            config,
            nx,
            ny,
            nz,
            dx,
            cells,
            active_capacity,
            max_vertices,
            max_triangles,
            max_workgroups,
            sdf_fixed,
            sdf_a,
            sdf_b,
            surf_vel,
            tri_table,
            active_cells,
            out_vertices,
            out_indices,
            counters,
            params_buf,
            mc_params_buf,
            counters_staging,
            readback: None,
            readback_capacity: 0,
            surface_layout,
            mc_layout,
            clear_pipeline,
            splat_pipeline,
            finalize_pipeline,
            smooth_pipeline,
            classify_pipeline,
            extract_pipeline,
        })
    }
    /// The configuration this mesher was built for.
    #[must_use]
    pub fn config(&self) -> &DomainConfig {
        &self.config
    }

    /// Extract the isosurface of `particles_buf` (holding `particle_count`
    /// [`GpuParticle`] elements) into a CPU [`FluidMesh`].
    ///
    /// `particle_count == 0` returns an empty mesh in O(1) without touching the
    /// GPU. Vertex and triangle buffer exhaustion never faults: the counter
    /// overflow flags are reported on the mesh and the readable prefix is
    /// returned. Only a particle buffer smaller than `particle_count`, a stalled
    /// GPU mapping, or an exhausted active-cell list returns an error.
    pub fn extract(
        &mut self,
        particles_buf: &wgpu::Buffer,
        particle_count: u32,
    ) -> FluidResult<FluidMesh> {
        let started = Instant::now();

        if particle_count == 0 || !self.config.meshing.enabled {
            return Ok(FluidMesh::default());
        }

        let particle_bytes = u64::from(particle_count) * PARTICLE_STRIDE;
        if particles_buf.size() < particle_bytes {
            return Err(FluidError::InvalidState(format!(
                "particle buffer holds {} bytes but {particle_count} particles need {particle_bytes}",
                particles_buf.size()
            )));
        }

        let surface_params = self.surface_params(particle_count);
        let marching_cubes_params = self.mc_params();
        self.ctx
            .queue
            .write_buffer(&self.params_buf, 0, bytes_of(&surface_params));
        self.ctx
            .queue
            .write_buffer(&self.mc_params_buf, 0, bytes_of(&marching_cubes_params));
        self.ctx
            .queue
            .write_buffer(&self.counters, 0, bytes_of(&GpuCounters::default()));

        let cell_groups = self.check_workgroups_2d(self.cells, "surface SDF")?;
        let splat_groups = self.check_workgroups_2d(u64::from(particle_count), "particle splat")?;
        let classify_groups =
            self.check_workgroups_2d(self.active_capacity, "cell classification")?;

        let forward = self.surface_bind_group(particles_buf, false);
        let reverse = self.surface_bind_group(particles_buf, true);

        let smooth_iters = self.config.meshing.sdf_smoothing_iters;
        let final_field = if smooth_iters.is_multiple_of(2) {
            self.mc_bind_group(&self.sdf_a)
        } else {
            self.mc_bind_group(&self.sdf_b)
        };

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fluid-mesher-sdf"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fluid-mesher-sdf"),
                timestamp_writes: None,
            });

            pass.set_pipeline(&self.clear_pipeline);
            pass.set_bind_group(0, &forward, &[]);
            pass.dispatch_workgroups(cell_groups.0, cell_groups.1, 1);

            pass.set_pipeline(&self.splat_pipeline);
            pass.set_bind_group(0, &forward, &[]);
            pass.dispatch_workgroups(splat_groups.0, splat_groups.1, 1);

            pass.set_pipeline(&self.finalize_pipeline);
            pass.set_bind_group(0, &forward, &[]);
            pass.dispatch_workgroups(cell_groups.0, cell_groups.1, 1);

            if smooth_iters > 0 {
                pass.set_pipeline(&self.smooth_pipeline);
                for iteration in 0..smooth_iters {
                    let group = if iteration.is_multiple_of(2) {
                        &forward
                    } else {
                        &reverse
                    };
                    pass.set_bind_group(0, group, &[]);
                    pass.dispatch_workgroups(cell_groups.0, cell_groups.1, 1);
                }
            }

            pass.set_pipeline(&self.classify_pipeline);
            pass.set_bind_group(0, &final_field, &[]);
            pass.dispatch_workgroups(classify_groups.0, classify_groups.1, 1);
        }
        encoder.copy_buffer_to_buffer(&self.counters, 0, &self.counters_staging, 0, COUNTERS_BYTES);
        self.ctx.queue.submit(Some(encoder.finish()));

        let classified = self.read_counters()?;
        if classified.overflow_flags & COUNTER_ACTIVE_OVERFLOW != 0 {
            return Err(FluidError::BufferOverflow {
                kind: "marching cubes active cells",
                needed: u64::from(classified.active_cell_count),
                capacity: self.active_capacity,
            });
        }
        let active_limit = u32::try_from(self.active_capacity).unwrap_or(u32::MAX);
        let active_cells = classified.active_cell_count.min(active_limit);
        if active_cells == 0 {
            return Ok(FluidMesh {
                active_cells: 0,
                extract_ms: started.elapsed().as_secs_f64() * 1000.0,
                ..FluidMesh::default()
            });
        }
        let extract_groups =
            self.check_workgroups_2d(u64::from(active_cells), "triangle extraction")?;
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fluid-mesher-triangles"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fluid-mesher-triangles"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.extract_pipeline);
            pass.set_bind_group(0, &final_field, &[]);
            pass.dispatch_workgroups(extract_groups.0, extract_groups.1, 1);
        }
        encoder.copy_buffer_to_buffer(&self.counters, 0, &self.counters_staging, 0, COUNTERS_BYTES);
        self.ctx.queue.submit(Some(encoder.finish()));

        let extracted = self.read_counters()?;
        let vertex_overflow = extracted.overflow_flags & COUNTER_VERTEX_OVERFLOW != 0;
        let triangle_overflow = extracted.overflow_flags & COUNTER_TRIANGLE_OVERFLOW != 0;

        let mut vertex_count = u64::from(extracted.vertex_count).min(self.max_vertices);
        vertex_count -= vertex_count % 3;
        let mut triangle_count = u64::from(extracted.triangle_count).min(self.max_triangles);
        triangle_count = triangle_count.min(vertex_count / 3);

        if vertex_count == 0 || triangle_count == 0 {
            return Ok(FluidMesh {
                active_cells,
                vertex_overflow,
                triangle_overflow,
                extract_ms: started.elapsed().as_secs_f64() * 1000.0,
                ..FluidMesh::default()
            });
        }

        let vertex_bytes = vertex_count * VERTEX_STRIDE;
        let index_bytes = triangle_count * 3 * INDEX_STRIDE;
        let total_bytes = vertex_bytes + index_bytes;
        let staging = self.ensure_readback(total_bytes)?;

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fluid-mesher-readback"),
            });
        encoder.copy_buffer_to_buffer(&self.out_vertices, 0, &staging, 0, vertex_bytes);
        encoder.copy_buffer_to_buffer(&self.out_indices, 0, &staging, vertex_bytes, index_bytes);
        self.ctx.queue.submit(Some(encoder.finish()));

        let raw = map_and_read(&self.ctx.device, &staging, total_bytes)?;
        let split = usize::try_from(vertex_bytes).map_err(|_| {
            FluidError::GpuExecution("mesh read-back exceeds the host address space".into())
        })?;
        let vertex_data = &raw[..split];
        let index_data = &raw[split..];

        let mut positions: Vec<[f32; 3]> = Vec::with_capacity(vertex_count as usize);
        let mut normals: Vec<[f32; 3]> = Vec::with_capacity(vertex_count as usize);
        let mut velocities: Vec<[f32; 3]> = Vec::with_capacity(vertex_count as usize);
        for chunk in vertex_data.as_chunks::<{ size_of::<GpuMeshVertex>() }>().0 {
            let vertex = pod_read_unaligned::<GpuMeshVertex>(chunk);
            positions.push([
                finite_or_zero(vertex.pos[0]),
                finite_or_zero(vertex.pos[1]),
                finite_or_zero(vertex.pos[2]),
            ]);
            normals.push([
                finite_or_zero(vertex.normal[0]),
                finite_or_zero(vertex.normal[1]),
                finite_or_zero(vertex.normal[2]),
            ]);
            velocities.push([
                finite_or_zero(vertex.velocity[0]),
                finite_or_zero(vertex.velocity[1]),
                finite_or_zero(vertex.velocity[2]),
            ]);
        }

        let index_limit = u32::try_from(vertex_count).unwrap_or(u32::MAX);
        let mut indices: Vec<u32> = Vec::with_capacity(triangle_count as usize * 3);
        for chunk in index_data.as_chunks::<TRIANGLE_BYTES>().0 {
            let a = pod_read_unaligned::<u32>(&chunk[0..4]);
            let b = pod_read_unaligned::<u32>(&chunk[4..8]);
            let c = pod_read_unaligned::<u32>(&chunk[8..12]);
            if a < index_limit && b < index_limit && c < index_limit {
                indices.push(a);
                indices.push(b);
                indices.push(c);
            }
        }

        let mut mesh = FluidMesh {
            positions,
            normals,
            velocities,
            indices,
            active_cells,
            vertex_overflow,
            triangle_overflow,
            extract_ms: 0.0,
        };
        mesh.taubin_smooth(self.config.meshing.taubin_iters, 0.5, -0.53);
        mesh.extract_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(mesh)
    }

    /// Uniform block for `surface_sdf.wgsl`.
    fn surface_params(&self, particle_count: u32) -> GpuSurfaceParams {
        GpuSurfaceParams {
            grid_dims: [self.nx, self.ny, self.nz, particle_count],
            domain_min_dx: [
                self.config.domain_min[0],
                self.config.domain_min[1],
                self.config.domain_min[2],
                self.dx,
            ],
            kernel: [
                self.config.meshing.particle_radius_voxels,
                self.config.meshing.iso_level,
                self.config.meshing.anisotropic_kr,
                1.0,
            ],
            caps: [
                u32::try_from(self.max_vertices).unwrap_or(u32::MAX),
                u32::try_from(self.max_triangles).unwrap_or(u32::MAX),
                u32::from(self.config.meshing.anisotropic),
                0,
            ],
        }
    }

    /// Uniform block for `marching_cubes.wgsl` (same 64-byte struct, other use).
    fn mc_params(&self) -> GpuSurfaceParams {
        GpuSurfaceParams {
            grid_dims: [
                self.nx,
                self.ny,
                self.nz,
                u32::try_from(self.active_capacity).unwrap_or(u32::MAX),
            ],
            domain_min_dx: [
                self.config.domain_min[0],
                self.config.domain_min[1],
                self.config.domain_min[2],
                self.dx,
            ],
            kernel: [self.config.meshing.iso_level, 1.0, 1.0, 0.0],
            caps: [
                u32::try_from(self.max_vertices).unwrap_or(u32::MAX),
                u32::try_from(self.max_triangles).unwrap_or(u32::MAX),
                u32::try_from(self.cells).unwrap_or(u32::MAX),
                0,
            ],
        }
    }

    /// Surface bind group; `reverse` swaps the `sdf_a` / `sdf_b` ping-pong roles.
    fn surface_bind_group(&self, particles: &wgpu::Buffer, reverse: bool) -> wgpu::BindGroup {
        let (read_field, write_field) = if reverse {
            (&self.sdf_b, &self.sdf_a)
        } else {
            (&self.sdf_a, &self.sdf_b)
        };
        self.ctx
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(if reverse {
                    "fluid-mesher-surface-reverse"
                } else {
                    "fluid-mesher-surface-forward"
                }),
                layout: &self.surface_layout,
                entries: &[
                    buffer_entry(0, &self.params_buf),
                    buffer_entry(1, particles),
                    buffer_entry(2, &self.sdf_fixed),
                    buffer_entry(3, read_field),
                    buffer_entry(4, write_field),
                    buffer_entry(5, &self.surf_vel),
                ],
            })
    }

    /// Marching Cubes bind group over `field` (the post-smoothing SDF).
    fn mc_bind_group(&self, field: &wgpu::Buffer) -> wgpu::BindGroup {
        self.ctx
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fluid-mesher-marching-cubes"),
                layout: &self.mc_layout,
                entries: &[
                    buffer_entry(0, &self.mc_params_buf),
                    buffer_entry(1, field),
                    buffer_entry(2, &self.surf_vel),
                    buffer_entry(3, &self.tri_table),
                    buffer_entry(4, &self.active_cells),
                    buffer_entry(5, &self.out_vertices),
                    buffer_entry(6, &self.out_indices),
                    buffer_entry(7, &self.counters),
                ],
            })
    }

    /// Read the eight GPU counters through the persistent staging buffer.
    fn read_counters(&self) -> FluidResult<GpuCounters> {
        let raw = map_and_read(&self.ctx.device, &self.counters_staging, COUNTERS_BYTES)?;
        Ok(pod_read_unaligned::<GpuCounters>(&raw))
    }

    /// Grow (if needed) and return the mesh read-back staging buffer.
    fn ensure_readback(&mut self, required: u64) -> FluidResult<wgpu::Buffer> {
        if self.readback.is_none() || self.readback_capacity < required {
            let size = required.max(4);
            let buffer = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("fluid-mesher-readback"),
                size,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.readback = Some(buffer);
            self.readback_capacity = size;
        }
        match &self.readback {
            Some(buffer) => Ok(buffer.clone()),
            None => Err(FluidError::GpuExecution(
                "mesh read-back staging buffer is missing".into(),
            )),
        }
    }

    /// Convert an item count into a checked 2D dispatch size `(x, y)` supporting >65535 workgroups.
    fn check_workgroups_2d(&self, items: u64, what: &str) -> FluidResult<(u32, u32)> {
        let groups = items.div_ceil(u64::from(WORKGROUP_SIZE)).max(1);
        let lim = u64::from(self.max_workgroups.max(1));
        if groups <= lim {
            return Ok((groups as u32, 1));
        }
        let y = groups.div_ceil(lim);
        if y > lim {
            return Err(FluidError::GpuExecution(format!(
                "{what} pass needs {groups} workgroups exceeding 2D device dispatch limit ({lim}x{lim})"
            )));
        }
        let x = groups.div_ceil(y);
        Ok((x as u32, y as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::FluidMesh;

    /// Two triangles of a planar patch, expressed as a Marching Cubes style
    /// triangle soup (one vertex per corner).
    fn soup() -> FluidMesh {
        FluidMesh {
            positions: vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            velocities: vec![[1.0, 0.0, 0.0]; 6],
            indices: vec![0, 1, 2, 3, 4, 5],
            ..FluidMesh::default()
        }
    }

    #[test]
    fn welding_merges_shared_corners_and_rebuilds_normals() {
        let mut mesh = soup();
        mesh.taubin_smooth(0, 0.5, -0.53);

        assert_eq!(mesh.vertex_count(), 4);
        assert_eq!(mesh.triangle_count(), 2);
        assert_eq!(mesh.normals.len(), 4);
        assert_eq!(mesh.velocities.len(), 4);
        for normal in &mesh.normals {
            assert!((normal[2] - 1.0).abs() < 1e-6);
        }
        for velocity in &mesh.velocities {
            assert!((velocity[0] - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn taubin_keeps_a_planar_patch_planar() {
        let mut mesh = soup();
        mesh.taubin_smooth(4, 0.5, -0.53);

        assert_eq!(mesh.vertex_count(), 4);
        for position in &mesh.positions {
            assert!(position[2].abs() < 1e-6);
            assert!(position[0] >= -1e-4 && position[0] <= 1.0 + 1e-4);
            assert!(position[1] >= -1e-4 && position[1] <= 1.0 + 1e-4);
        }
    }

    #[test]
    fn empty_mesh_is_safe() {
        let mut mesh = FluidMesh::default();
        mesh.taubin_smooth(8, 0.5, -0.53);

        assert!(mesh.is_empty());
        assert_eq!(mesh.vertex_count(), 0);
        assert_eq!(mesh.triangle_count(), 0);
        assert!(mesh.normals.is_empty());
    }

    #[test]
    fn degenerate_triangles_are_dropped() {
        let mut mesh = FluidMesh {
            positions: vec![[0.0, 0.0, 0.0], [0.0, 0.0, 0.0], [1.0, 0.0, 0.0]],
            indices: vec![0_u32, 1_u32, 2_u32],
            ..FluidMesh::default()
        };
        mesh.taubin_smooth(1, 0.5, -0.53);
        assert!(mesh.indices.is_empty());
    }
}
