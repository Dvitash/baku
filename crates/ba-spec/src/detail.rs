//! The `detail` parameter of commands whose default result is compact (see
//! ba_commands::compact).

use crate::schema::CommandSpec;
use serde_json::{Value, json};

/// The `detail` property; `compact` names what the compact result omits (lower case, one
/// sentence). That scripts default to `detail: true` is stated once, in `ba guide`.
pub fn detail_param(compact: &str) -> Value {
    json!({
        "type": "boolean",
        "default": false,
        "description": format!("Return the full result. Compact omits {compact}")
    })
}

/// The `more` field of a compact result that left something out: what, and the exact call
/// (command and params) that returns it.
pub fn more_schema() -> Value {
    json!({
        "type": "object",
        "description": "What the compact result omitted, and the call that returns it.",
        "properties": {
            "omitted": {"type": "string"},
            "command": {"type": "string"},
            "params": {"type": "object"}
        },
        "required": ["omitted", "command", "params"],
        "additionalProperties": false
    })
}

/// Whether the command has a compact default result and takes `detail`.
pub fn accepts_detail(spec: &CommandSpec) -> bool {
    spec.params_schema["properties"]["detail"].is_object()
}
