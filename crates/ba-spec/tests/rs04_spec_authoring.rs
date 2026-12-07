//! RS-04 acceptance tests: agent-first specs for objects, mesh, materials, node graphs,
//! modifiers, geometry nodes, constraints, cameras, lights and worlds.
//!
//! These tests validate the specification layer only (no Blender process): schema shape,
//! required agent-facing metadata, example validity and the interface contract that the
//! command handlers and docs/MCP generators rely on.

use ba_spec::schema::CommandSpec;
use ba_spec::specs;
use ba_spec::{SpecRegistry, validate_params};
use serde_json::{Map, Value};

fn owned_specs() -> Vec<CommandSpec> {
    let mut out = Vec::new();
    out.extend(specs::objects::specs());
    out.extend(specs::mesh::specs());
    out.extend(specs::material::specs());
    out.extend(specs::nodegraph::specs());
    out.extend(specs::modifier::specs());
    out.extend(specs::geonodes::specs());
    out.extend(specs::constraint::specs());
    out.extend(specs::camera_light_world::specs());
    out
}

fn spec(name: &str) -> CommandSpec {
    owned_specs()
        .into_iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("missing spec {}", name))
}

fn props(spec: &CommandSpec) -> &Map<String, Value> {
    spec.params_schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("params_schema.properties must be an object")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("expected a JSON array")
        .iter()
        .map(|v| v.as_str().expect("expected a string").to_string())
        .collect()
}

fn enum_values(schema: &Value) -> Vec<String> {
    strings(&schema["enum"])
}

#[test]
fn spec_set_is_complete_and_categorised() {
    let specs = owned_specs();
    let mut names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    names.sort_unstable();

    let expected = [
        "camera.configure",
        "constraint.add",
        "constraint.remove",
        "constraint.set",
        "geonodes.apply",
        "geonodes.inspect",
        "light.configure",
        "material.assign",
        "material.create",
        "material.list",
        "mesh.bmesh_ops",
        "mesh.from_data",
        "mesh.vertex_groups",
        "modifier.add",
        "modifier.apply",
        "modifier.remove",
        "modifier.set",
        "nodegraph.apply",
        "nodegraph.inspect",
        "object.create",
        "object.delete",
        "object.duplicate",
        "object.join",
        "object.set",
        "object.transform",
        "world.configure",
    ];
    assert_eq!(names, expected, "RS-04 owns exactly 26 commands");
    assert_eq!(specs.len(), 26);

    for (name, category) in [
        ("object.create", "object"),
        ("object.transform", "object"),
        ("object.set", "object"),
        ("object.delete", "object"),
        ("object.duplicate", "object"),
        ("object.join", "object"),
        ("mesh.bmesh_ops", "mesh"),
        ("mesh.from_data", "mesh"),
        ("material.create", "material"),
        ("material.assign", "material"),
        ("material.list", "material"),
        ("nodegraph.inspect", "nodegraph"),
        ("nodegraph.apply", "nodegraph"),
        ("modifier.add", "modifier"),
        ("modifier.set", "modifier"),
        ("modifier.remove", "modifier"),
        ("modifier.apply", "modifier"),
        ("geonodes.apply", "geonodes"),
        ("geonodes.inspect", "geonodes"),
        ("constraint.add", "constraint"),
        ("constraint.set", "constraint"),
        ("constraint.remove", "constraint"),
        ("camera.configure", "camera"),
        ("light.configure", "light"),
        ("world.configure", "world"),
    ] {
        let s = specs.iter().find(|s| s.name == name).expect("spec present");
        assert_eq!(s.category, category, "category for {}", name);
        assert_eq!(
            s.mutating,
            !matches!(
                name,
                "material.list" | "nodegraph.inspect" | "geonodes.inspect"
            )
        );
        assert!(!s.returns_image, "{} does not return images", name);
    }
}

#[test]
fn every_spec_is_agent_first() {
    for s in owned_specs() {
        let name = &s.name;
        assert!(s.name.contains('.'), "{}: command names are dotted", name);
        assert_eq!(
            s.mcp_tool_name(),
            s.name.replace('.', "_"),
            "{}: MCP name",
            name
        );
        assert!(
            !s.mcp_tool_name().contains('.'),
            "{}: MCP name has no dots",
            name
        );

        assert!(s.summary.len() >= 25, "{}: summary is too short", name);
        assert!(
            s.description.len() >= 150,
            "{}: description is not agent-first",
            name
        );
        assert!(
            s.when_to_use.len() >= 60,
            "{}: when_to_use must compare alternatives",
            name
        );
        assert!(
            s.side_effects.len() >= 20,
            "{}: side_effects must be explicit",
            name
        );
        assert!(
            s.cost_hint.len() >= 6,
            "{}: cost_hint must set expectations",
            name
        );
        assert!(
            !s.examples.is_empty(),
            "{}: needs at least one example",
            name
        );
        for example in &s.examples {
            assert!(
                !example.note.trim().is_empty(),
                "{}: example note is empty",
                name
            );
            assert!(
                example.params.is_object(),
                "{}: example params must be an object",
                name
            );
        }

        assert_eq!(s.params_schema["type"], "object", "{}: params object", name);
        assert_eq!(
            s.params_schema["additionalProperties"],
            Value::Bool(false),
            "{}: unknown params must be rejected",
            name
        );
        let properties = props(&s);
        for (key, schema) in properties {
            assert!(
                schema
                    .get("description")
                    .and_then(Value::as_str)
                    .is_some_and(|d| !d.trim().is_empty()),
                "{}: parameter '{}' lacks a description",
                name,
                key
            );
        }
        if let Some(required) = s.params_schema.get("required") {
            for key in strings(required) {
                assert!(
                    properties.contains_key(&key),
                    "{}: required '{}' is not declared",
                    name,
                    key
                );
            }
        }

        assert_eq!(s.result_schema["type"], "object", "{}: result object", name);
        assert!(
            s.result_schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| !p.is_empty()),
            "{}: result schema needs properties",
            name
        );
    }
}

#[test]
fn examples_validate_against_their_own_schema() {
    for s in owned_specs() {
        for (index, example) in s.examples.iter().enumerate() {
            let errors = validate_params(&example.params, &s.params_schema);
            assert!(
                errors.is_empty(),
                "{}: example {} rejected: {:?}",
                s.name,
                index,
                errors
            );
        }
    }
}

#[test]
fn missing_required_and_unknown_params_are_rejected() {
    for (name, bad) in [
        ("object.create", serde_json::json!({})),
        ("object.transform", serde_json::json!({"delta": true})),
        ("object.delete", serde_json::json!({"deleted": true})),
        ("object.join", serde_json::json!({"name": "Body"})),
        ("mesh.bmesh_ops", serde_json::json!({"object": "Cube"})),
        ("mesh.from_data", serde_json::json!({"name": "Empty"})),
        ("material.create", serde_json::json!({})),
        ("material.assign", serde_json::json!({"material": "Matte"})),
        ("nodegraph.inspect", serde_json::json!({})),
        (
            "nodegraph.apply",
            serde_json::json!({"target": "SurfaceMat"}),
        ),
        ("modifier.add", serde_json::json!({"object": "Cube"})),
        ("modifier.apply", serde_json::json!({"name": "Bevel"})),
        ("geonodes.apply", serde_json::json!({})),
        ("geonodes.inspect", serde_json::json!({})),
        ("constraint.add", serde_json::json!({"object": "Rig"})),
        ("constraint.set", serde_json::json!({"object": "Rig"})),
        ("camera.configure", serde_json::json!({"lens_mm": 50})),
        ("light.configure", serde_json::json!({"watts": 500})),
        (
            "world.configure",
            serde_json::json!({"environment": "x.hdr"}),
        ),
    ] {
        let s = spec(name);
        let errors = validate_params(&bad, &s.params_schema);
        assert!(!errors.is_empty(), "{}: should reject {:?}", name, bad);
    }
}

#[test]
fn object_contracts_are_stable() {
    let create = spec("object.create");
    let p = props(&create);
    assert_eq!(
        enum_values(&p["type"]),
        vec![
            "cube",
            "ico_sphere",
            "uv_sphere",
            "cylinder",
            "cone",
            "torus",
            "plane",
            "grid",
            "monkey",
            "empty",
            "camera",
            "light",
            "curve",
            "text",
            "mesh",
            "armature"
        ]
    );
    assert!(p["params"]["properties"]["light_type"]["enum"].is_array());
    assert_eq!(p["params"]["properties"]["subdivisions"]["maximum"], 6);
    assert_eq!(
        create.params_schema["required"],
        serde_json::json!(["type"])
    );

    let transform = spec("object.transform");
    assert_eq!(
        enum_values(&props(&transform)["track_axis"]),
        vec!["-Z", "Z", "-Y", "Y", "-X", "X"]
    );
    assert_eq!(
        enum_values(&props(&transform)["up_axis"]),
        vec!["Y", "Z", "X"]
    );
    assert_eq!(
        transform.result_schema["required"],
        serde_json::json!([
            "name",
            "type",
            "location",
            "rotation_euler",
            "scale",
            "applied"
        ])
    );

    let set = spec("object.set");
    assert_eq!(
        props(&set)["parent"]["type"],
        serde_json::json!(["string", "null"])
    );

    let duplicate = spec("object.duplicate");
    assert!(props(&duplicate).contains_key("linked"));
    assert!(props(&duplicate).contains_key("offset"));

    let join = spec("object.join");
    assert_eq!(
        join.params_schema["required"],
        serde_json::json!(["name", "objects"])
    );
    assert_eq!(props(&join)["objects"]["minItems"], 1);
}

#[test]
fn mesh_bmesh_pipeline_contract_is_stable() {
    let s = spec("mesh.bmesh_ops");
    let ops = &props(&s)["ops"];
    let variants = ops["items"]["oneOf"].as_array().expect("oneOf variants");
    let mut names = Vec::new();
    for variant in variants {
        let properties = variant["properties"]
            .as_object()
            .expect("variant properties");
        let op = &properties["op"]["enum"][0];
        assert!(
            !properties.contains_key("type"),
            "'type' is a deprecated name for op"
        );
        assert_eq!(variant["additionalProperties"], Value::Bool(false));
        assert!(properties.contains_key("selection"));
        names.push(op.as_str().unwrap().to_string());
    }
    names.sort();
    assert_eq!(
        names,
        vec![
            "bevel",
            "extrude",
            "gaussian_deform",
            "inset",
            "merge_by_distance",
            "noise_displace",
            "recalc_normals",
            "scale_verts",
            "set_smooth_shading",
            "smooth",
            "subdivide",
            "transform",
            "triangulate"
        ]
    );

    let from_data = spec("mesh.from_data");
    assert_eq!(props(&from_data)["vertices"]["minItems"], 1);
    assert_eq!(
        from_data.params_schema["required"],
        serde_json::json!(["vertices"])
    );
}

#[test]
fn material_contracts_are_stable() {
    let create = spec("material.create");
    let p = props(&create);
    assert_eq!(p["roughness"]["minimum"], 0.0);
    assert_eq!(p["roughness"]["maximum"], 1.0);
    assert!(p["base_color"]["anyOf"].is_array());
    assert_eq!(
        create.params_schema["additionalProperties"], false,
        "unknown material.create parameters get the generic validation error"
    );
    assert!(p.contains_key("objects"));
    assert!(
        create.result_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "objects")
    );

    let assign = spec("material.assign");
    assert_eq!(
        assign.params_schema["required"],
        serde_json::json!(["material", "object"])
    );
    assert_eq!(props(&assign)["slot_index"]["maximum"], 127);

    let list = spec("material.list");
    assert!(!list.mutating);
    assert_eq!(list.params_schema["required"], Value::Null);
}

#[test]
fn nodegraph_contracts_are_stable() {
    let inspect = spec("nodegraph.inspect");
    assert_eq!(
        enum_values(&props(&inspect)["target_type"]),
        vec![
            "material",
            "world",
            "node_group",
            "compositor",
            "geometry_nodes"
        ]
    );
    assert_eq!(
        inspect.params_schema["required"],
        serde_json::json!(["target_type"])
    );

    let apply = spec("nodegraph.apply");
    assert_eq!(
        enum_values(&props(&apply)["mode"]),
        vec!["replace", "patch"]
    );
    assert_eq!(props(&apply)["nodes"]["items"]["type"], "object");
    assert_eq!(
        props(&apply)["links"]["items"]["additionalProperties"],
        Value::Bool(false)
    );
    assert!(props(&apply).contains_key("interface"));
}

#[test]
fn modifier_contracts_are_stable() {
    let add = spec("modifier.add");
    assert_eq!(props(&add)["show_viewport"]["default"], true);
    assert_eq!(props(&add)["show_render"]["default"], true);
    assert_eq!(
        enum_values(&props(&add)["texture"]["properties"]["type"]),
        vec!["CLOUDS", "VORONOI", "MARBLE", "STUCCI", "WOOD"]
    );

    let set = spec("modifier.set");
    assert!(!props(&set).contains_key("previous_index"));
    assert!(
        set.result_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "previous_index")
    );

    let apply = spec("modifier.apply");
    assert_eq!(props(&apply)["all"]["default"], false);
    assert_eq!(
        apply.params_schema["required"],
        serde_json::json!(["object"])
    );

    let remove = spec("modifier.remove");
    assert_eq!(
        remove.params_schema["required"],
        serde_json::json!(["object", "name"])
    );
}

#[test]
fn geonodes_and_constraint_contracts_are_stable() {
    let apply = spec("geonodes.apply");
    assert_eq!(
        apply.params_schema["required"],
        serde_json::json!(["object"])
    );
    assert_eq!(props(&apply)["input_values"]["additionalProperties"], true);
    assert!(props(&apply)["interface_inputs"]["items"]["properties"]["default"].is_object());

    let inspect = spec("geonodes.inspect");
    assert_eq!(props(&inspect)["evaluate"]["type"], "boolean");
    assert!(!inspect.mutating);

    for name in ["constraint.add", "constraint.set"] {
        let s = spec(name);
        assert!(
            s.result_schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "evaluated")
        );
        assert_eq!(
            props(&s)["influence"]["maximum"],
            1.0,
            "{}: influence is 0..1",
            name
        );
    }
    assert_eq!(
        props(&spec("constraint.add"))["target"]["type"],
        serde_json::json!(["string", "null"])
    );
}

#[test]
fn camera_light_world_contracts_are_stable() {
    let camera = spec("camera.configure");
    assert_eq!(enum_values(&props(&camera)["type"]), vec!["PERSP", "ORTHO"]);
    assert_eq!(
        props(&camera)["dof"]["properties"]["focus_object"]["type"],
        serde_json::json!(["string", "null"])
    );
    assert_eq!(
        props(&camera)["dof"]["additionalProperties"],
        Value::Bool(false)
    );

    let light = spec("light.configure");
    assert_eq!(
        enum_values(&props(&light)["light_type"]),
        vec!["POINT", "SUN", "SPOT", "AREA"]
    );
    assert_eq!(props(&light)["spot_size_degrees"]["maximum"], 180.0);

    let world = spec("world.configure");
    assert!(props(&world)["hdri_rotation_degrees"]["anyOf"].is_array());
    assert!(world.result_schema["properties"]["hdri"]["anyOf"].is_array());
}

#[test]
fn registry_exposes_every_owned_spec_once() {
    let registry = SpecRegistry::load_all();
    let mut mcp_names = Vec::new();
    for s in owned_specs() {
        assert_eq!(
            registry.get(&s.name).map(|r| r.name.as_str()),
            Some(s.name.as_str()),
            "{} is registered",
            s.name
        );
        assert_eq!(
            registry
                .get_by_mcp_name(&s.mcp_tool_name())
                .map(|r| r.name.as_str()),
            Some(s.name.as_str()),
            "{} resolves by MCP name",
            s.name
        );
        mcp_names.push(s.mcp_tool_name());
    }
    mcp_names.sort();
    let before = mcp_names.len();
    mcp_names.dedup();
    assert_eq!(before, mcp_names.len(), "MCP tool names must be unique");

    assert_eq!(
        registry.search("bmesh").first().unwrap().name,
        "mesh.bmesh_ops"
    );
    assert!(
        registry
            .search("hdri")
            .iter()
            .any(|s| s.name == "world.configure")
    );
    assert_eq!(registry.by_category()["constraint"].len(), 3);
}
