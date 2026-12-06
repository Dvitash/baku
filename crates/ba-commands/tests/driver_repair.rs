//! Finding and repairing an invalid driver without python.exec: scene.object_inspect lists driver
//! variables and targets, scene.validate names the unresolved target and a fix_hint with the exact
//! rna.set path, rna.get / rna.set resolve animation_data.drivers[...] paths (single-quoted keys
//! included) and NOT_FOUND names the failing segment. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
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
    fn run(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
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
        let out = self
            .run(cmd, params)
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"));
        let schema = &self.specs.get(cmd).unwrap().result_schema;
        let errors = ba_spec::validate_params(&out, schema);
        assert!(
            errors.is_empty(),
            "{cmd} result vs schema: {errors:?}\n{out}"
        );
        out
    }
}

// Crate.location[2] = lift * 2 + 1 with the variable's target path misspelled; a valid TRANSFORMS
// driver on Crate.rotation_euler[2] and a driver on the mesh data.
const BUILD: &str = r#"
D = bpy.data
mesh = D.meshes.new('CrateMesh')
mesh.from_pydata([(0,0,0),(1,0,0),(1,1,0)], [], [(0,1,2)])
crate = D.objects.new('Crate', mesh)
bpy.context.scene.collection.objects.link(crate)
crate['lift'] = 0.5
d = crate.driver_add('location', 2).driver
d.type = 'SCRIPTED'; d.expression = 'lift * 2 + 1'
v = d.variables.new(); v.name = 'lift'; v.type = 'SINGLE_PROP'
v.targets[0].id = crate; v.targets[0].data_path = '["lfit"]'
r = crate.driver_add('rotation_euler', 2).driver
r.type = 'SCRIPTED'; r.expression = 'rx'
v = r.variables.new(); v.name = 'rx'; v.type = 'TRANSFORMS'
v.targets[0].id = crate; v.targets[0].transform_type = 'ROT_X'; v.targets[0].transform_space = 'LOCAL_SPACE'
mesh['ext'] = 1.0
m = mesh.driver_add('["ext"]').driver
m.type = 'SCRIPTED'; m.expression = '0.25'
result = True
"#;

const TARGET: &str = "objects['Crate'].animation_data.drivers[0].driver.variables[0].targets[0]";
const TARGET_RNA: &str =
    "objects[\"Crate\"].animation_data.drivers[0].driver.variables[0].targets[0]";

fn invalid_driver_issues(report: &Value) -> Vec<Value> {
    report["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["code"] == "invalid_driver")
        .cloned()
        .collect()
}

#[test]
fn invalid_driver_is_found_inspected_and_repaired_in_place() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-driver-repair"),
        cfg: BaConfig::default(),
    };
    h.ok("session.reset", json!({}));
    let built = h.ok("python.exec", json!({"code": BUILD, "health": true}));

    // The python health block names the unresolved target and its rna.set path.
    let items = &built["health"]["invalid_drivers"]["items"];
    assert_eq!(items.as_array().unwrap().len(), 1, "{built}");
    assert_eq!(items[0]["reason"], "invalid_target");
    assert_eq!(items[0]["variable"], "lift");
    assert_eq!(
        items[0]["target"],
        json!({"id": "Crate", "data_path": "[\"lfit\"]"})
    );
    assert_eq!(items[0]["rna_path"], TARGET_RNA);

    // scene.validate: message names the target, fix_hint the exact command.
    let report = h.ok("scene.validate", json!({}));
    let issues = invalid_driver_issues(&report);
    assert_eq!(issues.len(), 1, "{report}");
    let message = issues[0]["message"].as_str().unwrap();
    assert!(
        message.contains("variable 'lift' targets Crate[\"lfit\"], which does not resolve"),
        "{message}"
    );
    let hint = issues[0]["fix_hint"].as_str().unwrap();
    assert!(
        hint.starts_with(&format!("rna.set path='{TARGET_RNA}.data_path'")),
        "{hint}"
    );

    // scene.object_inspect: variables and targets, per-target validity, rna_path, source.
    let crate_row = h.ok("scene.object_inspect", json!({"name": "Crate"}));
    let drivers = crate_row["drivers"].as_array().unwrap();
    let lift = drivers
        .iter()
        .find(|d| d["data_path"] == "location" && d["index"] == 2)
        .expect("location driver");
    assert_eq!(lift["source"], "object");
    assert_eq!(lift["is_valid"], false);
    assert_eq!(
        lift["rna_path"],
        "objects[\"Crate\"].animation_data.drivers[0]"
    );
    assert_eq!(
        lift["variables"],
        json!([{"name": "lift", "type": "SINGLE_PROP", "is_valid": true, "targets": [
            {"id_type": "OBJECT", "id": "Crate", "data_path": "[\"lfit\"]", "is_valid": false}
        ]}])
    );
    let rot = drivers
        .iter()
        .find(|d| d["data_path"] == "rotation_euler")
        .expect("rotation driver");
    let rot_target = &rot["variables"][0]["targets"][0];
    assert_eq!(rot["variables"][0]["type"], "TRANSFORMS");
    assert_eq!(rot_target["transform_type"], "ROT_X");
    assert_eq!(rot_target["transform_space"], "LOCAL_SPACE");
    assert_eq!(rot_target["rotation_mode"], "AUTO");
    assert_eq!(rot_target["bone_target"], "");
    assert!(rot_target.get("data_path").is_none(), "{rot_target}");
    let data = drivers
        .iter()
        .find(|d| d["source"] == "data")
        .expect("mesh data driver");
    assert_eq!(data["data_path"], "[\"ext\"]");
    assert_eq!(
        data["rna_path"],
        "meshes[\"CrateMesh\"].animation_data.drivers[0]"
    );

    // rna.get resolves driver paths, with single- or double-quoted keys.
    for path in [
        format!("{TARGET}.data_path"),
        format!("{TARGET_RNA}.data_path"),
    ] {
        let got = h.ok("rna.get", json!({"path": path}));
        assert_eq!(got["value"], "[\"lfit\"]", "{got}");
        assert_eq!(got["path"], path.as_str());
    }
    let id = h.ok("rna.get", json!({"path": format!("{TARGET}.id")}));
    assert_eq!(id["value"], "Crate");

    // NOT_FOUND names the failing segment and what exists at the last resolved one.
    let err = h
        .run("rna.get", json!({"path": format!("{TARGET}.dat")}))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    let details = err.details.clone().unwrap();
    assert_eq!(details["segment"], "dat", "{details}");
    assert_eq!(details["resolved"], TARGET_RNA);
    assert_eq!(details["rna_type"], "DriverTarget");
    assert!(
        details["available"]
            .as_array()
            .unwrap()
            .contains(&json!("data_path"))
    );
    let err = h
        .run("rna.get", json!({"path": "objects['Crat'].location"}))
        .unwrap_err();
    let details = err.details.clone().unwrap();
    assert_eq!(details["segment"], "[\"Crat\"]", "{details}");
    assert_eq!(details["resolved"], "objects");
    assert_eq!(details["resolved_kind"], "collection");
    assert!(
        details["available"]
            .as_array()
            .unwrap()
            .contains(&json!("[\"Crate\"]"))
    );
    let err = h
        .run(
            "rna.get",
            json!({"path": "objects['Crate'].animation_data.drivers[7].driver"}),
        )
        .unwrap_err();
    let details = err.details.clone().unwrap();
    assert_eq!(details["segment"], "[7]", "{details}");
    assert_eq!(details["available_total"], 2);

    // The fix_hint's command repairs the driver in place (single-quoted path works too).
    let set = h.ok(
        "rna.set",
        json!({"path": format!("{TARGET}.data_path"), "value": "[\"lift\"]"}),
    );
    assert_eq!(set["previous"], "[\"lfit\"]");
    assert_eq!(set["changed"], true);
    let report = h.ok("scene.validate", json!({}));
    assert!(invalid_driver_issues(&report).is_empty(), "{report}");
    let crate_row = h.ok("scene.object_inspect", json!({"name": "Crate"}));
    let lift = &crate_row["drivers"][0];
    assert_eq!(lift["is_valid"], true, "{lift}");
    assert_eq!(lift["expression"], "lift * 2 + 1");
    assert_eq!(lift["variables"][0]["targets"][0]["is_valid"], true);
    // lift = 0.5 -> location.z = 2.0 after evaluation.
    let z = crate_row["transform"]["location"][2].as_f64().unwrap();
    assert!((z - 2.0).abs() < 1e-4, "{crate_row}");
}
