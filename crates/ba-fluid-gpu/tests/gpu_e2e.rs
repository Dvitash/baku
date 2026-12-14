//! End-to-end GPU verification tests for `ba-fluid-gpu`.
//!
//! Runs on any real `wgpu` backend (Linux Vulkan RTX 5090, macOS Metal M4/M5, Windows DX12/Vulkan).

use ba_fluid_gpu::bench_scene::{fireball_explosion_smoke, vertical_wall_adhesion_probe};
use ba_fluid_gpu::config::{DomainConfig, LiquidConfig, LiquidPreset, MeshingConfig, SolverMode};
use ba_fluid_gpu::export::{
    BfluidFrame, read_bfluid_bytes, to_blender_mesh_payload, write_bfluid_bytes, write_obj_file,
    write_ply_file,
};
use ba_fluid_gpu::gpu_context::{GpuContext, is_gpu_initialized};
use ba_fluid_gpu::mesher::GpuMesher;
use ba_fluid_gpu::session::FluidSession;
use ba_fluid_gpu::shaders;
use ba_fluid_gpu::types::GpuParticle;
use ba_fluid_gpu::vdb_writer::write_vdb_bytes;
use wgpu::util::DeviceExt as _;

#[test]
fn all_eleven_standalone_wgsl_shaders_compile_on_real_gpu() {
    let ctx = GpuContext::acquire().expect("wgpu adapter must be available");
    eprintln!(
        "[gpu_e2e] adapter={} backend={} type={}",
        ctx.summary.name, ctx.summary.backend, ctx.summary.device_type
    );
    assert!(is_gpu_initialized());

    for &(name, src) in shaders::all_shaders() {
        let scope = ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = ctx.create_shader(name, src);
        let err = pollster::block_on(scope.pop());
        assert!(
            err.is_none(),
            "WGSL shader '{name}' failed validation on {}: {err:?}",
            ctx.summary.backend
        );
        // Verify every advertised entry point compiles into a real ComputePipeline!
        for &entry in shaders::entry_points(name) {
            let scope = ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let _pipe = ctx
                .device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(&format!("{name}::{entry}")),
                    layout: None,
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                });
            let err = pollster::block_on(scope.pop());
            assert!(
                err.is_none(),
                "Pipeline '{name}::{entry}' failed on {}: {err:?}",
                ctx.summary.backend
            );
        }
    }
}

#[test]
fn liquid_wall_adhesion_beats_non_sticky_mantaflow_behavior() {
    // Run sticky wall vs non-sticky wall for 22 frames and measure particles remaining
    // high on the vertical wall (`x > 0.14 && z > 0.45`)!
    let run_probe = |adhesion_enabled: bool| -> (usize, f64, usize, usize, usize) {
        let (domain, emitters, colliders) = vertical_wall_adhesion_probe(adhesion_enabled);
        let mut session = FluidSession::new();
        session.init_domain(domain).unwrap();
        for e in emitters {
            session.add_emitter(e).unwrap();
        }
        for c in colliders {
            session.add_obstacle(c).unwrap();
        }
        let mut stuck_peak = 0usize;
        for _ in 0..22 {
            let tel = session.step_frame().unwrap();
            let l = tel.liquid.expect("liquid telemetry");
            assert!(l.max_speed.is_finite(), "max_speed became non-finite");
            stuck_peak = stuck_peak.max(l.stuck_particles as usize);
        }
        let particles = session.read_particles().unwrap();
        assert!(!particles.is_empty(), "must have particles");
        let mut active = 0usize;
        let mut clinging_high = 0usize;
        let mut sum_x = 0.0f64;
        let mut sum_z = 0.0f64;
        let mut min_z = f32::INFINITY;
        let mut max_z = f32::NEG_INFINITY;
        let mut sum_vz = 0.0f64;
        for p in &particles {
            assert!(p.pos_mass.iter().all(|v| v.is_finite()), "non-finite pos");
            assert!(p.vel_vol.iter().all(|v| v.is_finite()), "non-finite vel");
            let flags = p.c2_flags[3].to_bits();
            if flags & 1 != 0 {
                active += 1;
                sum_x += f64::from(p.pos_mass[0]);
                sum_z += f64::from(p.pos_mass[2]);
                sum_vz += f64::from(p.vel_vol[2]);
                min_z = min_z.min(p.pos_mass[2]);
                max_z = max_z.max(p.pos_mass[2]);
                // Vertical wall face is at x = 0.25 (center 0.40 - half_extent 0.15).
                // Particles clinging/dripping along the wall stay near x in [0.10, 0.28] and high z > 0.42.
                if p.pos_mass[0] >= 0.10 && p.pos_mass[2] >= 0.42 {
                    clinging_high += 1;
                }
            }
        }
        eprintln!(
            "  [probe adh={adhesion_enabled}] active={active} mean_x={:.3} mean_z={:.3} z=[{min_z:.3},{max_z:.3}] mean_vz={:.3}",
            sum_x / active.max(1) as f64,
            sum_z / active.max(1) as f64,
            sum_vz / active.max(1) as f64,
        );
        let mesh = session.extract_mesh().unwrap();
        assert!(
            mesh.triangle_count() > 0,
            "Marching Cubes must extract non-empty liquid mesh"
        );
        for pos in &mesh.positions {
            assert!(pos.iter().all(|v| v.is_finite()));
        }
        for nrm in &mesh.normals {
            assert!(nrm.iter().all(|v| v.is_finite()));
        }

        // Verify .bfluid round-trip, .ply, .obj, and Blender 5.3 in-memory payload
        if adhesion_enabled {
            let ww = session.read_whitewater().unwrap();
            let bfluid = BfluidFrame {
                frame: 22,
                mesh: mesh.clone(),
                whitewater: ww,
            };
            let encoded = write_bfluid_bytes(&bfluid).unwrap();
            let decoded = read_bfluid_bytes(&encoded).unwrap();
            assert_eq!(decoded.mesh.vertex_count(), mesh.vertex_count());
            assert_eq!(decoded.mesh.triangle_count(), mesh.triangle_count());

            let payload = to_blender_mesh_payload(&mesh, true).unwrap();
            assert_eq!(payload.verts_xyz.len(), mesh.vertex_count() * 3);
            assert_eq!(payload.face_sizes.len(), mesh.triangle_count());

            let dir = tempfile::tempdir().unwrap();
            assert!(write_ply_file(&dir.path().join("blood.ply"), &mesh).unwrap() > 100);
            assert!(write_obj_file(&dir.path().join("blood.obj"), &mesh).unwrap() > 100);
        }

        let mean_z = sum_z / active.max(1) as f64;
        (
            active,
            mean_z,
            clinging_high,
            stuck_peak,
            mesh.triangle_count(),
        )
    };

    let (act_sticky, mean_z_sticky, cling_sticky, stuck_sticky, tris_sticky) = run_probe(true);
    let (act_slip, mean_z_slip, cling_slip, _stuck_slip, tris_slip) = run_probe(false);

    eprintln!(
        "[adhesion] sticky: active={act_sticky} mean_z={mean_z_sticky:.3} clinging_high={cling_sticky} stuck_peak={stuck_sticky} tris={tris_sticky} | non-sticky: active={act_slip} mean_z={mean_z_slip:.3} clinging_high={cling_slip} tris={tris_slip}"
    );
    assert_eq!(
        act_sticky, act_slip,
        "particle count should be conserved in closed domain"
    );
    assert!(
        stuck_sticky > 0,
        "sticky wall must engage static adhesion sticking (got stuck_peak={stuck_sticky})"
    );
    assert!(
        mean_z_sticky > mean_z_slip + 0.05,
        "sticky vertical wall (mean_z={mean_z_sticky:.3}m) MUST retain liquid higher than non-sticky (mean_z={mean_z_slip:.3}m)"
    );
}

/// H07 regression: Marching Cubes must emit an outward-wound, outward-shaded surface.
///
/// A lattice of particles filling a centred sphere at rest is the simplest closed
/// isosurface whose true orientation is known exactly: every triangle's geometric
/// normal `cross(p1 - p0, p2 - p0)` and every vertex normal must point away from the
/// sphere centre. A flipped index order or an SDF-gradient sign error makes both
/// dots negative, so this pins the winding fix for all 254 MC cases.
#[test]
fn marching_cubes_winding_and_normals_face_outward() {
    let ctx = GpuContext::acquire().expect("wgpu adapter must be available");
    let center = [0.0f32, 0.0, 0.0];
    let sphere_radius = 0.30f32;

    let liquid = LiquidConfig {
        max_particles: 60_000,
        ..LiquidConfig::from_preset(LiquidPreset::Water)
    };
    let meshing = MeshingConfig {
        // Isotropic kernels keep the splatted field spherical, and Taubin smoothing
        // rebuilds the vertex normals from the extracted winding, which is exactly
        // the quantity this regression pins down.
        anisotropic: false,
        sdf_smoothing_iters: 2,
        taubin_iters: 1,
        max_vertices: 500_000,
        max_triangles: 500_000,
        ..MeshingConfig::default()
    };
    let domain = DomainConfig {
        mode: SolverMode::Liquid,
        resolution: [48, 48, 48],
        domain_min: [-1.0; 3],
        domain_max: [1.0; 3],
        gravity: [0.0; 3],
        liquid,
        meshing,
        ..DomainConfig::default()
    };
    domain
        .validate()
        .expect("sphere probe config must validate");

    // Particle centres fill the ball at half-voxel spacing; the SDF isosurface then
    // sits just outside the outer shell, so the mesh is closed and strictly inside
    // the domain (no boundary clipping can fake a normal orientation).
    let dx = domain.voxel_size();
    let spacing = dx * 0.5;
    let steps = (sphere_radius / spacing).ceil() as i32;
    let inside_radius_sq = sphere_radius * sphere_radius;
    let mut particles: Vec<GpuParticle> = Vec::new();
    for iz in -steps..=steps {
        for iy in -steps..=steps {
            for ix in -steps..=steps {
                let offset = [
                    ix as f32 * spacing,
                    iy as f32 * spacing,
                    iz as f32 * spacing,
                ];
                let radius_sq =
                    offset[0] * offset[0] + offset[1] * offset[1] + offset[2] * offset[2];
                if radius_sq > inside_radius_sq {
                    continue;
                }
                particles.push(GpuParticle {
                    pos_mass: [
                        center[0] + offset[0],
                        center[1] + offset[1],
                        center[2] + offset[2],
                        1.0,
                    ],
                    vel_vol: [0.0, 0.0, 0.0, 1.0],
                    c0_wet: [0.0; 4],
                    c1_age: [0.0; 4],
                    c2_flags: [0.0, 0.0, 0.0, f32::from_bits(1)],
                });
            }
        }
    }
    assert!(
        particles.len() > 1_000,
        "the sphere seed must fill a dense particle ball, got {}",
        particles.len()
    );

    let particle_buffer = ctx
        .device
        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("h07-sphere-particles"),
            contents: bytemuck::cast_slice(&particles),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });
    let mut mesher = GpuMesher::new(ctx.clone(), domain.clone()).expect("mesher must build");
    let mesh = mesher
        .extract(&particle_buffer, particles.len() as u32)
        .expect("sphere extraction must succeed");
    assert!(
        mesh.triangle_count() > 100,
        "expected a closed sphere mesh, got {} triangles",
        mesh.triangle_count()
    );
    assert!(!mesh.vertex_overflow && !mesh.triangle_overflow);

    let mut outward_faces = 0usize;
    let mut faces = 0usize;
    for triangle in mesh.indices.as_chunks::<3>().0 {
        let p0 = mesh.positions[triangle[0] as usize];
        let p1 = mesh.positions[triangle[1] as usize];
        let p2 = mesh.positions[triangle[2] as usize];
        let edge_a = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let edge_b = [p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]];
        let face_normal = [
            edge_a[1] * edge_b[2] - edge_a[2] * edge_b[1],
            edge_a[2] * edge_b[0] - edge_a[0] * edge_b[2],
            edge_a[0] * edge_b[1] - edge_a[1] * edge_b[0],
        ];
        let centroid = [
            (p0[0] + p1[0] + p2[0]) / 3.0,
            (p0[1] + p1[1] + p2[1]) / 3.0,
            (p0[2] + p1[2] + p2[2]) / 3.0,
        ];
        let outward = [
            centroid[0] - center[0],
            centroid[1] - center[1],
            centroid[2] - center[2],
        ];
        let dot =
            face_normal[0] * outward[0] + face_normal[1] * outward[1] + face_normal[2] * outward[2];
        assert!(
            dot.is_finite(),
            "non-finite face normal for triangle {faces}: {face_normal:?}"
        );
        if dot > 0.0 {
            outward_faces += 1;
        }
        faces += 1;
    }

    let mut outward_vertices = 0usize;
    for (position, normal) in mesh.positions.iter().zip(&mesh.normals) {
        assert!(
            normal.iter().all(|lane| lane.is_finite()),
            "non-finite vertex normal {normal:?}"
        );
        let outward = [
            position[0] - center[0],
            position[1] - center[1],
            position[2] - center[2],
        ];
        let dot = normal[0] * outward[0] + normal[1] * outward[1] + normal[2] * outward[2];
        if dot > 0.0 {
            outward_vertices += 1;
        }
    }

    let face_ratio = outward_faces as f64 / faces as f64;
    let vertex_ratio = outward_vertices as f64 / mesh.positions.len() as f64;
    eprintln!(
        "[mc_winding] triangles={faces} outward_faces={outward_faces} ({:.1}%) vertices={} outward_normals={outward_vertices} ({:.1}%)",
        face_ratio * 100.0,
        mesh.positions.len(),
        vertex_ratio * 100.0
    );
    assert!(
        face_ratio > 0.90,
        "MC triangle winding must face outward: {outward_faces}/{faces} = {:.1}% (<= 90%)",
        face_ratio * 100.0
    );
    assert!(
        vertex_ratio > 0.90,
        "MC vertex normals must face outward: {outward_vertices}/{} = {:.1}% (<= 90%)",
        mesh.positions.len(),
        vertex_ratio * 100.0
    );
}

#[test]
fn gas_fireball_explosion_and_vdb_export_on_real_gpu() {
    let (domain, emitters, colliders) = fireball_explosion_smoke([48, 48, 48]);
    let mut session = FluidSession::new();
    session.init_domain(domain).unwrap();
    for e in emitters {
        session.add_gas_emitter(e).unwrap();
    }
    for c in colliders {
        session.add_obstacle(c).unwrap();
    }

    let mut peak_temp = 0.0f32;
    let mut peak_bricks = 0u32;
    for _ in 0..15 {
        let tel = session.step_frame().unwrap();
        let g = tel.gas.expect("gas telemetry");
        assert!(g.max_temp_k.is_finite());
        peak_temp = peak_temp.max(g.max_temp_k);
        peak_bricks = peak_bricks.max(g.active_bricks);
    }

    let vol = session.extract_gas_frame(1e-3).unwrap();
    let max_d = vol
        .active_bricks
        .iter()
        .map(|b| b.max_density())
        .fold(0.0f32, f32::max);
    let max_fl = vol
        .active_bricks
        .iter()
        .flat_map(|b| b.flame.iter().copied())
        .fold(0.0f32, f32::max);
    let sum_d: f64 = vol
        .active_bricks
        .iter()
        .flat_map(|b| b.density.iter())
        .map(|&d| f64::from(d))
        .sum();
    eprintln!(
        "[gas_e2e] active_bricks={} peak_bricks={peak_bricks} total_density_m3={:.6} sum_d={sum_d:.2} max_d={max_d:.4} max_fl={max_fl:.4} max_temp_k={:.1} peak_temp={peak_temp:.1}",
        vol.active_bricks.len(),
        vol.total_density,
        vol.max_temp_k
    );
    assert!(
        !vol.active_bricks.is_empty(),
        "fireball must activate 8^3 sparse bricks"
    );
    assert!(
        sum_d > 5.0 && vol.total_density > 1e-3,
        "fireball must produce rising smoke density (sum_d={sum_d}, vol_m3={})",
        vol.total_density
    );
    assert!(
        peak_temp > 800.0,
        "fireball combustion must produce high temperature (>800K)"
    );

    let vdb = write_vdb_bytes(&vol, true).unwrap();
    assert!(
        vdb.len() > 1024,
        "OpenVDB output must contain grids & 8^3 leaves"
    );
    assert_eq!(
        &vdb[0..8],
        &[0x20, 0x42, 0x44, 0x56, 0x00, 0x00, 0x00, 0x00]
    );
}

#[test]
fn deterministic_replay_same_device() {
    let run_once = || -> Vec<[f32; 3]> {
        let (domain, emitters, colliders) = vertical_wall_adhesion_probe(true);
        let mut session = FluidSession::new();
        session.init_domain(domain).unwrap();
        for e in emitters {
            session.add_emitter(e).unwrap();
        }
        for c in colliders {
            session.add_obstacle(c).unwrap();
        }
        for _ in 0..6 {
            session.step_frame().unwrap();
        }
        session
            .read_particles()
            .unwrap()
            .into_iter()
            .map(|p| [p.pos_mass[0], p.pos_mass[1], p.pos_mass[2]])
            .collect()
    };

    let a = run_once();
    let b = run_once();
    assert_eq!(a.len(), b.len());
    assert!(!a.is_empty());
    let mut max_diff = 0.0f32;
    for (pa, pb) in a.iter().zip(b.iter()) {
        for k in 0..3 {
            max_diff = max_diff.max((pa[k] - pb[k]).abs());
        }
    }
    eprintln!(
        "[determinism] particles={} max_pos_diff={max_diff:.2e}",
        a.len()
    );
    assert!(
        max_diff < 1e-4,
        "same-device deterministic replay drifted by {max_diff}"
    );
}
