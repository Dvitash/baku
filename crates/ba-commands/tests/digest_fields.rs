//! The scene-state digest sees the render-visibility properties of an object and the authored
//! content of a material's node tree (socket default_values, mute, re-wiring), so snapshot.diff
//! reports an edit to them instead of "unchanged", while a no-op still reports nothing. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

/// Every Object.visibility_flag property a render reads beside hide_viewport/hide_render,
/// with the value that is away from its default.
const VISIBILITY_PROPS: [(&str, bool); 11] = [
    ("visible_camera", false),
    ("visible_diffuse", false),
    ("visible_glossy", false),
    ("visible_transmission", false),
    ("visible_volume_scatter", false),
    ("visible_shadow", false),
    ("is_holdout", true),
    ("is_shadow_catcher", true),
    ("hide_probe_volume", true),
    ("hide_probe_sphere", true),
    ("hide_probe_plane", true),
];

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    /// A cube with one Principled material, so both halves of the digest have something to see.
    fn new(eng: &'a BlenderEngine, session: &str) -> Self {
        let mut s = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(session),
            cfg: BaConfig::default(),
        };
        s.ok("session.reset", json!({}));
        s.ok("object.create", json!({"type": "cube", "name": "Box"}));
        s.ok(
            "material.create",
            json!({"name": "Mat", "base_color": [0.8, 0.2, 0.1, 1.0]}),
        );
        s.ok(
            "material.assign",
            json!({"object": "Box", "material": "Mat"}),
        );
        s
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.handlers
            .dispatch(
                cmd,
                &params,
                self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn set(&mut self, path: &str, value: Value) {
        let r = self.ok("rna.set", json!({"path": path, "value": value}));
        assert_eq!(r["changed"], json!(true), "{path} was already {value}: {r}");
    }

    fn digest(&self) -> String {
        self.eng.scene_state_digest_json().expect("digest")
    }

    /// snapshot.diff of the live scene against a snapshot saved right before `edit` runs.
    fn diff_after(&mut self, edit: impl FnOnce(&mut Self)) -> Value {
        self.ok("snapshot.save", json!({"name": "s"}));
        edit(self);
        self.ok("snapshot.diff", json!({"name": "s"}))
    }
}

/// The changed fields of one object or material in a `[{name, changes}]` diff row list.
fn changes(rows: &Value, name: &str) -> Value {
    rows.as_array()
        .unwrap_or_else(|| panic!("modified rows: {rows}"))
        .iter()
        .find(|row| row["name"] == json!(name))
        .map(|row| row["changes"].clone())
        .unwrap_or(Value::Null)
}

#[test]
fn every_render_visibility_property_is_in_the_digest() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-r2-digestfields-vis");

        for (prop, away) in VISIBILITY_PROPS {
            let path = format!("objects[\"Box\"].{prop}");
            let diff = s.diff_after(|s| s.set(&path, json!(away)));
            assert_eq!(
                changes(&diff["modified"], "Box")["visibility"],
                json!({"before": {}, "after": {prop: away}}),
                "{prop}: snapshot.diff must report it: {diff}"
            );
            assert_eq!(diff["summary"]["total_changes"], json!(1), "{prop}: {diff}");

            // Back to the default: reported again, and the digest returns to what it was.
            let before = s.digest();
            let diff = s.diff_after(|s| s.set(&path, json!(!away)));
            assert_eq!(
                changes(&diff["modified"], "Box")["visibility"],
                json!({"before": {prop: away}, "after": {}}),
                "{prop} restored: {diff}"
            );
            assert_ne!(before, s.digest(), "{prop} restored must change the digest");
        }
    });
}

#[test]
fn material_node_socket_values_are_in_the_digest() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-r2-digestfields-mat");
        let socket = |node: &str, kind: &str, name: &str| {
            format!(
                "materials[\"Mat\"].node_tree.nodes[\"{node}\"].{kind}[\"{name}\"].default_value"
            )
        };

        // A socket value on an existing node, with no node added or removed.
        for (name, value) in [
            ("Base Color", json!([0.1, 0.9, 0.2, 1.0])),
            ("Roughness", json!(0.123)),
            ("Metallic", json!(0.77)),
            ("IOR", json!(1.9)),
        ] {
            let path = socket("Principled BSDF", "inputs", name);
            let diff = s.diff_after(|s| s.set(&path, value.clone()));
            let changed = changes(&diff["materials"]["modified"], "Mat");
            assert!(
                changed["digest"].is_object(),
                "socket {name}: snapshot.diff must report the material: {diff}"
            );
            assert_eq!(
                changed.as_object().expect("changed fields").len(),
                1,
                "socket {name}: node and link counts did not change: {diff}"
            );
            assert_eq!(diff["summary"]["total_changes"], json!(1), "{name}: {diff}");
        }

        // An output socket's value (what a Value node emits) counts too, and so does muting.
        s.ok(
            "nodegraph.apply",
            json!({"target_type": "material", "target": "Mat", "mode": "patch",
                   "nodes": [{"name": "V", "type": "ShaderNodeValue"}]}),
        );
        let diff = s.diff_after(|s| s.set(&socket("V", "outputs", "Value"), json!(0.25)));
        assert!(
            changes(&diff["materials"]["modified"], "Mat")["digest"].is_object(),
            "an output socket's value must be reported: {diff}"
        );
        let diff = s.diff_after(|s| {
            s.set(
                "materials[\"Mat\"].node_tree.nodes[\"V\"].mute",
                json!(true),
            )
        });
        assert!(
            changes(&diff["materials"]["modified"], "Mat")["digest"].is_object(),
            "a muted node must be reported: {diff}"
        );

        // The material's own render settings, not just its tree.
        let diff = s.diff_after(|s| s.set("materials[\"Mat\"].use_backface_culling", json!(true)));
        assert!(
            changes(&diff["materials"]["modified"], "Mat")["digest"].is_object(),
            "use_backface_culling must be reported: {diff}"
        );
    });
}

#[test]
fn writing_the_live_values_again_is_not_a_change() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-r2-digestfields-noop");
        let roughness = "materials[\"Mat\"].node_tree.nodes[\"Principled BSDF\"].inputs[\"Roughness\"].default_value";

        let diff = s.diff_after(|s| {
            s.ok("rna.set", json!({"path": roughness, "value": 0.5}));
            s.ok(
                "rna.set",
                json!({"path": "objects[\"Box\"].visible_shadow", "value": true}),
            );
        });
        assert_eq!(
            diff["summary"]["total_changes"],
            json!(0),
            "re-writing the live values is not an edit: {diff}"
        );

        // Reading the digest again, and after commands that only look, gives the same bytes.
        let before = s.digest();
        s.ok("scene.inspect", json!({"compact": true}));
        s.ok("scene.validate", json!({}));
        s.ok("scene.object_inspect", json!({"name": "Box"}));
        assert_eq!(before, s.digest(), "an untouched scene must hash the same");

        // Sanity: a real edit to the same socket does change it.
        s.set(roughness, json!(0.4));
        assert_ne!(before, s.digest(), "0.5 -> 0.4 must change the digest");
    });
}

#[test]
fn node_add_remove_and_object_rename_still_work() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-r2-digestfields-nodes");

        let diff = s.diff_after(|s| {
            s.ok(
                "nodegraph.apply",
                json!({"target_type": "material", "target": "Mat", "mode": "patch",
                       "nodes": [{"name": "N1", "type": "ShaderNodeTexNoise"}]}),
            );
        });
        assert_eq!(
            changes(&diff["materials"]["modified"], "Mat")["nodes"],
            json!({"before": 2, "after": 3}),
            "adding a node: {diff}"
        );

        // replace mode removes the nodes it does not list.
        let diff = s.diff_after(|s| {
            s.ok(
                "nodegraph.apply",
                json!({"target_type": "material", "target": "Mat", "mode": "replace",
                       "nodes": [{"name": "Principled BSDF", "type": "ShaderNodeBsdfPrincipled"},
                                 {"name": "Material Output", "type": "ShaderNodeOutputMaterial"}],
                       "links": [{"from_node": "Principled BSDF", "from_socket": "BSDF",
                                  "to_node": "Material Output", "to_socket": "Surface"}]}),
            );
        });
        assert_eq!(
            changes(&diff["materials"]["modified"], "Mat")["nodes"],
            json!({"before": 3, "after": 2}),
            "removing a node: {diff}"
        );

        // A renamed object stays a rename, not an add plus a remove.
        let diff = s.diff_after(|s| s.set("objects[\"Box\"].name", json!("Crate")));
        assert_eq!(
            diff["renamed"],
            json!([{"before": "Box", "after": "Crate"}]),
            "rename: {diff}"
        );
        assert_eq!(diff["added"], json!([]), "rename is no add: {diff}");
        assert_eq!(diff["removed"], json!([]), "rename is no remove: {diff}");

        // A rename plus a visibility change is still one renamed object.
        let diff = s.diff_after(|s| {
            s.set("objects[\"Crate\"].name", json!("Box"));
            s.set("objects[\"Box\"].visible_shadow", json!(false));
        });
        assert_eq!(
            diff["renamed"],
            json!([{"before": "Crate", "after": "Box"}]),
            "rename with a visibility change: {diff}"
        );
        assert_eq!(
            changes(&diff["modified"], "Box")["visibility"],
            json!({"before": {}, "after": {"visible_shadow": false}}),
            "{diff}"
        );
    });
}

#[test]
fn a_render_does_not_change_the_digest() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-r2-digestfields-render");
        s.cfg.gpu = ba_protocol::GpuMode::Off;
        s.cfg.cycles_device = "CPU".into();
        s.ok("object.create", json!({"type": "camera", "name": "Cam"}));
        s.ok("object.create", json!({"type": "light", "name": "Key"}));
        s.ok(
            "render.configure",
            json!({"engine": "CYCLES", "cycles_device": "CPU", "width": 32, "height": 32, "samples": 1}),
        );

        // Rendering evaluates the node tree and the object's visibility; neither is authored
        // state, so the digest must be the same bytes afterwards.
        let before = s.digest();
        let dir = std::env::temp_dir().join("ba-digestfields-render");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let out = dir.join("f.png");
        s.ok(
            "render.frame",
            json!({"path": out.to_str().expect("path"), "camera": "Cam"}),
        );
        assert_eq!(before, s.digest(), "a render must not change the digest");
        let _ = std::fs::remove_dir_all(&dir);
    });
}
