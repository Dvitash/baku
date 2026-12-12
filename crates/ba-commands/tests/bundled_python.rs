//! The lib ships Blender's Python without its interpreter executable (tools/build-blender.sh
//! leaves it out: nothing in Baku runs it, libbaku embeds Python). The embedded Python starts
//! without looking for it and without a warning, sys.executable is None, the standard library
//! comes from the bundle, and the exporters written in Python (glTF, FBX) still work.
#![cfg(all(unix, feature = "script"))]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::io::Read;
use std::os::fd::AsRawFd;

/// Run f with this process's stderr (fd 2) going to a file; f's result and what it wrote.
fn capture_stderr<R>(f: impl FnOnce() -> R) -> (R, String) {
    let path = std::env::temp_dir().join(format!("ba-bundled-python-{}.err", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let saved = unsafe { libc::dup(2) };
    assert!(saved >= 0);
    assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), 2) }, 2);
    let result = f();
    assert_eq!(unsafe { libc::dup2(saved, 2) }, 2);
    unsafe { libc::close(saved) };
    let mut text = String::new();
    std::fs::File::open(&path)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    let _ = std::fs::remove_file(&path);
    (result, text)
}

#[test]
fn bundled_python_has_no_interpreter_and_exports_still_work() {
    let (eng, stderr) =
        capture_stderr(|| BlenderEngine::init_default(false).expect("ba_init failed"));
    assert!(
        !stderr.contains("Unable to find the Python binary"),
        "{stderr}"
    );

    // The lib tree this process loaded has no interpreter.
    let lib_dir = blender_sys::loaded_lib_path()
        .parent()
        .expect("lib dir")
        .to_path_buf();
    let python = lib_dir.join("5.3/python");
    assert!(
        python.join("lib").is_dir(),
        "no bundled Python at {}",
        python.display()
    );
    let interpreters: Vec<String> = std::fs::read_dir(python.join("bin"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("python"))
        .collect();
    assert_eq!(
        interpreters,
        Vec::<String>::new(),
        "in {}",
        python.join("bin").display()
    );

    // Nor what the trim takes out: the static libpython, build tools, unused bindings and add-ons.
    fn archives(dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                archives(&path, out);
            } else if path.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with("libpython") && n.ends_with(".a")
            }) {
                out.push(path.display().to_string());
            }
        }
    }
    let mut left = Vec::new();
    archives(&python, &mut left);
    let stdlib = python.join("lib/python3.13");
    for name in [
        "site-packages/pxr",
        "site-packages/MaterialX",
        "site-packages/Cython",
        "site-packages/pip",
        "site-packages/setuptools",
        "ensurepip",
        "pydoc_data",
    ] {
        if stdlib.join(name).exists() {
            left.push(name.to_string());
        }
    }
    let addons = lib_dir.join("5.3/scripts/addons_core");
    for name in [
        "rigify",
        "hydra_storm",
        "viewport_vr_preview",
        "ui_translate",
        "node_wrangler",
    ] {
        if addons.join(name).exists() {
            left.push(format!("addons_core/{name}"));
        }
    }
    assert_eq!(
        left,
        Vec::<String>::new(),
        "trimmed parts of {}",
        lib_dir.display()
    );

    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("test-bundled-python");
    let mut cfg = BaConfig::default();
    let root = std::env::temp_dir().join(format!("ba-bundled-python-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut run = |code: &str| -> Value {
        let params = json!({"code": code, "params": {"dir": root}, "full_result": true});
        handlers
            .dispatch("script.run", &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{code}: {e:?}"))["result"]
            .clone()
    };

    // Blender's own system report (a Python operator): no binary, the bundled standard library.
    run("bpy.ops.wm.sysinfo({filepath: params.dir + '/sysinfo.txt'}); return null;");
    let sysinfo = std::fs::read_to_string(root.join("sysinfo.txt")).unwrap();
    assert!(sysinfo.contains("binary path: None"), "{sysinfo}");
    let stdlib = format!("'{}'", python.join("lib/python3.13").display());
    assert!(
        sysinfo.contains(&stdlib),
        "no {stdlib} in sys.path: {sysinfo}"
    );

    // glTF (binary) and FBX: Python exporters, run by the embedded interpreter.
    run("await ba.session.reset({});\n\
         const me = D.meshes.new('M');\n\
         me.from_pydata([[0,0,0],[1,0,0],[0,1,0]], [], [[0,1,2]]);\n\
         C.scene.collection.objects.link(D.objects.new('Tri', me));\n\
         await ba.asset.export({path: params.dir + '/tri.glb', objects: ['Tri']});\n\
         await ba.asset.export({path: params.dir + '/tri.fbx', objects: ['Tri']});\n\
         return null;");
    let glb = std::fs::read(root.join("tri.glb")).unwrap();
    let fbx = std::fs::read(root.join("tri.fbx")).unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(&glb[..4], b"glTF", "GLB magic");
    assert!(fbx.starts_with(b"Kaydara FBX Binary"), "FBX header");
}
