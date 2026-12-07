//! Lenient coercion of unambiguous strings, refusals with an example, and the fix as data.

use ba_spec::{SpecRegistry, check, coerce_params, fix_for, validate_params};
use serde_json::json;

fn schema(command: &str) -> serde_json::Value {
    SpecRegistry::find_command(command).unwrap().params_schema
}

#[test]
fn unambiguous_strings_are_read_as_their_types() {
    let schema = schema("render.preview");
    let mut params =
        json!({"width": "320", "height": " 180 ", "inline_thumbnail": "true", "samples": "1"});
    coerce_params(&mut params, &schema);
    assert_eq!(
        params,
        json!({"width": 320, "height": 180, "inline_thumbnail": true, "samples": 1})
    );
    assert!(validate_params(&params, &schema).is_empty());
    let mut params = json!({"inline_thumbnail": "0"});
    coerce_params(&mut params, &schema);
    assert_eq!(params["inline_thumbnail"], false);
}

#[test]
fn other_strings_are_refused_with_an_example() {
    let schema = schema("render.preview");
    let mut params = json!({"width": "wide", "inline_thumbnail": "yes please"});
    coerce_params(&mut params, &schema);
    assert_eq!(params["width"], "wide");
    let errors = validate_params(&params, &schema);
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("params.width: expected type integer, got string: send ")),
        "{errors:?}"
    );
    // A string parameter keeps a numeric-looking string.
    let schema = self::schema("object.create");
    let mut params = json!({"type": "cube", "name": "110"});
    coerce_params(&mut params, &schema);
    assert_eq!(params["name"], "110");
}

#[test]
fn an_unknown_argument_gets_the_corrected_call_or_the_accepted_names() {
    let schema = schema("object.transform");
    let fix = fix_for(
        "object.transform",
        &json!({"nme": "Cube", "location": [1, 2, 3]}),
        &schema,
    )
    .unwrap();
    assert_eq!(
        fix,
        json!({"cmd": "object.transform", "params": {"name": "Cube", "location": [1, 2, 3]}})
    );

    let fix = fix_for(
        "object.transform",
        &json!({"name": "Cube", "zzzz": 1}),
        &schema,
    )
    .unwrap();
    assert_eq!(fix["param"], "params.zzzz");
    let accepted = fix["accepted"].as_array().unwrap();
    let declared = schema["properties"].as_object().unwrap().len();
    assert_eq!(accepted.len(), declared);

    let fix = fix_for(
        "object.transform",
        &json!({"name": "Cube", "locaton": [0, 0, 1]}),
        &schema,
    )
    .unwrap();
    assert_eq!(fix["params"]["location"], json!([0, 0, 1]));
    let invalid = check(
        "object.transform",
        &json!({"name": "Cube", "zzzz": 1}),
        &schema,
    )
    .unwrap_err();
    assert_eq!(invalid.details["fix"]["param"], "params.zzzz");
    assert!(invalid.hint.contains("location"), "{}", invalid.hint);
}

#[test]
fn a_value_outside_an_enum_gets_the_accepted_values() {
    let schema = schema("render.preview");
    let fix = fix_for("render.preview", &json!({"preview_mode": "fast"}), &schema).unwrap();
    assert_eq!(fix["param"], "params.preview_mode");
    assert!(
        fix["accepted"]
            .as_array()
            .unwrap()
            .contains(&json!("eevee_fast"))
    );
}
