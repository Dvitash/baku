//! Pure-Rust stdio MCP JSON-RPC 2.0 server.

use crate::client::{ClientError, RpcClient};
use crate::image::image_content;
use crate::jsonrpc::{
    INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, ProtocolError, error_response, response_id,
    result_response, valid_request_id,
};
use crate::tools::{DESCRIBE_TOOL, MAX_TOOL_NAME_LEN, ToolIndex, describe_value};
use ba_spec::{CommandSpec, SpecRegistry};
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, Write};

pub const SERVER_NAME: &str = "blender-agent";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Latest initialize-handshake revision (2025-11-25). Newer stateless MCP
/// revisions are out of scope for this package; older handshake revisions are
/// negotiated down when a client asks for them.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

pub const MCP_INSTRUCTIONS: &str = "blender-agent exposes one tool per blender-agent command \
(title = command name). Every tool returns a JSON document in a text content block; commands \
that render attach an inline PNG image content block as well. Tool schemas are compact: call \
ba_describe {\"command\": \"<name>\"} for a command's full parameter text, examples, side \
effects and cost. Any tool except job_* also accepts background: true (plus priority, job_name) \
to run as a job; follow with job_wait or job_status. Prefer scene_inspect before mutating and \
snapshot_save before risky edits.";

const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

/// Receives `notifications/progress` messages while a tools/call runs.
pub type ProgressSink = Box<dyn FnMut(Value) + Send>;

pub struct McpServer {
    client: Box<dyn RpcClient>,
    tools: ToolIndex,
    initialized: bool,
    protocol_version: String,
    instructions: String,
    progress: Option<ProgressSink>,
}

impl McpServer {
    /// Build a server over the global ba-spec registry.
    pub fn new(client: Box<dyn RpcClient>) -> Self {
        Self::try_new(client, SpecRegistry::load_all())
            .expect("ba-spec registry contains duplicate or invalid MCP tool names")
    }

    pub fn try_new(client: Box<dyn RpcClient>, registry: SpecRegistry) -> Result<Self, String> {
        let tools = ToolIndex::from_registry(&registry)?;
        Ok(Self::with_index(client, tools))
    }

    pub fn with_specs(client: Box<dyn RpcClient>, specs: Vec<CommandSpec>) -> Result<Self, String> {
        let tools = ToolIndex::from_specs(&specs)?;
        Ok(Self::with_index(client, tools))
    }

    fn with_index(client: Box<dyn RpcClient>, tools: ToolIndex) -> Self {
        Self {
            client,
            tools,
            initialized: false,
            protocol_version: DEFAULT_PROTOCOL_VERSION.to_string(),
            instructions: MCP_INSTRUCTIONS.to_string(),
            progress: None,
        }
    }

    /// Route daemon progress of tools/call requests that carry
    /// `_meta.progressToken` to `sink` as `notifications/progress`. Transports
    /// without a sink (stdio) drop progress and answer with the final result.
    pub fn set_progress_sink(&mut self, sink: Option<ProgressSink>) {
        self.progress = sink;
    }

    pub fn set_instructions(&mut self, instructions: impl Into<String>) {
        self.instructions = instructions.into();
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    pub fn tool_index(&self) -> &ToolIndex {
        &self.tools
    }

    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn close(&mut self) {
        self.client.close();
    }

    /// Handle one decoded JSON-RPC message. Returns None for notifications.
    pub fn handle_message(&mut self, message: Value) -> Option<Value> {
        match message {
            Value::Array(items) => {
                if items.is_empty() {
                    return Some(error_response(
                        Value::Null,
                        &ProtocolError::new(INVALID_REQUEST, "empty JSON-RPC batch"),
                    ));
                }
                // JSON-RPC 2.0 §6: batch elements are single requests, never
                // batches, so a nested array is just an invalid element and
                // gets its own Invalid Request response object.
                let mut responses = Vec::new();
                for item in items {
                    if let Some(response) = self.handle_single(item) {
                        responses.push(response);
                    }
                }
                if responses.is_empty() {
                    None
                } else {
                    Some(Value::Array(responses))
                }
            }
            other => self.handle_single(other),
        }
    }

    /// Handle one non-batch JSON-RPC message.
    fn handle_single(&mut self, message: Value) -> Option<Value> {
        match message {
            Value::Object(object) => self.handle_object(object),
            _ => Some(error_response(
                Value::Null,
                &ProtocolError::new(INVALID_REQUEST, "JSON-RPC message must be an object"),
            )),
        }
    }

    /// Parse one newline-delimited frame and handle it.
    pub fn handle_line(&mut self, line: &str) -> Option<Value> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(message) => self.handle_message(message),
            Err(error) => Some(error_response(
                Value::Null,
                &ProtocolError::new(PARSE_ERROR, format!("Parse error: {error}")),
            )),
        }
    }

    /// Serve newline-delimited JSON-RPC until EOF. Returns the number of input
    /// lines handled. Never writes diagnostics to the output stream.
    pub fn serve<R: BufRead, W: Write>(
        &mut self,
        mut input: R,
        output: &mut W,
        max_messages: Option<usize>,
    ) -> io::Result<usize> {
        let mut handled = 0usize;
        let mut buffer = Vec::new();
        loop {
            if let Some(limit) = max_messages
                && handled >= limit
            {
                break;
            }
            buffer.clear();
            let read = input.read_until(b'\n', &mut buffer)?;
            if read == 0 {
                break;
            }
            handled += 1;

            if buffer.len() > MAX_MESSAGE_BYTES {
                let response = error_response(
                    Value::Null,
                    &ProtocolError::new(
                        PARSE_ERROR,
                        format!("JSON-RPC message exceeds {MAX_MESSAGE_BYTES} bytes"),
                    ),
                );
                write_response(output, &response)?;
                continue;
            }

            let response = match std::str::from_utf8(&buffer) {
                Ok(line) => self.handle_line(line),
                Err(error) => Some(error_response(
                    Value::Null,
                    &ProtocolError::new(PARSE_ERROR, format!("Invalid UTF-8: {error}")),
                )),
            };
            if let Some(response) = response {
                write_response(output, &response)?;
            }
        }
        Ok(handled)
    }

    fn handle_object(&mut self, object: Map<String, Value>) -> Option<Value> {
        let id = match object.get("id") {
            None => None,
            Some(value) if valid_request_id(value) => Some(value.clone()),
            Some(_) => {
                return Some(error_response(
                    Value::Null,
                    &ProtocolError::new(
                        INVALID_REQUEST,
                        "JSON-RPC 'id' must be a string or number",
                    ),
                ));
            }
        };
        let error_id = response_id(&object);

        if let Some(version) = object.get("jsonrpc")
            && version.as_str() != Some("2.0")
        {
            return Some(error_response(
                error_id,
                &ProtocolError::new(INVALID_REQUEST, "Unsupported JSON-RPC version"),
            ));
        }

        let method = match object.get("method") {
            Some(Value::String(method)) if !method.is_empty() => method.clone(),
            _ => {
                return Some(error_response(
                    error_id,
                    &ProtocolError::new(INVALID_REQUEST, "Missing or invalid 'method'"),
                ));
            }
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);

        let Some(id) = id else {
            self.handle_notification(&method);
            return None;
        };

        match self.dispatch(&method, params) {
            Ok(result) => Some(result_response(id, result)),
            Err(error) => Some(error_response(id, &error)),
        }
    }

    fn handle_notification(&mut self, method: &str) {
        if method == "notifications/initialized" {
            self.initialized = true;
        }
    }

    fn dispatch(&mut self, method: &str, params: Value) -> Result<Value, ProtocolError> {
        match method {
            "initialize" => self.initialize(params),
            "notifications/initialized" => {
                self.initialized = true;
                Ok(json!({}))
            }
            "notifications/cancelled" => Ok(json!({})),
            "ping" => Ok(json!({})),
            "tools/list" => self.list_tools(params),
            "tools/call" => self.call_tool(params),
            _ => Err(ProtocolError::new(
                METHOD_NOT_FOUND,
                format!("Method not found: {method}"),
            )),
        }
    }

    fn initialize(&mut self, params: Value) -> Result<Value, ProtocolError> {
        let object = optional_object(params, "initialize params")?;
        let requested = match object.get("protocolVersion") {
            None | Some(Value::Null) => None,
            Some(Value::String(version)) => Some(version.as_str()),
            Some(_) => {
                return Err(ProtocolError::invalid_params(
                    "'protocolVersion' must be a string",
                ));
            }
        };
        let version = requested
            .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
            .unwrap_or(DEFAULT_PROTOCOL_VERSION)
            .to_string();
        self.protocol_version = version.clone();
        self.initialized = true;
        Ok(json!({
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            "instructions": self.instructions,
        }))
    }

    fn list_tools(&mut self, params: Value) -> Result<Value, ProtocolError> {
        let object = optional_object(params, "tools/list params")?;
        if let Some(cursor) = object.get("cursor")
            && !cursor.is_null()
            && !cursor.is_string()
        {
            return Err(ProtocolError::invalid_params("'cursor' must be a string"));
        }
        Ok(json!({"tools": self.tools.definitions()}))
    }

    fn call_tool(&mut self, params: Value) -> Result<Value, ProtocolError> {
        let object = match params {
            Value::Object(object) => object,
            _ => {
                return Err(ProtocolError::invalid_params(
                    "'params' must be an object with 'name' and optional 'arguments'",
                ));
            }
        };

        let name = match object.get("name") {
            Some(Value::String(name)) if !name.is_empty() => name.as_str(),
            Some(Value::String(_)) => {
                return Err(ProtocolError::invalid_params("'name' must not be empty"));
            }
            _ => {
                return Err(ProtocolError::invalid_params(
                    "'name' must be a non-empty string",
                ));
            }
        };
        if name.len() > MAX_TOOL_NAME_LEN {
            return Err(ProtocolError::invalid_params(format!(
                "tool name is longer than {MAX_TOOL_NAME_LEN} bytes"
            )));
        }

        if name == DESCRIBE_TOOL {
            return Ok(self.describe(object.get("arguments")));
        }
        let entry = self.tools.resolve(name).ok_or_else(|| {
            ProtocolError::invalid_params(format!("Unknown tool: {name}"))
                .with_data(json!({"name": name}))
        })?;
        let spec = entry.spec.clone();

        let arguments = match object.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(Value::Object(arguments)) => Value::Object(arguments.clone()),
            Some(_) => {
                return Err(ProtocolError::invalid_params(
                    "'arguments' must be an object",
                ));
            }
        };

        let progress_token = object
            .get("_meta")
            .and_then(|meta| meta.get("progressToken"))
            .filter(|token| valid_request_id(token))
            .cloned();
        let outcome = match (progress_token, self.progress.as_mut()) {
            (Some(token), Some(sink)) => {
                let mut sequence = 0u64;
                self.client
                    .call_streaming(&spec.name, arguments, &mut |event| {
                        sequence += 1;
                        sink(progress_notification(&token, sequence, &event));
                    })
            }
            _ => self.client.call(&spec.name, arguments),
        };
        match outcome {
            Ok(result) => Ok(tool_result(&spec, &result)),
            Err(error) => Ok(tool_error_result(&error, Some(&spec.name))),
        }
    }

    /// Answer [`DESCRIBE_TOOL`] from the registry, without the daemon.
    fn describe(&self, arguments: Option<&Value>) -> Value {
        let command = arguments
            .and_then(|arguments| arguments.get("command"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        match self.tools.resolve(command) {
            Some(entry) => {
                let text = serde_json::to_string(&describe_value(&entry.spec))
                    .unwrap_or_else(|_| "null".to_string());
                json!({"content": [{"type": "text", "text": text}], "isError": false})
            }
            None => {
                let prefix = command.split(['.', '_']).next().unwrap_or_default();
                let suggestions: Vec<&str> = self
                    .tools
                    .entries()
                    .iter()
                    .filter(|entry| !prefix.is_empty() && entry.spec.name.starts_with(prefix))
                    .map(|entry| entry.spec.name.as_str())
                    .collect();
                let error = ClientError::new(
                    "UNKNOWN_COMMAND",
                    format!("Unknown command '{command}'"),
                )
                .with_hint(
                    "Pass a command or tool name from tools/list, e.g. {\"command\": \"render.frame\"}.",
                )
                .with_details(json!({"command": command, "suggestions": suggestions}));
                tool_error_result(&error, None)
            }
        }
    }
}

/// `progress` is the event's sequence number, which the spec requires to
/// increase; the daemon's ProgressEvent travels verbatim as `message`.
fn progress_notification(token: &Value, sequence: u64, event: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "progressToken": token,
            "progress": sequence,
            "message": serde_json::to_string(event).unwrap_or_default(),
        },
    })
}

fn optional_object(params: Value, label: &str) -> Result<Map<String, Value>, ProtocolError> {
    match params {
        Value::Null => Ok(Map::new()),
        Value::Object(object) => Ok(object),
        _ => Err(ProtocolError::invalid_params(format!(
            "{label} must be an object"
        ))),
    }
}

fn tool_result(spec: &CommandSpec, result: &Value) -> Value {
    let text = serde_json::to_string(result).unwrap_or_else(|_| "null".to_string());
    let mut content = vec![json!({"type": "text", "text": text})];
    if spec.returns_image
        && let Some(image) = image_content(result)
    {
        content.push(image);
    }
    json!({"content": content, "isError": false})
}

/// `command` is the called command; a validation error then points at
/// [`DESCRIBE_TOOL`] for the full schema the compact inputSchema leaves out.
fn tool_error_result(error: &ClientError, command: Option<&str>) -> Value {
    let mut nested = json!({
        "code": error.code,
        "message": error.message,
    });
    if let Some(hint) = &error.fix_hint {
        nested["fix_hint"] = json!(hint);
    }
    if let Some(details) = &error.details {
        nested["details"] = details.clone();
    }

    let mut payload = json!({
        "ok": false,
        "code": error.code,
        "message": error.message,
        "error": nested,
    });
    if let Some(hint) = &error.fix_hint {
        payload["fix_hint"] = json!(hint);
    }
    if let Some(details) = &error.details {
        payload["details"] = details.clone();
    }
    if let Some(command) = command
        && error.code == "VALIDATION_ERROR"
    {
        payload["describe"] = json!(format!(
            "Call {DESCRIBE_TOOL} {{\"command\": \"{command}\"}} for the full parameter schema."
        ));
    }

    let text = serde_json::to_string(&payload).unwrap_or_else(|_| {
        format!(
            "{{\"ok\":false,\"code\":\"{}\",\"message\":\"{}\"}}",
            error.code, error.message
        )
    });
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": true,
    })
}

fn write_response<W: Write>(output: &mut W, response: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *output, response).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot serialize response: {error}"),
        )
    })?;
    output.write_all(b"\n")?;
    output.flush()
}
