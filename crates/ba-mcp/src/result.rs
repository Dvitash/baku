//! MCP tools/call results, shared by every transport.
//!
//! A successful call returns the daemon's result as `structuredContent` (it
//! validates against the tool's outputSchema, see [`crate::tools::output_schema`])
//! and the same JSON as text, plus an image block for commands that render. A
//! failed call returns `isError: true` with the error as `structuredContent`
//! ([`error_value`]) and as text: a line that leads with the stable code, then the
//! error JSON on a second line.
//!
//! The text stays complete because clients differ in what they pass on: OpenCode's
//! direct MCP tools show the model only the text blocks, and its code mode hands a
//! script `structuredContent` on success but only the text, as the thrown Error's
//! message, on error.

use crate::client::{CODE_CONNECTION_ERROR, CODE_TIMEOUT, ClientError};
use crate::image::image_content;
use crate::tools::DESCRIBE_TOOL;
use ba_protocol::ErrorCode;
use ba_spec::CommandSpec;
use serde_json::{Map, Value, json};

/// Byte budget of the error message in an error's first text line (the JSON on
/// the second line has all of it).
const MAX_ERROR_LINE_MESSAGE: usize = 600;

/// A successful tool result: `structuredContent` is the daemon result itself.
pub fn tool_result(spec: &CommandSpec, result: &Value) -> Value {
    let structured = match result {
        Value::Object(_) => result.clone(),
        // Result schemas are objects; keep a stray scalar visible all the same.
        other => json!({"result": other}),
    };
    let text = serde_json::to_string(&structured).unwrap_or_else(|_| "null".to_string());
    let mut content = vec![json!({"type": "text", "text": text})];
    if spec.returns_image
        && let Some(image) = image_content(result)
    {
        content.push(image);
    }
    json!({"content": content, "structuredContent": structured, "isError": false})
}

/// A failed tool call. `command` is the called command; a validation error then
/// names [`DESCRIBE_TOOL`] for the full schema the compact inputSchema leaves out.
pub fn tool_error_result(error: &ClientError, command: Option<&str>) -> Value {
    let structured = error_value(error, command);
    let text = format!("{}\n{structured}", error_line(&structured));
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": structured,
        "isError": true,
    })
}

/// The error object every tool error carries, whether ba-mcp or the daemon raised
/// it: `{ok: false, code, message, retryable, fix_hint?, params?, details?,
/// describe?}`. `params` lists the failing parameter paths (`params.frame`,
/// `params.objects[0]`) when the error names them.
pub fn error_value(error: &ClientError, command: Option<&str>) -> Value {
    let mut out = Map::new();
    out.insert("ok".into(), json!(false));
    out.insert("code".into(), json!(error.code));
    out.insert("message".into(), json!(error.message));
    out.insert("retryable".into(), json!(retryable(&error.code)));
    if let Some(hint) = &error.fix_hint {
        out.insert("fix_hint".into(), json!(hint));
    }
    let params = param_paths(error.details.as_ref());
    if !params.is_empty() {
        out.insert("params".into(), json!(params));
    }
    if let Some(details) = &error.details {
        out.insert("details".into(), details.clone());
    }
    if let Some(command) = command
        && error.code == ErrorCode::ValidationError.as_str()
    {
        out.insert(
            "describe".into(),
            json!(format!(
                "Call {DESCRIBE_TOOL} {{\"command\": \"{command}\"}} for the full parameter schema."
            )),
        );
    }
    Value::Object(out)
}

/// The daemon's VALIDATION_ERROR for `errors` from `ba_spec::validate_params`
/// (same message, hint and details), for arguments ba-mcp rejects itself.
pub fn validation_error(command: &str, errors: &[String]) -> ClientError {
    ClientError::new(
        ErrorCode::ValidationError.as_str(),
        format!("Invalid parameters for '{command}': {}", errors.join("; ")),
    )
    .with_hint(format!(
        "Run `ba describe {command}` to inspect required fields and types."
    ))
    .with_details(json!({"command": command, "errors": errors}))
}

/// `CODE: message (params: a, b) Fix: hint` on one line.
fn error_line(error: &Value) -> String {
    let text = |key: &str| error.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut line = format!(
        "{}: {}",
        text("code"),
        truncate(text("message"), MAX_ERROR_LINE_MESSAGE)
    );
    if let Some(params) = error.get("params").and_then(Value::as_array) {
        let names: Vec<&str> = params.iter().filter_map(Value::as_str).collect();
        line.push_str(&format!(" (params: {})", names.join(", ")));
    }
    if let Some(hint) = error.get("fix_hint").and_then(Value::as_str) {
        line.push_str(" Fix: ");
        line.push_str(hint);
    }
    line.replace('\n', " ")
}

/// Whether the same call may succeed when retried unchanged: the daemon's codes
/// say so themselves; of the MCP client's own codes, a timeout or a lost
/// connection may (the session restarts).
pub fn retryable(code: &str) -> bool {
    match serde_json::from_value::<ErrorCode>(json!(code)) {
        Ok(code) => code.is_retryable(),
        Err(_) => code == CODE_TIMEOUT || code == CODE_CONNECTION_ERROR,
    }
}

/// Failing parameter paths: the `params...` prefix of each validator message in
/// `details.errors`, then `details.param` / `details.params` / `details.field` when
/// a handler names them.
fn param_paths(details: Option<&Value>) -> Vec<String> {
    let Some(details) = details else {
        return Vec::new();
    };
    let mut paths: Vec<String> = Vec::new();
    let mut add = |path: String| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    for message in details
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if let Some((path, _)) = message.split_once(": ")
            && (path == "params" || path.starts_with("params.") || path.starts_with("params["))
        {
            add(path.to_string());
        }
    }
    for key in ["param", "params", "field"] {
        match details.get(key) {
            Some(Value::String(name)) => add(param_path(name)),
            Some(Value::Array(names)) => names
                .iter()
                .filter_map(Value::as_str)
                .for_each(|name| add(param_path(name))),
            _ => {}
        }
    }
    paths
}

fn param_path(name: &str) -> String {
    if name == "params" || name.starts_with("params.") || name.starts_with("params[") {
        name.to_string()
    } else {
        format!("params.{name}")
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_errors_name_the_failing_params() {
        let error = ClientError::new("VALIDATION_ERROR", "Invalid parameters for 'object.create': params.name: missing required parameter")
            .with_hint("Run `ba describe object.create`.")
            .with_details(json!({"command": "object.create", "errors": ["params.name: missing required parameter", "params.size: expected type number, got string"]}));
        let value = error_value(&error, Some("object.create"));
        assert_eq!(value["params"], json!(["params.name", "params.size"]));
        assert_eq!(value["retryable"], false);
        assert!(value["describe"].as_str().unwrap().contains("ba_describe"));
        let line = error_line(&value);
        assert!(line.starts_with("VALIDATION_ERROR: Invalid parameters"));
        assert!(line.contains("(params: params.name, params.size) Fix: Run"));
    }

    #[test]
    fn retryable_follows_the_code() {
        assert!(retryable("TIMEOUT"));
        assert!(retryable("BLENDER_ERROR"));
        assert!(retryable("CONNECTION_ERROR"));
        assert!(!retryable("NOT_FOUND"));
        assert!(!retryable("PROTOCOL_ERROR"));
    }
}
