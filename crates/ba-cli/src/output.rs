//! Output helpers. Broken pipes (`ba ... | head`) are treated as success, never panics.

use crate::error::{CliError, complete_error_body};
use ba_protocol::Response;
use serde_json::Value;
use std::io::Write;

fn write_value<W: Write>(out: &mut W, value: &Value, pretty: bool) {
    let result = if pretty {
        serde_json::to_writer_pretty(&mut *out, value)
    } else {
        serde_json::to_writer(&mut *out, value)
    };
    if result.is_ok() {
        let _ = out.write_all(b"\n");
    }
    let _ = out.flush();
}

/// Print a JSON value to stdout (one trailing newline).
pub fn print_json(value: &Value, pretty: bool) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    write_value(&mut lock, value, pretty);
}

/// Print a raw text block to stdout.
pub fn print_text(text: &str) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    if lock.write_all(text.as_bytes()).is_ok() {
        let _ = lock.flush();
    }
}

fn print_stderr_value(value: &Value, pretty: bool) {
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    write_value(&mut lock, value, pretty);
}

/// Print a CLI-originated error as `{"ok": false, "error": ...}` on stderr.
pub fn print_error(error: &CliError, pretty: bool) {
    print_stderr_value(&error.to_value(), pretty);
}

/// Print a daemon response (typically a failure) on stderr.
pub fn print_response_error(response: &Response, pretty: bool) {
    print_stderr_value(&response_value(response), pretty);
}

/// A daemon response as JSON, its error body completed like a CLI error's.
pub fn response_value(response: &Response) -> Value {
    let mut value = serde_json::to_value(response).unwrap_or(Value::Null);
    if let Some(body) = value.get_mut("error").and_then(Value::as_object_mut) {
        complete_error_body(body);
    }
    value
}
