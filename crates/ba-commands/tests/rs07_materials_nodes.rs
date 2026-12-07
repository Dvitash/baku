//! RS-07 integration tests: material shorthand, declarative node graphs,
//! Geometry Nodes and compositor handlers, all in one Blender process.
//!
//! Per the shared rules Blender is initialized once, so every case runs inside a
//! single #[test] fn (use --test-threads=1). No renders and no GPU init here.

use ba_commands::{CommandContext, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

fn call(
    name: &str,
    params: Value,
    eng: &BlenderEngine,
    state: &mut SessionState,
    cfg: &mut BaConfig,
    specs: &SpecRegistry,
) -> Result<Value, CommandError> {
    let names: Vec<String> = Vec::new();
    // Handlers are called directly: run the evaluation dispatch runs before this command.
    if !ba_commands::eval::passes(name) {
        ba_commands::eval::flush(eng, state)?;
    }
    let mut ctx = CommandContext {
        engine: eng,
        state,
        config: cfg,
        registry: specs,
        registered_commands: &names,
    };
    match name {
        "material.create" => ba_commands::handlers::material::handle_create(&mut ctx, &params),
        "material.assign" => ba_commands::handlers::material::handle_assign(&mut ctx, &params),
        "material.list" => ba_commands::handlers::material::handle_list(&mut ctx, &params),
        "nodegraph.inspect" => ba_commands::handlers::nodegraph::handle_inspect(&mut ctx, &params),
        "nodegraph.apply" => ba_commands::handlers::nodegraph::handle_apply(&mut ctx, &params),
        "geonodes.apply" => ba_commands::handlers::geonodes::handle_apply(&mut ctx, &params),
        "geonodes.inspect" => ba_commands::handlers::geonodes::handle_inspect(&mut ctx, &params),
        "compositor.configure" => {
            ba_commands::handlers::compositor::handle_configure(&mut ctx, &params)
        }
        "compositor.apply" => ba_commands::handlers::compositor::handle_apply(&mut ctx, &params),
        "scene.validate" => ba_commands::handlers::scene::handle_validate(&mut ctx, &params),
        other => panic!("test dispatch: unknown command {other}"),
    }
}

/// The shim must not echo keys the command's result schema does not document.
fn assert_only_result_keys(specs: &SpecRegistry, name: &str, result: &Value) {
    let schema = &specs.get(name).unwrap().result_schema["properties"];
    for key in result.as_object().unwrap().keys() {
        assert!(
            schema.get(key).is_some(),
            "{name} result has undocumented key {key}: {result}"
        );
    }
}

fn num(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("expected number, got {value}"))
}

fn floats(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected array, got {value}"))
        .iter()
        .map(num)
        .collect()
}

fn close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-4,
        "expected {expected}, got {actual}"
    );
}

fn close_arr(value: &Value, expected: &[f64]) {
    let actual = floats(value);
    assert_eq!(actual.len(), expected.len(), "array length for {value}");
    for (a, e) in actual.iter().zip(expected) {
        assert!(
            (a - e).abs() < 1e-3,
            "expected {expected:?}, got {actual:?}"
        );
    }
}

fn details(err: &CommandError) -> &Value {
    err.details.as_ref().expect("error must carry details")
}

fn socket<'a>(node: &'a Value, field: &str, name: &str) -> &'a Value {
    node[field]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("socket {name} missing from {field}: {}", node[field]))
}

fn node<'a>(graph: &'a Value, name: &str) -> &'a Value {
    graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == name)
        .unwrap_or_else(|| panic!("node {name} missing"))
}

fn link_set(graph: &Value) -> std::collections::BTreeSet<(String, String, String, String)> {
    graph["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["from_node"].as_str().unwrap().to_string(),
                l["from_socket"].as_str().unwrap().to_string(),
                l["to_node"].as_str().unwrap().to_string(),
                l["to_socket"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn tmp_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("ba_rs07_{}_{}.blend", std::process::id(), name))
}

#[test]
fn rs07_materials_nodes_geonodes_compositor() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("rs07-test");
    let mut cfg = BaConfig::default();
    let mut call =
        |name: &str, params: Value| call(name, params, &eng, &mut state, &mut cfg, &specs);

    // ------------------------------------------------------------------
    // Scene fixtures: Cube, Sphere, Camera (no subprocess Blender).
    // ------------------------------------------------------------------
    eng.file_reset(320, 180, 2, 24).expect("file_reset");
    let verts = [
        -1.0f32, -1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, -1.0, -1.0, 1.0, -1.0, -1.0, -1.0, 1.0,
        1.0, -1.0, 1.0, 1.0, 1.0, 1.0, -1.0, 1.0, 1.0,
    ];
    let faces = [
        0, 3, 2, 1, // -Z
        4, 5, 6, 7, // +Z
        0, 1, 5, 4, // -Y
        1, 2, 6, 5, // +X
        2, 3, 7, 6, // +Y
        3, 0, 4, 7, // -X
    ];
    let sizes = [4, 4, 4, 4, 4, 4];
    eng.mesh_upload("Cube", &verts, &faces, &sizes, false)
        .expect("cube mesh");
    eng.mesh_upload(
        "Sphere",
        &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
        &[0, 1, 2],
        &[3],
        false,
    )
    .expect("sphere mesh");
    eng.object_create("CAMERA", "Camera").expect("camera");

    // ==================================================================
    // material.create: shader shorthand + node links
    // ==================================================================
    let copper = call(
        "material.create",
        json!({
            "name": "Copper",
            "base_color": [0.95, 0.55, 0.35],
            "roughness": 0.28,
            "metallic": 1.0,
            "ior": 1.45,
            "coat_weight": 0.4,
            "emission_color": [1.0, 0.2, 0.1],
            "emission_strength": 2.0,
            "alpha": 0.6,
            "objects": ["Cube"],
        }),
    )
    .expect("material.create Copper");
    assert_eq!(copper["created"], true);
    assert_eq!(copper["name"], "Copper");
    assert_only_result_keys(&specs, "material.create", &copper);
    assert!(copper["node_count"].as_u64().unwrap() >= 2);
    assert_eq!(copper["objects"], json!(["Cube"]));
    assert_eq!(copper["bump"]["enabled"], false);
    assert!(copper["bump"]["strength"].is_null());
    let p = &copper["principled"];
    close_arr(&p["base_color"], &[0.95, 0.55, 0.35, 1.0]);
    close(num(&p["roughness"]), 0.28);
    close(num(&p["metallic"]), 1.0);
    close(num(&p["ior"]), 1.45);
    close(num(&p["coat_weight"]), 0.4);
    close_arr(&p["emission_color"], &[1.0, 0.2, 0.1, 1.0]);
    close(num(&p["emission_strength"]), 2.0);
    close(num(&p["alpha"]), 0.6);

    // Saved blend must keep the Principled->Surface link and blend method.
    let copper_path = tmp_path("copper");
    let saved = eng
        .file_save(&copper_path, true, false)
        .expect("save copper");
    assert!(saved > 1000);
    let opened = eng.file_open(&copper_path, false).expect("open copper");
    assert_eq!(opened, 3);
    let _ = std::fs::remove_file(&copper_path);

    // ==================================================================
    // material.create: explicit values with a procedural noise bump (no look presets)
    // ==================================================================
    let stone_params = json!({
        "name": "Stone",
        "base_color": [0.72, 0.58, 0.48, 1.0],
        "roughness": 0.65,
        "subsurface_weight": 0.06,
        "bump_strength": 0.18,
        "noise_scale": 9.0,
        "noise_detail": 3.0,
        "objects": ["Cube"],
    });
    let stone = call("material.create", stone_params.clone()).expect("material.create Stone");
    assert_eq!(stone["created"], true);
    assert_only_result_keys(&specs, "material.create", &stone);
    assert!(stone["node_count"].as_u64().unwrap() >= 4);
    close_arr(&stone["principled"]["base_color"], &[0.72, 0.58, 0.48, 1.0]);
    close(num(&stone["principled"]["roughness"]), 0.65);
    close(num(&stone["principled"]["subsurface_weight"]), 0.06);
    assert_eq!(stone["bump"]["enabled"], true);
    assert_eq!(stone["bump"]["source"], "noise");
    close(num(&stone["bump"]["strength"]), 0.18);
    close(num(&stone["bump"]["scale"]), 9.0);
    close(num(&stone["bump"]["detail"]), 3.0);

    // Unknown parameters get the generic schema error, like any other command.
    let unknown = ba_spec::validate_params(
        &json!({"name": "Old", "look": true}),
        &specs.get("material.create").unwrap().params_schema,
    );
    assert_eq!(unknown, vec!["params.look: unexpected parameter"]);

    // Idempotency: same values twice, partial update, then bump removal.
    let mut twin_params = stone_params.clone();
    twin_params["name"] = json!("Twin");
    let twin_first = call("material.create", twin_params.clone()).expect("Twin first");
    twin_params.as_object_mut().unwrap().remove("objects");
    let twin_second = call("material.create", twin_params).expect("Twin second");
    assert_eq!(twin_second["created"], false);
    assert_eq!(twin_second["node_count"], twin_first["node_count"]);
    assert_eq!(twin_second["principled"], twin_first["principled"]);
    assert_eq!(twin_second["bump"], twin_first["bump"]);

    let updated =
        call("material.create", json!({"name": "Twin", "roughness": 0.9})).expect("Twin update");
    assert_eq!(updated["created"], false);
    close(num(&updated["principled"]["roughness"]), 0.9);
    close_arr(
        &updated["principled"]["base_color"],
        &[0.72, 0.58, 0.48, 1.0],
    );
    assert_eq!(updated["bump"]["enabled"], true);
    assert_eq!(updated["node_count"], twin_first["node_count"]);

    let first_nodes = twin_first["node_count"].as_u64().unwrap();
    let disabled = call(
        "material.create",
        json!({"name": "Twin", "bump_strength": 0.0}),
    )
    .expect("Twin bump disable");
    assert_eq!(disabled["bump"]["enabled"], false);
    assert_eq!(disabled["node_count"].as_u64().unwrap(), first_nodes - 2);

    // Hex sRGB colour + voronoi bump.
    let coral = call(
        "material.create",
        json!({
            "name": "Coral",
            "base_color": "#ff6600",
            "roughness": 0.55,
            "voronoi_scale": 12.0,
            "bump_strength": 0.4,
            "objects": ["Cube"],
        }),
    )
    .expect("material.create Coral");
    assert_eq!(coral["bump"]["enabled"], true);
    assert_eq!(coral["bump"]["source"], "voronoi");
    close(num(&coral["bump"]["scale"]), 12.0);
    close(num(&coral["bump"]["strength"]), 0.4);
    let color = floats(&coral["principled"]["base_color"]);
    close(color[0], 1.0);
    close(color[1], 0.1329);
    close(color[2], 0.0);
    close(color[3], 1.0);

    // Texture shorthand without an explicit strength uses the 0.2 default.
    let soft = call(
        "material.create",
        json!({"name": "CoralSoft", "noise_scale": 14.0, "noise_detail": 4.0}),
    )
    .expect("material.create CoralSoft");
    assert_eq!(soft["bump"]["enabled"], true);
    assert_eq!(soft["bump"]["source"], "noise");
    close(num(&soft["bump"]["strength"]), 0.2);
    close(num(&soft["bump"]["scale"]), 14.0);
    close(num(&soft["bump"]["detail"]), 4.0);

    // ==================================================================
    // material.assign: slots, padded slots, per-face indices
    // ==================================================================
    call("material.create", json!({"name": "Body"})).expect("Body");
    call("material.create", json!({"name": "Accent"})).expect("Accent");
    call("material.create", json!({"name": "Trim"})).expect("Trim");

    let first = call(
        "material.assign",
        json!({"material": "Body", "object": "Cube"}),
    )
    .expect("assign Body");
    assert_eq!(first["slot_index"], 0);
    assert_eq!(first["slots"], 1);
    assert_eq!(first["materials"], json!(["Body"]));
    assert_eq!(first["assigned_faces"], 0);

    let painted = call(
        "material.assign",
        json!({"material": "Accent", "object": "Cube", "slot_index": 1, "face_indices": [0, 2, 4]}),
    )
    .expect("assign Accent faces");
    assert_eq!(painted["slots"], 2);
    assert_eq!(painted["materials"], json!(["Body", "Accent"]));
    assert_eq!(painted["assigned_faces"], 3);
    assert_eq!(painted["face_indices"], json!([0, 2, 4]));

    let padded = call(
        "material.assign",
        json!({"material": "Trim", "object": "Cube", "slot_index": 3}),
    )
    .expect("assign Trim padded");
    assert_eq!(padded["slots"], 4);
    assert_eq!(padded["materials"], json!(["Body", "Accent", null, "Trim"]));

    // ==================================================================
    // material.list
    // ==================================================================
    call("material.create", json!({"name": "Unused"})).expect("Unused");
    let listing = call("material.list", json!({})).expect("material.list");
    assert_eq!(
        listing["count"],
        listing["materials"].as_array().unwrap().len()
    );
    let by_name: std::collections::BTreeMap<String, Value> = listing["materials"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["name"].as_str().unwrap().to_string(), m.clone()))
        .collect();
    assert!(by_name.contains_key("Body"));
    assert!(by_name.contains_key("Unused"));
    let body = &by_name["Body"];
    assert!(body["users"].as_u64().unwrap() >= 1);
    assert!(body["node_count"].as_u64().unwrap() >= 2);
    assert_eq!(body["assigned_objects"], json!(["Cube"]));
    assert_eq!(
        body["assigned_slots"],
        json!([{"object": "Cube", "slot": 0}])
    );
    assert_eq!(by_name["Unused"]["users"], 0);
    assert_eq!(by_name["Unused"]["assigned_objects"], json!([]));
    assert_eq!(by_name["Unused"]["assigned_slots"], json!([]));

    // ==================================================================
    // material errors
    // ==================================================================
    let err = call(
        "material.assign",
        json!({"material": "Missing", "object": "Cube"}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::NotFound);
    assert!(err.fix_hint.is_some());

    let err = call(
        "material.assign",
        json!({"material": "Body", "object": "Ghost"}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::NotFound);

    let err = call(
        "material.assign",
        json!({"material": "Body", "object": "Cube", "face_indices": [99]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);
    assert_eq!(details(&err)["invalid_indices"], json!([99]));
    assert_eq!(details(&err)["polygon_count"], 6);

    let err = call(
        "material.assign",
        json!({"material": "Body", "object": "Camera", "face_indices": [0]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::InvalidState);

    let err = call(
        "material.assign",
        json!({"material": "Body", "object": "Camera"}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::InvalidState);

    let err = call(
        "material.create",
        json!({"name": "BadHex", "base_color": "#abc"}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);

    let err = call(
        "material.create",
        json!({"name": "ShortColor", "base_color": [0.1, 0.2]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);

    let err = call(
        "material.create",
        json!({"name": "GhostMat", "objects": ["Ghost"]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::NotFound);
    let names: Vec<String> =
        call("material.list", json!({})).expect("list after error")["materials"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_string())
            .collect();
    assert!(names.contains(&"Body".to_string()));
    assert!(!names.contains(&"GhostMat".to_string()));

    // ==================================================================
    // nodegraph.apply: full material graph, inspect, patch
    // ==================================================================
    let surface_mat_nodes = json!([
        {"name": "TexCoord", "type": "ShaderNodeTexCoord", "location": [-900, 200]},
        {"name": "Noise", "type": "ShaderNodeTexNoise", "label": "Surface Noise",
         "location": [-650, 300], "props": {"noise_dimensions": "3D"},
         "inputs": {"Scale": 12.0, "Detail": 6.0, "Roughness": 0.62}},
        {"name": "Voronoi", "type": "ShaderNodeTexVoronoi", "location": [-650, -50],
         "inputs": {"Scale": 18.0, "Randomness": 0.9}},
        {"name": "Mix", "type": "ShaderNodeMixRGB", "location": [-380, 150],
         "props": {"blend_type": "MULTIPLY"}, "inputs": {"Factor": 0.45}},
        {"name": "Bump", "type": "ShaderNodeBump", "location": [-150, 150],
         "inputs": {"Strength": 0.35, "Distance": 0.05}},
        {"name": "Principled", "type": "ShaderNodeBsdfPrincipled", "location": [100, 150],
         "inputs": {"Base Color": [0.78, 0.42, 0.24, 1.0], "Roughness": 0.72,
                    "Subsurface Weight": 0.08}},
        {"name": "Output", "type": "ShaderNodeOutputMaterial", "location": [380, 150]},
    ]);
    let surface_mat_links = json!([
        {"from": "TexCoord.Generated", "to": "Noise.Vector"},
        {"from": "TexCoord.Generated", "to": "Voronoi.Vector"},
        {"from": "Noise.Color", "to": "Mix.Color1"},
        {"from": ["Voronoi", "Color"], "to": {"node": "Mix", "socket": "Color2"}},
        {"from": "Mix.Color", "to": "Principled.Base Color"},
        {"from": "Noise.Factor", "to": "Bump.Height"},
        {"from": "Bump.Normal", "to": "Principled.Normal"},
        {"from": "Principled.BSDF", "to": "Output.Surface"},
    ]);
    let applied = call(
        "nodegraph.apply",
        json!({"target_type": "material", "target": "SurfaceMat", "mode": "replace",
               "nodes": surface_mat_nodes, "links": surface_mat_links}),
    )
    .expect("nodegraph.apply SurfaceMat");
    assert_eq!(applied["target_type"], "material");
    assert_eq!(applied["target"], "SurfaceMat");
    assert_eq!(applied["node_tree_type"], "ShaderNodeTree");
    assert_eq!(applied["mode"], "replace");
    assert_eq!(applied["removed_nodes"], 2);
    assert_eq!(applied["node_count"], 7);
    assert_eq!(applied["link_count"], 8);
    assert_eq!(applied["created_nodes"].as_array().unwrap().len(), 7);
    assert_eq!(applied["updated_nodes"], json!([]));

    let graph = call(
        "nodegraph.inspect",
        json!({"target_type": "material", "target": "SurfaceMat"}),
    )
    .expect("inspect SurfaceMat");
    assert_eq!(graph["node_count"], 7);
    assert_eq!(graph["link_count"], 8);
    let noise = node(&graph, "Noise");
    assert_eq!(noise["type"], "ShaderNodeTexNoise");
    assert_eq!(noise["label"], "Surface Noise");
    assert_eq!(noise["props"]["noise_dimensions"], "3D");
    assert_eq!(node(&graph, "Mix")["props"]["blend_type"], "MULTIPLY");
    assert_eq!(node(&graph, "TexCoord")["location"], json!([-900.0, 200.0]));
    assert!(
        socket(noise, "inputs", "Vector")["linked"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(
        socket(noise, "inputs", "Vector")["type"],
        "NodeSocketVector"
    );
    close(num(&socket(noise, "inputs", "Scale")["default"]), 12.0);
    let principled = node(&graph, "Principled");
    close_arr(
        &socket(principled, "inputs", "Base Color")["default"],
        &[0.78, 0.42, 0.24, 1.0],
    );
    assert!(
        socket(principled, "inputs", "Normal")["linked"]
            .as_bool()
            .unwrap()
    );
    let links = link_set(&graph);
    for expected in [
        ("TexCoord", "Generated", "Noise", "Vector"),
        ("Noise", "Factor", "Bump", "Height"),
        ("Principled", "BSDF", "Output", "Surface"),
    ] {
        assert!(links.contains(&(
            expected.0.to_string(),
            expected.1.to_string(),
            expected.2.to_string(),
            expected.3.to_string()
        )));
    }

    // Patch: new node, socket values, one replaced link.
    let patched = call(
        "nodegraph.apply",
        json!({
            "target_type": "material", "target": "SurfaceMat", "mode": "patch",
            "nodes": [
                {"name": "Noise", "inputs": {"Scale": 28.5}},
                {"name": "Base Color", "type": "ShaderNodeRGB", "location": [-380, -300]},
                {"name": "Principled", "inputs": {"Base Color": {"index": 1, "value": 0.9}}},
                {"name": "Voronoi", "inputs": {"Randomness": 0.2}},
            ],
            "links": [{"from": "Base Color.Color", "to": "Mix.Color1"}],
        }),
    )
    .expect("nodegraph.apply patch");
    assert_eq!(patched["mode"], "patch");
    assert_eq!(patched["removed_nodes"], 0);
    assert_eq!(patched["created_nodes"], json!(["Base Color"]));
    let mut updated = patched["updated_nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    updated.sort();
    assert_eq!(updated, vec!["Noise", "Principled", "Voronoi"]);
    assert_eq!(patched["node_count"], 8);
    assert_eq!(patched["link_count"], 8);

    let graph = call(
        "nodegraph.inspect",
        json!({"target_type": "material", "target": "SurfaceMat"}),
    )
    .expect("inspect patched SurfaceMat");
    let noise = node(&graph, "Noise");
    close(num(&socket(noise, "inputs", "Scale")["default"]), 28.5);
    assert_eq!(noise["label"], "Surface Noise");
    let principled = node(&graph, "Principled");
    close_arr(
        &socket(principled, "inputs", "Base Color")["default"],
        &[0.78, 0.9, 0.24, 1.0],
    );
    let links = link_set(&graph);
    assert!(links.contains(&(
        "Base Color".into(),
        "Color".into(),
        "Mix".into(),
        "Color1".into()
    )));
    assert!(links.contains(&(
        "TexCoord".into(),
        "Generated".into(),
        "Noise".into(),
        "Vector".into()
    )));

    // Node names containing dots + explicit link dicts.
    let dots = call(
        "nodegraph.apply",
        json!({
            "target_type": "material", "target": "DotMat", "mode": "replace",
            "nodes": [
                {"name": "Value", "type": "ShaderNodeValue"},
                {"name": "Math.001", "type": "ShaderNodeMath",
                 "props": {"operation": "MULTIPLY"}, "inputs": {"Value": 2.0}},
                {"name": "Principled", "type": "ShaderNodeBsdfPrincipled"},
                {"name": "Output", "type": "ShaderNodeOutputMaterial"},
            ],
            "links": [
                {"from": "Value.Value", "to": "Math.001.Value"},
                {"from_node": "Math.001", "from_socket": "Value",
                 "to_node": "Principled", "to_socket": "Roughness"},
                {"from_node": "Principled", "from_socket": "BSDF",
                 "to_node": "Output", "to_socket": "Surface"},
            ],
        }),
    )
    .expect("nodegraph.apply DotMat");
    assert_eq!(dots["target"], "DotMat");
    assert_eq!(dots["node_count"], 4);
    assert_eq!(dots["link_count"], 3);
    let links = link_set(&dots);
    assert!(links.contains(&(
        "Value".into(),
        "Value".into(),
        "Math.001".into(),
        "Value".into()
    )));
    assert!(links.contains(&(
        "Math.001".into(),
        "Value".into(),
        "Principled".into(),
        "Roughness".into()
    )));

    // Missing target is NotFound with a kind.
    let err = call(
        "nodegraph.inspect",
        json!({"target_type": "material", "target": "DoesNotExist"}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::NotFound);
    assert_eq!(details(&err)["kind"], "Material");

    // Live socket typo lists valid inputs; node-type typo suggests a type.
    let err = call(
        "nodegraph.apply",
        json!({"target_type": "material", "target": "TypoMat",
               "nodes": [{"name": "P", "type": "ShaderNodeBsdfPrincipled",
                          "inputs": {"Roughnes": 0.5}}]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);
    assert!(err.message.contains("Roughness"));
    assert!(
        details(&err)["available"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Roughness")
    );
    assert_eq!(details(&err)["direction"], "input");

    let err = call(
        "nodegraph.apply",
        json!({"target_type": "material", "target": "TypoMat2",
               "nodes": [{"name": "Bad", "type": "ShaderNodeBsdfPrincipld"}]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);
    assert!(
        details(&err)["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("Principled"))
    );

    // Link to an unknown output socket reports the live output names.
    call(
        "nodegraph.apply",
        json!({"target_type": "material", "target": "LinkMat",
               "nodes": [{"name": "Noise", "type": "ShaderNodeTexNoise"},
                         {"name": "Output", "type": "ShaderNodeOutputMaterial"}]}),
    )
    .expect("LinkMat base");
    let err = call(
        "nodegraph.apply",
        json!({"target_type": "material", "target": "LinkMat", "mode": "patch",
               "links": [{"from": "Noise.Facy", "to": "Output.Surface"}]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);
    assert!(
        details(&err)["available"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Factor")
    );
    assert_eq!(details(&err)["direction"], "output");

    // ==================================================================
    // nodegraph: world, node_group interface, compositor target
    // ==================================================================
    let world = call(
        "nodegraph.apply",
        json!({
            "target_type": "world", "mode": "replace",
            "nodes": [
                {"name": "Sky", "type": "ShaderNodeTexSky", "location": [-500, 100]},
                {"name": "Background", "type": "ShaderNodeBackground", "location": [-200, 100],
                 "inputs": {"Color": [0.05, 0.2, 0.6, 1.0], "Strength": 2.5}},
                {"name": "World Output", "type": "ShaderNodeOutputWorld", "location": [100, 100]},
            ],
            "links": [
                {"from": "Sky.Color", "to": "Background.Color"},
                {"from": "Background.Background", "to": "World Output.Surface"},
            ],
        }),
    )
    .expect("world apply");
    assert_eq!(world["target_type"], "world");
    assert_eq!(world["target"], "World");
    assert_eq!(world["node_count"], 3);
    assert_eq!(world["link_count"], 2);

    let world_graph =
        call("nodegraph.inspect", json!({"target_type": "world"})).expect("world inspect");
    assert_eq!(world_graph["target"], "World");
    assert_eq!(world_graph["node_count"], 3);
    let background = node(&world_graph, "Background");
    close_arr(
        &socket(background, "inputs", "Color")["default"],
        &[0.05, 0.2, 0.6, 1.0],
    );
    close(
        num(&socket(background, "inputs", "Strength")["default"]),
        2.5,
    );

    let group = call(
        "nodegraph.apply",
        json!({
            "target_type": "node_group", "target": "SurfaceGroup",
            "node_group_type": "ShaderNodeTree", "mode": "replace",
            "interface": [
                {"name": "Scale", "in_out": "INPUT", "socket_type": "NodeSocketFloat",
                 "default": 2.5, "min": 0.0, "max": 10.0, "description": "Noise scale"},
                {"name": "Shader", "in_out": "OUTPUT", "socket_type": "NodeSocketShader"},
            ],
            "nodes": [
                {"name": "Group Input", "type": "NodeGroupInput", "location": [-400, 0]},
                {"name": "Group Output", "type": "NodeGroupOutput", "location": [300, 0]},
            ],
            "links": [],
        }),
    )
    .expect("node_group apply");
    assert_eq!(group["node_tree_type"], "ShaderNodeTree");
    assert_eq!(group["node_count"], 2);
    let interface_names: std::collections::BTreeSet<String> = group["interface"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        interface_names,
        ["Scale".to_string(), "Shader".to_string()]
            .into_iter()
            .collect()
    );

    let group_graph = call(
        "nodegraph.inspect",
        json!({"target_type": "node_group", "target": "SurfaceGroup"}),
    )
    .expect("node_group inspect");
    let scale = group_graph["interface"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "Scale")
        .expect("Scale interface");
    assert_eq!(scale["in_out"], "INPUT");
    close(num(&scale["default"]), 2.5);
    close(num(&scale["min"]), 0.0);
    assert_eq!(scale["description"], "Noise scale");
    assert!(!scale["identifier"].as_str().unwrap().is_empty());
    assert!(socket(node(&group_graph, "Group Input"), "outputs", "Scale").is_object());
    assert!(socket(node(&group_graph, "Group Output"), "inputs", "Shader").is_object());

    let comp = call(
        "nodegraph.apply",
        json!({
            "target_type": "compositor", "target": "Comp", "mode": "replace",
            "nodes": [
                {"name": "Render Layers", "type": "CompositorNodeRLayers", "location": [-500, 0]},
                {"name": "Glare", "type": "CompositorNodeGlare", "location": [-200, 0],
                 "inputs": {"Threshold": 0.8, "Strength": 0.6}},
                {"name": "Viewer", "type": "CompositorNodeViewer", "location": [100, 0]},
            ],
            "links": [
                {"from": "Render Layers.Image", "to": "Glare.Image"},
                {"from": "Glare.Image", "to": "Viewer.Image"},
            ],
        }),
    )
    .expect("compositor target apply");
    assert_eq!(comp["target"], "Comp");
    assert_eq!(comp["node_tree_type"], "CompositorNodeTree");
    assert_eq!(comp["node_count"], 3);
    assert_eq!(comp["link_count"], 2);
    let comp_graph = call("nodegraph.inspect", json!({"target_type": "compositor"}))
        .expect("compositor inspect");
    assert_eq!(comp_graph["target"], "Comp");
    assert_eq!(comp_graph["node_tree_type"], "CompositorNodeTree");
    assert_eq!(comp_graph["node_count"], 3);
    let comp_links = link_set(&comp_graph);
    assert!(comp_links.contains(&(
        "Render Layers".into(),
        "Image".into(),
        "Glare".into(),
        "Image".into()
    )));

    // ==================================================================
    // compositor.configure / compositor.apply
    // ==================================================================
    let configured = call(
        "compositor.configure",
        json!({"enabled": false, "film_transparent": true, "device": "CPU",
               "precision": "FULL", "node_group": "Comp"}),
    )
    .expect("compositor.configure");
    assert_eq!(configured["enabled"], false);
    assert_eq!(configured["film_transparent"], true);
    assert_eq!(configured["device"], "CPU");
    assert_eq!(configured["precision"], "FULL");
    assert_eq!(configured["node_group"], "Comp");

    let comp_applied = call(
        "compositor.apply",
        json!({
            "target": "Comp2", "mode": "replace", "enabled": true,
            "nodes": [
                {"name": "Render Layers", "type": "CompositorNodeRLayers"},
                {"name": "Viewer", "type": "CompositorNodeViewer"},
            ],
            "links": [{"from": "Render Layers.Image", "to": "Viewer.Image"}],
        }),
    )
    .expect("compositor.apply");
    assert_eq!(comp_applied["target_type"], "compositor");
    assert_eq!(comp_applied["target"], "Comp2");
    assert_eq!(comp_applied["node_count"], 2);
    assert_eq!(comp_applied["enabled"], true);
    let comp2 = call(
        "nodegraph.inspect",
        json!({"target_type": "compositor", "target": "Comp2"}),
    )
    .expect("inspect Comp2");
    assert_eq!(comp2["node_count"], 2);
    assert_eq!(comp2["link_count"], 1);

    let err = call("compositor.configure", json!({"device": "TPU"})).unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);

    // ==================================================================
    // geonodes.apply / inspect: full graph, interface, evaluated bbox
    // ==================================================================
    call(
        "nodegraph.apply",
        json!({"target_type": "node_group", "target": "WP08ShaderGroup",
               "node_group_type": "ShaderNodeTree"}),
    )
    .expect("shader group fixture");

    let standard = json!({
        "object": "Cube",
        "node_group": "WP08_TestGraph",
        "interface_inputs": [
            {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
            {"name": "Amount", "socket_type": "NodeSocketFloat", "default": 0.0,
             "min": -4.0, "max": 4.0, "description": "Signed Z offset"},
        ],
        "interface_outputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}],
        "nodes": [
            {"name": "Combine", "type": "ShaderNodeCombineXYZ"},
            {"name": "Set Position", "type": "GeometryNodeSetPosition"},
            {"name": "Subdivide", "type": "GeometryNodeSubdivideMesh", "inputs": {"Level": 2}},
        ],
        "links": [
            {"from": "Group Input.Geometry", "to": "Subdivide.Mesh"},
            {"from": "Subdivide.Mesh", "to": "Set Position.Geometry"},
            {"from": "Group Input.Amount", "to": "Combine.Z"},
            {"from": "Combine.Vector", "to": "Set Position.Offset"},
            {"from": "Set Position.Geometry", "to": "Group Output.Geometry"},
        ],
        "input_values": {"Amount": 0.0},
    });
    let gn = call("geonodes.apply", standard.clone()).expect("geonodes.apply standard");
    assert_eq!(gn["object"], "Cube");
    assert_eq!(gn["object_type"], "MESH");
    assert_eq!(gn["node_group"], "WP08_TestGraph");
    assert_eq!(gn["modifier"], "GeometryNodes");
    assert_eq!(gn["nodes"], 5);
    assert_eq!(gn["links"], 5);
    close(num(&gn["input_values"]["Amount"]), 0.0);
    let amount = gn["interface_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Amount")
        .expect("Amount interface");
    assert!(
        amount["identifier"]
            .as_str()
            .unwrap()
            .starts_with("Socket_")
    );
    close(num(&amount["default"]), 0.0);
    close(num(&amount["min"]), -4.0);
    close(num(&amount["max"]), 4.0);
    assert_eq!(amount["description"], "Signed Z offset");
    close(num(&amount["value"]), 0.0);

    let inspected = call("geonodes.inspect", json!({"object": "Cube"})).expect("geonodes.inspect");
    assert_eq!(inspected["node_group"], "WP08_TestGraph");
    assert_eq!(inspected["modifier_type"], "NODES");
    assert_evaluated_conversion(&inspected);
    let set_position = node(&inspected, "Set Position");
    assert_eq!(set_position["type"], "GeometryNodeSetPosition");
    let offset = socket(set_position, "inputs", "Offset");
    assert_eq!(offset["linked"], true);
    assert_eq!(
        offset["link_from"],
        json!({"node": "Combine", "socket": "Vector"})
    );
    assert_eq!(
        socket(node(&inspected, "Subdivide"), "inputs", "Level")["default"],
        2
    );
    assert_eq!(inspected["links"].as_array().unwrap().len(), 5);
    let topo: std::collections::BTreeSet<(String, String)> = inspected["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["from_node"].as_str().unwrap().to_string(),
                l["to_node"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert!(topo.contains(&("Group Input".to_string(), "Subdivide".to_string())));
    assert!(topo.contains(&("Set Position".to_string(), "Group Output".to_string())));

    let evaluated = &inspected["evaluated"];
    assert!(evaluated["vertices"].as_u64().unwrap() > 8);
    assert!(evaluated["polygons"].as_u64().unwrap() > 6);
    let bbox = &evaluated["world_bbox"];
    close(num(&bbox["min"][2]), -1.0);
    close(num(&bbox["max"][2]), 1.0);

    // Only input_values: reuse the graph and move the geometry.
    let again = call(
        "geonodes.apply",
        json!({"object": "Cube", "input_values": {"Amount": 1.5}}),
    )
    .expect("geonodes.apply input update");
    assert_eq!(again["node_group"], gn["node_group"]);
    assert_eq!(again["nodes"], 5);
    assert_eq!(again["links"], 5);
    close(num(&again["input_values"]["Amount"]), 1.5);
    let moved = call("geonodes.inspect", json!({"object": "Cube"})).expect("moved inspect");
    assert_eq!(moved["evaluated"]["vertices"], evaluated["vertices"]);
    close(num(&moved["evaluated"]["world_bbox"]["min"][2]), 0.5);
    close(num(&moved["evaluated"]["world_bbox"]["max"][2]), 2.5);

    // Interface reset for the next cases.
    call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_TestGraph",
               "interface_inputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}],
               "interface_outputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}]}),
    )
    .expect("interface reset");

    // ------------------------------------------------------------------
    // Auto group IO + single node auto-wiring; ids and explicit endpoints.
    // ------------------------------------------------------------------
    let auto = call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_Auto",
               "nodes": [{"name": "Lift", "type": "GeometryNodeSetPosition",
                          "inputs": {"Offset": [0.0, 0.0, 0.5]}}]}),
    )
    .expect("geo auto");
    assert_eq!(auto["nodes"], 3);
    assert_eq!(auto["links"], 2);
    let inputs: Vec<String> = auto["interface_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(inputs, vec!["Geometry"]);
    let auto_inspect = call("geonodes.inspect", json!({"object": "Cube"})).expect("auto inspect");
    let types: std::collections::BTreeSet<String> = auto_inspect["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        types,
        [
            "NodeGroupInput".to_string(),
            "GeometryNodeSetPosition".to_string(),
            "NodeGroupOutput".to_string()
        ]
        .into_iter()
        .collect()
    );
    close(
        num(&auto_inspect["evaluated"]["world_bbox"]["min"][2]),
        -0.5,
    );
    close(num(&auto_inspect["evaluated"]["world_bbox"]["max"][2]), 1.5);

    let auto2 = call(
        "geonodes.apply",
        json!({
            "object": "Cube", "node_group": "WP08_Auto2",
            "nodes": [
                {"id": "src", "type": "GeometryNodeSubdivideMesh", "inputs": {"Level": 1}},
                {"id": "dst", "type": "GeometryNodeSetPosition"},
            ],
            "links": [
                {"from": ["src", "Mesh"], "to": ["dst", "Geometry"]},
                {"from_node": "dst", "from_socket": "Geometry",
                 "to_node": "Group Output", "to_socket": "Geometry"},
                {"from_node": "Group Input", "from_socket": "Geometry",
                 "to_node": "src", "to_socket": "Mesh"},
            ],
        }),
    )
    .expect("geo auto2");
    assert_eq!(auto2["nodes"], 4);
    assert_eq!(auto2["links"], 3);
    let auto2_inspect = call("geonodes.inspect", json!({"object": "Cube"})).expect("auto2 inspect");
    let names: std::collections::BTreeMap<String, String> = auto2_inspect["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            (
                n["name"].as_str().unwrap().to_string(),
                n["type"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(names["src"], "GeometryNodeSubdivideMesh");
    assert_eq!(names["dst"], "GeometryNodeSetPosition");

    // ------------------------------------------------------------------
    // Interface socket types and named input_values.
    // ------------------------------------------------------------------
    let iface = call(
        "geonodes.apply",
        json!({
            "object": "Cube", "node_group": "WP08_Interface",
            "interface_inputs": [
                {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
                {"name": "Count", "socket_type": "NodeSocketInt", "default": 3, "min": 1, "max": 8},
                {"name": "Offset", "socket_type": "NodeSocketVector",
                 "default": [0.0, 0.0, 0.25]},
                {"name": "Enabled", "socket_type": "NodeSocketBool", "default": true},
                {"name": "Label", "socket_type": "NodeSocketString", "default": "hi"},
                {"name": "Tint", "socket_type": "NodeSocketColor",
                 "default": [1.0, 0.5, 0.2, 1.0]},
            ],
            "interface_outputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}],
            "input_values": {
                "Count": 5, "Offset": [0.0, 0.0, 1.25], "Enabled": false,
                "Label": "hello", "Tint": [0.1, 0.2, 0.3, 1.0],
            },
        }),
    )
    .expect("geo interface types");
    let by_name: std::collections::BTreeMap<String, Value> = iface["interface_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap().to_string(), s.clone()))
        .collect();
    assert!(
        by_name["Count"]["identifier"]
            .as_str()
            .unwrap()
            .starts_with("Socket_")
    );
    assert_eq!(by_name["Count"]["min"], 1);
    assert_eq!(by_name["Count"]["max"], 8);
    close_arr(&by_name["Offset"]["default"], &[0.0, 0.0, 0.25]);
    close_arr(&by_name["Tint"]["default"], &[1.0, 0.5, 0.2, 1.0]);
    assert_eq!(iface["input_values"]["Count"], 5);
    close_arr(&iface["input_values"]["Offset"], &[0.0, 0.0, 1.25]);
    assert_eq!(iface["input_values"]["Enabled"], false);
    assert_eq!(iface["input_values"]["Label"], "hello");
    close_arr(&iface["input_values"]["Tint"], &[0.1, 0.2, 0.3, 1.0]);

    let count_id = by_name["Count"]["identifier"].as_str().unwrap().to_string();
    let mut identifier_update = serde_json::Map::new();
    identifier_update.insert(count_id, json!(7));
    let updated = call(
        "geonodes.apply",
        json!({"object": "Cube", "input_values": identifier_update}),
    )
    .expect("update by identifier");
    assert_eq!(updated["input_values"]["Count"], 7);

    let err = call(
        "geonodes.apply",
        json!({"object": "Cube", "input_values": {"Count": 99}}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);

    let err = call(
        "geonodes.apply",
        json!({"object": "Cube", "input_values": {"Nope": 1}}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);
    assert!(
        details(&err)["available"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Count")
    );

    // ------------------------------------------------------------------
    // Patch preserves wiring and updates RNA props.
    // ------------------------------------------------------------------
    let patch_first = call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_Patch",
               "nodes": [{"name": "Smooth", "type": "GeometryNodeSetShadeSmooth",
                          "props": {"domain": "FACE"},
                          "inputs": {"Shade Smooth": true}}]}),
    )
    .expect("geo patch base");
    assert_eq!(patch_first["links"], 2);

    let patch = call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_Patch", "mode": "patch",
        "nodes": [
            {"name": "Smooth", "type": "GeometryNodeSetShadeSmooth",
             "props": {"domain": "EDGE"}, "inputs": {"Shade Smooth": false}},
            {"name": "Delete", "type": "GeometryNodeDeleteGeometry",
             "props": {"domain": "POINT", "mode": "ALL"}},
        ]}),
    )
    .expect("geo patch");
    assert_eq!(patch["links"], 2);
    let patched = call(
        "geonodes.inspect",
        json!({"object": "Cube", "evaluate": false}),
    )
    .expect("geo patch inspect");
    let smooth = node(&patched, "Smooth");
    assert_eq!(smooth["props"]["domain"], "EDGE");
    assert_eq!(socket(smooth, "inputs", "Shade Smooth")["default"], false);
    let delete = node(&patched, "Delete");
    assert_eq!(delete["props"]["domain"], "POINT");
    assert_eq!(delete["props"]["mode"], "ALL");
    assert!(patched["evaluated"].is_null());

    // ------------------------------------------------------------------
    // Replace rebuilds nodes but keeps an omitted interface; explicit
    // interface replace drops undeclared sockets.
    // ------------------------------------------------------------------
    call("geonodes.apply", standard).expect("geo replace base");
    let replaced = call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_TestGraph",
               "nodes": [{"name": "Smooth", "type": "GeometryNodeSetShadeSmooth"}]}),
    )
    .expect("geo replace");
    assert_eq!(replaced["nodes"], 3);
    assert_eq!(replaced["links"], 2);
    let inputs: std::collections::BTreeSet<String> = replaced["interface_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();
    assert!(inputs.contains("Geometry"));
    assert!(inputs.contains("Amount"));
    close(num(&replaced["input_values"]["Amount"]), 0.0);
    let replaced_inspect = call(
        "geonodes.inspect",
        json!({"object": "Cube", "evaluate": false}),
    )
    .expect("geo replace inspect");
    let types: std::collections::BTreeSet<String> = replaced_inspect["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["type"].as_str().unwrap().to_string())
        .collect();
    assert!(!types.contains("GeometryNodeSubdivideMesh"));
    assert!(!types.contains("GeometryNodeSetPosition"));
    assert!(types.contains("GeometryNodeSetShadeSmooth"));

    call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_TestGraph",
               "interface_inputs": [
                   {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
                   {"name": "Only", "socket_type": "NodeSocketFloat", "default": 2.0},
               ],
               "interface_outputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}]}),
    )
    .expect("geo interface replace");
    let after = call(
        "geonodes.inspect",
        json!({"object": "Cube", "evaluate": false}),
    )
    .expect("geo interface after");
    let after_inputs: std::collections::BTreeSet<String> = after["interface_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        after_inputs,
        ["Geometry".to_string(), "Only".to_string()]
            .into_iter()
            .collect()
    );
    close(num(&after["input_values"]["Only"]), 2.0);

    // ------------------------------------------------------------------
    // nodegraph.apply/inspect also drive geometry_nodes targets directly.
    // ------------------------------------------------------------------
    let gn_graph = call(
        "nodegraph.inspect",
        json!({"target_type": "geometry_nodes", "target": "Cube", "modifier": "GeometryNodes"}),
    )
    .expect("nodegraph inspect geometry_nodes");
    assert_eq!(gn_graph["target_type"], "geometry_nodes");
    assert_eq!(gn_graph["target"], "Cube");
    assert_eq!(gn_graph["object"], "Cube");
    assert_eq!(gn_graph["modifier"], "GeometryNodes");
    assert!(gn_graph["node_count"].as_u64().unwrap() >= 2);

    let gn_patch = call(
        "nodegraph.apply",
        json!({"target_type": "geometry_nodes", "target": "Cube",
               "modifier": "GeometryNodes", "mode": "patch",
               "nodes": [{"name": "Nudge", "type": "GeometryNodeSetPosition",
                          "inputs": {"Offset": [0.0, 0.0, 0.25]}}]}),
    )
    .expect("nodegraph patch geometry_nodes");
    assert_eq!(gn_patch["created_nodes"], json!(["Nudge"]));
    let nudge_names: std::collections::BTreeSet<String> = gn_patch["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap().to_string())
        .collect();
    assert!(nudge_names.contains("Nudge"));

    // ------------------------------------------------------------------
    // Geometry Nodes error cases.
    // ------------------------------------------------------------------
    let err = call(
        "geonodes.apply",
        json!({"object": "DoesNotExist", "nodes": []}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::NotFound);

    let err = call("geonodes.apply", json!({"object": "Camera", "nodes": []})).unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::InvalidState);

    let err = call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08ShaderGroup", "nodes": []}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::InvalidState);

    let err = call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_BadNode",
               "nodes": [{"name": "Nope", "type": "GeometryNodeDoesNotExist"}]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);
    assert!(!details(&err)["available"].as_array().unwrap().is_empty());

    let err = call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_BadSocket",
               "nodes": [{"name": "Set Position", "type": "GeometryNodeSetPosition"}],
               "links": [{"from": "Group Input.Nope", "to": "Set Position.Geometry"}]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);
    assert!(
        details(&err)["available"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Geometry")
    );

    let err = call(
        "geonodes.apply",
        json!({"object": "Cube", "node_group": "WP08_BadProp",
               "nodes": [{"name": "Smooth", "type": "GeometryNodeSetShadeSmooth",
                          "props": {"domain": "NOT_A_DOMAIN"}}]}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::ValidationError);
    assert!(
        details(&err)["available"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "domain")
    );

    // Empty base mesh with a Geometry Nodes modifier generating geometry must NOT
    // trigger a false-positive `empty_mesh` warning in scene.validate.
    eng.object_create("MESH", "GnGenerated")
        .expect("empty mesh for GN");
    call(
        "geonodes.apply",
        json!({
            "object": "GnGenerated",
            "node_group": "WP08_GenCube",
            "nodes": [{"name": "CubeGen", "type": "GeometryNodeMeshCube"}],
            "links": [{"from": "CubeGen.Mesh", "to": "Group Output.Geometry"}]
        }),
    )
    .expect("GN mesh cube");
    {
        let report = call("scene.validate", json!({})).expect("scene.validate");
        let has_false_empty = report["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == "empty_mesh" && i["object"] == "GnGenerated");
        assert!(
            !has_false_empty,
            "scene.validate falsely flagged GN-generated mesh as empty_mesh: {report}"
        );
    }

    let err = call("geonodes.inspect", json!({"object": "Sphere"})).unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::NotFound);

    let err = call(
        "geonodes.inspect",
        json!({"object": "Cube", "modifier": "NoSuchModifier"}),
    )
    .unwrap_err();
    assert_eq!(err.code, ba_protocol::ErrorCode::NotFound);

    // Cost probe (no assertions): steady-state handler latency with the Python
    // bridge warm. Visible with --nocapture; no GPU or render work involved.
    let t = std::time::Instant::now();
    for _ in 0..20 {
        call("material.list", json!({})).expect("timed material.list");
    }
    let list_ms = t.elapsed().as_secs_f64() * 1000.0 / 20.0;

    let t = std::time::Instant::now();
    for _ in 0..20 {
        call(
            "nodegraph.inspect",
            json!({"target_type": "material", "target": "SurfaceMat"}),
        )
        .expect("timed nodegraph.inspect");
    }
    let inspect_ms = t.elapsed().as_secs_f64() * 1000.0 / 20.0;

    let t = std::time::Instant::now();
    for _ in 0..10 {
        call(
            "nodegraph.apply",
            json!({"target_type": "material", "target": "TimedMat", "mode": "patch",
                   "nodes": [{"name": "Value", "type": "ShaderNodeValue"}]}),
        )
        .expect("timed nodegraph.apply");
    }
    let apply_ms = t.elapsed().as_secs_f64() * 1000.0 / 10.0;

    eprintln!(
        "RS07 timings: material.list {list_ms:.3} ms/call, nodegraph.inspect(7-node SurfaceMat) {inspect_ms:.3} ms/call, nodegraph.apply(patch 1 node) {apply_ms:.3} ms/call"
    );
}

fn assert_evaluated_conversion(inspected: &Value) {
    let evaluated = &inspected["evaluated"];
    assert!(
        evaluated.is_object(),
        "evaluated geometry missing: {evaluated}"
    );
}

#[test]
fn rs07_handlers_registered() {
    let reg = HandlerRegistry::new();
    let names = reg.names();
    for expected in [
        "material.create",
        "material.assign",
        "material.list",
        "nodegraph.inspect",
        "nodegraph.apply",
        "geonodes.apply",
        "geonodes.inspect",
        "compositor.configure",
        "compositor.apply",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing handler {expected}"
        );
    }
}
