//! Stateless MCP addresses the supervisor's sessions, not the lifetime of a stdio connection.
use crate::client::{ClientError, SessionClient, SessionClientOptions};
use crate::tools::check_session_name;
use ba_supervisor::SessionManager;
use serde_json::{Value, json};
use std::hash::{BuildHasher, RandomState};

pub const LIST: &str = "session_list";
pub const GUIDE: &str = "Start with session_open {path} or session_reset {} without a session to create one. Pass the returned session string to every subsequent scene, script, job and shutdown tool. Supplying session to open/reset replaces that session's scene. session_list lists live sessions. Only shut down sessions you created. Inside script_run, ba calls already target its session.";

pub fn opens(command: &str) -> bool {
    matches!(command, "session.open" | "session.reset")
}

pub fn list_definition() -> Value {
    json!({
        "name": LIST,
        "description": "List running Blender sessions on this machine. Pass a session to target it.",
        "inputSchema": {"type":"object","properties":{},"additionalProperties":false},
        "outputSchema": {"type":"object","properties":{"sessions":{"type":"array","items":{"type":"string"}}},"required":["sessions"]},
        "annotations": {"readOnlyHint":true,"openWorldHint":false}
    })
}

pub fn list(options: &SessionClientOptions) -> Value {
    if options.socket_path.is_some() {
        return json!({"sessions":[options.session_id]});
    }
    let manager = SessionManager::new(options.runtime_dir.clone(), Default::default());
    let sessions: Vec<_> = manager
        .list_sessions()
        .into_iter()
        .filter(|s| s.running && !s.stale)
        .map(|s| s.session_id)
        .collect();
    json!({"sessions": sessions})
}

/// Only an omitted id on open/reset may start a daemon. A stale handle or a
/// typo must never silently turn into an empty scene, even after idle shutdown.
pub fn route(
    base: &SessionClientOptions,
    command: &str,
    args: &mut Value,
) -> Result<(String, SessionClient), ClientError> {
    let mut options = base.clone();
    let session = match args
        .as_object_mut()
        .expect("validated arguments")
        .remove("session")
    {
        Some(Value::String(name)) => {
            check_session_name(&name)?;
            if base.socket_path.is_some() && name != base.session_id {
                return Err(ClientError::new(
                    "INVALID_STATE",
                    "This server is attached to a fixed socket",
                ));
            }
            options.autostart = false;
            name
        }
        None if opens(command) && base.autostart && base.socket_path.is_none() => {
            // Short enough for Unix socket paths, independent of both client and process lifetime.
            format!(
                "s{:016x}",
                RandomState::new().hash_one(std::time::SystemTime::now())
            )
        }
        _ => {
            return Err(
                ClientError::new("VALIDATION_ERROR", "Expected a session id").with_hint(GUIDE),
            );
        }
    };
    options.session_id = session.clone();
    Ok((session, SessionClient::new(options)))
}
