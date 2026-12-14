//! Native CPU oracle shared with Tear. Compare the actual raster produced
//! after a mutation to an empty-store render, not just the cache statistics.
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, GpuMode};
use ba_spec::SpecRegistry;
use blender_sys::{
    BlenderEngine,
    rna::{self, Value as Arg},
};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Keep BAKU_FRAME_STORE local to a fresh test process. Tests in that process
/// reuse a single CPU engine, never initialize graphics or race on set_var.
pub fn isolated(run: impl FnOnce(&BlenderEngine)) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    if std::env::var("BA_TEST_SCENE").as_deref() == Ok(name) {
        let engine = BlenderEngine::init_default(false).unwrap();
        run(&engine);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("BA_TEST_SCENE", name)
        .env("BAKU_FRAME_STORE", dir.path().join("store"))
        .status()
        .unwrap();
    assert!(status.success(), "{name}: CPU comparison failed");
}

fn index(h: f64, kind: &str, name: &str) -> u32 {
    let ty: Value =
        serde_json::from_str(&rna::type_json((h as u64 % 65536) as u32).unwrap()).unwrap();
    ty[kind]
        .as_array()
        .unwrap()
        .iter()
        .position(|e| e[0] == name)
        .unwrap_or_else(|| panic!("{}.{} missing", ty["name"], name)) as u32
}
fn get(h: f64, name: &str) -> f64 {
    let v = rna::get(h, index(h, "props", name)).unwrap();
    assert_eq!(v.tag, rna::HANDLE, "{name}");
    v.num
}
fn set(h: f64, name: &str, arg: Arg) {
    rna::set(h, index(h, "props", name), -1, &arg).unwrap_or_else(|e| panic!("{name}: {e}"))
}
fn new(h: f64, func: &str, args: &[Arg]) -> f64 {
    rna::call(h, index(h, "funcs", func), args)
        .unwrap_or_else(|e| panic!("{func}: {e}"))
        .num
}
fn text(s: &'static CStr) -> Arg {
    Arg::text_of(rna::STRING, s)
}
fn handle(h: f64) -> Arg {
    Arg::number(rna::HANDLE, h)
}
fn first(h: f64, prop: &str) -> f64 {
    rna::coll_get(get(h, prop), 0, None).unwrap().unwrap()
}
fn object(name: &str) -> f64 {
    rna::coll_get(get(rna::root(0).unwrap(), "objects"), 0, Some(name))
        .unwrap()
        .unwrap()
}

struct Probe<'a> {
    eng: &'a BlenderEngine,
    root: tempfile::TempDir,
    store: PathBuf,
    specs: SpecRegistry,
    handlers: HandlerRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Probe<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        eng.file_reset(64, 40, 1, 24).unwrap();
        eng.op_call_json("MESH_OT_primitive_cube_add", "{}", None)
            .unwrap();
        eng.op_call_json("OBJECT_OT_camera_add", r#"{"location":[0,0,6]}"#, None)
            .unwrap();
        for (path, value) in [
            ("camera", json!("Camera")),
            ("render.engine", json!("CYCLES")),
            ("cycles.use_denoising", json!(false)),
            ("render.film_transparent", json!(true)),
            ("render.image_settings.color_mode", json!("RGBA")),
        ] {
            eng.rna_set_any_json(&format!("scene.{path}"), &value.to_string())
                .unwrap();
        }
        eng.depsgraph_update().unwrap();
        let store = PathBuf::from(std::env::var_os("BAKU_FRAME_STORE").unwrap());
        let root = tempfile::tempdir_in(store.parent().unwrap()).unwrap();
        Self {
            eng,
            root,
            store,
            specs: SpecRegistry::load_all(),
            handlers: HandlerRegistry::new(),
            state: SessionState::new("input-proof"),
            cfg: BaConfig {
                gpu: GpuMode::Off,
                cycles_device: "CPU".into(),
                ..Default::default()
            },
        }
    }
    fn fresh(&self) {
        if self.store.exists() {
            let retired = tempfile::tempdir_in(self.root.path()).unwrap();
            fs::rename(&self.store, retired.path().join("old")).unwrap();
        }
    }
    fn render(&mut self, step: i32) -> Vec<String> {
        let out = self.root.path().join("plates");
        let params = json!({"out_dir":out,"frame_start":1,"frame_end":3,"chunk_size":3,
            "frame_step":step,"device":"CPU","samples":1,"detail":true});
        let result = self
            .handlers
            .dispatch(
                "render.sequence",
                &params,
                self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap();
        eprintln!(
            "step {step}: rendered {} warnings {}",
            result["frames_rendered"], result["warnings"]
        );
        (1..=3)
            .step_by(step as usize)
            .map(|frame| {
                let pixels = image::open(ba_frames::path(&out, frame))
                    .unwrap()
                    .into_rgba8();
                ba_frames::sha256(pixels.as_raw())
            })
            .collect()
    }
    fn remove_first_blob(&self) {
        if let Ok(raw) = fs::read(self.root.path().join("plates/frames.json")) {
            let m: ba_frames::Manifest = serde_json::from_slice(&raw).unwrap();
            let blob = ba_frames::Store::new(&self.store)
                .blob(&m.frames[0])
                .unwrap();
            fs::remove_file(blob).unwrap();
        }
    }
}

/// A build is process-local. Exercise the actual handler once on each
/// side of installing an identity, keeping the Blender inputs identical.
pub fn build_change(eng: &BlenderEngine) {
    let mut p = Probe::new(eng);
    p.fresh();
    let mut render = || {
        let pixels = p.render(1);
        let read = |name| fs::read(p.root.path().join("plates").join(name)).unwrap();
        let m: ba_frames::Manifest = serde_json::from_slice(&read("frames.json")).unwrap();
        let r: ba_frames::Report = serde_json::from_slice(&read("frame-report.json")).unwrap();
        (pixels, m.frozen, r.rendered)
    };
    let (pixels, old, count) = render();
    assert_eq!(count, 3);
    assert_eq!(render().2, 0, "unchanged inputs must hit");
    ba_commands::BUILD
        .set(("test", "next", "2026-12-14"))
        .unwrap();
    let (next, new, count) = render();
    assert_eq!(old.scene, new.scene);
    assert_ne!(old.renderer, new.renderer, "renderer omitted Baku build");
    assert_eq!(count, 3, "a new build must start cold");
    assert_eq!(next, pixels);
}

pub fn constraint(eng: &BlenderEngine, distance: f64) {
    let mut p = Probe::new(eng);
    p.fresh();
    eng.op_call_json("OBJECT_OT_empty_add", "{}", None).unwrap();
    rna::begin().unwrap();
    let target = object("Empty");
    for (f, x) in [(1., 0.), (2., 1.)] {
        eng.rna_set_f32_array(r#"objects["Empty"].location"#, &[x, 0., 0.])
            .unwrap();
        rna::keyframe_insert(target, "location", 0, Some(f)).unwrap();
    }
    let c = new(
        get(object("Cube"), "constraints"),
        "new",
        &[text(c"TRANSFORM")],
    );
    set(c, "target", handle(target));
    for (name, v) in [
        ("from_max_x", 1.),
        ("from_max_y", 1.),
        ("to_max_y", distance),
    ] {
        set(c, name, Arg::number(rna::NUMBER, v));
    }
    set(c, "map_to_y_from", text(c"Y"));
    rna::end();
    eng.scene_set_frame(1).unwrap();
    let before = p.render(1);
    rna::begin().unwrap();
    set(
        first(object("Cube"), "constraints"),
        "map_to_y_from",
        text(c"X"),
    );
    rna::end();
    eng.depsgraph_update().unwrap();
    let warm = p.render(1);
    p.fresh();
    let cold = p.render(1);
    assert_ne!(before[1], cold[1], "constraint must affect frame 2");
    assert_eq!(
        warm, cold,
        "binary transform mapping was hidden from the scene key"
    );
}

pub fn driver(eng: &BlenderEngine, scale: f64) {
    let mut p = Probe::new(eng);
    p.fresh();
    rna::begin().unwrap();
    let curve = rna::driver_add(object("Cube"), "location", 0).unwrap().num;
    let driver = get(curve, "driver");
    let scene = get(rna::root(1).unwrap(), "scene");
    for (name, path) in [(c"x", c"frame_end"), (c"y", c"frame_step")] {
        let v = new(get(driver, "variables"), "new", &[]);
        set(v, "name", text(name));
        set(v, "type", text(c"SINGLE_PROP"));
        let t = first(v, "targets");
        set(t, "id_type", text(c"SCENE"));
        set(t, "id", handle(scene));
        set(t, "data_path", text(path));
    }
    let expr = CString::new(format!("{scale} * (x-y) + 0.0001 * frame")).unwrap();
    set(driver, "expression", Arg::text_of(rna::STRING, &expr));
    rna::end();
    eng.scene_set_frame(1).unwrap();
    eng.depsgraph_update().unwrap();
    let before = p.render(1);
    p.remove_first_blob();
    let repaired = p.render(1);
    let stepped = p.render(2);
    p.fresh();
    let cold = p.render(2);
    assert_ne!(cold[0], before[0], "frame_step must change the driver");
    assert_eq!(repaired, before, "a sparse repair changed frame_end");
    assert_eq!(stepped, cold, "frame_step returned stale pixels");
}

fn ply(path: &Path, x: f64) {
    let mut body = String::from(
        "ply\nformat ascii 1.0\nelement vertex 4\nproperty float x\nproperty float y\nproperty float z\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n",
    );
    for (dx, y) in [(-0.75, -1), (0.75, -1), (0.75, 1), (-0.75, 1)] {
        body.push_str(&format!("{} {y} 0\n", x + dx));
    }
    body.push_str("4 0 1 2 3\n");
    fs::write(path, body).unwrap();
}

/// A driver-free Cycles material reads the evaluated scene's RNA through
/// two View Layer attributes. The first controls strength, the second color.
pub fn attribute(eng: &BlenderEngine) {
    let mut p = Probe::new(eng);
    p.fresh();
    rna::begin().unwrap();
    let mat = new(
        get(rna::root(0).unwrap(), "materials"),
        "new",
        &[text(c"Range")],
    );
    // Newer Blender versions always enable nodes; require the tree itself.
    let _ = rna::set(
        mat,
        index(mat, "props", "use_nodes"),
        -1,
        &Arg::number(rna::BOOL, 1.),
    );
    let tree = get(mat, "node_tree");
    let nodes = get(tree, "nodes");
    let attribute = |name| {
        let node = new(nodes, "new", &[text(c"ShaderNodeAttribute")]);
        set(node, "attribute_type", text(c"VIEW_LAYER"));
        set(node, "attribute_name", text(name));
        node
    };
    let end = attribute(c"frame_end");
    let step = attribute(c"frame_step");
    let emission = new(nodes, "new", &[text(c"ShaderNodeEmission")]);
    let output = rna::coll_get(nodes, 0, Some("Material Output"))
        .unwrap()
        .unwrap_or_else(|| new(nodes, "new", &[text(c"ShaderNodeOutputMaterial")]));
    let links = get(tree, "links");
    let socket = |node, side: &str, name: &str| {
        handle(
            rna::coll_get(get(node, side), 0, Some(name))
                .unwrap()
                .unwrap(),
        )
    };
    for (from, src, to, dst) in [
        (end, "Fac", emission, "Strength"),
        (step, "Color", emission, "Color"),
        (emission, "Emission", output, "Surface"),
    ] {
        new(
            links,
            "new",
            &[socket(from, "outputs", src), socket(to, "inputs", dst)],
        );
    }
    new(
        get(get(object("Cube"), "data"), "materials"),
        "append",
        &[handle(mat)],
    );
    rna::end();
    eng.scene_set_frame(1).unwrap();
    eng.depsgraph_update().unwrap();

    let before = p.render(1);
    p.remove_first_blob();
    let repaired = p.render(1);
    let stepped = p.render(2);
    p.fresh();
    let cold = p.render(2);
    assert_eq!(
        repaired, before,
        "a sparse repair changed frame_end (attribute node)"
    );
    assert_eq!(
        stepped, cold,
        "frame_step returned stale pixels (attribute node)"
    );
}

pub fn geometry(eng: &BlenderEngine, x: f64) {
    let mut p = Probe::new(eng);
    p.fresh();
    let file = p.root.path().join("quad.ply");
    let blend = p.root.path().join("source.blend");
    ply(&file, -x);
    rna::begin().unwrap();
    let tree = new(
        get(rna::root(0).unwrap(), "node_groups"),
        "new",
        &[text(c"Import"), text(c"GeometryNodeTree")],
    );
    new(
        get(tree, "interface"),
        "new_socket",
        &[
            text(c"Geometry"),
            text(c""),
            text(c"OUTPUT"),
            text(c"NodeSocketGeometry"),
        ],
    );
    let nodes = get(tree, "nodes");
    let input = new(nodes, "new", &[text(c"GeometryNodeImportPLY")]);
    let output = new(nodes, "new", &[text(c"NodeGroupOutput")]);
    let path = CString::new(file.to_str().unwrap()).unwrap();
    set(
        first(input, "inputs"),
        "default_value",
        Arg::text_of(rna::STRING, &path),
    );
    new(
        get(tree, "links"),
        "new",
        &[
            handle(first(input, "outputs")),
            handle(first(output, "inputs")),
        ],
    );
    let modifier = new(
        get(object("Cube"), "modifiers"),
        "new",
        &[text(c"Read"), text(c"NODES")],
    );
    set(modifier, "node_group", handle(tree));
    rna::end();
    eng.depsgraph_update().unwrap();
    eng.file_save_exact(&blend).unwrap();
    let reopen = |p: &mut Probe<'_>| {
        eng.file_open(&blend).unwrap();
        p.state.inputs.rebase(eng).unwrap();
        p.render(1)
    };
    let before = reopen(&mut p);
    ply(&file, x);
    // Blender's import cache tracks modification time separately.
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3))
        .unwrap();
    let warm = reopen(&mut p);
    p.fresh();
    let cold = reopen(&mut p);
    assert_ne!(before[0], cold[0], "the PLY moved to the opposite half");
    assert_eq!(
        warm, cold,
        "geometry imported by path was treated as sealed"
    );
}
