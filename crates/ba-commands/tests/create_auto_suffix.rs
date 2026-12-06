//! object.create without a name always makes a new object, auto-suffixed like Blender
//! (Monkey, Monkey.001, ...), for every primitive kind; it never reuses or moves an existing
//! object with the default name. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

#[test]
fn create_without_name_auto_suffixes_every_kind() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-shim-digest-render-names");
    let mut cfg = BaConfig::default();
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    ok("session.reset", json!({}));
    for kind in [
        "cube",
        "ico_sphere",
        "uv_sphere",
        "cylinder",
        "cone",
        "torus",
        "plane",
        "grid",
        "monkey",
        "empty",
        "camera",
        "light",
        "curve",
        "text",
    ] {
        let first = ok("object.create", json!({"type": kind}))["name"].clone();
        let second = ok(
            "object.create",
            json!({"type": kind, "location": [0.0, 5.0, 0.0], "collection": "ColA"}),
        );
        assert_ne!(
            second["name"], first,
            "{kind}: second create reused {first}"
        );
        let a = ok("scene.object_inspect", json!({"name": first}));
        assert_eq!(
            a["transform"]["location"],
            json!([0.0, 0.0, 0.0]),
            "{kind}: first object {first} was moved: {a}"
        );
    }
}
