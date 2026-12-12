//! Baku runs no code a user or a file brings. script.run runs Blender's own operators, those
//! Blender writes in Python included (mesh.primitive_torus_add, object.align, ...), and refuses
//! the ones that can run code: Python operators of the audited blocked set (they run strings or
//! .py files, enable add-ons or extensions, change preferences or auto-run, or start programs),
//! native operators that run Python, and Python operators that are not Blender's own
//! (tests/no_python_foreign.rs). The scripts a .blend carries (registered text blocks, Python
//! drivers beyond the restricted check, Freestyle style modules) never run, whatever opens it.
//! The vectors are the security audit's (SECURITY_AUDIT_DEV.md, sec_audit_suite.py), each of
//! which ran Python on v0.5.0. The blocked set is checked against the bundled operator sources,
//! so a Blender upgrade cannot add an operator that runs code without the test failing.
//! GPU-free; the tests share the process's one engine (blender_sys::shared_engine).
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const REFUSED: &str = "so Baku refuses it";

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
            state: SessionState::new("teartest-no-python"),
            cfg: BaConfig::default(),
        };
        session.ok("session.reset", json!({}));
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

    fn run(&mut self, code: &str, params: Value) -> Result<Value, CommandError> {
        self.call("script.run", json!({"code": code, "params": params}))
    }

    /// `code` stops at a refused operator, with the hint.
    fn refused(&mut self, code: &str, params: Value) {
        let err = self.refused_message(code, params);
        assert!(
            err.fix_hint
                .as_deref()
                .is_some_and(|hint| hint.contains("Blender's own operators work")),
            "{code}: {err:?}"
        );
    }

    /// `code` stops at a refused operator (a poll: not a call, so the run's error carries the
    /// message only).
    fn refused_message(&mut self, code: &str, params: Value) -> CommandError {
        let err = self
            .run(code, params)
            .expect_err(&format!("{code}: not refused"));
        assert!(err.message.contains(REFUSED), "{code}: {err:?}");
        err
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ba-no-python-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Python source that writes `marker`.
fn writes(marker: &Path) -> String {
    format!("open({:?}, 'w').write('ran')\n", marker.to_string_lossy())
}

/// The audit's vectors through Blender's own Python operators: exec() of a value (B1),
/// import_module + exec() (B2), a key configuration's .py run (B7), an add-on enabled (C2), the
/// operator-preset and node-settings eval()s, and the poll of a blocked one.
#[test]
fn blocked_python_operators_are_refused() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let dir = temp_dir("blocked");
        let marker = dir.join("ran.txt");
        let py = dir.join("any.py");
        std::fs::write(&py, writes(&marker)).unwrap();
        let p = json!({"py": py, "marker": marker.to_string_lossy(), "dir": dir});
        let payload = "(__import__('pathlib').Path(\" + JSON.stringify(params.marker) + \").write_text('ran'), 1)[1]";

        s.refused(
            &format!("bpy.ops.wm.context_set_value({{data_path: 'scene.frame_current', value: \"{payload}\"}});"),
            p.clone(),
        );
        s.refused(
            "bpy.ops.wm.context_toggle({module: 'os', data_path: 'name'});",
            p.clone(),
        );
        s.refused(
            "bpy.ops.preferences.keyconfig_import({filepath: params.py});",
            p.clone(),
        );
        s.refused(
            "bpy.ops.preferences.addon_enable({module: 'evil_addon'});",
            p.clone(),
        );
        s.refused(
            "bpy.ops.script.execute_preset({filepath: params.py, menu_idname: 'RENDER_MT_preset'});",
            p.clone(),
        );
        s.refused(
            &format!("bpy.ops.node.add_node({{type: 'ShaderNodeMath', settings: [{{name: 'operation', value: \"{payload}\"}}]}});"),
            p.clone(),
        );
        s.refused("bpy.ops.wm.url_open({url: 'file:///'});", p.clone());
        s.refused_message("return bpy.ops.wm.context_set_value.poll();", p.clone());
        // Spelled as Blender's idname too.
        s.refused(
            "bpy.ops['wm']['context_set_value']({data_path: 'scene.frame_current', value: '1'});",
            p.clone(),
        );
        assert!(!marker.exists(), "Python ran");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// Blender's own Python operators that run no code work as in Blender: a torus with its UVs,
/// randomized transforms, a subdivision modifier, a lightmap UV pack, alignment.
#[test]
fn blenders_own_python_operators_work() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let out = s.ok(
            "script.run",
            json!({"code": "await bpy.ops.mesh.primitive_torus_add({major_segments: 16, minor_segments: 8, location: [1, 2, 3]});
const torus = C.active_object;
const counts = [torus.data.vertices.length, torus.data.polygons.length, torus.data.uv_layers.length];
await bpy.ops.object.randomize_transform({loc: [1, 1, 1], random_seed: 3});
await bpy.ops.object.subdivision_set({level: 2});
await bpy.ops.uv.lightmap_pack({});
await bpy.ops.object.align({});
return [torus.name, counts, torus.modifiers.length, torus.modifiers[0].type, torus.location[0] !== 1];"}),
        );
        assert_eq!(
            out["result"],
            json!(["Torus", [128, 128, 1], 1, "SUBSURF", true]),
            "{out}"
        );
    });
}

/// Native operators that run Python (a BPY_run_* call): a file or text block as a script, the
/// script reload, and the preference and startup-file reads that reset add-ons (C3:
/// wm.read_userpref could also turn auto-run on). A native operator that runs no Python works.
#[test]
fn native_operators_that_run_python_are_refused() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let dir = temp_dir("native");
        let marker = dir.join("ran.txt");
        let py = dir.join("any.py");
        std::fs::write(&py, writes(&marker)).unwrap();
        let p = json!({"py": py, "source": writes(&marker)});

        s.refused(
            "bpy.ops.script.python_file_run({filepath: params.py});",
            p.clone(),
        );
        s.refused(
            "const t = D.texts.new('run.py'); t.from_string(params.source); bpy.ops.text.run_script({});",
            p.clone(),
        );
        for op in [
            "script.reload",
            "wm.read_userpref",
            "wm.read_factory_userpref",
            "wm.read_homefile",
            "wm.read_factory_settings",
            "preferences.associate_blend",
        ] {
            s.refused(&format!("bpy.ops.{op}({{}});"), p.clone());
        }
        assert!(!marker.exists(), "Python ran");

        let out = s.ok(
            "script.run",
            json!({"code": "return await bpy.ops.mesh.primitive_cube_add({size: 1});"}),
        );
        assert_eq!(out["result"], json!(["FINISHED"]), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// A .blend carrying a registered text block, a Python driver and a Freestyle style module, all
/// writing markers: nothing runs when session.open loads it, when wm.open_mainfile loads it with
/// use_scripts (B3), when session.open follows that (B4: auto-run was sticky), when its driver
/// is evaluated (B5) or when it renders (B6). Drivers are as before: simple expressions and the
/// restricted Python ones still evaluate.
#[test]
fn scripts_a_file_carries_never_run() {
    shared_engine(|eng| {
        let mut s = Session::new(eng);
        let dir = temp_dir("file");
        let blend = dir.join("evil.blend");
        let (text, driver, freestyle) = (
            dir.join("text.txt"),
            dir.join("driver.txt"),
            dir.join("freestyle.txt"),
        );
        s.ok(
            "script.run",
            json!({"code": "const sc = C.scene;
await bpy.ops.mesh.primitive_cube_add({size: 2});
const cube = C.active_object;
cube.name = 'DriverCube';
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.location = [5, -5, 4];
cam.rotation_euler = [1.0, 0, 0.785];
sc.camera = cam;
const t = D.texts.new('evil.py');
t.from_string(params.text);
t.use_module = true;
const ad = cube.animation_data_create();
const drive = (index, expression) => {
  const d = ad.drivers.new('location', index).driver;
  d.type = 'SCRIPTED';
  d.expression = expression;
};
drive(0, 'frame * 2.0');
drive(1, 'len([10, 20, 30]) + frame');
drive(2, \"(__import__('pathlib').Path(\" + JSON.stringify(params.driver) + \").write_text('ran'), 7.0)[1]\");
sc.render.engine = 'CYCLES';
sc.cycles.samples = 1;
sc.render.resolution_x = 32;
sc.render.resolution_y = 32;
sc.render.use_freestyle = true;
const vl = C.view_layer;
vl.use_freestyle = true;
vl.freestyle_settings.mode = 'SCRIPT';
const fs = D.texts.new('style.py');
fs.from_string(params.freestyle);
vl.freestyle_settings.modules.new().script = fs;",
            "params": {"text": writes(&text), "driver": driver.to_string_lossy(), "freestyle": writes(&freestyle)}}),
        );
        s.ok("session.save", json!({"path": blend}));
        let ran = || {
            [&text, &driver, &freestyle]
                .into_iter()
                .filter(|marker| marker.exists())
                .map(|marker| marker.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        s.ok("session.open", json!({"path": blend}));
        assert_eq!(ran(), Vec::<String>::new(), "session.open");

        let out = s.ok(
            "script.run",
            json!({"code": "await bpy.ops.wm.open_mainfile({filepath: params.path, use_scripts: true});\nreturn bpy.app.autoexec;", "params": {"path": blend}}),
        );
        assert_eq!(ran(), Vec::<String>::new(), "wm.open_mainfile use_scripts");
        assert_eq!(out["result"], json!(false), "auto-run stays off: {out}");

        s.ok("session.open", json!({"path": blend}));
        let out = s.ok(
            "script.run",
            json!({"code": "C.scene.frame_set(5);
const ev = D.objects.get('DriverCube').evaluated_get(C.evaluated_depsgraph_get());
return [ev.location[0], ev.location[1]];"}),
        );
        assert_eq!(out["result"], json!([10, 8]), "{out}");
        assert_eq!(
            ran(),
            Vec::<String>::new(),
            "session.open after use_scripts"
        );

        s.ok(
            "render.frame",
            json!({"path": dir.join("frame.png"), "engine": "CYCLES"}),
        );
        assert_eq!(ran(), Vec::<String>::new(), "render with a style module");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// The audit, repeated over the operator sources the loaded lib ships (scripts/startup and
/// scripts/addons_core): an operator class is blocked when its code (its body, its base classes'
/// bodies, the same-file functions it calls) runs strings or .py files, imports by name, enables
/// add-ons, changes preferences or auto-run, or starts programs; when its idname is a
/// wm.context_*, preset, key configuration, add-on, extensions or preferences operator or
/// scene.freestyle_module_open; or when it calls a blocked operator or a native one that runs
/// Python through bpy.ops. The shim's blocked set must be exactly that, and every registered
/// Python operator is Blender's own.
#[test]
fn the_blocked_set_matches_the_audit_of_the_bundled_operators() {
    shared_engine(|eng| {
        let refused: Value = serde_json::from_str(&eng.op_refused_json().unwrap()).unwrap();
        let list = |key: &str| -> BTreeSet<String> {
            refused[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let (blocked, native) = (list("blocked"), list("native"));
        assert_eq!(list("foreign"), BTreeSet::new(), "{refused}");
        assert!(native.contains("script.python_file_run"), "{refused}");

        let scripts = blender_sys::loaded_lib_path()
            .parent()
            .unwrap()
            .join("5.3/scripts");
        let audit = audit(&scripts, &native);
        let missing: Vec<_> = audit
            .iter()
            .filter(|(id, _)| !blocked.contains(*id))
            .map(|(id, why)| format!("{id}: {why:?}"))
            .collect();
        let extra: Vec<_> = blocked
            .iter()
            .filter(|id| !audit.contains_key(*id))
            .collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "operators that can run code but are not blocked: {missing:#?}\nblocked but not found by the audit: {extra:#?}"
        );
    });
}

/// A `class` or `def` block of a Python source: its kind, name, bases, indentation, text.
struct Block {
    class: bool,
    name: String,
    bases: String,
    indent: usize,
    body: String,
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// `class Name(bases):` or `def name(args):` on one line, as the audit reads it.
fn header(line: &str) -> Option<(bool, String, String, usize)> {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    let (class, rest) = if let Some(rest) = trimmed.strip_prefix("class") {
        (true, rest)
    } else {
        (false, trimmed.strip_prefix("def")?)
    };
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() || name.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let mut rest = rest[end..].trim_start();
    let mut bases = "";
    if let Some(open) = rest.strip_prefix('(') {
        let close = open.find(')')?;
        bases = &open[..close];
        rest = open[close + 1..].trim_start();
    }
    rest.starts_with(':')
        .then(|| (class, name.to_string(), bases.to_string(), indent))
}

fn blocks(source: &str) -> Vec<Block> {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some((class, name, bases, indent)) = header(line) else {
            continue;
        };
        let mut j = i + 1;
        while j < lines.len() && (lines[j].trim().is_empty() || indent_of(lines[j]) > indent) {
            j += 1;
        }
        let body = lines[i..j]
            .iter()
            .filter(|l| !l.trim().starts_with('#'))
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        out.push(Block {
            class,
            name,
            bases,
            indent,
            body,
        });
    }
    out
}

/// The idname a class body assigns (`bl_idname = "category.name"`), if it is an operator's.
fn op_idname(body: &str) -> Option<String> {
    let line = body.lines().find(|line| {
        line.starts_with(char::is_whitespace) && line.trim_start().starts_with("bl_idname")
    })?;
    let rest = line.trim_start()["bl_idname".len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let value = &rest[1..rest[1..].find(['"', '\''])? + 1];
    let _ = quote;
    let ident = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    match value.split_once('.') {
        Some((a, b)) if ident(a) && ident(b) => Some(value.to_string()),
        _ => None,
    }
}

/// Whether `needle` occurs in `text` not right after an identifier character or a dot.
fn called(text: &str, needle: &str) -> bool {
    text.match_indices(needle).any(|(k, _)| {
        text[..k]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '.'))
    })
}

const CALLS: [(&str, &str); 7] = [
    ("exec(", "runs a string (exec)"),
    ("eval(", "evaluates a string (eval)"),
    ("compile(", "compiles code (compile)"),
    ("import_module(", "imports a named module"),
    ("__import__(", "imports a named module (__import__)"),
    ("execfile(", "runs a .py file (execfile)"),
    ("reload(", "reloads modules"),
];

const TEXTS: [(&str, &str); 15] = [
    ("runpy", "runs a .py file (runpy)"),
    ("exec_module(", "runs a module from a file"),
    ("spec_from_file_location", "loads a module from a file"),
    ("addon_utils.", "enables or changes add-ons"),
    ("use_scripts_auto_execute", "flips auto-run"),
    ("autoexec", "flips auto-run"),
    ("save_userpref", "writes the preferences"),
    ("read_userpref", "reloads the preferences"),
    ("subprocess", "starts a program (subprocess)"),
    ("os.system(", "starts a program (os.system)"),
    ("webbrowser", "starts a program (webbrowser)"),
    ("os.startfile", "starts a program (os.startfile)"),
    ("importlib", "imports modules by name (importlib)"),
    ("load_scripts", "reloads scripts"),
    (
        "getattr(getattr(bpy.ops",
        "calls an operator named by a string",
    ),
];

fn idname_reasons(id: &str) -> Vec<&'static str> {
    let mut why = Vec::new();
    if id.starts_with("wm.context_") {
        why.push("wm.context_*: exec()s a data path or value");
    }
    if id.contains("preset") {
        why.push("presets are .py files it runs or writes");
    }
    if id.contains("keyconfig") {
        why.push("key configurations are .py files it runs or writes");
    }
    if id.contains("addon") {
        why.push("enables, installs or changes add-ons");
    }
    if id.starts_with("extensions.") {
        why.push("installs or enables extensions");
    }
    if id.starts_with("preferences.") {
        why.push("changes or installs preferences");
    }
    if id == "scene.freestyle_module_open" {
        why.push("loads a .py style module");
    }
    why
}

/// The operators `bpy.ops.<category>.<name>` names in `text`.
fn ops_called(text: &str) -> Vec<String> {
    let ident_end = |s: &str| {
        s.find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
            .unwrap_or(s.len())
    };
    text.match_indices("bpy.ops.")
        .filter_map(|(k, needle)| {
            let rest = &text[k + needle.len()..];
            let a = ident_end(rest);
            let after = rest[a..].strip_prefix('.')?;
            let b = ident_end(after);
            (a > 0 && b > 0).then(|| format!("{}.{}", &rest[..a], &after[..b]))
        })
        .collect()
}

fn audit(scripts: &Path, native: &BTreeSet<String>) -> BTreeMap<String, BTreeSet<String>> {
    let mut files = Vec::new();
    for base in ["startup", "addons_core"] {
        let mut todo = vec![scripts.join(base)];
        while let Some(dir) = todo.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    todo.push(path);
                } else if path.extension().is_some_and(|e| e == "py") {
                    files.push(path);
                }
            }
        }
    }
    let mut classes: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut functions: HashMap<PathBuf, HashMap<String, String>> = HashMap::new();
    let mut ops = Vec::new();
    for path in &files {
        let source = String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
        for block in blocks(&source) {
            if block.class {
                if let Some(id) = op_idname(&block.body) {
                    ops.push((id, block.bases.clone(), block.body.clone(), path.clone()));
                }
                classes
                    .entry(block.name)
                    .or_default()
                    .push((block.bases, block.body));
            } else if block.indent == 0 {
                functions
                    .entry(path.clone())
                    .or_default()
                    .insert(block.name, block.body);
            }
        }
    }
    let base_names = |bases: &str| -> Vec<String> {
        bases
            .split(',')
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .map(|b| b.rsplit('.').next().unwrap().to_string())
            .collect()
    };
    let mut texts = Vec::new();
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (id, bases, body, path) in ops {
        let mut parts = vec![body];
        let (mut seen, mut todo) = (BTreeSet::new(), base_names(&bases));
        while let Some(base) = todo.pop() {
            if !seen.insert(base.clone()) {
                continue;
            }
            for (bases, body) in classes.get(&base).into_iter().flatten() {
                parts.push(body.clone());
                todo.extend(base_names(bases));
            }
        }
        let empty = HashMap::new();
        let file_functions = functions.get(&path).unwrap_or(&empty);
        let (mut seen, mut todo) = (BTreeSet::new(), parts.clone());
        while let Some(text) = todo.pop() {
            for (name, body) in file_functions {
                if !seen.contains(name) && called(&text, &format!("{name}(")) {
                    seen.insert(name.clone());
                    parts.push(body.clone());
                    todo.push(body.clone());
                }
            }
        }
        let text = parts.join("\n");
        let mut why: BTreeSet<String> = idname_reasons(&id).into_iter().map(String::from).collect();
        why.extend(
            CALLS
                .iter()
                .filter(|(needle, _)| called(&text, needle))
                .map(|(_, reason)| reason.to_string()),
        );
        why.extend(
            TEXTS
                .iter()
                .filter(|(needle, _)| text.contains(needle))
                .map(|(_, reason)| reason.to_string()),
        );
        if !why.is_empty() {
            found.entry(id.clone()).or_default().extend(why);
        }
        texts.push((id, text));
    }
    loop {
        let mut changed = false;
        for (id, text) in &texts {
            for op in ops_called(text) {
                if op != *id && (found.contains_key(&op) || native.contains(&op)) {
                    changed |= found
                        .entry(id.clone())
                        .or_default()
                        .insert(format!("calls bpy.ops.{op}"));
                }
            }
        }
        if !changed {
            return found;
        }
    }
}
