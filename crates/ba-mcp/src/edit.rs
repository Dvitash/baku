//! The opt-in `edit` tool of `ba mcp --edit <project>`.
//!
//! One compact, session-less, mixed-write tool. The server binds the canonical project
//! directory once at startup and forwards every action to `ba_edit::request`; nothing
//! here starts a Blender session, wakes a daemon or opens the project until a call (or
//! `ba_describe {"command": "edit"}`) arrives. Without the flag the tool is not listed
//! and no byte of the default catalog or guide changes.

use crate::client::ClientError;
use crate::result::{tool_error_result, tool_text};
use ba_protocol::ErrorCode;
use serde_json::{Map, Value, json};
use std::path::Path;

/// MCP name of the tool.
pub(crate) const TOOL: &str = "edit";

/// Actions that may open the project mutably or run a build, so they must not hold a
/// control slot (see the stdio pool's wait lane). `help` and `get` are cheap reads.
pub(crate) fn blocks(action: Option<&str>) -> bool {
    !matches!(
        action,
        Some("help" | "get" | "edit.get" | "summary" | "project.open" | "project.summary")
    )
}

/// The `tools/list` description: one line, because the contract comes from `ba_describe`.
const SUMMARY: &str = "Edit a bound film project, review history or build masters. → ba_describe {\"command\":\"edit\"} for operations.";

/// The full description, kept out of `tools/list`.
const DESCRIPTION: &str = "help lists every action, its arguments and the typed operations; \
get reads the project; apply commits ops as one unit at rev with an idempotent id; init \
creates the project record; build verifies the configured renditions; verify checks a build; sheet \
writes a contact sheet; index lists media; deltas lists changes. The project directory was \
bound by ba mcp --edit, so there is no path argument and no Blender session is involved.";

/// The tool definition listed only while `--edit` is set.
pub(crate) fn definition() -> Value {
    json!({
        "name": TOOL,
        "title": "ba edit",
        "description": SUMMARY,
        "inputSchema": input_schema(),
        "outputSchema": {"type": "object"},
        "annotations": {"readOnlyHint": false, "openWorldHint": false}
    })
}

/// The tool as a command-shaped describe answer, the same shape as the server's own tools,
/// so argument validation, `ba_describe` and the catalog agree on one schema.
pub(crate) fn describe_definition() -> Value {
    json!({
        "name": TOOL,
        "mcp_name": TOOL,
        "summary": SUMMARY,
        "description": DESCRIPTION,
        "params_schema": input_schema(),
        "result_schema": {"type": "object"},
        "examples": examples(),
        "mutating": true,
        "answered_by": "mcp_server"
    })
}

/// `ba_describe {"command": "edit"}` while `--edit` is set: the tool's shape plus the
/// editor's own help, which `ba_edit` answers for the bound project.
pub(crate) fn describe(project: &Path, full: bool) -> Result<Value, String> {
    let help =
        ba_edit::request(project, json!({"action": "help"})).map_err(|error| error.to_string())?;
    if full {
        let mut value = describe_definition();
        value["help"] = help;
        return Ok(value);
    }
    Ok(json!({
        "name": TOOL,
        "mcp_name": TOOL,
        "summary": SUMMARY,
        "example": {"params": {"action": "help"}, "note": "Every action and its arguments."},
        "more": format!("More: ba_describe {{\"command\": \"{TOOL}\", \"full\": true}}"),
        "mutating": true,
        "answered_by": "mcp_server",
        "help": help
    }))
}

/// One `edit` call: the four declared fields, in the order the tool documents them, and
/// nothing else, so no client-supplied routing key reaches the editor.
pub(crate) fn call(project: &Path, arguments: &Value) -> Value {
    let mut input = Map::new();
    if let Some(object) = arguments.as_object() {
        for key in ["action", "rev", "id", "args"] {
            if let Some(value) = object.get(key) {
                input.insert(key.to_string(), value.clone());
            }
        }
    }
    match ba_edit::request(project, Value::Object(input)) {
        Ok(value) => tool_text(&value),
        Err(error) => tool_error_result(&failure(&error.to_string()), Some(TOOL)),
    }
}

/// An editor failure as an MCP error: the project is bound, so the message is the editor's
/// own; `ba_describe` names every action if the request itself was wrong. `ba_edit` reports
/// `anyhow`, which carries no code, so a failure is INVALID_STATE (non-retryable) rather
/// than INTERNAL_ERROR: retrying an unaware edit is worse than reading the message.
pub(crate) fn failure(message: &str) -> ClientError {
    ClientError::new(
        ErrorCode::InvalidState.as_str(),
        format!("edit failed: {message}"),
    )
    .with_hint(format!(
        "Call {} {{\"command\": \"{TOOL}\"}} for the actions and their arguments.",
        crate::tools::DESCRIBE_TOOL
    ))
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "required": ["action"],
        "properties": {
            "action": {"type": "string", "enum": ba_edit::ACTIONS},
            "rev": {"type": "integer", "minimum": 0},
            "id": {"type": "string", "minLength": 1},
            "args": {"type": "object"}
        },
        "additionalProperties": false
    })
}

fn examples() -> Value {
    json!([
        {"params": {"action": "help"}, "note": "Every action and its arguments."},
        {"params": {"action": "get", "args": {"shot": "impact"}}, "note": "Read without changing."},
        {"params": {"action": "apply", "rev": 42, "id": "heat6", "args": {"ops": [{"op": "take.pick", "shot": "impact", "take": "hot"}]}}, "note": "One atomic edit; replaying the same id is idempotent."},
        {"params": {"action": "build", "rev": 43}, "note": "Build and verify all configured renditions."}
    ])
}
