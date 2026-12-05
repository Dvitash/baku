"""WP-17 supervisor tests: named sessions, persistence, stale cleanup, recovery."""

from __future__ import annotations

import json
import os
import shutil
import signal
import stat
import subprocess
import time
from pathlib import Path
from typing import Iterator

import pytest

from blender_agent.supervisor import (
    DaemonSupervisor,
    SessionManager,
    find_blender_binary,
)


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _is_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    try:
        raw = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
        state = raw.rsplit(")", 1)[1].split()[0]
        if state == "Z":
            try:
                os.waitpid(pid, os.WNOHANG)
            except OSError:
                pass
            return False
    except (OSError, IndexError):
        pass
    return True


def _wait_dead(pid: int, timeout: float = 10.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _is_alive(pid):
            return True
        time.sleep(0.02)
    return not _is_alive(pid)


def _make_marker_blend(tmp_path: Path) -> Path:
    """Create a tiny .blend containing one mesh object (no other WPs needed)."""
    out = tmp_path / "marker.blend"
    code = (
        "import bpy\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        "mesh = bpy.data.meshes.new('MarkerMesh')\n"
        "mesh.from_pydata([(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0)], [], [(0, 1, 2)])\n"
        "mesh.update()\n"
        "obj = bpy.data.objects.new('Marker', mesh)\n"
        "bpy.context.scene.collection.objects.link(obj)\n"
        f"bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    )
    proc = subprocess.run(
        [
            find_blender_binary(),
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "--python-expr",
            code,
        ],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert proc.returncode == 0, proc.stderr[-2000:]
    assert out.is_file()
    return out


@pytest.fixture()
def sandbox(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[tuple[Path, SessionManager]]:
    """Isolated XDG_RUNTIME_DIR + SessionManager, cleaned up in *finally*."""
    xdg = tmp_path / "xdg"
    xdg.mkdir()
    monkeypatch.setenv("XDG_RUNTIME_DIR", str(xdg))
    manager = SessionManager(runtime_dir=xdg)
    try:
        yield xdg, manager
    finally:
        for entry in manager.list_sessions():
            try:
                manager.stop(entry["session_id"])
            except Exception:
                pass

        # Belt and braces: never leave a Blender process behind, even if a
        # daemon crashed mid-test.
        root = xdg / "blender-agent"
        sessions_dir = root / "sessions"
        if sessions_dir.is_dir():
            for path in sessions_dir.glob("*.json"):
                try:
                    record = json.loads(path.read_text(encoding="utf-8"))
                    pid = int(record.get("pid") or 0)
                except Exception:
                    pid = 0
                if pid > 0 and _is_alive(pid):
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except OSError:
                        pass
                    _wait_dead(pid)
                try:
                    path.unlink()
                except OSError:
                    pass
        sockets_dir = root / "sockets"
        if sockets_dir.is_dir():
            for sock in sockets_dir.iterdir():
                try:
                    sock.unlink()
                except OSError:
                    pass


# ---------------------------------------------------------------------------
# Tests
# ---------------------------------------------------------------------------


def test_ensure_running_auto_starts_and_persists_named_session(
    sandbox: tuple[Path, SessionManager],
) -> None:
    xdg, manager = sandbox
    session_id = "persistent"

    first = manager.ensure_running(session_id)
    try:
        ping = first.call("session.ping")
        assert ping["pong"] is True
        assert ping["session_id"] == session_id
    finally:
        first.close()

    record_path = xdg / "blender-agent" / "sessions" / f"{session_id}.json"
    assert record_path.is_file()
    assert stat.S_IMODE(record_path.stat().st_mode) == 0o600
    record = json.loads(record_path.read_text(encoding="utf-8"))
    assert set(record) == {
        "session_id",
        "pid",
        "socket_path",
        "token",
        "blender_bin",
        "started_at",
        "log_file",
    }
    assert record["session_id"] == session_id
    assert record["token"]
    assert _is_alive(record["pid"])
    pid = record["pid"]

    # A *separate* manager (a second CLI invocation) must reuse the same warm
    # detached daemon rather than starting a new one.
    manager2 = SessionManager(runtime_dir=xdg)
    second = manager2.ensure_running(session_id)
    try:
        info = second.call("session.info")
        assert info["pid"] == pid
        assert info["session_id"] == session_id
    finally:
        second.close()

    status = manager2.status(session_id)
    assert status["running"] is True
    assert status["healthy"] is True
    assert status["pid"] == pid
    assert status["socket_exists"] is True
    assert Path(status["socket_path"]).is_socket()


def test_stop_kills_process_and_removes_state(
    sandbox: tuple[Path, SessionManager],
) -> None:
    xdg, manager = sandbox
    session_id = "stops"
    manager.start(session_id)
    status = manager.status(session_id)
    pid = status["pid"]
    assert status["running"] is True
    assert _is_alive(pid)

    assert manager.stop(session_id) is True

    assert _wait_dead(pid)
    assert not (xdg / "blender-agent" / "sessions" / f"{session_id}.json").exists()
    assert not Path(status["socket_path"]).exists()
    assert manager.status(session_id)["running"] is False
    assert manager.status(session_id)["status"] == "not_found"
    # Stopping an already-stopped session is a no-op.
    assert manager.stop(session_id) is False


def test_stale_state_file_is_cleaned_on_ensure_running(
    sandbox: tuple[Path, SessionManager],
) -> None:
    xdg, manager = sandbox
    session_id = "stale"
    sessions_dir = xdg / "blender-agent" / "sessions"
    sockets_dir = xdg / "blender-agent" / "sockets"
    sessions_dir.mkdir(parents=True, exist_ok=True)
    sockets_dir.mkdir(parents=True, exist_ok=True)

    stale_socket = sockets_dir / f"{session_id}.sock"
    stale_socket.write_text("stale socket placeholder", encoding="utf-8")
    stale_record = {
        "session_id": session_id,
        "pid": 999_999_999,
        "socket_path": str(stale_socket),
        "token": "stale-token",
        "blender_bin": find_blender_binary(),
        "started_at": time.time() - 1000,
        "log_file": str(xdg / "blender-agent" / "logs" / f"{session_id}.log"),
    }
    (sessions_dir / f"{session_id}.json").write_text(
        json.dumps(stale_record), encoding="utf-8"
    )

    client = manager.ensure_running(session_id)
    try:
        assert client.call("session.ping")["session_id"] == session_id
    finally:
        client.close()

    fresh = json.loads((sessions_dir / f"{session_id}.json").read_text(encoding="utf-8"))
    assert fresh["pid"] != stale_record["pid"]
    assert _is_alive(fresh["pid"])
    assert stat.S_ISSOCK(os.stat(fresh["socket_path"]).st_mode)


def test_stale_state_file_does_not_kill_reused_pid(
    sandbox: tuple[Path, SessionManager],
) -> None:
    xdg, manager = sandbox
    session_id = "reused"
    sessions_dir = xdg / "blender-agent" / "sessions"
    sessions_dir.mkdir(parents=True, exist_ok=True)
    stale_record = {
        "session_id": session_id,
        "pid": os.getpid(),  # alive, but *not* a Blender daemon
        "socket_path": str(xdg / "blender-agent" / "sockets" / f"{session_id}.sock"),
        "token": "not-ours",
        "blender_bin": find_blender_binary(),
        "started_at": time.time(),
        "log_file": str(xdg / "blender-agent" / "logs" / f"{session_id}.log"),
    }
    (sessions_dir / f"{session_id}.json").write_text(
        json.dumps(stale_record), encoding="utf-8"
    )

    client = manager.ensure_running(session_id)
    try:
        assert client.call("session.ping")["pong"] is True
    finally:
        client.close()

    assert _is_alive(os.getpid()), "supervisor must never kill a reused foreign PID"
    fresh = json.loads((sessions_dir / f"{session_id}.json").read_text(encoding="utf-8"))
    assert fresh["pid"] != os.getpid()


def test_sigkill_crash_recovery_respawns_daemon(
    sandbox: tuple[Path, SessionManager],
) -> None:
    _, manager = sandbox
    session_id = "crash"
    manager.start(session_id)
    old_pid = manager.status(session_id)["pid"]
    assert _is_alive(old_pid)

    os.kill(old_pid, signal.SIGKILL)
    assert _wait_dead(old_pid)

    result = manager.call(session_id, "session.ping")
    assert result["pong"] is True
    assert result["_recovered"] is True
    assert result["_recovery"]["original_error"]
    new_status = manager.status(session_id)
    assert new_status["running"] is True
    assert new_status["pid"] != old_pid
    assert result["_recovery"]["new_pid"] == new_status["pid"]


def test_crash_recovery_restores_last_snapshot(
    sandbox: tuple[Path, SessionManager], tmp_path: Path
) -> None:
    _, manager = sandbox
    session_id = "restore"
    marker = _make_marker_blend(tmp_path)

    manager.start(session_id)
    client = manager.ensure_running(session_id)
    try:
        opened = client.call("session.open", {"path": str(marker)})
        assert opened["objects"] == 1
    finally:
        client.close()
    manager.remember_snapshot(session_id, marker)

    old_pid = manager.status(session_id)["pid"]
    os.kill(old_pid, signal.SIGKILL)
    assert _wait_dead(old_pid)

    result = manager.call(session_id, "session.info")
    assert result["_recovered"] is True
    assert result["_recovery"]["restored_snapshot"] == str(marker)
    assert result["_recovery"]["restore_error"] is None
    assert result["objects_count"] == 1


def test_crash_recovery_preserves_shm_snapshot(
    sandbox: tuple[Path, SessionManager], tmp_path: Path
) -> None:
    """The dead daemon's /dev/shm snapshot dir must survive long enough to restore."""
    _, manager = sandbox
    session_id = "shmrestore"
    marker = _make_marker_blend(tmp_path)

    manager.start(session_id)
    old_pid = manager.status(session_id)["pid"]
    shm_dir = Path("/dev/shm/blender-agent") / f"{session_id}-{old_pid}"
    shm_dir.mkdir(parents=True, exist_ok=True)
    shm_snapshot = shm_dir / "snap-0001.blend"
    shutil.copyfile(marker, shm_snapshot)
    manager.remember_snapshot(session_id, shm_snapshot)

    os.kill(old_pid, signal.SIGKILL)
    assert _wait_dead(old_pid)

    try:
        result = manager.call(session_id, "session.info")
        assert result["_recovered"] is True
        assert result["_recovery"]["restored_snapshot"] == str(shm_snapshot)
        assert result["objects_count"] == 1
        assert shm_snapshot.is_file(), "crash cleanup must not delete tracked shm snapshots"
    finally:
        manager.stop(session_id)
        shutil.rmtree(shm_dir, ignore_errors=True)


def test_restart_replaces_the_daemon(
    sandbox: tuple[Path, SessionManager],
) -> None:
    _, manager = sandbox
    manager.start("restartable")
    old_pid = manager.status("restartable")["pid"]

    status = manager.restart("restartable")
    assert isinstance(status, dict)
    assert status["running"] is True
    assert status["pid"] != old_pid
    assert _wait_dead(old_pid)
    assert _is_alive(status["pid"])


def test_call_autostarts_and_returns_plain_results(
    sandbox: tuple[Path, SessionManager],
) -> None:
    _, manager = sandbox
    result = manager.call("ondemand", "session.ping")
    assert result["pong"] is True
    assert result["session_id"] == "ondemand"
    assert "_recovered" not in result
    assert manager.status("ondemand")["running"] is True

    again = manager.call_with_recovery("ondemand", "session.info")
    assert again["session_id"] == "ondemand"
    assert isinstance(again["objects_count"], int)
    assert "_recovered" not in again


def test_registry_uses_xdg_runtime_dir(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    xdg = tmp_path / "xdg-env"
    xdg.mkdir()
    monkeypatch.setenv("XDG_RUNTIME_DIR", str(xdg))
    manager = SessionManager()
    try:
        manager.start("xdgsession")
        record = xdg / "blender-agent" / "sessions" / "xdgsession.json"
        assert record.is_file()
        assert stat.S_IMODE(record.stat().st_mode) == 0o600
    finally:
        manager.stop("xdgsession")


def test_long_runtime_dir_uses_short_socket_path(tmp_path: Path) -> None:
    """Unix socket paths are capped at ~108 bytes; long XDG roots must still work."""
    long_root = tmp_path / ("long-" + "x" * 80)
    manager = SessionManager(runtime_dir=long_root)
    session_id = "longpath"
    try:
        status = manager.start(session_id)
        assert status["running"] is True
        assert len(os.fsencode(status["socket_path"])) <= 100
        assert Path(status["socket_path"]).is_socket()
        assert manager.call(session_id, "session.ping")["pong"] is True
    finally:
        manager.stop(session_id)


def test_list_sessions_and_unknown_status(
    sandbox: tuple[Path, SessionManager],
) -> None:
    _, manager = sandbox
    assert manager.list_sessions() == []
    unknown = manager.status("ghost")
    assert unknown["running"] is False
    assert unknown["status"] == "not_found"
    assert unknown["pid"] is None

    manager.start("alpha")
    manager.start("beta")
    entries = manager.list_sessions()
    assert {entry["session_id"] for entry in entries} == {"alpha", "beta"}
    assert all(entry["running"] is True for entry in entries)


def test_session_id_validation(sandbox: tuple[Path, SessionManager]) -> None:
    _, manager = sandbox
    for bad in ("", "../escape", "bad/id", "with space", "x" * 65):
        with pytest.raises(ValueError):
            manager.ensure_running(bad)
        with pytest.raises(ValueError):
            manager.status(bad)


def test_daemon_supervisor_backward_compatible(tmp_path: Path) -> None:
    """The original DaemonSupervisor(session_id, socket_path, ...) API still works."""
    supervisor = DaemonSupervisor(
        session_id="compat",
        socket_path=str(tmp_path / "compat.sock"),
        log_file=str(tmp_path / "compat.log"),
    )
    client = supervisor.start()
    try:
        assert client.call("session.ping")["session_id"] == "compat"
        assert supervisor.proc is not None
        assert supervisor.boot_ms >= 0.0
    finally:
        supervisor.stop()
    assert not (tmp_path / "compat.sock").exists()
