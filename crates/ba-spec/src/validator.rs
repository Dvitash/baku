use regex_lite::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Validate command parameters against the JSON Schema subset used by
/// [`CommandSpec::params_schema`](crate::schema::CommandSpec).
///
/// Returns one human-readable message per problem, each prefixed with the JSON
/// path of the offending value (for example `params.name: missing required parameter`).
/// An empty vector means the parameters are valid.
///
/// Supported keywords: `type` (including unions such as `["string", "null"]`),
/// `required`, `properties`, `additionalProperties` (boolean or schema),
/// `enum`, `const`, `minimum`/`maximum`, `exclusiveMinimum`/`exclusiveMaximum`,
/// `minLength`/`maxLength`, `pattern`, `minItems`/`maxItems`, `uniqueItems`,
/// `items` (schema or tuple), `minProperties`/`maxProperties`, `anyOf`, `oneOf`
/// and `allOf`. Combinators apply together with their sibling keywords, as in
/// JSON Schema. `pattern` is an unanchored regex search, as in JSON Schema; a
/// pattern that does not compile rejects the value.
///
/// Unknown keywords are ignored, so the schema can carry documentation-only
/// annotations (for example `description`) without affecting validation.
pub fn validate_params(params: &Value, schema: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    if !params.is_object() {
        errs.push("params must be a JSON object".to_string());
        return errs;
    }
    validate_value(params, schema, "params", &mut errs);
    errs
}

/// The sibling object property whose own properties declare `key`, if any.
fn nested_owner<'a>(
    properties: Option<&'a serde_json::Map<String, Value>>,
    key: &str,
) -> Option<&'a str> {
    properties?.iter().find_map(|(name, schema)| {
        schema
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|nested| nested.contains_key(key))
            .then_some(name.as_str())
    })
}

fn validate_value(value: &Value, schema: &Value, path: &str, errs: &mut Vec<String>) {
    let Some(schema_obj) = schema.as_object() else {
        // A non-object schema (for example `true`) permits any value.
        return;
    };

    if let Some(branches) = schema_obj.get("anyOf").and_then(Value::as_array) {
        let matched = branches.iter().any(|branch| {
            let mut branch_errs = Vec::new();
            validate_value(value, branch, path, &mut branch_errs);
            branch_errs.is_empty()
        });
        if !matched {
            errs.push(format!(
                "{path}: value does not match any allowed schema variant"
            ));
        }
    }

    if let Some(branches) = schema_obj.get("oneOf").and_then(Value::as_array) {
        let matches = branches
            .iter()
            .filter(|branch| {
                let mut branch_errs = Vec::new();
                validate_value(value, branch, path, &mut branch_errs);
                branch_errs.is_empty()
            })
            .count();
        if matches != 1 {
            errs.push(format!(
                "{path}: value must match exactly one schema variant (matched {matches})"
            ));
        }
    }

    if let Some(branches) = schema_obj.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            validate_value(value, branch, path, errs);
        }
    }

    if let Some(expected) = schema_obj.get("type")
        && !matches_type(value, expected)
    {
        errs.push(format!(
            "{path}: expected type {}, got {}",
            describe_expected_type(expected),
            value_type_name(value)
        ));
        return;
    }

    if let Some(enum_values) = schema_obj.get("enum").and_then(Value::as_array)
        && !enum_values.iter().any(|candidate| candidate == value)
    {
        let allowed = enum_values
            .iter()
            .map(compact)
            .collect::<Vec<_>>()
            .join(", ");
        errs.push(format!(
            "{path}: value {} must be one of [{allowed}]",
            compact(value)
        ));
        return;
    }

    if let Some(expected) = schema_obj.get("const")
        && value != expected
    {
        errs.push(format!("{path}: value must be {}", compact(expected)));
        return;
    }

    if let Some(number) = value.as_f64() {
        check_number_bounds(number, schema_obj, path, errs);
    }

    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if let Some(min) = schema_obj.get("minLength").and_then(Value::as_u64)
            && length < min
        {
            errs.push(format!("{path}: string length {length} < minLength {min}"));
        }
        if let Some(max) = schema_obj.get("maxLength").and_then(Value::as_u64)
            && length > max
        {
            errs.push(format!("{path}: string length {length} > maxLength {max}"));
        }
        if let Some(pattern) = schema_obj.get("pattern").and_then(Value::as_str) {
            match pattern_matches(pattern, text) {
                Some(true) => {}
                Some(false) => {
                    errs.push(format!("{path}: string does not match pattern {pattern}"));
                }
                None => errs.push(format!(
                    "{path}: schema pattern {pattern} is not a valid regex"
                )),
            }
        }
    }

    if let Some(items) = value.as_array() {
        check_array_bounds(items, schema_obj, path, errs);
        if let Some(item_schema) = schema_obj.get("items") {
            match item_schema {
                Value::Array(tuple_schemas) => {
                    for (index, (item, item_schema)) in
                        items.iter().zip(tuple_schemas.iter()).enumerate()
                    {
                        validate_value(item, item_schema, &format!("{path}[{index}]"), errs);
                    }
                }
                Value::Object(_) | Value::Bool(_) => {
                    for (index, item) in items.iter().enumerate() {
                        validate_value(item, item_schema, &format!("{path}[{index}]"), errs);
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(object) = value.as_object() {
        check_object_bounds(object, schema_obj, path, errs);
        let properties = schema_obj.get("properties").and_then(Value::as_object);
        if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    errs.push(format!("{path}.{key}: missing required parameter"));
                }
            }
        }
        let additional = schema_obj.get("additionalProperties");
        for (key, child) in object {
            let child_path = format!("{path}.{key}");
            match properties.and_then(|props| props.get(key)) {
                Some(child_schema) => validate_value(child, child_schema, &child_path, errs),
                None => match additional {
                    Some(Value::Bool(false)) => match nested_owner(properties, key) {
                        // The key belongs to a nested object here (object.create's params): say
                        // where it goes, since "params.light_type" reads like that nested object.
                        Some(owner) if path == "params" => errs.push(format!(
                            "{child_path}: unexpected parameter ({key} is not a top-level \
                             parameter; pass it inside {owner}: {{\"{key}\": ...}})"
                        )),
                        Some(owner) => errs.push(format!(
                            "{child_path}: unexpected parameter (pass it inside {path}.{owner}: \
                             {{\"{key}\": ...}})"
                        )),
                        None => match similar_params(key, properties).as_slice() {
                            [] => errs.push(format!("{child_path}: unexpected parameter")),
                            similar => errs.push(format!(
                                "{child_path}: unexpected parameter (did you mean {}?)",
                                similar.join(" or ")
                            )),
                        },
                    },
                    Some(schema @ Value::Object(_)) => {
                        validate_value(child, schema, &child_path, errs);
                    }
                    Some(Value::Bool(true)) | None => {}
                    Some(_) => {}
                },
            }
        }
    }
}

/// The declared parameters an unexpected `key` probably meant, at most three: close spellings
/// (`frames` -> `frame`; keys of three or more characters), else names sharing a whole word with it (`bounds` -> `include_bounds`,
/// `new_name` -> `name`), else the parameters whose description's first sentence names it
/// (`snapshot` -> `name`, "Snapshot to compare against").
pub fn similar_params<'a>(
    key: &str,
    properties: Option<&'a serde_json::Map<String, Value>>,
) -> Vec<&'a str> {
    let Some(properties) = properties else {
        return Vec::new();
    };
    let key = key.to_lowercase();
    // One edit per three characters: keys shorter than that (x, y) get no spelling match.
    let limit = key.chars().count() / 3;
    let words = |text: &str| -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| word.len() >= 3)
            .map(str::to_string)
            .collect()
    };
    let key_words = words(&key);
    type Rule<'r> = &'r dyn Fn(&str, &Value) -> bool;
    let rules: [Rule; 3] = [
        &|name, _| limit > 0 && edit_distance(&key, &name.to_lowercase()) <= limit,
        &|name, _| {
            let name_words = words(name);
            name_words.contains(&key) || key_words.contains(&name.to_lowercase())
        },
        &|_, schema| {
            let description = schema
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let first = description.split(". ").next().unwrap_or("");
            words(first).contains(&key)
        },
    ];
    for rule in rules {
        let mut found: Vec<&str> = properties
            .iter()
            .filter(|(name, schema)| rule(name, schema))
            .map(|(name, _)| name.as_str())
            .collect();
        if !found.is_empty() {
            found.truncate(3);
            return found;
        }
    }
    Vec::new()
}

/// Optimal string alignment distance: Levenshtein plus adjacent transpositions ("lfit" -> "lift"
/// is 1).
pub fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

/// Unanchored regex search, compiling each distinct pattern once. `None` when the
/// pattern does not compile.
fn pattern_matches(pattern: &str, text: &str) -> Option<bool> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Regex>>>> = OnceLock::new();
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache
        .entry(pattern.to_string())
        .or_insert_with(|| Regex::new(pattern).ok())
        .as_ref()
        .map(|regex| regex.is_match(text))
}

fn check_number_bounds(
    number: f64,
    schema: &serde_json::Map<String, Value>,
    path: &str,
    errs: &mut Vec<String>,
) {
    if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
        && number < min
    {
        errs.push(format!("{path}: {number} < minimum {min}"));
    }
    if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
        && number > max
    {
        errs.push(format!("{path}: {number} > maximum {max}"));
    }
    if let Some(min) = schema.get("exclusiveMinimum").and_then(Value::as_f64)
        && number <= min
    {
        errs.push(format!("{path}: {number} <= exclusiveMinimum {min}"));
    }
    if let Some(max) = schema.get("exclusiveMaximum").and_then(Value::as_f64)
        && number >= max
    {
        errs.push(format!("{path}: {number} >= exclusiveMaximum {max}"));
    }
}

fn check_array_bounds(
    items: &[Value],
    schema: &serde_json::Map<String, Value>,
    path: &str,
    errs: &mut Vec<String>,
) {
    let length = items.len() as u64;
    if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
        && length < min
    {
        errs.push(format!("{path}: array length {length} < minItems {min}"));
    }
    if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
        && length > max
    {
        errs.push(format!("{path}: array length {length} > maxItems {max}"));
    }
    if schema.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
        for (index, item) in items.iter().enumerate() {
            if items[..index].iter().any(|previous| previous == item) {
                errs.push(format!("{path}[{index}]: duplicate item (uniqueItems)"));
            }
        }
    }
}

fn check_object_bounds(
    object: &serde_json::Map<String, Value>,
    schema: &serde_json::Map<String, Value>,
    path: &str,
    errs: &mut Vec<String>,
) {
    let length = object.len() as u64;
    if let Some(min) = schema.get("minProperties").and_then(Value::as_u64)
        && length < min
    {
        errs.push(format!(
            "{path}: object has {length} properties < minProperties {min}"
        ));
    }
    if let Some(max) = schema.get("maxProperties").and_then(Value::as_u64)
        && length > max
    {
        errs.push(format!(
            "{path}: object has {length} properties > maxProperties {max}"
        ));
    }
}

fn matches_type(value: &Value, expected: &Value) -> bool {
    match expected {
        Value::String(name) => matches_single_type(value, name),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .any(|name| matches_single_type(value, name)),
        _ => true,
    }
}

fn matches_single_type(value: &Value, name: &str) -> bool {
    match name {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => match value {
            Value::Number(number) => {
                if number.is_i64() || number.is_u64() {
                    true
                } else {
                    number
                        .as_f64()
                        .is_some_and(|n| n.is_finite() && n.fract() == 0.0)
                }
            }
            _ => false,
        },
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        // Unknown type names are treated permissively.
        _ => true,
    }
}

fn describe_expected_type(expected: &Value) -> String {
    match expected {
        Value::String(name) => name.clone(),
        _ => compact(expected),
    }
}

fn value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}
