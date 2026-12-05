//! Thin blocking Unix-socket client over the length-prefixed JSON framing.

use crate::error::CliError;
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::Value;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub struct Client {
    stream: UnixStream,
}

impl Client {
    pub fn connect(path: &Path, timeout: Duration) -> Result<Self, CliError> {
        let stream = UnixStream::connect(path).map_err(|error| {
            CliError::connection(format!(
                "cannot connect to daemon socket {}: {error}",
                path.display()
            ))
            .with_hint(
                "Start it with \"ba daemon start\" (or drop --socket so the CLI auto-starts one).",
            )
            .with_details(serde_json::json!({ "socket": path.display().to_string() }))
        })?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(Self { stream })
    }

    pub fn call(&mut self, request: &Request, timeout: Duration) -> Result<Response, CliError> {
        let _ = self.stream.set_read_timeout(Some(timeout));
        let _ = self.stream.set_write_timeout(Some(timeout));
        write_frame(&mut self.stream, request).map_err(io_error)?;
        match read_frame::<_, Response>(&mut self.stream) {
            Ok(Some(response)) => Ok(response),
            Ok(None) => Err(
                CliError::connection("daemon closed the socket before responding")
                    .with_hint("It probably crashed; retry, or run \"ba daemon restart\"."),
            ),
            Err(error) => Err(io_error(error)),
        }
    }

    pub fn try_clone(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }
}

fn io_error(error: io::Error) -> CliError {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => CliError::timeout(format!(
            "timed out waiting for the daemon: {error}"
        ))
        .with_hint("Raise --timeout (ms) or check whether a long render is blocking the session."),
        _ => CliError::connection(format!("socket I/O error: {error}")),
    }
}

/// True when something is listening on the socket right now.
#[allow(dead_code)]
pub fn probe(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

/// One short-lived health probe. Returns true only for an ok response.
#[allow(dead_code)]
pub fn ping_once(socket: &Path, token: Option<&str>, timeout: Duration) -> bool {
    let Ok(stream) = UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut client = Client { stream };
    let request = Request {
        id: Some("probe".to_string()),
        cmd: "session.ping".to_string(),
        params: Value::Object(serde_json::Map::new()),
        token: token.map(|value| value.to_string()),
    };
    matches!(client.call(&request, timeout), Ok(response) if response.ok)
}

/// Connect, send one request, read one response, disconnect.
#[allow(dead_code)]
pub fn call_once(
    socket: &Path,
    token: Option<&str>,
    cmd: &str,
    params: Value,
    timeout: Duration,
) -> Result<Response, CliError> {
    let mut client = Client::connect(socket, timeout)?;
    let request = Request {
        id: Some("cli".to_string()),
        cmd: cmd.to_string(),
        params,
        token: token.map(|value| value.to_string()),
    };
    client.call(&request, timeout)
}
