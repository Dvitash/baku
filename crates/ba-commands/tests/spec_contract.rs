//! Contract test: verifies 100% 1:1 parity between ba-spec and ba-commands
//! HandlerRegistry (all 93 commands), spec metadata hygiene, and GPU-free
//! in-process dispatch across command families against the real Blender 5.3 engine.

use ba_commands::handlers::config::set_config_path_override;
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[test]
fn all_93_specs_match_handlers_and_dispatch_gpu_free() {
    let specs = SpecRegistry::load_all();
    let handlers = HandlerRegistry::new();

    let spec_names: BTreeSet<String> = specs.names().into_iter().collect();
    let handler_names: BTreeSet<String> = handlers
        .names()
        .into_iter()
        .map(|s| s.to_string())
        .collect();

    assert_eq!(spec_names.len(), 93, "expected 93 specs");
    assert_eq!(handler_names.len(), 93, "expected 93 registered handlers");

    let missing_handlers: Vec<_> = spec_names.difference(&handler_names).collect();
    let extra_handlers: Vec<_> = handler_names.difference(&spec_names).collect();
    assert!(
        missing_handlers.is_empty(),
        "Specs without registered handlers: {missing_handlers:?}"
    );
    assert!(
        extra_handlers.is_empty(),
        "Registered handlers without specs: {extra_handlers:?}"
    );

    // Every spec must have non-empty description, category, and at least one example.
    for name in &spec_names {
        let spec = specs.get(name).expect("spec exists");
        assert!(
            !spec.description.trim().is_empty(),
            "{name}: empty description"
        );
        assert!(!spec.category.trim().is_empty(), "{name}: empty category");
        assert!(!spec.examples.is_empty(), "{name}: must have >= 1 example");
        assert!(
            spec.params_schema.is_object(),
            "{name}: params_schema must be JSON object"
        );
        assert!(
            spec.result_schema.is_object(),
            "{name}: result_schema must be JSON object"
        );
    }

    // The sweep runs config.set/config.reset: keep them off the user's real config even if one
    // persisted.
    let dir = std::env::temp_dir().join(format!(
        "ba-spec-contract-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    set_config_path_override(Some(dir.join("config.json")));

    // Initialize Blender once in strict GPU-free mode (gpu=false, pool_size=0).
    let engine = BlenderEngine::init_default(false).expect("ba_init(gpu=false)");
    engine.file_reset(160, 90, 2, 24).expect("file_reset");
    let mut state = SessionState::new("spec-contract");
    let mut cfg = BaConfig::default();
    assert!(!cfg.gpu, "BaConfig::default().gpu must be false");
    assert_eq!(cfg.pool_size, 0, "BaConfig::default().pool_size must be 0");

    let mut dispatch = |cmd: &str, params: Value| {
        handlers.dispatch(cmd, &params, &engine, &mut state, &mut cfg, &specs)
    };

    // Representative GPU-free dispatch sweep across all non-render/non-pool/non-external-file families:
    let calls: Vec<(&str, Value)> = vec![
        ("session.ping", json!({})),
        ("session.info", json!({})),
        ("session.reset", json!({})),
        ("config.get", json!({})),
        ("config.set", json!({"preview_mode": "eevee_fast"})),
        ("config.reset", json!({})),
        ("schema.search", json!({"query": "Principled", "limit": 5})),
        (
            "schema.describe",
            json!({"kind": "shader_node", "id": "ShaderNodeBsdfPrincipled"}),
        ),
        (
            "object.create",
            json!({"type": "cube", "name": "ContractCube"}),
        ),
        (
            "object.transform",
            json!({"name": "ContractCube", "location": [1.0, 0.0, 0.5]}),
        ),
        (
            "object.set",
            json!({"name": "ContractCube", "smooth": true}),
        ),
        (
            "object.duplicate",
            json!({"name": "ContractCube", "new_name": "ContractCube2"}),
        ),
        (
            "mesh.from_data",
            json!({"name": "ContractTri", "vertices": [[0,0,0],[1,0,0],[0,1,0]], "faces": [[0,1,2]]}),
        ),
        (
            "mesh.bmesh_ops",
            json!({"object": "ContractTri", "ops": [{"op": "subdivide", "cuts": 1}]}),
        ),
        (
            "object.join",
            json!({"name": "ContractCube", "objects": ["ContractCube2"]}),
        ),
        (
            "modifier.add",
            json!({"object": "ContractCube", "type": "SUBSURF", "name": "Sub"}),
        ),
        (
            "modifier.set",
            json!({"object": "ContractCube", "name": "Sub", "props": {"levels": 1}}),
        ),
        (
            "modifier.apply",
            json!({"object": "ContractCube", "name": "Sub"}),
        ),
        (
            "modifier.add",
            json!({"object": "ContractCube", "type": "BEVEL", "name": "Bev"}),
        ),
        (
            "modifier.remove",
            json!({"object": "ContractCube", "name": "Bev"}),
        ),
        (
            "camera.configure",
            json!({"name": "ContractCam", "location": [0.0, -5.0, 2.0], "lens": 50.0}),
        ),
        (
            "light.configure",
            json!({"name": "ContractKey", "light_type": "AREA", "energy": 250.0}),
        ),
        (
            "world.configure",
            json!({"color": [0.1, 0.1, 0.12], "strength": 1.0}),
        ),
        (
            "constraint.add",
            json!({"object": "ContractCam", "type": "TRACK_TO", "target": "ContractCube"}),
        ),
        (
            "constraint.set",
            json!({"object": "ContractCam", "name": "Track To", "influence": 0.9}),
        ),
        (
            "constraint.remove",
            json!({"object": "ContractCam", "name": "Track To"}),
        ),
        (
            "material.create",
            json!({"name": "ContractMatte", "roughness": 0.65, "noise_scale": 9.0, "objects": ["ContractCube"]}),
        ),
        (
            "material.assign",
            json!({"material": "ContractMatte", "object": "ContractTri"}),
        ),
        ("material.list", json!({})),
        (
            "nodegraph.inspect",
            json!({"target_type": "material", "target": "ContractMatte"}),
        ),
        (
            "nodegraph.apply",
            json!({"target_type": "material", "target": "ContractMat", "mode": "replace", "nodes": [{"name": "P", "type": "ShaderNodeBsdfPrincipled"}, {"name": "O", "type": "ShaderNodeOutputMaterial"}], "links": [{"from": "P.BSDF", "to": "O.Surface"}]}),
        ),
        (
            "compositor.configure",
            json!({"enabled": false, "device": "CPU"}),
        ),
        (
            "compositor.apply",
            json!({"target": "ContractComp", "nodes": [{"name": "RL", "type": "CompositorNodeRLayers"}, {"name": "V", "type": "CompositorNodeViewer"}], "links": [{"from": "RL.Image", "to": "V.Image"}]}),
        ),
        (
            "geonodes.apply",
            json!({"object": "ContractCube", "node_group": "ContractGN", "nodes": [{"name": "Smooth", "type": "GeometryNodeSetShadeSmooth"}]}),
        ),
        ("geonodes.inspect", json!({"object": "ContractCube"})),
        (
            "rig.define_controls",
            json!({"object": "Controls_Contract", "create_empty_if_missing": true, "controls": [{"name": "lift", "default": 0.0, "min": -2.0, "max": 2.0}]}),
        ),
        (
            "rig.drive",
            json!({"object": "ContractCube", "data_path": "location", "index": 2, "expression": "v", "variables": [{"name": "v", "type": "SINGLE_PROP", "target": "Controls_Contract", "data_path": "[\"lift\"]"}]}),
        ),
        (
            "rig.undrive",
            json!({"object": "ContractCube", "all": true}),
        ),
        (
            "anim.keyframe",
            json!({"object": "ContractCube", "data_path": "location", "index": 2, "keys": [[1, 0.0], [10, 1.0]]}),
        ),
        (
            "anim.fmodifier",
            json!({"object": "ContractCube", "action": "add", "type": "STEPPED", "data_path": "location", "index": 2, "props": {"frame_step": 2}}),
        ),
        (
            "anim.pose_eval",
            json!({"frame": 5, "objects": ["ContractCube"]}),
        ),
        ("scene.inspect", json!({"compact": true})),
        ("scene.object_inspect", json!({"name": "ContractCube"})),
        ("scene.validate", json!({})),
        ("snapshot.save", json!({"name": "s1"})),
        ("snapshot.list", json!({})),
        ("snapshot.diff", json!({})),
        (
            "snapshot.branch",
            json!({"name": "alt", "action": "create"}),
        ),
        ("snapshot.restore", json!({"name": "s1"})),
        (
            "render.configure",
            json!({"engine": "BLENDER_EEVEE", "width": 320, "height": 180, "samples": 2}),
        ),
        ("rna.get", json!({"path": "scene.render.resolution_x"})),
        (
            "rna.set",
            json!({"path": "scene.render.resolution_x", "value": 320}),
        ),
        ("bake.clear", json!({})),
        ("addon.list", json!({})),
        ("python.exec", json!({"code": "result = 40 + 2"})),
        ("job.list", json!({})),
        ("object.delete", json!({"name": "ContractTri"})),
    ];

    let mut failures = Vec::new();
    for (cmd, params) in calls {
        if let Err(err) = dispatch(cmd, params) {
            failures.push(format!("{cmd}: [{:?}] {}", err.code, err.message));
        }
    }
    assert!(
        failures.is_empty(),
        "GPU-free dispatch failures ({}):
{}",
        failures.len(),
        failures.join(
            "
"
        )
    );
    assert!(
        !dir.join("config.json").exists(),
        "config.set/config.reset without persist: true must not write the config file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
