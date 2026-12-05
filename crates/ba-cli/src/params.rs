//! Typed flag coercion driven by each command's registry JSON Schema.
//!
//! Examples:
//!   --count 4 --factor -0.5 --enabled --location "[1,2,3]" --dof.fstop 2.8
//!
//! A bare boolean flag means true; dotted keys nest; --json accepts an object
//! (or "-" for stdin, "@file" for a file) that flags then override. Every
//! problem is reported locally as VALIDATION_ERROR before any daemon starts.

use crate::error::CliError;
use ba_spec::CommandSpec;
use serde_json::{Map, Value, json};
use std::io::Read;

enum Slot<'a> {
    Known(&'a Value),
    /// Additional property with no schema; accept JSON or a raw string.
    Open,
}

pub fn coerce_params(spec: &CommandSpec, tokens: &[String]) -> Result<Value, CliError> {
    let mut root = Value::Object(Map::new());
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        let token = tokens[i].clone();
        if token == "--" {
            positionals.extend(tokens[i + 1..].iter().cloned());
            break;
        }
        let Some(body) = token.strip_prefix("--") else {
            positionals.push(token);
            i += 1;
            continue;
        };
        let (key, inline) = match body.split_once('=') {
            Some((key, value)) => (key.to_string(), Some(value.to_string())),
            None => (body.to_string(), None),
        };
        if key.is_empty() {
            return Err(CliError::validation("empty flag name '--'")
                .with_hint("Use --name value or --name=value."));
        }

        if key == "json" || key == "params" {
            let raw = match inline {
                Some(value) => value,
                None => {
                    i += 1;
                    tokens.get(i).cloned().ok_or_else(|| {
                        CliError::validation(format!(
                            "--{key} expects a JSON object, '-' for stdin, or '@file'"
                        ))
                    })?
                }
            };
            let text = read_json_source(&raw)?;
            let parsed: Value = serde_json::from_str(&text).map_err(|error| {
                CliError::validation(format!("--{key}: invalid JSON: {error}"))
                    .with_hint("Pass a JSON object, e.g. --json '{\"width\": 320}'.")
            })?;
            let Value::Object(object) = parsed else {
                return Err(CliError::validation(format!(
                    "--{key} must be a JSON object"
                )));
            };
            merge_object(&mut root, object);
            i += 1;
            continue;
        }

        let path: Vec<String> = key.split('.').map(|segment| segment.to_string()).collect();
        let Some(slot) = resolve_slot(&spec.params_schema, &path) else {
            return Err(unknown_parameter(spec, &key));
        };

        let is_bool =
            matches!(&slot, Slot::Known(schema) if schema_type(schema) == Some("boolean"));
        let (value, extra) = match inline {
            Some(raw) => (coerce_value(&raw, &slot, &key)?, 0),
            None if is_bool => match tokens.get(i + 1) {
                Some(next) if !next.starts_with("--") && parse_bool(next).is_some() => {
                    (Value::Bool(parse_bool(next).unwrap()), 1)
                }
                _ => (Value::Bool(true), 0),
            },
            None => {
                let next = tokens
                    .get(i + 1)
                    .filter(|next| !next.starts_with("--"))
                    .ok_or_else(|| {
                        CliError::validation(format!("--{key} expects a value")).with_hint(format!(
                            "Run \"ba describe {}\" to see parameter types.",
                            spec.name
                        ))
                    })?;
                (coerce_value(next, &slot, &key)?, 1)
            }
        };
        set_path(&mut root, &path, value, &key)?;
        i += 1 + extra;
    }

    assign_positionals(spec, &mut root, positionals)?;
    let mut errors = Vec::new();
    validate_value(&root, &spec.params_schema, "", &mut errors);
    if !errors.is_empty() {
        return Err(CliError::validation(format!(
            "Invalid parameters for '{}': {}",
            spec.name,
            errors.join("; ")
        ))
        .with_hint(format!(
            "Run \"ba describe {}\" to inspect valid parameters.",
            spec.name
        ))
        .with_details(json!({ "command": spec.name, "errors": errors })));
    }
    Ok(root)
}

fn read_json_source(raw: &str) -> Result<String, CliError> {
    if raw == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| {
                CliError::validation(format!("failed to read --json from stdin: {error}"))
            })?;
        Ok(text)
    } else if let Some(path) = raw.strip_prefix('@') {
        std::fs::read_to_string(path).map_err(|error| {
            CliError::validation(format!("failed to read --json file '{path}': {error}"))
        })
    } else {
        Ok(raw.to_string())
    }
}

fn merge_object(root: &mut Value, incoming: Map<String, Value>) {
    for (key, value) in incoming {
        match (root.get_mut(&key), value) {
            (Some(Value::Object(existing)), Value::Object(new)) => {
                merge_value_object(existing, new)
            }
            (Some(slot), new) => *slot = new,
            (None, new) => {
                if let Value::Object(map) = root {
                    map.insert(key, new);
                }
            }
        }
    }
}

fn merge_value_object(existing: &mut Map<String, Value>, incoming: Map<String, Value>) {
    for (key, value) in incoming {
        match (existing.get_mut(&key), value) {
            (Some(Value::Object(old)), Value::Object(new)) => merge_value_object(old, new),
            (Some(slot), new) => *slot = new,
            (None, new) => {
                existing.insert(key, new);
            }
        }
    }
}

fn resolve_slot<'a>(root: &'a Value, path: &[String]) -> Option<Slot<'a>> {
    let mut current = root;
    let mut last: Option<Slot<'a>> = None;
    for segment in path {
        let slot = descend(current, segment)?;
        last = Some(match slot {
            Slot::Known(schema) => Slot::Known(schema),
            Slot::Open => Slot::Open,
        });
        if let Some(Slot::Known(schema)) = last {
            current = schema;
        } else {
            return Some(Slot::Open);
        }
    }
    last
}

fn descend<'a>(schema: &'a Value, segment: &str) -> Option<Slot<'a>> {
    if let Some(branches) = schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(|value| value.as_array())
    {
        for branch in branches {
            if let Some(slot) = descend(branch, segment) {
                return Some(slot);
            }
        }
    }
    if let Some(items) = schema.get("items")
        && segment.chars().all(|c| c.is_ascii_digit())
    {
        return Some(Slot::Known(items));
    }
    if let Some(properties) = schema.get("properties").and_then(|value| value.as_object()) {
        if let Some(property) = properties.get(segment) {
            return Some(Slot::Known(property));
        }
        if schema
            .get("additionalProperties")
            .and_then(|value| value.as_bool())
            == Some(false)
        {
            return None;
        }
        return Some(Slot::Open);
    }
    if schema_type(schema) == Some("object") || schema.get("properties").is_some() {
        if schema
            .get("additionalProperties")
            .and_then(|value| value.as_bool())
            == Some(false)
        {
            return None;
        }
        return Some(Slot::Open);
    }
    if schema_type(schema).is_none() {
        return Some(Slot::Open);
    }
    None
}

fn unknown_parameter(spec: &CommandSpec, key: &str) -> CliError {
    let available: Vec<String> = spec
        .params_schema
        .get("properties")
        .and_then(|value| value.as_object())
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default();
    let hint = if available.is_empty() {
        format!("'{}' takes no parameters.", spec.name)
    } else {
        format!(
            "Available parameters for '{}': {}",
            spec.name,
            available.join(", ")
        )
    };
    CliError::validation(format!("params.{key}: unknown parameter"))
        .with_hint(hint)
        .with_details(json!({ "command": spec.name, "parameter": key, "available": available }))
}

fn assign_positionals(
    spec: &CommandSpec,
    root: &mut Value,
    positionals: Vec<String>,
) -> Result<(), CliError> {
    if positionals.is_empty() {
        return Ok(());
    }
    let required: Vec<String> = spec
        .params_schema
        .get("required")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|name| name.to_string()))
                .collect()
        })
        .unwrap_or_default();
    for positional in positionals {
        let target = required
            .iter()
            .find(|name| root.get(name.as_str()).is_none())
            .cloned()
            .or_else(|| {
                // Only fall back when the command has exactly one parameter, so a
                // bare positional is never guessed wrongly on multi-flag commands.
                let properties = spec
                    .params_schema
                    .get("properties")
                    .and_then(|value| value.as_object())?;
                if properties.len() != 1 {
                    return None;
                }
                let name = properties.keys().next()?.clone();
                if root.get(name.as_str()).is_some() {
                    return None;
                }
                Some(name)
            });
        let Some(name) = target else {
            return Err(CliError::validation(format!(
                "unexpected positional argument '{positional}'"
            ))
            .with_hint(format!(
                "Pass values as --name value; run \"ba describe {}\" for the parameter names.",
                spec.name
            )));
        };
        let path = vec![name.clone()];
        let slot = resolve_slot(&spec.params_schema, &path).unwrap_or(Slot::Open);
        let value = coerce_value(&positional, &slot, &name)?;
        set_path(root, &path, value, &name)?;
    }
    Ok(())
}

fn coerce_value(raw: &str, slot: &Slot<'_>, key: &str) -> Result<Value, CliError> {
    let schema = match slot {
        Slot::Known(schema) => *schema,
        Slot::Open => return Ok(parse_open(raw)),
    };
    let value = coerce_known(raw, schema, key)?;
    if let Some(allowed) = schema.get("enum").and_then(|value| value.as_array())
        && !allowed.contains(&value)
    {
        let options: Vec<String> = allowed.iter().map(|item| item.to_string()).collect();
        return Err(
            CliError::validation(format!("params.{key}: '{raw}' is not an allowed value"))
                .with_hint(format!("Allowed values: {}", options.join(", "))),
        );
    }
    Ok(value)
}

fn coerce_known(raw: &str, schema: &Value, key: &str) -> Result<Value, CliError> {
    let raw_trimmed = raw.trim();
    if raw_trimmed == "null" && allows_null(schema) {
        return Ok(Value::Null);
    }
    let result = match schema_type(schema) {
        Some("boolean") => match parse_bool(raw_trimmed) {
            Some(value) => Value::Bool(value),
            None => {
                return Err(type_error(key, "boolean", raw))
                    .map_err(|error| error.with_hint("Use true/false (or 1/0, yes/no)."));
            }
        },
        Some("integer") => {
            let value: i64 = raw_trimmed
                .parse()
                .map_err(|_| type_error(key, "integer", raw))?;
            check_number_bounds(schema, value as f64, key, raw)?;
            Value::from(value)
        }
        Some("number") => {
            let value: f64 = raw_trimmed
                .parse()
                .map_err(|_| type_error(key, "number", raw))?;
            if !value.is_finite() {
                return Err(type_error(key, "number", raw));
            }
            check_number_bounds(schema, value, key, raw)?;
            match serde_json::Number::from_f64(value) {
                Some(number) => Value::Number(number),
                None => return Err(type_error(key, "number", raw)),
            }
        }
        Some("string") => {
            check_string_bounds(schema, raw, key)?;
            Value::String(raw.to_string())
        }
        Some("array") => {
            let parsed: Value = serde_json::from_str(raw).map_err(|_| {
                type_error(key, "array", raw)
                    .with_hint(format!("Pass a JSON array, e.g. --{key} \"[0, 0, 0]\"."))
            })?;
            if !parsed.is_array() {
                return Err(type_error(key, "array", raw));
            }
            parsed
        }
        Some("object") => {
            let parsed: Value = serde_json::from_str(raw).map_err(|_| {
                type_error(key, "object", raw)
                    .with_hint(format!("Pass a JSON object, e.g. --{key} '{{\"x\": 1}}'."))
            })?;
            if !parsed.is_object() {
                return Err(type_error(key, "object", raw));
            }
            parsed
        }
        Some("null") => {
            return Err(type_error(key, "null", raw));
        }
        Some(_) | None => parse_open(raw),
    };
    Ok(result)
}

fn parse_open(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

fn type_error(key: &str, expected: &str, raw: &str) -> CliError {
    CliError::validation(format!("params.{key}: expected {expected}, got '{raw}'")).with_hint(
        format!("Run \"ba describe\" to inspect the type of '{key}'."),
    )
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn schema_type(schema: &Value) -> Option<&str> {
    match schema.get("type") {
        Some(Value::String(name)) => Some(name.as_str()),
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(|name| name.as_str())
            .find(|name| *name != "null"),
        _ => None,
    }
}

fn allows_null(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(name)) => name == "null",
        Some(Value::Array(names)) => names.iter().any(|name| name.as_str() == Some("null")),
        _ => schema
            .get("anyOf")
            .or_else(|| schema.get("oneOf"))
            .and_then(|value| value.as_array())
            .map(|branches| branches.iter().any(allows_null))
            .unwrap_or(false),
    }
}

fn check_number_bounds(schema: &Value, value: f64, key: &str, raw: &str) -> Result<(), CliError> {
    if let Some(minimum) = schema.get("minimum").and_then(|value| value.as_f64())
        && value < minimum
    {
        return Err(CliError::validation(format!(
            "params.{key}: {raw} is below the minimum {minimum}"
        )));
    }
    if let Some(maximum) = schema.get("maximum").and_then(|value| value.as_f64())
        && value > maximum
    {
        return Err(CliError::validation(format!(
            "params.{key}: {raw} is above the maximum {maximum}"
        )));
    }
    Ok(())
}

fn check_string_bounds(schema: &Value, value: &str, key: &str) -> Result<(), CliError> {
    if let Some(minimum) = schema.get("minLength").and_then(|value| value.as_u64())
        && (value.chars().count() as u64) < minimum
    {
        return Err(CliError::validation(format!(
            "params.{key}: must be at least {minimum} character(s)"
        )));
    }
    if let Some(maximum) = schema.get("maxLength").and_then(|value| value.as_u64())
        && (value.chars().count() as u64) > maximum
    {
        return Err(CliError::validation(format!(
            "params.{key}: must be at most {maximum} character(s)"
        )));
    }
    Ok(())
}

fn set_path(root: &mut Value, path: &[String], value: Value, key: &str) -> Result<(), CliError> {
    match path.split_first() {
        None => {
            *root = value;
            Ok(())
        }
        Some((segment, rest)) => {
            if let Ok(index) = segment.parse::<usize>() {
                match root {
                    Value::Array(array) => {
                        while array.len() <= index {
                            array.push(Value::Null);
                        }
                        if !rest.is_empty() && !array[index].is_object() {
                            array[index] = Value::Object(Map::new());
                        }
                        set_path(&mut array[index], rest, value, key)
                    }
                    _ => Err(CliError::validation(format!(
                        "--{key}: expected an array before index {segment}"
                    ))),
                }
            } else {
                match root {
                    Value::Object(map) => {
                        if !rest.is_empty() && !map.contains_key(segment) {
                            map.insert(segment.clone(), Value::Object(Map::new()));
                        }
                        let entry = map
                            .entry(segment.clone())
                            .or_insert_with(|| Value::Object(Map::new()));
                        set_path(entry, rest, value, key)
                    }
                    _ => Err(CliError::validation(format!(
                        "--{key}: '{}' is not an object",
                        segment
                    ))),
                }
            }
        }
    }
}

fn validate_value(value: &Value, schema: &Value, path: &str, errors: &mut Vec<String>) {
    let label = display_path(path);
    if let Some(branches) = schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(|value| value.as_array())
    {
        let matched = branches.iter().any(|branch| {
            let mut branch_errors = Vec::new();
            validate_value(value, branch, path, &mut branch_errors);
            branch_errors.is_empty()
        });
        if !matched {
            errors.push(format!("{label}: does not match any allowed schema"));
        }
        return;
    }
    if value.is_null() {
        if allows_null(schema) {
            return;
        }
        errors.push(format!("{label}: must not be null"));
        return;
    }
    if let Some(expected) = schema_type(schema) {
        let matches = match expected {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "number" => value.is_number(),
            "null" => value.is_null(),
            _ => true,
        };
        if !matches {
            errors.push(format!("{label}: expected {expected}"));
            return;
        }
    }
    if let Some(allowed) = schema.get("enum").and_then(|value| value.as_array())
        && !allowed.contains(value)
    {
        let options: Vec<String> = allowed.iter().map(|item| item.to_string()).collect();
        errors.push(format!("{label}: must be one of {}", options.join(", ")));
    }
    if let (Some(object), Some(properties)) = (
        value.as_object(),
        schema.get("properties").and_then(|value| value.as_object()),
    ) {
        if let Some(required) = schema.get("required").and_then(|value| value.as_array()) {
            for name in required.iter().filter_map(|name| name.as_str()) {
                if !object.contains_key(name) {
                    errors.push(format!(
                        "{}: missing required parameter",
                        join_path(path, name)
                    ));
                }
            }
        }
        let closed = schema
            .get("additionalProperties")
            .and_then(|value| value.as_bool())
            == Some(false);
        for (name, child) in object {
            let child_path = join_path(path, name);
            match properties.get(name) {
                Some(child_schema) => validate_value(child, child_schema, &child_path, errors),
                None if closed => errors.push(format!("{child_path}: unexpected parameter")),
                None => {}
            }
        }
    }
    if let (Some(array), Some(items)) = (value.as_array(), schema.get("items")) {
        if let Some(minimum) = schema.get("minItems").and_then(|value| value.as_u64())
            && (array.len() as u64) < minimum
        {
            errors.push(format!("{label}: needs at least {minimum} item(s)"));
        }
        if let Some(maximum) = schema.get("maxItems").and_then(|value| value.as_u64())
            && (array.len() as u64) > maximum
        {
            errors.push(format!("{label}: allows at most {maximum} item(s)"));
        }
        for (index, item) in array.iter().enumerate() {
            validate_value(item, items, &format!("{label}[{index}]"), errors);
        }
    }
    if let Some(text) = value.as_str() {
        if let Some(minimum) = schema.get("minLength").and_then(|value| value.as_u64())
            && (text.chars().count() as u64) < minimum
        {
            errors.push(format!("{label}: must be at least {minimum} character(s)"));
        }
        if let Some(maximum) = schema.get("maxLength").and_then(|value| value.as_u64())
            && (text.chars().count() as u64) > maximum
        {
            errors.push(format!("{label}: must be at most {maximum} character(s)"));
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(minimum) = schema.get("minimum").and_then(|value| value.as_f64())
            && number < minimum
        {
            errors.push(format!("{label}: must be >= {minimum}"));
        }
        if let Some(maximum) = schema.get("maximum").and_then(|value| value.as_f64())
            && number > maximum
        {
            errors.push(format!("{label}: must be <= {maximum}"));
        }
    }
}

fn display_path(path: &str) -> String {
    if path.is_empty() {
        "params".to_string()
    } else {
        path.to_string()
    }
}

fn join_path(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_string()
    } else {
        format!("{path}.{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ba_spec::schema::CommandExample;

    fn demo_spec() -> CommandSpec {
        CommandSpec {
            name: "demo.apply".into(),
            category: "demo".into(),
            summary: "Demo".into(),
            description: "Demo".into(),
            when_to_use: "Tests".into(),
            side_effects: "None".into(),
            cost_hint: "< 1 ms".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "count": {"type": "integer"},
                    "factor": {"type": "number"},
                    "enabled": {"type": "boolean"},
                    "location": {"type": "array", "items": {"type": "number"}},
                    "metadata": {"type": "object"},
                    "dof": {
                        "type": "object",
                        "properties": {
                            "enabled": {"type": "boolean"},
                            "fstop": {"type": "number"}
                        },
                        "additionalProperties": false
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({"type": "object", "properties": {}}),
            examples: vec![CommandExample {
                params: json!({}),
                note: "Demo".into(),
            }],
            mutating: false,
            returns_image: false,
        }
    }

    fn tokens(list: &[&str]) -> Vec<String> {
        list.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn coerces_types_and_dotted_keys() {
        let params = coerce_params(
            &demo_spec(),
            &tokens(&[
                "--name",
                "Hero",
                "--count",
                "4",
                "--factor",
                "-0.5",
                "--enabled",
                "true",
                "--location",
                "[1, 2, 3]",
                "--metadata",
                "{\"a\": 1}",
                "--dof.enabled",
                "false",
                "--dof.fstop",
                "2.8",
            ]),
        )
        .expect("coerce");
        assert_eq!(
            params,
            json!({
                "name": "Hero",
                "count": 4,
                "factor": -0.5,
                "enabled": true,
                "location": [1, 2, 3],
                "metadata": {"a": 1},
                "dof": {"enabled": false, "fstop": 2.8}
            })
        );
    }

    #[test]
    fn bare_boolean_flag() {
        let params = coerce_params(&demo_spec(), &tokens(&["--enabled"])).expect("bare bool");
        assert_eq!(params, json!({"enabled": true}));
    }

    #[test]
    fn rejects_bad_integer_and_unknown_flag() {
        let err = coerce_params(&demo_spec(), &tokens(&["--count", "4.5"])).expect_err("float");
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("count"));

        let err = coerce_params(&demo_spec(), &tokens(&["--unknown", "1"])).expect_err("unknown");
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("unknown"));
    }

    #[test]
    fn json_then_flags_override_deep() {
        let params = coerce_params(
            &demo_spec(),
            &tokens(&[
                "--json",
                "{\"count\": 1, \"dof\": {\"fstop\": 8}}",
                "--count",
                "2",
            ]),
        )
        .expect("merge");
        assert_eq!(params, json!({"count": 2, "dof": {"fstop": 8}}));
    }

    #[test]
    fn positional_maps_to_required_property() {
        let mut spec = demo_spec();
        spec.params_schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "copy": {"type": "boolean"}},
            "required": ["path"],
            "additionalProperties": false
        });
        let params =
            coerce_params(&spec, &tokens(&["/tmp/a.blend", "--copy"])).expect("positional");
        assert_eq!(params, json!({"path": "/tmp/a.blend", "copy": true}));
    }

    #[test]
    fn missing_required_is_reported() {
        let mut spec = demo_spec();
        spec.params_schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": false
        });
        let err = coerce_params(&spec, &[]).expect_err("required");
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("path"));
    }

    #[test]
    fn enum_values_are_enforced() {
        let mut spec = demo_spec();
        spec.params_schema = json!({
            "type": "object",
            "properties": {"mode": {"type": "string", "enum": ["a", "b"]}},
            "additionalProperties": false
        });
        let err = coerce_params(&spec, &tokens(&["--mode", "c"])).expect_err("enum");
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("mode"));
    }
}
