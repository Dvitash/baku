//! Global flag parsing and command dispatch table.
//!
//! Global flags must precede the command (so command flags never collide with
//! them), e.g. "ba --session hero --pretty session.ping".

use crate::error::CliError;
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_TIMEOUT_MS: u64 = 600_000;

#[derive(Debug, Clone)]
pub struct Globals {
    pub session: Option<String>,
    pub socket: Option<PathBuf>,
    pub token: Option<String>,
    pub runtime_dir: Option<PathBuf>,
    pub pretty: bool,
    pub no_start: bool,
    pub timeout_ms: u64,
}

impl Default for Globals {
    fn default() -> Self {
        Self {
            session: None,
            socket: None,
            token: None,
            runtime_dir: None,
            pretty: false,
            no_start: false,
            timeout_ms: env_timeout_ms(),
        }
    }
}

impl Globals {
    /// Precedence: --session, then $BLENDER_AGENT_SESSION, then "default".
    pub fn session_name(&self) -> String {
        self.session
            .clone()
            .or_else(|| {
                std::env::var("BLENDER_AGENT_SESSION")
                    .ok()
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "default".to_string())
    }

    #[allow(dead_code)]
    pub fn token_from_env(&self) -> Option<String> {
        std::env::var("BLENDER_AGENT_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.max(1))
    }
}

#[derive(Debug, Clone)]
pub enum Invocation {
    Help,
    Version,
    /// "ba describe" / "ba help" (no argument means help).
    Describe(Vec<String>),
    Commands(Vec<String>),
    Search(Vec<String>),
    Docs(Vec<String>),
    Daemon(Vec<String>),
    Batch(Vec<String>),
    Mcp,
    Run {
        cmd: String,
        args: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct Parsed {
    pub globals: Globals,
    pub invocation: Invocation,
}

pub fn parse(argv: &[String]) -> Result<Parsed, CliError> {
    let mut globals = Globals::default();
    let mut i = 0;
    let mut command: Option<String> = None;

    while i < argv.len() {
        let arg = argv[i].clone();
        if arg == "--" {
            i += 1;
            break;
        }
        if command.is_none() && (arg == "-h" || arg == "--help") {
            return Ok(Parsed {
                globals,
                invocation: Invocation::Help,
            });
        }
        if command.is_none() && (arg == "-V" || arg == "--version") {
            return Ok(Parsed {
                globals,
                invocation: Invocation::Version,
            });
        }
        if let Some((name, value)) = split_global(&arg) {
            apply_global(&mut globals, name, Some(value))?;
            i += 1;
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            match arg.as_str() {
                "--pretty" | "-p" => {
                    globals.pretty = true;
                    i += 1;
                    continue;
                }
                "--no-start" => {
                    globals.no_start = true;
                    i += 1;
                    continue;
                }
                "--session" | "--socket" | "--token" | "--runtime-dir" | "--timeout" => {
                    let value = argv.get(i + 1).ok_or_else(|| {
                        CliError::parse(format!("{arg} expects a value"))
                            .with_hint("Example: ba --session hero session.ping")
                    })?;
                    apply_global(&mut globals, &arg[2..], Some(value.clone()))?;
                    i += 2;
                    continue;
                }
                other => {
                    return Err(CliError::parse(format!("unknown global flag '{other}'"))
                        .with_hint("Global flags go before the command; see ba --help."));
                }
            }
        }
        command = Some(arg);
        i += 1;
        break;
    }

    let Some(command) = command else {
        return Ok(Parsed {
            globals,
            invocation: Invocation::Help,
        });
    };
    let rest: Vec<String> = argv[i..].to_vec();

    let invocation = match command.as_str() {
        "commands" => Invocation::Commands(rest),
        "describe" | "help" => Invocation::Describe(rest),
        "search" => Invocation::Search(rest),
        "docs" => Invocation::Docs(rest),
        "daemon" => Invocation::Daemon(rest),
        "batch" => Invocation::Batch(rest),
        "mcp" => Invocation::Mcp,
        "version" => Invocation::Version,
        "job" | "pool" | "config" => {
            let (sub, tail) = rest.split_first().ok_or_else(|| {
                CliError::parse(format!("'ba {command}' needs a subcommand")).with_hint(format!(
                    "Example: ba {command} {}.",
                    default_subcommand(&command)
                ))
            })?;
            Invocation::Run {
                cmd: format!("{command}.{sub}"),
                args: tail.to_vec(),
            }
        }
        other => Invocation::Run {
            cmd: other.to_string(),
            args: rest,
        },
    };
    Ok(Parsed {
        globals,
        invocation,
    })
}

fn default_subcommand(command: &str) -> &'static str {
    match command {
        "job" => "list",
        "pool" => "status",
        _ => "get",
    }
}

fn split_global(arg: &str) -> Option<(&str, String)> {
    let body = arg.strip_prefix("--")?;
    let (name, value) = body.split_once('=')?;
    if name.is_empty() {
        return None;
    }
    Some((name, value.to_string()))
}

fn apply_global(globals: &mut Globals, name: &str, value: Option<String>) -> Result<(), CliError> {
    let value = value.unwrap_or_default();
    match name {
        "session" => globals.session = Some(non_empty(name, value)?),
        "socket" => globals.socket = Some(PathBuf::from(non_empty(name, value)?)),
        "token" => globals.token = Some(value),
        "runtime-dir" => globals.runtime_dir = Some(PathBuf::from(non_empty(name, value)?)),
        "timeout" => globals.timeout_ms = parse_timeout(&value)?,
        "pretty" => {
            globals.pretty = parse_bool(&value).ok_or_else(|| {
                CliError::parse(format!("--pretty expects true/false, got '{value}'"))
            })?
        }
        other => {
            return Err(CliError::parse(format!("unknown global flag '--{other}'"))
                .with_hint("See ba --help for global flags."));
        }
    }
    Ok(())
}

fn non_empty(flag: &str, value: String) -> Result<String, CliError> {
    if value.is_empty() {
        Err(CliError::parse(format!("--{flag} must not be empty")))
    } else {
        Ok(value)
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_timeout(raw: &str) -> Result<u64, CliError> {
    let text = raw.trim();
    let (number, multiplier) = if let Some(rest) = text.strip_suffix("ms") {
        (rest, 1.0_f64)
    } else if let Some(rest) = text.strip_suffix('s') {
        (rest, 1000.0_f64)
    } else {
        (text, 1.0_f64)
    };
    let value: f64 = number.parse().map_err(|_| {
        CliError::parse(format!("invalid --timeout '{raw}'"))
            .with_hint("Use milliseconds (600000) or a suffix (600s, 50ms).")
    })?;
    if !value.is_finite() || value <= 0.0 {
        return Err(CliError::parse(format!(
            "--timeout must be positive, got '{raw}'"
        )));
    }
    Ok((value * multiplier).round() as u64)
}

fn env_timeout_ms() -> u64 {
    std::env::var("BA_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed_for(argv: &[&str]) -> Parsed {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        parse(&argv).expect("parse")
    }

    #[test]
    fn parses_globals_before_command() {
        let parsed = parsed_for(&[
            "--session",
            "hero",
            "--socket",
            "/tmp/x.sock",
            "--pretty",
            "--timeout",
            "2s",
            "session.ping",
        ]);
        assert_eq!(parsed.globals.session.as_deref(), Some("hero"));
        assert_eq!(
            parsed.globals.socket.as_deref(),
            Some(std::path::Path::new("/tmp/x.sock"))
        );
        assert!(parsed.globals.pretty);
        assert_eq!(parsed.globals.timeout_ms, 2000);
        match parsed.invocation {
            Invocation::Run { cmd, args } => {
                assert_eq!(cmd, "session.ping");
                assert!(args.is_empty());
            }
            other => panic!("unexpected invocation: {other:?}"),
        }
    }

    #[test]
    fn equals_style_and_help() {
        let parsed = parsed_for(&["--session=hero", "--runtime-dir=/tmp/rt", "session.info"]);
        assert_eq!(parsed.globals.session.as_deref(), Some("hero"));
        assert_eq!(
            parsed.globals.runtime_dir.as_deref(),
            Some(std::path::Path::new("/tmp/rt"))
        );
        assert!(matches!(
            parsed_for(&["--help"]).invocation,
            Invocation::Help
        ));
        assert!(matches!(parsed_for(&[]).invocation, Invocation::Help));
    }

    #[test]
    fn translates_job_pool_config_aliases() {
        match parsed_for(&["job", "wait", "--job-id", "j1"]).invocation {
            Invocation::Run { cmd, args } => {
                assert_eq!(cmd, "job.wait");
                assert_eq!(args, vec!["--job-id".to_string(), "j1".to_string()]);
            }
            other => panic!("unexpected invocation: {other:?}"),
        }
        match parsed_for(&["pool", "scale"]).invocation {
            Invocation::Run { cmd, .. } => assert_eq!(cmd, "pool.scale"),
            other => panic!("unexpected invocation: {other:?}"),
        }
        let err = parse(&["job".to_string()]).expect_err("missing subcommand");
        assert_eq!(err.code, "PARSE_ERROR");
        assert_eq!(err.exit, 2);
    }

    #[test]
    fn rejects_unknown_global_flag() {
        let err = parse(&["--nope".to_string(), "session.ping".to_string()]).expect_err("unknown");
        assert_eq!(err.exit, 2);
    }
}
