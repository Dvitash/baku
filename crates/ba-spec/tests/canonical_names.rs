//! One canonical name per concept: deprecated parameter names (crate::deprecated) are never
//! listed in a spec, and every spec lists only canonical names.

use ba_spec::deprecated::DEPRECATED_PARAMS;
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
        let spec = specs
            .iter()
            .find(|spec| spec.name == entry.command)
            .unwrap_or_else(|| panic!("{} is not a command", entry.command));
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
