"""Headless Blender daemon launcher and lifecycle supervisor (MIT).

WP-17 extends the original :class:`DaemonSupervisor` with a persistent named
session registry and the high-level :class:`SessionManager` used by the CLI and
MCP server.

Design notes
------------
* The registry lives under `$XDG_RUNTIME_DIR/blender-agent/sessions/<id>.json`
  (fallback `/tmp/blender-agent-<uid>/sessions/<id>.json`) and is written with
  `0600` permissions.  It stores everything needed to reconnect to a warm
  detached daemon: session id, pid, socket path, auth token, Blender binary,
  start time and log path.
* `SessionManager.ensure_running()` is the on-demand entry point: it re-uses a
  healthy daemon, cleans stale state/sockets left by a crash, or spawns a new
  detached daemon (`start_new_session=True`) so successive CLI invocations
  share one warm Blender process.
* `SessionManager.call()` detects EOF/connection failures, respawns the worker,
  restores the last tracked snapshot (via `session.open`) and returns structured
  recovery metadata.
* This module is MIT and must never import `bpy` or `blender_agent_daemon`.
"""

from __future__ import annotations

import contextlib
import hashlib
import json
import os
import re
import secrets
import shutil
import signal
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

from .client import BlenderClient, BlenderRPCError

SESSION_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
DEFAULT_SESSION = "default"

# Unix-domain socket paths are limited to ~108 bytes (sockaddr_un.sun_path).
# Runtime dirs used by tests/CLIs can easily exceed that, so long paths fall
# back to a deterministic, short `/tmp/ba-<uid>/<digest>.sock` location.
MAX_SOCKET_PATH_BYTES = 100


def _short_socket_root() -> Path:
    return Path(f"/tmp/ba-{os.getuid()}")

_RECORD_FIELDS = (
    "session_id",
    "pid",
    "socket_path",
    "token",
    "blender_bin",
    "started_at",
    "log_file",
    "last_snapshot_path",
)


# ---------------------------------------------------------------------------
# Binary / daemon discovery
# ---------------------------------------------------------------------------


def find_blender_binary(explicit: str | None = None) -> str:
    """Locate the stock Blender binary (BLENDER_BIN > ~/opt/blender/blender > PATH)."""
    candidates: list[str | None] = [
        explicit,
        os.environ.get("BLENDER_BIN"),
        os.path.expanduser("~/opt/blender/blender"),
        shutil.which("blender"),
    ]
    for cand in candidates:
        if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
            return os.path.abspath(cand)
    raise FileNotFoundError(
        "Could not locate stock Blender executable. Set BLENDER_BIN or install to ~/opt/blender/blender."
    )


def _daemon_entry_script() -> str:
    """Resolve the daemon main.py path without importing blender_agent_daemon."""
    src_root = Path(__file__).resolve().parents[1]
    script = src_root / "blender_agent_daemon" / "main.py"
    if not script.is_file():
        raise FileNotFoundError(f"Daemon entry script not found: {script}")
    return str(script)


def _tail_file(path: str | None, limit: int = 2000) -> str:
    if not path:
        return ""
    try:
        text = Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""
    return text[-limit:]


def _resolve_runtime_root(runtime_dir: str | Path | None = None) -> Path:
    """Resolve the blender-agent runtime root.

    An explicit `runtime_dir` is treated like `XDG_RUNTIME_DIR` (the
    `blender-agent` component is appended) unless it already names the
    `blender-agent` root itself.  When unset we fall back to
    `/tmp/blender-agent-<uid>`, matching the documented contract.
    """
    if runtime_dir is not None:
        root = Path(runtime_dir).expanduser()
        return root if root.name == "blender-agent" else root / "blender-agent"
    env_rt = os.environ.get("BLENDER_AGENT_RUNTIME_DIR")
    if env_rt:
        root = Path(env_rt).expanduser()
        return root if root.name == "blender-agent" else root / "blender-agent"
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg:
        return Path(xdg) / "blender-agent"
    return Path(f"/tmp/blender-agent-{os.getuid()}")


# ---------------------------------------------------------------------------
# Process helpers
# ---------------------------------------------------------------------------


def _proc_state(pid: int) -> str | None:
    try:
        raw = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    try:
        return raw.rsplit(")", 1)[1].split()[0]
    except (IndexError, ValueError):
        return None


def _reap_pid(pid: int) -> bool:
    """Best-effort reap of a zombie child.

    Returns True when the child was reaped or is not our direct child
    (ChildProcessError), and False when it is still tearing down (waitpid -> 0).
    """
    try:
        waited, _ = os.waitpid(pid, os.WNOHANG)
        return waited == pid
    except ChildProcessError:
        return True
    except OSError:
        return True


@contextlib.contextmanager
def _session_lock(lock_path: Path):
    """Cross-process exclusive file lock guarding daemon start/stop races."""
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    handle = lock_path.open("a+")
    try:
        try:
            import fcntl
        except ImportError:  # pragma: no cover
            fcntl = None  # type: ignore[assignment]
        if fcntl is not None:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
        yield
    finally:
        try:
            handle.close()
        except OSError:
            pass


def pid_alive(pid: int | None) -> bool:
    """Return True when *pid* exists and is not an already-reaped zombie."""
    if not pid or int(pid) <= 0:
        return False
    pid = int(pid)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    state = _proc_state(pid)
    if state == "Z":
        if not _reap_pid(pid):
            # Multi-threaded Blender child may briefly report Z before the
            # thread group finishes exiting; keep waiting until waitpid reaps it.
            return True
        return False
    return True


def _wait_pid_exit(pid: int, timeout: float) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not pid_alive(pid):
            return True
        time.sleep(0.02)
    return not pid_alive(pid)


def _terminate_pid(pid: int, grace: float = 3.0) -> bool:
    """Terminate a process: SIGTERM, then SIGKILL after *grace* seconds."""
    if not pid_alive(pid):
        return False
    try:
        os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        return False
    except PermissionError:
        return False
    if _wait_pid_exit(pid, grace):
        _reap_pid(pid)
        return True
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except PermissionError:
        return False
    _wait_pid_exit(pid, 2.0)
    _reap_pid(pid)
    return not pid_alive(pid)


def _process_is_our_daemon(pid: int | None, record: dict[str, Any]) -> bool:
    """Guard against PID reuse: only kill processes whose cmdline names our socket."""
    if not pid:
        return False
    try:
        raw = Path(f"/proc/{int(pid)}/cmdline").read_bytes()
    except OSError:
        return False
    args = [part.decode("utf-8", errors="replace") for part in raw.split(b"\0") if part]
    socket_path = record.get("socket_path")
    return bool(socket_path) and socket_path in args


# ---------------------------------------------------------------------------
# Low-level daemon supervisor (backward compatible)
# ---------------------------------------------------------------------------


class DaemonSupervisor:
    """Starts, connects to, and cleanly stops a headless Blender daemon process."""

    def __init__(
        self,
        session_id: str = "default",
        socket_path: str | None = None,
        blender_bin: str | None = None,
        token: str | None = None,
        log_file: str | None = None,
        boot_timeout: float = 20.0,
    ) -> None:
        self.session_id = session_id
        self.blender_bin = find_blender_binary(blender_bin)
        runtime_dir = Path(os.environ.get("XDG_RUNTIME_DIR") or f"/tmp/blender-agent-{os.getuid()}")
        runtime_dir.mkdir(parents=True, exist_ok=True)
        self.socket_path = socket_path or str(runtime_dir / f"ba-{session_id}.sock")
        self.token = token if token is not None else secrets.token_hex(16)
        self.log_file = log_file
        self.boot_timeout = boot_timeout
        self.proc: subprocess.Popen[str] | None = None
        self.boot_ms: float = 0.0

    def start(self, detached: bool = False) -> BlenderClient:
        """Start the daemon and wait until it is ready.

        When *detached* is true the process is placed in a new session
        (`start_new_session=True`) and its stdio is redirected to the log file,
        so it survives the current CLI/invocation process.
        """
        if self.proc is not None and self.proc.poll() is None:
            return self.client()

        Path(self.socket_path).parent.mkdir(parents=True, exist_ok=True)
        if os.path.exists(self.socket_path):
            try:
                os.unlink(self.socket_path)
            except OSError:
                pass

        cmd = [
            self.blender_bin,
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "-P",
            _daemon_entry_script(),
            "--",
            "--socket",
            self.socket_path,
            "--session-id",
            self.session_id,
        ]
        if self.log_file:
            cmd.extend(["--log-file", self.log_file])

        env = os.environ.copy()
        if self.token:
            env["BLENDER_AGENT_TOKEN"] = self.token

        t0 = time.perf_counter()

        if detached:
            log_handle = None
            try:
                if self.log_file:
                    Path(self.log_file).parent.mkdir(parents=True, exist_ok=True)
                    log_handle = open(self.log_file, "a", encoding="utf-8", buffering=1)
                    out_target: Any = log_handle
                else:
                    out_target = subprocess.DEVNULL
                self.proc = subprocess.Popen(
                    cmd,
                    stdin=subprocess.DEVNULL,
                    stdout=out_target,
                    stderr=subprocess.STDOUT,
                    text=True,
                    env=env,
                    start_new_session=True,
                    close_fds=True,
                )
            finally:
                if log_handle is not None:
                    log_handle.close()

            deadline = time.monotonic() + self.boot_timeout
            ready = False
            last_probe_error: Exception | None = None
            while time.monotonic() < deadline:
                if self.proc.poll() is not None:
                    tail = _tail_file(self.log_file)
                    raise RuntimeError(
                        f"Blender daemon exited early (rc={self.proc.returncode}). log_tail={tail!r}"
                    )
                if os.path.exists(self.socket_path):
                    probe = BlenderClient(self.socket_path, token=self.token, timeout=1.0)
                    try:
                        probe.call("session.ping")
                        ready = True
                        break
                    except Exception as exc:  # daemon is still binding/listening
                        last_probe_error = exc
                    finally:
                        probe.close()
                time.sleep(0.02)

            if not ready:
                self.stop()
                raise TimeoutError(
                    f"Blender daemon failed to become READY within {self.boot_timeout}s "
                    f"(last probe error: {last_probe_error!r})"
                )

            self.boot_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            return self.client()

        self.proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )

        deadline = time.monotonic() + self.boot_timeout
        assert self.proc.stdout is not None
        ready = False
        collected_stdout: list[str] = []
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                stderr_out = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(
                    f"Blender daemon exited early (rc={self.proc.returncode}). "
                    f"stdout={''.join(collected_stdout)!r} stderr={stderr_out[-1000:]!r}"
                )
            line = self.proc.stdout.readline()
            if line:
                collected_stdout.append(line)
                if line.startswith("READY "):
                    ready = True
                    break
            else:
                time.sleep(0.01)

        if not ready:
            self.stop()
            raise TimeoutError(f"Blender daemon failed to become READY within {self.boot_timeout}s")

        self.boot_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        for stream in (self.proc.stdout, self.proc.stderr):
            if stream is not None:
                t = threading.Thread(target=lambda s=stream: [None for _ in s], daemon=True)
                t.start()
        return self.client()

    def client(self, timeout: float = 120.0) -> BlenderClient:
        return BlenderClient(self.socket_path, token=self.token, timeout=timeout)

    def stop(self, timeout: float = 5.0) -> None:
        if self.proc is not None and self.proc.poll() is None:
            try:
                with self.client(timeout=2.0) as c:
                    c.call("session.shutdown")
            except Exception:
                pass
            try:
                self.proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=3.0)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=2.0)
            else:
                _reap_pid(self.proc.pid)
        self.proc = None
        if os.path.exists(self.socket_path):
            try:
                os.unlink(self.socket_path)
            except OSError:
                pass

    def __enter__(self) -> BlenderClient:
        return self.start()

    def __exit__(self, *_exc: Any) -> None:
        self.stop()


# ---------------------------------------------------------------------------
# High-level named-session manager
# ---------------------------------------------------------------------------


class SessionManager:
    """Persistent named sessions with on-demand auto-start and crash recovery.

    See the shared contract in `WORKPACKAGES.md`; the public method signatures
    are consumed by the CLI (WP-18) and MCP server (WP-19).
    """

    def __init__(
        self,
        runtime_dir: str | Path | None = None,
        blender_bin: str | None = None,
        boot_timeout: float = 20.0,
        call_timeout: float = 120.0,
    ) -> None:
        self.runtime_root = _resolve_runtime_root(runtime_dir)
        self.sessions_dir = self.runtime_root / "sessions"
        self.sockets_dir = self.runtime_root / "sockets"
        self.logs_dir = self.runtime_root / "logs"
        self.locks_dir = self.runtime_root / "locks"
        for directory in (self.runtime_root, self.sessions_dir, self.sockets_dir, self.logs_dir, self.locks_dir):
            directory.mkdir(parents=True, exist_ok=True)
            try:
                os.chmod(directory, 0o700)
            except OSError:
                pass

        self.blender_bin = find_blender_binary(blender_bin)
        self.boot_timeout = boot_timeout
        self.call_timeout = call_timeout

        # Last snapshot tracked for crash recovery.  Kept per-session, with a
        # public attribute for callers/tests that want to seed it explicitly.
        self.last_snapshot_path: str | None = None
        self._last_snapshots: dict[str, str] = {}

    # -- paths / registry -------------------------------------------------

    @staticmethod
    def validate_session_id(session_id: str) -> str:
        if not isinstance(session_id, str) or not SESSION_ID_RE.match(session_id):
            raise ValueError(
                f"Invalid session id {session_id!r}: use 1-64 characters from [A-Za-z0-9._-] "
                "starting with an alphanumeric character"
            )
        return session_id

    def _record_path(self, session_id: str) -> Path:
        return self.sessions_dir / f"{session_id}.json"

    def _socket_path(self, session_id: str) -> Path:
        path = self.sockets_dir / f"{session_id}.sock"
        if len(os.fsencode(str(path))) <= MAX_SOCKET_PATH_BYTES:
            return path
        digest = hashlib.sha256(
            f"{self.runtime_root}\0{session_id}".encode("utf-8")
        ).hexdigest()[:16]
        short_root = _short_socket_root()
        try:
            short_root.mkdir(parents=True, exist_ok=True, mode=0o700)
            os.chmod(short_root, 0o700)
        except OSError:
            pass
        return short_root / f"{digest}.sock"

    def _log_path(self, session_id: str) -> Path:
        return self.logs_dir / f"{session_id}.log"

    def _lock_path(self, session_id: str) -> Path:
        return self.locks_dir / f"{session_id}.lock"

    def socket_path(self, session_id: str = DEFAULT_SESSION) -> str:
        """Return the socket path that would be used for *session_id*."""
        return str(self._socket_path(self.validate_session_id(session_id)))

    def _read_record(self, session_id: str) -> dict[str, Any] | None:
        path = self._record_path(session_id)
        try:
            raw = path.read_text(encoding="utf-8")
        except OSError:
            return None
        try:
            record = json.loads(raw)
        except (json.JSONDecodeError, ValueError):
            return None
        if not isinstance(record, dict) or record.get("session_id") != session_id:
            return None
        return record

    def _write_record(self, record: dict[str, Any]) -> None:
        session_id = str(record["session_id"])
        path = self._record_path(session_id)
        out_record = {key: record.get(key) for key in _RECORD_FIELDS if key != "last_snapshot_path" or record.get(key) is not None}
        payload = json.dumps(out_record, ensure_ascii=False)
        tmp = self.sessions_dir / f".{session_id}.{os.getpid()}.tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.write(fd, payload.encode("utf-8"))
            os.fsync(fd)
        finally:
            os.close(fd)
        os.replace(tmp, path)
        try:
            os.chmod(path, 0o600)
        except OSError:
            pass

    def _remove_record(self, session_id: str) -> None:
        try:
            self._record_path(session_id).unlink()
        except OSError:
            pass

    # -- health / cleanup -------------------------------------------------

    def _probe(
        self,
        record: dict[str, Any],
        timeout: float = 2.0,
        expect_session: str | None = None,
    ) -> dict[str, Any] | None:
        socket_path = record.get("socket_path")
        if not socket_path or not os.path.exists(str(socket_path)):
            return None
        client = BlenderClient(str(socket_path), token=record.get("token"), timeout=timeout)
        try:
            info = client.call("session.ping", timeout=timeout)
        except Exception:
            return None
        finally:
            client.close()
        if not info.get("pong"):
            return None
        if expect_session is not None and info.get("session_id") != expect_session:
            return None
        return info

    def _cleanup_files(self, record: dict[str, Any], preserve_snapshots: bool = True) -> None:
        session_id = str(record.get("session_id") or "")
        socket_path = record.get("socket_path")
        if socket_path:
            try:
                candidate = Path(str(socket_path)).resolve()
                allowed_parents = {
                    self.sockets_dir.resolve(),
                    self.runtime_root.resolve(),
                    _short_socket_root().resolve(),
                }
                if candidate.parent in allowed_parents and candidate.exists():
                    candidate.unlink()
            except OSError:
                pass
        if session_id:
            self._remove_record(session_id)
        self._cleanup_shm(record, preserve_snapshots=preserve_snapshots)

    def _cleanup_shm(self, record: dict[str, Any], preserve_snapshots: bool = True) -> None:
        session_id = record.get("session_id")
        pid = record.get("pid")
        if not session_id or not pid:
            return
        candidate = Path("/dev/shm/blender-agent") / f"{session_id}-{pid}"
        if not candidate.is_dir():
            return
        if pid_alive(pid):
            return
        # Never delete a snapshot we may need to restore after a crash; an
        # explicit stop/restart is free to clean its own shm directory.
        if preserve_snapshots:
            tracked = {self.last_snapshot_path, *self._last_snapshots.values()}
            for snapshot in tracked:
                if snapshot and Path(os.path.abspath(snapshot)).parent == candidate:
                    return
        shutil.rmtree(candidate, ignore_errors=True)

    def _status_for_record(
        self,
        record: dict[str, Any],
        session_id: str,
        probe_timeout: float = 1.0,
    ) -> dict[str, Any]:
        pid = record.get("pid")
        if pid is not None:
            try:
                pid = int(pid)
            except (TypeError, ValueError):
                pid = None
        socket_path = record.get("socket_path")
        socket_exists = bool(socket_path) and os.path.exists(str(socket_path))
        alive = pid_alive(pid)

        status: dict[str, Any] = {
            "session_id": session_id,
            "pid": pid,
            "socket_path": socket_path,
            "token": record.get("token"),
            "blender_bin": record.get("blender_bin"),
            "started_at": record.get("started_at"),
            "log_file": record.get("log_file"),
            "running": False,
            "healthy": False,
            "stale": True,
            "pid_alive": alive,
            "socket_exists": socket_exists,
            "status": "stale",
        }
        if alive:
            info = self._probe(record, timeout=probe_timeout, expect_session=session_id)
            if info is not None:
                status.update(
                    {
                        "running": True,
                        "healthy": True,
                        "stale": False,
                        "status": "running",
                        "blender_version": info.get("blender_version"),
                        "uptime_s": info.get("uptime_s"),
                        "gpu_backend": info.get("gpu_backend"),
                        "gpu_renderer": info.get("gpu_renderer"),
                    }
                )
            else:
                status["status"] = "unresponsive"
        return status

    # -- public API -------------------------------------------------------

    def ensure_running(self, session_id: str = DEFAULT_SESSION) -> BlenderClient:
        """Return a connected client, reusing or auto-starting the daemon."""
        client, _recovery = self._ensure_running_ex(session_id)
        return client

    def _ensure_running_ex(
        self, session_id: str = DEFAULT_SESSION
    ) -> tuple[BlenderClient, dict[str, Any] | None]:
        """Like :meth:`ensure_running`, but also report whether a dead session was replaced."""
        session_id = self.validate_session_id(session_id)
        with _session_lock(self._lock_path(session_id)):
            return self._ensure_running_unlocked(session_id)

    def _ensure_running_unlocked(
        self, session_id: str
    ) -> tuple[BlenderClient, dict[str, Any] | None]:
        t0 = time.perf_counter()
        record = self._read_record(session_id)
        previous_pid = record.get("pid") if record is not None else None
        replaced = False

        if record is not None:
            persisted_snap = record.get("last_snapshot_path")
            if isinstance(persisted_snap, str) and persisted_snap and session_id not in self._last_snapshots:
                self._last_snapshots[session_id] = persisted_snap
            pid = record.get("pid")
            if pid_alive(pid):
                if self._probe(record, timeout=2.0, expect_session=session_id) is not None:
                    client = BlenderClient(
                        str(record["socket_path"]),
                        token=record.get("token"),
                        timeout=self.call_timeout,
                    )
                    try:
                        client.connect()
                        return client, None
                    except OSError:
                        client.close()
                        if _process_is_our_daemon(pid, record):
                            _terminate_pid(int(pid))
                else:
                    # Alive but unresponsive: only terminate if it is really our
                    # daemon (guards against PID reuse after a reboot).
                    if _process_is_our_daemon(pid, record):
                        _terminate_pid(int(pid))
            self._cleanup_files(record)
            replaced = True
        else:
            # No registry: remove an orphaned socket from a previous crash.
            socket_path = self._socket_path(session_id)
            if socket_path.exists() and not self._socket_has_listener(socket_path):
                try:
                    socket_path.unlink()
                except OSError:
                    pass

        self._start_unlocked(session_id, force_restart=False)
        record = self._read_record(session_id)
        if record is None:
            raise RuntimeError(f"Session {session_id!r} failed to register after start")
        client = BlenderClient(
            str(record["socket_path"]),
            token=record.get("token"),
            timeout=self.call_timeout,
        )
        try:
            client.connect()
        except Exception:
            client.close()
            raise

        recovery = None
        if replaced:
            recovery = {
                "session_id": session_id,
                "old_pid": previous_pid,
                "new_pid": record.get("pid"),
                "cause": "stale_state",
                "recovery_ms": round((time.perf_counter() - t0) * 1000.0, 2),
                "original_error": "previous daemon was not running (stale registry/socket)",
            }
        return client, recovery

    @staticmethod
    def _socket_has_listener(socket_path: Path) -> bool:
        """Cheap check for a live Unix socket (without knowing the token)."""
        import socket as _socket

        sock = _socket.socket(_socket.AF_UNIX, _socket.SOCK_STREAM)
        sock.settimeout(0.2)
        try:
            sock.connect(str(socket_path))
            return True
        except OSError:
            return False
        finally:
            sock.close()

    def start(self, session_id: str = DEFAULT_SESSION, force_restart: bool = False) -> dict[str, Any]:
        """Start (or reuse) the named session and return its status dict."""
        session_id = self.validate_session_id(session_id)
        with _session_lock(self._lock_path(session_id)):
            return self._start_unlocked(session_id, force_restart=force_restart)

    def _start_unlocked(self, session_id: str, force_restart: bool = False) -> dict[str, Any]:
        if force_restart:
            self._stop_unlocked(session_id)
        else:
            record = self._read_record(session_id)
            if record is not None:
                pid = record.get("pid")
                if pid_alive(pid):
                    if self._probe(record, timeout=2.0, expect_session=session_id) is not None:
                        return self.status(session_id)
                    if _process_is_our_daemon(pid, record):
                        _terminate_pid(int(pid))
                self._cleanup_files(record)

        token = secrets.token_hex(16)
        socket_path = self._socket_path(session_id)
        log_file = self._log_path(session_id)

        supervisor = DaemonSupervisor(
            session_id=session_id,
            socket_path=str(socket_path),
            blender_bin=self.blender_bin,
            token=token,
            log_file=str(log_file),
            boot_timeout=self.boot_timeout,
        )

        popen_pid: int | None = None
        try:
            client = supervisor.start(detached=True)
            popen_pid = supervisor.proc.pid if supervisor.proc is not None else None
            try:
                info = client.call("session.info", timeout=10.0)
            finally:
                client.close()
            pid = int(info.get("pid") or popen_pid or 0)
            if pid <= 0:
                raise RuntimeError("Daemon did not report a pid")
        except Exception:
            # We own the fresh process here; make sure it does not leak.
            try:
                supervisor.stop(timeout=2.0)
            except Exception:
                pass
            if popen_pid is not None:
                _terminate_pid(popen_pid)
            try:
                supervisor.proc = None
            except Exception:
                pass
            raise
        finally:
            # Detach the Popen handle so its destructor never complains that
            # the (intentionally persistent) daemon is still running.
            supervisor.proc = None

        record = {
            "session_id": session_id,
            "pid": pid,
            "socket_path": str(socket_path),
            "token": token,
            "blender_bin": self.blender_bin,
            "started_at": time.time(),
            "log_file": str(log_file),
            "last_snapshot_path": self._last_snapshots.get(session_id),
        }
        try:
            self._write_record(record)
        except Exception:
            # Never leak an unregistered daemon if the state file cannot be written.
            _terminate_pid(pid)
            self._cleanup_files(record, preserve_snapshots=False)
            raise
        return self.status(session_id)

    def status(self, session_id: str = DEFAULT_SESSION) -> dict[str, Any]:
        """Return a rich status dict for *session_id* (never raises if missing)."""
        session_id = self.validate_session_id(session_id)
        record = self._read_record(session_id)
        if record is None:
            return {
                "session_id": session_id,
                "pid": None,
                "socket_path": str(self._socket_path(session_id)),
                "token": None,
                "blender_bin": self.blender_bin,
                "started_at": None,
                "log_file": str(self._log_path(session_id)),
                "running": False,
                "healthy": False,
                "stale": False,
                "pid_alive": False,
                "socket_exists": False,
                "status": "not_found",
            }
        return self._status_for_record(record, session_id, probe_timeout=2.0)

    def stop(self, session_id: str = DEFAULT_SESSION) -> bool:
        """Stop a session, remove its registry/socket, and return whether it ran."""
        session_id = self.validate_session_id(session_id)
        with _session_lock(self._lock_path(session_id)):
            return self._stop_unlocked(session_id)

    def _stop_unlocked(self, session_id: str) -> bool:
        record = self._read_record(session_id)
        if record is None:
            return False

        pid = record.get("pid")
        alive = pid_alive(pid)
        ours = alive and _process_is_our_daemon(pid, record)
        healthy = alive and self._probe(record, timeout=1.0, expect_session=session_id) is not None
        was_running = bool(healthy or ours)

        if was_running:
            socket_path = record.get("socket_path")
            token = record.get("token")
            if healthy and socket_path and os.path.exists(str(socket_path)):
                try:
                    with BlenderClient(str(socket_path), token=token, timeout=3.0) as client:
                        client.call("session.shutdown", timeout=3.0)
                except Exception:
                    pass
            if not _wait_pid_exit(int(pid), 2.0 if not healthy else 5.0) and ours:
                _terminate_pid(int(pid), grace=3.0)

        self._cleanup_files(record, preserve_snapshots=False)
        return was_running

    def restart(self, session_id: str = DEFAULT_SESSION) -> dict[str, Any]:
        """Stop then start *session_id* and return the fresh status dict."""
        session_id = self.validate_session_id(session_id)
        self.stop(session_id)
        return self.start(session_id)

    def list_sessions(self) -> list[dict[str, Any]]:
        """List all registered sessions, including stale/dead ones."""
        sessions: list[dict[str, Any]] = []
        try:
            paths = sorted(self.sessions_dir.glob("*.json"))
        except OSError:
            return sessions
        for path in paths:
            session_id = path.stem
            if not SESSION_ID_RE.match(session_id):
                continue
            record = self._read_record(session_id)
            if record is None:
                continue
            sessions.append(self._status_for_record(record, session_id, probe_timeout=0.5))
        return sessions

    def remember_snapshot(self, session_id: str, path: str | Path) -> None:
        """Track a snapshot path to restore after a daemon crash (in-memory + registry)."""
        session_id = self.validate_session_id(session_id)
        resolved = os.path.abspath(os.path.expanduser(str(path)))
        self._last_snapshots[session_id] = resolved
        self.last_snapshot_path = resolved
        record = self._read_record(session_id)
        if record is not None:
            record["last_snapshot_path"] = resolved
            try:
                self._write_record(record)
            except OSError:
                pass

    def _track_snapshot(
        self,
        session_id: str,
        cmd: str,
        params: dict[str, Any] | None,
        result: Any,
    ) -> None:
        candidate: str | None = None
        if isinstance(result, dict):
            if cmd == "snapshot.save" and isinstance(result.get("path"), str):
                candidate = result["path"]
            elif isinstance(result.get("snapshot_path"), str):
                candidate = result["snapshot_path"]
        if not candidate and isinstance(params, dict) and isinstance(params.get("snapshot_path"), str):
            candidate = params["snapshot_path"]
        if candidate:
            self.remember_snapshot(session_id, candidate)

    def call(
        self,
        session_id: str,
        cmd: str,
        params: dict[str, Any] | None = None,
        recover: bool = True,
    ) -> dict[str, Any]:
        """Run one command, auto-starting and (by default) recovering from a crash."""
        session_id = self.validate_session_id(session_id)
        client, stale_recovery = self._ensure_running_ex(session_id)

        # If the daemon from a previous invocation had died, the fresh worker
        # is blank: restore the last tracked snapshot before running the command.
        if stale_recovery is not None:
            restored, restore_error = self._restore_snapshot(client, session_id)
            stale_recovery["restored_snapshot"] = restored
            stale_recovery["restore_error"] = restore_error

        try:
            result = client.call(cmd, params=params, timeout=self.call_timeout)
        except (OSError, json.JSONDecodeError) as exc:
            try:
                client.close()
            except Exception:
                pass
            if not recover:
                raise BlenderRPCError(
                    "CONNECTION_ERROR",
                    f"Lost connection to Blender daemon during '{cmd}': {exc}",
                    {"session_id": session_id, "command": cmd},
                ) from exc
            return self._recover_call(session_id, cmd, params, exc)
        except BlenderRPCError:
            client.close()
            raise
        else:
            client.close()
            self._track_snapshot(session_id, cmd, params, result)
            if stale_recovery is not None:
                return self._attach_recovery(result, stale_recovery)
            return result

    def call_with_recovery(
        self,
        session_id: str,
        cmd: str,
        params: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Alias for :meth:`call` with recovery explicitly enabled."""
        return self.call(session_id, cmd, params=params, recover=True)

    def _restore_snapshot(
        self, client: BlenderClient, session_id: str
    ) -> tuple[str | None, str | None]:
        """Re-open the last tracked snapshot on a fresh daemon."""
        snapshot = self._last_snapshots.get(session_id) or self.last_snapshot_path
        if snapshot and os.path.isfile(snapshot):
            try:
                client.call("session.open", {"path": snapshot}, timeout=self.call_timeout)
                return snapshot, None
            except Exception as exc:  # keep going; the command retry is primary
                return None, str(exc)
        return None, None

    @staticmethod
    def _attach_recovery(result: Any, recovery: dict[str, Any]) -> dict[str, Any]:
        out = dict(result) if isinstance(result, dict) else {"result": result}
        out["_recovered"] = True
        out["_recovery"] = recovery
        return out

    def _recover_call(
        self,
        session_id: str,
        cmd: str,
        params: dict[str, Any] | None,
        original_error: BaseException,
    ) -> dict[str, Any]:
        t0 = time.perf_counter()

        # Discard the dead daemon's state/socket (only killing a verified
        # daemon, never a foreign process that happens to reuse the PID).
        record = self._read_record(session_id)
        if record is not None:
            pid = record.get("pid")
            if pid_alive(pid) and _process_is_our_daemon(pid, record):
                _terminate_pid(int(pid))
            self._cleanup_files(record)

        self.start(session_id)
        record = self._read_record(session_id)
        new_pid = record.get("pid") if record else None

        client = self.ensure_running(session_id)
        restored, restore_error = self._restore_snapshot(client, session_id)

        try:
            result = client.call(cmd, params=params, timeout=self.call_timeout)
        except (OSError, json.JSONDecodeError) as exc:
            client.close()
            raise BlenderRPCError(
                "RECOVERY_FAILED",
                f"Daemon crashed again while retrying '{cmd}': {exc}",
                {
                    "session_id": session_id,
                    "command": cmd,
                    "original_error": f"{type(original_error).__name__}: {original_error}",
                },
            ) from exc
        except BlenderRPCError:
            client.close()
            raise
        else:
            client.close()

        self._track_snapshot(session_id, cmd, params, result)
        recovery = {
            "session_id": session_id,
            "new_pid": new_pid,
            "restored_snapshot": restored,
            "restore_error": restore_error,
            "recovery_ms": round((time.perf_counter() - t0) * 1000.0, 2),
            "original_error": f"{type(original_error).__name__}: {original_error}",
        }
        return self._attach_recovery(result, recovery)
