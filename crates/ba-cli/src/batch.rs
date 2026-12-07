//! "ba batch": JSONL request pipelining over ONE persistent socket connection.
//!
//! Each input line is a JSON object {"cmd": "...", "params": {...}, "id": ...},
//! a JSON string ("session.ping"), or a bare command name. Every request is checked
//! locally first, exactly as a single `ba <cmd> --json PARAMS` call checks it (unknown
//! commands, parameter names and types; old parameter names pass through so the daemon
//! warns), and a rejected line gets that command's error without being sent. The rest
//! are written as fast as the socket accepts them while a reader thread prints one
//! response per input line, in input order, so N round trips cost one connection and no
//! per-command process startup. With `--stop-on-error` requests go one at a time and
//! the first failure ends the batch; the remaining lines are counted as skipped.
//!
//! Output: one JSON line per request ({"id", "ok", "ms", "result"} or {"id", "ok": false,
//! "error": {code, message, retryable, fix_hint?, params?, details?}}), then one summary
//! line {"ok", "summary": {lines, succeeded, failed, skipped}, "warnings"} (it has no "id"; the
//! warning says ba batch is deprecated in favour of ba script). The exit
//! status is 2 when any line was rejected locally (malformed or invalid), 1 when any
//! request failed, and 0 otherwise.

use crate::client::Client;
use crate::output::response_value;
use ba_cli::params;
use ba_protocol::transport::Stream;
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufWriter, Write};
use std::net::Shutdown;
use std::sync::mpsc;
use std::time::Duration;

/// A request line made ready: a local rejection to print as is, or a request to send.
enum Entry {
    Local(Value),
    Send(Request),
}

/// What the reader prints next: a local line, or the daemon's next response for `id`.
enum Slot {
    Local(Value),
    Remote(String),
}

/// The summary line's warning: ba batch is deprecated in favour of ba script.
const DEPRECATED: &str =
    "'ba batch' is deprecated; use 'ba script FILE' (script.run) to run many commands in one call.";

/// Prints result lines and counts them for the summary.
#[derive(Default)]
struct Tally {
    succeeded: usize,
    failed: usize,
    rejected: usize,
    skipped: usize,
    io_error: Option<String>,
}

impl Tally {
    fn emit(&mut self, out: &mut impl Write, line: &Value) {
        if line["ok"] == true {
            self.succeeded += 1;
        } else {
            self.failed += 1;
        }
        if serde_json::to_writer(&mut *out, line).is_ok() {
            let _ = out.write_all(b"\n");
        }
        let _ = out.flush();
    }

    fn emit_local(&mut self, out: &mut impl Write, line: &Value) {
        self.rejected += 1;
        self.emit(out, line);
    }

    fn finish(self, out: &mut impl Write) -> i32 {
        let ok = self.failed == 0 && self.io_error.is_none();
        let summary = json!({
            "ok": ok,
            "summary": {
                "lines": self.succeeded + self.failed + self.skipped,
                "succeeded": self.succeeded,
                "failed": self.failed,
                "skipped": self.skipped,
            },
            "warnings": [DEPRECATED],
        });
        if serde_json::to_writer(&mut *out, &summary).is_ok() {
            let _ = out.write_all(b"\n");
        }
        let _ = out.flush();
        if self.rejected > 0 {
            2
        } else if ok {
            0
        } else {
            1
        }
    }
}

pub fn run(
    client: &Client,
    token: Option<&str>,
    input: Box<dyn BufRead>,
    timeout: Duration,
    stop_on_error: bool,
) -> i32 {
    let streams = client
        .try_clone()
        .and_then(|read| Ok((read, client.try_clone()?)));
    let (read_stream, write_stream) = match streams {
        Ok(streams) => streams,
        Err(error) => {
            eprintln!(
                "{{\"ok\":false,\"error\":{{\"code\":\"INTERNAL_ERROR\",\"message\":\"{}\"}}}}",
                escape(&error.to_string())
            );
            return 1;
        }
    };
    let _ = read_stream.set_read_timeout(Some(timeout));
    let entries = input
        .lines()
        .enumerate()
        .filter_map(move |(index, line)| match line {
            Ok(line) => prepare(&line, index, token),
            Err(error) => Some(Entry::Local(error_response(
                Value::String(format!("b{index}")),
                format!("invalid input: {error}"),
            ))),
        });
    if stop_on_error {
        run_in_turn(read_stream, write_stream, entries)
    } else {
        run_pipelined(read_stream, write_stream, entries)
    }
}

/// Every entry, requests pipelined: the writer queues a slot per entry before sending it,
/// and the reader prints the slots in order (the daemon answers one connection in order).
fn run_pipelined(
    read_stream: Stream,
    mut write_stream: Stream,
    entries: impl Iterator<Item = Entry>,
) -> i32 {
    let (slots, queue) = mpsc::channel::<Slot>();
    let reader = std::thread::spawn(move || {
        let mut tally = Tally::default();
        let mut stream = io::BufReader::new(read_stream);
        let stdout = io::stdout();
        let mut out = stdout.lock();
        for slot in queue {
            match slot {
                Slot::Local(line) => tally.emit_local(&mut out, &line),
                Slot::Remote(id) => {
                    let line = match tally.io_error.as_ref() {
                        Some(error) => no_reply(&id, error),
                        None => match read_frame::<_, Response>(&mut stream) {
                            Ok(Some(response)) => response_value(&response),
                            Ok(None) => {
                                let error = "daemon closed the socket before responding";
                                tally.io_error = Some(error.to_string());
                                no_reply(&id, error)
                            }
                            Err(error) => {
                                tally.io_error = Some(error.to_string());
                                no_reply(&id, &error.to_string())
                            }
                        },
                    };
                    tally.emit(&mut out, &line);
                }
            }
        }
        tally.finish(&mut out)
    });

    let mut writer = BufWriter::new(&mut write_stream);
    for entry in entries {
        let sent = match entry {
            Entry::Local(line) => slots.send(Slot::Local(line)),
            Entry::Send(request) => {
                let id = request.id.clone().unwrap_or_default();
                // A failed write shows up as a missing reply for this and later requests.
                let _ = write_frame(&mut writer, &request);
                slots.send(Slot::Remote(id))
            }
        };
        if sent.is_err() {
            break;
        }
    }
    let _ = writer.flush();
    drop(writer);
    let _ = write_stream.shutdown(Shutdown::Write);
    drop(slots);
    reader.join().unwrap_or(1)
}

/// One request at a time; the first failure (local or from the daemon) ends the batch.
fn run_in_turn(
    read_stream: Stream,
    mut write_stream: Stream,
    entries: impl Iterator<Item = Entry>,
) -> i32 {
    let mut tally = Tally::default();
    let mut stream = io::BufReader::new(read_stream);
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut stopped = false;
    for entry in entries {
        if stopped {
            tally.skipped += 1;
            continue;
        }
        let line = match entry {
            Entry::Local(line) => {
                tally.emit_local(&mut out, &line);
                stopped = true;
                continue;
            }
            Entry::Send(request) => {
                let id = request.id.clone().unwrap_or_default();
                let reply = write_frame(&mut write_stream, &request)
                    .and_then(|()| write_stream.flush())
                    .and_then(|()| read_frame::<_, Response>(&mut stream));
                match reply {
                    Ok(Some(response)) => response_value(&response),
                    Ok(None) => {
                        let error = "daemon closed the socket before responding";
                        tally.io_error = Some(error.to_string());
                        no_reply(&id, error)
                    }
                    Err(error) => {
                        tally.io_error = Some(error.to_string());
                        no_reply(&id, &error.to_string())
                    }
                }
            }
        };
        stopped = line["ok"] != true;
        tally.emit(&mut out, &line);
    }
    let _ = write_stream.shutdown(Shutdown::Write);
    tally.finish(&mut out)
}

/// Parses and checks one input line (None for blank lines and # comments).
fn prepare(line: &str, index: usize, token: Option<&str>) -> Option<Entry> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let mut request = match parse_line(trimmed, index) {
        Ok(request) => request,
        Err((id, message)) => return Some(Entry::Local(error_response(id, message))),
    };
    let id = Value::String(request.id.clone().unwrap_or_default());
    let canonical = ba_spec::deprecated::replacement(&request.cmd).unwrap_or(&request.cmd);
    let Some(spec) = ba_spec::SpecRegistry::find_command(canonical) else {
        let error = crate::registry_cmds::unknown_command(&request.cmd);
        return Some(Entry::Local(local_error(id, error.to_value())));
    };
    let tokens = ["--json".to_string(), request.params.to_string()];
    match params::coerce_params_with_stdin(&spec, &tokens, &mut io::empty()) {
        Ok(params) => request.params = params,
        Err(error) => return Some(Entry::Local(local_error(id, error.to_value()))),
    }
    request.token = token.map(|value| value.to_string());
    Some(Entry::Send(request))
}

fn local_error(id: Value, mut value: Value) -> Value {
    json!({ "id": id, "ok": false, "ms": 0.0, "error": value["error"].take() })
}

/// The line for a request whose reply never came.
fn no_reply(id: &str, error: &str) -> Value {
    let error = crate::error::CliError::connection(format!("no reply: {error}"))
        .with_hint("The connection to the daemon ended; check the session with \"ba daemon status\" before repeating requests that may have run.")
        .with_retryable(false);
    local_error(Value::String(id.to_string()), error.to_value())
}

fn parse_line(line: &str, index: usize) -> Result<Request, (Value, String)> {
    let fallback_id = Value::String(format!("b{index}"));
    match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(mut object)) => {
            let id = object
                .remove("id")
                .map(|value| match value {
                    Value::String(text) => Value::String(text),
                    other => Value::String(other.to_string()),
                })
                .unwrap_or_else(|| fallback_id.clone());
            let command = object
                .remove("cmd")
                .or_else(|| object.remove("command"))
                .and_then(|value| value.as_str().map(|text| text.to_string()));
            let Some(command) = command else {
                return Err((id, "missing \"cmd\" field".to_string()));
            };
            let params = object.remove("params").unwrap_or_else(|| json!({}));
            if !params.is_object() {
                return Err((id, "\"params\" must be a JSON object".to_string()));
            }
            Ok(Request {
                id: Some(id.as_str().unwrap_or_default().to_string()),
                cmd: command,
                params,
                token: None,
                gpu_admitted: ba_protocol::env_gpu_admitted(),
            })
        }
        Ok(Value::String(command)) => Ok(Request {
            id: Some(format!("b{index}")),
            cmd: command,
            params: json!({}),
            token: None,
            gpu_admitted: ba_protocol::env_gpu_admitted(),
        }),
        Ok(_) => Err((
            fallback_id,
            "request must be a JSON object or string".to_string(),
        )),
        Err(error) => {
            if !line.starts_with('{') && !line.contains(char::is_whitespace) {
                Ok(Request {
                    id: Some(format!("b{index}")),
                    cmd: line.to_string(),
                    params: json!({}),
                    token: None,
                    gpu_admitted: ba_protocol::env_gpu_admitted(),
                })
            } else {
                Err((fallback_id, format!("invalid JSON: {error}")))
            }
        }
    }
}

fn error_response(id: Value, message: String) -> Value {
    local_error(id, crate::error::CliError::parse(message).to_value())
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_object_string_and_bare_lines() {
        let request =
            parse_line("{\"cmd\":\"session.ping\",\"params\":{},\"id\":\"x\"}", 0).expect("object");
        assert_eq!(request.cmd, "session.ping");
        assert_eq!(request.id.as_deref(), Some("x"));

        let request = parse_line("\"session.info\"", 1).expect("string");
        assert_eq!(request.cmd, "session.info");
        assert_eq!(request.id.as_deref(), Some("b1"));

        let request = parse_line("session.reset", 2).expect("bare");
        assert_eq!(request.cmd, "session.reset");

        let error = parse_line("{not json", 3).expect_err("bad json");
        assert!(error.1.contains("invalid JSON"));

        let error = parse_line("{\"params\":{}}", 4).expect_err("missing cmd");
        assert!(error.1.contains("cmd"));
    }
}
