//! End-to-end, GPU-free Linux containment check for the installed daemon.
#![cfg(all(feature = "farm", feature = "script", target_os = "linux"))]

use ba_commands::{
    HandlerRegistry, SessionState, handlers::render::render_farm_unit, render_export,
};
use ba_farm::{Device, Product, Recipe, Unit, sandbox};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Stdio};

#[test]
fn exact_cpu_child_matches_the_home_lane_and_refuses_external_inputs() {
    assert!(
        sandbox::available(Device::Cpu),
        "no verified bubblewrap sandbox"
    );
    let root = tempfile::tempdir().unwrap();
    let engine = BlenderEngine::init_default(false).unwrap();
    let commands = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("farm-child");
    let mut config = BaConfig::default();
    let mut edit = |cmd: &str, params: Value| {
        commands
            .dispatch(cmd, &params, &engine, &mut state, &mut config, &specs)
            .unwrap()
    };
    edit("session.reset", json!({"width":256,"height":144}));
    edit(
        "script.run",
        json!({"code":r#"
        const sc=C.scene;
        sc.render.engine='CYCLES';
        sc.cycles.device='CPU';
        sc.cycles.use_denoising=false;
        sc.render.dither_intensity=0;
        const cam=D.objects.new('Cam', D.cameras.new('Cam'));
        sc.collection.objects.link(cam);
        cam.location=[4,-4,3];
        cam.rotation_euler=Vector([0,0,0]).sub(cam.location).to_track_quat('-Z','Y').to_euler();
        sc.camera=cam;
        await bpy.ops.mesh.primitive_cube_add({size:1.4});
        const light=D.objects.new('Key',D.lights.new('Key','POINT'));
        sc.collection.objects.link(light);
        light.data.energy=800;
        light.location=[3,-2,4];
        return true;"#}),
    );
    let before = edit("session.info", json!({"digest":true}));
    let scene = render_export::seal(&engine, root.path()).expect("valid self-contained export");
    let after = edit("session.info", json!({"digest":true}));
    for key in ["digest", "dirty", "filepath", "snapshots_count"] {
        assert_eq!(before[key], after[key], "{key}");
    }
    let input = root.path().join("scene.blend");
    fs::write(&input, scene).unwrap();
    let library = blender_sys::loaded_lib_path();
    let daemon = Path::new(env!("CARGO_BIN_EXE_ba-daemon"));
    for product in [Product::Sequence, Product::Tile] {
        let recipe = Recipe {
            product,
            device: Device::Cpu,
            width: 256,
            height: 144,
            percentage: 100,
            samples: 4,
        };
        let unit = Unit {
            ordinal: 1,
            frame: 3,
            recipe_index: 0,
        };
        let output = root.path().join(format!("{product:?}"));
        let mut child = sandbox::command(
            daemon,
            library.parent().unwrap(),
            &input,
            &output,
            Device::Cpu,
        )
        .unwrap()
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
        ba_protocol::write_frame(
            &mut child.stdin.take().unwrap(),
            &json!({"recipe":recipe,"unit":unit}),
        )
        .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(
            result.status.success(),
            "{product:?} {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        );
        let remote = sandbox::read_output(&output).unwrap();
        let checked = ba_farm::png::canonical(&remote, [256, 144]).unwrap();
        let home = render_farm_unit(
            &engine,
            recipe,
            unit,
            &root.path().join(format!("home-{product:?}")),
        )
        .unwrap();
        assert!(
            ba_farm::png::canonical(&home, [256, 144]).unwrap() == checked,
            "child pixels changed"
        );
        fs::write(root.path().join("outside.png"), checked).unwrap();
    }
    edit(
        "script.run",
        json!({"code":"D.images.load(params.path); return true;","params":{"path":root.path().join("outside.png")}}),
    );
    let error = render_export::seal(&engine, root.path()).unwrap_err();
    assert_eq!(error, render_export::ASSET_OUTSIDE_ROOT);
}
