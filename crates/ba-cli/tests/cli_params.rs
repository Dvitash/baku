//! Regression tests for typed flag coercion and local validation (tear P-CLI findings): the CLI
//! validates with ba-spec's validator, reads union types in declared order, keeps root anyOf
//! properties typed, lets typed flags win over --json wherever they stand, and gives every usage
//! error a fix_hint naming the flag.

use ba_cli::args;
use ba_cli::error::CliError;
use ba_cli::params::coerce_params_with_stdin;
use ba_spec::{CommandExample, CommandPlane, CommandSpec, SpecRegistry};
use serde_json::{Value, json};

fn spec(name: &str) -> CommandSpec {
    SpecRegistry::find_command(name).expect("registered command")
}

fn run(name: &str, tokens: &[&str]) -> Result<Value, CliError> {
    run_spec(&spec(name), tokens)
}

fn run_spec(spec: &CommandSpec, tokens: &[&str]) -> Result<Value, CliError> {
    let tokens: Vec<String> = tokens.iter().map(|token| token.to_string()).collect();
    coerce_params_with_stdin(spec, &tokens, &mut std::io::empty())
}

/// A usage error: VALIDATION_ERROR, exit 2, and a hint; `flag` named in the message or hint.
fn rejected(result: Result<Value, CliError>, flag: Option<&str>) -> CliError {
    let error = result.expect_err("must be rejected");
    assert_eq!(error.code, "VALIDATION_ERROR", "{error:?}");
    assert_eq!(error.exit, 2, "{error:?}");
    let hint = error.fix_hint.clone().unwrap_or_default();
    assert!(!hint.trim().is_empty(), "no fix_hint: {error:?}");
    if let Some(flag) = flag {
        assert!(
            error.message.contains(flag) || hint.contains(flag),
            "{flag} not named: {error:?}"
        );
    }
    error
}

fn synthetic(params_schema: Value) -> CommandSpec {
    CommandSpec {
        name: "demo.apply".into(),
        category: "demo".into(),
        summary: "Demo".into(),
        description: "Demo".into(),
        side_effects: "None".into(),
        cost_hint: "< 1 ms".into(),
        params_schema,
        result_schema: json!({"type": "object", "properties": {}}),
        examples: vec![CommandExample {
            params: json!({}),
            note: "Demo".into(),
        }],
        mutating: false,
        returns_image: false,
        plane: CommandPlane::Scene,
    }
}

#[test]
fn one_of_needs_exactly_one_branch() {
    rejected(
        run(
            "mesh.bmesh_ops",
            &["--object", "Hero", "--json", r#"{"ops":[{}]}"#],
        ),
        Some("--ops.0"),
    );
}

#[test]
fn union_types_accept_every_member() {
    run(
        "compositor.apply",
        &[
            "--json",
            r#"{"links":[{"from_socket":0,"to_socket":"Image"}]}"#,
        ],
    )
    .expect("to_socket is string|integer");
    let controls = r#"[{"name":"jaw","default":false},{"name":"tag","default":"a"}]"#;
    run(
        "rig.define_controls",
        &["--object", "Hero", "--controls", controls],
    )
    .expect("default is number|boolean|string");
}

#[test]
fn union_flag_text_tries_types_in_declared_order() {
    let spec = synthetic(json!({
        "type": "object",
        "properties": {
            "nb": {"type": ["number", "boolean"]},
            "si": {"type": ["string", "integer"]},
            "ni": {"type": ["integer", "null"]}
        },
        "additionalProperties": false
    }));
    assert_eq!(
        run_spec(&spec, &["--nb", "false", "--si", "0", "--ni", "null"]).unwrap(),
        json!({"nb": false, "si": "0", "ni": null})
    );
    assert_eq!(run_spec(&spec, &["--nb=2.5"]).unwrap(), json!({"nb": 2.5}));
    let error = rejected(run_spec(&spec, &["--nb", "maybe"]), Some("--nb"));
    assert!(error.message.contains("number or boolean"), "{error:?}");
}

#[test]
fn alternatives_hint_says_what_is_accepted() {
    let error = rejected(
        run("material.create", &["--name", "M", "--base_color", "#zz"]),
        Some("--base_color"),
    );
    let hint = error.fix_hint.unwrap_or_default();
    assert!(
        hint.contains("array") && hint.contains("string matching"),
        "{hint}"
    );
}

#[test]
fn numeric_exclusive_bounds_are_checked() {
    rejected(
        run("camera.configure", &["--clip_end", "0"]),
        Some("--clip_end"),
    );
}

#[test]
fn object_and_array_keywords_are_checked() {
    rejected(
        run(
            "config.set",
            &["--json", r#"{"gpu":false}"#, "--values", "{}"],
        ),
        Some("--values"),
    );
    rejected(
        run("config.reset", &["--keys", r#"["gpu","gpu"]"#]),
        Some("--keys"),
    );
    // additionalProperties given as a schema: no command declares one that rejects a
    // value, so the validator's handling of it is checked on its own schema.
    rejected(
        run_spec(
            &synthetic(json!({
                "type": "object",
                "properties": {
                    "batch": {"type": "object", "additionalProperties": {"type": "array"}}
                },
                "additionalProperties": false
            })),
            &["--json", r#"{"batch":{"ka":"zz"}}"#],
        ),
        Some("--batch.ka"),
    );
    // minItems on an array schema without items, likewise.
    rejected(
        run_spec(
            &synthetic(json!({
                "type": "object",
                "properties": {
                    "keys": {"type": "array", "items": {"type": "array", "minItems": 2}}
                },
                "additionalProperties": false
            })),
            &["--json", r#"{"keys":[[1],[0,0]]}"#],
        ),
        Some("--keys.0"),
    );
    // Tuple items.
    rejected(
        run(
            "compositor.apply",
            &["--json", r#"{"links":[{"to":[5,0]}]}"#],
        ),
        Some("--links.0.to"),
    );
}

#[test]
fn untyped_parameters_accept_null() {
    assert_eq!(
        run(
            "rna.set",
            &["--path", "scene.render.fps", "--value", "null"]
        )
        .unwrap(),
        json!({"path": "scene.render.fps", "value": null})
    );
    run("rna.set", &["--json", r#"{"path":"x","value":null}"#]).expect("null via --json");
}

#[test]
fn root_any_of_keeps_flags_typed_and_checks_alternatives() {
    // Two alternative sources plus shared options (no shipped spec has such a root anyOf now).
    let mut install = spec("addon.install");
    install.params_schema = json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "minLength": 1},
            "package": {"type": "string", "minLength": 1},
            "enable": {"type": "boolean", "default": true}
        },
        "anyOf": [{"required": ["path"]}, {"required": ["package"]}],
        "additionalProperties": false
    });
    let run = |_: &str, tokens: &[&str]| run_spec(&install, tokens);
    assert_eq!(
        run("addon.install", &["--path", "/tmp/a.zip", "--enable=false"]).unwrap(),
        json!({"path": "/tmp/a.zip", "enable": false})
    );
    let error = rejected(run("addon.install", &["--enable=false"]), None);
    let hint = error.fix_hint.unwrap_or_default();
    assert!(
        hint.contains("--path") && hint.contains("--package"),
        "{hint}"
    );
    rejected(
        run("addon.install", &["--path", "/tmp/a.zip", "--enable=zza"]),
        Some("--enable"),
    );
    assert_eq!(
        run("addon.install", &["--path", "/tmp/a.zip", "--enable"]).unwrap(),
        json!({"path": "/tmp/a.zip", "enable": true})
    );
    rejected(
        run("addon.install", &["--json", r#"{"path":7}"#]),
        Some("--path"),
    );
}

#[test]
fn a_parameter_named_params_takes_the_params_flag() {
    assert_eq!(
        run(
            "object.create",
            &["--type", "uv_sphere", "--params", r#"{"segments":48}"#]
        )
        .unwrap(),
        json!({"type": "uv_sphere", "params": {"segments": 48}})
    );
    assert_eq!(
        run(
            "python.exec",
            &["--json", r#"{"code":"result = params"}"#, "--params={}"]
        )
        .unwrap(),
        json!({"code": "result = params", "params": {}})
    );
    rejected(
        run("python.exec", &["--code", "x", "--params", "[1]"]),
        Some("--params"),
    );
    // Commands without a 'params' parameter keep --params as the whole-object source.
    assert_eq!(
        run("addon.disable", &["--params", r#"{"module":"m"}"#]).unwrap(),
        json!({"module": "m"})
    );
}

#[test]
fn typed_flags_beat_json_wherever_they_stand() {
    assert_eq!(
        run(
            "config.reset",
            &["--persist=false", "--json", r#"{"persist":true}"#]
        )
        .unwrap(),
        json!({"persist": false})
    );
    assert_eq!(
        run(
            "object.delete",
            &[
                r#"--objects=["Keep"]"#,
                "--json",
                r#"{"objects":["Drop","Gone"],"purge_orphans":true}"#
            ]
        )
        .unwrap(),
        json!({"objects": ["Keep"], "purge_orphans": true})
    );
    // Two whole-object sources deep-merge, the later one winning per key.
    assert_eq!(
        run(
            "camera.configure",
            &[
                "--json",
                r#"{"name":"A","lens":35}"#,
                "--params",
                r#"{"lens":50}"#
            ]
        )
        .unwrap(),
        json!({"name": "A", "lens": 50})
    );
}

#[test]
fn usage_errors_carry_a_hint_naming_the_flag() {
    for (argv, flag) in [
        (&["--session=", "session.ping"][..], "--session"),
        (&["--socket=", "session.ping"][..], "--socket"),
        (&["--runtime-dir=", "session.ping"][..], "--runtime-dir"),
        (&["--timeout", "0", "session.ping"][..], "--timeout"),
        (&["--timeout=0ms", "session.ping"][..], "--timeout"),
        (&["--pretty=maybe", "session.ping"][..], "--pretty"),
        (&["--no-start=2", "session.ping"][..], "--no-start"),
    ] {
        let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
        let error = args::parse(&argv).expect_err("bad global");
        assert_eq!(error.code, "PARSE_ERROR");
        let hint = error.fix_hint.clone().unwrap_or_default();
        assert!(!hint.is_empty(), "{error:?}");
        assert!(
            error.message.contains(flag) || hint.contains(flag),
            "{error:?}"
        );
    }

    rejected(run("session.ping", &["--json"]), Some("--json"));
    rejected(run("session.ping", &["--params"]), Some("--params"));
    for bad in ["[1]", "3", r#""s""#, "null"] {
        rejected(
            run("session.ping", &[&format!("--json={bad}")]),
            Some("--json"),
        );
    }
    rejected(
        run(
            "session.ping",
            &["--json", "@/nonexistent-ba-cli-test/p.json"],
        ),
        Some("--json"),
    );
    rejected(run("render.frame", &["--samples=0"]), Some("--samples"));
    rejected(run("addon.disable", &["--module="]), Some("--module"));
    rejected(
        run("camera.configure", &["--name", "Cam", "--name.inner", "1"]),
        Some("--name.inner"),
    );
    rejected(
        run(
            "camera.configure",
            &["--json", r#"{"location":5}"#, "--location.0", "1"],
        ),
        Some("--location.0"),
    );
}

#[test]
fn a_nested_key_passed_at_the_top_level_points_at_its_dotted_flag() {
    let error = rejected(
        run(
            "object.create",
            &["--type", "light", "--light_type", "AREA"],
        ),
        Some("--params.light_type"),
    );
    assert!(
        error
            .message
            .contains("light_type is not a top-level parameter; pass it inside params"),
        "{error:?}"
    );
    assert!(
        error
            .fix_hint
            .unwrap()
            .starts_with("--light_type is not a parameter here; pass --params.light_type VALUE"),
    );
    let error = rejected(
        run(
            "object.create",
            &["--json", r#"{"type":"light","light_type":"AREA"}"#],
        ),
        Some("--params.light_type"),
    );
    assert!(
        error
            .message
            .contains("light_type is not a top-level parameter"),
        "{error:?}"
    );
    assert_eq!(
        run(
            "object.create",
            &["--type", "light", "--params.light_type", "AREA"]
        )
        .unwrap(),
        json!({"type": "light", "params": {"light_type": "AREA"}})
    );
}

#[test]
fn rna_set_value_flag_reads_json_then_raw_text() {
    // rna.set value is untyped: JSON first (so '["lift"]' is an array, which the daemon rejects
    // for a STRING property with the JSON-quoted form to send), else the raw text.
    let value =
        |text: &str| run("rna.set", &["--path", "p", "--value", text]).unwrap()["value"].clone();
    assert_eq!(value(r#"["lift"]"#), json!(["lift"]));
    assert_eq!(value(r#""[\"lift\"]""#), json!("[\"lift\"]"));
    assert_eq!(value("lift"), json!("lift"));
    assert_eq!(value("1"), json!(1));
    assert_eq!(value(r#""1""#), json!("1"));
}

#[test]
fn an_unknown_flag_names_the_parameter_it_probably_meant() {
    let error = rejected(
        run("render.frame", &["--frames", "[1, 2]"]),
        Some("--frame"),
    );
    assert!(
        error.message.ends_with("(did you mean frame?)"),
        "{error:?}"
    );
    assert!(
        error.fix_hint.unwrap().contains("did you mean --frame?"),
        "hint names the flag"
    );
    let error = rejected(
        run("snapshot.diff", &["--json", r#"{"snapshot": "s1"}"#]),
        Some("--snapshot"),
    );
    assert!(
        error.fix_hint.unwrap().contains("did you mean --name?"),
        "hint names the flag"
    );
}
