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
//! Host pipeline per [`GpuMesher::extract`] call, recorded into **one
//! `CommandEncoder` and one `queue.submit()` with zero mid-pipeline CPU
//! stalls**: `clear_surface` -> `splat_particles_sdf` -> `finalize_sdf` ->
//! `smooth_sdf_narrow_band` x `meshing.sdf_smoothing_iters` (with `sdf_a` /
//! `sdf_b` ping-ponged) -> `classify_active_cells` -> `build_mc_dispatch` ->
//! `dispatch_workgroups_indirect(extract_triangles)` -> one 32-byte counter
//! read-back -> exact vertex/index byte copy (second submit) ->
//! [`FluidMesh::taubin_smooth`].
//!
//! The classifier and the triangle extractor used to be separated by a
//! blocking counter read-back. They now share a single compute pass, and a
//! one-thread private kernel (`MC_DISPATCH_WGSL`) turns `counters[2]` into
//! [`GpuDispatchArgs`] inside an `INDIRECT | STORAGE` buffer, so the GPU sizes
//! its own Marching Cubes dispatch while the CPU is still recording.
//!
//! Both standalone shaders linearize a 2D dispatch as
//! `gid.x + gid.y * (num_workgroups.x * WORKGROUP_SIZE)`, so a pass wider than
//! `max_compute_workgroups_per_dimension` workgroups is split over Y instead of
//! being rejected: resolutions such as 208^3 .. 512^3 mesh cleanly on every
//! backend. Every dispatch is bounds-checked, so work is never silently
//! dropped.

use std::mem::size_of;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bytemuck::{bytes_of, pod_read_unaligned};

use crate::config::DomainConfig;
use crate::error::{FluidError, FluidResult};
use crate::gpu_context::GpuContext;
use crate::types::{GpuCounters, GpuDispatchArgs, GpuMeshVertex, GpuParticle, GpuSurfaceParams};

/// Compute workgroup size declared by every entry point of both meshing shaders.
///
/// It is mirrored by `MC_DISPATCH_WGSL`, which divides the active-cell count by
/// this value to size the indirect Marching Cubes dispatch.
const WORKGROUP_SIZE: u32 = 128;

/// Bytes per [`GpuMeshVertex`] (48).
const VERTEX_STRIDE: u64 = size_of::<GpuMeshVertex>() as u64;
/// Bytes per 32-bit index (4).
const INDEX_STRIDE: u64 = size_of::<u32>() as u64;
/// Bytes per [`GpuParticle`] (80).
const PARTICLE_STRIDE: u64 = size_of::<GpuParticle>() as u64;
/// Bytes per [`GpuCounters`] (32).
const COUNTERS_BYTES: u64 = size_of::<GpuCounters>() as u64;
/// Bytes per [`GpuDispatchArgs`] (16; the hardware reads the first 12).
const DISPATCH_ARGS_BYTES: u64 = size_of::<GpuDispatchArgs>() as u64;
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

/// Private one-thread kernel that sizes the Marching Cubes dispatch on the GPU.
///
/// It reads the active-cell count that `classify_active_cells` just wrote
/// (`counters[2]`, i.e. `GpuCounters::active_cell_count`) and stores
/// `ceil(min(count, capacity) / 128)` workgroups split over two dimensions
/// (never zero, so the indirect dispatch is always legal) into a 16-byte
/// `INDIRECT | STORAGE` buffer. `extract_triangles` is then launched with
/// `dispatch_workgroups_indirect` from that buffer, inside the same compute
/// pass: no counter read-back, no CPU round trip, no stall between
/// classification and triangle extraction.
const MC_DISPATCH_WGSL: &str = r#"
// ba-fluid-gpu Marching Cubes dispatch builder (private to mesher.rs).
struct GpuDispatchArgs {
  x: u32,   // workgroups along the flat cell-index axis
  y: u32,
  z: u32,
  pad: u32,
};

@group(0) @binding(0) var<storage, read_write> counters: array<atomic<u32>>;
@group(0) @binding(1) var<storage, read_write> dispatch_args: GpuDispatchArgs;
@group(0) @binding(2) var<storage, read> active_cells: array<vec2<u32>>;

const WORKGROUP_SIZE: u32 = 128u;
// max_compute_workgroups_per_dimension on every backend wgpu targets; a grid
// above 128 * 65535 active cells is split over Y and packed along X, which
// extract_triangles linearizes as gid.x + gid.y * (num_workgroups.x * 128).
const MC_MAX_WORKGROUPS: u32 = 65535u;

@compute @workgroup_size(1)
fn build_mc_dispatch() {
  // counters[2] is the active cell count written by classify_active_cells.
  let capacity = arrayLength(&active_cells);
  let live = min(atomicLoad(&counters[2]), capacity);
  let groups = max((live + WORKGROUP_SIZE - 1u) / WORKGROUP_SIZE, 1u);
  let lim = MC_MAX_WORKGROUPS;
  let y = max((groups + lim - 1u) / lim, 1u);
  let x = max((groups + y - 1u) / y, 1u);
  dispatch_args.x = x;
  dispatch_args.y = y;
  dispatch_args.z = 1u;
}
"#;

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
    /// `lambda = 0.5` / `mu = -0.53` and are clamped to `[-1.5, 1.5]`. `iters ==
    /// 0` returns right after welding and the normal rebuild, so a caller that
    /// disables smoothing pays no adjacency or stencil cost at all.
    pub fn taubin_smooth(&mut self, iters: u32, lambda: f32, mu: f32) {
        self.weld();
        self.finish_taubin_smooth(iters, lambda, mu, false);
    }

    /// Weld by exact canonical Marching Cubes grid edge IDs (guaranteeing 0 open
    /// boundary loops) and preserve smooth GPU gradient normals when `taubin_iters == 0`
    /// and `preserve_gpu_normals` is true.
    fn weld_by_edge_ids_and_smooth(
        &mut self,
        edge_ids: &[u32],
        iters: u32,
        lambda: f32,
        mu: f32,
        preserve_gpu_normals: bool,
    ) {
        if edge_ids.len() == self.positions.len()
            && !edge_ids.is_empty()
            && edge_ids.iter().all(|&id| (id & 0x2000_0000) != 0)
        {
            self.weld_by_canonical_edges(edge_ids);
        } else {
            self.weld();
        }
        self.finish_taubin_smooth(iters, lambda, mu, preserve_gpu_normals);
    }

    fn finish_taubin_smooth(
        &mut self,
        iters: u32,
        lambda: f32,
        mu: f32,
        preserve_gpu_normals: bool,
    ) {
        if self.positions.is_empty() {
            self.normals.clear();
            return;
        }

        let iterations = iters.min(64);
        if iterations == 0 || self.indices.is_empty() {
            let have_valid_normals = preserve_gpu_normals
                && self.normals.len() == self.positions.len()
                && self.normals.iter().any(|n| {
                    let l2 = n[0] * n[0] + n[1] * n[1] + n[2] * n[2];
                    l2 > 0.25 && l2.is_finite()
                });
            if !have_valid_normals {
                self.recompute_normals();
            }
            return;
        }

        let lambda = sanitize_factor(lambda, 0.5);
        let mu = sanitize_factor(mu, -0.53);
        let adjacency = self.adjacency();
        let mut scratch: Vec<[f32; 3]> = Vec::with_capacity(self.positions.len());
        for _ in 0..iterations {
            laplacian_step(&self.positions, &adjacency, lambda, &mut scratch);
            laplacian_step(&scratch, &adjacency, mu, &mut self.positions);
        }

        self.recompute_normals();
    }

    /// Exact topological weld by canonical Marching Cubes grid edge ID.
    /// Adjacent cubes sharing any grid edge map to the exact same vertex slot,
    /// eliminating floating-point quantization cracks (guaranteed 0 open loops!).
    /// Smooth GPU SDF-gradient normals and velocities are averaged and preserved.
    fn weld_by_canonical_edges(&mut self, edge_ids: &[u32]) {
        let source_count = self.positions.len();
        if source_count == 0 {
            self.normals.clear();
            self.velocities.clear();
            self.indices.clear();
            return;
        }

        let has_velocity = self.velocities.len() == source_count;
        let has_normals = self.normals.len() == source_count;

        // Open-addressing hash table keyed by canonical u32 grid edge ID (zero SipHash!).
        // Every valid canonical edge_id has tag bit 29 set, so 0 is a free empty sentinel.
        let cap = (source_count.saturating_mul(2)).next_power_of_two().max(64);
        let mask = cap - 1;
        let mut keys: Vec<u32> = vec![0; cap];
        let mut vals: Vec<u32> = vec![0; cap];
        let mut remap: Vec<u32> = vec![0; source_count];
        let mut position_sums: Vec<[f64; 3]> = Vec::with_capacity(source_count / 3);
        let mut normal_sums: Vec<[f64; 3]> = Vec::with_capacity(source_count / 3);
        let mut velocity_sums: Vec<[f64; 3]> = Vec::with_capacity(source_count / 3);
        let mut weights: Vec<u32> = Vec::with_capacity(source_count / 3);

        for (i, &eid) in edge_ids.iter().enumerate() {
            let mut h = (eid.wrapping_mul(0x9E37_79B1) as usize) & mask;
            let slot = loop {
                let k = keys[h];
                if k == eid {
                    break vals[h];
                }
                if k == 0 {
                    let s = u32::try_from(position_sums.len()).unwrap_or(u32::MAX);
                    keys[h] = eid;
                    vals[h] = s;
                    position_sums.push([0.0; 3]);
                    normal_sums.push([0.0; 3]);
                    velocity_sums.push([0.0; 3]);
                    weights.push(0);
                    break s;
                }
                h = (h + 1) & mask;
            };
            remap[i] = slot;
            let target = slot as usize;
            let p = self.positions[i];
            position_sums[target][0] += f64::from(p[0]);
            position_sums[target][1] += f64::from(p[1]);
            position_sums[target][2] += f64::from(p[2]);
            if has_normals {
                let n = self.normals[i];
                normal_sums[target][0] += f64::from(n[0]);
                normal_sums[target][1] += f64::from(n[1]);
                normal_sums[target][2] += f64::from(n[2]);
            }
            if has_velocity {
                let v = self.velocities[i];
                velocity_sums[target][0] += f64::from(v[0]);
                velocity_sums[target][1] += f64::from(v[1]);
                velocity_sums[target][2] += f64::from(v[2]);
            }
            weights[target] += 1;
        }

        let welded = position_sums.len();
        let mut positions = Vec::with_capacity(welded);
        let mut normals = Vec::with_capacity(welded);
        let mut velocities = Vec::with_capacity(welded);

        for i in 0..welded {
            let w = f64::from(weights[i].max(1));
            positions.push([
                (position_sums[i][0] / w) as f32,
                (position_sums[i][1] / w) as f32,
                (position_sums[i][2] / w) as f32,
            ]);
            if has_normals {
                let nx = normal_sums[i][0];
                let ny = normal_sums[i][1];
                let nz = normal_sums[i][2];
                let len = (nx * nx + ny * ny + nz * nz).sqrt();
                if len > 1e-12 {
                    normals.push([(nx / len) as f32, (ny / len) as f32, (nz / len) as f32]);
                } else {
                    normals.push([0.0, 0.0, 1.0]);
                }
            }
            velocities.push(if has_velocity {
                [
                    (velocity_sums[i][0] / w) as f32,
                    (velocity_sums[i][1] / w) as f32,
                    (velocity_sums[i][2] / w) as f32,
                ]
            } else {
                [0.0; 3]
            });
        }

        let mut indices = Vec::with_capacity(self.indices.len());
        for triangle in self.indices.as_chunks::<3>().0 {
            let (Some(&a), Some(&b), Some(&c)) = (
                remap.get(triangle[0] as usize),
                remap.get(triangle[1] as usize),
                remap.get(triangle[2] as usize),
            ) else {
                continue;
            };
            if a != b && b != c && a != c {
                indices.push(a);
                indices.push(b);
                indices.push(c);
            }
        }

        self.positions = positions;
        self.normals = normals;
        self.velocities = velocities;
        self.indices = indices;
    }

    /// Count open boundary edges (edges used by only 1 triangle) and disjoint
    /// open boundary loops. A watertight closed mesh returns `(0, 0)`.
    #[must_use]
    pub fn open_boundary_stats(&self) -> (usize, usize) {
        use std::collections::{HashMap, HashSet};

        let mut edge_counts: HashMap<(u32, u32), u32> = HashMap::new();
        for tri in self.indices.as_chunks::<3>().0 {
            let [a, b, c] = *tri;
            for (u, v) in [(a, b), (b, c), (c, a)] {
                let key = if u < v { (u, v) } else { (v, u) };
                *edge_counts.entry(key).or_insert(0) += 1;
            }
        }
        let open_edges: Vec<(u32, u32)> = edge_counts
            .into_iter()
            .filter_map(|(k, count)| (count == 1).then_some(k))
            .collect();
        if open_edges.is_empty() {
            return (0, 0);
        }

        let mut adj: HashMap<u32, Vec<u32>> = HashMap::new();
        for &(u, v) in &open_edges {
            adj.entry(u).or_default().push(v);
            adj.entry(v).or_default().push(u);
        }
        let mut visited: HashSet<u32> = HashSet::new();
        let mut loops = 0usize;
        for &start in adj.keys() {
            if visited.contains(&start) {
                continue;
            }
            loops += 1;
            let mut stack = vec![start];
            while let Some(node) = stack.pop() {
                if !visited.insert(node) {
                    continue;
                }
                if let Some(nbs) = adj.get(&node) {
                    for &nb in nbs {
                        if !visited.contains(&nb) {
                            stack.push(nb);
                        }
                    }
                }
            }
        }
        (open_edges.len(), loops)
    }

    /// Algebraic signed volume `sum dot(a, cross(b, c)) / 6.0` in cubic meters.
    #[must_use]
    pub fn signed_volume(&self) -> f64 {
        let mut vol6 = 0.0f64;
        for tri in self.indices.as_chunks::<3>().0 {
            let (Some(a), Some(b), Some(c)) = (
                self.positions.get(tri[0] as usize),
                self.positions.get(tri[1] as usize),
                self.positions.get(tri[2] as usize),
            ) else {
                continue;
            };
            let ax = f64::from(a[0]);
            let ay = f64::from(a[1]);
            let az = f64::from(a[2]);
            let bx = f64::from(b[0]);
            let by = f64::from(b[1]);
            let bz = f64::from(b[2]);
            let cx = f64::from(c[0]);
            let cy = f64::from(c[1]);
            let cz = f64::from(c[2]);
            let crx = by * cz - bz * cy;
            let cry = bz * cx - bx * cz;
            let crz = bx * cy - by * cx;
            vol6 += ax * crx + ay * cry + az * crz;
        }
        vol6 / 6.0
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

        // One open-addressing probe per vertex instead of a SipHash `HashMap`
        // entry: welding is otherwise the slowest CPU stage of a frame.
        let mut lattice = WeldTable::with_capacity(source_count);
        let mut remap: Vec<u32> = vec![0; source_count];
        let mut position_sums: Vec<[f64; 3]> = Vec::with_capacity(source_count);
        let mut velocity_sums: Vec<[f64; 3]> = Vec::with_capacity(source_count);
        let mut weights: Vec<u32> = Vec::with_capacity(source_count);

        for (i, p) in self.positions.iter().enumerate() {
            let (slot, inserted) = lattice.slot_for(quantized_key(*p, inv_quantum));
            if inserted {
                position_sums.push([0.0; 3]);
                velocity_sums.push([0.0; 3]);
                weights.push(0);
            }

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
    ///
    /// Duplicates are removed with a short linear scan instead of hashing every
    /// edge into a `HashSet`: a welded Marching Cubes vertex has a handful of
    /// neighbours, so the scan is both faster and allocation free.
    fn adjacency(&self) -> Vec<Vec<u32>> {
        let mut adjacency: Vec<Vec<u32>> = vec![Vec::new(); self.positions.len()];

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
                if let Some(first) = adjacency.get_mut(a as usize)
                    && !first.contains(&b)
                {
                    first.push(b);
                }
                if let Some(second) = adjacency.get_mut(b as usize)
                    && !second.contains(&a)
                {
                    second.push(a);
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

/// Open-addressing lattice table used by [`FluidMesh::weld`].
///
/// Marching Cubes emits one vertex per triangle corner, so welding hashes every
/// vertex position. A `std::collections::HashMap` spends most of that time in
/// SipHash and in growing a per-key allocation; this table mixes the three
/// lattice coordinates with an FxHash-style multiply/xor and linearly probes one
/// power-of-two array that is sized from the vertex count up front, so a frame
/// never reallocates here.
struct WeldTable {
    /// `keys.len() - 1`, since the table size is always a power of two.
    mask: usize,
    /// Lattice key of every occupied probe slot.
    keys: Vec<(i64, i64, i64)>,
    /// Welded vertex slot of every occupied probe slot (`u32::MAX` = empty).
    slots: Vec<u32>,
    /// Number of occupied probe slots, which is also the next welded slot id.
    filled: usize,
}

impl WeldTable {
    /// Empty table sized for `capacity` distinct keys at a 50% load factor.
    fn with_capacity(capacity: usize) -> Self {
        let size = capacity.saturating_mul(2).max(16).next_power_of_two();
        Self {
            mask: size - 1,
            keys: vec![(0, 0, 0); size],
            slots: vec![u32::MAX; size],
            filled: 0,
        }
    }

    /// FxHash-style 64-bit mix of the three lattice coordinates.
    fn hash(key: (i64, i64, i64)) -> usize {
        const PRIME: u64 = 0x517c_c1b7_2722_0a95;
        let mut mixed = (key.0 as u64).wrapping_mul(PRIME);
        mixed = (mixed ^ (key.1 as u64)).wrapping_mul(PRIME);
        mixed = (mixed ^ (key.2 as u64)).wrapping_mul(PRIME);
        // Fold the high half down: linear probing reads the low bits.
        ((mixed >> 32) ^ mixed) as usize
    }

    /// Welded slot of `key`, inserting it (as the next slot id) when new.
    ///
    /// Returns the slot and whether this call created it, so the caller can
    /// grow its parallel accumulation arrays in lockstep.
    fn slot_for(&mut self, key: (i64, i64, i64)) -> (u32, bool) {
        if (self.filled + 1) * 2 > self.keys.len() {
            self.grow();
        }

        let mut probe = Self::hash(key) & self.mask;
        loop {
            let slot = self.slots[probe];
            if slot == u32::MAX {
                let assigned = self.filled as u32;
                self.keys[probe] = key;
                self.slots[probe] = assigned;
                self.filled += 1;
                return (assigned, true);
            }
            if self.keys[probe] == key {
                return (slot, false);
            }
            probe = (probe + 1) & self.mask;
        }
    }

    /// Double the table and rehash in place.
    ///
    /// Normal welding never gets here (`with_capacity` reserves two slots per
    /// vertex), so this is the safety net that keeps `slot_for` terminating for
    /// any future caller.
    fn grow(&mut self) {
        let size = self.keys.len() * 2;
        let old_keys = std::mem::replace(&mut self.keys, vec![(0, 0, 0); size]);
        let old_slots = std::mem::replace(&mut self.slots, vec![u32::MAX; size]);
        self.mask = size - 1;

        for (key, slot) in old_keys.into_iter().zip(old_slots) {
            if slot == u32::MAX {
                continue;
            }
            let mut probe = Self::hash(key) & self.mask;
            while self.slots[probe] != u32::MAX {
                probe = (probe + 1) & self.mask;
            }
            self.keys[probe] = key;
            self.slots[probe] = slot;
        }
    }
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

    // Never wait forever: a wedged or lost GPU must surface as an error instead
    // of hanging the caller. Every failure path unmaps the slice first so the
    // staging buffer is left clean and reusable for the next read-back.
    match device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(READBACK_TIMEOUT),
    }) {
        Ok(status) if status.wait_finished() => {}
        Ok(status) => {
            buffer.unmap();
            return Err(FluidError::GpuExecution(format!(
                "device poll did not complete the {size}-byte GPU read-back ({status:?})"
            )));
        }
        Err(wgpu::PollError::Timeout) => {
            buffer.unmap();
            return Err(FluidError::GpuExecution(format!(
                "timed out after {READBACK_TIMEOUT:?} waiting for the GPU to finish a {size}-byte read-back"
            )));
        }
        Err(err) => {
            buffer.unmap();
            return Err(FluidError::GpuExecution(format!(
                "device poll failed during read-back of {size} bytes: {err}"
            )));
        }
    }

    match receiver.recv_timeout(READBACK_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            buffer.unmap();
            return Err(FluidError::GpuExecution(format!(
                "mapping {size} bytes of a GPU buffer failed: {error:?}"
            )));
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            buffer.unmap();
            return Err(FluidError::GpuExecution(format!(
                "timed out after {READBACK_TIMEOUT:?} waiting for a {size}-byte GPU read-back"
            )));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            buffer.unmap();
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

/// Convert an item count into a checked 2D dispatch size `(x, y)`.
///
/// Both meshing shaders linearize a 2D dispatch as
/// `gid.x + gid.y * (num_workgroups.x * WORKGROUP_SIZE)`, so a pass wider than
/// the device's per-dimension workgroup limit is split over Y rather than being
/// rejected. Returns a message naming `what` when even `limit x limit`
/// workgroups cannot cover `items`.
fn check_workgroups_2d(items: u64, what: &str, max_workgroups: u32) -> Result<(u32, u32), String> {
    let groups = items.div_ceil(u64::from(WORKGROUP_SIZE)).max(1);
    let lim = u64::from(max_workgroups.max(1));
    if groups <= lim {
        return Ok((groups as u32, 1));
    }
    let y = groups.div_ceil(lim);
    if y > lim {
        return Err(format!(
            "{what} pass needs {groups} workgroups exceeding 2D device dispatch limit ({lim}x{lim})"
        ));
    }
    let x = groups.div_ceil(y);
    Ok((x as u32, y as u32))
}

/// Surface SDF bind groups cached across frames, keyed by the particle buffer.
///
/// `wgpu::Buffer` compares by value (its wgpu handle), so the mesher rebuilds
/// these two groups only when the caller passes a different particle buffer and
/// every other frame costs no bind-group creation at all.
struct CachedSurfaceGroups {
    /// The particle buffer both groups were built against.
    particles: wgpu::Buffer,
    /// `sdf_a` -> `sdf_b` direction (clear, splat, finalize, even smoothing).
    forward: wgpu::BindGroup,
    /// `sdf_b` -> `sdf_a` direction (odd smoothing iterations).
    reverse: wgpu::BindGroup,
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
    /// `INDIRECT | STORAGE` workgroup counts written by `build_mc_dispatch`.
    mc_dispatch_args: wgpu::Buffer,
    readback: Option<wgpu::Buffer>,
    readback_capacity: u64,
    surface_layout: wgpu::BindGroupLayout,
    mc_layout: wgpu::BindGroupLayout,
    /// Bind group that feeds `counters` + `mc_dispatch_args` to the 1-thread
    /// dispatch builder; its buffers never change, so it is built once.
    dispatch_group: wgpu::BindGroup,
    /// Surface `clear`/`splat`/`finalize`/`smooth` groups, rebuilt only when the
    /// caller hands in a different particle buffer.
    surface_groups: Option<CachedSurfaceGroups>,
    /// Marching Cubes group over `sdf_a` (even smoothing iteration count).
    mc_field_a: Option<wgpu::BindGroup>,
    /// Marching Cubes group over `sdf_b` (odd smoothing iteration count).
    mc_field_b: Option<wgpu::BindGroup>,
    clear_pipeline: wgpu::ComputePipeline,
    accumulate_moments_pipeline: wgpu::ComputePipeline,
    finalize_moments_pipeline: wgpu::ComputePipeline,
    splat_pipeline: wgpu::ComputePipeline,
    finalize_pipeline: wgpu::ComputePipeline,
    smooth_pipeline: wgpu::ComputePipeline,
    classify_pipeline: wgpu::ComputePipeline,
    extract_pipeline: wgpu::ComputePipeline,
    dispatch_pipeline: wgpu::ComputePipeline,
}

impl GpuMesher {
    /// Create the mesher's GPU buffers and pipelines for `config`.
    ///
    /// Returns [`FluidError::MemoryBudgetExceeded`] when the SDF, cell, mesh and
    /// read-back buffers would not fit `config.memory_budget.max_vram_bytes`, and
    /// [`FluidError::InvalidConfig`] when the grid cannot be covered even by a
    /// two-dimensional dispatch.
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

        // The surface passes linearize `gid.y * (num_workgroups.x * WORKGROUP_SIZE)`,
        // so a grid wider than one dispatch dimension is split over Y: 208^3 to
        // 512^3 resolutions build and mesh cleanly instead of being rejected by
        // the obsolete one-dimensional workgroup check.
        check_workgroups_2d(cells, "surface SDF", max_workgroups)
            .map_err(FluidError::InvalidConfig)?;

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
            + DISPATCH_ARGS_BYTES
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
        // Written by `build_mc_dispatch`, then read back by the driver as the
        // argument block of `dispatch_workgroups_indirect`, all inside one pass.
        let mc_dispatch_args = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fluid-mesher-dispatch-args"),
            size: DISPATCH_ARGS_BYTES,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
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
        // One legal workgroup until the first `build_mc_dispatch` overwrites it.
        ctx.queue.write_buffer(
            &mc_dispatch_args,
            0,
            bytes_of(&GpuDispatchArgs {
                x: 1,
                y: 1,
                z: 1,
                _pad: 0,
            }),
        );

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

        let dispatch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fluid-mesher-dispatch-layout"),
            entries: &[
                storage_entry(0, false),
                storage_entry(1, false),
                storage_entry(2, true),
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
        let dispatch_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mc_dispatch.wgsl"),
            source: wgpu::ShaderSource::Wgsl(MC_DISPATCH_WGSL.into()),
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
        let dispatch_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("fluid-mesher-dispatch-pipeline-layout"),
                bind_group_layouts: &[Some(&dispatch_layout)],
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
        let accumulate_moments_pipeline = make_pipeline(
            "fluid-mesher-accumulate-moments",
            &surface_pipeline_layout,
            &surface_module,
            "accumulate_moments",
        );
        let finalize_moments_pipeline = make_pipeline(
            "fluid-mesher-finalize-moments",
            &surface_pipeline_layout,
            &surface_module,
            "finalize_moments",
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
        let dispatch_pipeline = make_pipeline(
            "fluid-mesher-build-mc-dispatch",
            &dispatch_pipeline_layout,
            &dispatch_module,
            "build_mc_dispatch",
        );

        let dispatch_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fluid-mesher-dispatch"),
            layout: &dispatch_layout,
            entries: &[
                buffer_entry(0, &counters),
                buffer_entry(1, &mc_dispatch_args),
                buffer_entry(2, &active_cells),
            ],
        });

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
            mc_dispatch_args,
            readback: None,
            readback_capacity: 0,
            surface_layout,
            mc_layout,
            dispatch_group,
            surface_groups: None,
            mc_field_a: None,
            mc_field_b: None,
            clear_pipeline,
            accumulate_moments_pipeline,
            finalize_moments_pipeline,
            splat_pipeline,
            finalize_pipeline,
            smooth_pipeline,
            classify_pipeline,
            extract_pipeline,
            dispatch_pipeline,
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
    /// The entire GPU pipeline - SDF clear, particle splat, finalize, `N`
    /// smoothing iterations, cell classification, dispatch building and indirect
    /// triangle extraction - is recorded into **one `CommandEncoder` and one
    /// `queue.submit()`**. The CPU never waits between classification and
    /// extraction, because the GPU sizes that dispatch itself from
    /// `counters[2]`; one 32-byte counter read-back then decides how many mesh
    /// bytes to fetch, and a second submit copies exactly those bytes into the
    /// reused staging buffer.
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

        self.ensure_bind_groups(particles_buf);
        let Some(surface_groups) = self.surface_groups.as_ref() else {
            return Err(FluidError::InvalidState(
                "surface bind groups were not created".into(),
            ));
        };
        let smooth_iters = self.config.meshing.sdf_smoothing_iters;
        // An even iteration count leaves the final field in `sdf_a`, an odd one
        // in `sdf_b` (the classifier and the extractor read the same buffer).
        let mc_field = if smooth_iters.is_multiple_of(2) {
            self.mc_field_a.as_ref()
        } else {
            self.mc_field_b.as_ref()
        };
        let Some(mc_field) = mc_field else {
            return Err(FluidError::InvalidState(
                "marching cubes bind group was not created".into(),
            ));
        };

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fluid-mesher"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("fluid-mesher"),
                timestamp_writes: None,
            });

            pass.set_pipeline(&self.clear_pipeline);
            pass.set_bind_group(0, &surface_groups.forward, &[]);
            pass.dispatch_workgroups(cell_groups.0, cell_groups.1, 1);

            if self.config.meshing.anisotropic {
                pass.set_pipeline(&self.accumulate_moments_pipeline);
                pass.set_bind_group(0, &surface_groups.forward, &[]);
                pass.dispatch_workgroups(splat_groups.0, splat_groups.1, 1);

                pass.set_pipeline(&self.finalize_moments_pipeline);
                pass.set_bind_group(0, &surface_groups.forward, &[]);
                pass.dispatch_workgroups(cell_groups.0, cell_groups.1, 1);
            }

            pass.set_pipeline(&self.splat_pipeline);
            pass.set_bind_group(0, &surface_groups.forward, &[]);
            pass.dispatch_workgroups(splat_groups.0, splat_groups.1, 1);

            pass.set_pipeline(&self.finalize_pipeline);
            pass.set_bind_group(0, &surface_groups.forward, &[]);
            pass.dispatch_workgroups(cell_groups.0, cell_groups.1, 1);

            if smooth_iters > 0 {
                pass.set_pipeline(&self.smooth_pipeline);
                for iteration in 0..smooth_iters {
                    let group = if iteration.is_multiple_of(2) {
                        &surface_groups.forward
                    } else {
                        &surface_groups.reverse
                    };
                    pass.set_bind_group(0, group, &[]);
                    pass.dispatch_workgroups(cell_groups.0, cell_groups.1, 1);
                }
            }

            pass.set_pipeline(&self.classify_pipeline);
            pass.set_bind_group(0, mc_field, &[]);
            pass.dispatch_workgroups(classify_groups.0, classify_groups.1, 1);

            // 1 thread turns `counters[2]` into the indirect argument block, then
            // the extractor is launched straight from that block: the pass runs
            // through on the GPU without a single CPU wait.
            pass.set_pipeline(&self.dispatch_pipeline);
            pass.set_bind_group(0, &self.dispatch_group, &[]);
            pass.dispatch_workgroups(1, 1, 1);

            pass.set_pipeline(&self.extract_pipeline);
            pass.set_bind_group(0, mc_field, &[]);
            pass.dispatch_workgroups_indirect(&self.mc_dispatch_args, 0);
        }
        encoder.copy_buffer_to_buffer(&self.counters, 0, &self.counters_staging, 0, COUNTERS_BYTES);
        self.ctx.queue.submit(Some(encoder.finish()));

        // The only counter read-back of the frame: 32 bytes carry the active
        // cell, vertex and triangle counts together.
        let extracted = self.read_counters()?;
        if extracted.overflow_flags & COUNTER_ACTIVE_OVERFLOW != 0 {
            return Err(FluidError::BufferOverflow {
                kind: "marching cubes active cells",
                needed: u64::from(extracted.active_cell_count),
                capacity: self.active_capacity,
            });
        }
        let active_limit = u32::try_from(self.active_capacity).unwrap_or(u32::MAX);
        let active_cells = extracted.active_cell_count.min(active_limit);
        if active_cells == 0 {
            return Ok(FluidMesh {
                active_cells: 0,
                extract_ms: started.elapsed().as_secs_f64() * 1000.0,
                ..FluidMesh::default()
            });
        }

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

        let vertex_read_bytes = vertex_count * VERTEX_STRIDE;
        let index_read_bytes = triangle_count * 3 * INDEX_STRIDE;
        let total_read_bytes = vertex_read_bytes + index_read_bytes;
        let staging = self.ensure_readback(total_read_bytes)?;

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fluid-mesher-readback"),
            });
        encoder.copy_buffer_to_buffer(&self.out_vertices, 0, &staging, 0, vertex_read_bytes);
        encoder.copy_buffer_to_buffer(
            &self.out_indices,
            0,
            &staging,
            vertex_read_bytes,
            index_read_bytes,
        );
        self.ctx.queue.submit(Some(encoder.finish()));

        let raw = map_and_read(&self.ctx.device, &staging, total_read_bytes)?;
        let split = usize::try_from(vertex_read_bytes).map_err(|_| {
            FluidError::GpuExecution("mesh read-back exceeds the host address space".into())
        })?;
        let (vertex_data, index_data) = raw.split_at(split.min(raw.len()));

        // Zero-copy slice decode: `bytemuck` reinterprets the mapped bytes in
        // place when the allocation is aligned (the common case) and copies once
        // into an aligned scratch only when it is not, so the old per-vertex
        // `pod_read_unaligned` byte-by-byte copy is gone.
        let mut aligned_vertices: Vec<GpuMeshVertex> = Vec::new();
        if bytemuck::try_cast_slice::<u8, GpuMeshVertex>(vertex_data).is_err() {
            let count = vertex_data.len() / size_of::<GpuMeshVertex>();
            aligned_vertices = vec![GpuMeshVertex::default(); count];
            bytemuck::cast_slice_mut::<GpuMeshVertex, u8>(&mut aligned_vertices)
                .copy_from_slice(&vertex_data[..count * size_of::<GpuMeshVertex>()]);
        }
        let vertices: &[GpuMeshVertex] = bytemuck::try_cast_slice::<u8, GpuMeshVertex>(vertex_data)
            .unwrap_or(aligned_vertices.as_slice());

        let mut positions: Vec<[f32; 3]> = Vec::with_capacity(vertices.len());
        let mut normals: Vec<[f32; 3]> = Vec::with_capacity(vertices.len());
        let mut velocities: Vec<[f32; 3]> = Vec::with_capacity(vertices.len());
        let mut edge_ids: Vec<u32> = Vec::with_capacity(vertices.len());
        for vertex in vertices {
            positions.push([
                finite_or_zero(vertex.pos[0]),
                finite_or_zero(vertex.pos[1]),
                finite_or_zero(vertex.pos[2]),
            ]);
            edge_ids.push(vertex.pos[3].to_bits());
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

        let mut aligned_indices: Vec<u32> = Vec::new();
        if bytemuck::try_cast_slice::<u8, u32>(index_data).is_err() {
            let count = index_data.len() / size_of::<u32>();
            aligned_indices = vec![0; count];
            bytemuck::cast_slice_mut::<u32, u8>(&mut aligned_indices)
                .copy_from_slice(&index_data[..count * size_of::<u32>()]);
        }
        let raw_indices: &[u32] =
            bytemuck::try_cast_slice::<u8, u32>(index_data).unwrap_or(aligned_indices.as_slice());

        let index_limit = u32::try_from(vertex_count).unwrap_or(u32::MAX);
        let mut indices: Vec<u32> = Vec::with_capacity(triangle_count as usize * 3);
        for triangle in raw_indices.as_chunks::<3>().0 {
            if triangle[0] < index_limit && triangle[1] < index_limit && triangle[2] < index_limit {
                indices.extend_from_slice(triangle);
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
        mesh.weld_by_edge_ids_and_smooth(
            &edge_ids,
            self.config.meshing.taubin_iters,
            0.5,
            -0.53,
            self.config.meshing.smooth_normals,
        );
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
                (self.config.liquid.rest_density * 100.0)
                    .round()
                    .clamp(100.0, 1.0e8) as u32,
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

    /// Build (or reuse) the bind groups the SDF and Marching Cubes passes need.
    ///
    /// The two surface groups embed the caller's particle buffer, so they are
    /// rebuilt only when that buffer changes (`wgpu::Buffer` compares by its
    /// handle); the Marching Cubes groups only reference the mesher's own
    /// `sdf_a` / `sdf_b` fields and are therefore built once, on first use.
    /// A steady-state frame therefore allocates no bind group at all.
    fn ensure_bind_groups(&mut self, particles: &wgpu::Buffer) {
        let reused = matches!(&self.surface_groups, Some(cached) if &cached.particles == particles);
        if !reused {
            self.surface_groups = Some(CachedSurfaceGroups {
                particles: particles.clone(),
                forward: self.build_surface_bind_group(particles, false),
                reverse: self.build_surface_bind_group(particles, true),
            });
        }
        if self.mc_field_a.is_none() {
            self.mc_field_a = Some(self.build_mc_bind_group(&self.sdf_a));
        }
        if self.mc_field_b.is_none() {
            self.mc_field_b = Some(self.build_mc_bind_group(&self.sdf_b));
        }
    }

    /// Surface bind group; `reverse` swaps the `sdf_a` / `sdf_b` ping-pong roles.
    fn build_surface_bind_group(&self, particles: &wgpu::Buffer, reverse: bool) -> wgpu::BindGroup {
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
    fn build_mc_bind_group(&self, field: &wgpu::Buffer) -> wgpu::BindGroup {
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
        check_workgroups_2d(items, what, self.max_workgroups).map_err(FluidError::GpuExecution)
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

    /// Marching Cubes triangle soup with duplicated corners: welding must merge
    /// the duplicates, keep every remapped index in range and (with `iters == 0`)
    /// leave the lattice positions untouched.
    #[test]
    fn welding_dedupes_sites_and_keeps_slots_consistent() {
        let mut positions: Vec<[f32; 3]> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();

        // 600 unique sites (12 x 10 x 5 lattice), each emitted twice.
        for i in 0..600_u32 {
            let site = [
                (i % 12) as f32 * 0.25,
                ((i / 12) % 10) as f32 * 0.25,
                (i / 120) as f32 * 0.25,
            ];
            positions.push(site);
            positions.push(site);
            if i % 3 == 0 && i >= 2 {
                indices.extend([2 * i, 2 * i - 1, 2 * i - 3]);
            }
        }

        let corners = positions.len();
        let mut mesh = FluidMesh {
            positions,
            indices,
            velocities: vec![[0.0; 3]; corners],
            ..FluidMesh::default()
        };
        // `iters == 0` must weld and rebuild normals without moving a vertex.
        mesh.taubin_smooth(0, 0.5, -0.53);

        assert_eq!(mesh.vertex_count(), 600);
        assert_eq!(mesh.normals.len(), 600);
        assert_eq!(mesh.velocities.len(), 600);
        assert!(
            mesh.indices
                .iter()
                .all(|&i| (i as usize) < mesh.vertex_count())
        );
        for position in &mesh.positions {
            for axis in position {
                let steps = axis / 0.25;
                assert!((steps - steps.round()).abs() < 1e-4, "{position:?}");
            }
        }
    }
}
