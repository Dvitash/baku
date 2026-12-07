//! Diorama pilot bugs: compositor.apply binds the tree it builds (renders show the effect) and
//! scene.validate flags compositor trees renders skip; session.reset leaves nothing of an opened
//! file; rna.get lists collections such as a bone's children. Cycles on the CPU, no GPU.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

#[cfg(feature = "script")]
mod support;
#[cfg(feature = "script")]
use support::key_two;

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
            state: SessionState::new("teartest-r2-pilot-bugs"),
            cfg: BaConfig {
                gpu: ba_protocol::GpuMode::Off,
                cycles_device: "CPU".into(),
                ..BaConfig::default()
            },
        };
        s.ok("session.reset", json!({}));
        s
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        let res = self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )?;
        let errors = ba_spec::validate_params(&res, &self.specs.get(cmd).unwrap().result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} result vs schema: {errors:?}\n{res}"
        );
        Ok(res)
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn get(&mut self, path: &str) -> Value {
        self.ok("rna.get", json!({"path": path}))["value"].clone()
    }

    fn set(&mut self, path: &str, value: Value) {
        self.ok("rna.set", json!({"path": path, "value": value}));
    }

    fn issues(&mut self, code: &str) -> Vec<Value> {
        let report = self.ok("scene.validate", json!({}));
        report["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["code"] == code)
            .cloned()
            .collect()
    }
}

fn mean_luma(path: &str) -> f64 {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("open {path}: {e}"))
        .to_rgb8();
    let sum: u64 = img
        .pixels()
        .map(|p| p.0.iter().map(|c| *c as u64).sum::<u64>())
        .sum();
    sum as f64 / (img.width() * img.height() * 3) as f64
}

/// Render Layers -> Invert -> Group Output, as the scene compositor.
fn invert_graph(target: &str) -> Value {
    json!({
        "target": target,
        "interface": [{"in_out": "OUTPUT", "name": "Image", "socket_type": "NodeSocketColor"}],
        "nodes": [
            {"id": "Render Layers", "type": "CompositorNodeRLayers"},
            {"id": "Invert", "type": "CompositorNodeInvert"},
            {"id": "Group Output", "type": "NodeGroupOutput"}
        ],
        "links": [
            {"from": {"node": "Render Layers", "socket": "Image"}, "to": {"node": "Invert", "socket": "Color"}},
            {"from": {"node": "Invert", "socket": "Color"}, "to": {"node": "Group Output", "socket": "Image"}}
        ]
    })
}

fn world_graph(target: &str, grey: f64) -> Value {
    json!({
        "target_type": "world", "target": target,
        "nodes": [
            {"name": "bg", "type": "ShaderNodeBackground", "inputs": {"Color": [grey, grey, grey, 1.0]}},
            {"name": "out", "type": "ShaderNodeOutputWorld"}
        ],
        "links": [{"from": "bg.Background", "to": "out.Surface"}]
    })
}

#[test]
fn compositor_apply_binds_its_tree() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let dir = std::env::temp_dir().join(format!("ba_r2_pilot_comp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("f.png").to_string_lossy().into_owned();

        // A camera looking at a dark grey world.
        s.ok("object.create", json!({"type": "camera", "name": "Cam"}));
        s.set("scene.camera", json!("Cam"));
        s.ok("nodegraph.apply", world_graph("W", 0.05));
        s.set("scene.world", json!("W"));
        s.ok(
            "render.configure",
            json!({"engine": "CYCLES", "samples": 1, "view_transform": "Standard", "width": 32, "height": 18}),
        );
        s.ok("render.frame", json!({"path": out}));
        let plain = mean_luma(&out);

        let applied = s.ok("compositor.apply", invert_graph("Inv"));
        assert_eq!(applied["node_tree"], "Inv", "{applied}");
        assert_eq!(s.get("scene.compositing_node_group"), json!("Inv"));
        assert!(s.issues("compositor_unbound").is_empty());
        s.ok("render.frame", json!({"path": out}));
        let inverted = mean_luma(&out);
        assert!(
            plain < 100.0 && inverted > 155.0,
            "compositor ran: {plain} -> {inverted}"
        );

        // compositor.configure reports the same binding.
        let cfg = s.ok("compositor.configure", json!({}));
        assert_eq!(
            (&cfg["node_group"], &cfg["enabled"]),
            (&json!("Inv"), &json!(true))
        );

        // Compositing off: the bound tree is skipped, validate says how to turn it on.
        s.ok("compositor.configure", json!({"enabled": false}));
        let off = s.issues("compositor_disabled");
        assert_eq!(off.len(), 1, "{off:?}");
        assert_eq!(off[0]["fix"]["command"], "compositor.configure");
        assert_eq!(off[0]["fix"]["params"], json!({"enabled": true}));
        s.ok("compositor.configure", json!({"enabled": true}));
        assert!(s.issues("compositor_disabled").is_empty());

        // A compositor tree nothing uses: unbound, fixed by binding it by name.
        s.ok("compositor.apply", invert_graph("Spare"));
        s.ok("compositor.configure", json!({"node_group": "Inv"}));
        let unbound = s.issues("compositor_unbound");
        assert_eq!(unbound.len(), 1, "{unbound:?}");
        assert_eq!(unbound[0]["object"], "Spare");
        assert_eq!(unbound[0]["fix"]["params"], json!({"node_group": "Spare"}));
        let probe = std::env::temp_dir().join(format!("ba-pilot-health-{}.py", std::process::id()));
        std::fs::write(&probe, "result = 1\n").expect("write the probe script");
        let health = s.ok("python.run_file", json!({"path": probe.to_string_lossy()}));
        assert_eq!(health["health"]["compositor"]["total"], 1, "{health}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// Everything session.reset must restore: datablocks and scene settings, as digests and reads.
fn reset_state(s: &mut Session) -> Value {
    let digest: Value = serde_json::from_str(&s.eng.scene_state_digest_json().unwrap()).unwrap();
    let mut render = s.ok("render.configure", json!({}));
    render.as_object_mut().unwrap().remove("warnings");
    let mut reads = serde_json::Map::new();
    for path in [
        "scene.compositing_node_group",
        "scene.render.use_compositing",
        "scene.world",
        "scene.view_layers",
        "scene.timeline_markers",
        "scene.frame_start",
        "scene.frame_end",
        "scene.frame_current",
        "scene.render.fps_base",
        "scene.render.film_transparent",
        "scene.render.resolution_percentage",
        "scene.cycles.samples",
        "scene.view_settings.view_transform",
        "scene.unit_settings.scale_length",
        "node_groups",
        "worlds",
        "images",
        "actions",
        "materials",
        "objects",
        "collections",
        "scenes",
    ] {
        reads.insert(path.into(), s.get(path));
    }
    json!({
        "digest": digest,
        "inspect": s.ok("scene.inspect", json!({})),
        "render": render,
        "markers": s.ok("marker.list", json!({})),
        "reads": reads,
    })
}

#[test]
fn session_reset_leaves_nothing_of_an_opened_file() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let fresh = reset_state(&mut s);

        // A file with a compositor effect, a world, a marker, an action, an extra view layer and
        // custom render/frame/unit settings.
        s.ok("object.create", json!({"type": "camera", "name": "Cam"}));
        s.ok("object.create", json!({"type": "cube", "name": "Box"}));
        // An action, written through the bpy binding, so session.reset must clear it too.
        #[cfg(feature = "script")]
        s.ok(
            "script.run",
            key_two("Box", "location", 0, [(3.0, 1.0), (13.0, 2.0)]),
        );
        s.ok("compositor.apply", invert_graph("FX"));
        s.ok("nodegraph.apply", world_graph("Sky", 0.3));
        s.set("scene.world", json!("Sky"));
        s.ok(
            "marker.add",
            json!({"name": "shot", "frame": 12, "camera": "Cam"}),
        );
        s.ok(
            "render.configure",
            json!({"engine": "CYCLES", "samples": 7, "width": 300, "height": 200, "film_transparent": true, "view_transform": "Standard"}),
        );
        s.set("scene.frame_start", json!(5));
        s.set("scene.frame_end", json!(42));
        s.set("scene.frame_current", json!(9));
        s.set("scene.render.resolution_percentage", json!(50));
        s.set("scene.unit_settings.scale_length", json!(0.01));
        s.ok(
            "ops.call",
            json!({"op": "scene.view_layer_add", "args": {"type": "NEW"}}),
        );
        let dir = std::env::temp_dir().join(format!("ba_r2_pilot_reset_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("fixture.blend").to_string_lossy().into_owned();
        s.ok("session.save", json!({"path": file}));

        s.ok("session.reset", json!({}));
        s.ok("session.open", json!({"path": file}));
        assert_eq!(s.get("scene.compositing_node_group"), json!("FX"));
        assert_eq!(s.get("scene.view_layers").as_array().unwrap().len(), 2);
        s.ok("session.reset", json!({}));
        let after = reset_state(&mut s);
        for key in ["digest", "inspect", "render", "markers", "reads"] {
            assert_eq!(
                after[key], fresh[key],
                "{key} after reset differs from a fresh reset"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn rna_get_lists_collections() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "armature", "name": "Rig"}));
        s.ok(
            "armature.bones",
            json!({"object": "Rig", "bones": [
                {"name": "root", "head": [0, 0, 0], "tail": [0, 0, 1]},
                {"name": "a", "head": [0, 0, 1], "tail": [0, 0, 2], "parent": "root"},
                {"name": "b", "head": [0, 0, 1], "tail": [1, 0, 1], "parent": "root"}
            ]}),
        );
        let path = "objects[\"Rig\"].data.bones[\"root\"].children";
        let kids = s.ok("rna.get", json!({"path": path}));
        assert_eq!(kids["value"], json!(["a", "b"]), "{kids}");
        assert_eq!(
            (&kids["rna_type"], &kids["length"], &kids["fixed_type"]),
            (&json!("COLLECTION"), &json!(2), &json!("Bone"))
        );
        assert_eq!(s.get(&format!("{path}[1].name")), json!("b"));
        assert_eq!(s.get(&format!("{path}[\"a\"].parent")), json!("Rig"));
        // Unnamed items are listed by index.
        s.ok("object.create", json!({"type": "plane", "name": "P"}));
        assert_eq!(s.get("objects[\"P\"].data.polygons"), json!([0]));
    });
}
