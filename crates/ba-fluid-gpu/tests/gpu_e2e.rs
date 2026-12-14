//! End-to-end GPU verification tests for `ba-fluid-gpu`.
//!
//! Runs on any real `wgpu` backend (Linux Vulkan RTX 5090, macOS Metal M4/M5, Windows DX12/Vulkan).

use ba_fluid_gpu::bench_scene::{fireball_explosion_smoke, vertical_wall_adhesion_probe};
use ba_fluid_gpu::export::{
    BfluidFrame, read_bfluid_bytes, to_blender_mesh_payload, write_bfluid_bytes, write_obj_file,
    write_ply_file,
};
use ba_fluid_gpu::gpu_context::{GpuContext, is_gpu_initialized};
use ba_fluid_gpu::session::FluidSession;
use ba_fluid_gpu::shaders;
use ba_fluid_gpu::vdb_writer::write_vdb_bytes;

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
