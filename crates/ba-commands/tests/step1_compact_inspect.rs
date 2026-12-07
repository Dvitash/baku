//! Bug #6: scene.inspect {compact: true} used to bypass the compact shaping that the
//! default result goes through, so asking for the summary returned every row and the whole
//! material list: 5.8x the bytes in a >100-object scene. The flag must be shaped like the
//! default (100 rows, objects_omitted, more), and detail: true must still return everything.
//! GPU-free; one shared engine for both tests.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

struct Harness<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Harness<'a> {
    fn new(eng: &'a BlenderEngine, state: &str) -> Self {
        let mut harness = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(state),
            cfg: BaConfig {
                gpu: ba_protocol::GpuMode::Off,
                cycles_device: "CPU".into(),
                ..BaConfig::default()
            },
        };
        harness.ok("session.reset", json!({}));
        harness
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

    fn rows(&mut self, params: Value) -> usize {
        self.ok("scene.inspect", params)["objects"]
            .as_array()
            .expect("objects")
            .len()
    }
}

fn json_bytes(value: &Value) -> usize {
    serde_json::to_vec(value).expect("serialize").len()
}

#[test]
fn compact_flag_is_capped_and_never_larger_than_the_default() {
    shared_engine(false, |eng| {
        let mut h = Harness::new(eng, "teartest-step1-compact-inspect");
        h.ok("object.create", json!({"type": "empty", "name": "Root"}));
        for i in 0..105 {
            h.ok(
                "object.create",
                json!({"type": "empty", "name": format!("E{i:03}")}),
            );
        }
        h.ok("material.create", json!({"name": "Matte"}));

        let default = h.ok("scene.inspect", json!({}));
        let flagged = h.ok("scene.inspect", json!({"compact": true}));
        let total = h.rows(json!({"compact": true, "detail": true}));
        assert!(
            total > 100,
            "the scene must exceed the compact cap: {total}"
        );

        // compact: true is shaped like the default result: 100 rows, the rest counted.
        assert_eq!(
            flagged["objects"].as_array().expect("objects").len(),
            100,
            "compact: true must cap rows: {flagged}"
        );
        assert_eq!(flagged["objects_omitted"], json!(total - 100));
        assert_eq!(default["objects"].as_array().unwrap().len(), 100);
        assert_eq!(default["objects_omitted"], flagged["objects_omitted"]);
        assert!(flagged.get("collections").is_none(), "{flagged}");
        assert!(flagged.get("materials").is_none(), "{flagged}");
        let more = &flagged["more"];
        assert!(
            more["omitted"]
                .as_str()
                .unwrap_or("")
                .contains("object rows"),
            "{more}"
        );
        assert_eq!(more["command"], json!("scene.inspect"));
        assert_eq!(more["params"]["detail"], json!(true));

        // The bug: the flag used to return 5.8x the default's bytes.
        let default_bytes = json_bytes(&default);
        let flagged_bytes = json_bytes(&flagged);
        assert!(
            flagged_bytes <= default_bytes,
            "compact: true returned {flagged_bytes} bytes, the default {default_bytes}"
        );

        // detail: true still returns every row and the full lists.
        let detail = h.ok("scene.inspect", json!({"compact": true, "detail": true}));
        assert_eq!(detail["objects"].as_array().unwrap().len(), total);
        assert!(detail["materials"].is_array());
        assert!(detail.get("objects_omitted").is_none());
    });
}

#[test]
fn compact_flag_more_call_returns_every_row() {
    shared_engine(false, |eng| {
        let mut h = Harness::new(eng, "teartest-step1-compact-more");
        for i in 0..104 {
            h.ok(
                "object.create",
                json!({"type": "empty", "name": format!("E{i:03}")}),
            );
        }
        let flagged = h.ok("scene.inspect", json!({"compact": true}));
        let total = h.rows(json!({"compact": true, "detail": true}));
        assert_eq!(flagged["objects"].as_array().unwrap().len(), 100);
        let followed = h.ok("scene.inspect", flagged["more"]["params"].clone());
        assert_eq!(followed["objects"].as_array().unwrap().len(), total);
        assert!(followed["materials"].is_array());
        assert!(followed["collections"].is_array());
    });
}
