//! Result-schema contract for the commands `spec_result_schema.rs` skips because
//! they have side effects: pool.scale, pool.prewarm, bake.physics, bake.clear,
//! addon.enable and addon.disable.
//!
//! Each runs here in a way that is safe in-process: pool.scale to 0 starts no
//! worker and only writes the config file (redirected to a temp dir; real workers
//! are covered by ba-daemon's pool_workers.rs), pool.prewarm is refused in this
//! GPU-free process (its GPU result is checked by `spec_result_schema_gpu.rs`),
//! the bakes run on tiny cloth/rigid-body/fluid/geometry-nodes scenes for a few
//! frames, and the add-on calls toggle a bundled add-on with Blender's user
//! config and scripts dirs redirected to a temp dir. Every result must validate
//! against the command's published `result_schema`.
//! scene.inspect's collection hierarchy (`parent`) is pinned here as well.

use ba_commands::handlers::config::set_config_path_override;
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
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

    /// Dispatch and check the result against the command's result_schema and its
    /// MCP structuredContent against the projected outputSchema.
    fn checked(&mut self, cmd: &str, params: Value) -> Value {
        let result = self.call(cmd, params.clone());
        let spec = self.specs.get(cmd).expect("spec");
        let errors = ba_spec::validator::validate_params(&result, &spec.result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} {params} result does not match its result_schema: {}\nresult: {result}",
            errors.join("; ")
        );
        let structured = ba_mcp::result::tool_result(spec, &result)["structuredContent"].clone();
        let errors =
            ba_spec::validator::validate_params(&structured, &ba_mcp::tools::output_schema(spec));
        assert!(
            errors.is_empty(),
            "{cmd} {params} structuredContent does not match its MCP outputSchema: {}",
            errors.join("; ")
        );
        result
    }

    fn py(&mut self, code: &str) -> Value {
        self.call("python.exec", json!({ "code": code }))["result"].clone()
    }

    fn fails(&mut self, cmd: &str, params: Value) -> CommandError {
        match self.handlers.dispatch(
            cmd,
            &params,
            &self.engine,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        ) {
            Ok(result) => panic!("{cmd} {params} should fail, got {result}"),
            Err(error) => error,
        }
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
    // addon.* with save_userpref must never touch the user's real preferences.
    let user_config = dir.join("blender-config");
    let user_scripts = dir.join("blender-scripts");
    fs::create_dir_all(&user_config).unwrap();
    fs::create_dir_all(&user_scripts).unwrap();
    unsafe {
        std::env::set_var("BLENDER_USER_CONFIG", &user_config);
        std::env::set_var("BLENDER_USER_SCRIPTS", &user_scripts);
    }
    let userpref = user_config.join("userpref.blend");

    let engine = BlenderEngine::init_default(false).expect("ba_init(gpu=false)");
    engine.file_reset(320, 180, 1, 24).expect("file_reset");
    let mut h = Harness {
        engine,
        state: SessionState::new("spec-effects"),
        cfg: BaConfig::default(),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
    };
    assert_ne!(
        h.cfg.gpu,
        ba_protocol::GpuMode::On,
        "this test must stay GPU-free"
    );

    // ------------------------------------------------------------ pool.scale
    // Size 0 without a pool starts nothing; real workers are covered by ba-daemon's
    // pool_workers.rs (it needs the ba-daemon binary).
    let down = h.checked("pool.scale", json!({"size": 0}));
    assert_eq!(down["previous_size"], 0, "{down}");
    assert_eq!(
        (down["size"].as_u64(), down["started"].as_u64()),
        (Some(0), Some(0))
    );
    assert_eq!(down["persisted"], false, "not persisted by default: {down}");
    assert!(
        !config_file.exists(),
        "pool.scale wrote the config file without persist"
    );
    let down = h.checked("pool.scale", json!({"size": 0, "persist": true}));
    assert_eq!(down["persisted"], true, "{down}");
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
        json!({"objects": ["ClothA"], "kind": "CLOTH", "frame_start": 1, "frame_end": 3, "frame_step": 1}),
    );
    assert_eq!(cloth["count"], 1, "{cloth}");
    assert_eq!(cloth["baked"][0]["object"], "ClothA");
    assert_eq!(cloth["baked"][0]["kind"], "CLOTH");
    assert_eq!(cloth["baked"][0]["frame_count"], 3);
    assert_eq!(
        (&cloth["frame_start"], &cloth["frame_end"]),
        (&json!(1), &json!(3))
    );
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

    // ------------------------------------------------------------ FLUID bake
    // Without a domain, kind=FLUID must fail instead of reporting an empty success.
    let none = h.fails(
        "bake.physics",
        json!({"kind": "FLUID", "frame_start": 1, "frame_end": 3}),
    );
    assert_eq!(none.code, ErrorCode::InvalidState, "{none:?}");
    h.py("import bpy\n\
          bpy.ops.mesh.primitive_cube_add(size=2, location=(0, 10, 0))\n\
          dom = bpy.context.active_object\n\
          dom.name = 'FluidDomain'\n\
          m = dom.modifiers.new('Fluid', 'FLUID')\n\
          m.fluid_type = 'DOMAIN'\n\
          m.domain_settings.resolution_max = 8\n\
          bpy.ops.mesh.primitive_uv_sphere_add(radius=0.3, location=(0, 10, 0.5))\n\
          flow = bpy.context.active_object\n\
          flow.name = 'FluidFlow'\n\
          flow.modifiers.new('Fluid', 'FLUID').fluid_type = 'FLOW'\n\
          result = True");
    let fluid_state = "import bpy\n\
          s = bpy.data.objects['FluidDomain'].modifiers['Fluid'].domain_settings\n\
          result = [s.has_cache_baked_any, s.cache_frame_start, s.cache_frame_end, s.cache_frame_pause_data]";
    // A flow object alone has nothing to bake: the domain owns the cache.
    let flow_only = h.fails(
        "bake.physics",
        json!({"objects": ["FluidFlow"], "kind": "FLUID", "frame_start": 1, "frame_end": 3}),
    );
    assert_eq!(flow_only.code, ErrorCode::InvalidState, "{flow_only:?}");
    let fluid = h.checked(
        "bake.physics",
        json!({"kind": "FLUID", "frame_start": 2, "frame_end": 4}),
    );
    assert_eq!(fluid["count"], 1, "{fluid}");
    assert_eq!(fluid["baked"][0]["object"], "FluidDomain");
    assert_eq!(fluid["baked"][0]["kind"], "FLUID");
    assert_eq!(fluid["baked"][0]["frame_start"], 2);
    assert_eq!(fluid["baked"][0]["frame_end"], 4);
    assert_eq!(fluid["baked"][0]["frame_count"], 3);
    assert_eq!(
        h.py(fluid_state),
        json!([true, 2, 4, 4]),
        "domain after bake"
    );
    let fluid_kept = h.checked(
        "bake.physics",
        json!({"kind": "FLUID", "frame_start": 2, "frame_end": 4, "overwrite": false}),
    );
    assert_eq!(fluid_kept["count"], 0, "{fluid_kept}");
    assert_eq!(fluid_kept["skipped"][0]["kind"], "FLUID", "{fluid_kept}");
    let fluid_cleared = h.checked("bake.clear", json!({"kind": "FLUID"}));
    assert_eq!(fluid_cleared["cleared_count"], 1, "{fluid_cleared}");
    assert_eq!(h.py(fluid_state)[0], false, "fluid cache after bake.clear");
    h.py("import bpy\n\
          for name in ('FluidDomain', 'FluidFlow'):\n\
          \x20   bpy.data.objects.remove(bpy.data.objects[name])\n\
          result = True");

    // ------------------------------------------- geometry-nodes bake range
    // The requested range is baked, not the scene's, and the scene range survives.
    let gn_dir = dir.join("gn-bake");
    h.py(&format!(
        "import bpy\n\
         scene = bpy.context.scene\n\
         scene.frame_start = 1\n\
         scene.frame_end = 40\n\
         bpy.ops.mesh.primitive_cube_add(location=(0, -10, 0))\n\
         ob = bpy.context.active_object\n\
         ob.name = 'SimObj'\n\
         tree = bpy.data.node_groups.new('SimTree', 'GeometryNodeTree')\n\
         tree.interface.new_socket('Geometry', in_out='INPUT', socket_type='NodeSocketGeometry')\n\
         tree.interface.new_socket('Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')\n\
         gi = tree.nodes.new('NodeGroupInput')\n\
         go = tree.nodes.new('NodeGroupOutput')\n\
         si = tree.nodes.new('GeometryNodeSimulationInput')\n\
         so = tree.nodes.new('GeometryNodeSimulationOutput')\n\
         si.pair_with_output(so)\n\
         tr = tree.nodes.new('GeometryNodeTransform')\n\
         tr.inputs['Translation'].default_value = (0, 0, 1)\n\
         tree.links.new(gi.outputs[0], si.inputs[0])\n\
         tree.links.new(si.outputs['Geometry'], tr.inputs['Geometry'])\n\
         tree.links.new(tr.outputs['Geometry'], so.inputs['Geometry'])\n\
         tree.links.new(so.outputs['Geometry'], go.inputs[0])\n\
         mod = ob.modifiers.new('GN', 'NODES')\n\
         mod.node_group = tree\n\
         mod.bake_target = 'DISK'\n\
         mod.bake_directory = {:?}\n\
         result = True",
        gn_dir.to_str().unwrap()
    ));
    let gn = h.checked(
        "bake.physics",
        json!({"objects": ["SimObj"], "kind": "GEONODES", "frame_start": 3, "frame_end": 6}),
    );
    assert_eq!(gn["count"], 1, "{gn}");
    assert_eq!(gn["baked"][0]["kind"], "GEONODES");
    assert_eq!(gn["baked"][0]["frame_start"], 3, "{gn}");
    assert_eq!(gn["baked"][0]["frame_end"], 6, "{gn}");
    assert_eq!(gn["baked"][0]["frame_count"], 4, "{gn}");
    let range = h.py("import bpy\n\
          s = bpy.context.scene\n\
          result = [s.frame_start, s.frame_end]");
    assert_eq!(range, json!([1, 40]), "scene range must be restored");
    let mut baked_frames: Vec<String> = Vec::new();
    for bake in fs::read_dir(&gn_dir).unwrap() {
        let meta = bake.unwrap().path().join("meta");
        for frame in fs::read_dir(&meta).unwrap() {
            baked_frames.push(frame.unwrap().file_name().to_string_lossy().into_owned());
        }
    }
    baked_frames.sort();
    assert_eq!(
        baked_frames.len(),
        4,
        "GEONODES bake of frames 3..6 wrote {baked_frames:?}"
    );
    h.checked(
        "bake.clear",
        json!({"objects": ["SimObj"], "kind": "GEONODES"}),
    );

    // --------------------------------------------------- addon.enable/disable
    // node_wrangler is bundled and disabled in factory preferences.
    let module = "node_wrangler";
    let listed_enabled = |h: &mut Harness| -> bool {
        let list = h.checked("addon.list", json!({}));
        list["addons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["module"] == module)
            .unwrap_or_else(|| panic!("{module} not listed: {list}"))["enabled"]
            == true
    };
    h.checked("addon.disable", json!({"module": module}));
    let enabled = h.checked("addon.enable", json!({"module": module}));
    assert_eq!(enabled["module"], module, "{enabled}");
    assert_eq!(enabled["name"], "Node Wrangler", "{enabled}");
    assert!(enabled["version"].is_string(), "{enabled}");
    assert_eq!(enabled["enabled"], true);
    assert_eq!(enabled["changed"], true);
    assert_eq!(enabled["userpref_saved"], false);
    assert!(listed_enabled(&mut h));
    let again = h.checked("addon.enable", json!({"module": module}));
    assert_eq!(again["changed"], false, "enable is idempotent: {again}");
    let disabled = h.checked("addon.disable", json!({"module": module}));
    assert_eq!(disabled["enabled"], false, "{disabled}");
    assert_eq!(disabled["changed"], true);
    assert_eq!(disabled["userpref_saved"], false);
    assert!(!listed_enabled(&mut h));
    assert!(
        !userpref.exists(),
        "save_userpref defaults to false, yet {} was written",
        userpref.display()
    );
    // save_userpref=true is the one switch that writes the preferences file.
    let saved = h.checked(
        "addon.enable",
        json!({"module": module, "save_userpref": true}),
    );
    assert_eq!(saved["userpref_saved"], true, "{saved}");
    assert!(
        userpref.exists(),
        "save_userpref=true wrote no {}",
        userpref.display()
    );
    let saved_off = h.checked(
        "addon.disable",
        json!({"module": module, "save_userpref": true}),
    );
    assert_eq!(saved_off["userpref_saved"], true, "{saved_off}");
    let missing = h.fails("addon.enable", json!({"module": "ba_no_such_addon"}));
    assert_eq!(missing.code, ErrorCode::NotFound, "{missing:?}");
    // save_userpref is the documented switch; the old persist flag is not.
    let enable_params = &h.specs.get("addon.enable").unwrap().params_schema;
    assert!(
        ba_spec::validator::validate_params(
            &json!({"module": module, "save_userpref": true}),
            enable_params
        )
        .is_empty()
    );
    assert!(
        !ba_spec::validator::validate_params(
            &json!({"module": module, "persist": true}),
            enable_params
        )
        .is_empty()
    );

    // ---------------------------------------------- scene.inspect collections
    h.py("import bpy\n\
          outer = bpy.data.collections.new('Outer')\n\
          inner = bpy.data.collections.new('Inner')\n\
          bpy.context.scene.collection.children.link(outer)\n\
          outer.children.link(inner)\n\
          bpy.data.collections.new('Orphan')\n\
          bpy.data.objects['RBCube'].constraints.new('COPY_LOCATION')\n\
          result = True");
    let scene = h.checked("scene.inspect", json!({"detail": true}));
    // The collection tree nests each collection under its parent; one the scene does not use
    // is named in collections_unlinked instead.
    fn child<'a>(node: &'a Value, name: &str) -> &'a Value {
        node["children"]
            .as_array()
            .map(|kids| kids.as_slice())
            .unwrap_or_default()
            .iter()
            .find(|kid| kid["name"] == name)
            .unwrap_or_else(|| panic!("collection {name} missing under {}", node["name"]))
    }
    let roots = scene["collections"].as_array().unwrap();
    assert_eq!(roots.len(), 1, "{}", scene["collections"]);
    let master = &roots[0];
    assert_eq!(master["name"], "Scene Collection");
    assert_eq!(child(child(master, "Outer"), "Inner")["name"], "Inner");
    assert!(
        scene["collections_unlinked"]
            .as_array()
            .unwrap()
            .contains(&json!("Orphan")),
        "{}",
        scene["collections_unlinked"]
    );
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
