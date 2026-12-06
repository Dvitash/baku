//! RS-17 acceptance tests for the pure-Rust MCP stdio server.
//!
//! These tests never initialize Blender and never leave a process behind: the
//! command transport is injected, except for one UnixStream::pair framing test
//! and one lazy-client test that points at a missing socket with autostart off.
//!
//! GPU policy: no test here starts a daemon, initializes a GPU backend, or
//! renders. ImageContent tests use the pre-made 1x1 PNG fixture below. Any
//! future test that needs a real render MUST be #[ignore = "needs GPU; run
//! after training"] so the RTX 5090 stays free for model training.

use ba_mcp::client::{
    BlenderClient, ClientError, RpcClient, SessionClient, SessionClientOptions,
    resolve_session_target,
};
use ba_mcp::{McpServer, SERVER_NAME, SERVER_VERSION, tool_count};
use ba_protocol::error::{ErrorBody, ErrorCode};
use ba_protocol::{Request, Response, read_frame, write_frame};
use ba_spec::{CommandExample, CommandPlane, CommandSpec, SpecRegistry};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn png_bytes() -> Vec<u8> {
    STANDARD.decode(PNG_B64).unwrap()
}

fn temp_dir(tag: &str) -> PathBuf {
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("ba-mcp-rs17-{tag}-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_spec(name: &str, returns_image: bool, mutating: bool) -> CommandSpec {
    CommandSpec {
        name: name.to_string(),
        category: "test".to_string(),
        summary: format!("Summary for {name}."),
        description: format!("Long description for {name}."),
        when_to_use: format!("Use {name} in tests."),
        side_effects: "None in tests.".to_string(),
        cost_hint: "< 1 ms".to_string(),
        params_schema: json!({
            "type": "object",
            "properties": {"frame": {"type": "integer"}},
            "additionalProperties": false
        }),
        result_schema: json!({"type": "object"}),
        examples: vec![CommandExample {
            params: json!({}),
            note: "Test call".to_string(),
        }],
        mutating,
        returns_image,
        plane: CommandPlane::Scene,
    }
}

#[derive(Clone)]
struct FakeClient {
    shared: Arc<Mutex<FakeState>>,
}

struct FakeState {
    calls: Vec<(String, Value)>,
    result: Result<Value, ClientError>,
}

impl FakeClient {
    fn ok(result: Value) -> Self {
        Self {
            shared: Arc::new(Mutex::new(FakeState {
                calls: Vec::new(),
                result: Ok(result),
            })),
        }
    }

    fn err(error: ClientError) -> Self {
        Self {
            shared: Arc::new(Mutex::new(FakeState {
                calls: Vec::new(),
                result: Err(error),
            })),
        }
    }

    fn set_result(&self, result: Value) {
        self.shared.lock().unwrap().result = Ok(result);
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.shared.lock().unwrap().calls.clone()
    }
}

impl RpcClient for FakeClient {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ClientError> {
        let mut state = self.shared.lock().unwrap();
        state.calls.push((cmd.to_string(), params));
        state.result.clone()
    }
}

fn server(client: FakeClient, specs: Vec<CommandSpec>) -> McpServer {
    McpServer::with_specs(Box::new(client), specs).unwrap()
}

fn roundtrip(server: &mut McpServer, messages: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for message in messages {
        input.push_str(&message.to_string());
        input.push('\n');
    }
    serve_text(server, &input)
}

fn serve_text(server: &mut McpServer, input: &str) -> Vec<Value> {
    let mut output = Vec::new();
    server
        .serve(Cursor::new(input.as_bytes().to_vec()), &mut output, None)
        .unwrap();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn text_payload(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    serde_json::from_str(text).unwrap()
}

fn initialize_message(version: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": {"name": "rs17-tests", "version": "0.0.1"}
        }
    })
}

#[test]
fn initialize_ping_and_protocol_negotiation() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = server(fake.clone(), vec![test_spec("session.ping", false, false)]);

    let responses = roundtrip(
        &mut mcp,
        &[
            initialize_message("2025-11-25"),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": "ping-1", "method": "ping"}),
        ],
    );

    assert_eq!(responses.len(), 2, "notifications must not get a response");
    assert_eq!(responses[0]["jsonrpc"], "2.0");
    assert_eq!(responses[0]["id"], 1);
    let init = &responses[0]["result"];
    assert_eq!(init["protocolVersion"], "2025-11-25");
    assert!(init["capabilities"]["tools"].is_object());
    assert_eq!(init["serverInfo"]["name"], SERVER_NAME);
    assert_eq!(init["serverInfo"]["version"], SERVER_VERSION);
    assert!(
        init["instructions"]
            .as_str()
            .unwrap()
            .contains("blender-agent")
    );
    assert_eq!(
        responses[1],
        json!({"jsonrpc": "2.0", "id": "ping-1", "result": {}})
    );
    assert!(mcp.is_initialized());
    assert_eq!(mcp.protocol_version(), "2025-11-25");

    let mut negotiated = server(
        FakeClient::ok(json!({})),
        vec![test_spec("session.ping", false, false)],
    );
    let old = roundtrip(&mut negotiated, &[initialize_message("2024-11-05")]);
    assert_eq!(old[0]["result"]["protocolVersion"], "2024-11-05");

    let mut fallback = server(
        FakeClient::ok(json!({})),
        vec![test_spec("session.ping", false, false)],
    );
    let unknown = roundtrip(&mut fallback, &[initialize_message("1999-01-01")]);
    assert_eq!(
        unknown[0]["result"]["protocolVersion"],
        ba_mcp::DEFAULT_PROTOCOL_VERSION
    );
}

#[test]
fn tools_list_is_generated_verbatim_from_registry() {
    let registry = SpecRegistry::load_all();
    let specs: Vec<CommandSpec> = registry.all().into_iter().cloned().collect();
    assert_eq!(tool_count(), specs.len());
    let by_mcp: BTreeMap<String, CommandSpec> = specs
        .iter()
        .map(|spec| (spec.mcp_tool_name(), spec.clone()))
        .collect();

    let fake = FakeClient::ok(json!({}));
    let mut mcp = McpServer::try_new(Box::new(fake), registry).unwrap();
    let responses = roundtrip(
        &mut mcp,
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    assert_eq!(responses.len(), 1);
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), specs.len());
    assert!(
        !tools.is_empty(),
        "the registry always exposes session.* commands"
    );

    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "tools/list must be deterministic");
    let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "tool names must be unique");
    assert!(unique.contains("session_ping"));

    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(name.len() <= 128);
        assert!(
            name.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        );
        let spec = by_mcp.get(name).expect("tool maps back to a spec");
        assert_eq!(tool["title"], spec.summary);
        assert_eq!(
            tool["description"],
            format!("{}\n\n{}", spec.summary, spec.description)
        );
        assert_eq!(tool["inputSchema"], spec.params_schema);
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["annotations"]["readOnlyHint"], !spec.mutating);
        assert_eq!(tool["annotations"]["title"], spec.summary);
        assert_eq!(tool["annotations"]["openWorldHint"], false);
        assert_eq!(tool["_meta"]["blender-agent/command"], spec.name);
        assert_eq!(tool["_meta"]["blender-agent/category"], spec.category);
        assert_eq!(tool["_meta"]["blender-agent/when_to_use"], spec.when_to_use);
        assert_eq!(
            tool["_meta"]["blender-agent/side_effects"],
            spec.side_effects
        );
        assert_eq!(tool["_meta"]["blender-agent/cost_hint"], spec.cost_hint);
        assert_eq!(tool["_meta"]["blender-agent/mutating"], spec.mutating);
        assert_eq!(
            tool["_meta"]["blender-agent/returns_image"],
            spec.returns_image
        );
    }
}

#[test]
fn input_schemas_carry_job_options_and_background_calls_pass_through() {
    let fake = FakeClient::ok(json!({"job_id": "job-000001", "state": "queued"}));
    let mut mcp = McpServer::try_new(Box::new(fake.clone()), SpecRegistry::load_all()).unwrap();
    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "render_sequence", "arguments": {"background": true, "priority": "high", "job_name": "seq"}}}),
        ],
    );
    let tools = responses[0]["result"]["tools"].as_array().unwrap();
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let props = &tool["inputSchema"]["properties"];
        let expected = !name.starts_with("job_");
        for key in ba_spec::job_options::JOB_OPTION_KEYS {
            assert_eq!(props[key].is_object(), expected, "{name}.{key}");
        }
    }
    assert_eq!(text_payload(&responses[1])["job_id"], "job-000001");
    assert_eq!(
        fake.calls(),
        vec![(
            "render.sequence".to_string(),
            json!({"background": true, "priority": "high", "job_name": "seq"})
        )]
    );
}

#[test]
fn tools_call_routes_underscored_and_dotted_names() {
    let fake = FakeClient::ok(json!({"pong": true, "blender_version": "5.3.0"}));
    let mut mcp = server(fake.clone(), vec![test_spec("session.ping", false, false)]);

    let responses = roundtrip(
        &mut mcp,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {"name": "session_ping", "arguments": {}}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {"name": "session.ping"}
            }),
        ],
    );

    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["result"]["isError"], false);
    assert_eq!(responses[1]["result"]["isError"], false);
    assert_eq!(text_payload(&responses[0])["pong"], true);
    assert_eq!(text_payload(&responses[1])["blender_version"], "5.3.0");
    assert_eq!(
        fake.calls(),
        vec![
            ("session.ping".to_string(), json!({})),
            ("session.ping".to_string(), json!({})),
        ]
    );
}

#[test]
fn image_commands_attach_inline_base64_png() {
    let dir = temp_dir("image");
    let png_path = dir.join("preview.png");
    std::fs::write(&png_path, png_bytes()).unwrap();

    let path_result = json!({"path": png_path.to_string_lossy(), "frame": 1});
    let fake = FakeClient::ok(path_result.clone());
    let mut mcp = server(fake, vec![test_spec("render.preview", true, true)]);
    let response = roundtrip(
        &mut mcp,
        &[json!({
            "jsonrpc": "2.0",
            "id": 30,
            "method": "tools/call",
            "params": {"name": "render_preview", "arguments": {"frame": 1}}
        })],
    );
    let result = &response[0]["result"];
    assert_eq!(result["isError"], false);
    assert_eq!(result["content"].as_array().unwrap().len(), 2);
    assert_eq!(result["content"][0]["type"], "text");
    assert_eq!(
        serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        path_result
    );
    let image = &result["content"][1];
    assert_eq!(image["type"], "image");
    assert_eq!(image["mimeType"], "image/png");
    assert_eq!(
        STANDARD.decode(image["data"].as_str().unwrap()).unwrap(),
        png_bytes()
    );

    let fake = FakeClient::ok(json!({"thumbnail_base64": PNG_B64}));
    let mut mcp = server(fake, vec![test_spec("render.preview", true, true)]);
    let response = roundtrip(
        &mut mcp,
        &[json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "tools/call",
            "params": {"name": "render_preview", "arguments": {}}
        })],
    );
    assert_eq!(response[0]["result"]["content"][1]["mimeType"], "image/png");
    assert_eq!(
        STANDARD
            .decode(
                response[0]["result"]["content"][1]["data"]
                    .as_str()
                    .unwrap()
            )
            .unwrap(),
        png_bytes()
    );

    let data_url = format!("data:image/png;base64,{PNG_B64}");
    let fake = FakeClient::ok(json!({"thumbnail": data_url}));
    let mut mcp = server(fake, vec![test_spec("render.preview", true, true)]);
    let response = roundtrip(
        &mut mcp,
        &[json!({
            "jsonrpc": "2.0",
            "id": 33,
            "method": "tools/call",
            "params": {"name": "render_preview", "arguments": {}}
        })],
    );
    assert_eq!(response[0]["result"]["content"][1]["mimeType"], "image/png");

    let text_path = dir.join("not-image.png");
    std::fs::write(&text_path, b"not a png").unwrap();

    for (result, returns_image) in [
        (
            json!({"path": dir.join("missing.png").to_string_lossy()}),
            true,
        ),
        (json!({"path": text_path.to_string_lossy()}), true),
        (json!({"path": png_path.to_string_lossy()}), false),
    ] {
        let fake = FakeClient::ok(result);
        let mut mcp = server(fake, vec![test_spec("render.preview", returns_image, true)]);
        let response = roundtrip(
            &mut mcp,
            &[json!({
                "jsonrpc": "2.0",
                "id": 32,
                "method": "tools/call",
                "params": {"name": "render_preview", "arguments": {}}
            })],
        );
        let content = response[0]["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "no image block should be attached");
        assert_eq!(content[0]["type"], "text");
    }

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn tool_errors_are_iserror_with_hint_and_server_survives() {
    let error = ClientError::new("VALIDATION_ERROR", "width must be an integer")
        .with_hint("Pass an integer width such as 320.")
        .with_details(json!({"field": "width"}));
    let fake = FakeClient::err(error.clone());
    let mut mcp = server(fake.clone(), vec![test_spec("session.reset", false, true)]);

    let responses = roundtrip(
        &mut mcp,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 40,
                "method": "tools/call",
                "params": {"name": "session_reset", "arguments": {"width": "bad"}}
            }),
            json!({"jsonrpc": "2.0", "id": 41, "method": "ping"}),
        ],
    );

    let result = &responses[0]["result"];
    assert_eq!(result["isError"], true);
    assert_eq!(result["content"].as_array().unwrap().len(), 1);
    let payload = text_payload(&responses[0]);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["code"], "VALIDATION_ERROR");
    assert_eq!(payload["fix_hint"], "Pass an integer width such as 320.");
    assert_eq!(payload["details"]["field"], "width");
    assert_eq!(payload["error"]["code"], "VALIDATION_ERROR");
    assert_eq!(
        payload["error"]["fix_hint"],
        "Pass an integer width such as 320."
    );
    assert_eq!(payload["error"]["details"]["field"], "width");

    fake.set_result(json!({"pong": true}));
    assert_eq!(
        responses[1],
        json!({"jsonrpc": "2.0", "id": 41, "result": {}})
    );
    assert_eq!(fake.calls().len(), 1);
}

#[test]
fn protocol_faults_return_jsonrpc_errors() {
    let fake = FakeClient::ok(json!({"pong": true}));
    let mut mcp = server(fake, vec![test_spec("session.ping", false, false)]);

    let responses = roundtrip(
        &mut mcp,
        &[
            json!({"jsonrpc": "2.0", "id": 50, "method": "resources/list"}),
            json!({"jsonrpc": "2.0", "id": 51, "method": "tools/call", "params": {}}),
            json!({
                "jsonrpc": "2.0",
                "id": 52,
                "method": "tools/call",
                "params": {"name": "no_such_tool", "arguments": {}}
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 53,
                "method": "tools/call",
                "params": {"name": "session_ping", "arguments": "wrong"}
            }),
            json!({"jsonrpc": "2.0", "id": 54, "method": "tools/list", "params": {"cursor": 5}}),
            json!({"jsonrpc": "2.0", "id": 55, "method": "initialize", "params": "bad"}),
            json!({"jsonrpc": "1.0", "id": 56, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 57}),
            json!({"jsonrpc": "2.0", "id": 58, "method": "ping"}),
        ],
    );

    let codes: Vec<i64> = responses[..9]
        .iter()
        .map(|response| response["error"]["code"].as_i64().unwrap())
        .collect();
    assert_eq!(
        codes,
        vec![
            -32601, -32602, -32602, -32602, -32602, -32602, -32600, -32600, -32600
        ]
    );
    assert_eq!(responses[0]["id"], 50);
    assert_eq!(responses[2]["error"]["data"]["name"], "no_such_tool");
    assert_eq!(responses[6]["id"], 56);
    assert_eq!(responses[7]["id"], Value::Null);
    assert_eq!(responses[8]["id"], 57);
    assert_eq!(
        responses[9],
        json!({"jsonrpc": "2.0", "id": 58, "result": {}})
    );

    let parsed = serve_text(&mut mcp, "{this is not json\n");
    assert_eq!(parsed[0]["error"]["code"], -32700);
    assert_eq!(parsed[0]["id"], Value::Null);

    let invalid = serve_text(&mut mcp, "42\n");
    assert_eq!(invalid[0]["error"]["code"], -32600);

    let batched = roundtrip(
        &mut mcp,
        &[json!([
            {"jsonrpc": "2.0", "id": 60, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"}
        ])],
    );
    assert_eq!(batched.len(), 1);
    assert_eq!(
        batched[0],
        json!([{"jsonrpc": "2.0", "id": 60, "result": {}}])
    );

    let empty = roundtrip(&mut mcp, &[json!([])]);
    assert_eq!(empty[0]["error"]["code"], -32600);
}

#[test]
fn nested_batch_elements_are_invalid_requests_not_batches() {
    let fake = FakeClient::ok(json!(null));
    let mut mcp = server(fake, vec![test_spec("session.ping", false, false)]);

    // JSON-RPC 2.0 §6: a batch element that is not a Request object gets its
    // own Invalid Request response object, so [[null]] is one response object
    // inside the batch array, not a nested array.
    let nested = roundtrip(&mut mcp, &[json!([[null]])]);
    assert_eq!(
        nested[0],
        json!([{
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32600,
                "message": "JSON-RPC message must be an object"
            }
        }])
    );
    assert!(nested[0].as_array().unwrap()[0].is_object());

    let nested_empty = roundtrip(&mut mcp, &[json!([[]])]);
    assert_eq!(
        nested_empty[0],
        json!([{
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32600,
                "message": "JSON-RPC message must be an object"
            }
        }])
    );

    // A nested array next to a valid request keeps the valid answer and adds
    // one Invalid Request object for the bad element.
    let mixed = roundtrip(
        &mut mcp,
        &[json!([[1, 2], {"jsonrpc": "2.0", "id": 70, "method": "ping"}])],
    );
    assert_eq!(
        mixed[0],
        json!([
            {
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": -32600,
                    "message": "JSON-RPC message must be an object"
                }
            },
            {"jsonrpc": "2.0", "id": 70, "result": {}}
        ])
    );
}

#[test]
fn serve_skips_blank_lines_and_handles_eof() {
    let fake = FakeClient::ok(json!({}));
    let mut mcp = server(fake, vec![test_spec("session.ping", false, false)]);
    let input = "\n\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n";
    let responses = serve_text(&mut mcp, input);
    assert_eq!(
        responses,
        vec![json!({"jsonrpc": "2.0", "id": 1, "result": {}})]
    );

    let mut output = Vec::new();
    let handled = mcp
        .serve(Cursor::new(Vec::<u8>::new()), &mut output, None)
        .unwrap();
    assert_eq!(handled, 0);
    assert!(output.is_empty());
}

#[test]
fn blender_client_frames_requests_and_maps_errors() {
    let (client_stream, server_stream) = UnixStream::pair().unwrap();
    let handle = std::thread::spawn(move || {
        let mut stream = server_stream;
        let request: Request = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(request.cmd, "session.ping");
        assert_eq!(request.params, json!({}));
        assert_eq!(request.token.as_deref(), Some("tok"));
        write_frame(
            &mut stream,
            &Response::ok(request.id, json!({"pong": true}), 0.42),
        )
        .unwrap();

        let request: Request = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(request.cmd, "session.reset");
        let body = ErrorBody {
            code: ErrorCode::ValidationError,
            message: "width must be an integer".to_string(),
            fix_hint: Some("Pass an integer width.".to_string()),
            details: Some(json!({"field": "width"})),
        };
        write_frame(&mut stream, &Response::err(request.id, body, 0.1)).unwrap();
    });

    let mut client = BlenderClient::from_stream(
        "/tmp/fake-daemon.sock",
        client_stream,
        Some("tok".to_string()),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        client.call("session.ping", json!({})).unwrap()["pong"],
        true
    );

    let error = client
        .call("session.reset", json!({"width": "bad"}))
        .unwrap_err();
    assert_eq!(error.code, "VALIDATION_ERROR");
    assert_eq!(error.message, "width must be an integer");
    assert_eq!(error.fix_hint.as_deref(), Some("Pass an integer width."));
    assert_eq!(error.details.as_ref().unwrap()["field"], "width");
    handle.join().unwrap();
}

#[test]
fn session_target_reads_supervisor_record() {
    let root = temp_dir("record");
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let socket = root.join("sockets").join("unit.sock");
    let record = json!({
        "session_id": "unit",
        "pid": std::process::id(),
        "socket_path": socket,
        "token": "secret-token",
        "started_at": 1.0,
        "log_file": root.join("logs").join("unit.log"),
        "last_snapshot_path": null
    });
    std::fs::write(sessions.join("unit.json"), record.to_string()).unwrap();

    let options = SessionClientOptions {
        session_id: "unit".to_string(),
        runtime_dir: Some(root.clone()),
        respect_env: false,
        ..SessionClientOptions::default()
    };
    let target = resolve_session_target(&options, &root).unwrap();
    assert_eq!(target.session_id, "unit");
    assert_eq!(target.socket_path, socket);
    assert_eq!(target.token.as_deref(), Some("secret-token"));

    let explicit = SessionClientOptions {
        socket_path: Some(root.join("explicit.sock")),
        token: Some("explicit-token".to_string()),
        ..options.clone()
    };
    let target = resolve_session_target(&explicit, &root).unwrap();
    assert_eq!(target.socket_path, root.join("explicit.sock"));
    assert_eq!(target.token.as_deref(), Some("explicit-token"));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn missing_socket_without_autostart_is_a_tool_error() {
    let root = temp_dir("missing");
    let options = SessionClientOptions {
        session_id: "absent".to_string(),
        runtime_dir: Some(root.clone()),
        socket_path: Some(root.join("absent.sock")),
        autostart: false,
        respect_env: false,
        ..SessionClientOptions::default()
    };
    let mut mcp = McpServer::with_specs(
        Box::new(SessionClient::new(options)),
        vec![test_spec("session.ping", false, false)],
    )
    .unwrap();
    let response = roundtrip(
        &mut mcp,
        &[json!({
            "jsonrpc": "2.0",
            "id": 70,
            "method": "tools/call",
            "params": {"name": "session_ping", "arguments": {}}
        })],
    );
    assert_eq!(response[0]["result"]["isError"], true);
    let payload = text_payload(&response[0]);
    assert_eq!(payload["code"], "CONNECTION_ERROR");
    assert!(payload["fix_hint"].as_str().unwrap().contains("daemon"));
    mcp.close();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn duplicate_or_invalid_tool_names_are_rejected() {
    let a = test_spec("a.b", false, false);
    let b = test_spec("a_b", false, false);
    let error = McpServer::with_specs(Box::new(FakeClient::ok(json!({}))), vec![a, b])
        .err()
        .unwrap();
    assert!(error.contains("duplicate MCP tool name"));

    let bad = test_spec("has space", false, false);
    let error = McpServer::with_specs(Box::new(FakeClient::ok(json!({}))), vec![bad])
        .err()
        .unwrap();
    assert!(error.contains("characters outside"));
}
