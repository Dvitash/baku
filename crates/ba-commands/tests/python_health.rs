//! python.run_file's health block: invalid drivers (any datablock, with reason),
//! dependency cycles, missing images, objects without materials, zero scale, datablock counts and
//! the diff against the previous run; scene.validate reports the same facts. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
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
    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        let out = self
            .handlers
            .dispatch(
                cmd,
                &params,
                &self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"));
        let schema = &self.specs.get(cmd).unwrap().result_schema;
        let errors = ba_spec::validate_params(&out, schema);
        assert!(
            errors.is_empty(),
            "{cmd} result vs schema: {errors:?}\n{out}"
        );
        out
    }

    /// Runs `code` as a Python file: the health block belongs to python.run_file.
    fn exec(&mut self, code: &str) -> Value {
        self.run(code, json!({}))
    }

    fn run(&mut self, code: &str, extra: Value) -> Value {
        let path = std::env::temp_dir().join(format!("ba-python-health-{}.py", std::process::id()));
        std::fs::write(&path, code).expect("write the script");
        let mut params = json!({"path": path.to_string_lossy()});
        for (k, v) in extra.as_object().into_iter().flatten() {
            params[k] = v.clone();
        }
        self.ok("python.run_file", params)
    }
}

fn find(items: &Value, pred: impl Fn(&Value) -> bool) -> Option<&Value> {
    items.as_array().and_then(|a| a.iter().find(|v| pred(v)))
}

const BUILD: &str = r#"
import os
D = bpy.data
scene = bpy.context.scene
mesh = D.meshes.new('CubeMesh')
mesh.from_pydata([(0,0,0),(1,0,0),(1,1,0),(0,1,0)], [], [(0,1,2,3)])
hero = D.objects.new('Hero', mesh)
scene.collection.objects.link(hero)
mat = D.materials.new('Paint')
mat.use_nodes = True
mesh2 = mesh.copy()
mesh2.materials.append(mat)
flat = D.objects.new('Flat', mesh2)
flat.scale = (1.0, 0.0, 1.0)
scene.collection.objects.link(flat)
hidden = D.objects.new('HiddenRender', mesh)
hidden.hide_render = True
scene.collection.objects.link(hidden)
# Driver whose variable has no target, one on a property that does not exist, one in a material's node tree.
d = hero.driver_add('location', 2).driver
d.type = 'SUM'
v = d.variables.new(); v.name = 'v'; v.targets[0].id = None; v.targets[0].data_path = 'location.x'
fc = hero.animation_data.drivers.new('not_a_property')
fc.driver.type = 'SUM'
v = fc.driver.variables.new(); v.targets[0].id = hero; v.targets[0].data_path = 'location.x'
nd = mat.node_tree.nodes['Principled BSDF'].inputs['Roughness'].driver_add('default_value').driver
nd.type = 'SUM'
v = nd.variables.new(); v.targets[0].id = hero; v.targets[0].data_path = 'no_such.path'
# Two empties copying each other's location: a dependency cycle.
a = D.objects.new('CycA', None); b = D.objects.new('CycB', None)
for o in (a, b): scene.collection.objects.link(o)
a.constraints.new('COPY_LOCATION').target = b
b.constraints.new('COPY_LOCATION').target = a
img = D.images.new('Generated', 8, 8)
missing = D.images.load('/tmp/ba-health-test-missing.png', check_existing=False) if os.path.exists('/tmp/ba-health-test-missing.png') else None
gone = D.images.new('Gone', 4, 4)
gone.source = 'FILE'
gone.filepath = '/nonexistent/ba-health/gone.png'
"#;

#[test]
fn python_results_carry_health_and_scene_validate_agrees() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-health"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({}));
    let probe = h.exec("result = len(bpy.data.objects)");
    assert_eq!(probe["health"]["diff"]["since"], "before_run", "{probe}");
    let base_objects = probe["result"].as_i64().unwrap();

    let first = h.exec(BUILD);
    let health = &first["health"];
    assert!(health["counts"].get("screens").is_none(), "{health}");
    assert_eq!(
        health["counts"]["objects"].as_i64().unwrap(),
        base_objects + 5,
        "{health}"
    );
    assert!(health["elapsed_ms"].as_f64().unwrap() >= 0.0);
    // A GPU-free session says so before its first render.
    assert_eq!(
        health["gpu"],
        json!({"enabled": false, "backend": "NONE", "cycles_device": "CPU"})
    );

    let drivers = &health["invalid_drivers"];
    assert_eq!(drivers["total"], 3, "{drivers}");
    let target = find(&drivers["items"], |d| d["data_path"] == "location")
        .unwrap_or_else(|| panic!("{drivers}"));
    assert_eq!(target["id_type"], "OBJECT");
    assert_eq!(target["id"], "Hero");
    assert_eq!(target["index"], 2);
    assert_eq!(target["reason"], "invalid_target");
    assert_eq!(target["variable"], "v");
    assert_eq!(
        target["target"],
        json!({"id": null, "data_path": "location.x"})
    );
    assert_eq!(
        target["rna_path"],
        "objects[\"Hero\"].animation_data.drivers[0].driver.variables[0].targets[0]"
    );
    assert!(
        target.get("expression").is_none(),
        "not a scripted driver: {target}"
    );
    let path = find(&drivers["items"], |d| d["data_path"] == "not_a_property").unwrap();
    assert_eq!(path["reason"], "invalid_data_path");
    assert_eq!(
        path["rna_path"],
        "objects[\"Hero\"].animation_data.drivers[1]"
    );
    let node = find(&drivers["items"], |d| d["id_type"] == "MATERIAL").unwrap();
    assert_eq!(node["id"], "Paint");
    assert!(
        node["data_path"]
            .as_str()
            .unwrap()
            .starts_with("node_tree.nodes[\"Principled BSDF\"]"),
        "{node}"
    );
    assert_eq!(node["reason"], "invalid_target");
    assert_eq!(node["target"]["data_path"], "no_such.path");
    assert!(
        node["rna_path"]
            .as_str()
            .unwrap()
            .starts_with("materials[\"Paint\"].node_tree.animation_data.drivers[0]"),
        "{node}"
    );

    let cycles = &health["dependency_cycles"];
    assert_eq!(cycles["total"], 1, "one loop, reported once: {health}");
    let ids = &cycles["items"][0]["ids"];
    assert!(
        ids.as_array().unwrap().contains(&json!("CycA"))
            && ids.as_array().unwrap().contains(&json!("CycB")),
        "{cycles}"
    );
    assert!(
        !cycles["items"][0]["operations"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let images = &health["missing_images"];
    assert_eq!(
        images["total"], 1,
        "generated images are not files: {images}"
    );
    assert_eq!(images["items"][0]["name"], "Gone");
    assert_eq!(images["items"][0]["reason"], "file_not_found");

    let no_mat = health["no_material"]["items"].as_array().unwrap();
    assert!(no_mat.contains(&json!("Hero")), "{health}");
    assert!(!no_mat.contains(&json!("Flat")), "has a material");
    assert!(
        !no_mat.contains(&json!("HiddenRender")),
        "hidden in renders"
    );
    assert_eq!(health["zero_scale"]["items"], json!(["Flat"]));

    let diff = &health["diff"];
    assert_eq!(diff["since"], "previous_run");
    assert_eq!(diff["objects"]["added"], 5, "{diff}");
    assert_eq!(diff["materials"]["added"], 1);
    assert_eq!(diff["counts"]["objects"], 5);
    assert_eq!(diff["counts"]["images"], 2);

    // The next run diffs against this one.
    let second = h.exec(
        "bpy.data.objects['Hero'].location.x = 3.0\nl = bpy.data.lights.new('Key', 'POINT')\nbpy.context.scene.collection.objects.link(bpy.data.objects.new('Key', l))",
    );
    let diff = &second["health"]["diff"];
    assert_eq!(diff["since"], "previous_run");
    assert_eq!(diff["objects"]["added_names"], json!(["Key"]), "{diff}");
    assert_eq!(diff["objects"]["changed_names"], json!(["Hero"]), "{diff}");
    assert_eq!(diff["counts"], json!({"lights": 1, "objects": 1}));
    let unchanged = h.exec("result = 1");
    let diff = &unchanged["health"]["diff"];
    assert_eq!(
        diff["objects"],
        json!({"added": 0, "removed": 0, "renamed": 0, "changed": 0})
    );
    assert!(diff.get("counts").is_none(), "{diff}");

    // A rename is reported as one, the same way snapshot.diff does.
    let renamed = h.exec("bpy.data.objects['Key'].name = 'Fill'");
    let diff = &renamed["health"]["diff"]["objects"];
    assert_eq!(
        diff,
        &json!({"added": 0, "removed": 0, "renamed": 1, "changed": 0,
                "renamed_names": [{"before": "Key", "after": "Fill"}]}),
        "{renamed}"
    );

    // Off per call, off by config, and the param wins over the config.
    let off = h.run("result = 1", json!({"health": false}));
    assert!(off.get("health").is_none(), "{off}");
    h.ok(
        "config.set",
        json!({"values": {"python_health": false}, "persist": false}),
    );
    assert!(h.exec("result = 1").get("health").is_none());
    let on = h.run("result = 1", json!({"health": true}));
    assert!(on["health"]["counts"].is_object(), "{on}");
    h.ok(
        "config.set",
        json!({"values": {"python_health": true}, "persist": false}),
    );

    // Lists are capped, totals are not.
    h.exec("m = bpy.data.objects['Hero'].data\nfor i in range(15):\n    bpy.context.scene.collection.objects.link(bpy.data.objects.new(f'Bare{i:02}', m))");
    let capped = h.exec("result = 1");
    let no_mat = &capped["health"]["no_material"];
    assert_eq!(no_mat["total"], 16, "{no_mat}");
    assert_eq!(no_mat["items"].as_array().unwrap().len(), 10);

    // python.run_file reports the same block.
    let dir = std::env::temp_dir().join(format!("ba-health-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("build.py");
    std::fs::write(
        &script,
        "import bpy\nbpy.data.objects['Hero'].location.y = 1.0\n",
    )
    .unwrap();
    let ran = h.ok("python.run_file", json!({"path": script.to_str().unwrap()}));
    assert_eq!(
        ran["health"]["diff"]["objects"]["changed_names"],
        json!(["Hero"])
    );
    assert_eq!(ran["health"]["invalid_drivers"]["total"], 3);
    let _ = std::fs::remove_dir_all(&dir);

    // scene.validate reports the same drivers, cycles, images, missing materials and zero scale.
    let report = h.ok("scene.validate", json!({}));
    let issues = &report["issues"];
    let codes = |code: &str| {
        issues
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["code"] == code)
            .count()
    };
    assert_eq!(codes("invalid_driver"), 3, "{report}");
    assert_eq!(codes("dependency_cycle"), 1, "{report}");
    assert_eq!(codes("missing_image"), 1, "{report}");
    assert_eq!(codes("no_material"), 16, "{report}");
    assert_eq!(codes("zero_scale"), 1, "{report}");
    let mat_driver = find(issues, |i| {
        i["code"] == "invalid_driver" && i["object"] == "Paint"
    })
    .unwrap_or_else(|| panic!("{report}"));
    assert!(
        mat_driver["message"]
            .as_str()
            .unwrap()
            .contains("targets Hero.no_such.path"),
        "{mat_driver}"
    );
    let hero_driver = find(issues, |i| {
        i["code"] == "invalid_driver"
            && i["object"] == "Hero"
            && i["message"].as_str().unwrap().contains("location")
    })
    .unwrap_or_else(|| panic!("{report}"));
    assert!(
        hero_driver["message"]
            .as_str()
            .unwrap()
            .contains("variable 'v' has no target datablock"),
        "{hero_driver}"
    );
    assert!(
        hero_driver["fix_hint"]
            .as_str()
            .unwrap()
            .starts_with(r#"Send rna.set params {"path":"objects[\"Hero\"].animation_data.drivers[0].driver.variables[0].targets[0].id","value":"<datablock name>"}"#),
        "{hero_driver}"
    );
    let zero = find(issues, |i| i["code"] == "zero_scale").unwrap();
    assert!(
        zero["message"].as_str().unwrap().contains("axis Y"),
        "{zero}"
    );

    // A new scene starts a new baseline.
    h.ok("session.reset", json!({}));
    let fresh = h.exec("result = 1");
    assert_eq!(fresh["health"]["diff"]["since"], "before_run");
    assert_eq!(fresh["health"]["diff"]["objects"]["added"], 0);
}
