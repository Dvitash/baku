//! Step 1 regressions: the short describe names where output goes, and an unknown parameter is
//! never "suggested" to a caller who already supplied it.

use ba_spec::SpecRegistry;
use ba_spec::describe::short_text;
use serde_json::json;

/// The signature line of the short describe text, as `ba describe X` prints it (without
/// `--json`).
fn signature(command: &str) -> String {
    let registry = SpecRegistry::load_all();
    let spec = registry.get(command).unwrap();
    let more = format!("More: ba describe {command} --full; ba guide");
    short_text(spec, &more)
        .lines()
        .next()
        .unwrap()
        .split(" -> ")
        .next()
        .unwrap()
        .to_string()
}

/// Whether the signature shows a parameter (not just its name inside another item's type).
fn shows_param(line: &str, name: &str) -> bool {
    line.split(' ').skip(1).any(|item| {
        item.trim_start_matches('+')
            .split(',')
            .any(|item| item.split([':', '=', '?']).next() == Some(name))
    })
}

#[test]
fn short_describe_shows_where_the_output_goes() {
    for (command, param) in [
        ("render.contact_sheet", "path"),
        ("render.frame", "path"),
        ("render.sequence", "out_dir"),
    ] {
        let line = signature(command);
        assert!(shows_param(&line, param), "{command} hides {param}: {line}");
    }
}

#[test]
fn an_unknown_key_is_not_suggested_to_the_caller_who_gave_it() {
    // target_type is required and already given, so the only useful suggestion is target.
    let schema = SpecRegistry::find_command("nodegraph.inspect")
        .unwrap()
        .params_schema;
    let params = json!({"target_type": "material", "target_name": "Foo"});
    assert_eq!(
        ba_spec::validate_params(&params, &schema),
        vec!["params.target_name: unexpected parameter (did you mean target?)"]
    );
    // The fix is the corrected call, not a second target_type.
    assert_eq!(
        ba_spec::fix_for("nodegraph.inspect", &params, &schema).unwrap()["params"],
        json!({"target_type": "material", "target": "Foo"})
    );
    let error = ba_spec::check("nodegraph.inspect", &params, &schema).unwrap_err();
    assert!(
        error.message.contains("did you mean target?"),
        "{}",
        error.message
    );
    assert!(!error.hint.contains("target_type"), "{}", error.hint);
}

#[test]
fn a_close_spelling_of_a_given_parameter_is_not_suggested_back() {
    let schema = SpecRegistry::find_command("render.frame")
        .unwrap()
        .params_schema;
    let params = json!({"path": "/tmp/a.png", "pathh": "/tmp/b.png"});
    assert_eq!(
        ba_spec::validate_params(&params, &schema),
        vec!["params.pathh: unexpected parameter"]
    );
    let error = ba_spec::check("render.frame", &params, &schema).unwrap_err();
    assert!(!error.hint.contains("use one of: path,"), "{}", error.hint);
}
