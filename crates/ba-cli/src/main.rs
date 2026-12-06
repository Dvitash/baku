//! Ultra-fast native Rust CLI "ba" (links only libc: no libblender_agent.so DT_NEEDED).
//!
//! Responsibilities:
//!   * typed flag coercion from the ba-spec registry
//!   * "ba batch" JSONL pipelining over ONE Unix-socket connection
//!   * commands / describe / search / docs from the local registry
//!   * daemon start/stop/status/restart/list (named sessions)
//!   * job / pool / config passthrough aliases
//!   * mcp stdio handoff

mod batch;
mod client;
mod output;
mod registry_cmds;
mod session;

use ba_cli::args::{self, Globals, Invocation};
use ba_cli::{error, params};
use ba_protocol::Request;
use error::CliError;
use output as out;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match args::parse(&argv) {
        Ok(parsed) => parsed,
        Err(error) => {
            out::print_error(&error, false);
            return error.exit;
        }
    };
    let globals = parsed.globals;
    match parsed.invocation {
        Invocation::Help => registry_cmds::help(&globals),
        Invocation::Version => {
            out::print_text(&format!("ba {}\n", env!("CARGO_PKG_VERSION")));
            0
        }
        Invocation::Describe(list) => registry_cmds::describe(&globals, &list),
        Invocation::Commands(list) => registry_cmds::commands(&globals, &list),
        Invocation::Search(list) => registry_cmds::search(&globals, &list),
        Invocation::Docs(list) => registry_cmds::docs(&globals, &list),
        Invocation::Daemon(list) => run_daemon(&globals, &list),
        Invocation::Batch(list) => run_batch(&globals, &list),
        Invocation::Mcp => run_mcp(&globals),
        Invocation::Run { cmd, args } => run_command(&globals, &cmd, &args),
    }
}

fn run_command(globals: &Globals, command: &str, tokens: &[String]) -> i32 {
    if tokens
        .iter()
        .any(|token| token == "--help" || token == "-h")
    {
        return registry_cmds::describe(globals, &[command.to_string()]);
    }

    let Some(spec) = ba_spec::SpecRegistry::find_command(command) else {
        let registry = ba_spec::SpecRegistry::load_all();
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
        let error = CliError::unknown_command(format!("Unknown command '{command}'"))
            .with_hint(hint)
            .with_details(serde_json::json!({ "command": command, "suggestions": suggestions }));
        out::print_error(&error, globals.pretty);
        return error.exit;
    };

    let params = match params::coerce_params(&spec, tokens) {
        Ok(params) => params,
        Err(error) => {
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
    };

    let mut resolved = match session::resolve_for_call(globals) {
        Ok(resolved) => resolved,
        Err(error) => {
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
    };

    let mut connection = match client::Client::connect(&resolved.socket_path, globals.timeout()) {
        Ok(connection) => connection,
        Err(_first_err) if globals.socket.is_none() && !globals.no_start => {
            let paths = session::Paths::resolve(globals.runtime_dir.as_deref());
            let name = globals.session_name();
            match session::ensure_session_slow(&paths, &name) {
                Ok(mut fresh) => {
                    if let Some(tok) = &globals.token {
                        fresh.token = Some(tok.clone());
                    }
                    resolved = fresh;
                    match client::Client::connect(&resolved.socket_path, globals.timeout()) {
                        Ok(conn) => conn,
                        Err(error) => {
                            let error = error.with_details(serde_json::json!({
                                "session": resolved.session_id,
                                "socket": resolved.socket_path.display().to_string(),
                                "pid": resolved.pid,
                            }));
                            out::print_error(&error, globals.pretty);
                            return error.exit;
                        }
                    }
                }
                Err(error) => {
                    out::print_error(&error, globals.pretty);
                    return error.exit;
                }
            }
        }
        Err(error) => {
            let error = error.with_details(serde_json::json!({
                "session": resolved.session_id,
                "socket": resolved.socket_path.display().to_string(),
                "pid": resolved.pid,
            }));
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
    };
    let request = Request {
        id: Some("cli".to_string()),
        cmd: command.to_string(),
        params,
        token: resolved.token.clone(),
    };
    match connection.call(&request, globals.timeout_for(command, &request.params)) {
        Ok(response) if response.ok => {
            out::print_json(&response.result.unwrap_or(Value::Null), globals.pretty);
            0
        }
        Ok(response) => {
            out::print_response_error(&response, globals.pretty);
            1
        }
        Err(error) => {
            out::print_error(&error, globals.pretty);
            error.exit
        }
    }
}

fn run_daemon(globals: &Globals, args: &[String]) -> i32 {
    let paths = session::Paths::resolve(globals.runtime_dir.as_deref());
    let mut operation: Option<String> = None;
    let mut name: Option<String> = None;
    let mut all = false;
    for arg in args {
        if arg == "--json" {
            continue;
        }
        if arg == "--all" {
            all = true;
            continue;
        }
        if arg.starts_with('-') {
            let error = CliError::parse(format!("unknown flag '{arg}' for daemon")).with_hint(
                "Usage: ba daemon <start|stop|status|restart|list> [NAME] [--session NAME] [--all]",
            );
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
        if operation.is_none() {
            operation = Some(arg.clone());
        } else if name.is_none() {
            name = Some(arg.clone());
        } else {
            let error = CliError::parse(format!("unexpected argument '{arg}' for daemon"));
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
    }
    let Some(operation) = operation else {
        let error = CliError::parse("ba daemon needs one of start, stop, status, restart, list")
            .with_hint("Example: ba daemon start --session hero");
        out::print_error(&error, globals.pretty);
        return error.exit;
    };

    if let (Some(pos), Some(flag)) = (&name, &globals.session)
        && pos != flag
    {
        let error = CliError::parse(format!(
            "conflicting session names: positional '{pos}' vs --session '{flag}'"
        ))
        .with_hint("Specify the session name once (either positional or via --session).");
        out::print_error(&error, globals.pretty);
        return error.exit;
    }

    if all {
        if operation != "stop" {
            let error = CliError::parse(format!(
                "--all is only supported for 'ba daemon stop', not '{operation}'"
            ));
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
        if name.is_some() || globals.session.is_some() {
            let error = CliError::parse("cannot combine --all with a specific session name")
                .with_hint("Use 'ba daemon stop --all' to stop every running session.");
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
    }

    let explicit_session = name.is_some() || globals.has_explicit_session();
    let name = name.unwrap_or_else(|| globals.session_name());

    let result: Result<Value, CliError> = match operation.as_str() {
        "list" => Ok(session::list_sessions(&paths)),
        "start" => session::ensure_session(&paths, &name, true)
            .and_then(|_| session::session_status(&paths, &name)),
        "status" => session::session_status(&paths, &name),
        "stop" if all => session::stop_all_sessions(&paths),
        "stop" if !explicit_session => session::stop_default_or_hint(&paths),
        "stop" => session::stop_session(&paths, &name),
        "restart" => session::stop_session(&paths, &name).and_then(|_| {
            session::ensure_session(&paths, &name, true)
                .and_then(|_| session::session_status(&paths, &name))
        }),
        other => Err(
            CliError::parse(format!("unknown daemon operation '{other}'"))
                .with_hint("Use start, stop, status, restart or list."),
        ),
    };
    match result {
        Ok(value) => {
            out::print_json(&value, globals.pretty);
            0
        }
        Err(error) => {
            out::print_error(&error, globals.pretty);
            error.exit
        }
    }
}

fn run_batch(globals: &Globals, args: &[String]) -> i32 {
    let mut file: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--file" || arg == "-f" {
            match args.get(index + 1) {
                Some(value) => {
                    file = Some(PathBuf::from(value));
                    index += 2;
                }
                None => {
                    let error = CliError::parse("--file expects a path");
                    out::print_error(&error, globals.pretty);
                    return error.exit;
                }
            }
        } else if let Some(value) = arg.strip_prefix("--file=") {
            file = Some(PathBuf::from(value));
            index += 1;
        } else {
            let error = CliError::parse(format!("unexpected argument '{arg}' for batch"))
                .with_hint("Usage: ba batch [--file PATH] < requests.jsonl");
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
    }

    let resolved = match session::resolve_for_call(globals) {
        Ok(resolved) => resolved,
        Err(error) => {
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
    };
    let connection = match client::Client::connect(&resolved.socket_path, globals.timeout()) {
        Ok(connection) => connection,
        Err(error) => {
            out::print_error(&error, globals.pretty);
            return error.exit;
        }
    };
    let input: Box<dyn BufRead> = match file {
        Some(path) => match std::fs::File::open(&path) {
            Ok(file) => Box::new(BufReader::new(file)),
            Err(error) => {
                let error = CliError::not_found(format!(
                    "cannot read batch file {}: {error}",
                    path.display()
                ));
                out::print_error(&error, globals.pretty);
                return error.exit;
            }
        },
        None => Box::new(BufReader::new(std::io::stdin())),
    };
    batch::run(
        &connection,
        resolved.token.as_deref(),
        input,
        globals.timeout(),
    )
}

fn run_mcp(globals: &Globals) -> i32 {
    let session = globals.session_name();
    // SAFETY: the CLI is single-threaded here and has not spawned any threads;
    // these variables are the documented handoff to ba-mcp (RS-17).
    unsafe {
        std::env::set_var("BLENDER_AGENT_SESSION", &session);
        if let Some(runtime_dir) = &globals.runtime_dir {
            std::env::set_var("BLENDER_AGENT_RUNTIME_DIR", runtime_dir);
        }
    }
    ba_mcp::run_mcp_stdio(&session)
}
