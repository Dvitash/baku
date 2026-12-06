//! "ba batch": JSONL request pipelining over ONE persistent socket connection.
//!
//! Each input line is a JSON object {"cmd": "...", "params": {...}, "id": ...},
//! a JSON string ("session.ping"), or a bare command name. Requests are written
//! as fast as the socket accepts them while a reader thread prints one response
//! per line, so N round trips cost one connection and no per-command process
//! startup. Malformed lines become PARSE_ERROR responses; the exit status is 2
//! when any line was malformed, 1 when any request failed, and 0 otherwise.

use crate::client::Client;
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufWriter, Write};
use std::net::Shutdown;
use std::time::Duration;

#[derive(Default)]
struct ReaderStats {
    responses: usize,
    failed: usize,
    io_error: Option<String>,
}

pub fn run(
    client: &Client,
    token: Option<&str>,
    input: Box<dyn BufRead>,
    timeout: Duration,
) -> i32 {
    let read_stream = match client.try_clone() {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!(
                "{{\"ok\":false,\"error\":{{\"code\":\"INTERNAL_ERROR\",\"message\":\"{error}\"}}}}"
            );
            return 1;
        }
    };
    let _ = read_stream.set_read_timeout(Some(timeout));

    let reader = std::thread::spawn(move || -> ReaderStats {
        let mut stats = ReaderStats::default();
        let mut stream = io::BufReader::new(read_stream);
        let stdout = io::stdout();
        let mut out = stdout.lock();
        loop {
            match read_frame::<_, Response>(&mut stream) {
                Ok(Some(response)) => {
                    stats.responses += 1;
                    if !response.ok {
                        stats.failed += 1;
                    }
                    if serde_json::to_writer(&mut out, &response).is_err() {
                        break;
                    }
                    let _ = out.write_all(b"\n");
                    let _ = out.flush();
                }
                Ok(None) => break,
                Err(error) => {
                    stats.io_error = Some(error.to_string());
                    break;
                }
            }
        }
        stats
    });

    let mut write_stream = match client.try_clone() {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!(
                "{{\"ok\":false,\"error\":{{\"code\":\"INTERNAL_ERROR\",\"message\":\"{error}\"}}}}"
            );
            return 1;
        }
    };
    let mut writer = BufWriter::new(&mut write_stream);
    let mut parse_errors: Vec<Value> = Vec::new();
    let mut sent = 0usize;

    for (index, line) in input.lines().enumerate() {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                parse_errors.push(error_response(
                    Value::Null,
                    format!("invalid input: {error}"),
                ));
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut request = match parse_line(trimmed, index) {
            Ok(request) => request,
            Err((id, message)) => {
                parse_errors.push(error_response(id, message));
                continue;
            }
        };
        request.token = token.map(|value| value.to_string());
        if let Err(error) = write_frame(&mut writer, &request) {
            parse_errors.push(error_response(
                Value::Null,
                format!("failed to send request: {error}"),
            ));
            break;
        }
        sent += 1;
    }
    let _ = writer.flush();
    drop(writer);
    let _ = write_stream.shutdown(Shutdown::Write);

    let stats = reader.join().unwrap_or_default();
    if stats.responses == 0 && sent == 0 && parse_errors.is_empty() {
        // Empty batch: nothing to do.
        return 0;
    }
    if let Some(error) = &stats.io_error {
        eprintln!(
            "{{\"ok\":false,\"error\":{{\"code\":\"CONNECTION_ERROR\",\"message\":\"{}\"}}}}",
            escape(error)
        );
    }
    if !parse_errors.is_empty() {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        for response in &parse_errors {
            if serde_json::to_writer(&mut out, response).is_ok() {
                let _ = out.write_all(b"\n");
            }
        }
        let _ = out.flush();
    }
    if !parse_errors.is_empty() {
        return 2;
    }
    if stats.failed > 0 || stats.io_error.is_some() {
        return 1;
    }
    // A truncated stream (fewer responses than requests) is an I/O failure.
    if stats.responses < sent {
        return 1;
    }
    0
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
    json!({
        "id": id,
        "ok": false,
        "ms": 0.0,
        "error": { "code": "PARSE_ERROR", "message": message }
    })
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
