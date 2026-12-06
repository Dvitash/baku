//! RS-10 integration tests: RAM-backed snapshots, undo, branches and the rich
//! scene-state diff (transforms, custom properties, driver expressions,
//! 5.x layered-action keyframes/fcurves and material node graphs).
//!
//! Blender may only be initialized once per OS process, so every sub-case runs
//! inside this one test against the same engine, using file_reset/file_open to
//! move between scenes.

use ba_commands::handlers::snapshot as snap;
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::ErrorCode;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

/// The changed fields of `name` in a snapshot.diff modified list.
fn changes<'a>(rows: &'a Value, name: &str) -> &'a serde_json::Map<String, Value> {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not modified: {rows}"))["changes"]
        .as_object()
        .unwrap()
}

/// The head of branch `name` in snapshot.list / snapshot.branch rows, None when absent.
fn head(rows: &Value, name: &str) -> Option<Value> {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .map(|row| row["head"].clone())
}

fn num_array(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default()
}

fn assert_vec3(value: &Value, expected: [f64; 3]) {
    let got = num_array(value);
    assert_eq!(got.len(), 3, "expected 3 numbers, got {:?}", value);
    for (i, (g, e)) in got.iter().zip(expected).enumerate() {
        assert!(
            (g - e).abs() < 1e-5,
            "component {}: expected {}, got {} (full {:?})",
            i,
            e,
            g,
            value
        );
    }
}

/// Python fixture: a neutral 122-object scene saved to `path` (119 boxes over 58 two-node
/// materials, the first named 'ash' with its BSDF node named 'Group'; an empty 'Controls' with
/// custom property blink = 0.25; an empty 'DriverHost' with a simple-expression location driver;
/// a camera).
fn big_scene_script(path: &Path) -> String {
    format!(
        r#"import bpy
for ob in list(bpy.data.objects):
    bpy.data.objects.remove(ob)
scene = bpy.context.scene
mats = []
for i in range(58):
    mat = bpy.data.materials.new('ash' if i == 0 else 'mat%02d' % i)
    mat.use_nodes = True
    tree = mat.node_tree
    tree.nodes.clear()
    bsdf = tree.nodes.new('ShaderNodeBsdfPrincipled')
    bsdf.name = 'Group'
    out = tree.nodes.new('ShaderNodeOutputMaterial')
    tree.links.new(bsdf.outputs[0], out.inputs[0])
    mats.append(mat)
verts = [(x, y, z) for x in (-0.5, 0.5) for y in (-0.5, 0.5) for z in (-0.5, 0.5)]
faces = [(0, 1, 3, 2), (4, 6, 7, 5), (0, 4, 5, 1), (2, 3, 7, 6), (0, 2, 6, 4), (1, 5, 7, 3)]
for i in range(119):
    me = bpy.data.meshes.new('Box%03d' % i)
    me.from_pydata(verts, [], faces)
    me.materials.append(mats[i % 58])
    ob = bpy.data.objects.new('Box%03d' % i, me)
    ob.location = ((i % 11) * 2.5, (i // 11) * 2.5, 0.0)
    scene.collection.objects.link(ob)
controls = bpy.data.objects.new('Controls', None)
controls['blink'] = 0.25
scene.collection.objects.link(controls)
host = bpy.data.objects.new('DriverHost', None)
scene.collection.objects.link(host)
fc = host.driver_add('location', 0)
fc.driver.type = 'SCRIPTED'
fc.driver.expression = 'floor((frame-1)/2)*1.37'
cam = bpy.data.objects.new('Camera', bpy.data.cameras.new('Camera'))
scene.collection.objects.link(cam)
scene.camera = cam
bpy.ops.wm.save_as_mainfile(filepath={path:?}, copy=True)
"#,
        path = path.to_string_lossy()
    )
}

fn assert_clean(diff: &Value, objects: u64) {
    assert_eq!(
        diff["added"],
        json!([]),
        "unexpected added: {}",
        diff["added"]
    );
    assert_eq!(
        diff["removed"],
        json!([]),
        "unexpected removed: {}",
        diff["removed"]
    );
    assert_eq!(
        diff["modified"],
        json!([]),
        "unexpected modifications: {}",
        diff["modified"]
    );
    assert_eq!(diff["unchanged"], json!(objects));
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[test]
fn rs10_snapshots_and_rich_diff() {
    let engine = BlenderEngine::init_default(false).expect("ba_init failed");
    let mut state = SessionState::new("test-rs10");

    // The snapshot handlers are registered even though the CommandSpecs are
    // owned by RS-03 (dispatch needs both).
    let registry = HandlerRegistry::new();
    for name in [
        "snapshot.save",
        "snapshot.restore",
        "snapshot.list",
        "snapshot.branch",
        "snapshot.diff",
    ] {
        assert!(
            registry.names().iter().any(|n| n == name),
            "{} handler not registered",
            name
        );
    }

    // ------------------------------------------------------------------
    // 1. Toy scene: save, transform/custom-prop/object diff, restore, undo
    // ------------------------------------------------------------------
    engine.file_reset(320, 180, 4, 24).unwrap();
    engine.object_create("EMPTY", "Alpha").unwrap();
    engine.object_create("EMPTY", "Beta").unwrap();
    engine
        .object_transform("Alpha", Some([1.0, 2.0, 3.0]), None, None, false)
        .unwrap();
    engine
        .custom_prop_set_f64("Alpha", "jaw_open", 0.25)
        .unwrap();

    let base = snap::save(
        &engine,
        &mut state,
        &json!({"name": "base", "note": "clean blockout"}),
    )
    .unwrap();
    assert_eq!(base["name"], "base");
    assert_eq!(base["branch"], "main");
    assert_eq!(base["parent"], Value::Null);
    assert_eq!(base["object_count"], 2);
    assert!(base["bytes"].as_u64().unwrap() > 1000);
    assert_eq!(file_name(base["path"].as_str().unwrap()), "base.blend");
    assert!(
        base["path"]
            .as_str()
            .unwrap()
            .starts_with(ba_protocol::shm_base_dir().to_str().unwrap())
    );
    let created = base["created_at"].as_str().unwrap();
    assert!(
        created.contains('T') && created.ends_with('Z'),
        "created_at={created}"
    );

    let clean = snap::diff(&engine, &state, &json!({})).unwrap();
    assert_eq!(clean["snapshot"], "base");
    assert_eq!(clean["branch"], "main");
    assert_clean(&clean, 2);
    assert_eq!(clean["materials"]["modified"], json!([]));

    engine
        .object_transform("Alpha", Some([4.0, 5.0, 6.0]), None, None, false)
        .unwrap();
    engine
        .custom_prop_set_f64("Alpha", "jaw_open", 0.75)
        .unwrap();
    engine.object_delete("Beta", true).unwrap();
    engine.object_create("EMPTY", "Gamma").unwrap();

    let second = snap::save(&engine, &mut state, &json!({"name": "second"})).unwrap();
    assert_eq!(second["parent"], "base");
    assert_eq!(second["branch"], "main");

    let diff = snap::diff(&engine, &state, &json!({"name": "base"})).unwrap();
    assert_eq!(diff["added"], json!(["Gamma"]));
    assert_eq!(diff["removed"], json!(["Beta"]));
    assert_eq!(diff["unchanged"], 0);
    let alpha = changes(&diff["modified"], "Alpha");
    assert_vec3(&alpha["location"]["before"], [1.0, 2.0, 3.0]);
    assert_vec3(&alpha["location"]["after"], [4.0, 5.0, 6.0]);
    assert_eq!(alpha["custom_props.jaw_open"]["before"], 0.25);
    assert_eq!(alpha["custom_props.jaw_open"]["after"], 0.75);

    // Diffing against the current snapshot is the default and is clean.
    let current = snap::diff(&engine, &state, &json!({})).unwrap();
    assert_eq!(current["snapshot"], "second");
    assert_clean(&current, 2);

    let listing = snap::list(&engine, &state, &json!({})).unwrap();
    assert_eq!(listing["current_branch"], "main");
    assert_eq!(listing["current_snapshot"], "second");
    assert_eq!(head(&listing["branches"], "main"), Some(json!("second")));
    let names: Vec<&str> = listing["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["base", "second"]);
    assert_eq!(listing["snapshots"][0]["objects"], json!(["Alpha", "Beta"]));
    assert_eq!(listing["snapshots"][0]["note"], "clean blockout");
    assert_eq!(
        listing["snapshots"][1]["objects"],
        json!(["Alpha", "Gamma"])
    );

    // Undo one step restores base and moves the branch head back.
    let undone = snap::restore(&engine, &mut state, &json!({"steps": -1})).unwrap();
    assert_eq!(undone["name"], "base");
    assert_eq!(undone["branch"], "main");
    assert_eq!(undone["object_count"], 2);
    assert!(undone["restore_ms"].as_f64().unwrap() >= 0.0);
    assert!((engine.custom_prop_get_f64("Alpha", "jaw_open").unwrap() - 0.25).abs() < 1e-9);
    assert_vec3(
        &serde_json::from_str::<Value>(
            &engine.rna_get_json("objects[\"Alpha\"].location").unwrap(),
        )
        .unwrap(),
        [1.0, 2.0, 3.0],
    );
    let listing = snap::list(&engine, &state, &json!({})).unwrap();
    assert_eq!(listing["current_snapshot"], "base");
    assert_eq!(head(&listing["branches"], "main"), Some(json!("base")));
    assert_clean(&snap::diff(&engine, &state, &json!({})).unwrap(), 2);

    // base has no parent: another undo is NOT_FOUND.
    let err = snap::restore(&engine, &mut state, &json!({"name": "-1"})).unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    let err = snap::restore(&engine, &mut state, &json!({"steps": -1})).unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    // Unknown snapshot/branch + create-from-missing errors.
    assert_eq!(
        snap::diff(&engine, &state, &json!({"name": "does-not-exist"}))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        snap::branch(
            &engine,
            &mut state,
            &json!({"action": "switch", "name": "ghost"})
        )
        .unwrap_err()
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        snap::branch(
            &engine,
            &mut state,
            &json!({"action": "create", "name": "ghost", "from_snapshot": "nope"})
        )
        .unwrap_err()
        .code,
        ErrorCode::NotFound
    );

    // ------------------------------------------------------------------
    // 2. Branches: create, diverge, switch (restores head), delete
    // ------------------------------------------------------------------
    let created = snap::branch(
        &engine,
        &mut state,
        &json!({"action": "create", "name": "detail", "from_snapshot": "base"}),
    )
    .unwrap();
    assert_eq!(created["action"], "create");
    assert_eq!(created["branch"], "detail");
    assert_eq!(created["snapshot"], "base");
    assert_eq!(head(&created["branches"], "detail"), Some(json!("base")));
    assert_eq!(head(&created["branches"], "main"), Some(json!("base")));
    assert_eq!(created["restored"], false);

    engine
        .object_transform("Alpha", Some([9.0, 9.0, 9.0]), None, None, false)
        .unwrap();
    let detail = snap::save(&engine, &mut state, &json!({"name": "detail-1"})).unwrap();
    assert_eq!(detail["branch"], "detail");
    assert_eq!(detail["parent"], "base");

    let switched = snap::branch(
        &engine,
        &mut state,
        &json!({"action": "switch", "name": "main"}),
    )
    .unwrap();
    assert_eq!(switched["snapshot"], "base");
    assert_eq!(switched["restored"], true);
    assert_clean(&snap::diff(&engine, &state, &json!({})).unwrap(), 2);

    let switched = snap::branch(
        &engine,
        &mut state,
        &json!({"action": "switch", "name": "detail"}),
    )
    .unwrap();
    assert_eq!(switched["snapshot"], "detail-1");
    assert_eq!(switched["restored"], true);
    assert_vec3(
        &serde_json::from_str::<Value>(
            &engine.rna_get_json("objects[\"Alpha\"].location").unwrap(),
        )
        .unwrap(),
        [9.0, 9.0, 9.0],
    );

    // Cannot delete the current branch or main.
    assert_eq!(
        snap::branch(
            &engine,
            &mut state,
            &json!({"action": "delete", "name": "detail"})
        )
        .unwrap_err()
        .code,
        ErrorCode::InvalidState
    );
    snap::branch(
        &engine,
        &mut state,
        &json!({"action": "switch", "name": "main"}),
    )
    .unwrap();
    assert_eq!(
        snap::branch(
            &engine,
            &mut state,
            &json!({"action": "delete", "name": "main"})
        )
        .unwrap_err()
        .code,
        ErrorCode::InvalidState
    );
    let deleted = snap::branch(
        &engine,
        &mut state,
        &json!({"action": "delete", "name": "detail"}),
    )
    .unwrap();
    assert_eq!(deleted["action"], "delete");
    assert!(head(&deleted["branches"], "detail").is_none());
    assert_eq!(
        snap::branch(
            &engine,
            &mut state,
            &json!({"action": "switch", "name": "detail"})
        )
        .unwrap_err()
        .code,
        ErrorCode::NotFound
    );

    // Deleting a snapshot removes its file and metadata.
    let detail_path = state
        .snapshots
        .get("detail-1")
        .map(|m| m.path.clone())
        .expect("detail-1 metadata");
    let removed = snap::branch(
        &engine,
        &mut state,
        &json!({"action": "delete", "snapshot": "detail-1"}),
    )
    .unwrap();
    assert_eq!(removed["snapshot"], "detail-1");
    assert!(!detail_path.exists());
    assert_eq!(
        snap::diff(&engine, &state, &json!({"name": "detail-1"}))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );

    // Snapshot names are sanitized for the .blend filename but kept verbatim.
    let sanitized = snap::save(&engine, &mut state, &json!({"name": "hero/head"})).unwrap();
    assert_eq!(sanitized["name"], "hero/head");
    assert_eq!(
        file_name(sanitized["path"].as_str().unwrap()),
        "hero_head.blend"
    );
    assert!(Path::new(sanitized["path"].as_str().unwrap()).is_file());

    // Auto names are snap-NNNN and chain their parent.
    state.clear_snapshots();
    let auto1 = snap::save(&engine, &mut state, &json!({})).unwrap();
    assert_eq!(auto1["name"], "snap-0001");
    assert_eq!(auto1["parent"], Value::Null);
    let auto2 = snap::save(&engine, &mut state, &json!({})).unwrap();
    assert_eq!(auto2["name"], "snap-0002");
    assert_eq!(auto2["parent"], "snap-0001");

    // ------------------------------------------------------------------
    // 3. A generated 122-object scene (boxes, 58 two-node materials, a control empty with a
    //    custom property, a driven empty, a camera): an old Python diff reported
    //    "unchanged: N" after new keyframes; we must catch them. Python builds the fixture
    //    only; all diff logic under test is Rust over ba_scene_state_digest_json.
    // ------------------------------------------------------------------
    let big_path = std::env::temp_dir().join(format!("ba-rs10-big-{}.blend", std::process::id()));
    let build = engine.python_exec(&big_scene_script(&big_path)).unwrap();
    let build: Value = serde_json::from_str(&build).unwrap();
    assert_eq!(build["ok"], true, "big scene fixture failed: {}", build);

    state.clear_snapshots();
    let objects = engine.file_open(&big_path, false).unwrap();
    let _ = std::fs::remove_file(&big_path);
    assert_eq!(objects, 122);
    let big_base = snap::save(&engine, &mut state, &json!({"name": "big-base"})).unwrap();
    assert_eq!(big_base["object_count"], 122);
    assert!(big_base["bytes"].as_u64().unwrap() > 10_000);

    // Warm up once, then take the best of five clean diffs (includes reading
    // and parsing the live scene digest, i.e. the real command cost).
    let _ = snap::diff(&engine, &state, &json!({})).unwrap();
    let mut best_ms = f64::MAX;
    let mut clean = Value::Null;
    for _ in 0..5 {
        let t0 = Instant::now();
        let d = snap::diff(&engine, &state, &json!({})).unwrap();
        best_ms = best_ms.min(t0.elapsed().as_secs_f64() * 1000.0);
        clean = d;
    }
    assert_clean(&clean, 122);
    let materials_total = clean["materials"]["unchanged"].as_u64().unwrap();
    assert!(materials_total >= 58, "{}", clean["materials"]);
    let budget_ms = if cfg!(debug_assertions) { 15.0 } else { 3.0 };
    assert!(
        best_ms < budget_ms,
        "clean 122-object diff took {:.3} ms (budget {:.1} ms)",
        best_ms,
        budget_ms
    );
    eprintln!(
        "RS-10 122-object clean diff: {:.3} ms (best of 5, debug={})",
        best_ms,
        cfg!(debug_assertions)
    );

    // Scene authoring below uses Blender's embedded Python (python.exec) ONLY as
    // a test fixture: no ba_* primitive exists yet for inserting keyframes,
    // setting driver expressions or editing node graphs. All diff logic under
    // test is Rust over ba_scene_state_digest_json.
    // SHIM_TODO(ba_anim_keyframe_insert) / SHIM_TODO(ba_driver_set_expression) /
    // SHIM_TODO(ba_node_tree_edit): RS-09/RS-07 own the production handlers.
    // 27 new keyframes on an object that had no animation data: the digest
    // must expose new layered-action fcurves, not just transforms.
    let keyframe_script = "import bpy\nob = bpy.data.objects['Box000']\nfor frame in range(1, 28):\n    ob.keyframe_insert(data_path='location', index=0, frame=frame)\nprint('keys', len(bpy.data.actions))\n";
    let py = engine.python_exec(keyframe_script).unwrap();
    let py: Value = serde_json::from_str(&py).unwrap();
    assert_eq!(py["ok"], true, "keyframe fixture failed: {}", py);

    let t0 = Instant::now();
    let diff = snap::diff(&engine, &state, &json!({})).unwrap();
    let keyframe_diff_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(diff["added"], json!([]));
    assert_eq!(diff["removed"], json!([]));
    assert_eq!(
        diff["unchanged"], 121,
        "27 new keyframes must modify exactly one object, diff={}",
        diff["modified"]
    );
    let target = changes(&diff["modified"], "Box000");
    let curve = target
        .get("fcurves.location[0]")
        .expect("new location fcurve on Box000 not reported");
    assert_eq!(curve["before"], Value::Null);
    assert_eq!(curve["after"]["keys"], 27);
    assert!(curve["after"]["digest"].is_u64());
    assert!(diff["summary"]["total_changes"].as_u64().unwrap() >= 1);
    eprintln!(
        "RS-10 122-object keyframe diff: {:.3} ms, unchanged={}, fcurves={}",
        keyframe_diff_ms, diff["unchanged"], curve["after"]["keys"]
    );

    // Custom properties on the control object.
    snap::save(&engine, &mut state, &json!({"name": "big-kf"})).unwrap();
    engine
        .custom_prop_set_f64("Controls", "blink", 0.9)
        .unwrap();
    let diff = snap::diff(&engine, &state, &json!({})).unwrap();
    let controls = changes(&diff["modified"], "Controls");
    let blink = controls
        .get("custom_props.blink")
        .expect("custom_props.blink not reported");
    assert!((blink["before"].as_f64().unwrap() - 0.25).abs() < 1e-9);
    assert!((blink["after"].as_f64().unwrap() - 0.9).abs() < 1e-9);
    assert_eq!(diff["unchanged"], 121);

    // Driver expressions.
    snap::save(&engine, &mut state, &json!({"name": "big-prop"})).unwrap();
    let driver_script = "import bpy\nad = bpy.data.objects['DriverHost'].animation_data\nfor drv in ad.drivers:\n    if drv.data_path == 'location' and drv.array_index == 0:\n        drv.driver.expression = 'floor((frame-1)/2)*2.0'\nprint('done')\n";
    let py = engine.python_exec(driver_script).unwrap();
    let py: Value = serde_json::from_str(&py).unwrap();
    assert_eq!(py["ok"], true, "driver fixture failed: {}", py);
    let diff = snap::diff(&engine, &state, &json!({})).unwrap();
    let host = changes(&diff["modified"], "DriverHost");
    let driver = host
        .get("drivers.location[0]")
        .expect("driver expression change not reported");
    assert_eq!(driver["before"]["expression"], "floor((frame-1)/2)*1.37");
    assert_eq!(driver["after"]["expression"], "floor((frame-1)/2)*2.0");
    assert_eq!(driver["before"]["is_simple"], true);
    assert_eq!(driver["after"]["is_valid"], true);
    assert_eq!(diff["unchanged"], 121);

    // Material node graphs: adding a node + link must be reported even though
    // no object changed.
    snap::save(&engine, &mut state, &json!({"name": "big-driver"})).unwrap();
    let material_script = "import bpy\nmat = bpy.data.materials['ash']\ntree = mat.node_tree\nnode = tree.nodes.new('ShaderNodeValue')\ntree.links.new(node.outputs[0], tree.nodes['Group'].inputs[0])\nprint(len(tree.nodes), len(tree.links))\n";
    let py = engine.python_exec(material_script).unwrap();
    let py: Value = serde_json::from_str(&py).unwrap();
    assert_eq!(py["ok"], true, "material fixture failed: {}", py);
    let diff = snap::diff(&engine, &state, &json!({})).unwrap();
    assert_eq!(
        diff["unchanged"], 122,
        "material-only change must not modify objects"
    );
    let ash = changes(&diff["materials"]["modified"], "ash");
    assert_eq!(ash["nodes"]["before"], 2);
    assert_eq!(ash["nodes"]["after"], 3);
    assert_eq!(ash["links"]["before"], 1);
    assert_eq!(ash["links"]["after"], 2);
    assert_eq!(diff["materials"]["unchanged"], materials_total - 1);
    assert!(diff["summary"]["total_changes"].as_u64().unwrap() >= 2);

    // Renaming a node keeps the node/link counts but changes the node-graph
    // digest; snapshot.diff must still report the material.
    snap::save(&engine, &mut state, &json!({"name": "big-rename"})).unwrap();
    let rename_script = "import bpy\nnode = bpy.data.materials['ash'].node_tree.nodes['Group']\nnode.name = 'GroupRenamed'\nprint(node.name)\n";
    let py = engine.python_exec(rename_script).unwrap();
    let py: Value = serde_json::from_str(&py).unwrap();
    assert_eq!(py["ok"], true, "material rename fixture failed: {}", py);
    let diff = snap::diff(&engine, &state, &json!({"name": "big-rename"})).unwrap();
    let ash = changes(&diff["materials"]["modified"], "ash");
    assert!(
        !ash.contains_key("nodes") && !ash.contains_key("links"),
        "rename must not report unchanged counts: {:?}",
        ash
    );
    let digest = ash.get("digest").expect("node digest change not reported");
    assert_ne!(
        digest["before"], digest["after"],
        "node rename left the digest unchanged: {:?}",
        digest
    );
    assert_eq!(diff["summary"]["materials_modified"], 1);
    assert_eq!(diff["summary"]["material_field_changes"], 1);
    assert_eq!(diff["summary"]["total_changes"], 1);
    assert_eq!(diff["unchanged"], 122);

    // Restoring big-base brings back every piece of state in one open.
    let restored = snap::restore(&engine, &mut state, &json!({"name": "big-base"})).unwrap();
    assert_eq!(restored["object_count"], 122);
    let diff = snap::diff(&engine, &state, &json!({})).unwrap();
    assert_clean(&diff, 122);
    assert_eq!(diff["materials"]["unchanged"], materials_total);
    let digest: Value = serde_json::from_str(&engine.scene_state_digest_json().unwrap()).unwrap();
    let target_curves = digest["objects"]["Box000"]["fcurves"].as_array().unwrap();
    assert!(
        target_curves.is_empty(),
        "restore left Box000 fcurves: {:?}",
        target_curves
    );

    state.clear_snapshots();
}
