//! script.run's `changed` covers what the scene digest cannot see (timeline markers,
//! lights, cameras, modifier parameters, scene settings) and never claims "unchanged" when
//! it could not read the pre-run scene. `files` lists the outputs a run wrote and leaves out
//! the paths it only read or kept internally.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut session = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("teartest-step1-script-digest"),
            cfg: BaConfig::default(),
        };
        session.state.python_calls.log = ba_protocol::platform::state_dir()
            .join(format!("ba-step1-script-digest-{}", std::process::id()))
            .join("python-calls.jsonl");
        session.ok("session.reset", json!({"width": 32, "height": 18}));
        session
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
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ba-step1-digest-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn count(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

#[test]
fn removing_a_timeline_marker_reports_a_change() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "cube", "name": "Box"}));
        s.ok("marker.add", json!({"name": "shot_a", "frame": 10}));
        s.ok("marker.add", json!({"name": "shot_b", "frame": 20}));
        let out = s.ok(
            "script.run",
            json!({"code": "await ba.marker.remove({name: 'shot_a'}); return 'removed'"}),
        );
        assert_eq!(out["result"], json!("removed"), "{out}");
        assert!(
            out.get("changed").is_some(),
            "a marker removal changed it: {out}"
        );
        let scenes = &out["changed"]["datablocks"]["scenes"];
        assert!(
            count(scenes, "changed") + count(scenes, "removed") + count(scenes, "added") >= 1,
            "the scene datablock changed: {out}"
        );
    });
}

#[test]
fn light_camera_and_modifier_changes_report_a_change() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "cube", "name": "Box"}));
        s.ok(
            "light.configure",
            json!({"name": "Key", "light_type": "POINT", "energy": 100.0}),
        );
        s.ok(
            "camera.configure",
            json!({"name": "Cam", "location": [4.0, -4.0, 3.0], "look_at": [0.0, 0.0, 1.0], "lens": 50.0}),
        );
        s.ok(
            "modifier.add",
            json!({"object": "Box", "type": "SUBSURF", "name": "Smooth", "props": {"levels": 1}}),
        );
        let out = s.ok(
            "script.run",
            json!({"code": "await ba.light.configure({name: 'Key', energy: 500});\nawait ba.camera.configure({name: 'Cam', lens: 85});\nawait ba.modifier.set({object: 'Box', name: 'Smooth', props: {levels: 3}});\nreturn 'tuned'"}),
        );
        assert_eq!(out["result"], json!("tuned"), "{out}");
        let changed = &out["changed"];
        assert!(changed.is_object(), "{out}");
        let datablocks = &changed["datablocks"];
        assert_eq!(count(&datablocks["lights"], "changed"), 1, "{out}");
        assert_eq!(count(&datablocks["cameras"], "changed"), 1, "{out}");
        // A modifier parameter lives in the object's DATA blocks: the object is reported too,
        // even though its transform and modifier list did not change.
        assert_eq!(count(&changed["objects"], "changed"), 1, "{out}");
        assert_eq!(changed["objects"]["changed_names"], json!(["Box"]), "{out}");
    });
}

#[test]
fn a_read_only_script_reports_no_changes() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok("object.create", json!({"type": "empty", "name": "Before"}));
        let out = s.ok(
            "script.run",
            json!({"code": "return (await ba.scene.inspect({})).objects.length"}),
        );
        assert!(
            out.get("changed").is_none() && out.get("problems").is_none(),
            "a read-only run has nothing to report: {out}"
        );
    });
}

#[test]
fn files_include_written_outputs_and_exclude_inputs() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let dir = temp_dir("files");
        let mine = dir.join("mine.blend");
        let theirs = dir.join("theirs.blend");
        let png = dir.join("frame.png");
        let frames = dir.join("frames");
        let mp4 = dir.join("shot.mp4");
        let ffmpeg = Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|out| out.status.success());

        s.ok("object.create", json!({"type": "cube", "name": "Box"}));
        s.ok(
            "camera.configure",
            json!({"name": "Cam", "location": [4.0, -4.0, 3.0], "look_at": [0.0, 0.0, 1.0], "set_active": true}),
        );
        s.ok(
            "render.configure",
            json!({"engine": "CYCLES", "samples": 1}),
        );
        s.ok("session.save", json!({"path": theirs.to_str().unwrap()}));

        let sequence = if ffmpeg {
            format!(
                "await ba.render.sequence({{out_dir: {:?}, frame_start: 1, frame_end: 2, encode_mp4: {:?}}});",
                frames.to_str().unwrap(),
                mp4.to_str().unwrap()
            )
        } else {
            String::new()
        };
        let code = format!(
            "await ba.session.save({{path: {:?}}});\nawait ba.render.frame({{path: {:?}, file_format: 'PNG', samples: 1}});\n{sequence}\nconst snap = await ba.snapshot.save({{name: 'step1'}});\nawait ba.session.open({{path: {:?}}});\nreturn snap.path;",
            mine.to_str().unwrap(),
            png.to_str().unwrap(),
            theirs.to_str().unwrap()
        );
        let out = s.ok("script.run", json!({"code": code, "timeout_ms": 120000}));
        let snapshot = out["result"].as_str().expect("snapshot path").to_string();
        let files: Vec<String> = out["files"]
            .as_array()
            .expect("files")
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        let listed = |path: &Path| files.iter().any(|file| Path::new(file) == path);

        assert!(listed(&mine), "session.save's output: {out}");
        assert!(listed(&png), "render.frame's PNG: {out}");
        if ffmpeg {
            assert!(listed(&mp4), "render.sequence's video_path: {out}");
        }
        assert!(
            !listed(Path::new(&snapshot)),
            "snapshot.save's internal .blend: {out}"
        );
        assert!(!listed(&theirs), "session.open's input .blend: {out}");
        let _ = fs::remove_dir_all(&dir);
    });
}
