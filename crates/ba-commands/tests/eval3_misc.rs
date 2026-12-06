//! Eval round 3 regressions: snapshot.diff ignores float sign/noise after object.transform +
//! object.drop (which keeps the rotation it does not change), scene.inspect reports the active
//! engine's samples, and rna.set scene.frame_current is a frame change that switches the
//! marker-bound camera; camera.fit warns when F-curves or drivers set the channel it fits.
//! GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

/// One Blender per process, so every case shares one test.
#[test]
fn diff_samples_and_frame_camera() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-r2-eval3-misc");
    let mut cfg = BaConfig::default();
    let mut ok = |cmd: &str, params: Value| -> Value {
        let out = handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"));
        let errors = ba_spec::validate_params(&out, &specs.get(cmd).unwrap().result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} result vs schema: {errors:?}\n{out}"
        );
        out
    };
    ok("session.reset", json!({}));

    // snapshot.diff after object.transform + object.drop: only the location changed.
    ok(
        "object.create",
        json!({"type": "plane", "name": "Ground", "scale": [20.0, 20.0, 1.0]}),
    );
    ok(
        "object.create",
        json!({"type": "uv_sphere", "name": "Orb", "location": [0.0, 0.0, 4.0]}),
    );
    ok("snapshot.save", json!({"name": "before"}));
    ok(
        "object.transform",
        json!({"name": "Orb", "location": [1.0, 2.0, 6.0], "rotation_degrees": [0.0, 0.0, 0.0]}),
    );
    ok("object.drop", json!({"name": "Orb"}));
    // The drop writes no -0.0 rotation (Blender's matrix decomposition would).
    let rotation = ok(
        "rna.get",
        json!({"path": "objects[\"Orb\"].rotation_euler"}),
    )["value"]
        .clone();
    let signs: Vec<bool> = rotation
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap().is_sign_negative())
        .collect();
    assert_eq!(signs, [false; 3], "{rotation}");
    let diff = ok("snapshot.diff", json!({"name": "before"}));
    let orb = diff["modified"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "Orb")
        .unwrap_or_else(|| panic!("Orb not modified: {diff}"));
    let fields: Vec<&String> = orb["changes"].as_object().unwrap().keys().collect();
    assert_eq!(fields, ["location"], "{diff}");

    // scene.inspect / scene.validate: the samples of the active engine.
    ok(
        "render.configure",
        json!({"engine": "CYCLES", "cycles_device": "CPU"}),
    );
    ok(
        "rna.set",
        json!({"path": "scene.cycles.samples", "value": 512}),
    );
    ok(
        "rna.set",
        json!({"path": "scene.eevee.taa_render_samples", "value": 64}),
    );
    for compact in [false, true] {
        let inspect = ok("scene.inspect", json!({"compact": compact}));
        assert_eq!(inspect["engine"], "CYCLES");
        assert_eq!(inspect["samples"], 512, "compact={compact}");
    }
    ok("render.configure", json!({"engine": "BLENDER_EEVEE"}));
    assert_eq!(ok("scene.inspect", json!({}))["samples"], 64);

    // rna.set scene.frame_current switches to the camera the markers select at that frame.
    for (name, x) in [("CamA", 0.0), ("CamB", 10.0)] {
        ok(
            "object.create",
            json!({"type": "camera", "name": name, "location": [x, -10.0, 2.0]}),
        );
    }
    // A pointer write reports the property's type and target struct, as rna.get does.
    let set = ok("rna.set", json!({"path": "scene.camera", "value": "CamA"}));
    assert_eq!(
        (&set["type"], &set["rna_type"], &set["fixed_type"]),
        (&json!("POINTER"), &json!("POINTER"), &json!("Object")),
        "{set}"
    );
    let get = ok("rna.get", json!({"path": "scene.camera"}));
    assert_eq!(
        (&get["rna_type"], &get["fixed_type"]),
        (&json!("POINTER"), &json!("Object"))
    );
    ok(
        "marker.add",
        json!({"name": "a", "frame": 1, "camera": "CamA"}),
    );
    ok(
        "marker.add",
        json!({"name": "b", "frame": 20, "camera": "CamB"}),
    );
    let set = ok(
        "rna.set",
        json!({"path": "scene.frame_current", "value": 25}),
    );
    assert_eq!(set["camera"], "CamB", "{set}");
    let inspect = ok("scene.inspect", json!({"compact": true}));
    assert_eq!(
        (inspect["frame_current"].clone(), inspect["camera"].clone()),
        (json!(25), json!("CamB"))
    );
    let set = ok(
        "rna.set",
        json!({"path": "scene.frame_current", "value": 5}),
    );
    assert_eq!(set["camera"], "CamA", "{set}");
    assert_eq!(ok("scene.inspect", json!({}))["camera"], "CamA");
    // camera.fit warns when animation sets the channel it fits, on a dry run and when applied.
    ok(
        "object.create",
        json!({"type": "cube", "name": "Target", "location": [0.0, 20.0, 0.0]}),
    );
    ok(
        "object.create",
        json!({"type": "camera", "name": "FitCam", "location": [0.0, 0.0, 0.0], "rotation_degrees": [90.0, 0.0, 0.0]}),
    );
    let mut fit = |mode: &str, apply: bool| {
        let out = ok(
            "camera.fit",
            json!({"camera": "FitCam", "objects": ["Target"], "mode": mode, "apply": apply}),
        );
        out.get("warnings").cloned()
    };
    assert_eq!(fit("distance", false), None);
    assert_eq!(fit("lens", false), None);
    let setup = eng
        .python_exec(
            "import bpy\ncam = bpy.data.objects['FitCam']\ncam.keyframe_insert('location', frame=1)\nresult = True",
        )
        .expect("key location");
    assert!(!setup.contains("Traceback"), "{setup}");
    for apply in [false, true] {
        let warnings = fit("distance", apply)
            .expect("animated location warns")
            .to_string();
        assert!(
            warnings.contains("location[0] F-curve") && warnings.contains("location[2] F-curve"),
            "{warnings}"
        );
        assert!(warnings.contains("Key the fitted value"), "{warnings}");
    }
    assert_eq!(
        fit("lens", false),
        None,
        "location keys do not affect a lens fit"
    );
    let setup = eng
        .python_exec(
            "import bpy\nbpy.data.objects['FitCam'].data.keyframe_insert('lens', frame=1)\nresult = True",
        )
        .expect("key lens");
    assert!(!setup.contains("Traceback"), "{setup}");
    let warnings = fit("lens", true).expect("animated lens warns").to_string();
    assert!(warnings.contains("lens[0] F-curve"), "{warnings}");
    let setup = eng
        .python_exec(
            "import bpy\ncam = bpy.data.objects['FitCam']\ncam.data.animation_data.action = None\n\
             cam.data.driver_add('lens').driver.expression = '50'\nresult = True",
        )
        .expect("drive lens");
    assert!(!setup.contains("Traceback"), "{setup}");
    let warnings = fit("lens", false).expect("driven lens warns").to_string();
    assert!(
        warnings.contains("lens[0] driver") && !warnings.contains("F-curve"),
        "{warnings}"
    );

    // Other paths are plain writes.
    assert!(
        ok("rna.set", json!({"path": "scene.frame_end", "value": 40}))
            .get("camera")
            .is_none()
    );
}
