//! The renderer accepts an exact base only when the scene it loaded saves with the digest the
//! author staged (render_executor.rs and ba-daemon's renderer). Scenes that once failed that
//! check: a compositor node group toggled on and off, and a text object converted to a mesh.
//! GPU-free; requires the `script` feature for the JS scene builder.
#![cfg(feature = "script")]

use ba_commands::blend_digest::{diff_id_digests, digest_blend, digest_blend_ids};
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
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
    fn new(eng: &'a BlenderEngine, session: &str) -> Self {
        let mut s = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(session),
            cfg: BaConfig::default(),
        };
        s.run("await ba.session.reset({});");
        s
    }

    fn run(&mut self, code: &str) -> Value {
        let params = json!({"code": code, "atomic": false});
        self.handlers
            .dispatch(
                "script.run",
                &params,
                self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("script failed: {e:?}\n{code}"))
    }
}

/// Stage the live scene as the author does, load it as the renderer does, and require the
/// renderer's re-save to digest the same.
fn assert_render_base_round_trips(eng: &BlenderEngine, dir: &std::path::Path, context: &str) {
    let base = dir.join(".render.blend");
    let staged = eng.file_save_exact_bytes(&base).expect("stage exact base");
    std::fs::write(&base, &staged).expect("write .render.blend");
    eng.file_open_copy(&base).expect("renderer open exact base");
    let loaded = eng.file_save_exact_bytes(&base).expect("renderer re-save");
    let (expected, got) = (
        digest_blend(&staged, &[]).unwrap().global,
        digest_blend(&loaded, &[]).unwrap().global,
    );
    let changed = diff_id_digests(
        &digest_blend_ids(&staged).unwrap(),
        &digest_blend_ids(&loaded).unwrap(),
    );
    assert_eq!(
        expected, got,
        "{context}: render base differs after load ({changed:?})"
    );
}

#[test]
fn compositing_toggle_keeps_render_base() {
    shared_engine(|eng| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut s = Session::new(eng, "render-base-compositing");
        s.run(
            r#"
const ng = bpy.data.node_groups.new('Comp', 'CompositorNodeTree');
ng.interface.new_socket({name: 'Image', in_out: 'INPUT', socket_type: 'NodeSocketColor'});
ng.interface.new_socket({name: 'Image', in_out: 'OUTPUT', socket_type: 'NodeSocketColor'});
const gi = ng.nodes.new('NodeGroupInput');
const go = ng.nodes.new('NodeGroupOutput');
const glare = ng.nodes.new('CompositorNodeGlare');
ng.links.new(gi.outputs[0], glare.inputs[0]);
ng.links.new(glare.outputs[0], go.inputs[0]);
C.scene.compositing_node_group = ng;
"#,
        );
        for (i, on) in [true, false, true, false, true].into_iter().enumerate() {
            s.run(&format!("C.scene.render.use_compositing = {on};"));
            assert_render_base_round_trips(eng, tmp.path(), &format!("toggle {i} ({on})"));
        }
    });
}

#[test]
fn text_converted_to_mesh_keeps_render_base() {
    shared_engine(|eng| {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut s = Session::new(eng, "render-base-text-convert");
        s.run(
            r#"
bpy.ops.object.text_add({location: [0, 0, 0]});
bpy.ops.object.convert({target: 'MESH'});
"#,
        );
        assert_render_base_round_trips(eng, tmp.path(), "text converted to mesh");
    });
}
