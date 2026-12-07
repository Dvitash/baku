//! rig.drive / rig.undrive on any datablock: an unassigned material, a material's node tree
//! (the driver moves to the embedded tree), world, light data, scene; variables reading other
//! datablocks; missing targets reported. GPU-free, on the shared engine.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut s = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("teartest-drive-owners"),
            cfg: BaConfig::default(),
        };
        s.ok("session.reset", json!({}));
        s
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn num(&mut self, path: &str) -> f64 {
        self.ok("rna.get", json!({"path": path}))["value"]
            .as_f64()
            .unwrap_or(f64::NAN)
    }
}

fn fade() -> Value {
    json!([{"name": "fade", "type": "SINGLE_PROP", "target": "CTRL", "data_path": "[\"fade\"]"}])
}

#[test]
fn drivers_on_any_owner() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "empty", "name": "CTRL"}));
        s.ok("rig.define_controls", json!({"object": "CTRL", "controls": [{"name": "fade", "default": 0.3, "min": 0, "max": 1}]}));
        // An unassigned material.
        s.ok(
            "material.create",
            json!({"name": "Skin", "base_color": [0.8, 0.5, 0.4]}),
        );
        let out = s.ok("rig.drive", json!({"owner": {"id_type": "MATERIAL", "name": "Skin"}, "data_path": "roughness", "expression": "fade", "variables": fade()}));
        assert_eq!(
            out["owner"],
            json!({"id_type": "MATERIAL", "name": "Skin"}),
            "{out}"
        );
        assert_eq!(out["is_valid"], json!(true), "{out}");
        assert!(out.get("object").is_none(), "{out}");
        assert!((s.num("materials[\"Skin\"].roughness") - 0.3).abs() < 1e-5);

        // A node socket through the material: the driver goes to the embedded node tree.
        let path = "node_tree.nodes[\"Principled BSDF\"].inputs[\"Alpha\"].default_value";
        let out = s.ok("rig.drive", json!({"owner": {"id_type": "MATERIAL", "name": "Skin"}, "data_path": path, "expression": "1 - fade", "variables": fade()}));
        assert_eq!(out["owner"]["id_type"], json!("NODETREE"), "{out}");
        assert_eq!(
            out["data_path"],
            json!("nodes[\"Principled BSDF\"].inputs[\"Alpha\"].default_value"),
            "{out}"
        );
        assert!((s.num(&format!("materials[\"Skin\"].{path}")) - 0.7).abs() < 1e-5);

        // World, light data and scene owners.
        s.ok(
            "world.configure",
            json!({"color": [0.1, 0.1, 0.1], "strength": 1.0}),
        );
        let world = s.ok("rna.get", json!({"path": "scene.world.name"}))["value"]
            .as_str()
            .unwrap()
            .to_string();
        let out = s.ok("rig.drive", json!({"owner": {"id_type": "WORLD", "name": world}, "data_path": "color", "index": 0, "expression": "fade", "variables": fade()}));
        assert_eq!(out["is_valid"], json!(true), "{out}");
        s.ok("object.create", json!({"type": "light", "name": "Key"}));
        let light = s.ok("rna.get", json!({"path": "objects[\"Key\"].data.name"}))["value"]
            .as_str()
            .unwrap()
            .to_string();
        s.ok("rig.drive", json!({"owner": {"id_type": "LIGHT", "name": light}, "data_path": "energy", "expression": "fade * 1000", "variables": fade()}));
        assert!((s.num(&format!("lights[\"{light}\"].energy")) - 300.0).abs() < 1e-3);
        s.ok("rig.drive", json!({"owner": {"id_type": "SCENE", "name": "Scene"}, "data_path": "gravity", "index": 2, "expression": "-9.81 * fade", "variables": fade()}));
        assert!((s.num("scenes[\"Scene\"].gravity[2]") + 2.943).abs() < 1e-3);

        // A variable reading another datablock: an object property follows the material.
        s.ok("object.create", json!({"type": "cube", "name": "Box"}));
        let out = s.ok("rig.drive", json!({"object": "Box", "data_path": "location", "index": 2, "expression": "r * 10",
            "variables": [{"name": "r", "type": "SINGLE_PROP", "id_type": "MATERIAL", "target": "Skin", "data_path": "roughness"}]}));
        assert_eq!(out["object"], json!("Box"), "{out}");
        assert_eq!(
            out["owner"],
            json!({"id_type": "OBJECT", "name": "Box"}),
            "{out}"
        );

        // Missing owners and targets are reported; nothing is left behind.
        let err = s.call("rig.drive", json!({"owner": {"id_type": "MATERIAL", "name": "Nope"}, "data_path": "roughness", "expression": "1"})).unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
        let err = s.call("rig.drive", json!({"owner": {"id_type": "MATERIAL", "name": "Skin"}, "data_path": "metallic", "expression": "m",
            "variables": [{"name": "m", "id_type": "MATERIAL", "target": "Nope", "data_path": "roughness"}]})).unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
        assert!(err.message.contains("Nope"), "{err:?}");
        let err = s.call("rig.drive", json!({"object": "Box", "owner": {"id_type": "MATERIAL", "name": "Skin"}, "data_path": "roughness", "expression": "1"})).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
        let err = s.call("rig.drive", json!({"object": "Box", "data_path": "location", "index": 0, "expression": "x",
            "variables": [{"name": "x", "type": "TRANSFORMS", "id_type": "MATERIAL", "target": "Skin"}]})).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");

        // undrive by owner, including the moved node-tree driver.
        let out = s.ok(
            "rig.undrive",
            json!({"owner": {"id_type": "MATERIAL", "name": "Skin"}, "data_path": "roughness"}),
        );
        assert_eq!(out["removed_count"], json!(1), "{out}");
        let out = s.ok(
            "rig.undrive",
            json!({"owner": {"id_type": "MATERIAL", "name": "Skin"}, "data_path": path}),
        );
        assert_eq!(out["removed_count"], json!(1), "{out}");
        assert_eq!(out["owner"]["id_type"], json!("NODETREE"), "{out}");
    });
}
