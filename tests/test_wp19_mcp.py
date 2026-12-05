"""WP-19: MCP stdio server tests (in-memory JSON-RPC and real subprocess)."""

from __future__ import annotations

import base64
import io
import json
import os
import shutil
import subprocess
import sys
import uuid
from pathlib import Path
from typing import Any

import pytest

from blender_agent.client import BlenderClient
from blender_agent.mcp.server import DEFAULT_PROTOCOL_VERSION, MCPServer
from blender_agent_spec.registry import SPEC_REGISTRY
from blender_agent_spec.schema import CommandSpec

REPO_ROOT = Path(__file__).resolve().parents[1]

INITIALIZE = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": {"name": "pytest", "version": "0.0.1"},
    },
}


def _roundtrip(
    server: MCPServer,
    messages: list[dict[str, Any]] | list[Any],
    *,
    notification_lines: list[str] | None = None,
) -> list[dict[str, Any]]:
    payload = ""
    if notification_lines:
        payload += "\n".join(notification_lines) + "\n"
    payload += "".join(json.dumps(message) + "\n" for message in messages)
    stdout = io.StringIO()
    server.serve(stdin=io.StringIO(payload), stdout=stdout)
    return [json.loads(line) for line in stdout.getvalue().splitlines() if line.strip()]


def _text_payload(response: dict[str, Any]) -> dict[str, Any]:
    content = response["result"]["content"]
    assert content[0]["type"] == "text"
    return json.loads(content[0]["text"])


def _fake_png_bytes() -> bytes:
    # 1x1 transparent PNG.
    return base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk"
        "+A8AAQUBAScY42YAAAAASUVORK5CYII="
    )


def _preview_spec(*, returns_image: bool = True) -> CommandSpec:
    return CommandSpec(
        name="render.fake_preview",
        category="render",
        summary="Render a fake preview.",
        description="Test-only command returning a path to a rendered PNG.",
        params_schema={
            "type": "object",
            "properties": {"frame": {"type": "integer"}},
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        },
        examples=[{"params": {}, "note": "Fake preview"}],
        mutating=False,
        returns_image=returns_image,
    )


class _FakeClient:
    def __init__(self, result: Any) -> None:
        self.result = result
        self.calls: list[tuple[str, dict[str, Any]]] = []

    def call(self, cmd: str, params: dict[str, Any] | None = None) -> Any:
        self.calls.append((cmd, params or {}))
        return self.result


# ---------------------------------------------------------------------------
# Lifecycle / basic protocol
# ---------------------------------------------------------------------------


def test_initialize_and_ping(client: BlenderClient) -> None:
    server = MCPServer(client=client)
    responses = _roundtrip(
        server,
        [
            INITIALIZE,
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "ping"},
        ],
    )

    assert len(responses) == 2  # notifications/initialized has no response
    init = responses[0]
    assert init["jsonrpc"] == "2.0"
    assert init["id"] == 1
    assert init["result"] == {
        "protocolVersion": DEFAULT_PROTOCOL_VERSION,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "blender-agent", "version": "0.1.0"},
    }

    assert responses[1] == {"jsonrpc": "2.0", "id": 2, "result": {}}


def test_protocol_version_negotiation(client: BlenderClient) -> None:
    server = MCPServer(client=client)

    newer = dict(INITIALIZE)
    newer["params"] = {**INITIALIZE["params"], "protocolVersion": "2025-06-18"}
    responses = _roundtrip(server, [newer])
    assert responses[0]["result"]["protocolVersion"] == "2025-06-18"

    unknown = dict(INITIALIZE)
    unknown["params"] = {**INITIALIZE["params"], "protocolVersion": "1999-01-01"}
    responses = _roundtrip(server, [unknown])
    assert responses[0]["result"]["protocolVersion"] == DEFAULT_PROTOCOL_VERSION


# ---------------------------------------------------------------------------
# tools/list
# ---------------------------------------------------------------------------


def test_tools_list_generated_from_registry(client: BlenderClient) -> None:
    responses = _roundtrip(
        MCPServer(client=client),
        [{"jsonrpc": "2.0", "id": 10, "method": "tools/list"}],
    )
    assert len(responses) == 1
    tools = responses[0]["result"]["tools"]
    assert isinstance(tools, list) and tools

    expected = {spec.mcp_tool_name() for spec in SPEC_REGISTRY.all()}
    assert {tool["name"] for tool in tools} == expected
    assert len({tool["name"] for tool in tools}) == len(tools)

    by_name = {tool["name"]: tool for tool in tools}
    assert "session_ping" in by_name
    assert "session_reset" in by_name

    for tool in tools:
        assert set(tool) == {"name", "description", "inputSchema"}
        assert 1 <= len(tool["name"]) <= 128
        assert all(ch.isalnum() or ch in "_-." for ch in tool["name"])
        assert isinstance(tool["description"], str) and tool["description"].strip()

        schema = tool["inputSchema"]
        assert isinstance(schema, dict)
        assert schema.get("type") == "object"
        assert isinstance(schema.get("properties", {}), dict)
        json.dumps(schema)  # must be JSON serializable

    reset_spec = SPEC_REGISTRY.get("session.reset")
    assert reset_spec is not None
    assert by_name["session_reset"]["description"] == (
        f"{reset_spec.summary}\n\n{reset_spec.description}"
    )
    assert by_name["session_reset"]["inputSchema"] == reset_spec.params_schema


# ---------------------------------------------------------------------------
# tools/call
# ---------------------------------------------------------------------------


def test_tools_call_ping_and_reset(client: BlenderClient) -> None:
    server = MCPServer(client=client)
    responses = _roundtrip(
        server,
        [
            {
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {"name": "session_ping", "arguments": {}},
            },
            {
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "session_reset",
                    "arguments": {"width": 320, "height": 180, "samples": 4},
                },
            },
        ],
    )

    ping = responses[0]["result"]
    assert ping["isError"] is False
    assert len(ping["content"]) == 1
    ping_payload = _text_payload(responses[0])
    assert ping_payload["pong"] is True
    assert ping_payload["blender_version"].startswith("5.")

    reset = responses[1]["result"]
    assert reset["isError"] is False
    reset_payload = _text_payload(responses[1])
    assert reset_payload["objects"] == 0
    assert reset_payload["resolution"] == [320, 180, 100]


def test_tools_call_validation_error_is_error_and_server_survives(
    client: BlenderClient,
) -> None:
    responses = _roundtrip(
        MCPServer(client=client),
        [
            {
                "jsonrpc": "2.0",
                "id": 30,
                "method": "tools/call",
                "params": {
                    "name": "session_reset",
                    "arguments": {"width": "not_an_int"},
                },
            },
            {"jsonrpc": "2.0", "id": 31, "method": "ping"},
        ],
    )

    failed = responses[0]["result"]
    assert failed["isError"] is True
    payload = _text_payload(responses[0])
    assert payload["ok"] is False
    assert payload["code"] == "VALIDATION_ERROR"
    assert payload["error"]["code"] == "VALIDATION_ERROR"
    assert "not_an_int" in payload["message"] or "width" in payload["message"]

    # The server must remain usable after a tool error.
    assert responses[1] == {"jsonrpc": "2.0", "id": 31, "result": {}}


def test_dotted_daemon_name_is_accepted(client: BlenderClient) -> None:
    responses = _roundtrip(
        MCPServer(client=client),
        [
            {
                "jsonrpc": "2.0",
                "id": 32,
                "method": "tools/call",
                "params": {"name": "session.ping", "arguments": {}},
            }
        ],
    )
    assert responses[0]["result"]["isError"] is False
    assert _text_payload(responses[0])["pong"] is True


# ---------------------------------------------------------------------------
# JSON-RPC errors and notifications
# ---------------------------------------------------------------------------


def test_jsonrpc_protocol_errors(client: BlenderClient) -> None:
    server = MCPServer(client=client)
    responses = _roundtrip(
        server,
        [
            {"jsonrpc": "2.0", "id": 40, "method": "resources/list"},
            {"jsonrpc": "2.0", "id": 41, "method": "tools/call", "params": {}},
            {
                "jsonrpc": "2.0",
                "id": 42,
                "method": "tools/call",
                "params": {"name": "no_such_tool", "arguments": {}},
            },
            {
                "jsonrpc": "2.0",
                "id": 43,
                "method": "tools/call",
                "params": {"name": "session_ping", "arguments": "wrong"},
            },
            {"jsonrpc": "2.0", "id": 44, "method": "ping"},
        ],
        notification_lines=["{this is not json"],
    )

    assert len(responses) == 6
    assert responses[0]["error"]["code"] == -32700
    assert responses[0]["id"] is None
    assert responses[1]["error"]["code"] == -32601
    assert responses[2]["error"]["code"] == -32602
    assert responses[3]["error"]["code"] == -32602
    assert responses[4]["error"]["code"] == -32602
    assert responses[5] == {"jsonrpc": "2.0", "id": 44, "result": {}}


def test_unknown_notification_gets_no_response(client: BlenderClient) -> None:
    server = MCPServer(client=client)
    responses = _roundtrip(
        server,
        [
            {"jsonrpc": "2.0", "method": "notifications/cancelled"},
            {"jsonrpc": "2.0", "method": "notifications/roots/list_changed"},
            {"jsonrpc": "2.0", "id": 50, "method": "ping"},
        ],
    )
    assert len(responses) == 1
    assert responses[0]["id"] == 50


# ---------------------------------------------------------------------------
# ImageContent
# ---------------------------------------------------------------------------


def test_returns_image_attaches_inline_png(tmp_path: Path) -> None:
    png_path = tmp_path / "preview.png"
    png_bytes = _fake_png_bytes()
    png_path.write_bytes(png_bytes)

    fake_client = _FakeClient({"path": str(png_path), "frame": 1, "bytes": len(png_bytes)})
    server = MCPServer(client=fake_client, specs=[_preview_spec()])
    responses = _roundtrip(
        server,
        [
            {
                "jsonrpc": "2.0",
                "id": 60,
                "method": "tools/call",
                "params": {"name": "render_fake_preview", "arguments": {}},
            }
        ],
    )

    result = responses[0]["result"]
    assert result["isError"] is False
    assert len(result["content"]) == 2
    assert result["content"][0] == {
        "type": "text",
        "text": json.dumps(
            {"path": str(png_path), "frame": 1, "bytes": len(png_bytes)}
        ),
    }
    image = result["content"][1]
    assert image["type"] == "image"
    assert image["mimeType"] == "image/png"
    assert base64.b64decode(image["data"]) == png_bytes
    assert fake_client.calls == [("render.fake_preview", {})]

    # tools/list for this injected spec also advertises the image result.
    listed = _roundtrip(
        server, [{"jsonrpc": "2.0", "id": 61, "method": "tools/list"}]
    )[0]["result"]["tools"]
    assert listed[0]["name"] == "render_fake_preview"
    assert listed[0]["inputSchema"]["properties"]["frame"]["type"] == "integer"


@pytest.mark.parametrize("variant", ["missing", "not_png", "returns_image_false"])
def test_returns_image_omits_image_content_when_not_applicable(
    tmp_path: Path, variant: str
) -> None:
    if variant == "missing":
        result = {"path": str(tmp_path / "missing.png")}
        spec = _preview_spec(returns_image=True)
    elif variant == "not_png":
        text_path = tmp_path / "preview.png"
        text_path.write_text("not a png", encoding="utf-8")
        result = {"path": str(text_path)}
        spec = _preview_spec(returns_image=True)
    else:
        png_path = tmp_path / "preview.png"
        png_path.write_bytes(_fake_png_bytes())
        result = {"path": str(png_path)}
        spec = _preview_spec(returns_image=False)

    server = MCPServer(client=_FakeClient(result), specs=[spec])
    response = _roundtrip(
        server,
        [
            {
                "jsonrpc": "2.0",
                "id": 70,
                "method": "tools/call",
                "params": {"name": "render_fake_preview", "arguments": {}},
            }
        ],
    )[0]
    assert response["result"]["isError"] is False
    assert [item["type"] for item in response["result"]["content"]] == ["text"]


# ---------------------------------------------------------------------------
# Real subprocess transport and daemon ownership
# ---------------------------------------------------------------------------


def test_stdio_subprocess_autostarts_and_stops_daemon(tmp_path: Path) -> None:
    runtime_dir = tmp_path / "runtime"
    runtime_dir.mkdir()
    session_id = f"wp19-{uuid.uuid4().hex[:8]}"

    env = os.environ.copy()
    env["XDG_RUNTIME_DIR"] = str(runtime_dir)
    env["BLENDER_AGENT_SESSION"] = session_id
    env.pop("BLENDER_AGENT_SOCKET", None)
    env.pop("BLENDER_AGENT_TOKEN", None)
    env.pop("BLENDER_AGENT_KEEP_DAEMON", None)

    entry = (
        "from blender_agent.mcp.server import run_mcp_stdio; "
        "raise SystemExit(run_mcp_stdio())"
    )
    proc = subprocess.Popen(
        [sys.executable, "-c", entry],
        cwd=str(REPO_ROOT),
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )

    requests: list[dict[str, Any]] = [
        INITIALIZE,
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "session_ping", "arguments": {}},
        },
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "session_reset",
                "arguments": {"width": 320, "height": 180, "samples": 4},
            },
        },
        {
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "session_reset",
                "arguments": {"width": "bad"},
            },
        },
        {"jsonrpc": "2.0", "id": 6, "method": "ping"},
    ]
    stdin_payload = "".join(json.dumps(request) + "\n" for request in requests)

    try:
        stdout, stderr = proc.communicate(stdin_payload, timeout=180)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=10)
        raise
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)

    assert proc.returncode == 0, f"MCP server exited {proc.returncode}; stderr:\n{stderr}"
    responses = [json.loads(line) for line in stdout.splitlines() if line.strip()]
    assert [response.get("id") for response in responses] == [1, 2, 3, 4, 5, 6]

    tools = responses[1]["result"]["tools"]
    assert "session_ping" in {tool["name"] for tool in tools}

    assert responses[2]["result"]["isError"] is False
    ping_payload = _text_payload(responses[2])
    assert ping_payload["pong"] is True
    assert ping_payload["blender_version"].startswith("5.")
    assert ping_payload["session_id"] == session_id

    reset_payload = _text_payload(responses[3])
    assert reset_payload["resolution"] == [320, 180, 100]

    failed = responses[4]["result"]
    assert failed["isError"] is True
    assert _text_payload(responses[4])["code"] == "VALIDATION_ERROR"

    assert responses[5] == {"jsonrpc": "2.0", "id": 6, "result": {}}

    # EOF must stop the auto-started daemon and remove its socket.
    assert list(runtime_dir.glob("*.sock")) == []

    pgrep = shutil.which("pgrep")
    if pgrep:
        matched = subprocess.run(
            [pgrep, "-af", "--", f"--session-id {session_id}"],
            capture_output=True,
            text=True,
        )
        assert session_id not in matched.stdout
