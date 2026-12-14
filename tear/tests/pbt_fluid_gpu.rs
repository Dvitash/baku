//! P-FLUID-GPU: properties of the pure-Rust + standalone-WGSL fluid host layer.
//!
//! These properties exercise every GPU-free entry point of `ba-fluid-gpu` and only
//! acquire a real `wgpu` device inside `p_fluid_gpu_physics_invariants` (and only when
//! an adapter exists). The configuration, emitter, collider, `.bfluid` and OpenVDB
//! paths are pure host code, so they must prove the lazy-initialisation guarantee: a
//! clean process never creates a `wgpu` instance or device while validating configs,
//! seeding emitters, round-tripping frames or writing `.vdb` bytes.
//!
//! Covers:
//! - **P-FLUID-GPU-1** valid `DomainConfig`s pass strict validation and a session stores
//!   them without any GPU work; NaN/Inf bounds, inverted or zero-volume domains,
//!   out-of-range resolutions, tiny VRAM budgets and over-budget grids return
//!   `InvalidConfig` or `MemoryBudgetExceeded` and never touch the GPU.
//! - **P-FLUID-GPU-2** triangle meshes are validated strictly (finite vertices,
//!   in-range indices, non-degenerate area) and every accepted mesh yields finite,
//!   unit-length SDF normals at arbitrary query points.
//! - **P-FLUID-GPU-3** every liquid emitter shape seeds finite particles inside the
//!   domain, respects `max_to_emit` exactly, clamps velocities to `max_speed` and is
//!   bit-identical for identical `(emitter, frame, seed, max_to_emit)`.
//! - **P-FLUID-GPU-4** `.bfluid` frames round-trip losslessly through memory and disk,
//!   and arbitrary/truncated/mutated/hostile buffers are rejected without panicking.
//! - **P-FLUID-GPU-5** sparse 8^3 `GasVolumeFrame`s write a valid, deterministic
//!   OpenVDB 224 file, sanitize NaN/Inf voxels to the grid background, and reject
//!   malformed geometry.
//! - **P-FLUID-GPU-6** a shrunk 16^3..24^3 liquid scene on a real GPU conserves
//!   particles, keeps every position/velocity finite, does not penetrate a static
//!   wall, retains fluid on a vertical sticky wall and replays bit-identically.

use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicUsize, Ordering};

use ba_fluid_gpu::bench_scene::vertical_wall_adhesion_probe;
use ba_fluid_gpu::collider::{Collider, ColliderShape, TriangleMeshData};
use ba_fluid_gpu::config::{
    DomainConfig, LiquidConfig, LiquidPreset, MemoryBudgetConfig, MeshingConfig, SolverMode,
};
use ba_fluid_gpu::emitter::{GasEmitter, GasEmitterShape, LiquidEmitter, LiquidEmitterShape};
use ba_fluid_gpu::error::FluidError;
use ba_fluid_gpu::export::{
    BFLUID_HEADER_LEN, BFLUID_MAGIC, BFLUID_VERSION, BfluidFrame, read_bfluid_bytes,
    read_bfluid_file, validate_mesh, write_bfluid_bytes, write_bfluid_file,
};
use ba_fluid_gpu::gas_solver::{GasBrickData, GasVolumeFrame};
use ba_fluid_gpu::gpu_context::{gpu_available, is_gpu_initialized};
use ba_fluid_gpu::mesher::FluidMesh;
use ba_fluid_gpu::session::FluidSession;
use ba_fluid_gpu::types::{GpuParticle, GpuWhitewater};
use ba_fluid_gpu::vdb_writer::write_vdb_bytes;
use tear_pbt::prelude::*;

/// One mebibyte, the unit of every VRAM guardrail in `MemoryBudgetConfig`.
const MIB: u64 = 1 << 20;
/// OpenVDB file-format version this writer emits.
const VDB_VERSION: u32 = 224;
/// Offset of the 36-byte ASCII UUID inside a `.vdb` header (after 21 fixed bytes).
const VDB_UUID_START: usize = 21;
/// Length of the OpenVDB ASCII UUID in bytes.
const VDB_UUID_LEN: usize = 36;

fn f32_in(range: RangeInclusive<f32>) -> Gen<f32> {
    r#gen::f64_range(f64::from(*range.start())..=f64::from(*range.end())).map(|v| v as f32)
}

fn valid_domain(res: u32, mode: SolverMode) -> DomainConfig {
    let liquid = LiquidConfig {
        max_particles: 20_000,
        ..LiquidConfig::from_preset(LiquidPreset::Water)
    };
    let meshing = MeshingConfig {
        max_vertices: 200_000,
        max_triangles: 200_000,
        ..MeshingConfig::default()
    };
    DomainConfig {
        mode,
        resolution: [res; 3],
        domain_min: [-1.0; 3],
        domain_max: [1.0; 3],
        liquid,
        meshing,
        memory_budget: MemoryBudgetConfig {
            max_vram_bytes: 2 * 1024 * MIB,
            max_sparse_bricks: 0,
        },
        ..DomainConfig::default()
    }
}

fn solver_mode(index: u8) -> SolverMode {
    match index % 3 {
        0 => SolverMode::Liquid,
        1 => SolverMode::Gas,
        _ => SolverMode::Coupled,
    }
}

// ---------------------------------------------------------------------------
// P-FLUID-GPU-1: config validation and VRAM guardrails
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum ConfigFault {
    None,
    NanGravity,
    InfBound,
    InvertedBounds,
    ZeroVolume,
    ResolutionTooSmall,
    ResolutionTooLarge,
    TinyVramBudget,
    VramBudgetExceeded,
}

#[derive(Clone, Debug)]
struct ConfigCase {
    config: DomainConfig,
    fault: ConfigFault,
    axis: usize,
}

fn config_fault() -> Gen<ConfigFault> {
    r#gen::frequency([
        (5, r#gen::constant(ConfigFault::None)),
        (1, r#gen::constant(ConfigFault::NanGravity)),
        (1, r#gen::constant(ConfigFault::InfBound)),
        (1, r#gen::constant(ConfigFault::InvertedBounds)),
        (1, r#gen::constant(ConfigFault::ZeroVolume)),
        (1, r#gen::constant(ConfigFault::ResolutionTooSmall)),
        (1, r#gen::constant(ConfigFault::ResolutionTooLarge)),
        (1, r#gen::constant(ConfigFault::TinyVramBudget)),
        (1, r#gen::constant(ConfigFault::VramBudgetExceeded)),
    ])
}

fn config_case() -> Gen<ConfigCase> {
    r#gen::tuple((
        config_fault(),
        r#gen::usize_range(0..=5),
        r#gen::u8_range(0..=2),
        r#gen::i32_range(-200..=200),
        r#gen::u8_range(0..=7),
    ))
    .map(|(fault, res_index, mode, wind_hundredths, axis)| {
        let resolutions = [8usize, 16, 24, 32, 64, 128];
        let res = resolutions[res_index] as u32;
        let mut config = valid_domain(res, solver_mode(mode));
        config.wind[0] = wind_hundredths as f32 * 0.01;
        config.vortex_strength = wind_hundredths as f32 * 0.005;
        config.seed = 0xBA5E_F100_D00D ^ u64::from(wind_hundredths as u8);
        let axis = usize::from(axis % 3);
        match fault {
            ConfigFault::None => {}
            ConfigFault::NanGravity => config.gravity[axis] = f32::NAN,
            ConfigFault::InfBound => config.domain_max[axis] = f32::INFINITY,
            ConfigFault::InvertedBounds => {
                config.domain_min[axis] = 1.0;
                config.domain_max[axis] = -1.0;
            }
            ConfigFault::ZeroVolume => config.domain_max[axis] = config.domain_min[axis],
            ConfigFault::ResolutionTooSmall => {
                config.resolution[axis] = if axis == 0 { 0 } else { 7 };
            }
            ConfigFault::ResolutionTooLarge => config.resolution[axis] = 513,
            ConfigFault::TinyVramBudget => {
                config.memory_budget.max_vram_bytes = 1 + (wind_hundredths.unsigned_abs() as u64);
            }
            ConfigFault::VramBudgetExceeded => {
                config.mode = SolverMode::Liquid;
                config.resolution = [64, 64, 64];
                config.memory_budget.max_vram_bytes = 16 * MIB;
            }
        }
        ConfigCase {
            config,
            fault,
            axis,
        }
    })
}

fn fault_is_matched(err: &FluidError, fault: ConfigFault) -> bool {
    match fault {
        ConfigFault::None => false,
        ConfigFault::VramBudgetExceeded => {
            matches!(err, FluidError::MemoryBudgetExceeded { .. })
        }
        ConfigFault::NanGravity
        | ConfigFault::InfBound
        | ConfigFault::InvertedBounds
        | ConfigFault::ZeroVolume
        | ConfigFault::ResolutionTooSmall
        | ConfigFault::ResolutionTooLarge
        | ConfigFault::TinyVramBudget => matches!(err, FluidError::InvalidConfig(_)),
    }
}

fn valid_liquid_emitter() -> LiquidEmitter {
    LiquidEmitter {
        id: "probe-drop".into(),
        shape: LiquidEmitterShape::Sphere {
            center: [0.0, 0.0, 0.0],
            radius: 0.2,
        },
        initial_velocity: [0.0, 0.0, -1.0],
        continuous: false,
        particles_per_cell: 1,
        start_frame: 0,
        end_frame: Some(0),
        jitter: 0.25,
        enabled: true,
    }
}

fn valid_gas_emitter() -> GasEmitter {
    GasEmitter {
        id: "probe-fire".into(),
        shape: GasEmitterShape::Sphere {
            center: [0.0, 0.0, 0.0],
            radius: 0.2,
        },
        density: 1.0,
        temperature_k: 1200.0,
        fuel: 1.0,
        speed: 1.0,
        emission_rate: 1.0,
        start_frame: 0,
        end_frame: None,
        enabled: true,
    }
}

fn valid_obstacle() -> Collider {
    Collider {
        id: "probe-plane".into(),
        shape: ColliderShape::Plane {
            normal: [0.0, 1.0, 0.0],
            offset: -0.9,
        },
        linear_velocity: [0.0; 3],
        angular_velocity: [0.0; 3],
        sticky: true,
        friction_override: None,
        adhesion_override: None,
        enabled: true,
    }
}

/// A clean-subprocess probe. It runs a deterministic corpus of every GPU-free path and
/// proves the process never latches `is_gpu_initialized`; the properties invoke it as a
/// child process so a concurrently running GPU property cannot pollute the observation.
#[test]
#[ignore = "run in a clean subprocess by the lazy-initialisation properties"]
fn zero_gpu_purity_probe() {
    assert!(
        !is_gpu_initialized(),
        "probe process already initialised a wgpu device"
    );
    for i in 0..64u64 {
        let mode = solver_mode(i as u8);
        let config = valid_domain(16, mode);
        assert!(config.validate().is_ok());
        let mut session = FluidSession::new();
        session.init_domain(config).unwrap();
        session.add_emitter(valid_liquid_emitter()).unwrap();
        session.add_gas_emitter(valid_gas_emitter()).unwrap();
        session.add_obstacle(valid_obstacle()).unwrap();
        assert!(session.adapter_summary().is_none());
        session.reset().unwrap();
        assert!(session.adapter_summary().is_none());
        assert!(!is_gpu_initialized(), "iteration {i} touched the GPU");
    }

    let bad = DomainConfig {
        gravity: [f32::NAN, 0.0, 0.0],
        ..valid_domain(16, SolverMode::Liquid)
    };
    assert!(bad.validate().is_err());

    let mesh = FluidMesh {
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        normals: vec![[0.0, 0.0, 1.0]; 3],
        velocities: vec![[0.0; 3]; 3],
        indices: vec![0, 1, 2],
        ..FluidMesh::default()
    };
    let frame = BfluidFrame {
        frame: 1,
        mesh,
        whitewater: vec![],
    };
    let bytes = write_bfluid_bytes(&frame).unwrap();
    assert_eq!(read_bfluid_bytes(&bytes).unwrap().frame, 1);
    assert!(!is_gpu_initialized(), "bfluid round-trip touched the GPU");

    assert!(!is_gpu_initialized());
}

/// Runs `zero_gpu_purity_probe` in a fresh process and fails if it is not clean.
fn assert_clean_process_probe() {
    let exe = std::env::current_exe().expect("integration test binary path");
    let status = std::process::Command::new(exe)
        .args([
            "--exact",
            "zero_gpu_purity_probe",
            "--ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .status()
        .expect("spawn zero-GPU purity probe");
    assert!(
        status.success(),
        "zero-GPU purity probe failed with {status}"
    );
}

#[tear_pbt::test]
fn p_fluid_config_validation_and_vram_guardrails() {
    assert_clean_process_probe();
    property(config_case(), |cx, case| {
        let label = format!("{:?}", case.fault);
        cx.collect(&label);
        match case.fault {
            ConfigFault::None => {
                prop_assert!(
                    case.config.validate().is_ok(),
                    "valid config was rejected: {:?}",
                    case.config.validate()
                );
                let cells = case
                    .config
                    .total_cells()
                    .expect("valid resolution product must not overflow");
                let expected = u64::from(case.config.resolution[0])
                    * u64::from(case.config.resolution[1])
                    * u64::from(case.config.resolution[2]);
                prop_assert_eq!(cells, expected);
                prop_assert!(
                    case.config.estimate_vram_bytes() <= case.config.memory_budget.max_vram_bytes,
                    "valid config must fit its own budget"
                );
                prop_assert!(matches!(
                    case.config.mode,
                    SolverMode::Liquid | SolverMode::Gas | SolverMode::Coupled
                ));
                prop_assert!(case.config.voxel_size().is_finite());
                prop_assert!(case.config.voxel_size() > 0.0);
                prop_assert!(case.config.frame_dt().is_finite());
            }
            fault => {
                let err = case
                    .config
                    .validate()
                    .err()
                    .unwrap_or_else(|| panic!("{fault:?} config unexpectedly validated"));
                prop_assert!(
                    fault_is_matched(&err, fault),
                    "{fault:?} produced the wrong error: {err}"
                );
            }
        }

        // The session must mirror validation and never acquire a GPU context.
        let mut session = FluidSession::new();
        let initialized = session.init_domain(case.config.clone());
        if matches!(case.fault, ConfigFault::None) {
            prop_assert!(initialized.is_ok());
            prop_assert!(session.is_initialized());
            prop_assert!(!session.is_cancelled());
            prop_assert_eq!(session.current_frame(), 0);
            prop_assert!(session.last_telemetry().is_none());
            let stored = session.domain().expect("stored domain");
            prop_assert_eq!(stored.mode, case.config.mode);
            prop_assert_eq!(stored.resolution, case.config.resolution);
            prop_assert_eq!(session.liquid_emitters().len(), 0);
            session.add_emitter(valid_liquid_emitter()).unwrap();
            session.add_gas_emitter(valid_gas_emitter()).unwrap();
            session.add_obstacle(valid_obstacle()).unwrap();
            prop_assert_eq!(session.liquid_emitters().len(), 1);
            prop_assert_eq!(session.gas_emitters().len(), 1);
            prop_assert_eq!(session.obstacles().len(), 1);
            prop_assert!(session.reset().is_ok());
            prop_assert_eq!(session.current_frame(), 0);
            prop_assert!(!session.is_cancelled());
        } else {
            let err = initialized.expect_err("invalid config must be rejected");
            prop_assert!(
                fault_is_matched(&err, case.fault),
                "session init produced the wrong error: {err}"
            );
            prop_assert!(!session.is_initialized());
            prop_assert!(session.domain().is_none());
            prop_assert_eq!(session.current_frame(), 0);
        }
        prop_assert!(
            session.adapter_summary().is_none(),
            "GPU-free configuration work must not create a device (axis {})",
            case.axis
        );
    })
    .property_id("P-FLUID-GPU-1")
    .title("Domain configuration validation and VRAM guardrails stay on the CPU")
    .seed(0xBAF1_00D1)
    .check();
}

// ---------------------------------------------------------------------------
// P-FLUID-GPU-2: malformed mesh & collider rejection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum MeshFault {
    None,
    NanVertex,
    InfVertex,
    OutOfBoundsIndex,
    Empty,
    Degenerate,
    RepeatedIndex,
}

#[derive(Clone, Debug)]
struct MeshCase {
    fault: MeshFault,
    offset: [f32; 3],
    scale: f32,
}

fn mesh_fault() -> Gen<MeshFault> {
    r#gen::frequency([
        (4, r#gen::constant(MeshFault::None)),
        (1, r#gen::constant(MeshFault::NanVertex)),
        (1, r#gen::constant(MeshFault::InfVertex)),
        (1, r#gen::constant(MeshFault::OutOfBoundsIndex)),
        (1, r#gen::constant(MeshFault::Empty)),
        (1, r#gen::constant(MeshFault::Degenerate)),
        (1, r#gen::constant(MeshFault::RepeatedIndex)),
    ])
}

fn mesh_case() -> Gen<MeshCase> {
    r#gen::tuple((
        mesh_fault(),
        f32_in(-2.0..=2.0),
        f32_in(-2.0..=2.0),
        f32_in(-2.0..=2.0),
        f32_in(0.1..=3.0),
    ))
    .map(|(fault, x, y, z, scale)| MeshCase {
        fault,
        offset: [x, y, z],
        scale,
    })
}

/// Eight cube corners and twelve consistently wound triangles: every triangle is
/// non-degenerate whatever the positive scale and translation.
fn cube_mesh(offset: [f32; 3], scale: f32) -> TriangleMeshData {
    let corners = [
        [0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [1.0, 0.0, 1.0],
        [1.0, 1.0, 1.0],
        [0.0, 1.0, 1.0],
    ];
    let vertices = corners
        .iter()
        .map(|corner| {
            [
                offset[0] + corner[0] * scale,
                offset[1] + corner[1] * scale,
                offset[2] + corner[2] * scale,
            ]
        })
        .collect();
    let triangles = vec![
        [0, 2, 1],
        [0, 3, 2],
        [4, 5, 6],
        [4, 6, 7],
        [0, 1, 5],
        [0, 5, 4],
        [1, 2, 6],
        [1, 6, 5],
        [2, 3, 7],
        [2, 7, 6],
        [3, 0, 4],
        [3, 4, 7],
    ];
    TriangleMeshData {
        vertices,
        triangles,
    }
}

impl MeshCase {
    fn mesh(&self) -> TriangleMeshData {
        let mut mesh = cube_mesh(self.offset, self.scale);
        match self.fault {
            MeshFault::None => {}
            MeshFault::NanVertex => mesh.vertices[0][0] = f32::NAN,
            MeshFault::InfVertex => mesh.vertices[0][1] = f32::INFINITY,
            MeshFault::OutOfBoundsIndex => {
                mesh.triangles[0][0] = mesh.vertices.len() as u32;
            }
            MeshFault::Empty => {
                mesh.vertices.clear();
                mesh.triangles.clear();
            }
            MeshFault::Degenerate => {
                mesh.vertices.fill(self.offset);
            }
            MeshFault::RepeatedIndex => {
                mesh.triangles = vec![[0, 0, 1]; 12];
            }
        }
        mesh
    }

    fn probe_points(&self) -> [[f32; 3]; 5] {
        let [x, y, z] = self.offset;
        let s = self.scale * 0.5;
        [
            [x, y, z],
            [x + s, y, z],
            [x - s, y, z],
            [x, y + s, z],
            [x, y, z + s],
        ]
    }
}

#[tear_pbt::test]
fn p_fluid_malformed_mesh_and_collider_rejection() {
    property(mesh_case(), |cx, case| {
        cx.collect(&format!("{:?}", case.fault));
        let mesh = case.mesh();
        let shape = LiquidEmitterShape::MeshSurface {
            vertices: mesh.vertices.clone(),
            triangles: mesh.triangles.clone(),
        };
        let collider = Collider {
            id: "generated-mesh".into(),
            shape: ColliderShape::TriangleMesh(mesh.clone()),
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
            sticky: false,
            friction_override: None,
            adhesion_override: None,
            enabled: true,
        };

        if matches!(case.fault, MeshFault::None) {
            prop_assert!(mesh.validate().is_ok());
            prop_assert!(collider.validate().is_ok());
            prop_assert!(shape.validate().is_ok());
            prop_assert_eq!(mesh.triangles.len(), 12);
            for point in case.probe_points() {
                let (normal, distance) = collider.evaluate_sdf(point);
                prop_assert!(
                    normal.iter().all(|lane| lane.is_finite()),
                    "non-finite SDF normal {normal:?} at {point:?}"
                );
                prop_assert!(
                    distance.is_finite(),
                    "non-finite SDF distance {distance} at {point:?}"
                );
                let length =
                    (normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2]).sqrt();
                prop_assert!(
                    (length - 1.0).abs() < 1.0e-3,
                    "SDF normal {normal:?} is not unit length ({length})"
                );
            }
        } else {
            prop_assert!(matches!(
                mesh.validate(),
                Err(FluidError::InvalidGeometry(_))
            ));
            prop_assert!(matches!(
                collider.validate(),
                Err(FluidError::InvalidGeometry(_))
            ));
            prop_assert!(matches!(
                shape.validate(),
                Err(FluidError::InvalidGeometry(_))
            ));
        }
    })
    .property_id("P-FLUID-GPU-2")
    .title("Triangle meshes are validated strictly and accepted meshes give finite SDF normals")
    .seed(0xBAF1_00D2)
    .check();
}

// ---------------------------------------------------------------------------
// P-FLUID-GPU-3: emitter conservation and determinism
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct EmitterCase {
    shape_index: u8,
    a: f32,
    b: f32,
    seed: u64,
    max_to_emit: usize,
    particles_per_cell: u32,
    jitter: f32,
    continuous: bool,
    start_frame: u32,
    frame: u32,
    end_frame: Option<u32>,
    velocity: [f32; 3],
    max_speed: f32,
}

fn emitter_case() -> Gen<EmitterCase> {
    r#gen::tuple((
        r#gen::tuple((
            r#gen::u8_range(0..=6),
            f32_in(0.0..=1.0),
            f32_in(0.0..=1.0),
            r#gen::u64_range(0..=u64::MAX),
            r#gen::usize_range(0..=2_000),
            r#gen::u32_range(1..=4),
            f32_in(0.0..=1.0),
            // Far below every shape's natural seed speed, so the emitter speed
            // clamp in `emit_particles` is genuinely exercised.
            f32_in(0.2..=2.5),
        )),
        r#gen::tuple((
            r#gen::bool(),
            r#gen::u32_range(0..=4),
            r#gen::u32_range(0..=8),
            f32_in(-0.5..=0.5),
            f32_in(-0.5..=0.5),
            r#gen::bool(),
        )),
    ))
    .map(
        |(
            (shape_index, a, b, seed, max_to_emit, particles_per_cell, jitter, max_speed),
            (continuous, start_frame, frame, vx, vy, bounded),
        )| {
            EmitterCase {
                shape_index,
                a,
                b,
                seed,
                max_to_emit,
                particles_per_cell,
                jitter,
                continuous,
                start_frame,
                frame,
                end_frame: bounded.then_some(start_frame + 1 + (seed as u32 % 4)),
                velocity: [vx, vy, 0.0],
                max_speed,
            }
        },
    )
}

impl EmitterCase {
    fn shape(&self) -> LiquidEmitterShape {
        let a = self.a;
        let b = self.b;
        match self.shape_index {
            0 => LiquidEmitterShape::Sphere {
                center: [0.0, 0.0, 0.0],
                radius: 0.05 + 0.35 * a,
            },
            1 => {
                let half = 0.05 + 0.4 * a;
                LiquidEmitterShape::Box {
                    min: [-half, -half, -half],
                    max: [half, half, half],
                }
            }
            2 => LiquidEmitterShape::Cylinder {
                center: [0.0, 0.0, 0.0],
                radius: 0.05 + 0.3 * a,
                height: 0.2 + 0.5 * b,
            },
            3 => LiquidEmitterShape::Jet {
                origin: [0.0, 0.0, -0.35],
                direction: [a - 0.5, b - 0.5, 1.0],
                radius: 0.05 + 0.2 * a,
            },
            4 => {
                let major = 0.15 + 0.15 * a;
                LiquidEmitterShape::CrownRing {
                    center: [0.0, 0.0, -0.2],
                    major_radius: major,
                    tube_radius: 0.02 + 0.05 * a.min(0.8),
                    outward_speed: 1.0 + 2.0 * b,
                    upward_speed: 0.5 + 1.5 * a,
                }
            }
            5 => LiquidEmitterShape::WallSplat {
                origin: [-0.45, 0.0, 0.0],
                target_normal: [1.0, a - 0.5, b - 0.5],
                radius: 0.05 + 0.25 * a,
                speed: 0.5 + 3.0 * b,
                spread_angle_rad: 0.1 + 1.2 * a,
            },
            _ => LiquidEmitterShape::MeshSurface {
                vertices: vec![
                    [-0.3, -0.3, -0.1 + 0.2 * a],
                    [0.3, -0.3, -0.1 + 0.2 * b],
                    [0.3, 0.3, -0.1],
                    [-0.3, 0.3, 0.1],
                ],
                triangles: vec![[0, 1, 2], [0, 2, 3]],
            },
        }
    }

    fn emitter(&self) -> LiquidEmitter {
        LiquidEmitter {
            id: format!("emitter-{}", self.shape_index),
            shape: self.shape(),
            initial_velocity: self.velocity,
            continuous: self.continuous,
            particles_per_cell: self.particles_per_cell,
            start_frame: self.start_frame,
            end_frame: self.end_frame,
            jitter: self.jitter,
            enabled: true,
        }
    }
}

fn emitter_domain() -> DomainConfig {
    let liquid = LiquidConfig {
        max_particles: 50_000,
        ..LiquidConfig::from_preset(LiquidPreset::Water)
    };
    let mut domain = valid_domain(32, SolverMode::Liquid);
    domain.domain_min = [-0.5; 3];
    domain.domain_max = [0.5; 3];
    domain.max_speed = 20.0;
    domain.liquid = liquid;
    domain
}

fn particle_bits(particle: &GpuParticle) -> [u32; 20] {
    let mut bits = [0u32; 20];
    for (lane_index, lane) in [
        particle.pos_mass,
        particle.vel_vol,
        particle.c0_wet,
        particle.c1_age,
        particle.c2_flags,
    ]
    .iter()
    .enumerate()
    {
        for (component, value) in lane.iter().enumerate() {
            bits[lane_index * 4 + component] = value.to_bits();
        }
    }
    bits
}

/// Mean world-Z of the particles whose c2_flags bit 0 marks them active.
///
/// Returns (active_count, mean_z); inactive slots left over from the emitter
/// budget keep their default zero position and must not dilute the statistic.
fn active_mean_z(particles: &[GpuParticle]) -> (usize, f64) {
    let mut active = 0usize;
    let mut sum = 0.0f64;
    for particle in particles {
        if particle.c2_flags[3].to_bits() & 1 == 1 {
            active += 1;
            sum += f64::from(particle.pos_mass[2]);
        }
    }
    let mean = if active == 0 {
        0.0
    } else {
        sum / active as f64
    };
    (active, mean)
}

#[tear_pbt::test]
fn p_fluid_emitter_conservation_and_determinism() {
    property(emitter_case(), |cx, case| {
        let mut domain = emitter_domain();
        // A per-case cap inside [0.2, 2.5] m/s, below every shape's natural
        // seed speed, so the clamp branch in emit_particles is truly reached.
        domain.max_speed = case.max_speed;
        let emitter = case.emitter();
        prop_assert!(emitter.validate().is_ok());
        cx.collect(&format!("shape{}", case.shape_index));
        cx.collect(&format!("max_speed{:.1}", case.max_speed));

        let particles = emitter
            .emit_particles(&domain, case.frame, case.seed, case.max_to_emit)
            .expect("validated emitter must seed");

        // `max_to_emit` is a hard bound, including the zero budget.
        prop_assert!(
            particles.len() <= case.max_to_emit,
            "emitted {} particles for a budget of {}",
            particles.len(),
            case.max_to_emit
        );
        if case.max_to_emit == 0 || !emitter.is_active(case.frame) {
            prop_assert!(particles.is_empty());
        }

        for particle in &particles {
            for axis in 0..3 {
                let position = particle.pos_mass[axis];
                prop_assert!(
                    position.is_finite(),
                    "non-finite position lane {axis}: {position}"
                );
                prop_assert!(position >= domain.domain_min[axis] - 1.0e-6);
                prop_assert!(position <= domain.domain_max[axis] + 1.0e-6);
                prop_assert!(particle.vel_vol[axis].is_finite());
            }
            let speed = (particle.vel_vol[0] * particle.vel_vol[0]
                + particle.vel_vol[1] * particle.vel_vol[1]
                + particle.vel_vol[2] * particle.vel_vol[2])
                .sqrt();
            prop_assert!(
                speed <= domain.max_speed * 1.0001 + 1.0e-6,
                "seed velocity {speed} exceeds max_speed {}",
                domain.max_speed
            );
            prop_assert!(particle.pos_mass[3].is_finite() && particle.pos_mass[3] > 0.0);
            prop_assert_eq!(particle.c2_flags[3].to_bits() & 1, 1);
            prop_assert!(particle.c0_wet.iter().all(|lane| lane.is_finite()));
            prop_assert!(particle.c1_age.iter().all(|lane| lane.is_finite()));
        }

        // Exact replay for the same emitter, frame, seed and budget.
        let replay = emitter
            .emit_particles(&domain, case.frame, case.seed, case.max_to_emit)
            .expect("replay must seed");
        prop_assert_eq!(replay.len(), particles.len());
        for (index, (a, b)) in particles.iter().zip(&replay).enumerate() {
            prop_assert!(
                particle_bits(a) == particle_bits(b),
                "particle {} differs on replay",
                index
            );
        }

        // A shape that overfills the domain hits the budget exactly.
        let giant = LiquidEmitter {
            id: "giant".into(),
            shape: LiquidEmitterShape::Sphere {
                center: [0.0, 0.0, 0.0],
                radius: 0.45,
            },
            initial_velocity: [0.0; 3],
            continuous: true,
            particles_per_cell: case.particles_per_cell,
            start_frame: 0,
            end_frame: None,
            jitter: case.jitter,
            enabled: true,
        };
        let bound = 1 + (case.seed % 400) as usize;
        let filled = giant
            .emit_particles(&domain, 0, case.seed, bound)
            .expect("giant sphere must seed");
        prop_assert!(
            !filled.is_empty() && filled.len() <= bound,
            "max_to_emit bound violated: {} > {bound}",
            filled.len()
        );
        let single = giant
            .emit_particles(&domain, 0, case.seed, 1)
            .expect("giant sphere must seed one particle");
        prop_assert!(
            single.len() == 1,
            "a budget of one yields exactly one particle, got {}",
            single.len()
        );
    })
    .property_id("P-FLUID-GPU-3")
    .title("Liquid emitters are bounded, in-domain, finite and bit-deterministic")
    .seed(0xBAF1_00D3)
    .check();
}

// ---------------------------------------------------------------------------
// P-FLUID-GPU-4: .bfluid round-trip and hostile-buffer rejection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Mutation {
    Truncate,
    Append,
    Magic,
    Version,
    IndexCount,
    VertexCount,
    NanFloat,
    BadKind,
    HugeCounts,
}

fn mutation_gen() -> Gen<Mutation> {
    r#gen::frequency([
        (2, r#gen::constant(Mutation::Truncate)),
        (1, r#gen::constant(Mutation::Append)),
        (1, r#gen::constant(Mutation::Magic)),
        (1, r#gen::constant(Mutation::Version)),
        (1, r#gen::constant(Mutation::IndexCount)),
        (1, r#gen::constant(Mutation::VertexCount)),
        (1, r#gen::constant(Mutation::NanFloat)),
        (1, r#gen::constant(Mutation::BadKind)),
        (1, r#gen::constant(Mutation::HugeCounts)),
    ])
}

#[derive(Clone, Debug)]
struct BfluidCase {
    frame: u32,
    positions: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
    whitewater: Vec<GpuWhitewater>,
    mutation: Mutation,
    cut: usize,
    junk: Vec<u8>,
}

fn coord3() -> Gen<[f32; 3]> {
    f32_in(-8.0..=8.0).flat_map(|x| {
        f32_in(-8.0..=8.0).flat_map(move |y| f32_in(-8.0..=8.0).map(move |z| [x, y, z]))
    })
}

fn whitewater_case() -> Gen<GpuWhitewater> {
    f32_in(-5.0..=5.0).flat_map(|x| {
        f32_in(-5.0..=5.0).flat_map(move |y| {
            f32_in(-5.0..=5.0).flat_map(move |z| {
                f32_in(0.1..=2.0).flat_map(move |life| {
                    r#gen::u8_range(0..=2).flat_map(move |kind| {
                        f32_in(0.001..=0.05).flat_map(move |radius| {
                            f32_in(0.0..=1.0).flat_map(move |foam| {
                                r#gen::constant(GpuWhitewater {
                                    pos_life: [x, y, z, life],
                                    vel_kind: [y, z, x, f32::from(kind)],
                                    meta: [radius, life, foam, 0.0],
                                })
                            })
                        })
                    })
                })
            })
        })
    })
}

fn bfluid_case() -> Gen<BfluidCase> {
    r#gen::vec(coord3(), 3..=20).flat_map(|positions| {
        let vertex_count = positions.len() as u32;
        let positions_outer = positions.clone();
        r#gen::vec(
            r#gen::vec(r#gen::u32_range(0..=vertex_count - 1), 3..=3)
                .map(|corners| [corners[0], corners[1], corners[2]]),
            1..=10,
        )
        .flat_map(move |triangles| {
            let positions = positions_outer.clone();
            let triangles = triangles.clone();
            r#gen::tuple((
                mutation_gen(),
                r#gen::usize_range(0..=16),
                r#gen::bytes_len(0..=256),
                r#gen::u32_range(0..=1_000_000),
            ))
            .flat_map(move |(mutation, cut, junk, frame)| {
                // BadKind rewrites the kind lane of the last whitewater record, so
                // it must have one. An empty vector would silently fall back to a
                // Version mutation and leave the whitewater kind check untested.
                let lengths = if matches!(mutation, Mutation::BadKind) {
                    1..=6
                } else {
                    0..=6
                };
                let positions = positions.clone();
                let triangles = triangles.clone();
                let junk = junk.clone();
                r#gen::vec(whitewater_case(), lengths).map(move |whitewater| BfluidCase {
                    frame,
                    positions: positions.clone(),
                    triangles: triangles.clone(),
                    whitewater,
                    mutation,
                    cut,
                    junk: junk.clone(),
                })
            })
        })
    })
}

fn normalized(value: [f32; 3]) -> [f32; 3] {
    let length = (value[0] * value[0] + value[1] * value[1] + value[2] * value[2]).sqrt();
    if length.is_finite() && length > 1.0e-6 {
        [value[0] / length, value[1] / length, value[2] / length]
    } else {
        [0.0, 1.0, 0.0]
    }
}

impl BfluidCase {
    fn mesh(&self) -> FluidMesh {
        FluidMesh {
            positions: self.positions.clone(),
            normals: self.positions.iter().map(|p| normalized(*p)).collect(),
            velocities: self
                .positions
                .iter()
                .map(|p| [p[0] * 0.1, p[1] * 0.1, p[2] * 0.1])
                .collect(),
            indices: self
                .triangles
                .iter()
                .flat_map(|triangle| triangle.iter().copied())
                .collect(),
            active_cells: 7,
            vertex_overflow: false,
            triangle_overflow: false,
            extract_ms: 0.5,
        }
    }

    fn mutated(&self, bytes: &[u8]) -> Vec<u8> {
        let mut hostile = bytes.to_vec();
        match self.mutation {
            Mutation::Truncate => {
                let keep = self.cut % hostile.len();
                hostile.truncate(keep);
            }
            Mutation::Append => hostile.push(0xAB),
            Mutation::Magic => hostile[0] ^= 0xFF,
            Mutation::Version => {
                hostile[4..8].copy_from_slice(&(BFLUID_VERSION + 1).to_le_bytes());
            }
            Mutation::IndexCount => hostile[16..20].copy_from_slice(&4u32.to_le_bytes()),
            Mutation::VertexCount => hostile[12..16].copy_from_slice(&0u32.to_le_bytes()),
            Mutation::NanFloat => {
                hostile[24..28].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
            }
            Mutation::BadKind => {
                // The generator guarantees a record exists whenever this mutation
                // is drawn, so this always reaches the whitewater kind validator.
                assert!(
                    !self.whitewater.is_empty(),
                    "BadKind is generated only with a non-empty whitewater payload"
                );
                // vel_kind.w is the 8th float of the last 48-byte record.
                let kind_at = hostile.len() - 20;
                hostile[kind_at..kind_at + 4].copy_from_slice(&7.0f32.to_bits().to_le_bytes());
            }
            Mutation::HugeCounts => {
                hostile[12..16].copy_from_slice(&0x0010_0000u32.to_le_bytes());
                hostile[20..24].copy_from_slice(&0x0010_0000u32.to_le_bytes());
            }
        }
        hostile
    }
}

fn same_whitewater(a: &GpuWhitewater, b: &GpuWhitewater) -> bool {
    a.pos_life.map(f32::to_bits) == b.pos_life.map(f32::to_bits)
        && a.vel_kind.map(f32::to_bits) == b.vel_kind.map(f32::to_bits)
        && a.meta.map(f32::to_bits) == b.meta.map(f32::to_bits)
}

#[tear_pbt::test]
fn p_fluid_bfluid_roundtrip_and_fuzz_rejection() {
    property(bfluid_case(), |cx, case| {
        cx.collect(&format!("{:?}", case.mutation));
        let mesh = case.mesh();
        prop_assert!(validate_mesh(&mesh).is_ok());
        let frame = BfluidFrame {
            frame: case.frame,
            mesh,
            whitewater: case.whitewater.clone(),
        };
        let bytes = write_bfluid_bytes(&frame).expect("valid frame must serialise");
        prop_assert!(bytes.len() >= BFLUID_HEADER_LEN);
        prop_assert_eq!(&bytes[..4], BFLUID_MAGIC.as_slice());
        prop_assert_eq!(
            u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            BFLUID_VERSION
        );

        let decoded = read_bfluid_bytes(&bytes).expect("own bytes must parse");
        prop_assert_eq!(decoded.frame, frame.frame);
        prop_assert_eq!(decoded.mesh.positions.len(), frame.mesh.positions.len());
        prop_assert_eq!(decoded.mesh.indices, frame.mesh.indices);
        prop_assert_eq!(decoded.whitewater.len(), frame.whitewater.len());
        for (a, b) in decoded.mesh.positions.iter().zip(&frame.mesh.positions) {
            prop_assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits));
        }
        for (a, b) in decoded.mesh.normals.iter().zip(&frame.mesh.normals) {
            prop_assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits));
        }
        for (a, b) in decoded.mesh.velocities.iter().zip(&frame.mesh.velocities) {
            prop_assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits));
        }
        for (a, b) in decoded.whitewater.iter().zip(&frame.whitewater) {
            prop_assert!(same_whitewater(a, b));
        }

        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("frame.bfluid");
        let written = write_bfluid_file(&path, &frame).expect("file write");
        prop_assert_eq!(written, bytes.len());
        let from_disk = read_bfluid_file(&path).expect("file read");
        prop_assert_eq!(from_disk.frame, frame.frame);
        prop_assert_eq!(from_disk.mesh.indices, frame.mesh.indices);
        prop_assert_eq!(from_disk.whitewater.len(), frame.whitewater.len());

        // One structurally hostile mutation must always be rejected cleanly.
        let hostile = case.mutated(&bytes);
        let rejected = read_bfluid_bytes(&hostile);
        prop_assert!(
            matches!(rejected, Err(FluidError::InvalidGeometry(_))),
            "hostile mutation {:?} was not rejected: {rejected:?}",
            case.mutation
        );

        // Arbitrary bytes either fail cleanly or are a canonical frame that re-encodes
        // to exactly the same buffer; they may never panic or lose information.
        if let Ok(junk_frame) = read_bfluid_bytes(&case.junk) {
            let reencoded = write_bfluid_bytes(&junk_frame).expect("decoded junk must re-encode");
            prop_assert_eq!(reencoded, case.junk);
        }
    })
    .property_id("P-FLUID-GPU-4")
    .title(".bfluid frames round-trip losslessly and hostile buffers are rejected")
    .seed(0xBAF1_00D4)
    .check();
}

// ---------------------------------------------------------------------------
// P-FLUID-GPU-5: OpenVDB binary invariants
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum VdbFault {
    None,
    ZeroResolution,
    BrickOutsideGrid,
    ZeroVoxelSize,
    WrongBrickPayload,
}

fn vdb_fault() -> Gen<VdbFault> {
    r#gen::frequency([
        (5, r#gen::constant(VdbFault::None)),
        (1, r#gen::constant(VdbFault::ZeroResolution)),
        (1, r#gen::constant(VdbFault::BrickOutsideGrid)),
        (1, r#gen::constant(VdbFault::ZeroVoxelSize)),
        (1, r#gen::constant(VdbFault::WrongBrickPayload)),
    ])
}

#[derive(Clone, Copy, Debug)]
struct VdbCase {
    frame: u32,
    resolution: u32,
    domain_min: [f32; 3],
    brick_count: usize,
    seed: u64,
    include_velocity: bool,
    fault: VdbFault,
}

fn vdb_case() -> Gen<VdbCase> {
    r#gen::tuple((
        r#gen::tuple((
            r#gen::u32_range(0..=100_000),
            r#gen::usize_range(0..=3),
            f32_in(-4.0..=4.0),
            f32_in(-4.0..=4.0),
            f32_in(-4.0..=4.0),
            r#gen::usize_range(0..=8),
            r#gen::u64_range(0..=u64::MAX),
            r#gen::bool(),
        )),
        vdb_fault(),
    ))
    .map(
        |((frame, res_index, x, y, z, brick_count, seed, include_velocity), fault)| VdbCase {
            frame,
            resolution: [8u32, 16, 24, 32][res_index],
            domain_min: [x, y, z],
            brick_count,
            seed,
            include_velocity,
            fault,
        },
    )
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn brick_coords(case: &VdbCase) -> Vec<[u32; 3]> {
    let dims = [
        case.resolution.div_ceil(8),
        case.resolution.div_ceil(8),
        case.resolution.div_ceil(8),
    ];
    let mut all = Vec::new();
    for z in 0..dims[2] {
        for y in 0..dims[1] {
            for x in 0..dims[0] {
                all.push([x, y, z]);
            }
        }
    }
    let mut state = case.seed;
    for index in (1..all.len()).rev() {
        let swap = (splitmix(&mut state) % (index as u64 + 1)) as usize;
        all.swap(index, swap);
    }
    all.truncate(case.brick_count.min(all.len()));
    all
}

fn vdb_brick(case: &VdbCase, coord: [u32; 3]) -> GasBrickData {
    let mut state =
        case.seed ^ (u64::from(coord[0]) << 40) ^ (u64::from(coord[1]) << 20) ^ u64::from(coord[2]);
    let mut brick = GasBrickData::new(coord, 300.0);
    for voxel in 0..brick.density.len() {
        let draw = splitmix(&mut state);
        let selector = (draw >> 56) as u8;
        brick.density[voxel] = if selector.is_multiple_of(23) {
            f32::NAN
        } else {
            ((draw >> 8) % 1000) as f32 / 1000.0
        };
        brick.temperature[voxel] = if selector.is_multiple_of(29) {
            f32::INFINITY
        } else {
            300.0 + ((draw >> 12) % 2200) as f32
        };
        brick.flame[voxel] = if selector.is_multiple_of(31) {
            f32::NEG_INFINITY
        } else {
            ((draw >> 16) % 400) as f32 / 100.0
        };
        brick.velocity[voxel] = [
            ((draw >> 20) % 200) as f32 * 0.01 - 1.0,
            ((draw >> 24) % 200) as f32 * 0.01 - 1.0,
            ((draw >> 28) % 200) as f32 * 0.01 - 1.0,
        ];
    }
    brick
}

fn vdb_frame(case: &VdbCase) -> GasVolumeFrame {
    let coords = brick_coords(case);
    let bricks: Vec<GasBrickData> = coords.iter().map(|c| vdb_brick(case, *c)).collect();
    let voxel_size = 1.0 / case.resolution as f32;
    let total_density = bricks
        .iter()
        .flat_map(|brick| brick.density.iter())
        .filter(|value| value.is_finite())
        .map(|value| f64::from(*value))
        .sum::<f64>()
        * f64::from(voxel_size).powi(3);
    let max_temp_k = bricks
        .iter()
        .flat_map(|brick| brick.temperature.iter())
        .filter(|value| value.is_finite())
        .copied()
        .fold(0.0f32, f32::max);
    GasVolumeFrame {
        frame: case.frame,
        resolution: [case.resolution; 3],
        domain_min: case.domain_min,
        voxel_size,
        active_bricks: bricks,
        total_density,
        max_temp_k,
        step_ms: 0.25,
    }
}

fn sanitized_brick(brick: &GasBrickData) -> GasBrickData {
    let clean = |value: f32| if value.is_finite() { value } else { 0.0 };
    GasBrickData {
        brick_coord: brick.brick_coord,
        density: brick.density.iter().copied().map(clean).collect(),
        temperature: brick.temperature.iter().copied().map(clean).collect(),
        flame: brick.flame.iter().copied().map(clean).collect(),
        velocity: brick
            .velocity
            .iter()
            .map(|velocity| [clean(velocity[0]), clean(velocity[1]), clean(velocity[2])])
            .collect(),
    }
}

fn without_uuid(bytes: &[u8]) -> Vec<u8> {
    let mut copy = bytes.to_vec();
    copy[VDB_UUID_START..VDB_UUID_START + VDB_UUID_LEN].fill(0);
    copy
}

#[tear_pbt::test]
fn p_fluid_vdb_binary_invariants() {
    property(vdb_case(), |cx, case| {
        cx.collect(&format!("{:?}", case.fault));
        let mut frame = vdb_frame(&case);
        match case.fault {
            VdbFault::None => {}
            VdbFault::ZeroResolution => frame.resolution[0] = 0,
            VdbFault::BrickOutsideGrid => {
                let dims = [
                    frame.resolution[0].div_ceil(8),
                    frame.resolution[1].div_ceil(8),
                    frame.resolution[2].div_ceil(8),
                ];
                let outside = [dims[0], 0, 0];
                if let Some(existing) = frame.active_bricks.first_mut() {
                    existing.brick_coord = outside;
                } else {
                    frame.active_bricks.push(GasBrickData::new(outside, 300.0));
                }
            }
            VdbFault::ZeroVoxelSize => frame.voxel_size = 0.0,
            VdbFault::WrongBrickPayload => {
                if let Some(brick) = frame.active_bricks.first_mut() {
                    brick.density.truncate(511);
                } else {
                    frame.voxel_size = f32::NAN;
                }
            }
        }

        if matches!(case.fault, VdbFault::None) {
            let bytes = write_vdb_bytes(&frame, case.include_velocity)
                .expect("valid sparse frame must serialise");
            prop_assert!(bytes.len() > 64);
            prop_assert_eq!(
                &bytes[..8],
                &[0x20, 0x42, 0x44, 0x56, 0x00, 0x00, 0x00, 0x00]
            );
            prop_assert_eq!(
                u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
                VDB_VERSION
            );
            let again =
                write_vdb_bytes(&frame, case.include_velocity).expect("deterministic write");
            prop_assert!(bytes == again, "OpenVDB output must be deterministic");

            // NaN/Inf samples are written exactly like inactive zeros: the file is
            // byte-identical outside the content-UUID field.
            let cleaned = GasVolumeFrame {
                frame: frame.frame,
                resolution: frame.resolution,
                domain_min: frame.domain_min,
                voxel_size: frame.voxel_size,
                active_bricks: frame.active_bricks.iter().map(sanitized_brick).collect(),
                total_density: frame.total_density,
                max_temp_k: frame.max_temp_k,
                step_ms: frame.step_ms,
            };
            let sanitized = write_vdb_bytes(&cleaned, case.include_velocity)
                .expect("sanitized frame must serialise");
            prop_assert!(
                without_uuid(&bytes) == without_uuid(&sanitized),
                "non-finite voxels were not sanitized to the background value"
            );
        } else {
            let rejected = write_vdb_bytes(&frame, case.include_velocity);
            prop_assert!(
                matches!(
                    rejected,
                    Err(FluidError::InvalidConfig(_)) | Err(FluidError::InvalidState(_))
                ),
                "malformed VDB frame {:?} was not rejected: {rejected:?}",
                case.fault
            );
        }
    })
    .property_id("P-FLUID-GPU-5")
    .title("OpenVDB 224 output is deterministic and sanitizes non-finite voxels")
    .seed(0xBAF1_00D5)
    .check();
}

// ---------------------------------------------------------------------------
// P-FLUID-GPU-6: shrunk real-GPU physics invariants
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct GpuCase {
    resolution: u32,
    frames: u32,
}

fn gpu_case() -> Gen<GpuCase> {
    r#gen::tuple((r#gen::u32_range(0..=1), r#gen::u32_range(4..=7))).map(|(res, frames)| GpuCase {
        resolution: [16u32, 24][res as usize],
        frames,
    })
}

struct GpuRun {
    particles: Vec<GpuParticle>,
    particle_counts: Vec<u32>,
    stuck_peak: u32,
    triangle_count: usize,
}

fn run_gpu_scene(
    domain: &DomainConfig,
    emitters: &[LiquidEmitter],
    colliders: &[Collider],
    frames: u32,
) -> Result<GpuRun, String> {
    let mut session = FluidSession::new();
    session
        .init_domain(domain.clone())
        .map_err(|e| e.to_string())?;
    for emitter in emitters {
        session
            .add_emitter(emitter.clone())
            .map_err(|e| e.to_string())?;
    }
    for collider in colliders {
        session
            .add_obstacle(collider.clone())
            .map_err(|e| e.to_string())?;
    }
    let mut particle_counts = Vec::new();
    let mut stuck_peak = 0u32;
    for index in 0..frames {
        let telemetry = session.step_frame().map_err(|e| e.to_string())?;
        if telemetry.frame != index + 1 {
            return Err(format!(
                "frame {} was reported for step {}",
                telemetry.frame, index
            ));
        }
        if !telemetry.time_s.is_finite() || telemetry.time_s < 0.0 {
            return Err(format!(
                "non-finite time {} at frame {}",
                telemetry.time_s, index
            ));
        }
        let liquid = telemetry
            .liquid
            .ok_or_else(|| format!("frame {index} has no liquid telemetry"))?;
        if !liquid.max_speed.is_finite() || !liquid.step_ms.is_finite() {
            return Err(format!("non-finite liquid telemetry at frame {index}"));
        }
        if liquid.particle_count > domain.liquid.max_particles {
            return Err(format!(
                "particle count {} exceeds {}",
                liquid.particle_count, domain.liquid.max_particles
            ));
        }
        stuck_peak = stuck_peak.max(liquid.stuck_particles);
        particle_counts.push(liquid.particle_count);
    }
    let particles = session.read_particles().map_err(|e| e.to_string())?;
    let mesh = session.extract_mesh().map_err(|e| e.to_string())?;
    Ok(GpuRun {
        particles,
        particle_counts,
        stuck_peak,
        triangle_count: mesh.triangle_count(),
    })
}

#[tear_pbt::test]
fn p_fluid_gpu_physics_invariants() {
    if !gpu_available() {
        eprintln!("[P-FLUID-GPU-6] no wgpu adapter; skipping the real-GPU property");
        return;
    }
    let mut executed = 0usize;
    let pending = AtomicUsize::new(0);
    property(gpu_case(), |cx, case| {
        // Both arms of the probe: the sticky wall and an otherwise identical
        // non-adhesive baseline. Comparing against the baseline keeps the adhesion
        // oracle falsifiable instead of tautological.
        let (mut domain, emitters, colliders) = vertical_wall_adhesion_probe(true);
        let (mut slip_domain, slip_emitters, slip_colliders) =
            vertical_wall_adhesion_probe(false);
        for probe in [&mut domain, &mut slip_domain] {
            probe.resolution = [case.resolution; 3];
            probe.liquid.max_particles = 12_000;
            probe.liquid.pressure_iters = 10;
            probe.liquid.viscosity_iters = 3;
            probe.meshing.max_vertices = 200_000;
            probe.meshing.max_triangles = 200_000;
            prop_assert!(probe.validate().is_ok(), "GPU config must validate");
        }
        cx.collect(&format!("res{}", case.resolution));
        executed += 1;

        let first = run_gpu_scene(&domain, &emitters, &colliders, case.frames)
            .expect("GPU liquid run must succeed");
        let second = run_gpu_scene(&domain, &emitters, &colliders, case.frames)
            .expect("GPU liquid replay must succeed");
        let slip = run_gpu_scene(&slip_domain, &slip_emitters, &slip_colliders, case.frames)
            .expect("non-adhesive baseline run must succeed");

        prop_assert!(!first.particles.is_empty(), "the burst must seed particles");
        prop_assert_eq!(first.particle_counts.len(), case.frames as usize);
        let settled = first.particle_counts[0];
        prop_assert!(settled > 0);
        for count in &first.particle_counts {
            prop_assert!(
                *count == settled,
                "closed-domain particle conservation: {count} != {settled}"
            );
        }

        let wall = colliders.first().expect("wall collider");
        let dx = domain.voxel_size();
        let mut clinging = 0usize;
        for particle in &first.particles {
            let position = [
                particle.pos_mass[0],
                particle.pos_mass[1],
                particle.pos_mass[2],
            ];
            let velocity = [
                particle.vel_vol[0],
                particle.vel_vol[1],
                particle.vel_vol[2],
            ];
            prop_assert!(
                position.iter().all(|lane| lane.is_finite()),
                "non-finite position {position:?}"
            );
            prop_assert!(
                velocity.iter().all(|lane| lane.is_finite()),
                "non-finite velocity {velocity:?}"
            );
            for axis in 0..3 {
                prop_assert!(
                    position[axis] >= domain.domain_min[axis] - dx
                        && position[axis] <= domain.domain_max[axis] + dx,
                    "particle escaped axis {axis}: {position:?}"
                );
            }
            let (normal, distance) = wall.evaluate_sdf(position);
            prop_assert!(
                normal.iter().all(|lane| lane.is_finite()),
                "non-finite wall normal {normal:?}"
            );
            prop_assert!(
                distance >= -2.5 * dx,
                "particle penetrated the wall by {} m at {position:?}",
                -distance
            );
            if position[0] >= 0.10 && position[2] >= 0.35 {
                clinging += 1;
            }
        }
        prop_assert!(
            first.stuck_peak > 0 || clinging > 0,
            "sticky vertical wall retained no fluid (stuck={}, clinging={clinging})",
            first.stuck_peak
        );
        prop_assert!(
            first.triangle_count > 0,
            "Marching Cubes must extract the clinging surface"
        );

        // Same-device replay must be bit-identical, not merely close.
        prop_assert_eq!(second.particles.len(), first.particles.len());
        for (index, (a, b)) in first.particles.iter().zip(&second.particles).enumerate() {
            prop_assert!(
                particle_bits(a) == particle_bits(b),
                "GPU replay diverged at particle {index}"
            );
        }
        prop_assert_eq!(second.particle_counts, first.particle_counts);

        // Adhesion must change the outcome: the closed domain conserves the same
        // active particles in both arms, so the sticky wall has to retain more of
        // them (telemetry stuck peak) and hold the centre of mass higher (mean Z).
        prop_assert_eq!(slip.particle_counts.len(), case.frames as usize);
        prop_assert!(!slip.particles.is_empty(), "the baseline must seed particles");
        let (sticky_active, sticky_mean_z) = active_mean_z(&first.particles);
        let (slip_active, slip_mean_z) = active_mean_z(&slip.particles);
        prop_assert_eq!(sticky_active, slip_active);
        prop_assert!(sticky_active > 0, "no active particles in the sticky run");
        prop_assert!(
            first.stuck_peak > slip.stuck_peak,
            "adhesion oracle is vacuous: sticky stuck_peak={} must exceed non-sticky {}",
            first.stuck_peak,
            slip.stuck_peak
        );
        prop_assert!(
            sticky_mean_z > slip_mean_z,
            "sticky wall must retain fluid higher: mean_z sticky={sticky_mean_z:.4}m vs non-sticky {slip_mean_z:.4}m"
        );

        pending.fetch_add(1, Ordering::Relaxed);
    })
    .property_id("P-FLUID-GPU-6")
    .title("Shrunk real-GPU liquid scene keeps physics invariants and replays exactly")
    .seed(0xBAF1_00D6)
    .runs(5)
    .suppress_health_check(HealthCheck::TooSlow)
    .check();
    assert!(executed > 0, "the GPU property ran no cases");
    assert_eq!(
        pending.load(Ordering::Relaxed),
        executed,
        "every GPU case must have completed"
    );
}
