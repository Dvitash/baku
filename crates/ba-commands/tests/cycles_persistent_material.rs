//! A warm (persistent-data) Cycles render after a material / shading change equals a cold render
//! of the same saved state (the object is rotated, so whether Cycles applies its static transform
//! matters; a mesh that lost its SSS material used to stay "instanced" with persistent data): swapping the material in a slot (non-emissive to emissive and back,
//! SSS), a new material whose node tree nodegraph.apply builds after creation, nodegraph.apply
//! patches on an in-use material, material.assign with face_indices, world node edits and light
//! linking. Cycles CPU, so it runs without a GPU.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The command runner the cases take.
type OkFn<'a> = dyn FnMut(&str, Value) -> Value + 'a;

fn read_rgba(path: &Path) -> Vec<u8> {
    image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgba8()
        .into_raw()
}

fn emissive_graph(ok: &mut OkFn<'_>, mat: &str) {
    ok(
        "nodegraph.apply",
        json!({"target_type": "material", "target": mat, "mode": "replace",
        "nodes": [
            {"name": "TC", "type": "ShaderNodeTexCoord"},
            {"name": "Noise", "type": "ShaderNodeTexNoise", "inputs": {"Scale": 1.0, "Detail": 2.0}},
            {"name": "Wave", "type": "ShaderNodeTexWave", "inputs": {"Scale": 1.0}},
            {"name": "E", "type": "ShaderNodeEmission", "inputs": {"Strength": 1.0}},
            {"name": "G", "type": "ShaderNodeBsdfDiffuse"},
            {"name": "Mix", "type": "ShaderNodeMixShader"},
            {"name": "Out", "type": "ShaderNodeOutputMaterial"}
        ],
        "links": [
            {"from": "TC.Object", "to": "Noise.Vector"},
            {"from": "TC.Generated", "to": "Wave.Vector"},
            {"from": "Noise.Color", "to": "E.Color"},
            {"from": "Wave.Color", "to": "G.Color"},
            {"from": "Noise.Fac", "to": "Mix.Fac"},
            {"from": "G.BSDF", "to": "Mix.1"},
            {"from": "E.Emission", "to": "Mix.2"},
            {"from": "Mix.Shader", "to": "Out.Surface"}
        ]}),
    );
}

fn sss(ok: &mut OkFn<'_>, mat: &str) {
    ok(
        "material.create",
        json!({"name": mat, "base_color": [0.9, 0.6, 0.5], "subsurface_weight": 0.2,
               "subsurface_scale": 0.05, "emission_color": [0.0, 0.2, 0.0], "emission_strength": 0.0}),
    );
}

fn assign(ok: &mut OkFn<'_>, obj: &str, mat: &str) {
    ok(
        "material.assign",
        json!({"object": obj, "material": mat, "slot_index": 0}),
    );
}

#[test]
fn warm_cycles_render_after_material_change_equals_cold() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-cycles-persistent-material");
    let mut cfg = BaConfig {
        gpu: ba_protocol::GpuMode::Off,
        cycles_device: "CPU".into(),
        ..BaConfig::default()
    };
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    let dir = std::env::temp_dir().join(format!("ba_cycles_persist_mat_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let png = |name: &str| -> PathBuf { dir.join(format!("{name}.png")) };

    type Step = Box<dyn Fn(&mut OkFn<'_>)>;
    // (label, setup before the warm-up render, change after it)
    #[allow(unused_mut)] // the light-linking case is pushed only with the "script" feature
    let mut cases: Vec<(&str, Step, Step)> = vec![
        (
            "sss_to_new_emissive_graph",
            Box::new(|ok| {
                sss(ok, "F1");
                assign(ok, "Base", "F1");
            }),
            Box::new(|ok| {
                ok("material.create", json!({"name": "F2"}));
                emissive_graph(ok, "F2");
                assign(ok, "Base", "F2");
            }),
        ),
        (
            "plain_to_emissive_swap",
            Box::new(|ok| {
                ok(
                    "material.create",
                    json!({"name": "P1", "base_color": [0.2, 0.5, 0.8]}),
                );
                assign(ok, "Base", "P1");
                ok("material.create", json!({"name": "E1"}));
                emissive_graph(ok, "E1");
            }),
            Box::new(|ok| assign(ok, "Base", "E1")),
        ),
        (
            "emissive_to_plain_swap",
            Box::new(|ok| {
                ok("material.create", json!({"name": "E1"}));
                emissive_graph(ok, "E1");
                assign(ok, "Base", "E1");
                ok(
                    "material.create",
                    json!({"name": "P1", "base_color": [0.2, 0.5, 0.8]}),
                );
            }),
            Box::new(|ok| assign(ok, "Base", "P1")),
        ),
        (
            "sss_to_plain_swap",
            Box::new(|ok| {
                sss(ok, "F1");
                assign(ok, "Base", "F1");
                ok(
                    "material.create",
                    json!({"name": "P1", "base_color": [0.2, 0.5, 0.8]}),
                );
            }),
            Box::new(|ok| assign(ok, "Base", "P1")),
        ),
        (
            "plain_to_sss_swap",
            Box::new(|ok| {
                ok(
                    "material.create",
                    json!({"name": "P1", "base_color": [0.2, 0.5, 0.8]}),
                );
                assign(ok, "Base", "P1");
                sss(ok, "F1");
            }),
            Box::new(|ok| assign(ok, "Base", "F1")),
        ),
        (
            "patch_sss_off_in_use",
            Box::new(|ok| {
                sss(ok, "F1");
                assign(ok, "Base", "F1");
            }),
            Box::new(|ok| {
                ok(
                    "nodegraph.apply",
                    json!({"target_type": "material", "target": "F1", "mode": "patch",
                           "nodes": [{"name": "Principled BSDF", "inputs": {"Subsurface Weight": 0.0}}]}),
                );
            }),
        ),
        (
            "patch_sss_off_emission_on_in_use",
            Box::new(|ok| {
                sss(ok, "F1");
                assign(ok, "Base", "F1");
            }),
            Box::new(|ok| {
                ok(
                    "nodegraph.apply",
                    json!({"target_type": "material", "target": "F1", "mode": "patch",
                           "nodes": [{"name": "Principled BSDF", "inputs": {"Subsurface Weight": 0.0,
                               "Emission Strength": 2.0, "Emission Color": [0.2, 0.8, 0.3, 1.0]}}]}),
                );
            }),
        ),
        (
            "patch_in_use_material_to_emissive",
            Box::new(|ok| {
                ok(
                    "material.create",
                    json!({"name": "P1", "base_color": [0.2, 0.5, 0.8]}),
                );
                assign(ok, "Base", "P1");
            }),
            Box::new(|ok| {
                ok(
                    "nodegraph.apply",
                    json!({"target_type": "material", "target": "P1", "mode": "patch",
                           "nodes": [{"name": "Principled BSDF", "inputs": {"Emission Strength": 3.0, "Emission Color": [1.0, 0.5, 0.1, 1.0]}}]}),
                );
            }),
        ),
        (
            "assign_face_indices_emissive",
            Box::new(|ok| {
                ok(
                    "material.create",
                    json!({"name": "P1", "base_color": [0.2, 0.5, 0.8]}),
                );
                assign(ok, "Base", "P1");
                ok("material.create", json!({"name": "E1"}));
                emissive_graph(ok, "E1");
            }),
            Box::new(|ok| {
                ok(
                    "material.assign",
                    json!({"object": "Base", "material": "E1", "slot_index": 1,
                           "face_indices": (0..200).collect::<Vec<i32>>()}),
                );
            }),
        ),
        (
            "world_edit",
            Box::new(|_ok| {}),
            Box::new(|ok| {
                ok(
                    "world.configure",
                    json!({"color": [0.4, 0.2, 0.1], "strength": 2.0}),
                );
            }),
        ),
    ];
    // Light linking needs a new collection, which only the binding can make, so this case
    // runs where the VM is built in.
    #[cfg(feature = "script")]
    {
        let setup: Step = Box::new(|ok: &mut OkFn<'_>| {
            ok(
                "object.create",
                json!({"type": "cube", "name": "Other", "location": [-2.0, 1.0, 0.0]}),
            );
        });
        let change: Step = Box::new(|ok: &mut OkFn<'_>| {
            ok(
                "script.run",
                json!({"code": "const c = D.collections.new('Lit');\nc.objects.link(D.objects.get('Other'));\nD.objects.get('Key').light_linking.receiver_collection = c;\nreturn 1;"}),
            );
        });
        cases.push(("light_linking", setup, change));
    }

    let mut failures = Vec::new();
    for (label, setup, change) in &cases {
        ok("session.reset", json!({"width": 48, "height": 27}));
        ok(
            "render.configure",
            json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 4, "view_transform": "Standard"}),
        );
        for (path, value) in [
            ("scene.cycles.use_denoising", json!(false)),
            ("scene.cycles.seed", json!(0)),
            ("scene.cycles.use_animated_seed", json!(false)),
            ("scene.render.dither_intensity", json!(0.0)),
        ] {
            ok("rna.set", json!({"path": path, "value": value}));
        }
        ok(
            "camera.configure",
            json!({"name": "Cam", "location": [5.0, -5.0, 3.5], "look_at": [0.0, 0.0, 0.0], "set_active": true}),
        );
        // Rotated, so whether Cycles applies the object transform to the mesh (only for
        // non-instanced, non-SSS meshes) changes the result.
        ok(
            "object.create",
            json!({"type": "monkey", "name": "Base", "rotation_degrees": [10.0, 0.0, 30.0]}),
        );
        ok(
            "light.configure",
            json!({"name": "Key", "light_type": "POINT", "energy": 800.0, "location": [3.0, -2.0, 4.0]}),
        );
        ok("world.configure", json!({"color": [0.05, 0.06, 0.08]}));
        setup(&mut ok);
        ok(
            "render.frame",
            json!({"frame": 1, "path": png(&format!("{label}_before")).to_string_lossy()}),
        );
        change(&mut ok);
        ok(
            "render.frame",
            json!({"frame": 1, "path": png(&format!("{label}_warm")).to_string_lossy()}),
        );
        let blend = dir.join(format!("{label}.blend"));
        ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        ok("session.open", json!({"path": blend.to_string_lossy()}));
        ok(
            "render.frame",
            json!({"frame": 1, "path": png(&format!("{label}_cold")).to_string_lossy()}),
        );
        let before = read_rgba(&png(&format!("{label}_before")));
        let warm = read_rgba(&png(&format!("{label}_warm")));
        let cold = read_rgba(&png(&format!("{label}_cold")));
        let d = warm
            .iter()
            .zip(&cold)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        eprintln!(
            "CASE {label}: warm vs cold max {d}, changed vs before: {}",
            before != warm
        );
        if d != 0 {
            failures.push(format!("{label}: warm differs from cold by up to {d}/255"));
        }
        if before == cold {
            failures.push(format!(
                "{label}: the change has no visible effect; the case tests nothing"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "stale warm renders:\n{}",
        failures.join("\n")
    );
}
