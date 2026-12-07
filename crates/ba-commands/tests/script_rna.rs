//! script.run's RNA binding (D, C): bpy's layer in JavaScript, on Blender's thread. Properties,
//! collections, RNA functions, bulk arrays, keyframes; removed data raises instead of crashing;
//! file-touching functions and Preferences writes are refused. GPU-free, on the shared engine.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

/// An installed library older than the binding runs scripts without D and C; skip then.
fn rna_available() -> bool {
    let available = blender_sys::rna::available();
    if !available {
        eprintln!("skipped: {}", blender_sys::rna::UNAVAILABLE);
    }
    available
}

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
            state: SessionState::new("teartest-script-rna"),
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

    /// The program's result.
    fn run(&mut self, code: &str) -> Value {
        self.ok("script.run", json!({"code": code}))["result"].take()
    }
}

#[test]
fn properties_vectors_enums_and_pointers() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let out = s.run(
            r#"
            const me = D.meshes.new("rna_me");
            const ob = D.objects.new("rna_ob", me);
            C.scene.collection.objects.link(ob);
            ob.location = [1, 2, 3];
            ob.location[1] = 5;
            ob.location.z = 7;
            ob.rotation_mode = "XYZ";
            ob.pass_index = 4;
            ob.hide_render = true;
            return {
              loc: ob.location.toArray(), y: ob.location[1], len: ob.location.length,
              spread: [...ob.scale], mode: ob.rotation_mode, type: ob.type, pass: ob.pass_index,
              hide: ob.hide_render, data: ob.data.name, data_type: String(ob.data), parent: ob.parent,
              scene: C.scene.name, json: JSON.parse(JSON.stringify({l: ob.location})),
            };
            "#,
        );
        // Whole numbers come back as JavaScript numbers do (5, not 5.0).
        assert_eq!(out["loc"], json!([1, 5, 7]), "{out}");
        assert_eq!(out["y"], json!(5));
        assert_eq!(out["len"], json!(3));
        assert_eq!(out["spread"], json!([1, 1, 1]));
        assert_eq!(out["mode"], json!("XYZ"));
        assert_eq!(out["type"], json!("MESH"));
        assert_eq!(out["pass"], json!(4));
        assert_eq!(out["hide"], json!(true));
        assert_eq!(out["data"], json!("rna_me"));
        assert_eq!(out["data_type"], json!("<Mesh>"));
        assert_eq!(out["parent"], Value::Null);
        assert_eq!(out["json"]["l"], json!([1, 5, 7]));
        // The command layer sees what the RNA layer wrote.
        let inspected = s.ok("scene.object_inspect", json!({"name": "rna_ob"}));
        let location: Vec<f64> = inspected["transform"]["location"]
            .as_array()
            .expect("location")
            .iter()
            .filter_map(Value::as_f64)
            .collect();
        assert_eq!(location, [1.0, 5.0, 7.0], "{inspected}");
        assert!(s.state.dirty);
    });
}

#[test]
fn collections_and_functions() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let out = s.run(
            r#"
            const ob = D.objects.new("fn_ob", D.meshes.new("fn_me"));
            C.scene.collection.objects.link(ob);
            const sub = ob.modifiers.new("Sub", "SUBSURF");
            sub.levels = 2;
            const bev = ob.modifiers.new({name: "Bev", type: "BEVEL"});
            const tree = D.node_groups.new("G", "ShaderNodeTree");
            const a = tree.nodes.new("ShaderNodeMath");
            const b = tree.nodes.new("ShaderNodeMath");
            const link = tree.links.new(a.outputs.get(0), b.inputs.get(0));
            const errors = {};
            try { ob.modifiers.new("X"); } catch (e) { errors.missing = e.message; }
            try { ob.modifiers.new("X", "NOPE"); } catch (e) { errors.enum = e.message; }
            try { ob.modifiers.new({name: "X", kind: "BEVEL"}); } catch (e) { errors.keyword = e.message; }
            try { ob.pass_index = "a"; } catch (e) { errors.type = e.message; }
            try { ob.type = "EMPTY"; } catch (e) { errors.readonly = e.message; }
            return {
              mods: ob.modifiers.keys(), n: ob.modifiers.length, first: ob.modifiers.get(0).name,
              by_name: ob.modifiers.get("Bev").type, missing: ob.modifiers.get("nope"),
              last: ob.modifiers.get(-1).name, types: ob.modifiers.map((m) => m.type),
              sub: [String(sub), sub.levels], bev: bev.name, find: ob.modifiers.find("Bev"),
              link: [link.from_node.name, link.to_socket.identifier], nodes: tree.nodes.length,
              errors,
            };
            "#,
        );
        assert_eq!(out["mods"], json!(["Sub", "Bev"]), "{out}");
        assert_eq!(out["n"], json!(2));
        assert_eq!(out["first"], json!("Sub"));
        assert_eq!(out["by_name"], json!("BEVEL"));
        assert_eq!(out["missing"], Value::Null);
        assert_eq!(out["last"], json!("Bev"));
        assert_eq!(out["types"], json!(["SUBSURF", "BEVEL"]));
        assert_eq!(out["sub"], json!(["<SubsurfModifier>", 2]));
        assert_eq!(out["find"], json!(1));
        assert_eq!(out["link"][0], json!("Math"));
        assert_eq!(out["nodes"], json!(2));
        let errors = &out["errors"];
        let has = |key: &str, text: &str| {
            let message = errors[key].as_str().unwrap_or_default();
            assert!(message.contains(text), "{key}: {message}");
        };
        has("missing", "required parameter 'type' missing");
        has("enum", "\"NOPE\" not found");
        has("keyword", "unexpected argument 'kind'");
        has("type", "expected a number");
        has("readonly", "read-only");
    });
}

/// Removed data raises a catchable error through every handle that reached it; nothing crashes.
#[test]
fn removed_data_raises_instead_of_crashing() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let out = s.run(
            r#"
            const ob = D.objects.new("gone", D.meshes.new("gone_me"));
            C.scene.collection.objects.link(ob);
            const again = D.objects.get("gone");
            const mod = ob.modifiers.new("Sub", "SUBSURF");
            const loc = ob.location;
            const master = C.scene.collection;
            const kept = ob.modifiers.new("Keep", "BEVEL");
            ob.modifiers.remove(mod);
            const out = {kept: kept.name};
            const fail = (f) => { try { f(); return "no error"; } catch (e) { return e instanceof Error ? e.message : "not an Error"; } };
            out.mod = fail(() => mod.levels);
            D.objects.remove(ob);
            out.ob = fail(() => ob.name);
            out.again = fail(() => again.location[0]);
            out.loc = fail(() => loc[0]);
            out.kept_after = fail(() => kept.name);
            out.master = master.objects.length >= 0;
            const viaBa = D.objects.new("via_ba", null);
            C.scene.collection.objects.link(viaBa);
            await ba.object.delete({name: "via_ba"});
            out.ba = fail(() => viaBa.name);
            return out;
            "#,
        );
        assert_eq!(out["kept"], json!("Keep"), "{out}");
        assert_eq!(
            out["mod"],
            json!("StructRNA of type SubsurfModifier has been removed")
        );
        assert_eq!(
            out["ob"],
            json!("StructRNA of type Object has been removed")
        );
        assert_eq!(
            out["again"],
            json!("StructRNA of type Object has been removed")
        );
        assert_eq!(
            out["loc"],
            json!("StructRNA of type Object has been removed")
        );
        assert_eq!(
            out["kept_after"],
            json!("StructRNA of type BevelModifier has been removed")
        );
        assert_eq!(out["master"], json!(true));
        assert_eq!(
            out["ba"],
            json!("StructRNA of type Object has been removed")
        );
        // The session keeps serving.
        assert_eq!(s.run("return D.objects.get('gone')"), Value::Null);
    });
}

#[test]
fn foreach_shape_keys_and_keyframes() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let out = s.run(
            r#"
            const me = D.meshes.new("bulk_me");
            me.vertices.add(1000);
            const co = new Float32Array(3000);
            for (let i = 0; i < co.length; i++) co[i] = i * 0.5;
            me.vertices.foreach_set("co", co);
            const back = new Float32Array(3000);
            me.vertices.foreach_get("co", back);
            let wrong = "no error";
            try { me.vertices.foreach_set("co", new Float32Array(5)); } catch (e) { wrong = e.message; }
            const ob = D.objects.new("bulk_ob", me);
            C.scene.collection.objects.link(ob);
            ob.shape_key_add("Basis", false);
            const key = ob.shape_key_add("Up", false);
            for (let i = 2; i < co.length; i += 3) co[i] += 1;
            key.data.foreach_set("co", co);
            const kco = new Float32Array(3000);
            key.data.foreach_get("co", kco);
            for (const f of [1, 11]) { ob.location = [f, 0, 0]; ob.keyframe_insert("location", -1, f); }
            C.scene.frame_set(6, 0);
            return {
              same: back.every((v, i) => v === co[i] || i % 3 === 2), last: back[2999], wrong,
              keys: ob.data.shape_keys.key_blocks.keys(), kz: kco[2], x6: ob.location[0],
            };
            "#,
        );
        assert_eq!(out["same"], json!(true), "{out}");
        assert_eq!(out["last"], json!(1499.5));
        assert!(
            out["wrong"].as_str().unwrap().contains("foreach_set('co')"),
            "{out}"
        );
        assert_eq!(out["keys"], json!(["Basis", "Up"]));
        assert_eq!(out["kz"], json!(2));
        let x6 = out["x6"].as_f64().unwrap();
        assert!(x6 > 1.0 && x6 < 11.0, "{out}");
    });
}

#[test]
fn file_functions_and_preferences_are_refused() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let out = s.run(
            r#"
            const img = D.images.new("img", 4, 4);
            const fail = (f) => { try { f(); return "no error"; } catch (e) { return e.message; } };
            return {
              save: fail(() => img.save()),
              prefs: fail(() => { C.preferences.view.ui_scale = 2; }),
              prefs_read: C.preferences.view.ui_scale > 0,
            };
            "#,
        );
        assert!(
            out["save"].as_str().unwrap().contains("touches files"),
            "{out}"
        );
        assert!(
            out["prefs"].as_str().unwrap().contains("read-only"),
            "{out}"
        );
        assert_eq!(out["prefs_read"], json!(true));
    });
}

/// An uncaught RNA error fails the call at the program's own line.
#[test]
fn uncaught_rna_errors_name_the_program_line() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let err = s
            .call(
                "script.run",
                json!({"code": "const ob = D.objects.new('l', null);\n\nob.modifiers.new('X');"}),
            )
            .expect_err("missing argument");
        assert_eq!(err.code.as_str(), "SCRIPT_ERROR", "{err:?}");
        let details = err.details.as_ref().expect("details");
        assert_eq!(details["line"], json!(3), "{err:?}");
        assert!(err.message.contains("required parameter 'type'"), "{err:?}");
    });
}

/// Imported modules reach D and C like the program.
#[test]
fn modules_see_d_and_c() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let dir = std::env::temp_dir().join(format!("ba-script-rna-mod-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("module dir");
        std::fs::write(
            dir.join("make.js"),
            "export function make(name) {\n  const ob = D.objects.new(name, null);\n  C.scene.collection.objects.link(ob);\n  return ob;\n}\n",
        )
        .expect("module");
        let out = s.ok(
            "script.run",
            json!({
                "code": "import {make} from 'make.js';\nconst ob = make('from_module');\nob.location = [0, 0, 3];\nreturn [ob.name, D.objects.get('from_module').location[2]];",
                "module_paths": [dir.to_string_lossy()],
            }),
        );
        assert_eq!(out["result"], json!(["from_module", 3]), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// RNA failures are Errors with a code the program can branch on.
#[test]
fn rna_errors_carry_codes() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let out = s.run(
            r#"
            const code = (f) => { try { f(); return "no error"; } catch (e) { return e.code; } };
            const ob = D.objects.new("codes", null);
            const img = D.images.new("codes_img", 4, 4);
            const out = {
              read_only: code(() => { ob.type = "MESH"; }),
              type: code(() => { ob.rotation_mode = "NOPE"; }),
              call: code(() => { C.scene.collection.objects.link(ob); C.scene.collection.objects.link(ob); }),
              denied: code(() => img.save()),
            };
            D.objects.remove(ob);
            out.removed = code(() => ob.name);
            return out;
            "#,
        );
        assert_eq!(
            out,
            json!({"read_only": "RNA_READ_ONLY", "type": "RNA_TYPE", "call": "RNA_CALL", "denied": "RNA_DENIED", "removed": "RNA_REMOVED"})
        );
    });
}

/// Every RNA access runs on Blender's main thread, also after the program computes longer than
/// psychoscript's offload threshold (1 ms): with offload on, such an access would run on the
/// VM's worker thread and fail with RNA_THREAD.
#[test]
fn rna_runs_on_blenders_thread_while_computing() {
    shared_engine(false, |eng| {
        if !rna_available() {
            return;
        }
        let mut s = Session::new(eng);
        let out = s.run(
            r#"
            const ob = D.objects.new("busy", null);
            let x = 0;
            for (let k = 0; k < 20; k++) {
              for (let i = 0; i < 100000; i++) x += i % 7;
              ob.pass_index = k;
            }
            return [x > 0, ob.pass_index];
            "#,
        );
        assert_eq!(out, json!([true, 19]));
    });
}
