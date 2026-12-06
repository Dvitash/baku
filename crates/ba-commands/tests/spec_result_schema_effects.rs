//! Result-schema contract for the commands `spec_result_schema.rs` skips because
//! they have side effects: pool.scale, pool.prewarm, bake.physics and bake.clear.
//!
//! Each runs here in a way that is safe in-process: pool.scale only writes the
//! config file (redirected to a temp dir), pool.prewarm is refused in this
//! GPU-free process (its GPU result is checked by `spec_result_schema_gpu.rs`),
//! and the bakes run on a tiny cloth/rigid-body scene for three frames. Every
//! result must validate against the command's published `result_schema`.
//! scene.inspect's collection hierarchy (`parent`) is pinned here as well.

use ba_commands::handlers::config::set_config_path_override;
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::fs;

struct Harness {
    engine: BlenderEngine,
    state: SessionState,
    cfg: BaConfig,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
}

impl Harness {
    fn call(&mut self, cmd: &str, params: Value) -> Value {
        self.handlers
            .dispatch(
                cmd,
                &params,
                &self.engine,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|error| panic!("{cmd} {params}: {error:?}"))
    }

    /// Dispatch and check the result against the command's result_schema.
    fn checked(&mut self, cmd: &str, params: Value) -> Value {
        let result = self.call(cmd, params.clone());
        let schema = &self.specs.get(cmd).expect("spec").result_schema;
        let errors = ba_spec::validator::validate_params(&result, schema);
        assert!(
            errors.is_empty(),
            "{cmd} {params} result does not match its result_schema: {}\nresult: {result}",
            errors.join("; ")
        );
        result
    }

    fn py(&mut self, code: &str) {
        self.call("python.exec", json!({ "code": code }));
    }
}

#[test]
fn side_effecting_results_match_their_result_schema() {
    let dir = std::env::temp_dir().join(format!(
        "ba-spec-effects-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let config_file = dir.join("config.json");
    // pool.scale persists config; never let it touch the user's real config.
    set_config_path_override(Some(config_file.clone()));

    let engine = BlenderEngine::init_default(false).expect("ba_init(gpu=false)");
    engine.file_reset(320, 180, 1, 24).expect("file_reset");
    let mut h = Harness {
        engine,
        state: SessionState::new("spec-effects"),
        cfg: BaConfig::default(),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
    };
    assert!(!h.cfg.gpu, "this test must stay GPU-free");

    // ------------------------------------------------------------ pool.scale
    let up = h.checked("pool.scale", json!({"size": 1}));
    assert_eq!(up["previous_size"], 0, "{up}");
    assert_eq!(up["size"], 1);
    assert_eq!(up["started"], 0, "the daemon spawns no workers: {up}");
    assert_eq!(up["persisted"], true, "{up}");
    let down = h.checked("pool.scale", json!({"size": 0}));
    assert_eq!(down["previous_size"], 1, "{down}");
    assert_eq!(down["size"], 0);
    let written: Value = serde_json::from_str(&fs::read_to_string(&config_file).unwrap()).unwrap();
    assert_eq!(written["pool_size"], 0, "config file: {written}");

    // ---------------------------------------------------------- pool.prewarm
    // GPU-free daemons refuse to warm shaders instead of allocating VRAM.
    let refused = h.checked("pool.prewarm", json!({}));
    assert_eq!(refused["prewarmed"], false, "{refused}");
    assert_eq!(refused["reason"], "gpu_disabled");
    h.checked(
        "pool.prewarm",
        json!({"mode": "eevee_fast", "frames": 1, "samples": 64, "force": true}),
    );

    // ---------------------------------------------------- bake.physics/clear
    h.py("import bpy\n\
          for name, x in (('ClothA', -2.0), ('ClothB', 2.0)):\n\
          \x20   bpy.ops.mesh.primitive_grid_add(x_subdivisions=4, y_subdivisions=4, location=(x, 0, 1))\n\
          \x20   ob = bpy.context.active_object\n\
          \x20   ob.name = name\n\
          \x20   ob.modifiers.new('Cloth', 'CLOTH')\n\
          bpy.ops.mesh.primitive_cube_add(location=(0, 0, 3))\n\
          cube = bpy.context.active_object\n\
          cube.name = 'RBCube'\n\
          bpy.ops.rigidbody.world_add()\n\
          bpy.ops.rigidbody.object_add()\n\
          result = True");

    // kind selects one family: a RIGIDBODY bake must not bake the cloth.
    let rigid = h.checked(
        "bake.physics",
        json!({"kind": "RIGIDBODY", "frame_start": 1, "frame_end": 3}),
    );
    let kinds: Vec<&str> = rigid["baked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["kind"].as_str().unwrap())
        .collect();
    assert!(
        !kinds.is_empty() && kinds.iter().all(|kind| *kind == "RIGIDBODY"),
        "RIGIDBODY bake baked {kinds:?}: {rigid}"
    );

    let cloth = h.checked(
        "bake.physics",
        json!({"objects": ["ClothA"], "kind": "CLOTH", "frame_start": 1, "frame_end": 3, "step": 1}),
    );
    assert_eq!(cloth["count"], 1, "{cloth}");
    assert_eq!(cloth["baked"][0]["object"], "ClothA");
    assert_eq!(cloth["baked"][0]["kind"], "CLOTH");
    assert_eq!(cloth["baked"][0]["frames"], 3);
    assert_eq!(cloth["frame_range"], json!([1, 3]));
    assert_eq!(cloth["total_frames"], 3);

    // overwrite=false leaves an existing bake alone and says so.
    let kept = h.checked(
        "bake.physics",
        json!({"objects": ["ClothA"], "kind": "CLOTH", "frame_start": 1, "frame_end": 3, "overwrite": false}),
    );
    assert_eq!(kept["count"], 0, "{kept}");
    assert_eq!(kept["skipped"][0]["object"], "ClothA", "{kept}");
    assert_eq!(kept["skipped"][0]["reason"], "already_baked");

    // AUTO bakes every family (both cloths and the rigid-body world).
    let auto = h.checked("bake.physics", json!({"frame_start": 1, "frame_end": 2}));
    let objects: Vec<&str> = auto["baked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["object"].as_str().unwrap())
        .collect();
    for name in ["ClothA", "ClothB", "RBCube"] {
        assert!(objects.contains(&name), "AUTO missed {name}: {auto}");
    }

    let cleared = h.checked(
        "bake.clear",
        json!({"objects": ["ClothB"], "kind": "CLOTH"}),
    );
    assert_eq!(cleared["cleared_count"], 1, "{cleared}");
    h.checked("bake.clear", json!({"all": true}));

    // ---------------------------------------------- scene.inspect collections
    h.py("import bpy\n\
          outer = bpy.data.collections.new('Outer')\n\
          inner = bpy.data.collections.new('Inner')\n\
          bpy.context.scene.collection.children.link(outer)\n\
          outer.children.link(inner)\n\
          bpy.data.collections.new('Orphan')\n\
          bpy.data.objects['RBCube'].constraints.new('COPY_LOCATION')\n\
          result = True");
    let scene = h.checked("scene.inspect", json!({}));
    let parent = |name: &str| -> Value {
        scene["collections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("collection {name} missing: {}", scene["collections"]))["parent"]
            .clone()
    };
    assert_eq!(parent("Scene Collection"), Value::Null);
    assert_eq!(parent("Outer"), "Scene Collection");
    assert_eq!(parent("Inner"), "Outer");
    assert_eq!(parent("Orphan"), Value::Null);
    let row = |name: &str| -> Value {
        scene["objects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("object {name} missing"))
    };
    assert_eq!(
        row("ClothA")["modifiers"],
        json!([{"name": "Cloth", "type": "CLOTH"}])
    );
    assert_eq!(
        row("RBCube")["constraints"],
        json!([{"name": "Copy Location", "type": "COPY_LOCATION"}])
    );
    h.checked("scene.object_inspect", json!({"name": "ClothA"}));
    h.checked("scene.object_inspect", json!({"name": "RBCube"}));

    set_config_path_override(None);
    let _ = fs::remove_dir_all(&dir);
}
