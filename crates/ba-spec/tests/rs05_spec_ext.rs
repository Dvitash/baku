//! RS-05 acceptance tests: agent-first specs for rig, animation, render, bake,
//! compositor, asset, schema oracle, embedded Python, add-ons and escape hatches.
//!
//! The tests are pure (no Blender init): they validate registry coverage, schema
//! strictness, example validity, agent-facing documentation and v2-specific semantics
//! such as render preview modes and uncapped Python timeouts.

use ba_spec::schema::CommandSpec;
use ba_spec::{SpecRegistry, validate_params};
use serde_json::Value;

/// (command, category, mutating, returns_image) for every RS-05 command.
const EXPECTED: &[(&str, &str, bool, bool)] = &[
    ("rig.define_controls", "rig", true, false),
    ("rig.drive", "rig", true, false),
    ("rig.undrive", "rig", true, false),
    ("anim.keyframe", "animation", true, false),
    ("anim.fmodifier", "animation", true, false),
    ("anim.pose_eval", "animation", false, false),
    ("render.configure", "render", true, false),
    ("render.preview", "render", false, true),
    ("render.frame", "render", false, true),
    ("render.contact_sheet", "render", false, true),
    ("render.sequence", "render", false, false),
    ("bake.physics", "bake", true, false),
    ("bake.clear", "bake", true, false),
    ("compositor.configure", "compositor", true, false),
    ("compositor.apply", "compositor", true, false),
    ("asset.import", "asset", true, false),
    ("asset.export", "asset", false, false),
    ("schema.search", "schema", false, false),
    ("schema.describe", "schema", false, false),
    ("python.exec", "python", true, false),
    ("python.run_file", "python", true, false),
    ("addon.list", "addon", false, false),
    ("addon.enable", "addon", true, false),
    ("addon.disable", "addon", true, false),
    ("addon.install", "addon", true, false),
    ("rna.get", "escape", false, false),
    ("rna.set", "escape", true, false),
    ("ops.call", "escape", true, false),
];

fn rs05_specs() -> Vec<CommandSpec> {
    let names: Vec<&str> = EXPECTED.iter().map(|e| e.0).collect();
    let registry = SpecRegistry::load_all();
    names
        .iter()
        .map(|name| {
            registry
                .get(name)
                .unwrap_or_else(|| panic!("missing RS-05 command '{name}'"))
                .clone()
        })
        .collect()
}

fn param_property<'a>(spec: &'a CommandSpec, name: &str) -> &'a Value {
    let schema = &spec.params_schema;
    if let Some(props) = schema.get("properties") {
        return props
            .get(name)
            .unwrap_or_else(|| panic!("{}: missing param '{name}'", spec.name));
    }
    for branch in schema
        .get("anyOf")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("{}: params schema has no properties or anyOf", spec.name))
    {
        if let Some(v) = branch.get("properties").and_then(|p| p.get(name)) {
            return v;
        }
    }
    panic!(
        "{}: missing param '{name}' in every anyOf branch",
        spec.name
    )
}

/// Recursively check that object schemas are strict and complete.
fn assert_schema_quality(spec: &str, node: &Value, path: &str, errors: &mut Vec<String>) {
    if let Some(obj) = node.as_object() {
        let is_object = obj
            .get("type")
            .map(|t| match t {
                Value::String(s) => s == "object",
                Value::Array(types) => types.iter().any(|v| v == "object"),
                _ => false,
            })
            .unwrap_or(false);
        // A root anyOf/oneOf is closed by its branches (checked below); its own
        // properties only list keys every branch shares, such as the job options.
        let branched = obj.contains_key("anyOf") || obj.contains_key("oneOf");
        if is_object && obj.contains_key("properties") && !branched {
            match obj.get("additionalProperties") {
                Some(Value::Bool(false)) => {}
                Some(Value::Bool(true))
                    if ["inputs", "props", "args", "params", "batch", "custom_props"]
                        .iter()
                        .any(|k| path.ends_with(k)) => {}
                Some(Value::Object(_)) => {}
                other => errors.push(format!(
                    "{spec}: {path}: object schema must set additionalProperties=false (got {other:?})"
                )),
            }
            if let (Some(props), Some(required)) = (
                obj.get("properties").and_then(|v| v.as_object()),
                obj.get("required").and_then(|v| v.as_array()),
            ) {
                for r in required {
                    if let Some(name) = r.as_str()
                        && !props.contains_key(name)
                    {
                        errors.push(format!(
                            "{spec}: {path}: required '{name}' missing from properties"
                        ));
                    }
                }
            }
        }
        for (key, child) in obj {
            let child_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            assert_schema_quality(spec, child, &child_path, errors);
        }
    } else if let Some(arr) = node.as_array() {
        for (i, child) in arr.iter().enumerate() {
            assert_schema_quality(spec, child, &format!("{path}[{i}]"), errors);
        }
    }
}

#[test]
fn rs05_registry_covers_all_commands_with_metadata() {
    let registry = SpecRegistry::load_all();
    let mut errors = Vec::new();
    for (name, category, mutating, returns_image) in EXPECTED {
        let Some(spec) = registry.get(name) else {
            errors.push(format!("missing '{name}'"));
            continue;
        };
        if spec.category != *category {
            errors.push(format!(
                "{name}: category '{}' != '{category}'",
                spec.category
            ));
        }
        if spec.mutating != *mutating {
            errors.push(format!("{name}: mutating {} != {mutating}", spec.mutating));
        }
        if spec.returns_image != *returns_image {
            errors.push(format!(
                "{name}: returns_image {} != {returns_image}",
                spec.returns_image
            ));
        }
        if spec.name != *name {
            errors.push(format!("{name}: embedded name '{}'", spec.name));
        }
        if spec.mcp_tool_name() != name.replace('.', "_") {
            errors.push(format!(
                "{name}: unexpected MCP tool name '{}'",
                spec.mcp_tool_name()
            ));
        }
    }
    let rs05_count = registry
        .all()
        .iter()
        .filter(|s| EXPECTED.iter().any(|e| e.0 == s.name))
        .count();
    if rs05_count != EXPECTED.len() {
        errors.push(format!(
            "expected {} RS-05 commands, found {rs05_count}",
            EXPECTED.len()
        ));
    }
    assert!(errors.is_empty(), "registry errors:\n{}", errors.join("\n"));
}

#[test]
fn rs05_specs_are_agent_first() {
    let mut errors = Vec::new();
    for spec in rs05_specs() {
        let name = &spec.name;
        if spec.summary.trim().len() < 30 {
            errors.push(format!("{name}: summary too short"));
        }
        if spec.description.trim().len() < 150 {
            errors.push(format!(
                "{name}: description too short to explain semantics"
            ));
        }
        if !spec.description.contains('.') {
            errors.push(format!("{name}: description should be prose"));
        }
        if spec.when_to_use.trim().len() < 60 {
            errors.push(format!("{name}: when_to_use missing or too short"));
        }
        if !spec.when_to_use.to_lowercase().contains("use") {
            errors.push(format!("{name}: when_to_use should instruct usage"));
        }
        if spec.side_effects.trim().len() < 20 {
            errors.push(format!("{name}: side_effects missing"));
        }
        if spec.cost_hint.trim().len() < 5 {
            errors.push(format!("{name}: cost_hint missing"));
        }
        if spec.examples.is_empty() {
            errors.push(format!("{name}: at least one example required"));
        }
        for (i, example) in spec.examples.iter().enumerate() {
            if example.note.trim().len() < 8 {
                errors.push(format!("{name}: example {i} note too short"));
            }
            if !example.params.is_object() {
                errors.push(format!("{name}: example {i} params must be an object"));
            }
        }
        if spec.params_schema.get("type").and_then(|v| v.as_str()) != Some("object")
            && spec.params_schema.get("anyOf").is_none()
        {
            errors.push(format!(
                "{name}: params_schema must be an object schema or anyOf"
            ));
        }
        if spec.result_schema.get("type").and_then(|v| v.as_str()) != Some("object") {
            errors.push(format!("{name}: result_schema must be an object schema"));
        }
        // Agent-first commands must explicitly rule out alternatives.
        if !(spec.when_to_use.contains("Use ")
            || spec.when_to_use.contains("Prefer ")
            || spec.when_to_use.contains("prefer "))
        {
            errors.push(format!(
                "{name}: when_to_use should compare against alternatives"
            ));
        }
    }
    assert!(
        errors.is_empty(),
        "documentation errors:\n{}",
        errors.join("\n")
    );
}

#[test]
fn rs05_examples_validate_against_params_schemas() {
    let mut errors = Vec::new();
    for spec in rs05_specs() {
        for (i, example) in spec.examples.iter().enumerate() {
            let errs = validate_params(&example.params, &spec.params_schema);
            for e in errs {
                errors.push(format!("{} example {i}: {e}", spec.name));
            }
        }
    }
    assert!(
        errors.is_empty(),
        "example validation errors:\n{}",
        errors.join("\n")
    );
}

#[test]
fn rs05_schemas_are_strict_and_required_fields_exist() {
    let mut errors = Vec::new();
    for spec in rs05_specs() {
        assert_schema_quality(&spec.name, &spec.params_schema, "params", &mut errors);
        assert_schema_quality(&spec.name, &spec.result_schema, "result", &mut errors);
    }
    assert!(
        errors.is_empty(),
        "schema quality errors:\n{}",
        errors.join("\n")
    );
}

#[test]
fn rs05_render_preview_semantics() {
    let registry = SpecRegistry::load_all();
    let preview = registry.get("render.preview").expect("render.preview");
    let mode = param_property(preview, "preview_mode");
    assert_eq!(
        mode.get("enum"),
        Some(&serde_json::json!([
            "workbench",
            "eevee_fast",
            "eevee_full"
        ])),
        "preview_mode must expose the three documented modes"
    );
    assert_eq!(mode.get("default"), Some(&serde_json::json!("eevee_fast")));
    let mode_doc = mode.get("description").and_then(|v| v.as_str()).unwrap();
    for needle in [
        "workbench",
        "eevee_fast",
        "eevee_full",
        "simplify",
        "recompile",
    ] {
        assert!(
            mode_doc.contains(needle),
            "preview_mode description missing '{needle}'"
        );
    }
    let thumb = param_property(preview, "inline_thumbnail");
    assert_eq!(thumb.get("type"), Some(&serde_json::json!("boolean")));
    let result_props = preview.result_schema.get("properties").unwrap();
    for required in [
        "thumbnail_base64",
        "thumbnail_width",
        "thumbnail_height",
        "preview_mode",
    ] {
        assert!(
            result_props.get(required).is_some(),
            "preview result missing '{required}'"
        );
    }
    // Contact sheet offers the same preview strategies plus "scene" (its default: the
    // scene's own engine and settings), and the inline thumbnail contract.
    let sheet = registry
        .get("render.contact_sheet")
        .expect("render.contact_sheet");
    let sheet_mode = param_property(sheet, "preview_mode");
    assert_eq!(sheet_mode["default"], "scene");
    let mut sheet_modes = sheet_mode["enum"].as_array().unwrap().clone();
    assert_eq!(sheet_modes.remove(0), "scene");
    assert_eq!(Some(&serde_json::json!(sheet_modes)), mode.get("enum"));
    assert!(
        sheet.result_schema["properties"]
            .get("thumbnail_base64")
            .is_some()
    );
    // Variant grids: per-tile labels, marker-named labels and a title header.
    assert_eq!(param_property(sheet, "labels")["type"], "array");
    assert_eq!(param_property(sheet, "labels")["items"]["type"], "string");
    assert_eq!(
        param_property(sheet, "labels_from_markers")["type"],
        "boolean"
    );
    assert_eq!(param_property(sheet, "title")["type"], "string");
    assert!(sheet.result_schema["properties"].get("labels").is_some());
    // Production stills and previews are image-returning; sequences are not.
    assert!(preview.returns_image);
    assert!(registry.get("render.frame").unwrap().returns_image);
    assert!(sheet.returns_image);
    assert!(!registry.get("render.sequence").unwrap().returns_image);
}

#[test]
fn rs05_configure_covers_workbench_and_cycles_devices() {
    let registry = SpecRegistry::load_all();
    let configure = registry.get("render.configure").expect("render.configure");
    let engine = param_property(configure, "engine");
    assert_eq!(
        engine.get("enum"),
        Some(&serde_json::json!([
            "BLENDER_EEVEE",
            "BLENDER_WORKBENCH",
            "CYCLES"
        ]))
    );
    let device = param_property(configure, "cycles_device");
    assert_eq!(
        device.get("enum"),
        Some(&serde_json::json!([
            "AUTO", "CPU", "CUDA", "OPTIX", "HIP", "METAL", "ONEAPI"
        ]))
    );
}

#[test]
fn rs05_python_timeout_is_not_capped_at_60_seconds() {
    let registry = SpecRegistry::load_all();
    for name in ["python.exec", "python.run_file"] {
        let spec = registry.get(name).expect(name);
        let timeout = param_property(spec, "timeout_ms");
        let maximum = timeout.get("maximum").and_then(|v| v.as_u64()).unwrap();
        assert!(
            maximum >= 3_600_000,
            "{name}: timeout max {maximum} ms is too small; long scripts must be possible"
        );
        assert_eq!(timeout.get("minimum"), Some(&serde_json::json!(1)));
        let doc = spec.description.to_lowercase();
        assert!(
            doc.contains("no 60 s cap"),
            "{name}: must document the missing 60 s cap"
        );
        assert!(
            doc.contains("embedded"),
            "{name}: must explain the embedded interpreter"
        );
    }
}

#[test]
fn rs05_rig_driver_guard_is_documented() {
    let registry = SpecRegistry::load_all();
    let drive = registry.get("rig.drive").expect("rig.drive");
    let allow = param_property(drive, "allow_python_expr");
    assert_eq!(allow.get("type"), Some(&serde_json::json!("boolean")));
    assert_eq!(allow.get("default"), Some(&serde_json::json!(false)));
    let description = drive.description.to_lowercase();
    assert!(description.contains("driver_unsafe"));
    assert!(description.contains("is_simple_expression"));
    let undrive = registry.get("rig.undrive").expect("rig.undrive");
    assert!(param_property(undrive, "all").get("type").is_some());
}

#[test]
fn rs05_keyframe_supports_single_and_batch_shapes() {
    let registry = SpecRegistry::load_all();
    let keyframe = registry.get("anim.keyframe").expect("anim.keyframe");
    let branches = keyframe
        .params_schema
        .get("anyOf")
        .and_then(|v| v.as_array())
        .expect("anim.keyframe needs anyOf single/batch variants");
    assert_eq!(branches.len(), 2);
    assert!(branches[0]["properties"].get("object").is_some());
    assert!(branches[1]["properties"].get("batch").is_some());
    for branch in branches {
        assert_eq!(
            branch.get("additionalProperties"),
            Some(&serde_json::json!(false))
        );
        assert!(branch["properties"].get("frame_step").is_some());
        assert_eq!(branch["properties"]["stepped_on_2s"]["deprecated"], true);
    }
}

#[test]
fn rs05_asset_import_export_formats_match_contract() {
    let registry = SpecRegistry::load_all();
    let import = registry.get("asset.import").expect("asset.import");
    let export = registry.get("asset.export").expect("asset.export");
    let formats = [
        "AUTO", "GLTF", "USD", "ALEMBIC", "OBJ", "STL", "FBX", "BLEND",
    ];
    for spec in [import, export] {
        let format = param_property(spec, "format");
        let listed = format
            .get("enum")
            .and_then(|v| v.as_array())
            .expect("format enum");
        let listed: Vec<&str> = listed.iter().filter_map(|v| v.as_str()).collect();
        for f in formats {
            assert!(listed.contains(&f), "{}: missing format {f}", spec.name);
        }
        assert_eq!(format.get("default"), Some(&serde_json::json!("AUTO")));
    }
    assert!(param_property(import, "path").get("minLength").is_some());
    assert_eq!(
        param_property(export, "apply_modifiers").get("type"),
        Some(&serde_json::json!("boolean"))
    );
}

#[test]
fn rs05_addon_install_requires_a_source() {
    let registry = SpecRegistry::load_all();
    let install = registry.get("addon.install").expect("addon.install");
    let any_of = install
        .params_schema
        .get("anyOf")
        .and_then(|v| v.as_array())
        .expect("addon.install must require path or package");
    assert_eq!(any_of.len(), 2);
    assert_eq!(
        any_of[0].get("required"),
        Some(&serde_json::json!(["path"]))
    );
    assert_eq!(
        any_of[1].get("required"),
        Some(&serde_json::json!(["package"]))
    );
    assert_eq!(
        install.params_schema.get("additionalProperties"),
        Some(&serde_json::json!(false))
    );
}

#[test]
fn rs05_unknown_params_and_missing_required_are_rejected() {
    let registry = SpecRegistry::load_all();
    let preview = registry.get("render.preview").expect("render.preview");
    let errs = validate_params(&serde_json::json!({"bogus": 1}), &preview.params_schema);
    assert!(
        errs.iter().any(|e| e.contains("unexpected parameter")),
        "unknown render.preview param must be rejected: {errs:?}"
    );
    let inspect = registry
        .get("scene.object_inspect")
        .expect("scene.object_inspect");
    let errs = validate_params(&serde_json::json!({"frame": 1}), &inspect.params_schema);
    assert!(
        errs.iter()
            .any(|e| e.contains("missing required parameter") && e.contains("name")),
        "scene.object_inspect without name must fail: {errs:?}"
    );
    let pose = registry.get("anim.pose_eval").expect("anim.pose_eval");
    let errs = validate_params(
        &serde_json::json!({"objects": ["Cube"]}),
        &pose.params_schema,
    );
    assert!(errs.is_empty(), "anim.pose_eval defaults frame: {errs:?}");
    let export = registry.get("asset.export").expect("asset.export");
    let errs = validate_params(&serde_json::json!({}), &export.params_schema);
    assert!(
        errs.iter().any(|e| e.contains("path")),
        "asset.export needs path"
    );
}

#[test]
fn rs05_names_are_unique_across_registry() {
    let registry = SpecRegistry::load_all();
    let names = registry.names();
    let unique: std::collections::BTreeSet<&String> = names.iter().collect();
    assert_eq!(
        unique.len(),
        names.len(),
        "duplicate command names in registry"
    );
    let mcp: std::collections::BTreeSet<String> =
        registry.all().iter().map(|s| s.mcp_tool_name()).collect();
    assert_eq!(
        mcp.len(),
        names.len(),
        "duplicate MCP tool names in registry"
    );
}

#[test]
fn rs05_specs_serialize_round_trip() {
    for spec in rs05_specs() {
        let json = serde_json::to_string(&spec).expect("serialize");
        let decoded: CommandSpec = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded.name, spec.name);
        assert_eq!(decoded.params_schema, spec.params_schema);
        assert_eq!(decoded.result_schema, spec.result_schema);
        assert_eq!(decoded.examples.len(), spec.examples.len());
        assert_eq!(decoded.mutating, spec.mutating);
        assert_eq!(decoded.returns_image, spec.returns_image);
    }
}

#[test]
fn rs05_escape_and_python_commands_are_the_documented_hatches() {
    let registry = SpecRegistry::load_all();
    // v2 names: python.exec / python.run_file, not the old script.exec.
    assert!(registry.get("python.exec").is_some());
    assert!(registry.get("python.run_file").is_some());
    assert!(
        registry.get("script.exec").is_none(),
        "python.exec supersedes script.exec"
    );
    for name in [
        "python.exec",
        "python.run_file",
        "rna.get",
        "rna.set",
        "ops.call",
    ] {
        let spec = registry.get(name).expect(name);
        assert!(
            spec.description.to_lowercase().contains("escape")
                || spec.when_to_use.to_lowercase().contains("escape"),
            "{name}: must present itself as an escape hatch"
        );
    }
    let ops = registry.get("ops.call").expect("ops.call");
    assert!(
        param_property(ops, "context_override")
            .get("properties")
            .is_some()
    );
    assert!(param_property(ops, "args").get("type").is_some());
}
