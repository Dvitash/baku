//! session.info digest=true: the contact-sheet content digest of the scene. Unchanged scene, same
//! digest; a property change changes the scene hash; a change to one camera changes only that
//! camera's hash. GPU-free, on the shared engine.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::shared_engine;
use serde_json::{Value, json};

#[test]
fn digest_follows_scene_and_camera_changes() {
    shared_engine(false, |eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-session-digest");
        let mut cfg = BaConfig::default();
        let mut ok = |cmd: &str, params: Value| -> Value {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
        };
        ok("session.reset", json!({}));
        ok("object.create", json!({"type": "cube", "name": "Box"}));
        for name in ["CamA", "CamB"] {
            ok("object.create", json!({"type": "camera", "name": name}));
        }
        let digest = |ok: &mut dyn FnMut(&str, Value) -> Value| {
            ok("session.info", json!({"digest": true}))["digest"].clone()
        };
        let first = digest(&mut ok);
        assert!(
            first["scene"].as_str().is_some_and(|h| h.len() == 16),
            "{first}"
        );
        assert_eq!(digest(&mut ok), first, "unchanged scene");

        ok(
            "object.transform",
            json!({"name": "Box", "location": [0.0, 0.0, 2.0]}),
        );
        let moved = digest(&mut ok);
        assert_ne!(moved["scene"], first["scene"]);
        assert_eq!(moved["cameras"], first["cameras"]);

        ok(
            "object.transform",
            json!({"name": "CamA", "location": [3.0, -3.0, 1.0]}),
        );
        let cam = digest(&mut ok);
        assert_eq!(cam["scene"], moved["scene"], "a camera-only change");
        assert_ne!(cam["cameras"]["CamA"], moved["cameras"]["CamA"]);
        assert_eq!(cam["cameras"]["CamB"], moved["cameras"]["CamB"]);
        // Adding or removing timeline markers (bound or unbound) leaves the digest unchanged.
        ok(
            "marker.add",
            json!({"name": "Shot1", "frame": 1, "camera": "CamA"}),
        );
        assert_eq!(
            digest(&mut ok),
            cam,
            "bound marker add must not change digest"
        );
        ok("marker.add", json!({"name": "NoteOnly", "frame": 5}));
        assert_eq!(
            digest(&mut ok),
            cam,
            "unbound marker add must not change digest"
        );
        ok("marker.remove", json!({"name": "NoteOnly"}));
        assert_eq!(digest(&mut ok), cam, "marker remove must not change digest");

        // Without digest the result has none.
        assert!(ok("session.info", json!({})).get("digest").is_none());
    });
}
