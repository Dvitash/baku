//! Process-level stdio entry point used by 'ba mcp'.

mod pool;

use crate::client::{ClientError, RpcClient, SessionClient, SessionClientOptions};
use crate::jsonrpc::{
    INVALID_REQUEST, PARSE_ERROR, ProtocolError, error_response, valid_request_id,
};
use crate::server::McpServer;
use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

/// Run the MCP server on stdin/stdout until EOF and return a process exit code.
///
/// The session comes from the argument, then BAKU_SESSION. An explicit
/// BAKU_SOCKET attaches to an existing daemon; otherwise a daemon may
/// be started (BAKU_MCP_AUTOSTART=0 disables that). Legacy ba_session_use switches this
/// process to another session, attached or started the same way.
/// `output_schema` lists each tool's outputSchema (see [`McpServer::set_output_schema`]).
pub fn run_mcp_stdio(session_id: &str, output_schema: bool) -> i32 {
    let session = session_name(session_id);
    let debug = env_flag("BAKU_MCP_DEBUG").unwrap_or(false);
    let options = session_client_options(&session);
    let mut server = McpServer::new(Box::new(SessionClient::new(options.clone())));
    server.set_output_schema(output_schema);
    server.routing = Some(options.clone());
    // The task system's tools exist only while config `tasks` is on (read once, at start).
    if let Ok(config) = ba_protocol::BaConfig::load()
        && config.tasks
    {
        let root = ba_supervisor::resolve_runtime_root(options.runtime_dir.as_deref());
        server.enable_tasks(root, config);
    }
    let fixed = options.socket_path.is_some();
    let fixed_session = options.session_id.clone();
    server.enable_session_use(
        &session,
        Box::new(move |name| {
            // A fixed socket names one daemon: a legacy switch must fail clearly rather
            // than resolve another session name to a different daemon.
            if fixed {
                return Box::new(FixedSocket {
                    current: fixed_session.clone(),
                    requested: name.to_string(),
                });
            }
            Box::new(SessionClient::new(SessionClientOptions {
                session_id: name.to_string(),
                ..options.clone()
            }))
        }),
    );

    let result = serve(&mut server, io::stdin().lock(), io::stdout());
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
            eprintln!("[baku-mcp] stdio transport error: {error}");
            1
        }
    }
}

/// Serve newline-delimited JSON-RPC from `input` to `output` until EOF.
///
/// Modern requests are admitted concurrently (see [`pool`]); legacy stays sequential on
/// this thread so its session switches keep their order. Returns the number of
/// non-blank messages handled.
pub(crate) fn serve(
    server: &mut McpServer,
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
) -> io::Result<usize> {
    let mut pool = pool::Pool::start(output);
    // Legacy progress goes out between its call's request and response; modern forks get
    // their own sink in `Pool::admit`.
    server.set_progress_sink(Some(pool.progress_sink()));
    let mut handled = 0usize;
    let mut buffer = Vec::new();
    let mut result = Ok(());
    loop {
        let frame = match pool::read_frame(&mut input, &mut buffer) {
            Ok(frame) => frame,
            Err(error) => {
                result = Err(error);
                break;
            }
        };
        let bytes = match frame {
            pool::Frame::Eof => break,
            pool::Frame::Overlong => {
                pool.write(overlong());
                continue;
            }
            pool::Frame::Data(length) => &buffer[..length],
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        handled += 1;
        let line = match std::str::from_utf8(bytes) {
            Ok(line) => line,
            Err(error) => {
                pool.write(error_response(
                    Value::Null,
                    &ProtocolError::new(PARSE_ERROR, format!("Invalid UTF-8: {error}")),
                ));
                continue;
            }
        };
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(error) => {
                pool.write(error_response(
                    Value::Null,
                    &ProtocolError::new(PARSE_ERROR, format!("Parse error: {error}")),
                ));
                continue;
            }
        };
        // Cancellation never queues: it only stops the matching admitted work, and must
        // be handled even while this reader is busy admitting the next request.
        if let Some(id) = cancellation_id(&message) {
            pool.cancel(id);
            continue;
        }
        let notification = is_notification(&message);
        let identified = message.get("id").is_some();
        // `prepare` validates the envelope and fixes the era; its Err is the response frame
        // to send now, before anything is scheduled.
        match server.prepare(&message) {
            Err(response) => pool.write(response),
            Ok(false) => {
                // Legacy: one era, one ordered connection, one request at a time.
                if let Some(response) = server.handle_message(message) {
                    pool.write(response);
                }
            }
            Ok(true) if notification => {
                // notifications/initialized and friends: no work, no response.
                if let Some(response) = server.handle_message(message) {
                    pool.write(response);
                }
            }
            Ok(true) if !identified => pool.write(error_response(
                Value::Null,
                &ProtocolError::new(INVALID_REQUEST, "Missing JSON-RPC 'id'"),
            )),
            Ok(true) => {
                if let Err(response) = pool.admit(server, message) {
                    pool.write(response);
                }
            }
        }
    }
    // EOF must not hold the process behind a blocked wait: let admitted work finish
    // briefly, then cancel what is left.
    pool.drain(pool::EOF_GRACE);
    pool.shutdown();
    server.set_progress_sink(None);
    result.map(|()| handled)
}

fn overlong() -> Value {
    error_response(
        Value::Null,
        &ProtocolError::new(
            PARSE_ERROR,
            format!("JSON-RPC message exceeds {} bytes", pool::MAX_FRAME_BYTES),
        ),
    )
}

/// `notifications/cancelled` names the request to stop in `params.requestId`.
fn cancellation_id(message: &Value) -> Option<&Value> {
    if message.get("method").and_then(Value::as_str) != Some("notifications/cancelled") {
        return None;
    }
    message
        .get("params")
        .and_then(|params| params.get("requestId"))
        .filter(|id| valid_request_id(id))
}

/// A notification is an id-less message; only those run on the reader itself.
fn is_notification(message: &Value) -> bool {
    message.get("id").is_none()
        && message
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|method| method.starts_with("notifications/"))
}

/// The legacy `ba_session_use` target when BAKU_SOCKET fixed this process: a fixed
/// socket serves one session, so a switch must fail clearly instead of redirecting.
struct FixedSocket {
    current: String,
    requested: String,
}

impl RpcClient for FixedSocket {
    fn call(&mut self, _command: &str, _params: Value) -> Result<Value, ClientError> {
        Err(ClientError::new(
            "INVALID_STATE",
            format!(
                "this MCP process is attached to the fixed socket of session '{}'; ba_session_use cannot switch to '{}'",
                self.current, self.requested
            ),
        )
        .with_hint("Start 'ba mcp' without BAKU_SOCKET to drive named sessions."))
    }

    fn is_open(&self) -> bool {
        false
    }
}

/// The session from the argument, then BAKU_SESSION, then "default".
pub(crate) fn session_name(session_id: &str) -> String {
    if session_id.trim().is_empty() {
        std::env::var("BAKU_SESSION").unwrap_or_else(|_| "default".to_string())
    } else {
        session_id.to_string()
    }
}

/// Daemon client options from the BAKU_* environment, shared by the
/// stdio transport.
///
/// A fixed BAKU_SOCKET is this process's only daemon: it gets its BAKU_TOKEN, and no
/// later step re-reads BAKU_SOCKET/BAKU_TOKEN (clearing `socket_path` must not fall
/// back to the environment one).
pub(crate) fn session_client_options(session: &str) -> SessionClientOptions {
    let runtime_dir = std::env::var_os("BAKU_RUNTIME_DIR").map(PathBuf::from);
    let socket_path = std::env::var_os("BAKU_SOCKET").map(PathBuf::from);
    let fixed = socket_path.is_some();
    let token = std::env::var_os("BAKU_TOKEN")
        .filter(|_| fixed)
        .map(|value| value.to_string_lossy().into_owned());
    let autostart = env_flag("BAKU_MCP_AUTOSTART").unwrap_or(!fixed);

    SessionClientOptions {
        session_id: session.to_string(),
        runtime_dir,
        socket_path,
        token,
        autostart,
        respect_env: !fixed,
        ..SessionClientOptions::default()
    }
}

pub(crate) fn env_flag(name: &str) -> Option<bool> {
    let raw = std::env::var(name).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}
