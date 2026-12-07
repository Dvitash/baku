//! Viewport-hidden objects (hide_viewport) are skipped by the viewport depsgraph, so their
//! evaluated transform went stale. scene.object_inspect (world_matrix, world_bbox), scene.inspect
//! include_bounds, geonodes.inspect evaluated bounds and object_inspect rows (objects/frames) report the current state
//! of hidden objects, of children of hidden parents and of objects constrained to hidden
//! targets, and the hidden objects stay hidden. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

fn close(a: &Value, b: f64, what: &str) {
    let v = a
        .as_f64()
        .unwrap_or_else(|| panic!("{what}: not a number: {a}"));
    assert!((v - b).abs() < 1e-4, "{what}: {v} != {b}");
}

#[test]
fn hidden_objects_report_current_world_state() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-shim-linked-hidden");
    let mut cfg = BaConfig::default();
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    ok("session.reset", json!({}));

    // H: a hidden cube moved after hiding. P: hidden parent of a visible child K.
    // T: hidden target of K2's COPY_LOCATION.
    ok("object.create", json!({"type": "cube", "name": "H"}));
    ok("object.create", json!({"type": "empty", "name": "P"}));
    ok(
        "object.create",
        json!({"type": "cube", "name": "K", "parent": "P", "location": [0.0, 2.0, 0.0]}),
    );
    ok("object.create", json!({"type": "empty", "name": "T"}));
    ok("object.create", json!({"type": "cube", "name": "K2"}));
    ok(
        "constraint.add",
        json!({"object": "K2", "type": "COPY_LOCATION", "target": "T"}),
    );
    // A pass-through Geometry Nodes modifier on H for geonodes.inspect's evaluated bounds.
    ok(
        "modifier.add",
        json!({"object": "H", "type": "NODES", "name": "GN"}),
    );
    ok(
        "python.exec",
        json!({"code": "import bpy\nnt = bpy.data.node_groups.new('Pass', 'GeometryNodeTree')\nnt.interface.new_socket('Geometry', in_out='INPUT', socket_type='NodeSocketGeometry')\nnt.interface.new_socket('Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')\nnt.links.new(nt.nodes.new('NodeGroupInput').outputs[0], nt.nodes.new('NodeGroupOutput').inputs[0])\nbpy.data.objects['H'].modifiers['GN'].node_group = nt\nresult = 1"}),
    );
    for name in ["H", "P", "T"] {
        ok("object.set", json!({"name": name, "hide_viewport": true}));
    }
    // Inspect once while hidden so the evaluated copies exist, then move the hidden objects.
    ok("scene.inspect", json!({"include_bounds": true}));
    ok(
        "object.transform",
        json!({"name": "H", "location": [3.0, 0.0, 0.0]}),
    );
    ok(
        "object.transform",
        json!({"name": "P", "location": [0.0, 0.0, 5.0]}),
    );
    ok(
        "object.transform",
        json!({"name": "T", "location": [-4.0, 1.0, 0.0]}),
    );

    // scene.object_inspect: world matrix and bounds.
    let h = ok("scene.object_inspect", json!({"name": "H"}));
    close(&h["world_matrix"][0][3], 3.0, "H world x");
    close(&h["world_bbox"]["min"][0], 2.0, "H bbox min x");
    close(&h["world_bbox"]["max"][0], 4.0, "H bbox max x");
    let k = ok("scene.object_inspect", json!({"name": "K"}));
    close(
        &k["world_matrix"][2][3],
        5.0,
        "K (child of hidden P) world z",
    );
    close(&k["world_matrix"][1][3], 2.0, "K world y");
    let k2 = ok("scene.object_inspect", json!({"name": "K2"}));
    close(
        &k2["world_matrix"][0][3],
        -4.0,
        "K2 (copies hidden T) world x",
    );

    // scene.inspect include_bounds.
    let inspect = ok("scene.inspect", json!({"include_bounds": true}));
    let row = |n: &str| {
        inspect["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["name"] == n)
            .unwrap_or_else(|| panic!("{n} missing from scene.inspect"))
            .clone()
    };
    close(
        &row("H")["world_bbox"]["center"][0],
        3.0,
        "inspect H bbox center x",
    );
    close(
        &row("K")["world_bbox"]["center"][2],
        5.0,
        "inspect K bbox center z",
    );
    close(
        &row("K2")["world_bbox"]["center"][0],
        -4.0,
        "inspect K2 bbox center x",
    );

    // geonodes.inspect evaluated bounds of the hidden object.
    let gn = ok("geonodes.inspect", json!({"object": "H", "modifier": "GN"}));
    close(
        &gn["evaluated"]["world_bbox"]["center"][0],
        3.0,
        "geonodes H bbox center x",
    );

    // scene.object_inspect evaluated rows.
    let pose = ok(
        "scene.object_inspect",
        json!({"frames": [1], "objects": ["H", "K", "K2"]}),
    );
    let row = |name: &str| {
        pose["frames"][0]["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("{name} not evaluated: {pose}"))
            .clone()
    };
    close(&row("H")["location"][0], 3.0, "pose H x");
    close(&row("K")["location"][2], 5.0, "pose K z");
    close(&row("K2")["location"][0], -4.0, "pose K2 x");

    // Inspecting hidden objects leaves warm renders correct: render, inspect, render again.
    ok(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 2, "width": 32, "height": 18}),
    );
    ok(
        "rna.set",
        json!({"path": "scene.cycles.use_denoising", "value": false}),
    );
    ok(
        "camera.configure",
        json!({"name": "Cam", "location": [6.0, -8.0, 6.0], "look_at": [0.0, 0.0, 1.0], "set_active": true}),
    );
    let dir = std::env::temp_dir().join(format!("ba_hidden_eval_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let png = |n: &str| dir.join(format!("{n}.png")).to_string_lossy().into_owned();
    ok(
        "render.frame",
        json!({"engine": "CYCLES", "frame": 1, "path": png("a")}),
    );
    ok("scene.object_inspect", json!({"name": "K"}));
    ok("scene.inspect", json!({"include_bounds": true}));
    ok(
        "render.frame",
        json!({"engine": "CYCLES", "frame": 1, "path": png("b")}),
    );
    let blend = dir.join("hidden.blend");
    ok(
        "session.save",
        json!({"path": blend.to_string_lossy(), "copy": true}),
    );
    ok("session.open", json!({"path": blend.to_string_lossy()}));
    ok(
        "render.frame",
        json!({"engine": "CYCLES", "frame": 1, "path": png("cold")}),
    );
    let img = |n: &str| image::open(png(n)).unwrap().to_rgba8().into_raw();
    assert_eq!(
        img("a"),
        img("b"),
        "inspecting hidden objects changed the warm render"
    );
    assert_eq!(
        img("b"),
        img("cold"),
        "warm render after inspect differs from cold"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // The hidden objects stay hidden.
    for name in ["H", "P", "T"] {
        let v = ok(
            "rna.get",
            json!({"path": format!("objects[\"{name}\"].hide_viewport")}),
        );
        assert_eq!(v["value"], json!(true), "{name} no longer hidden: {v}");
    }
}
