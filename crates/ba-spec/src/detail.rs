//! The `detail` parameter of commands whose default result is compact (see
//! ba_commands::compact).

use crate::schema::CommandSpec;
use serde_json::{Value, json};

/// The `detail` property; `compact` says what the default result leaves out.
pub fn detail_param(compact: &str) -> Value {
    json!({
        "type": "boolean",
        "default": false,
        "description": format!(
            "Return the full result. Without it {compact} Calls from script.run default to detail: true."
        )
    })
}

/// The `more` field of a compact result that left something out: what, and the exact call
/// (command and params) that returns it.
pub fn more_schema() -> Value {
    json!({
        "type": "object",
        "description": "Present when the compact result left information out: what was omitted, and the command and params that return it.",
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
