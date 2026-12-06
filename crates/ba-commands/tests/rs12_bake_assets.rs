//! RS-12: bake + asset import/export in-process integration test.
//!
//! Blender is initialized exactly once for this test binary; every sub-case
//! resets the file instead of re-initializing. Run with --test-threads=1.
//! The engine is initialized without the GPU and this test never renders, so
//! it is safe to run while the RTX 5090 is busy with model training.

use ba_commands::handlers::{asset, bake};
use ba_commands::{CommandContext, HandlerFn, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;

fn call(
    eng: &BlenderEngine,
    state: &mut SessionState,
    cfg: &mut BaConfig,
    specs: &SpecRegistry,
    names: &[String],
    handler: HandlerFn,
    params: Value,
) -> Result<Value, CommandError> {
    let mut ctx = CommandContext {
        engine: eng,
        state,
        config: cfg,
        registry: specs,
        registered_commands: names,
    };
    handler(&mut ctx, &params)
}

/// Fail unless `result` matches `cmd`'s result schema.
fn assert_result_schema(specs: &SpecRegistry, cmd: &str, result: &Value) {
    let errors = ba_spec::validate_params(result, &specs.get(cmd).unwrap().result_schema);
    assert!(
        errors.is_empty(),
        "{cmd} result does not match its schema: {errors:?}\n{result}"
    );
}

// Fixture setup uses an isolated temporary adapter because blender-sys has no
// modifier/rigid-body/geometry-node C primitive yet:
// SHIM_TODO(ba_modifier_add: int32_t ba_modifier_add(const char *object_name, const char *type_name, const char *modifier_name, char **out_json))
// SHIM_TODO(ba_rigidbody_world_add: int32_t ba_rigidbody_world_add(char **out_json))
// SHIM_TODO(ba_geonodes_simulation_zone_add: int32_t ba_geonodes_simulation_zone_add(const char *object_name, const char *node_group_name, char **out_json))
// TEMP_PY_ADAPTER(test fixture): the single scene-setup helper for this test.
fn py(eng: &BlenderEngine, code: &str) {
    let code = format!("import bpy\n{}", code);
    let raw = eng
        .python_exec(&code)
        .expect("python fixture failed to run");
    let wrapper: Value = serde_json::from_str(&raw).expect("python wrapper json");
    assert_eq!(
        wrapper["ok"], true,
        "python fixture failed:\n{}\nstdout={}\nstderr={}",
        wrapper["traceback"], wrapper["stdout"], wrapper["stderr"]
    );
}

/// The script's `result` (same fixture adapter as `py`).
fn py_value(eng: &BlenderEngine, code: &str) -> Value {
    let raw = eng
        .python_exec(&format!("import bpy\n{code}"))
        .expect("python fixture failed to run");
    let wrapper: Value = serde_json::from_str(&raw).expect("python wrapper json");
    assert_eq!(wrapper["ok"], true, "python fixture failed: {wrapper}");
    wrapper["result"].clone()
}

/// The JSON chunk of a .glb file.
fn glb_json(path: &Path) -> Value {
    let bytes = std::fs::read(path).unwrap();
    let len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    serde_json::from_slice(&bytes[20..20 + len]).unwrap()
}

fn node_names(gltf: &Value) -> Vec<&str> {
    gltf["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node["name"].as_str())
        .collect()
}

fn reset(eng: &BlenderEngine) {
    eng.file_reset(320, 180, 4, 24).unwrap();
}

fn add_cube(eng: &BlenderEngine, name: &str, x: f32) -> String {
    let h = 0.5f32;
    let verts: [f32; 24] = [
        -h, -h, -h, h, -h, -h, h, h, -h, -h, h, -h, -h, -h, h, h, -h, h, h, h, h, -h, h, h,
    ];
    let faces: [i32; 24] = [
        0, 1, 2, 3, 4, 7, 6, 5, 0, 4, 5, 1, 1, 5, 6, 2, 2, 6, 7, 3, 3, 7, 4, 0,
    ];
    let sizes: [i32; 6] = [4, 4, 4, 4, 4, 4];
    let actual = eng.object_create("MESH", name).unwrap();
    eng.mesh_upload(&actual, &verts, &faces, &sizes, false)
        .unwrap();
    eng.object_transform(&actual, Some([x, 0.0, 0.0]), None, None, false)
        .unwrap();
    actual
}

fn add_grid(eng: &BlenderEngine, name: &str, x: f32) -> String {
    let n = 4usize;
    let mut verts = Vec::new();
    for row in 0..=n {
        for col in 0..=n {
            let fx = col as f32 / n as f32 - 0.5;
            let fy = row as f32 / n as f32 - 0.5;
            verts.extend_from_slice(&[fx, fy, 1.0]);
        }
    }
    let stride = (n + 1) as i32;
    let mut faces = Vec::new();
    for row in 0..n as i32 {
        for col in 0..n as i32 {
            let a = row * stride + col;
            faces.extend_from_slice(&[a, a + 1, a + stride + 1, a + stride]);
        }
    }
    let sizes = vec![4i32; n * n];
    let actual = eng.object_create("MESH", name).unwrap();
    eng.mesh_upload(&actual, &verts, &faces, &sizes, true)
        .unwrap();
    eng.object_transform(&actual, Some([x, 0.0, 0.0]), None, None, false)
        .unwrap();
    actual
}

fn expect_err(result: Result<Value, CommandError>, code: ba_protocol::ErrorCode) -> CommandError {
    match result {
        Ok(value) => panic!("expected error {:?}, got success: {}", code, value),
        Err(err) => {
            assert_eq!(err.code, code, "unexpected error code: {:?}", err);
            err
        }
    }
}

#[test]
fn bake_and_assets_in_process() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let specs = SpecRegistry::load_all();
    let mut cfg = BaConfig::default();
    let mut state = SessionState::new("test-rs12");
    let names = HandlerRegistry::new().names();

    assert!(names.iter().any(|n| n == "bake.physics"));
    assert!(names.iter().any(|n| n == "bake.clear"));
    assert!(names.iter().any(|n| n == "asset.import"));
    assert!(names.iter().any(|n| n == "asset.export"));

    let root = std::env::temp_dir().join(format!("ba_rs12_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let out = |name: &str| root.join(name);
    let out_str = |name: &str| out(name).to_string_lossy().into_owned();

    // ---------------------------------------------------------------- assets
    reset(&eng);
    let cube_a = add_cube(&eng, "CubeA", -1.0);
    let cube_b = add_cube(&eng, "CubeB", 1.0);
    assert_eq!(cube_a, "CubeA");
    assert_eq!(cube_b, "CubeB");

    // OBJ export + import (native C exporter/importer via shim).
    let obj = out("scene.obj");
    let exported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_export,
        json!({"path": obj, "format": "auto"}),
    )
    .expect("obj export");
    assert_result_schema(&specs, "asset.export", &exported);
    assert_eq!(exported["format"], "obj");
    assert_eq!(exported["objects"].as_array().unwrap().len(), 2);
    assert!(exported["bytes"].as_u64().unwrap() > 0);
    assert!(obj.is_file());

    reset(&eng);
    let imported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_import,
        json!({"path": out_str("scene.obj")}),
    )
    .expect("obj import");
    assert_result_schema(&specs, "asset.import", &imported);
    assert_eq!(imported["format"], "obj");
    assert_eq!(
        imported["objects"].as_array().unwrap().len(),
        2,
        "obj result: {}",
        imported
    );
    assert_eq!(imported["object_count"], 2);

    // GLB round-trip (Python glTF addon via shim).
    let glb = out("scene.glb");
    let exported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_export,
        json!({"path": glb, "objects": ["CubeA", "CubeB"]}),
    )
    .expect("glb export");
    assert_result_schema(&specs, "asset.export", &exported);
    assert!(glb.is_file());
    reset(&eng);
    let imported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_import,
        json!({"path": out_str("scene.glb")}),
    )
    .expect("glb import");
    assert_result_schema(&specs, "asset.import", &imported);
    assert_eq!(imported["format"], "glb");
    assert_eq!(
        imported["objects"].as_array().unwrap().len(),
        2,
        "glb result: {}",
        imported
    );

    // STL round-trip with an explicit object filter.
    reset(&eng);
    add_cube(&eng, "StlCube", 0.0);
    let exported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_export,
        json!({"path": out("one.stl"), "objects": ["StlCube"]}),
    )
    .expect("stl export");
    assert_result_schema(&specs, "asset.export", &exported);
    reset(&eng);
    let imported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_import,
        json!({"path": out_str("one.stl")}),
    )
    .expect("stl import");
    assert_result_schema(&specs, "asset.import", &imported);
    assert_eq!(
        imported["objects"].as_array().unwrap().len(),
        1,
        "stl result: {}",
        imported
    );

    // USD round-trip.
    reset(&eng);
    add_cube(&eng, "UsdCube", 0.0);
    let exported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_export,
        json!({"path": out("one.usda")}),
    )
    .expect("usd export");
    assert_result_schema(&specs, "asset.export", &exported);
    reset(&eng);
    let imported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_import,
        json!({"path": out_str("one.usda")}),
    )
    .expect("usd import");
    assert_result_schema(&specs, "asset.import", &imported);
    assert_eq!(
        imported["objects"].as_array().unwrap().len(),
        1,
        "usd result: {}",
        imported
    );

    // Alembic round-trip.
    reset(&eng);
    add_cube(&eng, "AbcCube", 0.0);
    let exported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_export,
        json!({"path": out("one.abc")}),
    )
    .expect("abc export");
    assert_result_schema(&specs, "asset.export", &exported);
    reset(&eng);
    let imported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_import,
        json!({"path": out_str("one.abc")}),
    )
    .expect("abc import");
    assert_result_schema(&specs, "asset.import", &imported);
    assert_eq!(
        imported["objects"].as_array().unwrap().len(),
        1,
        "abc result: {}",
        imported
    );

    // FBX round-trip (native wm.fbx_import / python exporter).
    reset(&eng);
    add_cube(&eng, "FbxCube", 0.0);
    let exported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_export,
        json!({"path": out("one.fbx")}),
    )
    .expect("fbx export");
    assert_result_schema(&specs, "asset.export", &exported);
    reset(&eng);
    let imported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_import,
        json!({"path": out_str("one.fbx")}),
    )
    .expect("fbx import");
    assert_result_schema(&specs, "asset.import", &imported);
    assert_eq!(
        imported["objects"].as_array().unwrap().len(),
        1,
        "fbx result: {}",
        imported
    );

    // Blend export + append + link.
    reset(&eng);
    add_cube(&eng, "BlendCube", 0.0);
    let blend = out("asset.blend");
    let exported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_export,
        json!({"path": blend, "compress": true}),
    )
    .expect("blend export");
    assert_result_schema(&specs, "asset.export", &exported);
    assert_eq!(exported["format"], "blend");
    assert!(exported["bytes"].as_u64().unwrap() > 1000);
    assert!(blend.is_file());

    reset(&eng);
    let imported = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_import,
        json!({"path": out_str("asset.blend")}),
    )
    .expect("blend append");
    assert_result_schema(&specs, "asset.import", &imported);
    assert_eq!(
        imported["objects"].as_array().unwrap().len(),
        1,
        "append result: {}",
        imported
    );
    assert_eq!(imported["mode"], "append");

    reset(&eng);
    let linked = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        asset::handle_import,
        json!({"path": out_str("asset.blend"), "link": true, "objects": ["BlendCube"]}),
    )
    .expect("blend link");
    assert_result_schema(&specs, "asset.import", &linked);
    assert_eq!(
        linked["objects"].as_array().unwrap().len(),
        1,
        "link result: {}",
        linked
    );
    assert_eq!(linked["mode"], "link");
    let is_linked = eng
        .python_exec("import bpy\nresult = bool(bpy.data.objects['BlendCube'].library)")
        .unwrap();
    assert!(
        is_linked.contains("\"result\": true"),
        "expected library link: {}",
        is_linked
    );

    let blend_filter = expect_err(
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            asset::handle_export,
            json!({"path": out("filtered.blend"), "objects": ["BlendCube"]}),
        ),
        ba_protocol::ErrorCode::ValidationError,
    );
    assert!(
        blend_filter
            .fix_hint
            .as_deref()
            .unwrap_or("")
            .contains(".blend")
    );

    let bad_scale = expect_err(
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            asset::handle_import,
            json!({"path": out_str("scene.glb"), "scale": 2.0}),
        ),
        ba_protocol::ErrorCode::ValidationError,
    );
    assert!(
        bad_scale
            .fix_hint
            .as_deref()
            .unwrap_or("")
            .contains("object.transform")
    );

    // Errors: missing file, unsupported extension, bad filter, bad format.
    let missing = expect_err(
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            asset::handle_import,
            json!({"path": out_str("nope.obj")}),
        ),
        ba_protocol::ErrorCode::NotFound,
    );
    assert!(
        missing
            .fix_hint
            .as_deref()
            .unwrap_or("")
            .contains("supports existing")
    );

    let junk = out("junk.xyz");
    std::fs::write(&junk, b"not a model").unwrap();
    let unsupported = expect_err(
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            asset::handle_import,
            json!({"path": out_str("junk.xyz")}),
        ),
        ba_protocol::ErrorCode::ValidationError,
    );
    assert!(
        unsupported
            .fix_hint
            .as_deref()
            .unwrap_or("")
            .contains("Supported formats")
    );

    let no_ext = expect_err(
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            asset::handle_export,
            json!({"path": out_str("model")}),
        ),
        ba_protocol::ErrorCode::ValidationError,
    );
    assert!(no_ext.fix_hint.as_deref().unwrap_or("").contains("format"));

    let bad_filter = expect_err(
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            asset::handle_export,
            json!({"path": out("x.obj"), "objects": ["DoesNotExist"]}),
        ),
        ba_protocol::ErrorCode::NotFound,
    );
    assert!(bad_filter.fix_hint.is_some());

    // ------------------------------------------------- export option mapping
    // objects / selected_only / export_animations / frame_start..frame_end reach each
    // exporter as its own options; the selection and scene range are left as they were.
    reset(&eng);
    add_cube(&eng, "CubeA", -1.0);
    add_cube(&eng, "CubeB", 1.0);
    py(
        &eng,
        "a = bpy.data.objects['CubeA']\nfor f, x in ((1, -1.0), (10, 2.0)):\n    a.location.x = x\n    a.keyframe_insert('location', frame=f)\nfor o in bpy.context.view_layer.objects:\n    o.select_set(o.name == 'CubeB')\nresult = True",
    );
    let selected = |eng: &BlenderEngine| {
        py_value(
            eng,
            "result = sorted(o.name for o in bpy.context.view_layer.objects if o.select_get())",
        )
    };
    let mut export = |params: Value| {
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            asset::handle_export,
            params,
        )
    };
    let only_a = out("only_a.glb");
    let exported =
        export(json!({"path": only_a, "objects": ["CubeA"], "export_animations": false}))
            .expect("objects export");
    assert_result_schema(&specs, "asset.export", &exported);
    assert_eq!(exported["objects"], json!(["CubeA"]));
    let gltf = glb_json(&only_a);
    assert_eq!(node_names(&gltf), vec!["CubeA"], "{gltf}");
    assert!(gltf.get("animations").is_none(), "{gltf}");
    assert_eq!(selected(&eng), json!(["CubeB"]), "selection restored");

    let scene_range = || {
        py_value(
            &eng,
            "s = bpy.context.scene\nresult = [s.frame_start, s.frame_end]",
        )
    };
    let range_before = scene_range();
    let animated = out("animated.glb");
    export(json!({"path": animated, "objects": ["CubeA"], "frame_start": 1, "frame_end": 5}))
        .expect("animated export");
    assert!(
        glb_json(&animated)["animations"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "a frame range exports animation"
    );
    assert_eq!(scene_range(), range_before, "scene range restored");

    let selection = out("selection.obj");
    let exported = export(json!({"path": selection, "selected_only": true})).expect("selection");
    assert_eq!(exported["objects"], json!(["CubeB"]));
    let text = std::fs::read_to_string(&selection).unwrap();
    assert!(
        text.contains("o CubeB") && !text.contains("CubeA"),
        "{text}"
    );

    for (params, needle) in [
        (
            json!({"path": out("x.stl"), "frame_end": 3}),
            "hold no animation",
        ),
        (
            json!({"path": out("x.usd"), "apply_modifiers": false}),
            "always writes modifier results",
        ),
        (
            json!({"path": out("x.blend"), "selected_only": true}),
            "do not apply to .blend",
        ),
        (
            json!({"path": out("x.glb"), "objects": ["CubeA"], "selected_only": true}),
            "not both",
        ),
        (
            json!({"path": out("x.glb"), "frame_end": 3, "export_animations": false}),
            "need export_animations",
        ),
    ] {
        let error = expect_err(export(params.clone()), ErrorCode::ValidationError);
        assert!(
            error.message.contains(needle),
            "{params}: {}",
            error.message
        );
    }

    // ----------------------------------------------------------------- bakes
    // Cloth point cache, restricted to one object, tiny frame range.
    reset(&eng);
    add_grid(&eng, "ClothA", -1.0);
    add_grid(&eng, "ClothB", 1.0);
    py(
        &eng,
        "for name in ('ClothA', 'ClothB'):\n    bpy.data.objects[name].modifiers.new('Cloth', 'CLOTH')\nresult = True",
    );

    let baked = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        bake::handle_physics,
        json!({"kind": "CLOTH", "objects": ["ClothA"], "frame_start": 1, "frame_end": 3}),
    )
    .expect("cloth bake");
    assert_eq!(baked["count"], 1, "cloth bake: {}", baked);
    assert_eq!(baked["errors"].as_array().unwrap().len(), 0);
    assert_eq!(baked["baked"][0]["object"], "ClothA");
    assert_eq!(baked["baked"][0]["kind"], "CLOTH");
    assert_eq!(baked["baked"][0]["frame_count"], 3);
    assert_eq!(
        (&baked["frame_start"], &baked["frame_end"]),
        (&json!(1), &json!(3))
    );

    let cleared = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        bake::handle_clear,
        json!({"type": "cloth", "objects": ["ClothA"]}),
    )
    .expect("cloth clear");
    assert_eq!(cleared["cleared_count"], 1, "clear: {}", cleared);
    assert_eq!(cleared["remaining_baked_point_caches"], 0);
    assert_eq!(cleared["errors"].as_array().unwrap().len(), 0);

    let baked = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        bake::handle_physics,
        json!({"kind": "CLOTH", "frame_start": 1, "frame_end": 2}),
    )
    .expect("cloth bake all");
    assert_eq!(baked["count"], 2, "cloth bake all: {}", baked);
    let cleared = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        bake::handle_clear,
        json!({}),
    )
    .expect("clear all");
    assert_eq!(cleared["cleared_count"], 2, "clear all: {}", cleared);

    // Rigid body world point cache.
    reset(&eng);
    add_cube(&eng, "RBCube", 0.0);
    py(
        &eng,
        "ob = bpy.data.objects['RBCube']\n\
         bpy.context.view_layer.objects.active = ob\n\
         ob.select_set(True)\n\
         bpy.ops.rigidbody.world_add()\n\
         bpy.ops.rigidbody.object_add()\n\
         result = True",
    );
    let baked = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        bake::handle_physics,
        json!({"kind": "RIGIDBODY", "frame_start": 1, "frame_end": 2}),
    )
    .expect("rigidbody bake");
    assert_eq!(baked["count"], 1, "rigidbody bake: {}", baked);
    assert_eq!(baked["baked"][0]["kind"], "RIGIDBODY");

    // Geometry Nodes simulation cache.
    reset(&eng);
    add_grid(&eng, "GNPlane", 0.0);
    py(
        &eng,
        "ng = bpy.data.node_groups.new('SimTree', 'GeometryNodeTree')\n\
         ng.interface.new_socket(name='Geometry', in_out='INPUT', socket_type='NodeSocketGeometry')\n\
         ng.interface.new_socket(name='Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')\n\
         gi = ng.nodes.new('NodeGroupInput')\n\
         go = ng.nodes.new('NodeGroupOutput')\n\
         si = ng.nodes.new('GeometryNodeSimulationInput')\n\
         so = ng.nodes.new('GeometryNodeSimulationOutput')\n\
         si.pair_with_output(so)\n\
         ng.links.new(gi.outputs[0], si.inputs[0])\n\
         ng.links.new(si.outputs[0], so.inputs[0])\n\
         ng.links.new(so.outputs[0], go.inputs[0])\n\
         mod = bpy.data.objects['GNPlane'].modifiers.new('GN', 'NODES')\n\
         mod.node_group = ng\n\
         result = True",
    );
    let baked = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        bake::handle_physics,
        json!({"kind": "GEONODES", "frame_start": 1, "frame_end": 3}),
    )
    .expect("geonodes bake");
    assert_eq!(
        baked["errors"].as_array().unwrap().len(),
        0,
        "geonodes bake: {}",
        baked
    );
    assert_eq!(baked["baked"][0]["object"], "GNPlane");
    assert_eq!(baked["baked"][0]["kind"], "GEONODES");
    assert_eq!(baked["count"], 1, "geonodes bake: {}", baked);

    let cleared = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        bake::handle_clear,
        json!({"type": "geometry_nodes"}),
    )
    .expect("geonodes clear");
    assert_eq!(cleared["cleared_count"], 1, "geonodes clear: {}", cleared);

    // kind=FLUID without a domain bakes nothing, so it fails instead of
    // reporting an empty success.
    let fluid = call(
        &eng,
        &mut state,
        &mut cfg,
        &specs,
        &names,
        bake::handle_physics,
        json!({"kind": "FLUID", "frame_start": 1, "frame_end": 2}),
    )
    .expect_err("fluid without a domain");
    assert_eq!(fluid.code, ErrorCode::InvalidState, "{fluid:?}");

    // Bake validation errors.
    let bad_type = expect_err(
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            bake::handle_physics,
            json!({"type": "teleport"}),
        ),
        ba_protocol::ErrorCode::ValidationError,
    );
    assert!(bad_type.fix_hint.is_some());

    let bad_range = expect_err(
        call(
            &eng,
            &mut state,
            &mut cfg,
            &specs,
            &names,
            bake::handle_physics,
            json!({"type": "cloth", "frame_start": 8, "frame_end": 2}),
        ),
        ba_protocol::ErrorCode::ValidationError,
    );
    assert!(bad_range.fix_hint.is_some());

    // Large-scene regressions are owned by other packages; here we only make
    // sure a resolve on a default scene stays cheap.
    let t0 = std::time::Instant::now();
    let _ = eng.scene_inspect_json().unwrap();
    assert!(t0.elapsed().as_secs_f64() < 1.0);

    let _ = std::fs::remove_dir_all(Path::new(&root));
    reset(&eng);
}
