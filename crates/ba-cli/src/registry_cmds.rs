//! Local registry commands: commands, describe/help and search.

use crate::args::Globals;
use crate::error::CliError;
use crate::output;
use ba_spec::{CommandSpec, SpecRegistry, describe};
use serde_json::{Value, json};

/// What an agent needs before its first call; the rest comes from describe, results and hints.
const INTRO: &str = "\
Start here:
  A session (--session NAME) is one warm daemon holding one scene; the first call starts it.
  Discover: ba commands, ba search <words>, ba describe <cmd> (signature with units and
  defaults, an example; --full for all). Never guess a parameter. Errors are JSON {code, message, fix_hint, retryable,
  params}: follow fix_hint; ba describe --errors lists the codes.
  Params: typed flags or one JSON object, --json @params.json or --json - (stdin heredoc), so
  nothing is shell-quoted. Values are typed: a text that looks like JSON stays a JSON string
  (the driver path [\"lift\"] is \"[\\\"lift\\\"]\").
  Compose many commands in one call with ba script FILE: JavaScript calling ba.<cat>.<cmd> in
  the daemon (loops, dependent steps, no Python).
  Long work: --background returns a job_id; ba job.wait --job_id ID blocks until done (no sleep
  loops). The job holds its session: do other scene work with --session OTHER meanwhile.
  Ask ba, not Python: scene.object_inspect, camera.project, marker.shots, scene.validate;
  place with object.drop, frame with camera.fit (one framing for a frame range). python.*
  results carry a health block. Checkpoint with snapshot.save / snapshot.diff / snapshot.restore.
  Sessions use the GPU when the machine has one; GPU-free ones render Cycles on the CPU and
  refuse EEVEE/Workbench (session.info gpu.reason says why; BLENDER_AGENT_GPU=1/0 forces it).
  Render commands queue for a GPU slot themselves: call them directly, never inside lock
  scripts or python.exec. Stop what you start: ba daemon stop --session NAME.
  Code mode: run ba with tools.shell inside execute, or use ba mcp's tools as tools.ba.*.

";

pub fn help(globals: &Globals) -> i32 {
    let registry = SpecRegistry::load_all();
    let mut text = String::new();
    text.push_str(&format!(
        "blender-agent CLI (ba {}) - agent-first control of an in-process Blender 5.3 daemon.\n\n",
        env!("CARGO_PKG_VERSION")
    ));
    text.push_str(INTRO);
    text.push_str("Usage:\n");
    text.push_str("  ba [GLOBAL FLAGS] <command> [--param value ...]\n");
    text.push_str(
        "  ba [GLOBAL FLAGS] batch [--stop-on-error] [--file PATH | -]   (deprecated: ba script)\n",
    );
    text.push_str(
        "  ba commands | search <words> | describe <cmd> [--full] [--json] | describe --errors\n",
    );
    text.push_str("  ba daemon <start|stop|status|restart|list> [NAME | --all]   stop waits until the processes\n");
    text.push_str("    exited (--timeout, default 15 s; --kill then SIGTERMs/SIGKILLs the session's own processes)\n");
    text.push_str("  ba job <list|status|wait|cancel> | pool <status|scale|prewarm> | config <get|set|reset>\n");
    text.push_str("  ba mcp [--no-output-schema]\n\n");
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
    text.push_str("  BLENDER_AGENT_GPU=auto|1|0       spawn the daemon with or without a GPU backend, also from ba mcp\n                                   (default: config gpu, auto = when a usable GPU device exists)\n");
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
    text.push_str("  ba script build.js\n\n");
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

/// `ba commands`: one line per category with its commands' names; --full adds each command's
/// summary (text) or its whole spec (--json).
pub fn commands(globals: &Globals, args: &[String]) -> i32 {
    let mut as_json = false;
    let mut full = false;
    let mut category: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--json" {
            as_json = true;
            index += 1;
        } else if arg == "--full" {
            full = true;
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
    let groups: Vec<(String, Vec<&CommandSpec>)> = registry
        .by_category()
        .into_iter()
        .filter(|(name, _)| category.as_ref().is_none_or(|wanted| wanted == name))
        .collect();
    let specs: Vec<&CommandSpec> = groups.iter().flat_map(|(_, specs)| specs.clone()).collect();

    match (full, as_json) {
        (true, true) => {
            let commands: Vec<Value> = specs.iter().map(|spec| spec_value(spec)).collect();
            let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
            output::print_json(
                &json!({ "count": commands.len(), "names": names, "commands": commands }),
                globals.pretty,
            );
        }
        (false, true) => {
            let categories: serde_json::Map<String, Value> = groups
                .iter()
                .map(|(name, specs)| {
                    let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
                    (name.clone(), json!(names))
                })
                .collect();
            output::print_json(
                &json!({ "count": specs.len(), "categories": categories }),
                globals.pretty,
            );
        }
        (true, false) => {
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
        (false, false) => {
            let mut text = String::new();
            for (name, specs) in &groups {
                let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
                text.push_str(&format!("{name}: {}\n", names.join(" ")));
            }
            text.push_str("ba describe <command> for one; ba commands --full for every summary\n");
            output::print_text(&text);
        }
    }
    0
}

pub fn describe(globals: &Globals, args: &[String]) -> i32 {
    let mut as_json = false;
    let mut full = false;
    let mut errors = false;
    let mut name: Option<String> = None;
    for arg in args {
        if arg == "--json" {
            as_json = true;
        } else if arg == "--full" {
            full = true;
        } else if arg == "--errors" {
            errors = true;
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
    if errors {
        if name.is_some() {
            return usage("--errors takes no command name");
        }
        return describe_errors(globals, as_json);
    }
    let Some(name) = name else {
        return help(globals);
    };

    let registry = SpecRegistry::load_all();
    let spec = registry
        .get(&name)
        .or_else(|| registry.get_by_mcp_name(&name));
    if spec.is_none()
        && let Some(deprecated) = ba_spec::deprecated::describe_deprecated(&name)
    {
        if as_json {
            output::print_json(&deprecated, globals.pretty);
        } else {
            output::print_text(&format!(
                "{}\nRun \"ba describe {}\" for its parameters.\n",
                deprecated["message"].as_str().unwrap_or_default(),
                deprecated["replacement"].as_str().unwrap_or_default()
            ));
        }
        return 0;
    }
    let Some(spec) = spec else {
        let error = unknown_command(&name);
        output::print_error(&error, globals.pretty);
        return error.exit;
    };

    let more = format!(
        "More: ba describe {} --full{}",
        spec.name,
        if as_json { " --json" } else { "" }
    );
    match (full, as_json) {
        (true, true) => output::print_json(&spec_value(spec), globals.pretty),
        (true, false) => output::print_text(&describe_text(spec)),
        (false, true) => output::print_json(&describe::short_value(spec, &more), globals.pretty),
        (false, false) => output::print_text(&describe::short_text(spec, &more)),
    }
    0
}

/// `ba search <words>`: an exact command (or MCP tool) name is the one hit; otherwise
/// [`ba_spec::search`]'s ranking, one line per hit. No hit: the nearest names, exit 3.
pub fn search(globals: &Globals, args: &[String]) -> i32 {
    let mut as_json = false;
    let mut full = false;
    let mut words: Vec<String> = Vec::new();
    for arg in args {
        if arg == "--json" {
            as_json = true;
        } else if arg == "--full" {
            full = true;
        } else if arg.starts_with('-') && arg != "-" {
            return usage(&format!("unknown flag '{arg}' for search"));
        } else {
            words.extend(arg.split_whitespace().map(str::to_string));
        }
    }
    if words.is_empty() {
        return usage("search needs at least one query word, e.g. \"ba search render\"");
    }
    let query = words.join(" ");
    let registry = SpecRegistry::load_all();
    let found = ba_spec::search::search(&registry, &query);
    let nearest = if found.is_empty() {
        ba_spec::search::nearest(&registry, &query)
    } else {
        Vec::new()
    };
    if as_json {
        let row = |spec: &&CommandSpec| {
            if full {
                spec_value(spec)
            } else {
                json!({"name": spec.name, "category": spec.category, "summary": ba_spec::describe::first_sentence(&spec.summary)})
            }
        };
        let mut value = json!({
            "query": query,
            "count": found.len(),
            "matches": found.iter().map(row).collect::<Vec<_>>(),
        });
        if found.is_empty() {
            value["nearest"] = json!(nearest);
        }
        output::print_json(&value, globals.pretty);
    } else if found.is_empty() {
        output::print_text(&format!(
            "no match for '{query}'; nearest: {}\n",
            nearest.join(", ")
        ));
    } else {
        let mut text = String::new();
        for spec in &found {
            text.push_str(&format!(
                "{}\t{}\t{}\n",
                spec.name,
                spec.category,
                ba_spec::describe::first_sentence(&spec.summary)
            ));
        }
        output::print_text(&text);
    }
    if found.is_empty() {
        ba_mcp::result::EXIT_NOT_FOUND
    } else {
        0
    }
}

/// `ba describe --errors`: every error code with its meaning, typical fix and retryability.
fn describe_errors(globals: &Globals, as_json: bool) -> i32 {
    let catalog = ba_mcp::result::error_catalog();
    if as_json {
        output::print_json(&catalog, globals.pretty);
        return 0;
    }
    let mut text = String::from(
        "Errors are {code, message, fix_hint, retryable, params?, details?}; fix_hint is specific\nto the call, details.fix (when derivable) is the corrected call {cmd, params} or the\naccepted values {param, accepted}. Retry unchanged only when retryable.\nExit codes: 0 ok, 1 failure, 2 usage, 3 not found, 5 state or conflict, 6 check failed\n(the command ran and its result says ok: false, as scene.validate with errors).\n\n",
    );
    for entry in catalog["errors"].as_array().into_iter().flatten() {
        text.push_str(&format!(
            "{} (exit {}{})\n  {}\n  Fix: {}\n",
            entry["code"].as_str().unwrap_or_default(),
            entry["exit"],
            if entry["retryable"] == true {
                ", retryable"
            } else {
                ""
            },
            entry["meaning"].as_str().unwrap_or_default(),
            entry["fix"].as_str().unwrap_or_default()
        ));
    }
    output::print_text(&text);
    0
}

/// The UNKNOWN_COMMAND error for `command`, suggesting the commands of its group (else
/// commands that mention it).
pub fn unknown_command(command: &str) -> CliError {
    let registry = SpecRegistry::load_all();
    let group = command.split('.').next().unwrap_or(command);
    let mut suggestions: Vec<String> = registry
        .all()
        .into_iter()
        .filter(|spec| spec.name.split('.').next() == Some(group))
        .map(|spec| spec.name.clone())
        .collect();
    if suggestions.is_empty() {
        suggestions = registry
            .search(group)
            .iter()
            .map(|spec| spec.name.clone())
            .collect();
    }
    suggestions.truncate(8);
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
    text.push_str(&schema_table(&spec.params_schema, true));
    text.push('\n');
    text.push_str("Result fields:\n");
    text.push_str(&schema_table(&spec.result_schema, false));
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

/// One row per property; with `expand_nested`, an object property's own properties follow it
/// as `name.key` rows (one level).
fn schema_table(schema: &Value, expand_nested: bool) -> String {
    let Some(properties) = schema.get("properties").and_then(|value| value.as_object()) else {
        return "  (none)\n".to_string();
    };
    if properties.is_empty() {
        return "  (none)\n".to_string();
    }
    let required_of = |schema: &Value| -> Vec<String> {
        schema
            .get("required")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let required = required_of(schema);
    let mut rows: Vec<(String, &Value, bool)> = Vec::new();
    for (name, property) in properties {
        rows.push((name.clone(), property, required.contains(name)));
        let nested = property
            .get("properties")
            .and_then(|value| value.as_object());
        if let Some(nested) = nested.filter(|_| expand_nested) {
            let nested_required = required_of(property);
            for (key, child) in nested {
                rows.push((
                    format!("{name}.{key}"),
                    child,
                    nested_required.contains(key),
                ));
            }
        }
    }
    let width = rows
        .iter()
        .map(|(name, _, _)| name.len())
        .max()
        .unwrap_or(0)
        .min(32);
    let mut text = String::new();
    for (name, property, is_required) in rows {
        let kind = property_type(property);
        let required_mark = if is_required { " (required)" } else { "" };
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
