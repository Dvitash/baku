//! Process-level stdio entry point used by 'ba mcp'.

use crate::client::{SessionClient, SessionClientOptions};
use crate::server::McpServer;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// Run the MCP server on stdin/stdout until EOF and return a process exit code.
///
/// The session comes from the argument, then BLENDER_AGENT_SESSION. An explicit
/// BLENDER_AGENT_SOCKET attaches to an existing daemon; otherwise a daemon may
/// be started (BLENDER_AGENT_MCP_AUTOSTART=0 disables that).
pub fn run_mcp_stdio(session_id: &str) -> i32 {
    let session = if session_id.trim().is_empty() {
        std::env::var("BLENDER_AGENT_SESSION").unwrap_or_else(|_| "default".to_string())
    } else {
        session_id.to_string()
    };

    let runtime_dir = std::env::var_os("BLENDER_AGENT_RUNTIME_DIR").map(PathBuf::from);
    let socket_path = std::env::var_os("BLENDER_AGENT_SOCKET").map(PathBuf::from);
    let token =
        std::env::var_os("BLENDER_AGENT_TOKEN").map(|value| value.to_string_lossy().into_owned());
    let debug = env_flag("BLENDER_AGENT_MCP_DEBUG").unwrap_or(false);
    let autostart = env_flag("BLENDER_AGENT_MCP_AUTOSTART").unwrap_or(socket_path.is_none());
    let timeout_ms = std::env::var("BLENDER_AGENT_MCP_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(600_000);

    let options = SessionClientOptions {
        session_id: session.clone(),
        runtime_dir,
        socket_path,
        token,
        timeout: Duration::from_millis(timeout_ms),
        autostart,
        ..SessionClientOptions::default()
    };

    let client = SessionClient::new(options);
    let mut server = McpServer::new(Box::new(client));

    let stdin = io::stdin();
    let stdout = io::stdout();
    let result = server.serve(stdin.lock(), &mut stdout.lock(), None);
    server.close();

    match result {
        Ok(handled) => {
            if debug {
                eprintln!(
                    "[{}/{}] MCP session '{}' closed after {} message(s)",
                    crate::server::SERVER_NAME,
                    crate::server::SERVER_VERSION,
                    session,
                    handled
                );
            }
            0
        }
        Err(error) => {
            eprintln!("[blender-agent-mcp] stdio transport error: {error}");
            1
        }
    }
}

fn env_flag(name: &str) -> Option<bool> {
    let raw = std::env::var(name).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}
