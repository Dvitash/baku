"""Skeleton integration tests: daemon lifecycle, protocol errors, auth, registry parity."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import DaemonSupervisor
from blender_agent_spec.protocol import ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY


def test_session_ping_and_info(client: BlenderClient) -> None:
    ping = client.call("session.ping")
    assert ping["pong"] is True
    assert ping["blender_version"].startswith("5.")
    assert ping["uptime_s"] >= 0.0

    info = client.call("session.info")
    assert info["objects_count"] == 0
    assert info["registered_commands"] >= 6
    assert sorted(info["commands"]) == SPEC_REGISTRY.names()
    assert info["dirty"] is False


def test_session_reset_save_and_open(client: BlenderClient, tmp_path: Path) -> None:
    reset = client.call("session.reset", {"width": 320, "height": 180, "samples": 4, "fps": 24})
    assert reset["objects"] == 0
    assert reset["resolution"] == [320, 180, 100]
    assert reset["fps"] == 24

    blend_path = tmp_path / "saved_scene.blend"
    saved = client.call("session.save", {"path": str(blend_path)})
    assert blend_path.is_file()
    assert saved["bytes"] > 1000

    opened = client.call("session.open", {"path": str(blend_path)})
    assert opened["path"] == str(blend_path)
    assert opened["objects"] == 0


def test_session_open_missing_file_returns_not_found(client: BlenderClient, tmp_path: Path) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("session.open", {"path": str(tmp_path / "does_not_exist.blend")})
    assert exc_info.value.code == ErrorCode.NOT_FOUND


def test_validation_error_on_bad_params(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("session.reset", {"width": "not_an_int"})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info2:
        client.call("session.ping", {"unexpected_key": 123})
    assert exc_info2.value.code == ErrorCode.VALIDATION_ERROR


def test_unknown_command_error(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("nonexistent.cmd")
    assert exc_info.value.code == ErrorCode.UNKNOWN_COMMAND


def test_auth_token_enforced(daemon_supervisor: DaemonSupervisor) -> None:
    bad_client = BlenderClient(daemon_supervisor.socket_path, token="wrong-token")
    try:
        with pytest.raises(BlenderRPCError) as exc_info:
            bad_client.call("session.ping")
        assert exc_info.value.code == ErrorCode.AUTH_ERROR
    finally:
        bad_client.close()


def test_client_process_boundary_no_bpy_imported() -> None:
    """Verify MIT client/spec packages never import bpy or blender_agent_daemon."""
    SPEC_REGISTRY.load_all()
    assert "bpy" not in sys.modules
    assert "blender_agent_daemon" not in sys.modules
    assert "session.ping" in SPEC_REGISTRY.names()
