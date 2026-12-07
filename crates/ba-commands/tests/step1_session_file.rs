//! session.info's file: the size and modification time of the .blend this session has open,
//! so an agent can tell whether anything saved over it since it last read the scene. Stable
//! while the file does not change, different after another tool writes over it, absent for a
//! session that has no file. GPU-free, on the shared engine.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::shared_engine;
use serde_json::{Value, json};

#[test]
fn file_state_follows_the_saved_blend() {
    shared_engine(false, |eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-session-file-state");
        let mut cfg = BaConfig::default();
        let mut ok = |cmd: &str, params: Value| -> Value {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
        };
        let dir = std::env::temp_dir().join(format!("ba_step1_file_state_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mine = dir.join("mine.blend");
        let theirs = dir.join("theirs.blend");

        // A session with no file reports no file state.
        ok("session.reset", json!({}));
        assert!(
            ok("session.info", json!({})).get("file").is_none(),
            "an unsaved scene has no file"
        );

        ok("object.create", json!({"type": "cube", "name": "Box"}));
        ok("session.save", json!({"path": mine.to_str().unwrap()}));
        let first = ok("session.info", json!({}))["file"].clone();
        assert!(
            first["size"].as_u64().is_some_and(|size| size > 0)
                && first["mtime"].as_f64().is_some(),
            "{first}"
        );
        // Nothing changed, so the file state is the same; reading the scene did not touch it.
        ok("scene.inspect", json!({}));
        assert_eq!(
            ok("session.info", json!({}))["file"],
            first,
            "unchanged file"
        );

        // A bigger scene saved elsewhere, then written over the file this session has open:
        // the session's own scene is untouched, but the file state says the file changed.
        for i in 0..20 {
            ok(
                "object.create",
                json!({"type": "cube", "name": format!("Extra{i}")}),
            );
        }
        ok("session.save", json!({"path": theirs.to_str().unwrap()}));
        ok("session.open", json!({"path": mine.to_str().unwrap()}));
        let reopened = ok("session.info", json!({}))["file"].clone();
        assert_eq!(reopened["size"], first["size"], "{reopened}");
        std::fs::copy(&theirs, &mine).expect("another tool writes over the open file");
        let changed = ok("session.info", json!({}))["file"].clone();
        assert_ne!(changed, reopened, "{changed} vs {reopened}");
        assert!(
            changed["size"].as_u64() > reopened["size"].as_u64(),
            "{changed} vs {reopened}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}
