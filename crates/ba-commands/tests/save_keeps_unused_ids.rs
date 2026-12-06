//! snapshot.save and session.save write the live scene exactly, including datablocks with zero
//! users (Blender skips those on save by default), so a restore brings them back. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

struct Harness {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl Harness {
    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.handlers
            .dispatch(
                cmd,
                &params,
                &self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    }

    /// Users and fake-user flag of material `name`, or null when it does not exist.
    fn material_users(&mut self, name: &str) -> Value {
        let code = format!(
            "import bpy\nm = bpy.data.materials.get({name:?})\nresult = None if m is None else [m.users, m.use_fake_user]"
        );
        self.ok("python.exec", json!({"code": code}))["result"].clone()
    }

    fn assert_clean_diff(&mut self, snapshot: &str) {
        let diff = self.ok("snapshot.diff", json!({"name": snapshot}));
        assert_eq!(diff["materials"]["removed"], json!([]), "diff: {diff}");
        assert_eq!(diff["materials"]["added"], json!([]), "diff: {diff}");
        assert_eq!(diff["summary"]["total_changes"], 0, "diff: {diff}");
    }
}

#[test]
fn saves_keep_zero_user_datablocks() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-fix-shim-digest-render-orphans"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({}));
    h.ok("object.create", json!({"type": "cube", "name": "A"}));
    h.ok("material.create", json!({"name": "Orphan"}));
    assert_eq!(h.material_users("Orphan"), json!([0, false]));

    h.ok("snapshot.save", json!({"name": "s1"}));
    h.ok("material.create", json!({"name": "Later"}));
    h.ok("snapshot.restore", json!({"name": "s1"}));
    assert_eq!(
        h.material_users("Orphan"),
        json!([0, false]),
        "snapshot.restore must bring the zero-user material back unchanged"
    );
    assert_eq!(h.material_users("Later"), Value::Null);
    h.assert_clean_diff("s1");

    let dir = std::env::temp_dir().join(format!("ba_save_orphans_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let blend = dir.join("orphans.blend");
    h.ok(
        "session.save",
        json!({"path": blend.to_string_lossy(), "copy": true}),
    );
    h.ok("session.reset", json!({}));
    h.ok("session.open", json!({"path": blend.to_string_lossy()}));
    assert_eq!(
        h.material_users("Orphan"),
        json!([0, false]),
        "session.save + session.open must keep the zero-user material"
    );
    h.assert_clean_diff("s1");
    let _ = std::fs::remove_dir_all(&dir);
}
