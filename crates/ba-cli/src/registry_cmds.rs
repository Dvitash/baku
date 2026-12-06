//! Local registry commands: commands, describe/help, search and docs.

use crate::args::Globals;
use crate::error::CliError;
use crate::output;
use ba_spec::{CommandSpec, SpecRegistry};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub fn help(globals: &Globals) -> i32 {
    let registry = SpecRegistry::load_all();
    let mut text = String::new();
    text.push_str(&format!(
        "blender-agent CLI (ba {}) - agent-first control of an in-process Blender 5.3 daemon.\n\n",
        env!("CARGO_PKG_VERSION")
    ));
    text.push_str("Usage:\n");
    text.push_str("  ba [GLOBAL FLAGS] <command> [--param value ...]\n");
    text.push_str("  ba [GLOBAL FLAGS] batch [--stop-on-error] [--file PATH | -]\n");
    text.push_str("  ba commands | describe <cmd> | search <term> | docs [--check] [--stdout]\n");
    text.push_str("  ba daemon <start|stop|status|restart|list> [NAME | --all]\n");
    text.push_str("  ba job <list|status|wait|cancel> | pool <status|scale|prewarm> | config <get|set|reset>\n");
    text.push_str("  ba mcp [--no-output-schema] [--listen ADDR [--token-file PATH] [--session-per-client] [--max-sessions N] [--allow-remote]]\n\n");
    text.push_str("Parameters:\n");
    text.push_str("  --NAME VALUE, --NAME=VALUE  one typed flag per parameter, read as its schema type: a bare\n");
    text.push_str("                              boolean flag is true, --a.b nests, null where allowed, a union\n");
    text.push_str("                              type tries its types in declared order\n");
    text.push_str("  --json OBJ, --params OBJ    the whole params object; OBJ may be '-' (stdin) or '@file'\n");
    text.push_str("  Typed flags override that object per key wherever they stand; its other keys are kept.\n");
    text.push_str(
        "  Several --json/--params objects deep-merge in order, the later one winning per key.\n",
    );
    let own_params: Vec<&str> = registry
        .all()
        .into_iter()
        .filter(|spec| {
            spec.params_schema
                .get("properties")
                .and_then(|value| value.get("params"))
                .is_some()
        })
        .map(|spec| spec.name.as_str())
        .collect();
    if !own_params.is_empty() {
        text.push_str(&format!(
            "  On {} --params sets their 'params' parameter; use --json there.\n",
            own_params.join(", ")
        ));
    }
    text.push_str(
        "  Bad params fail locally (VALIDATION_ERROR, exit 2) naming the flag and how to fix it.\n\n",
    );
    text.push_str("Global flags:\n");
    text.push_str("  (May appear anywhere on the command line before '--'.)\n");
    text.push_str(
        "  --session NAME      named session (default: $BLENDER_AGENT_SESSION or \"default\")\n",
    );
    text.push_str("  --socket PATH       connect to an explicit daemon socket (no auto-start)\n");
    text.push_str(
        "  --token TOKEN       auth token (default: $BLENDER_AGENT_TOKEN or the session record)\n",
    );
    text.push_str("  --runtime-dir PATH  runtime root (default: $BLENDER_AGENT_RUNTIME_DIR or $XDG_RUNTIME_DIR/blender-agent)\n");
    text.push_str(
        "  --timeout MS        request timeout in ms, or with an s/ms suffix (default 600000)\n",
    );
    text.push_str("  --pretty            pretty-print JSON output\n");
    text.push_str("  --no-start          never auto-start a daemon\n");
    text.push_str("  -h, --help          show this help; --version prints the version\n\n");
    text.push_str("Environment:\n");
    text.push_str("  BLENDER_AGENT_GPU=1              spawn the daemon with a GPU backend, also from ba mcp (default: 0 / no GPU)\n");
    text.push_str(
        "  BLENDER_AGENT_DAEMON_BIN         daemon binary to spawn (default: sibling of ba)\n",
    );
    text.push_str(
        "  BLENDER_AGENT_BOOT_TIMEOUT_MS    daemon readiness budget in ms (default: 60000)\n",
    );
    text.push_str(
        "  BLENDER_AGENT_TIMEOUT_MS         default CLI request timeout in ms (default: 600000)\n",
    );
    text.push_str("  BLENDER_AGENT_CONFIG             config file path override\n\n");
    text.push_str("Examples:\n");
    text.push_str("  ba session.ping\n");
    text.push_str("  ba --session hero session.reset --width 320 --height 180\n");
    text.push_str("  ba describe session.ping\n");
    text.push_str("  printf '%s\\n' '{\"cmd\":\"session.ping\"}' | ba batch\n\n");
    text.push_str(&format!("Commands ({}):\n", registry.all().len()));
    for (category, specs) in registry.by_category() {
        text.push_str(&format!("  {category}:\n"));
        for spec in specs {
            text.push_str(&format!(
                "    {:<28} {}\n",
                spec.name,
                one_line(&spec.summary)
            ));
        }
    }
    output::print_text(&text);
    let _ = globals;
    0
}

pub fn commands(globals: &Globals, args: &[String]) -> i32 {
    let mut as_json = false;
    let mut category: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--category" || arg == "-c" {
            match args.get(index + 1) {
                Some(value) => {
                    category = Some(value.clone());
                    index += 2;
                }
                None => return usage("--category expects a value"),
            }
        } else if let Some(value) = arg.strip_prefix("--category=") {
            category = Some(value.to_string());
            index += 1;
        } else if arg.starts_with('-') {
            return usage(&format!("unknown flag '{arg}' for commands"));
        } else {
            return usage(&format!("unexpected argument '{arg}' for commands"));
        }
    }

    let registry = SpecRegistry::load_all();
    let specs: Vec<&CommandSpec> = match &category {
        Some(name) => registry
            .all()
            .into_iter()
            .filter(|spec| &spec.category == name)
            .collect(),
        None => registry.all(),
    };

    if as_json {
        let commands: Vec<Value> = specs.iter().map(|spec| spec_value(spec)).collect();
        let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        output::print_json(
            &json!({ "count": commands.len(), "names": names, "commands": commands }),
            globals.pretty,
        );
    } else {
        let mut text = String::new();
        for spec in &specs {
            text.push_str(&format!(
                "{}\t{}\t{}\n",
                spec.name,
                spec.category,
                one_line(&spec.summary)
            ));
        }
        output::print_text(&text);
    }
    0
}

pub fn describe(globals: &Globals, args: &[String]) -> i32 {
    let mut as_json = false;
    let mut name: Option<String> = None;
    for arg in args {
        if arg == "--json" {
            as_json = true;
        } else if arg == "--help" || arg == "-h" {
            continue;
        } else if arg.starts_with('-') {
            return usage(&format!("unknown flag '{arg}' for describe"));
        } else if name.is_none() {
            name = Some(arg.clone());
        } else {
            return usage(&format!("unexpected argument '{arg}' for describe"));
        }
    }
    let Some(name) = name else {
        return help(globals);
    };

    let registry = SpecRegistry::load_all();
    let Some(spec) = registry
        .get(&name)
        .or_else(|| registry.get_by_mcp_name(&name))
    else {
        let suggestions: Vec<String> = registry
            .search(name.split('.').next().unwrap_or(&name))
            .iter()
            .map(|spec| spec.name.clone())
            .take(6)
            .collect();
        let hint = if suggestions.is_empty() {
            "Run \"ba commands\" to list every registered command.".to_string()
        } else {
            format!("Did you mean: {}", suggestions.join(", "))
        };
        let error = CliError::unknown_command(format!("Unknown command '{name}'"))
            .with_hint(hint)
            .with_details(json!({ "command": name, "suggestions": suggestions }));
        output::print_error(&error, globals.pretty);
        return error.exit;
    };

    if as_json {
        output::print_json(&spec_value(spec), globals.pretty);
    } else {
        output::print_text(&describe_text(spec));
    }
    0
}

pub fn search(globals: &Globals, args: &[String]) -> i32 {
    let mut as_json = false;
    let mut words: Vec<String> = Vec::new();
    for arg in args {
        if arg == "--json" {
            as_json = true;
        } else if arg.starts_with('-') && arg != "-" {
            return usage(&format!("unknown flag '{arg}' for search"));
        } else {
            words.extend(
                arg.to_lowercase()
                    .split_whitespace()
                    .map(|word| word.to_string()),
            );
        }
    }
    if words.is_empty() {
        return usage("search needs at least one query word, e.g. \"ba search render\"");
    }
    let registry = SpecRegistry::load_all();
    let matches: Vec<&CommandSpec> = registry
        .all()
        .into_iter()
        .filter(|spec| {
            let haystack = format!(
                "{} {} {} {} {}",
                spec.name, spec.category, spec.summary, spec.description, spec.when_to_use
            )
            .to_lowercase();
            words.iter().all(|word| haystack.contains(word))
        })
        .collect();

    if as_json {
        let values: Vec<Value> = matches.iter().map(|spec| spec_value(spec)).collect();
        output::print_json(
            &json!({ "query": words.join(" "), "count": values.len(), "matches": values }),
            globals.pretty,
        );
    } else {
        let mut text = String::new();
        for spec in &matches {
            text.push_str(&format!(
                "{}\t{}\t{}\n",
                spec.name,
                spec.category,
                one_line(&spec.summary)
            ));
        }
        output::print_text(&text);
    }
    0
}

pub fn docs(globals: &Globals, args: &[String]) -> i32 {
    let mut check = false;
    let mut to_stdout = false;
    let mut target: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--check" {
            check = true;
            index += 1;
        } else if arg == "--stdout" || arg == "-" {
            to_stdout = true;
            index += 1;
        } else if arg == "--path" || arg == "-o" {
            match args.get(index + 1) {
                Some(value) => {
                    target = Some(PathBuf::from(value));
                    index += 2;
                }
                None => return usage("--path expects a value"),
            }
        } else if let Some(value) = arg.strip_prefix("--path=") {
            target = Some(PathBuf::from(value));
            index += 1;
        } else if arg.starts_with('-') {
            return usage(&format!("unknown flag '{arg}' for docs"));
        } else {
            return usage(&format!("unexpected argument '{arg}' for docs"));
        }
    }
    if check && to_stdout {
        return usage("--check and --stdout are mutually exclusive");
    }

    let registry = SpecRegistry::load_all();
    let markdown = ba_docs::generate_commands_markdown(&registry);
    if to_stdout {
        output::print_text(&markdown);
        return 0;
    }
    let path = target
        .or_else(|| std::env::var_os("BLENDER_AGENT_DOCS_PATH").map(PathBuf::from))
        .or_else(|| {
            let legacy = std::env::var_os("BA_DOCS_PATH")?;
            eprintln!(
                "[ba] warning: BA_DOCS_PATH is deprecated; use BLENDER_AGENT_DOCS_PATH instead"
            );
            Some(PathBuf::from(legacy))
        })
        .unwrap_or_else(default_docs_path);

    if check {
        match std::fs::read_to_string(&path) {
            Ok(existing) if existing == markdown => {
                output::print_json(
                    &json!({
                        "path": path.display().to_string(),
                        "up_to_date": true,
                        "commands": registry.all().len()
                    }),
                    globals.pretty,
                );
                0
            }
            Ok(_) => {
                let error = CliError::new(
                    "INVALID_STATE",
                    1,
                    format!("{} is out of date", path.display()),
                )
                .with_hint("Run \"ba docs\" to regenerate it.");
                output::print_error(&error, globals.pretty);
                1
            }
            Err(error) => {
                let error = CliError::not_found(format!(
                    "cannot read docs file {}: {error}",
                    path.display()
                ))
                .with_hint("Run \"ba docs\" to create it.");
                output::print_error(&error, globals.pretty);
                1
            }
        }
    } else {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            let error = CliError::internal(format!("cannot create {}: {error}", parent.display()));
            output::print_error(&error, globals.pretty);
            return error.exit;
        }
        match std::fs::write(&path, &markdown) {
            Ok(()) => {
                output::print_json(
                    &json!({
                        "path": path.display().to_string(),
                        "bytes": markdown.len(),
                        "commands": registry.all().len()
                    }),
                    globals.pretty,
                );
                0
            }
            Err(error) => {
                let error = CliError::internal(format!("cannot write {}: {error}", path.display()));
                output::print_error(&error, globals.pretty);
                error.exit
            }
        }
    }
}

/// The UNKNOWN_COMMAND error for `command`, with commands sharing its group as suggestions.
pub fn unknown_command(command: &str) -> CliError {
    let registry = SpecRegistry::load_all();
    let suggestions: Vec<String> = registry
        .search(command.split('.').next().unwrap_or(command))
        .iter()
        .map(|spec| spec.name.clone())
        .take(6)
        .collect();
    let hint = if suggestions.is_empty() {
        "Run \"ba commands\" to list every registered command.".to_string()
    } else {
        format!("Did you mean: {}", suggestions.join(", "))
    };
    CliError::unknown_command(format!("Unknown command '{command}'"))
        .with_hint(hint)
        .with_details(json!({ "command": command, "suggestions": suggestions }))
}

fn usage(message: &str) -> i32 {
    let error = CliError::parse(message.to_string())
        .with_hint("Run \"ba --help\" for usage, or \"ba commands\" for the command list.");
    output::print_error(&error, false);
    error.exit
}

pub fn spec_value(spec: &CommandSpec) -> Value {
    let mut value = serde_json::to_value(spec).unwrap_or(Value::Null);
    if let Value::Object(object) = &mut value {
        object.insert("mcp_name".to_string(), Value::String(spec.mcp_tool_name()));
    }
    value
}

fn describe_text(spec: &CommandSpec) -> String {
    let mut text = String::new();
    text.push_str(&format!("{}  [{}]\n", spec.name, spec.category));
    text.push_str(&format!("{}\n\n", spec.summary));
    text.push_str(&format!("{}\n\n", spec.description));
    text.push_str(&format!("When to use: {}\n", spec.when_to_use));
    text.push_str(&format!("Side effects: {}\n", spec.side_effects));
    text.push_str(&format!("Cost: {}\n", spec.cost_hint));
    text.push_str(&format!(
        "Mutating: {}   Returns image: {}   Plane: {}\n\n",
        if spec.mutating { "yes" } else { "no" },
        if spec.returns_image { "yes" } else { "no" },
        spec.plane.as_str()
    ));

    text.push_str("Parameters:\n");
    text.push_str(&schema_table(&spec.params_schema));
    text.push('\n');
    text.push_str("Result fields:\n");
    text.push_str(&schema_table(&spec.result_schema));
    text.push('\n');
    text.push_str("Examples:\n");
    if spec.examples.is_empty() {
        text.push_str("  (none)\n");
    } else {
        for (index, example) in spec.examples.iter().enumerate() {
            text.push_str(&format!(
                "  {}. {}  - {}\n",
                index + 1,
                serde_json::to_string(&example.params).unwrap_or_else(|_| "{}".to_string()),
                example.note
            ));
        }
    }
    text
}

fn schema_table(schema: &Value) -> String {
    let Some(properties) = schema.get("properties").and_then(|value| value.as_object()) else {
        return "  (none)\n".to_string();
    };
    if properties.is_empty() {
        return "  (none)\n".to_string();
    }
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|value| value.as_array())
        .map(|items| items.iter().filter_map(|item| item.as_str()).collect())
        .unwrap_or_default();
    let width = properties
        .keys()
        .map(|key| key.len())
        .max()
        .unwrap_or(0)
        .min(32);
    let mut text = String::new();
    for (name, property) in properties {
        let kind = property_type(property);
        let required_mark = if required.contains(&name.as_str()) {
            " (required)"
        } else {
            ""
        };
        let description = property
            .get("description")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let mut extra = String::new();
        if let Some(allowed) = property.get("enum").and_then(|value| value.as_array()) {
            let options: Vec<String> = allowed.iter().map(|item| item.to_string()).collect();
            extra.push_str(&format!(" one of [{}]", options.join(", ")));
        }
        if let Some(default) = property.get("default") {
            extra.push_str(&format!(" default={default}"));
        }
        if let Some(minimum) = property.get("minimum") {
            extra.push_str(&format!(" min={minimum}"));
        }
        if let Some(maximum) = property.get("maximum") {
            extra.push_str(&format!(" max={maximum}"));
        }
        text.push_str(&format!(
            "  {:<width$}  {}{}{}{}\n",
            name,
            kind,
            required_mark,
            if description.is_empty() {
                String::new()
            } else {
                format!(" - {description}")
            },
            extra,
            width = width
        ));
    }
    text
}

fn property_type(property: &Value) -> String {
    if let Some(name) = property.get("type").and_then(|value| value.as_str()) {
        if name == "array" {
            let inner = property
                .get("items")
                .map(property_type)
                .unwrap_or_else(|| "any".to_string());
            return format!("array<{inner}>");
        }
        return name.to_string();
    }
    if let Some(names) = property.get("type").and_then(|value| value.as_array()) {
        return names
            .iter()
            .filter_map(|value| value.as_str())
            .collect::<Vec<_>>()
            .join("|");
    }
    if let Some(branches) = property
        .get("anyOf")
        .or_else(|| property.get("oneOf"))
        .and_then(|value| value.as_array())
    {
        let mut names: Vec<String> = Vec::new();
        for name in branches.iter().map(property_type) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        return names.join("|");
    }
    "any".to_string()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn default_docs_path() -> PathBuf {
    find_workspace_root()
        .map(|root| root.join("docs").join("COMMANDS.md"))
        .unwrap_or_else(|| PathBuf::from("docs/COMMANDS.md"))
}

fn find_workspace_root() -> Option<PathBuf> {
    let mut starts: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        starts.push(dir.to_path_buf());
    }
    for start in starts {
        for ancestor in start.ancestors() {
            if workspace_manifest(&ancestor.join("Cargo.toml")) {
                return Some(ancestor.to_path_buf());
            }
        }
    }
    None
}

fn workspace_manifest(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .map(|text| text.contains("[workspace]"))
        .unwrap_or(false)
}
