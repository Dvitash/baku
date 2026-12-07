//! Compact results: commands with a compact form leave out unset fields, defaults, echoes and
//! listings unless asked with detail: true; whatever information they leave out is named in
//! more, with a call that returns it; inside script.run their calls get the full result unless
//! a call passes detail: false. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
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
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            &self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    /// The compact and the full result of the same call, each in a fresh copy of the scene, and
    /// what the compact result's more call returns right after it (null without more).
    fn both(&mut self, cmd: &str, params: Value) -> (Value, Value, Value) {
        self.ok("snapshot.save", json!({"name": "before"}));
        let compact = self.ok(cmd, params.clone());
        let followed = match compact.get("more") {
            Some(more) => self.follow(&more.clone()),
            None => Value::Null,
        };
        self.ok("snapshot.restore", json!({"name": "before"}));
        let mut full_params = params;
        full_params["detail"] = json!(true);
        let full = self.ok(cmd, full_params);
        self.ok("snapshot.restore", json!({"name": "before"}));
        (compact, full, followed)
    }

    /// The more hint's call returns what the compact result left out.
    fn follow(&mut self, more: &Value) -> Value {
        let command = more["command"].as_str().expect("more.command");
        self.ok(command, more["params"].clone())
    }
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

#[test]
fn compact_results_detail_and_more() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-compact-results"),
        cfg: BaConfig {
            gpu: ba_protocol::GpuMode::Off,
            cycles_device: "CPU".into(),
            ..BaConfig::default()
        },
    };
    h.ok("session.reset", json!({}));
    h.ok("object.create", json!({"type": "empty", "name": "Root"}));
    for i in 0..105 {
        h.ok(
            "object.create",
            json!({"type": "empty", "name": format!("E{i:03}")}),
        );
    }
    h.ok(
        "object.create",
        json!({"type": "camera", "name": "Cam", "location": [1.0, 2.0, 3.0]}),
    );
    h.ok("material.create", json!({"name": "Base"}));

    // object.create: no echo, unset or default fields; the full summary with detail.
    let (compact, full, _) = h.both("object.create", json!({"type": "cube", "name": "Box"}));
    assert_eq!(
        compact,
        json!({"name": "Box", "type": "MESH", "data": "Box", "vertices": 8, "edges": 12, "polygons": 6})
    );
    assert_eq!(full["primitive"], "cube");
    assert_eq!(full["scale"], json!([1.0, 1.0, 1.0]));
    assert_eq!(full["parent"], Value::Null);
    // A value that differs from its default stays.
    let set = h.ok(
        "object.set",
        json!({"name": "Cam", "parent": "Root", "custom_props": {"k": 2.5}}),
    );
    assert_eq!(set["parent"], "Root", "{set}");
    assert_eq!(set["custom_props"], json!({"k": 2.5}), "{set}");
    assert_eq!(set["location"], json!([1.0, 2.0, 3.0]), "{set}");
    let (compact, full, _) = h.both("object.duplicate", json!({"name": "Cam"}));
    assert!(
        compact.get("source").is_none() && full["source"] == "Cam",
        "{compact} {full}"
    );

    // scene.inspect without a filter: the overview, no object rows, and more says so.
    let (compact, full, followed) = h.both("scene.inspect", json!({}));
    let total = full["objects"].as_array().unwrap().len();
    assert!(compact.get("objects").is_none(), "{compact}");
    assert!(
        compact["collections"].is_array() && compact["counts"].is_object(),
        "{compact}"
    );
    let more = compact["more"].clone();
    assert!(
        more["omitted"].as_str().unwrap().contains("own row"),
        "{more}"
    );
    assert_eq!(followed["objects"].as_array().unwrap().len(), total);
    assert!(followed["collections"].is_array());
    // A filtered call lists rows: capped at 100 without a limit, lists left out, in more.
    let (compact, _, followed) = h.both("scene.inspect", json!({"type_filter": ["EMPTY"]}));
    assert_eq!(compact["objects"].as_array().unwrap().len(), 100);
    let empties = followed["objects"].as_array().unwrap().len();
    assert_eq!(compact["objects_omitted"], json!(empties - 100));
    assert!(compact.get("collections").is_none(), "{compact}");
    assert!(
        compact["more"]["omitted"]
            .as_str()
            .unwrap()
            .contains("object rows"),
        "{}",
        compact["more"]
    );
    let rows = compact["objects"].as_array().unwrap();
    let row = rows.iter().find(|r| r["name"] == "E000").expect("E000 row");
    assert_eq!(keys(row), vec!["name", "type"], "{row}");
    let cam = h.ok("scene.inspect", json!({"type_filter": ["CAMERA"]}))["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "Cam")
        .cloned()
        .expect("Cam row");
    assert_eq!(cam["parent"], "Root", "{cam}");
    // A limit is respected without a cap.
    let limited = h.ok("scene.inspect", json!({"limit": 3}));
    assert_eq!(limited["objects"].as_array().unwrap().len(), 3);
    assert!(limited.get("objects_omitted").is_none());

    // nodegraph.apply: counts and what changed; the listing via nodegraph.inspect.
    let request = json!({"target": "Base", "target_type": "material", "mode": "patch",
        "nodes": [{"name": "Noise", "type": "ShaderNodeTexNoise"}]});
    let (compact, full, followed) = h.both("nodegraph.apply", request);
    assert_eq!(compact["created_nodes"], json!(["Noise"]), "{compact}");
    assert!(compact.get("nodes").is_none() && full["nodes"].is_array());
    let listing = followed;
    assert!(
        listing["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["name"] == "Noise"),
        "{listing}"
    );

    // material.create, camera.configure, light.configure, rig.define_controls: defaults left out.
    let (compact, full, _) = h.both(
        "material.create",
        json!({"name": "Red", "base_color": [1.0, 0.0, 0.0, 1.0]}),
    );
    assert_eq!(
        keys(&compact["principled"]),
        vec!["base_color"],
        "{compact}"
    );
    assert_eq!(full["principled"]["roughness"], json!(0.5));
    let (compact, full, _) = h.both("camera.configure", json!({"name": "Cam", "lens": 35.0}));
    assert_eq!(compact["lens"], json!(35.0));
    assert!(
        compact.get("clip_start").is_none() && full.get("clip_start").is_some(),
        "{compact}"
    );
    let (compact, full, _) = h.both(
        "light.configure",
        json!({"name": "Key", "light_type": "POINT", "energy": 50.0}),
    );
    assert!(
        compact.get("color").is_none() && full["color"].is_array(),
        "{compact}"
    );
    let (compact, full, _) = h.both(
        "rig.define_controls",
        json!({"object": "Root", "controls": [{"name": "lift", "default": 0.5, "min": 0.0, "max": 1.0}]}),
    );
    assert!(
        compact["controls"][0].get("step").is_none() && full["controls"][0].get("step").is_some()
    );

    // render.contact_sheet: the sheet, its cells and what it shows; the rest via more.
    let dir = std::env::temp_dir().join(format!("ba_compact_sheet_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for frame in 1..=2 {
        image::RgbImage::from_pixel(32, 18, image::Rgb([200, 100, 50]))
            .save(dir.join(format!("f_{frame:04}.png")))
            .unwrap();
    }
    let sheet = json!({"images": dir, "path": dir.join("sheet.png")});
    let (compact, full, followed) = h.both("render.contact_sheet", sheet.clone());
    assert!(
        compact["cells"].is_string() && compact["frames"] == json!([1, 2]),
        "{compact}"
    );
    assert!(
        compact.get("tile_width").is_none() && full["tile_width"].is_number(),
        "{compact}"
    );
    assert!(
        followed["tile_width"].is_number() && followed["labels"].is_array(),
        "{followed}"
    );
    // The projection itself only leaves things out (P-CMP-1 for the sheet): run it over the full
    // report and every field it keeps still equals the full one, it invents no field and no null,
    // and it leaves exactly the shape the dispatched compact call returned. cache is the one field
    // it reduces, to the tiles rendered and reused.
    let mut projected = full.clone();
    ba_commands::compact::compact("render.contact_sheet", &sheet, &mut projected);
    assert_eq!(keys(&projected), keys(&compact), "{projected}");
    for key in keys(&projected) {
        assert!(
            key == "more" || key == "cache" || projected[key] == full[key],
            "compaction changed {key}: {} != {}",
            projected[key],
            full[key]
        );
        assert!(
            !projected[key].is_null(),
            "compaction invented a null {key}: {projected}"
        );
    }

    // A rendered sheet (Cycles on the CPU, so this stays GPU-free) reports more than one composed
    // from images: what it rendered with and whether it was this session's first render. Those
    // are left out of the compact form, so the full report and the more call must carry them.
    // The GPU sheet tests (contact_sheet_auto_gpu, contact_sheet_shots_gpu, gpu_cold_shaders) read
    // them and are #[ignore]d, so nothing but this pins their shape in CI.
    h.ok("rna.set", json!({"path": "scene.camera", "value": "Cam"}));
    h.ok(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 1}),
    );
    let (compact, full, followed) = h.both(
        "render.contact_sheet",
        json!({"frames": [1], "cols": 1, "tile_width": 16, "tile_height": 16,
               "label_position": "none", "path": dir.join("rendered.png")}),
    );
    for key in [
        "preset",
        "engine",
        "first_render_in_session",
        "tile_width",
        "tile_height",
        "labels",
    ] {
        assert!(compact.get(key).is_none(), "compact keeps {key}: {compact}");
        assert!(
            full.get(key).is_some_and(|v| !v.is_null()),
            "detail: true must report {key}: {full}"
        );
        assert!(
            followed.get(key).is_some_and(|v| !v.is_null()),
            "more must return {key}: {followed}"
        );
    }
    assert_eq!(full["preset"], "scene", "{full}");
    assert_eq!(full["engine"], "CYCLES", "{full}");
    // A boolean either way: the compact call above already rendered in this session.
    assert!(full["first_render_in_session"].is_boolean(), "{full}");
    let _ = std::fs::remove_dir_all(&dir);

    // Inside script.run calls get full results, unless a call passes detail: false.
    let out = h.ok(
        "script.run",
        json!({"code": "const a = await ba.scene.inspect({}); const b = await ba.scene.inspect({detail: false}); return [a.objects.length, a.collections ? 1 : 0, b.objects ? 1 : 0, b.collections ? 1 : 0];"}),
    );
    assert_eq!(out["result"], json!([total, 1, 0, 1]), "{out}");
}
