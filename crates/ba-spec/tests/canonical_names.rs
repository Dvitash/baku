//! One canonical name per concept: deprecated parameter names (crate::deprecated) are never
//! listed in a spec, and every spec lists only canonical names.

use ba_spec::deprecated::{DEPRECATED_PARAMS, DeprecatedParam, RENAMED_RESULT_KEYS};
use ba_spec::specs::all_specs;
use regex_lite::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};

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
            let description = property["description"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase();
            if property.get("deprecated").is_some() || description.contains("alias") {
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

/// The agent-facing text: README, `ba --help` (ba-cli's registry_cmds.rs), the MCP server
/// instructions (ba-mcp's server.rs), the code-mode example scripts, the style-pack skill, and
/// every spec's summary, description, when_to_use, parameter text and examples.
fn agent_docs() -> Vec<(PathBuf, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let skill = root.join(".opencode/skills/blender-style-pack");
    let fixtures = root.join("crates/ba-cli/tests/fixtures");
    let mut files = vec![
        root.join("README.md"),
        root.join("crates/ba-cli/src/registry_cmds.rs"),
        root.join("crates/ba-mcp/src/server.rs"),
        fixtures.join("code-mode-shots.js"),
        fixtures.join("code-mode-shots-shell.js"),
        skill.join("SKILL.md"),
    ];
    let mut references: Vec<PathBuf> = std::fs::read_dir(skill.join("references"))
        .expect("style-pack skill references")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    references.sort();
    files.extend(references);
    let mut docs: Vec<(PathBuf, String)> = files
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            (path, text)
        })
        .collect();
    // One paragraph per spec, so a name is checked in its own command's context.
    let specs: Vec<String> = all_specs()
        .iter()
        .map(|spec| {
            format!(
                "{} {} {} {} {} {}",
                spec.name,
                spec.summary,
                spec.description,
                spec.when_to_use,
                spec.params_schema,
                serde_json::to_string(&spec.examples).unwrap()
            )
            .replace('\n', " ")
        })
        .collect();
    docs.push((PathBuf::from("specs"), specs.join("\n\n")));
    docs
}

/// Paragraphs, fenced code blocks and table rows with their first line: the context a
/// name is used in.
fn blocks(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut start = 0;
    let mut fenced = false;
    for (index, line) in text.lines().enumerate() {
        let fence = line.trim_start().starts_with("```");
        let row = !fenced && line.trim_start().starts_with('|');
        if !fenced && (fence || row || line.trim().is_empty()) && !current.trim().is_empty() {
            out.push((start, std::mem::take(&mut current)));
        }
        if row {
            out.push((index + 1, line.to_string()));
            continue;
        }
        if !fenced && line.trim().is_empty() {
            current.clear();
            continue;
        }
        if current.is_empty() {
            start = index + 1;
        }
        current.push_str(line);
        current.push('\n');
        if fence {
            if fenced {
                out.push((start, std::mem::take(&mut current)));
            }
            fenced = !fenced;
        }
    }
    if !current.trim().is_empty() {
        out.push((start, current));
    }
    out
}

/// Whether `block` is about `command`: its dotted name, MCP tool name or `ba <group> <name>`.
fn mentions(block: &str, command: &str) -> bool {
    command == "*" || mention_regex(command).is_match(block)
}

fn mention_regex(command: &str) -> Regex {
    let (group, name) = command.split_once('.').unwrap_or((command, ""));
    Regex::new(&format!(
        r"(^|[^\w.]){}($|[^\w])|\bba {} {}\b|(^|[^\w]){}($|[^\w])",
        regex_lite::escape(command),
        regex_lite::escape(group),
        regex_lite::escape(name),
        regex_lite::escape(&command.replace('.', "_"))
    ))
    .unwrap()
}

/// Uses of `key` as a request/result key: `"key":`, a JS object key (`{ key:`, `, key:`),
/// `--key`, ``key`` in backticks or `["key"]`.
fn key_use(key: &str) -> Regex {
    let flag = regex_lite::escape(key).replace('_', "[-_]");
    let key = regex_lite::escape(key);
    Regex::new(&format!(
        r#""{key}"\s*:|[{{,]\s*{key}\s*:|(^|[^\w-])--{flag}($|[^\w-])|`{key}`|\[["']{key}["']\]"#
    ))
    .unwrap()
}

/// A result key read off a value in code (`done.key`), on top of [`key_use`].
fn result_key_use(key: &str) -> Regex {
    let escaped = regex_lite::escape(key);
    Regex::new(&format!(r"{}|[\w\])]\.{escaped}\b", key_use(key).as_str())).unwrap()
}

/// Uses of a deprecated parameter name in its own form (top-level key, object field or
/// array item key).
fn deprecated_use(entry: &DeprecatedParam) -> Regex {
    let old = regex_lite::escape(entry.old);
    if let Some(object) = entry.in_object {
        let object = regex_lite::escape(object);
        return Regex::new(&format!(
            r#"(?s)"{object}"\s*:\s*\{{[^}}]*"{old}"\s*:|--{object}\.{old}\b"#
        ))
        .unwrap();
    }
    if let Some(list) = entry.items_of {
        let list = regex_lite::escape(list);
        return Regex::new(&format!(r#"(?s)"{list}"\s*:\s*\[\s*\{{[^\]]*?"{old}"\s*:"#)).unwrap();
    }
    key_use(entry.old)
}

/// Docs explaining the deprecation mechanism itself may name an old key: (file, snippet).
const DEPRECATION_DOCS: &[(&str, &str)] = &[];

#[test]
fn agent_docs_use_only_canonical_names() {
    let deprecated: Vec<(&DeprecatedParam, Regex)> = DEPRECATED_PARAMS
        .iter()
        .map(|entry| (entry, deprecated_use(entry)))
        .collect();
    let renamed: Vec<_> = RENAMED_RESULT_KEYS
        .iter()
        .map(|entry| (entry, result_key_use(entry.old.rsplit('.').next().unwrap())))
        .collect();
    let named: std::collections::HashMap<String, Regex> = all_specs()
        .into_iter()
        .map(|spec| (spec.name.clone(), mention_regex(&spec.name)))
        .collect();
    let mentions = |block: &str, command: &str| command == "*" || named[command].is_match(block);
    let mut hits = Vec::new();
    for (path, text) in agent_docs() {
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        // A spec's paragraph is checked against its own command only, and for old result
        // keys only in key form: its text names RNA paths (render.use_compositing) and other
        // commands' keys legitimately.
        let spec_text = file == "specs";
        for (line, block) in blocks(&text) {
            let owner = spec_text.then(|| block.split(' ').next().unwrap_or_default());
            let mentions = |block: &str, command: &str| match owner {
                Some(owner) => owner == command,
                None => mentions(block, command),
            };
            if DEPRECATION_DOCS
                .iter()
                .any(|(name, snippet)| *name == file && block.contains(snippet))
            {
                continue;
            }
            // Literal prefilter: regex-lite is slow in debug test builds.
            let has = |key: &str| block.contains(key) || block.contains(&key.replace('_', "-"));
            for (entry, used) in &deprecated {
                if has(entry.old) && used.is_match(&block) && mentions(&block, entry.command) {
                    hits.push(format!(
                        "{}:{line}: {} parameter '{}' (now '{}')",
                        path.display(),
                        entry.command,
                        entry.old,
                        entry.canonical
                    ));
                }
            }
            for (entry, used) in &renamed {
                let key = entry.old.rsplit('.').next().unwrap();
                let used_here = if spec_text {
                    key_use(key).is_match(&block)
                } else {
                    used.is_match(&block)
                };
                if has(key)
                    && used_here
                    && entry
                        .commands
                        .iter()
                        .any(|command| mentions(&block, command))
                {
                    hits.push(format!(
                        "{}:{line}: {:?} result key '{}' (now '{}')",
                        path.display(),
                        entry.commands,
                        entry.old,
                        entry.canonical
                    ));
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "old names in agent docs:\n{}",
        hits.join("\n")
    );
}

#[test]
fn doc_matching_avoids_plain_words() {
    let step = key_use("step");
    assert!(step.is_match(r#"{"step": 2}"#));
    assert!(step.is_match("ba render.sequence --step 2"));
    assert!(step.is_match("pass `step`"));
    assert!(!step.is_match("one step at a time"));
    assert!(!step.is_match("--frame-step 2"));
    assert!(!step.is_match(r#"{"frame_step": 2}"#));
    assert!(key_use("timeout_s").is_match("job_wait({ job_id, timeout_s: 600 })"));
    assert!(!key_use("timeout_s").is_match("job_wait({ job_id, timeout_ms: 600 })"));
    assert!(result_key_use("total_ms").is_match("print(done.total_ms)"));
    assert!(!result_key_use("total_ms").is_match("the total_ms of a run"));
    assert!(mentions("ba render.sequence --step 2", "render.sequence"));
    assert!(mentions("call render_sequence", "render.sequence"));
    assert!(mentions("ba render sequence --step 2", "render.sequence"));
    assert!(!mentions("render.sequences", "render.sequence"));
    let job = DEPRECATED_PARAMS
        .iter()
        .find(|entry| entry.in_object == Some("job") && entry.old == "name")
        .unwrap();
    assert!(deprecated_use(job).is_match(r#"{"background": true, "job": {"name": "x"}}"#));
    assert!(!deprecated_use(job).is_match(r#"{"job_name": "x", "name": "Cube"}"#));
    let text = "intro\n\n```json\n{\"a\": 1}\n\n{\"b\": 2}\n```\n| row |\nafter\n";
    let found: Vec<usize> = blocks(text).into_iter().map(|(line, _)| line).collect();
    assert_eq!(found, vec![1, 3, 8, 9]);
}
