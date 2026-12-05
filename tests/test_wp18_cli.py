"""WP-18 CLI tests: registry-driven `ba` commands, typed params, sessions.

Every test uses an isolated session name plus a temporary XDG_RUNTIME_DIR, and
tears down any daemon it starts. No test touches the default user session.
"""

from __future__ import annotations

import io
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path
from typing import Any, Iterator

import pytest

import blender_agent.mcp.server as mcp_server
from blender_agent.cli.main import _UsageError, _parse_params, main
from blender_agent_spec.registry import SPEC_REGISTRY
from blender_agent_spec.schema import CommandSpec


def _new_session(prefix: str = "wp18") -> str:
    return f"{prefix}-{uuid.uuid4().hex[:10]}"


def _session_state(runtime: Path, session_id: str) -> Path:
    return runtime / "blender-agent" / "sessions" / f"{session_id}.json"


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _wait_dead(pid: int, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _pid_alive(pid):
            return True
        time.sleep(0.02)
    return not _pid_alive(pid)


def _kill_managed_daemons(runtime: Path) -> None:
    sessions_dir = runtime / "blender-agent" / "sessions"
    if not sessions_dir.is_dir():
        return
    for state_file in sessions_dir.glob("*.json"):
        try:
            state = json.loads(state_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        pid = state.get("pid")
        if isinstance(pid, int) and pid > 1 and _pid_alive(pid):
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            _wait_dead(pid, timeout=5.0)
        socket_path = state.get("socket_path")
        if isinstance(socket_path, str):
            try:
                Path(socket_path).unlink()
            except OSError:
                pass
        try:
            state_file.unlink()
        except OSError:
            pass


@pytest.fixture()
def cli_env(monkeypatch: pytest.MonkeyPatch) -> Iterator[Path]:
    # Keep the runtime path short: AF_UNIX socket paths max out near 108 bytes.
    runtime = Path(tempfile.mkdtemp(prefix="ba-wp18-"))
    monkeypatch.setenv("XDG_RUNTIME_DIR", str(runtime))
    try:
        yield runtime
    finally:
        _kill_managed_daemons(runtime)
        shutil.rmtree(runtime, ignore_errors=True)


def _cli(capsys: pytest.CaptureFixture[str], argv: list[str]) -> tuple[int, str, str]:
    code = main(argv)
    captured = capsys.readouterr()
    return code, captured.out, captured.err


def _error_payload(stderr: str) -> dict[str, Any]:
    payload = json.loads(stderr)
    assert payload["ok"] is False
    assert isinstance(payload["error"], dict)
    return payload


def test_commands_lists_registry(cli_env: Path, capsys: pytest.CaptureFixture[str]) -> None:
    code, stdout, stderr = _cli(capsys, ["commands", "--json"])
    assert code == 0
    assert stderr == ""
    payload = json.loads(stdout)
    assert payload["count"] == len(SPEC_REGISTRY.names())
    assert set(payload["names"]) == set(SPEC_REGISTRY.names())
    by_name = {item["name"]: item for item in payload["commands"]}
    assert "session.ping" in by_name
    assert "params_schema" in by_name["session.ping"]
    assert "result_schema" in by_name["session.ping"]
    assert by_name["session.ping"]["examples"]

    code, stdout, stderr = _cli(capsys, ["commands", "--category", "session"])
    assert code == 0
    lines = [line for line in stdout.splitlines() if line]
    assert lines
    for line in lines:
        assert line.split("	")[1] == "session"

    code, stdout, _stderr = _cli(capsys, ["commands", "--category", "session", "--json"])
    assert code == 0
    filtered = json.loads(stdout)
    assert filtered["count"] > 0
    assert all(item["category"] == "session" for item in filtered["commands"])


def test_commands_pretty_json(cli_env: Path, capsys: pytest.CaptureFixture[str]) -> None:
    code, stdout, _stderr = _cli(capsys, ["--pretty", "commands", "--json"])
    assert code == 0
    assert "\n  " in stdout


def test_describe_and_help(cli_env: Path, capsys: pytest.CaptureFixture[str]) -> None:
    code, stdout, stderr = _cli(capsys, ["describe", "session.ping", "--json"])
    assert code == 0
    assert stderr == ""
    spec = json.loads(stdout)
    assert spec["name"] == "session.ping"
    assert spec["mcp_name"] == "session_ping"
    assert "init_gpu" in spec["params_schema"]["properties"]
    assert spec["examples"]

    code, stdout, _stderr = _cli(capsys, ["describe", "session.ping"])
    assert code == 0
    assert "session.ping" in stdout
    assert "Parameters:" in stdout
    assert "init_gpu" in stdout
    assert "Examples:" in stdout

    code, stdout, _stderr = _cli(capsys, ["--help"])
    assert code == 0
    assert "blender-agent CLI" in stdout
    assert "session.ping" in stdout

    code, stdout, _stderr = _cli(capsys, ["help", "session.ping"])
    assert code == 0
    assert "Parameters:" in stdout

    code, _stdout, stderr = _cli(capsys, ["describe", "no.such.command"])
    assert code == 2
    assert _error_payload(stderr)["error"]["code"] == "UNKNOWN_COMMAND"


def test_local_validation_does_not_start_daemon(cli_env: Path, capsys: pytest.CaptureFixture[str]) -> None:
    session_id = _new_session()

    code, _stdout, stderr = _cli(capsys, ["--session", session_id, "session.reset", "--samples", "nope"])
    assert code == 2
    error = _error_payload(stderr)["error"]
    assert error["code"] == "VALIDATION_ERROR"
    assert "samples" in error["message"]

    code, _stdout, stderr = _cli(capsys, ["--session", session_id, "session.reset", "--bogus", "1"])
    assert code == 2
    assert _error_payload(stderr)["error"]["code"] == "VALIDATION_ERROR"

    code, _stdout, stderr = _cli(capsys, ["--session", session_id, "not.a.command"])
    assert code == 2
    assert _error_payload(stderr)["error"]["code"] == "UNKNOWN_COMMAND"

    assert not _session_state(cli_env, session_id).exists()


def test_typed_param_coercion_unit() -> None:
    spec = CommandSpec(
        name="demo.apply",
        category="demo",
        summary="Demo",
        description="Demo",
        params_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "count": {"type": "integer"},
                "factor": {"type": "number"},
                "enabled": {"type": "boolean"},
                "location": {"type": "array", "items": {"type": "number"}},
                "metadata": {"type": "object"},
                "dof": {
                    "type": "object",
                    "properties": {"enabled": {"type": "boolean"}, "fstop": {"type": "number"}},
                },
            },
            "additionalProperties": False,
        },
        result_schema={"type": "object", "properties": {}},
    )

    params = _parse_params(
        spec,
        [
            "--name",
            "Hero",
            "--count",
            "4",
            "--factor",
            "-0.5",
            "--enabled",
            "true",
            "--location",
            "[1, 2, 3]",
            "--metadata",
            '{"a": 1}',
            "--dof.enabled",
            "false",
            "--dof.fstop",
            "2.8",
        ],
    )
    assert params == {
        "name": "Hero",
        "count": 4,
        "factor": -0.5,
        "enabled": True,
        "location": [1, 2, 3],
        "metadata": {"a": 1},
        "dof": {"enabled": False, "fstop": 2.8},
    }

    bare_bool = _parse_params(spec, ["--enabled"])
    assert bare_bool == {"enabled": True}

    with pytest.raises(_UsageError):
        _parse_params(spec, ["--count", "4.5"])
    with pytest.raises(_UsageError):
        _parse_params(spec, ["--unknown", "1"])

    merged = _parse_params(spec, ["--json", '{"count": 1, "dof": {"fstop": 8}}', "--count", "2"])
    assert merged == {"count": 2, "dof": {"fstop": 8}}


def test_long_runtime_path_uses_short_socket(tmp_path: Path) -> None:
    from blender_agent.cli.main import _FallbackSessionManager

    deep = tmp_path / ("x" * 60) / ("y" * 60)
    deep.mkdir(parents=True)
    manager = _FallbackSessionManager(runtime_dir=deep)
    socket_path = manager._socket_path("a-session-name")
    assert len(os.fsencode(str(socket_path))) <= 100
    assert socket_path.parent == Path("/tmp")


def test_auto_start_typed_params_and_stop(cli_env: Path, capsys: pytest.CaptureFixture[str]) -> None:
    session_id = _new_session()
    try:
        code, stdout, stderr = _cli(capsys, ["--session", session_id, "session.ping"])
        assert code == 0, stderr
        assert json.loads(stdout)["pong"] is True

        state_path = _session_state(cli_env, session_id)
        assert state_path.is_file()
        assert (state_path.stat().st_mode & 0o777) == 0o600
        state = json.loads(state_path.read_text(encoding="utf-8"))
        pid = state["pid"]
        assert _pid_alive(pid)

        code, stdout, stderr = _cli(
            capsys,
            [
                "--session",
                session_id,
                "session.reset",
                "--json",
                json.dumps({"width": 320, "height": 180}),
                "--samples",
                "4",
                "--percentage",
                "100",
            ],
        )
        assert code == 0, stderr
        reset = json.loads(stdout)
        assert reset["resolution"] == [320, 180, 100]
        assert reset["objects"] == 0

        code, stdout, stderr = _cli(
            capsys,
            [
                "--session",
                session_id,
                "session.reset",
                "--width",
                "320",
                "--height",
                "180",
                "--samples",
                "4",
                "--percentage",
                "100",
                "--clear_snapshots",
            ],
        )
        assert code == 0, stderr
        assert json.loads(stdout)["resolution"] == [320, 180, 100]

        code, stdout, stderr = _cli(capsys, ["--session", session_id, "session.info"])
        assert code == 0, stderr
        assert json.loads(stdout)["pid"] == pid

        # Explicit --socket can discover the session token from its 0600 state file.
        code, stdout, stderr = _cli(capsys, ["--socket", state["socket_path"], "session.ping"])
        assert code == 0, stderr
        assert json.loads(stdout)["pong"] is True

        code, stdout, stderr = _cli(capsys, ["--session", session_id, "daemon", "list"])
        assert code == 0, stderr
        listed = json.loads(stdout)
        assert listed["count"] == 1
        assert listed["sessions"][0]["session_id"] == session_id
        assert listed["sessions"][0]["running"] is True

        code, stdout, stderr = _cli(capsys, ["--session", session_id, "daemon", "status"])
        assert code == 0, stderr
        status = json.loads(stdout)
        assert status["running"] is True
        assert status["pid"] == pid
        assert "token" not in status
    finally:
        code, stdout, _stderr = _cli(capsys, ["--session", session_id, "daemon", "stop"])
        assert code == 0
        assert json.loads(stdout)["stopped"] is True

    assert _wait_dead(pid)
    assert not _session_state(cli_env, session_id).exists()
    code, stdout, _stderr = _cli(capsys, ["--session", session_id, "daemon", "status"])
    assert code == 0
    assert json.loads(stdout)["running"] is False


def test_json_stdin_and_flag_precedence(
    cli_env: Path, capsys: pytest.CaptureFixture[str], monkeypatch: pytest.MonkeyPatch
) -> None:
    session_id = _new_session()
    monkeypatch.setattr(sys, "stdin", io.StringIO("{not-json"))
    code, _stdout, stderr = _cli(capsys, ["--session", session_id, "session.reset", "--json", "-"])
    assert code == 2
    assert _error_payload(stderr)["error"]["code"] == "VALIDATION_ERROR"
    assert not _session_state(cli_env, session_id).exists()

    payload = {"width": 320, "height": 180, "fps": 24}
    monkeypatch.setattr(sys, "stdin", io.StringIO(json.dumps(payload)))
    try:
        code, stdout, stderr = _cli(
            capsys,
            ["--session", session_id, "session.reset", "--json", "-", "--fps", "30", "--percentage", "100"],
        )
        assert code == 0, stderr
        reset = json.loads(stdout)
        assert reset["resolution"] == [320, 180, 100]
        assert reset["fps"] == 30
    finally:
        _cli(capsys, ["--session", session_id, "daemon", "stop"])


def test_rpc_error_exit_code(cli_env: Path, capsys: pytest.CaptureFixture[str], tmp_path: Path) -> None:
    session_id = _new_session()
    missing = tmp_path / "missing.blend"
    try:
        code, _stdout, stderr = _cli(
            capsys, ["--session", session_id, "session.open", "--path", str(missing)]
        )
        assert code == 1
        error = _error_payload(stderr)["error"]
        assert error["code"] == "NOT_FOUND"
        assert str(missing) in error["message"]
    finally:
        _cli(capsys, ["--session", session_id, "daemon", "stop"])


def test_explicit_socket_and_token(
    daemon_supervisor: Any, cli_env: Path, capsys: pytest.CaptureFixture[str], tmp_path: Path
) -> None:
    code, stdout, stderr = _cli(
        capsys,
        [
            "--socket",
            daemon_supervisor.socket_path,
            "--token",
            daemon_supervisor.token,
            "session.ping",
        ],
    )
    assert code == 0, stderr
    assert json.loads(stdout)["pong"] is True

    code, _stdout, stderr = _cli(capsys, ["--socket", str(tmp_path / "absent.sock"), "session.ping"])
    assert code == 1
    assert _error_payload(stderr)["error"]["code"] == "CONNECTION_ERROR"


def test_subprocess_entry_point(cli_env: Path) -> None:
    ba = Path(sys.executable).with_name("ba")
    prefix = [str(ba)] if ba.is_file() else [sys.executable, "-m", "blender_agent.cli.main"]
    env = os.environ.copy()
    env["XDG_RUNTIME_DIR"] = str(cli_env)
    session_id = _new_session("wp18-sub")

    def run(*args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [*prefix, *args],
            capture_output=True,
            text=True,
            env=env,
            timeout=120,
            check=False,
        )

    try:
        commands = run("commands", "--json")
        assert commands.returncode == 0, commands.stderr
        assert "session.ping" in json.loads(commands.stdout)["names"]

        ping = run("--session", session_id, "session.ping")
        assert ping.returncode == 0, ping.stderr
        assert json.loads(ping.stdout)["pong"] is True

        state = json.loads(_session_state(cli_env, session_id).read_text(encoding="utf-8"))
        pid = state["pid"]
        assert _pid_alive(pid)

        info = run("--session", session_id, "session.info")
        assert info.returncode == 0, info.stderr
        assert json.loads(info.stdout)["pid"] == pid
    finally:
        stopped = run("--session", session_id, "daemon", "stop")
        assert stopped.returncode == 0, stopped.stderr
        assert json.loads(stopped.stdout)["stopped"] is True

    assert _wait_dead(pid)
    assert not _session_state(cli_env, session_id).exists()


def test_mcp_forwards_session(
    cli_env: Path, capsys: pytest.CaptureFixture[str], monkeypatch: pytest.MonkeyPatch
) -> None:
    seen: dict[str, Any] = {}

    def fake_run_mcp_stdio(session_id: str | None = None, runtime_dir: str | None = None) -> int:
        seen["session_id"] = session_id
        seen["runtime_dir"] = runtime_dir
        return 0

    monkeypatch.setattr(mcp_server, "run_mcp_stdio", fake_run_mcp_stdio)
    old_session = os.environ.get("BLENDER_AGENT_SESSION")
    old_runtime = os.environ.get("BLENDER_AGENT_RUNTIME_DIR")
    try:
        code, stdout, stderr = _cli(
            capsys, ["--session", "mcp-demo", "--runtime-dir", str(cli_env), "mcp"]
        )
        assert code == 0, stderr
        assert stdout == ""
        assert seen == {"session_id": "mcp-demo", "runtime_dir": str(cli_env)}
    finally:
        if old_session is None:
            os.environ.pop("BLENDER_AGENT_SESSION", None)
        else:
            os.environ["BLENDER_AGENT_SESSION"] = old_session
        if old_runtime is None:
            os.environ.pop("BLENDER_AGENT_RUNTIME_DIR", None)
        else:
            os.environ["BLENDER_AGENT_RUNTIME_DIR"] = old_runtime
