//! Finding and repairing an invalid driver without Python: scene.object_inspect lists driver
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
    let script = std::env::temp_dir().join(format!("ba-driver-repair-{}.py", std::process::id()));
    std::fs::write(&script, BUILD).expect("write the setup script");
    let built = h.ok(
        "python.run_file",
        json!({"path": script.to_string_lossy(), "health": true}),
    );

    // The health block of the run names the unresolved target and its rna.set path.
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
    // fix: ready-to-send params with the nearest custom property ("lfit" -> "lift").
    let fix_params = json!({"path": format!("{TARGET_RNA}.data_path"), "value": "[\"lift\"]"});
    assert_eq!(
        issues[0]["fix"],
        json!({"command": "rna.set", "params": fix_params, "cli": format!("ba rna.set --json '{fix_params}'")})
    );
    // The hint has the params object only; the shell-quoted CLI line is fix.cli.
    let hint = issues[0]["fix_hint"].as_str().unwrap();
    assert!(
        hint.starts_with(&format!(
            "Send rna.set params {fix_params}. Then run scene.validate"
        )),
        "{hint}"
    );
    assert!(!hint.contains("--json"), "{hint}");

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

    // A JSON array for a STRING property (the CLI reads --value '["lift"]' as one): the error
    // names what arrived and the JSON string to send instead, for --json / MCP and the CLI flag.
    let err = h
        .run(
            "rna.set",
            json!({"path": format!("{TARGET}.data_path"), "value": ["lift"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError);
    assert!(
        err.message
            .contains("is a STRING property and needs a JSON string; got a JSON array: [\"lift\"]"),
        "{err:?}"
    );
    let details = err.details.clone().unwrap();
    assert_eq!(details["received_type"], "array");
    assert_eq!(details["suggested_value"], "[\"lift\"]");
    let hint = err.fix_hint.clone().unwrap();
    assert!(hint.contains(r#""value":"[\"lift\"]"}"#), "{hint}");
    assert!(
        hint.contains(r#"The value is the text ["lift"] as one JSON string, not a JSON array."#),
        "{hint}"
    );
    assert!(
        !hint.contains("--json") && !hint.contains("--value"),
        "{hint}"
    );
    // The CLI forms live in details.cli (ba-mcp drops it).
    let cli = details["cli"].as_str().unwrap();
    assert!(cli.starts_with(r#"ba rna.set --json '{"path":"#), "{cli}");
    assert!(cli.contains(r#"--value '"[\"lift\"]"'"#), "{cli}");
    // On a driver data_path the suggestion that resolves wins: ["location"] is no custom
    // property of Crate, its one string is a property path that resolves.
    let err = h
        .run(
            "rna.set",
            json!({"path": format!("{TARGET}.data_path"), "value": ["location"]}),
        )
        .unwrap_err();
    assert_eq!(err.details.unwrap()["suggested_value"], "location");
    // Elsewhere a one-element string array suggests its string, anything else its JSON text.
    let err = h
        .run(
            "rna.set",
            json!({"path": "scene.render.filepath", "value": ["//out/"]}),
        )
        .unwrap_err();
    assert_eq!(err.details.unwrap()["suggested_value"], "//out/");
    assert!(
        err.fix_hint
            .unwrap()
            .ends_with("The value is the text //out/ as one JSON string, not a JSON array."),
    );
    let err = h
        .run(
            "rna.set",
            json!({"path": "scene.render.filepath", "value": ["a", "b"]}),
        )
        .unwrap_err();
    assert_eq!(err.details.unwrap()["suggested_value"], "[\"a\",\"b\"]");

    // A string JSON-quoted once too often is written, but the driver is re-evaluated: still
    // invalid, with a warning and a fix that decodes it.
    let set = h.ok(
        "rna.set",
        json!({"path": format!("{TARGET}.data_path"), "value": "\"[\\\"lift\\\"]\""}),
    );
    assert_eq!(set["changed"], true);
    assert_eq!(set["driver"]["is_valid"], false, "{set}");
    assert_eq!(
        set["driver"]["rna_path"],
        "objects[\"Crate\"].animation_data.drivers[0]"
    );
    assert_eq!(set["driver"]["issues"][0]["fix"]["params"], fix_params);
    // One warning names the double encoding with the decoded params (the path as sent), the
    // other the params that repair the driver (the same value).
    let warnings: Vec<&str> = set["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(warnings.len(), 2, "{set}");
    assert!(
        warnings[0].starts_with(
            "The value is a JSON-encoded string, so the property now holds its quotes"
        ) && warnings[0].ends_with(&format!(
            "send params {}.",
            json!({"path": format!("{TARGET}.data_path"), "value": "[\"lift\"]"})
        )),
        "{set}"
    );
    assert!(
        warnings[1]
            .starts_with("The driver is still invalid after this write: Driver Crate.location[2]")
            && warnings[1].ends_with(&format!("To repair it, send rna.set params {fix_params}.")),
        "{set}"
    );
    // A misspelled RNA property is matched against the target's property names.
    let set = h.ok(
        "rna.set",
        json!({"path": format!("{TARGET}.data_path"), "value": "locaton[0]"}),
    );
    assert_eq!(set["driver"]["is_valid"], false, "{set}");
    assert_eq!(
        set["driver"]["issues"][0]["fix"]["params"]["value"],
        "location[0]"
    );
    // Nothing close: a placeholder the hint says to replace.
    let set = h.ok(
        "rna.set",
        json!({"path": format!("{TARGET}.data_path"), "value": "[\"zzzzzz\"]"}),
    );
    let issue = &set["driver"]["issues"][0];
    assert!(
        issue["fix"]["params"]["value"]
            .as_str()
            .unwrap()
            .starts_with("<property path on the target"),
        "{issue}"
    );
    assert!(
        issue["fix_hint"]
            .as_str()
            .unwrap()
            .contains("Replace the <placeholder> first.")
    );

    // The fix's params repair the driver in place (single-quoted path works too).
    let set = h.ok(
        "rna.set",
        json!({"path": format!("{TARGET}.data_path"), "value": "[\"lift\"]"}),
    );
    assert_eq!(set["previous"], "[\"zzzzzz\"]");
    assert_eq!(set["changed"], true);
    assert_eq!(set["driver"]["is_valid"], true, "{set}");
    assert!(set.get("warnings").is_none(), "{set}");
    // Writes outside drivers carry no driver report.
    let set = h.ok(
        "rna.set",
        json!({"path": "objects['Crate'].location[0]", "value": 0.0}),
    );
    assert!(set.get("driver").is_none(), "{set}");

    // Unambiguous strings for INT/FLOAT/BOOLEAN properties are read as what they spell, with a
    // warning; anything else keeps the type error with the value to send.
    let set = h.ok(
        "rna.set",
        json!({"path": "scene.frame_current", "value": " 3 "}),
    );
    assert_eq!(set["value"], 3, "{set}");
    assert_eq!(
        set["warnings"],
        json!([
            "'scene.frame_current' is an INT property: the string value \" 3 \" was read as 3. \
             Send JSON numbers unquoted."
        ])
    );
    let set = h.ok(
        "rna.set",
        json!({"path": "objects['Crate'].rotation_euler", "value": ["0", 0.5, "1.5e0"]}),
    );
    assert_eq!(set["value"], json!([0.0, 0.5, 1.5]), "{set}");
    assert!(
        set["warnings"][0]
            .as_str()
            .unwrap()
            .contains("FLOAT property")
    );
    let set = h.ok(
        "rna.set",
        json!({"path": "scene.render.use_simplify", "value": "True"}),
    );
    assert_eq!(set["value"], true, "{set}");
    assert!(
        set["warnings"][0]
            .as_str()
            .unwrap()
            .ends_with("Send JSON booleans unquoted.")
    );
    h.ok(
        "rna.set",
        json!({"path": "scene.render.use_simplify", "value": false}),
    );
    let err = h
        .run(
            "rna.set",
            json!({"path": "scene.frame_current", "value": "1.5"}),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError);
    assert!(
        err.message.contains(
            "is an INT property and needs a JSON number (a whole number); got a JSON string: \"1.5\""
        ),
        "{err:?}"
    );
    let err = h
        .run(
            "rna.set",
            json!({"path": "objects['Crate'].location[1]", "value": "abc"}),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
    let err = h
        .run(
            "rna.set",
            json!({"path": "scene.render.use_simplify", "value": "yes"}),
        )
        .unwrap_err();
    assert_eq!(
        err.details.as_ref().unwrap()["suggested_value"],
        true,
        "{err:?}"
    );
    h.ok(
        "rna.set",
        json!({"path": "scene.frame_current", "value": 1}),
    );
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
