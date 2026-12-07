//! One canonical name per concept: deprecated parameter names (crate::deprecated) are never
//! listed in a spec, and every spec lists only canonical names.

use ba_spec::deprecated::{DEPRECATED_PARAMS, RENAMED_RESULT_KEYS};
use ba_spec::specs::all_specs;
use serde_json::Value;

/// Whether `schema` (or one of its anyOf/oneOf branches) declares property `name`.
fn declares(schema: &Value, name: &str) -> bool {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.contains_key(name))
        || ["anyOf", "oneOf"].iter().any(|key| {
            schema
                .get(*key)
                .and_then(Value::as_array)
                .is_some_and(|branches| branches.iter().any(|branch| declares(branch, name)))
        })
}

/// The schemas of property `name` in `schema` and its anyOf/oneOf branches.
fn property<'a>(schema: &'a Value, name: &str, out: &mut Vec<&'a Value>) {
    if let Some(found) = schema.get("properties").and_then(|p| p.get(name)) {
        out.push(found);
    }
    for key in ["anyOf", "oneOf"] {
        for branch in schema
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            property(branch, name, out);
        }
    }
}

#[test]
fn deprecated_names_are_hidden_and_point_at_listed_names() {
    let specs = all_specs();
    for entry in DEPRECATED_PARAMS {
        let Some(spec) = specs.iter().find(|spec| spec.name == entry.command) else {
            assert_eq!(entry.command, "*", "{} is not a command", entry.command);
            // An old key inside an object parameter: the object itself is gone.
            let hidden = entry.in_object.unwrap_or(entry.old);
            for spec in specs.iter().filter(|spec| !spec.name.starts_with("job.")) {
                assert!(
                    !declares(&spec.params_schema, hidden),
                    "{} lists '{}'",
                    spec.name,
                    hidden
                );
                assert!(
                    declares(&spec.params_schema, entry.canonical),
                    "{} lacks '{}'",
                    spec.name,
                    entry.canonical
                );
            }
            continue;
        };
        let schemas: Vec<&Value> = match entry.items_of {
            None => vec![&spec.params_schema],
            Some(list) => {
                let mut lists = Vec::new();
                property(&spec.params_schema, list, &mut lists);
                assert!(
                    !lists.is_empty(),
                    "{}: no '{list}' parameter",
                    entry.command
                );
                lists.iter().filter_map(|list| list.get("items")).collect()
            }
        };
        assert!(
            schemas.iter().all(|schema| !declares(schema, entry.old)),
            "{}: deprecated '{}' must not be listed",
            entry.command,
            entry.old
        );
        assert!(
            schemas
                .iter()
                .any(|schema| declares(schema, entry.canonical)),
            "{}: canonical '{}' is not a parameter",
            entry.command,
            entry.canonical
        );
        for example in &spec.examples {
            let mut params = example.params.clone();
            let warnings = ba_spec::deprecated::canonicalize(&spec.name, &mut params).unwrap();
            assert!(
                warnings.is_empty(),
                "{}: example uses '{}'",
                spec.name,
                entry.old
            );
        }
        // The daemon reports each old name in the result's warnings.
        let mut warnings = Vec::new();
        property(&spec.result_schema, "warnings", &mut warnings);
        assert!(
            !warnings.is_empty() && warnings.iter().all(|w| w["items"]["type"] == "string"),
            "{}: result needs string warnings",
            spec.name
        );
    }
}

#[test]
fn deprecated_commands_are_hidden_aliases_of_listed_commands() {
    let specs = all_specs();
    for (old, new) in ba_spec::deprecated::DEPRECATED_COMMANDS {
        assert!(
            specs.iter().all(|spec| spec.name != *old),
            "deprecated {old} is still listed"
        );
        let spec = specs
            .iter()
            .find(|spec| spec.name == *new)
            .unwrap_or_else(|| panic!("{old}: replacement {new} is not a command"));
        assert_eq!(ba_spec::deprecated::replacement(old), Some(*new));
        let mut params = serde_json::json!({});
        let (replacement, warning) =
            ba_spec::deprecated::resolve_command(old, &mut params).expect("alias");
        assert_eq!(replacement, *new);
        assert!(warning.contains(new), "{warning}");
        let mut warnings = Vec::new();
        property(&spec.result_schema, "warnings", &mut warnings);
        assert!(!warnings.is_empty(), "{new}: result needs warnings");
    }
}

/// Every property schema under `schema` with its dotted path.
fn walk<'a>(schema: &'a Value, path: String, out: &mut Vec<(String, &'a Value)>) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            let here = format!("{path}.{name}");
            out.push((here.clone(), property));
            walk(property, here, out);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(inner) = schema.get(key).filter(|inner| inner.is_object()) {
            walk(inner, format!("{path}[]"), out);
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        for branch in schema
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            walk(branch, path.clone(), out);
        }
    }
}

#[test]
fn specs_list_one_name_per_concept() {
    let mut offenders = Vec::new();
    for spec in all_specs() {
        let mut properties = Vec::new();
        walk(
            &spec.params_schema,
            format!("{} params", spec.name),
            &mut properties,
        );
        walk(
            &spec.result_schema,
            format!("{} result", spec.name),
            &mut properties,
        );
        for (path, property) in properties {
            if property.get("deprecated").is_some() {
                offenders.push(path);
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "second names for one concept (keep the canonical one; old parameter names go in ba_spec::deprecated): {offenders:?}"
    );
}

/// The schema at dotted `path` below a result root ("chunks[].ms"), in any anyOf/oneOf branch.
fn result_property<'a>(schema: &'a Value, path: &str, out: &mut Vec<&'a Value>) {
    let (head, rest) = match path.split_once('.') {
        Some((head, rest)) => (head, Some(rest)),
        None => (path, None),
    };
    let (name, items) = match head.strip_suffix("[]") {
        Some(name) => (name, true),
        None => (head, false),
    };
    let mut found = Vec::new();
    property(schema, name, &mut found);
    for value in found {
        let value = if items { &value["items"] } else { value };
        match rest {
            Some(rest) => result_property(value, rest, out),
            None => out.push(value),
        }
    }
}

#[test]
fn renamed_result_keys_are_gone_and_their_canonical_keys_listed() {
    let specs = all_specs();
    for entry in RENAMED_RESULT_KEYS {
        for command in entry.commands {
            let spec = specs
                .iter()
                .find(|spec| spec.name == *command)
                .unwrap_or_else(|| panic!("{command} is not a command"));
            let mut old = Vec::new();
            result_property(&spec.result_schema, entry.old, &mut old);
            assert!(
                old.is_empty(),
                "{command} result still lists '{}'",
                entry.old
            );
            let mut canonical = Vec::new();
            result_property(&spec.result_schema, entry.canonical, &mut canonical);
            assert!(
                !canonical.is_empty(),
                "{command} result lacks '{}'",
                entry.canonical
            );
        }
    }
}

/// One unit and one timing vocabulary: request timeouts are `timeout_ms` (like the config's
/// default_timeout_ms/python_timeout_ms), the wall time of a call or row is `elapsed_ms`, and
/// named phases are `<phase>_ms`.
#[test]
fn timeouts_are_milliseconds_and_wall_time_is_elapsed_ms() {
    const WALL_TIME_NAMES: [&str; 6] = [
        "ms",
        "total_ms",
        "duration_ms",
        "exec_ms",
        "wall_ms",
        "time_ms",
    ];
    let mut offenders = Vec::new();
    for spec in all_specs() {
        let mut params = Vec::new();
        walk(
            &spec.params_schema,
            format!("{} params", spec.name),
            &mut params,
        );
        for (path, _) in params {
            let name = path.rsplit('.').next().unwrap_or_default();
            if name.starts_with("timeout") && !name.ends_with("_ms") {
                offenders.push(path);
            }
        }
        let mut results = Vec::new();
        walk(
            &spec.result_schema,
            format!("{} result", spec.name),
            &mut results,
        );
        for (path, _) in results {
            let name = path.rsplit('.').next().unwrap_or_default();
            if WALL_TIME_NAMES.contains(&name) {
                offenders.push(path);
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "use timeout_ms for request timeouts and elapsed_ms for wall time: {offenders:?}"
    );
}
