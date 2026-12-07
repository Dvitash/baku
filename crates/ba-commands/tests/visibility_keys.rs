#![cfg(feature = "script")]
//! Keyed visibility: hide_render and hide_viewport take keyframes through the script binding, and
//! a render honours them frame by frame. This is what hides a thing over time; scaling it to
//! something tiny is not needed. Renders with Cycles on the CPU, so the test needs no GPU.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

/// A bright emissive cube in front of the camera, hidden from frame 10 on, plus a second cube
/// keyed out of the viewport, both keyed with ob.keyframe_insert.
const BUILD: &str = r#"
const cube = D.objects.get('Box');
cube.hide_render = false; cube.keyframe_insert('hide_render', {frame: 1});
cube.hide_render = true;  cube.keyframe_insert('hide_render', {frame: 10});
const twin = D.objects.get('Twin');
twin.hide_viewport = false; twin.keyframe_insert('hide_viewport', {frame: 1});
twin.hide_viewport = true;  twin.keyframe_insert('hide_viewport', {frame: 10});
const act = cube.animation_data.action;
const fc = act.fcurve_ensure_for_datablock(cube, 'hide_render', {});
const keys = [];
for (let i = 0; i < fc.keyframe_points.length; i++) keys.push([fc.keyframe_points[i].co.toArray(), fc.keyframe_points[i].interpolation]);
return {keys, slot: cube.animation_data.action_slot.name_display};
"#;

/// Both flags at both frames, evaluated.
const READ: &str = r#"
const cube = D.objects.get('Box');
const twin = D.objects.get('Twin');
const out = {};
for (const f of [1, 10]) {
  C.scene.frame_set(f);
  C.view_layer.update();
  out['f' + f] = {hide_render: cube.hide_render, hide_viewport: twin.hide_viewport};
}
C.scene.frame_set(1);
return out;
"#;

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
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn mean_luma(&mut self, frame: i64, dir: &std::path::Path) -> f64 {
        let out = self.ok(
            "render.frame",
            json!({"frame": frame, "engine": "CYCLES", "samples": 1, "device": "CPU",
                   "width": 64, "height": 36,
                   "path": dir.join(format!("f{frame}.png")).to_string_lossy()}),
        );
        out["stats"]["mean_luma"].as_f64().unwrap()
    }
}

#[test]
fn keyed_hide_render_hides_the_object_in_the_render() {
    let dir = std::env::temp_dir().join(format!("ba-visibility-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-visibility-keys"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({"width": 64, "height": 36}));
    h.ok("object.create", json!({"type": "cube", "name": "Box"}));
    h.ok(
        "object.create",
        json!({"type": "cube", "name": "Twin", "location": [3, 0, 0]}),
    );
    h.ok(
        "material.create",
        json!({"name": "Glow", "base_color": [1, 1, 1], "emission_color": [1, 1, 1],
               "emission_strength": 20.0, "objects": ["Box", "Twin"]}),
    );
    h.ok(
        "camera.configure",
        json!({"name": "Cam", "location": [0, -6, 0], "look_at": [0, 0, 0],
               "create_if_missing": true, "set_active": true}),
    );

    let built = h.ok("script.run", json!({"code": BUILD}));
    // Boolean channels are keyed CONSTANT, and the F-curve's slot is bound by
    // fcurve_ensure_for_datablock, which keyframe_insert goes through.
    let keys: Vec<(f64, f64, String)> = built["result"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| {
            (
                key[0][0].as_f64().unwrap(),
                key[0][1].as_f64().unwrap(),
                key[1].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            (1.0, 0.0, "CONSTANT".to_string()),
            (10.0, 1.0, "CONSTANT".to_string())
        ],
        "{built}"
    );
    assert_eq!(built["result"]["slot"], "Box", "{built}");

    let visible = h.mean_luma(1, &dir);
    let hidden = h.mean_luma(10, &dir);
    assert!(
        visible > hidden * 2.0,
        "frame 1 (visible) {visible} vs frame 10 (hidden) {hidden}"
    );

    // Both flags evaluate per frame, hide_viewport included.
    let read = h.ok("script.run", json!({"code": READ}));
    assert_eq!(
        read["result"],
        json!({"f1": {"hide_render": false, "hide_viewport": false},
               "f10": {"hide_render": true, "hide_viewport": true}}),
        "{read}"
    );
    let at_10 = h.ok("scene.object_inspect", json!({"name": "Box", "frame": 10}));
    assert_eq!(at_10["hide_render"], true, "{at_10}");

    std::fs::remove_dir_all(&dir).ok();
}
