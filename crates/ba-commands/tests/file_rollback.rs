//! The files Baku writes roll back with the scene: a failed atomic script.run puts every file its
//! image.save and fs.write overwrote back byte for byte and removes every file they created, and
//! the images showing them show the restored pixels; snapshot.restore puts them back as they were
//! at the snapshot, leaving (and reporting) a file changed outside Baku since Baku wrote it. A
//! previous state an atomic run cannot keep refuses the write before the file is touched; a run
//! that writes no file keeps nothing and makes no store.
//!
//! No GPU: the bake runs Cycles on the CPU.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine, name: &str) -> Self {
        let mut s = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(name),
            cfg: BaConfig {
                gpu: ba_protocol::GpuMode::Off,
                cycles_device: "CPU".into(),
                ..BaConfig::default()
            },
        };
        s.ok("session.reset", json!({}));
        s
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

    fn run(&mut self, code: &str, params: Value) -> Value {
        self.ok("script.run", json!({"code": code, "params": params}))["result"].clone()
    }

    fn fail(&mut self, code: &str, params: Value, root: Option<&Path>) -> CommandError {
        let mut call = json!({"code": code, "params": params});
        if let Some(root) = root {
            call["root"] = json!(root);
        }
        self.call("script.run", call).expect_err("the run fails")
    }

    fn store(&self) -> PathBuf {
        self.state.scratch_dir.join("file-preimages")
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ba-file-rollback-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

/// An image of one colour, `name`, 4x4, saved at `path` and loaded back as image `as_name`.
const MAKE: &str = "const make = (name, rgba) => { const img = D.images.new(name, 4, 4); \
    const px = []; for (let i = 0; i < 16; i++) px.push(...rgba); img.pixels = px; return img; };";

/// The first pixel of image `name`, rounded to 8 bits.
fn first_pixel(s: &mut Session<'_>, name: &str) -> Value {
    s.run(
        "return Array.from(D.images.get(params.name).pixels).slice(0, 4).map(v => Math.round(v * 255));",
        json!({"name": name}),
    )
}

/// A red PNG at `path`, saved without a restore point, and loaded into the scene as "Tex".
fn red_texture(s: &mut Session<'_>, path: &Path) -> Vec<u8> {
    s.run(
        &format!("{MAKE} make('Red', [1, 0, 0, 1]); await ba.image.save({{image: 'Red', path: params.path}}); D.images.load(params.path).name = 'Tex';"),
        json!({"path": path}),
    );
    std::fs::read(path).unwrap()
}

#[test]
fn a_failed_atomic_run_puts_an_overwritten_texture_back_and_the_image_shows_it() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-overwrite");
        let d = dir("overwrite");
        let tex = d.join("tex.png");
        let before = red_texture(&mut s, &tex);
        // image.save writes as Image.save_render does, through the scene's view transform.
        let red = first_pixel(&mut s, "Tex");
        let err = s.fail(
            &format!("{MAKE} make('Blue', [0, 0, 1, 1]); await ba.image.save({{image: 'Blue', path: params.path}}); const t = D.images.get('Tex'); t.reload(); if (t.pixels[2] <= t.pixels[0]) throw Error('not overwritten'); throw Error('boom');"),
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("boom"), "{err:?}");
        assert_eq!(
            std::fs::read(&tex).unwrap(),
            before,
            "the texture's bytes are back"
        );
        let details = err.details.clone().unwrap_or_default();
        assert_eq!(details["files"]["restored"], json!([tex]), "{details}");
        assert_eq!(first_pixel(&mut s, "Tex"), red);
        assert!(!s.store().exists(), "nothing is kept once the run is over");
    });
}

#[test]
fn a_failed_atomic_run_removes_the_files_it_created() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-create");
        let d = dir("create");
        s.run(&format!("{MAKE} make('Green', [0, 1, 0, 1]);"), json!({}));
        let (note, png) = (d.join("notes/run.txt"), d.join("out/new.png"));
        let err = s.fail(
            "fs.write('notes/run.txt', 'hello'); await ba.image.save({image: 'Green', path: params.png}); throw Error('boom');",
            json!({"png": png}),
            Some(&d),
        );
        assert!(err.message.contains("boom"), "{err:?}");
        assert!(!note.exists() && !png.exists());
        assert!(
            !d.join("notes").exists() && !d.join("out").exists(),
            "the directories they made go too"
        );
        let details = err.details.clone().unwrap_or_default();
        assert_eq!(
            details["files"]["removed"].as_array().map(Vec::len),
            Some(2),
            "{details}"
        );
        // atomic: false keeps them.
        s.call(
            "script.run",
            json!({"code": "fs.write('kept.txt', 'kept'); throw Error('boom');", "atomic": false, "root": d}),
        )
        .unwrap_err();
        assert_eq!(std::fs::read_to_string(d.join("kept.txt")).unwrap(), "kept");
    });
}

/// A bake reaches disk through image.save (Blender 5.3 bakes into image buffers only).
#[test]
fn a_baked_image_saved_over_a_texture_is_undone_by_a_failed_atomic_run() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-bake");
        let d = dir("bake");
        let tex = d.join("bake.png");
        let before = red_texture(&mut s, &tex);
        let err = s.fail(
            "C.scene.render.engine = 'CYCLES'; C.scene.cycles.samples = 1; C.scene.cycles.device = 'CPU';\
             bpy.ops.mesh.primitive_plane_add({}); const ob = C.active_object;\
             const mat = D.materials.new('M'); mat.use_nodes = true; ob.data.materials.append(mat);\
             const bk = D.images.new('Bk', 8, 8); const n = mat.node_tree.nodes.new('ShaderNodeTexImage'); n.image = bk; mat.node_tree.nodes.active = n;\
             const emit = mat.node_tree.nodes.get('Principled BSDF'); emit.inputs.get('Emission Color').default_value = [0, 1, 0, 1]; emit.inputs.get('Emission Strength').default_value = 1;\
             bpy.ops.object.bake({type: 'EMIT'});\
             await ba.image.save({image: 'Bk', path: params.path}); throw Error('boom');",
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("boom"), "{err:?}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
    });
}

#[test]
fn snapshot_restore_puts_a_texture_back_and_reloads_the_image() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-snapshot");
        let d = dir("snapshot");
        let tex = d.join("tex.png");
        let before = red_texture(&mut s, &tex);
        let red = first_pixel(&mut s, "Tex");
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok("snapshot.save", json!({"name": "before"}));
        s.ok("image.save", json!({"image": "Blue", "path": tex}));
        assert_ne!(std::fs::read(&tex).unwrap(), before);
        s.run("D.images.get('Tex').reload();", json!({}));
        assert_ne!(first_pixel(&mut s, "Tex"), red);
        let out = s.ok("snapshot.restore", json!({"name": "before"}));
        assert_eq!(out["files"]["restored"], json!([tex]), "{out}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        assert_eq!(first_pixel(&mut s, "Tex"), red);
        // Still there to restore again after more writes.
        s.ok("image.save", json!({"image": "Blue", "path": tex}));
        s.ok("snapshot.restore", json!({"name": "before"}));
        assert_eq!(std::fs::read(&tex).unwrap(), before);
    });
}

#[test]
fn snapshot_restore_leaves_a_file_changed_outside_baku_and_says_so() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-outside");
        let d = dir("outside");
        let tex = d.join("tex.png");
        red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok("snapshot.save", json!({"name": "before"}));
        s.ok("image.save", json!({"image": "Blue", "path": tex}));
        std::fs::write(&tex, b"changed by another program").unwrap();
        let out = s.ok("snapshot.restore", json!({"name": "before"}));
        assert_eq!(out["files"]["changed_outside"], json!([tex]), "{out}");
        assert_eq!(std::fs::read(&tex).unwrap(), b"changed by another program");
    });
}

#[test]
fn a_state_the_run_cannot_keep_refuses_the_write_before_touching_the_file() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-cap");
        let d = dir("cap");
        let tex = d.join("tex.png");
        let before = red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok(
            "config.set",
            json!({"file_rollback_max_bytes": 1, "persist": false}),
        );
        let err = s.fail(
            "await ba.image.save({image: 'Blue', path: params.path}); return 'saved';",
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("file_rollback_max_bytes"), "{err:?}");
        assert_eq!(
            std::fs::read(&tex).unwrap(),
            before,
            "the file was not touched"
        );
        std::fs::write(d.join("old.txt"), "old").unwrap();
        let err = s.fail("fs.write('old.txt', 'new'); return 1;", json!({}), Some(&d));
        assert!(err.message.contains("file_rollback_max_bytes"), "{err:?}");
        assert_eq!(std::fs::read_to_string(d.join("old.txt")).unwrap(), "old");
        // A file that does not exist yet needs no bytes kept: it is written.
        s.run(
            "await ba.image.save({image: 'Blue', path: params.path});",
            json!({"path": d.join("fresh.png")}),
        );
        assert!(d.join("fresh.png").is_file());
    });
}

/// The fast path: an atomic run that writes no file, with or without a snapshot, keeps nothing
/// and makes no store.
#[test]
fn a_run_that_writes_no_file_keeps_nothing() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-fast");
        s.fail(
            "C.scene.frame_current = 3; throw Error('boom');",
            json!({}),
            None,
        );
        s.run("C.scene.frame_current = 4;", json!({}));
        assert!(!s.store().exists());
        s.ok("snapshot.save", json!({"name": "s"}));
        s.fail(
            "C.scene.frame_current = 5; throw Error('boom');",
            json!({}),
            None,
        );
        let out = s.ok("snapshot.restore", json!({"name": "s"}));
        assert!(!s.store().exists());
        assert!(out.get("files").is_none(), "{out}");
    });
}
