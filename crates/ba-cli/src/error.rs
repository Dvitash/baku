//! CLI-originated errors, shaped like protocol errors so agents can parse stdout/stderr uniformly.
//!
//! The wire `ErrorCode` enum lives in `ba-protocol`; a few CLI-only codes
//! (`CONNECTION_ERROR`, `TIMEOUT`) are emitted as plain strings because they never
//! travel over the socket.

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct CliError {
    pub code: &'static str,
    pub message: String,
    pub fix_hint: Option<String>,
    pub details: Option<Value>,
    /// Process exit status this error maps to (1 = runtime/RPC failure, 2 = usage).
    pub exit: i32,
}

impl CliError {
    pub fn new(code: &'static str, exit: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            fix_hint: None,
            details: None,
            exit,
        }
    }

    /// Bad arguments, unknown parameters, failed local schema validation.
    pub fn validation(message: impl Into<String>) -> Self {
        Self::new("VALIDATION_ERROR", 2, message)
    }

    /// Malformed argv / JSONL framing.
    pub fn parse(message: impl Into<String>) -> Self {
        Self::new("PARSE_ERROR", 2, message)
    }

    pub fn unknown_command(message: impl Into<String>) -> Self {
        Self::new("UNKNOWN_COMMAND", 2, message)
    }

    pub fn connection(message: impl Into<String>) -> Self {
        Self::new("CONNECTION_ERROR", 1, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new("TIMEOUT", 1, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("NOT_FOUND", 1, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("INTERNAL_ERROR", 1, message)
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.fix_hint = Some(hint.into());
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Protocol-shaped `{"ok": false, "error": {...}}` body.
    pub fn to_value(&self) -> Value {
        let mut body = serde_json::Map::new();
        body.insert("code".to_string(), Value::String(self.code.to_string()));
        body.insert("message".to_string(), Value::String(self.message.clone()));
        if let Some(hint) = &self.fix_hint {
            body.insert("fix_hint".to_string(), Value::String(hint.clone()));
        }
        if let Some(details) = &self.details {
            body.insert("details".to_string(), details.clone());
        }
        json!({ "ok": false, "error": Value::Object(body) })
    }
}
