//! script.run module imports from read-only module paths, and the source cap. GPU-free, on the
//! process's shared engine.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("teartest-script-modules"),
            cfg: BaConfig::default(),
        }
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

    fn run(&mut self, root: &Path, code: &str) -> Result<Value, CommandError> {
        self.call(
            "script.run",
            json!({"code": code, "module_paths": [root], "detail": true}),
        )
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ba-script-modules-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn programs_over_a_megabyte_run_by_default() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let mut code = String::new();
        for i in 0..16000 {
            code.push_str(&format!(
                "function kit_part_{i}(a, b) {{ const v = [a, b, {i}]; return v.reduce((x, y) => x + y, 0) - {i}; }}\n"
            ));
        }
        code.push_str("let total = 0; for (let i = 0; i < 10; i++) total += kit_part_15999(i, 1); return total;");
        assert!(code.len() > 1 << 20, "{}", code.len());
        let out = s.call("script.run", json!({"code": code})).unwrap();
        assert_eq!(out["result"], json!(55), "{out}");
        s.cfg.script_max_source_bytes = 1000;
        let err = s.call("script.run", json!({"code": code})).unwrap_err();
        assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
        assert!(
            err.message.contains("config.script_max_source_bytes"),
            "{err:?}"
        );
    });
}

#[test]
fn import_chain_errors_cache_and_isolation() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("kit");
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("a.js"), "import { b } from './lib/b.js';\nexport const a = () => 'a' + b();\nexport default 7;\n").unwrap();
        fs::write(
            root.join("lib/b.js"),
            "import c, { twice } from '../c.js';\nexport function b() { return 'b' + twice(c); }\n",
        )
        .unwrap();
        fs::write(root.join("c.js"), "export const twice = (x) => x * 2;\nexport default 21;\nexport function boom() {\n  throw new TypeError('bad part');\n}\n").unwrap();

        // a -> b -> c, by bare name under the root and relative from the program.
        let cold = s
            .run(&root, "import seven, { a } from 'a.js';\nimport * as c from './c.js';\nreturn [a(), seven, c.twice(5)];")
            .unwrap();
        assert_eq!(cold["result"], json!(["ab42", 7, 10]), "{cold}");
        assert_eq!(cold["detail"]["modules"]["loaded"], json!(3), "{cold}");
        // Warm: compiled modules come from the cache.
        let warm = s
            .run(&root, "import { a } from 'a.js';\nreturn a();")
            .unwrap();
        assert_eq!(
            warm["detail"]["modules"]["cache_hits"], warm["detail"]["modules"]["loaded"],
            "{warm}"
        );
        println!(
            "modules cold {} warm {}",
            cold["detail"]["modules"], warm["detail"]["modules"]
        );

        // A runtime error inside a module names the module, line and column.
        let err = s
            .run(&root, "import { boom } from 'c.js';\nboom();")
            .unwrap_err();
        let details = err.details.clone().unwrap();
        assert_eq!(details["file"], json!("c.js"), "{err:?}");
        assert_eq!(details["line"], json!(4), "{err:?}");
        assert!(err.message.contains("c.js"), "{err:?}");

        // Editing a module invalidates its cached compile.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            root.join("c.js"),
            "export const twice = (x) => x * 3;\nexport default 21;\n",
        )
        .unwrap();
        let out = s
            .run(&root, "import { twice } from 'c.js';\nreturn twice(2);")
            .unwrap();
        assert_eq!(out["result"], json!(6), "{out}");
        assert_eq!(out["detail"]["modules"]["cache_hits"], json!(0), "{out}");

        // A syntax error in a module names its file and line.
        fs::write(
            root.join("bad.js"),
            "export const ok = 1;\nexport const = ;\n",
        )
        .unwrap();
        let err = s
            .run(&root, "import { ok } from 'bad.js';\nreturn ok;")
            .unwrap_err();
        assert!(err.message.contains("bad.js"), "{err:?}");

        // Nothing outside the roots: relative escapes, absolute paths, symlinks out.
        let outside = temp_dir("outside");
        fs::write(outside.join("x.js"), "export const x = 1;\n").unwrap();
        for code in [
            format!(
                "import {{ x }} from '../{}/x.js';\nreturn x;",
                outside.file_name().unwrap().to_string_lossy()
            ),
            format!(
                "import {{ x }} from '{}';\nreturn x;",
                outside.join("x.js").display()
            ),
        ] {
            let err = s.run(&root, &code).unwrap_err();
            assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{code}: {err:?}");
            assert!(err.message.contains("refused"), "{code}: {err:?}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("x.js"), root.join("link.js")).unwrap();
            let err = s
                .run(&root, "import { x } from './link.js';\nreturn x;")
                .unwrap_err();
            assert!(err.message.contains("outside the module paths"), "{err:?}");
        }
        let err = s
            .call("script.run", json!({"code": "import { a } from './a.js';"}))
            .unwrap_err();
        assert!(err.message.contains("no module paths"), "{err:?}");
        // Without the param, config.script_module_paths is used; builtins still import.
        s.cfg.script_module_paths = vec![root.clone()];
        let out = s
            .call("script.run", json!({"code": "import { a } from 'a.js';\nimport { URL } from 'url';\nreturn [a(), typeof URL];"}))
            .unwrap();
        assert_eq!(out["result"], json!(["ab63", "function"]), "{out}");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    });
}

#[test]
fn the_entry_file_imports_next_to_it_and_names_itself_in_errors() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("entry");
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("lib/x.js"), "export const x = () => 'x';\n").unwrap();
        let main = root.join("main.js");
        let code = "import { x } from './lib/x.js';\nreturn x();";
        fs::write(&main, code).unwrap();
        // No module paths: the entry file's directory serves its relative imports. path runs
        // the file, so the source is sent once.
        let out = s.call("script.run", json!({"path": main})).unwrap();
        assert_eq!(out["result"], json!("x"), "{out}");
        // The program comes one way: code with the source, or path with its file.
        let err = s
            .call("script.run", json!({"code": code, "path": main}))
            .unwrap_err();
        assert!(err.message.contains("both given"), "{err:?}");
        // Without path, inline code has no module paths, as before.
        let err = s.call("script.run", json!({"code": code})).unwrap_err();
        assert!(err.message.contains("no module paths"), "{err:?}");

        fs::write(root.join("boom.js"), "const a = 1;\nnull.boom;").unwrap();
        let err = s
            .call("script.run", json!({"path": root.join("boom.js")}))
            .unwrap_err();
        let boom = root.join("boom.js");
        assert!(
            err.message.starts_with(&format!("{}:2:", boom.display())),
            "{err:?}"
        );
        assert_eq!(
            err.details.as_ref().unwrap()["file"],
            json!(boom),
            "{err:?}"
        );
        // Still confined: '..' out of the entry's directory is refused.
        fs::write(root.join("up.js"), "import a from '../a.js';").unwrap();
        let err = s
            .call("script.run", json!({"path": root.join("up.js")}))
            .unwrap_err();
        assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
        // A relative path without a root has no base to resolve under.
        let err = s
            .call("script.run", json!({"path": "relative.js"}))
            .unwrap_err();
        assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
        let _ = fs::remove_dir_all(&root);
    });
}

#[test]
fn direct_ba_import_cannot_escape_module_paths() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("ba-import-escape");
        let allowed = root.join("allowed");
        let outside = root.join("outside.js");
        fs::create_dir_all(&allowed).unwrap();
        fs::write(&outside, "export const secret = 'leaked';\n").unwrap();
        let code = format!("return __ba_import({:?});", outside.to_string_lossy());

        // Without module_paths configured, direct __ba_import is refused.
        let err = s.call("script.run", json!({"code": code})).unwrap_err();
        assert!(err.message.contains("no module paths"), "{err:?}");

        // With module_paths configured, outside paths and non-existent paths give the same refusal.
        let err_outside = s
            .call(
                "script.run",
                json!({"code": code, "module_paths": [allowed]}),
            )
            .unwrap_err();
        assert!(
            err_outside.message.contains("outside the module paths"),
            "{err_outside:?}"
        );
        let missing = root.join("does-not-exist.js");
        let err_missing = s
            .call(
                "script.run",
                json!({
                    "code": format!("return __ba_import({:?});", missing.to_string_lossy()),
                    "module_paths": [allowed],
                }),
            )
            .unwrap_err();
        assert!(
            err_missing.message.contains("outside the module paths"),
            "{err_missing:?}"
        );
        let _ = fs::remove_dir_all(&root);
    });
}

#[test]
fn dotted_module_names_symlink_retargeting_shadowing_and_spaced_paths() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("mod-edge");
        let m1 = root.join("m1");
        let m2 = root.join("m2");
        let spaced = m1.join("my dir");
        fs::create_dir_all(&spaced).unwrap();
        fs::create_dir_all(&m2).unwrap();

        // Dotted module name: './foo.v2' must resolve foo.v2.js, never foo.js.
        fs::write(m1.join("foo.js"), "export const which = 'WRONG_FOO';\n").unwrap();
        fs::write(m1.join("foo.v2.js"), "export const which = 'RIGHT_V2';\n").unwrap();
        let out = s
            .run(&m1, "import { which } from './foo.v2';\nreturn which;")
            .unwrap();
        assert_eq!(out["result"], json!("RIGHT_V2"), "{out}");

        // Symlink retargeting invalidates cached importer bytecode.
        #[cfg(unix)]
        {
            fs::write(m1.join("v1.js"), "export const v = 1;\n").unwrap();
            fs::write(m1.join("v2.js"), "export const v = 2;\n").unwrap();
            let link = m1.join("cur.js");
            std::os::unix::fs::symlink(m1.join("v1.js"), &link).unwrap();
            fs::write(
                m1.join("entry.js"),
                "import { v } from './cur.js';\nexport const out = v;\n",
            )
            .unwrap();
            let r1 = s
                .run(&m1, "import { out } from 'entry.js';\nreturn out;")
                .unwrap();
            assert_eq!(r1["result"], json!(1), "{r1}");
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(m1.join("v2.js"), &link).unwrap();
            let r2 = s
                .run(&m1, "import { out } from 'entry.js';\nreturn out;")
                .unwrap();
            assert_eq!(r2["result"], json!(2), "{r2}");
        }

        // Bare-import shadowing when an earlier module_path gains a matching file.
        fs::write(m2.join("shared.js"), "export const where = 'm2';\n").unwrap();
        fs::write(
            m2.join("user.js"),
            "import { where } from 'shared';\nexport const w = where;\n",
        )
        .unwrap();
        let s1 = s
            .call(
                "script.run",
                json!({
                    "code": "import { w } from 'user.js'; return w;",
                    "module_paths": [&m1, &m2],
                }),
            )
            .unwrap();
        assert_eq!(s1["result"], json!("m2"), "{s1}");
        fs::write(m1.join("shared.js"), "export const where = 'm1';\n").unwrap();
        let s2 = s
            .call(
                "script.run",
                json!({
                    "code": "import { w } from 'user.js'; return w;",
                    "module_paths": [&m1, &m2],
                }),
            )
            .unwrap();
        assert_eq!(s2["result"], json!("m1"), "{s2}");

        // Module path containing spaces keeps full path in error details.
        fs::write(
            spaced.join("lib.js"),
            "export function fail() { throw new Error('in_spaced'); }\n",
        )
        .unwrap();
        let err = s
            .run(&m1, "import { fail } from './my dir/lib.js';\nfail();")
            .unwrap_err();
        assert_eq!(
            err.details.as_ref().unwrap()["file"],
            json!("my dir/lib.js"),
            "{err:?}"
        );

        // Escape traversal to non-existent file gives same refusal as existing outside file.
        let esc = s
            .run(
                &m1,
                "import x from '../../../../../etc/definitely_missing_999';",
            )
            .unwrap_err();
        assert!(esc.message.contains("outside the module paths"), "{esc:?}");

        let _ = fs::remove_dir_all(&root);
    });
}
#[test]
fn a_relative_program_import_searches_every_module_path() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let first = temp_dir("search-first");
        let second = temp_dir("search-second");
        fs::write(
            second.join("blendmix.js"),
            "export const f = (x) => 'second' + x;\n",
        )
        .unwrap();
        // The program has no file of its own, so './blendmix.js' resolves against each
        // module path in order: one that exists only in the second is still found.
        let out = s
            .call(
                "script.run",
                json!({
                    "code": "import { f } from './blendmix.js';\nreturn f(1);",
                    "module_paths": [&first, &second],
                }),
            )
            .unwrap();
        assert_eq!(out["result"], json!("second1"), "{out}");
        let out = s
            .call(
                "script.run",
                json!({
                    "code": "const m = await import('./blendmix.js');\nreturn m.f(2);",
                    "module_paths": [&first, &second],
                }),
            )
            .unwrap();
        assert_eq!(out["result"], json!("second2"), "{out}");

        // The first file found wins.
        fs::write(
            first.join("blendmix.js"),
            "export const f = (x) => 'first' + x;\n",
        )
        .unwrap();
        let out = s
            .call(
                "script.run",
                json!({
                    "code": "import { f } from './blendmix.js';\nreturn f(3);",
                    "module_paths": [&first, &second],
                }),
            )
            .unwrap();
        assert_eq!(out["result"], json!("first3"), "{out}");

        // A module's own relative import still resolves next to that module.
        fs::write(
            second.join("user.js"),
            "import { f } from './blendmix.js';\nexport const g = () => f('m');\n",
        )
        .unwrap();
        let out = s
            .call(
                "script.run",
                json!({
                    "code": "import { g } from 'user.js';\nreturn g();",
                    "module_paths": [&first, &second],
                }),
            )
            .unwrap();
        assert_eq!(out["result"], json!("secondm"), "{out}");

        let _ = fs::remove_dir_all(&first);
        let _ = fs::remove_dir_all(&second);
    });
}

#[test]
fn a_program_import_leaving_one_root_still_tries_the_others() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let outer = temp_dir("escape-outer");
        let inner = outer.join("inner");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("y.js"), "export const y = 'inner';\n").unwrap();

        // '../inner/y.js' leaves the first module path but names a file in the second,
        // nested one: only when no base resolves is the escape the reason for the refusal.
        let out = s
            .call(
                "script.run",
                json!({
                    "code": "import { y } from '../inner/y.js';\nreturn y;",
                    "module_paths": [&outer, &inner],
                }),
            )
            .unwrap();
        assert_eq!(out["result"], json!("inner"), "{out}");

        let err = s
            .call(
                "script.run",
                json!({
                    "code": "import { z } from '../inner/missing.js';\nreturn z;",
                    "module_paths": [&outer, &inner],
                }),
            )
            .unwrap_err();
        assert_eq!(err.code.as_str(), "VALIDATION_ERROR", "{err:?}");
        assert!(err.message.contains("outside the module paths"), "{err:?}");

        // Nothing resolves and no base left the roots: the file is simply not there.
        let err = s
            .call(
                "script.run",
                json!({
                    "code": "import { z } from './missing.js';\nreturn z;",
                    "module_paths": [&outer, &inner],
                }),
            )
            .unwrap_err();
        assert!(err.message.contains("module not found"), "{err:?}");

        let _ = fs::remove_dir_all(&outer);
    });
}

#[test]
fn dynamic_import_uses_module_paths_like_a_static_one() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        let root = temp_dir("dynamic");
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(
            root.join("mod.js"),
            "export const f = (x) => 'f' + x;\nexport default 'D';\n",
        )
        .unwrap();
        fs::write(root.join("lib/rel.js"), "export const here = 'lib';\n").unwrap();
        fs::write(
            root.join("lib/pick.js"),
            "export const path = './mod.js';\n",
        )
        .unwrap();
        // A module whose async function imports relative to its own directory.
        fs::write(
            root.join("lib/nested.js"),
            "export async function load() { return (await import('./rel.js')).here; }\n",
        )
        .unwrap();

        // await import('./mod.js'): a relative specifier from the program.
        let out = s
            .run(&root, "const m = await import('./mod.js');\nreturn m.f(2);")
            .unwrap();
        assert_eq!(out["result"], json!("f2"), "{out}");
        // Destructuring a bare name, and a specifier held in a variable.
        let out = s
            .run(&root, "const { f } = await import('mod');\nreturn f(3);")
            .unwrap();
        assert_eq!(out["result"], json!("f3"), "{out}");
        let out = s
            .run(
                &root,
                "const p = './mod.js';\nconst m = await import(p);\nreturn m.default;",
            )
            .unwrap();
        assert_eq!(out["result"], json!("D"), "{out}");
        // A nested import(): the outer specifier comes from the inner module.
        let out = s
            .run(
                &root,
                "const m = await import((await import('./lib/pick.js')).path);\nreturn m.f(4);",
            )
            .unwrap();
        assert_eq!(out["result"], json!("f4"), "{out}");
        // Inside a module, a dynamic import resolves next to that module.
        let out = s
            .run(
                &root,
                "const { load } = await import('./lib/nested.js');\nreturn await load();",
            )
            .unwrap();
        assert_eq!(out["result"], json!("lib"), "{out}");
        // Dynamic imports share the module cache and cycle guard with static ones.
        let out = s
            .run(
                &root,
                "import { f } from 'mod';\nconst again = await import('./mod.js');\nreturn [f(5), again.f(5)];",
            )
            .unwrap();
        assert_eq!(out["result"], json!(["f5", "f5"]), "{out}");
        assert_eq!(out["detail"]["modules"]["loaded"], json!(1), "{out}");

        // A missing file rejects, so try/catch sees it.
        let out = s
            .run(
                &root,
                "let caught = '';\ntry { await import('./nope.js'); } catch (e) { caught = String(e); }\nreturn caught;",
            )
            .unwrap();
        assert!(
            out["result"].as_str().unwrap_or("").contains("nope.js"),
            "{out}"
        );
        // An unknown bare name rejects too, naming module_paths.
        let out = s
            .run(
                &root,
                "const p = 'not_a_module_anywhere';\ntry { await import(p); } catch (e) { return String(e); }",
            )
            .unwrap();
        assert!(
            out["result"]
                .as_str()
                .unwrap_or("")
                .contains("not found under module_paths"),
            "{out}"
        );

        // A path that leaves the roots is refused, as for a static import.
        let outside = temp_dir("dynamic-outside");
        fs::write(outside.join("secret.js"), "export const s = 'secret';\n").unwrap();
        let escape = format!(
            "try {{ await import('../{}/secret.js'); }} catch (e) {{ return String(e); }}",
            outside.file_name().unwrap().to_string_lossy()
        );
        let out = s.run(&root, &escape).unwrap();
        assert!(
            out["result"]
                .as_str()
                .unwrap_or("")
                .contains("outside the module paths"),
            "{out}"
        );

        // Line numbers survive the rewrite, a multi-line specifier included.
        fs::write(
            root.join("lines.js"),
            "export async function boom() {\n  const m = await import(\n    './mod.js'\n  );\n  throw new Error('after_import');\n}\n",
        )
        .unwrap();
        let err = s
            .run(
                &root,
                "const { boom } = await import('lines.js');\nreturn await boom();",
            )
            .unwrap_err();
        let details = err.details.clone().unwrap();
        assert_eq!(details["file"], json!("lines.js"), "{err:?}");
        assert_eq!(details["line"], json!(5), "{err:?}");

        // A dynamically imported file is a dependency: a same-size edit invalidates the cache.
        fs::write(root.join("dyn.js"), "export const v = 1;\n").unwrap();
        fs::write(
            root.join("dyn_entry.js"),
            "export async function out() { return (await import('./dyn.js')).v; }\n",
        )
        .unwrap();
        let first = s
            .run(
                &root,
                "const { out } = await import('dyn_entry.js');\nreturn await out();",
            )
            .unwrap();
        assert_eq!(first["result"], json!(1), "{first}");
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join("dyn.js"), "export const v = 2;\n").unwrap();
        let second = s
            .run(
                &root,
                "const { out } = await import('dyn_entry.js');\nreturn await out();",
            )
            .unwrap();
        assert_eq!(second["result"], json!(2), "{second}");

        // Without module paths the error names the setting, not "local files".
        let err = s
            .call("script.run", json!({"code": "await import('./mod.js');"}))
            .unwrap_err();
        assert!(err.message.contains("no module paths"), "{err:?}");
        assert!(!err.message.contains("local files"), "{err:?}");

        // import(x, options) is refused with a clear message.
        s.cfg.script_module_paths = vec![root.clone()];
        let err = s
            .call(
                "script.run",
                json!({"code": "await import('./mod.js', {with: {type: 'json'}});"}),
            )
            .unwrap_err();
        assert!(err.message.contains("import attributes"), "{err:?}");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    });
}
