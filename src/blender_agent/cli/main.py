"""Command-line interface (`ba`) for blender-agent (MIT).

The CLI is a thin, typed front-end over the JSON-RPC daemon. Command names,
help text, examples, and `--key value` coercion all come from
`SPEC_REGISTRY` (the single source of truth), never from a hand-maintained
copy. It never imports Blender (`bpy`) or `blender_agent_daemon`.

Typical usage::

    ba session.ping
    ba --session work session.reset --width 320 --height 180 --samples 4
    ba object.create --json '{"type": "cube", "name": "Box"}'
    ba commands --category session
    ba describe session.ping
    ba daemon start --session work
    ba mcp --session work

The CLI auto-starts a persistent daemon through
`blender_agent.supervisor.SessionManager` (WP-17) when available. On an
isolated branch where WP-17 is not merged yet, a minimal compatible fallback
implements the same `SessionManager` contract locally; the fallback is only
for development/tests and is replaced automatically once WP-17 lands.
"""

from __future__ import annotations

import contextlib
import hashlib
import inspect
import json
import math
import os
import re
import secrets
import signal
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterator, Sequence

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY
from blender_agent_spec.schema import CommandSpec, validate_params

try:  # WP-17 owns the real implementation.
    from blender_agent.supervisor import SessionManager as _SessionManager
except ImportError:  # pragma: no cover - exercised only before WP-17 merges
    _SessionManager = None


EXIT_RUNTIME = 1
EXIT_USAGE = 2

_TRUE_WORDS = frozenset({"1", "true", "yes", "on", "y"})
_FALSE_WORDS = frozenset({"0", "false", "no", "off", "n"})
_INT_RE = re.compile(r"^[+-]?\d+$")


# ---------------------------------------------------------------------------
# Errors
# ---------------------------------------------------------------------------


class _UsageError(Exception):
    """Bad CLI usage or locally-invalid parameters (exit code 2)."""

    def __init__(
        self,
        message: str,
        code: str = ErrorCode.VALIDATION_ERROR,
        details: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.details = details or {}


class _RuntimeCLIError(Exception):
    """Connection / daemon failure (exit code 1)."""

    def __init__(
        self,
        code: str,
        message: str,
        details: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.details = details or {}


# ---------------------------------------------------------------------------
# Minimal SessionManager fallback (WP-17 contract)
# ---------------------------------------------------------------------------


def _runtime_root() -> Path:
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg:
        return Path(xdg).expanduser() / "blender-agent"
    return Path(f"/tmp/blender-agent-{os.getuid()}")


def _safe_session(session_id: str) -> str:
    safe = re.sub(r"[^A-Za-z0-9_.-]", "_", session_id)
    return safe or "default"


def _pid_alive(pid: int | None) -> bool:
    if not isinstance(pid, int) or pid <= 1:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    try:
        stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace")
        if stat[stat.rfind(")") + 2 :][:1] == "Z":
            return False  # Exited but not yet reaped by its parent.
    except OSError:
        pass
    return True


def _looks_like_daemon(pid: int, socket_path: str, session_id: str) -> bool:
    """Best-effort guard against PID reuse before signalling a stale daemon."""
    try:
        raw = Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return True  # No /proc: trust the state file rather than leak a daemon.
    parts = [p.decode("utf-8", "replace") for p in raw.split(b"\x00") if p]
    if not parts:
        return False
    if "blender" not in Path(parts[0]).name.lower():
        return False
    return socket_path in parts or session_id in parts


def _terminate_pid(pid: int | None, grace: float = 3.0) -> None:
    if not _pid_alive(pid):
        return
    assert pid is not None
    for sig, wait in ((signal.SIGTERM, grace), (signal.SIGKILL, 2.0)):
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            return
        deadline = time.monotonic() + wait
        while time.monotonic() < deadline:
            if not _pid_alive(pid):
                return
            time.sleep(0.02)


_DETACHED_PROCS: dict[str, subprocess.Popen[Any]] = {}


def _tail(path: Path, limit: int = 2000) -> str:
    try:
        data = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""
    return data[-limit:]


def _daemon_entry_script() -> str:
    import blender_agent

    script = Path(blender_agent.__file__).resolve().parents[1] / "blender_agent_daemon" / "main.py"
    if not script.is_file():
        raise FileNotFoundError(f"Daemon entry script not found: {script}")
    return str(script)


@contextlib.contextmanager
def _file_lock(path: Path) -> Iterator[None]:
    path.parent.mkdir(parents=True, exist_ok=True)
    handle = path.open("a+")
    try:
        try:
            import fcntl
        except ImportError:  # pragma: no cover - Linux in practice
            fcntl = None  # type: ignore[assignment]
        if fcntl is not None:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
        yield
    finally:
        handle.close()


class _FallbackSessionManager:
    """Development fallback implementing the shared SessionManager contract.

    Detached daemons persist under `$XDG_RUNTIME_DIR/blender-agent`, with a
    `0600` JSON state file per session, health checks, stale cleanup, and
    SIGTERM/SIGKILL escalation on stop. Replaced by WP-17's implementation when
    that branch is merged.
    """

    boot_timeout = 30.0

    def __init__(self, runtime_dir: str | Path | None = None, blender_bin: str | None = None) -> None:
        self.runtime_dir = Path(runtime_dir).expanduser() if runtime_dir else _runtime_root()
        self.blender_bin = blender_bin
        self.sessions_dir = self.runtime_dir / "sessions"
        self.logs_dir = self.runtime_dir / "logs"
        self.locks_dir = self.runtime_dir / "locks"
        for directory in (self.sessions_dir, self.logs_dir, self.locks_dir):
            directory.mkdir(parents=True, exist_ok=True)
            try:
                os.chmod(directory, 0o700)
            except OSError:
                pass

    # -- paths / state -----------------------------------------------------

    def _socket_path(self, session_id: str) -> Path:
        safe = _safe_session(session_id)
        candidate = self.runtime_dir / f"ba-{safe}.sock"
        # AF_UNIX paths are limited to ~108 bytes; fall back to a short hashed
        # name under /tmp for long XDG_RUNTIME_DIR values (common under pytest).
        if len(os.fsencode(str(candidate))) > 100:
            digest = hashlib.sha256(f"{self.runtime_dir}|{safe}".encode()).hexdigest()[:16]
            candidate = Path(f"/tmp/ba-{os.getuid()}-{digest}.sock")
        return candidate

    def _state_path(self, session_id: str) -> Path:
        return self.sessions_dir / f"{_safe_session(session_id)}.json"

    def _log_path(self, session_id: str) -> Path:
        return self.logs_dir / f"{_safe_session(session_id)}.log"

    def _lock_path(self, session_id: str) -> Path:
        return self.locks_dir / f"{_safe_session(session_id)}.lock"

    def _read_state(self, session_id: str) -> dict[str, Any] | None:
        path = self._state_path(session_id)
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return None
        return data if isinstance(data, dict) else None

    def _write_state(self, state: dict[str, Any]) -> None:
        path = self._state_path(str(state["session_id"]))
        tmp = path.with_suffix(path.suffix + ".tmp")
        tmp.write_text(json.dumps(state, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)

    def _remove_state(self, session_id: str) -> None:
        with contextlib.suppress(OSError):
            self._state_path(session_id).unlink()

    def _reap(self, session_id: str) -> None:
        process = _DETACHED_PROCS.pop(_safe_session(session_id), None)
        if process is None:
            return
        try:
            process.wait(timeout=3.0)
        except Exception:
            with contextlib.suppress(Exception):
                process.kill()
                process.wait(timeout=2.0)

    # -- health ------------------------------------------------------------

    @staticmethod
    def _connect_checked(state: dict[str, Any]) -> tuple[BlenderClient | None, dict[str, Any] | None]:
        sock = state.get("socket_path")
        pid = state.get("pid")
        if not isinstance(sock, str) or not _pid_alive(pid) or not os.path.exists(sock):
            return None, None
        client = BlenderClient(sock, token=state.get("token"), timeout=2.0)
        try:
            client.connect()
            ping = client.call("session.ping", timeout=2.0)
            return client, ping
        except Exception:
            client.close()
            return None, None

    def _cleanup(self, session_id: str, state: dict[str, Any] | None) -> None:
        state = state or {}
        sock = state.get("socket_path") or str(self._socket_path(session_id))
        pid = state.get("pid")
        if _pid_alive(pid) and _looks_like_daemon(int(pid), str(sock), str(state.get("session_id") or session_id)):
            _terminate_pid(int(pid))
        for path in (Path(str(sock)), self._state_path(session_id)):
            with contextlib.suppress(OSError):
                path.unlink()
        self._reap(session_id)

    # -- lifecycle ---------------------------------------------------------

    def _spawn(self, session_id: str) -> tuple[dict[str, Any], dict[str, Any]]:
        attr = _safe_session(session_id)
        socket_path = self._socket_path(session_id)
        log_file = self._log_path(session_id)
        token = secrets.token_hex(16)
        blender_bin = find_blender_binary(self.blender_bin)
        entry = _daemon_entry_script()

        if socket_path.exists():
            with contextlib.suppress(OSError):
                socket_path.unlink()

        cmd = [
            blender_bin,
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "-P",
            entry,
            "--",
            "--socket",
            str(socket_path),
            "--session-id",
            attr,
            "--log-file",
            str(log_file),
        ]
        env = os.environ.copy()
        env["BLENDER_AGENT_TOKEN"] = token
        started_at = time.time()
        t0 = time.perf_counter()
        boot_log = self.logs_dir / f"{attr}.stderr.log"
        with boot_log.open("wb") as stderr_handle:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=stderr_handle,
                env=env,
                start_new_session=True,
                close_fds=True,
            )
        _DETACHED_PROCS[attr] = proc

        probe_state = {"socket_path": str(socket_path), "token": token, "pid": proc.pid}
        ping: dict[str, Any] | None = None
        deadline = time.monotonic() + self.boot_timeout
        try:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(
                        f"Blender daemon exited early (rc={proc.returncode}). log: {_tail(log_file)!r}"
                    )
                client, result = self._connect_checked(probe_state)
                if client is not None:
                    client.close()
                    ping = result
                    break
                time.sleep(0.05)
            if ping is None:
                raise TimeoutError(f"Blender daemon was not READY within {self.boot_timeout}s")
        except Exception:
            _terminate_pid(proc.pid, grace=1.0)
            self._reap(session_id)
            with contextlib.suppress(OSError):
                socket_path.unlink()
            raise

        state = {
            "session_id": attr,
            "pid": proc.pid,
            "socket_path": str(socket_path),
            "token": token,
            "blender_bin": blender_bin,
            "started_at": started_at,
            "log_file": str(log_file),
        }
        self._write_state(state)
        state["boot_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
        return state, ping or {}

    def _status_dict(self, state: dict[str, Any], ping: dict[str, Any] | None) -> dict[str, Any]:
        pid = state.get("pid")
        alive = _pid_alive(pid)
        started = state.get("started_at")
        out: dict[str, Any] = {
            "session_id": state.get("session_id"),
            "running": ping is not None,
            "pid": pid if alive else None,
            "socket_path": state.get("socket_path"),
            "started_at": started,
            "uptime_s": round(time.time() - float(started), 3) if ping and started else None,
            "blender_bin": state.get("blender_bin"),
            "log_file": state.get("log_file"),
            "blender_version": (ping or {}).get("blender_version") if ping else None,
        }
        if "boot_ms" in state:
            out["boot_ms"] = state["boot_ms"]
        return out

    def start(self, session_id: str = "default", force_restart: bool = False) -> dict[str, Any]:
        with _file_lock(self._lock_path(session_id)):
            state = self._read_state(session_id)
            if state is not None:
                if not force_restart:
                    client, ping = self._connect_checked(state)
                    if client is not None:
                        client.close()
                        return self._status_dict(state, ping)
                self._cleanup(session_id, state)
            state, ping = self._spawn(session_id)
            return self._status_dict(state, ping)

    def ensure_running(self, session_id: str = "default") -> BlenderClient:
        state = self._read_state(session_id)
        if state is not None:
            client, _ping = self._connect_checked(state)
            if client is not None:
                return client
            self._cleanup(session_id, state)

        with _file_lock(self._lock_path(session_id)):
            state = self._read_state(session_id)
            if state is not None:
                client, _ping = self._connect_checked(state)
                if client is not None:
                    return client
                self._cleanup(session_id, state)
            self._spawn(session_id)

        state = self._read_state(session_id)
        if state is None:
            raise RuntimeError(f"Daemon state for session {session_id!r} disappeared during start")
        return BlenderClient(str(state["socket_path"]), token=state.get("token"))

    def status(self, session_id: str = "default") -> dict[str, Any]:
        state = self._read_state(session_id)
        socket_path = str(self._socket_path(session_id))
        if state is None:
            return {
                "session_id": session_id,
                "running": False,
                "pid": None,
                "socket_path": socket_path,
                "started_at": None,
                "uptime_s": None,
                "blender_bin": None,
                "log_file": None,
                "blender_version": None,
            }
        client, ping = self._connect_checked(state)
        if client is not None:
            client.close()
        return self._status_dict(state, ping)

    def stop(self, session_id: str = "default") -> bool:
        state = self._read_state(session_id)
        if state is None:
            return False
        pid = state.get("pid")
        if _pid_alive(pid):
            client, _ping = self._connect_checked(state)
            if client is not None:
                try:
                    client.call("session.shutdown", timeout=5.0)
                except Exception:
                    pass
                finally:
                    client.close()
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline and _pid_alive(pid):
                time.sleep(0.02)
            if _pid_alive(pid):
                _terminate_pid(pid)
        sock = state.get("socket_path") or str(self._socket_path(session_id))
        for path in (Path(str(sock)), self._state_path(session_id)):
            with contextlib.suppress(OSError):
                path.unlink()
        self._reap(session_id)
        return True

    def restart(self, session_id: str = "default") -> dict[str, Any]:
        self.stop(session_id)
        return self.start(session_id)

    def list_sessions(self) -> list[dict[str, Any]]:
        sessions: list[dict[str, Any]] = []
        for path in sorted(self.sessions_dir.glob("*.json")):
            try:
                state = json.loads(path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError):
                continue
            if not isinstance(state, dict):
                continue
            session_id = str(state.get("session_id") or path.stem)
            try:
                sessions.append(self.status(session_id))
            except Exception:
                sessions.append(
                    {
                        "session_id": session_id,
                        "running": False,
                        "pid": state.get("pid"),
                        "socket_path": state.get("socket_path"),
                    }
                )
        return sessions

    def call(
        self,
        session_id: str,
        cmd: str,
        params: dict[str, Any] | None = None,
        recover: bool = True,
    ) -> dict[str, Any]:
        client = self.ensure_running(session_id)
        try:
            return client.call(cmd, params)
        except BlenderRPCError:
            raise
        except (ConnectionError, OSError, TimeoutError):
            client.close()
            if not recover:
                raise
            state = self._read_state(session_id)
            self._cleanup(session_id, state)
            client = self.ensure_running(session_id)
            try:
                return client.call(cmd, params)
            finally:
                client.close()
        finally:
            with contextlib.suppress(Exception):
                client.close()


# ---------------------------------------------------------------------------
# CLI option parsing
# ---------------------------------------------------------------------------


@dataclass
class _Options:
    session: str = "default"
    socket: str | None = None
    token: str | None = None
    runtime_dir: str | None = None
    blender_bin: str | None = None
    pretty: bool = False


_GLOBAL_VALUE_OPTIONS: tuple[tuple[str, str], ...] = (
    ("--session", "session"),
    ("-s", "session"),
    ("--socket", "socket"),
    ("--token", "token"),
    ("--runtime-dir", "runtime_dir"),
    ("--blender-bin", "blender_bin"),
)


def _match_option(arg: str, name: str) -> tuple[bool, str | None]:
    if arg == name:
        return True, None
    if arg.startswith(name + "="):
        return True, arg[len(name) + 1 :]
    return False, None


def _validate_session_name(session_id: str) -> None:
    if not session_id or "/" in session_id or "\\" in session_id or "\x00" in session_id:
        raise _UsageError(f"Invalid session name: {session_id!r}")


def _take_option_value(args: Sequence[str], index: int, inline: str | None, flag: str) -> tuple[str, int]:
    if inline is not None:
        return inline, index
    index += 1
    if index >= len(args):
        raise _UsageError(f"Option {flag} requires a value")
    return args[index], index


def _parse_global(args: Sequence[str]) -> tuple[_Options, list[str], str | None]:
    opts = _Options()
    i = 0
    while i < len(args):
        arg = args[i]
        if arg in ("-h", "--help"):
            return opts, list(args[i:]), "help"
        if arg == "--version":
            return opts, list(args[i:]), "version"
        if arg == "--pretty":
            opts.pretty = True
            i += 1
            continue
        matched_any = False
        for flag, attr in _GLOBAL_VALUE_OPTIONS:
            matched, inline = _match_option(arg, flag)
            if not matched:
                continue
            value, i = _take_option_value(args, i, inline, flag)
            setattr(opts, attr, value)
            i += 1
            matched_any = True
            break
        if matched_any:
            continue
        if arg.startswith("-"):
            raise _UsageError(f"Unknown global option: {arg}")
        break
    return opts, list(args[i:]), None


def _strip_late_globals(args: Sequence[str], opts: _Options) -> list[str]:
    """Allow global flags after the command too (e.g. `ba daemon start --session x`)."""
    out: list[str] = []
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == "--pretty":
            opts.pretty = True
            i += 1
            continue
        matched_any = False
        for flag, attr in _GLOBAL_VALUE_OPTIONS:
            matched, inline = _match_option(arg, flag)
            if not matched:
                continue
            value, i = _take_option_value(args, i, inline, flag)
            setattr(opts, attr, value)
            i += 1
            matched_any = True
            break
        if matched_any:
            continue
        out.append(arg)
        i += 1
    _validate_session_name(opts.session)
    return out


# ---------------------------------------------------------------------------
# JSON Schema-driven parameter coercion
# ---------------------------------------------------------------------------


def _schema_types(schema: dict[str, Any] | None) -> list[str]:
    if not isinstance(schema, dict):
        return []
    types: list[str] = []
    declared = schema.get("type")
    if isinstance(declared, str):
        types.append(declared)
    elif isinstance(declared, list):
        types.extend(t for t in declared if isinstance(t, str))
    for key in ("anyOf", "oneOf"):
        for branch in schema.get(key) or []:
            for branch_type in _schema_types(branch):
                if branch_type not in types:
                    types.append(branch_type)
    return types


def _deref_object_schema(schema: dict[str, Any] | None) -> dict[str, Any] | None:
    if not isinstance(schema, dict):
        return None
    if "properties" in schema or "additionalProperties" in schema:
        return schema
    for key in ("anyOf", "oneOf"):
        for branch in schema.get(key) or []:
            if isinstance(branch, dict) and ("properties" in branch or "additionalProperties" in branch):
                return branch
    return schema


def _resolve_param_schema(root: dict[str, Any], parts: Sequence[str]) -> tuple[dict[str, Any] | None, bool]:
    """Return (schema, known) for a possibly-dotted parameter path."""
    current: dict[str, Any] | None = root
    for part in parts:
        current = _deref_object_schema(current)
        if current is None:
            return None, False
        properties = current.get("properties")
        if isinstance(properties, dict) and part in properties:
            current = properties[part]
            continue
        additional = current.get("additionalProperties")
        if isinstance(additional, dict):
            current = additional
            continue
        if isinstance(properties, dict) and properties:
            return None, False
        if additional is False:
            return None, False
        return None, True
    return current, True


def _coerce_value(raw: str, schema: dict[str, Any] | None, key: str) -> Any:
    types = _schema_types(schema)
    if not types:
        try:
            return json.loads(raw)
        except (json.JSONDecodeError, TypeError):
            return raw

    stripped = raw.strip()
    for value_type in types:
        try:
            if value_type == "null":
                if stripped.lower() in ("null", "none", "~", ""):
                    return None
            elif value_type == "string":
                return raw
            elif value_type == "integer":
                if _INT_RE.match(stripped):
                    return int(stripped)
            elif value_type == "number":
                number = float(stripped)
                if math.isfinite(number):
                    return number
            elif value_type == "boolean":
                lowered = stripped.lower()
                if lowered in _TRUE_WORDS:
                    return True
                if lowered in _FALSE_WORDS:
                    return False
            elif value_type == "array":
                parsed = json.loads(raw)
                if isinstance(parsed, list):
                    return parsed
            elif value_type == "object":
                parsed = json.loads(raw)
                if isinstance(parsed, dict):
                    return parsed
        except (ValueError, TypeError, json.JSONDecodeError):
            continue

    expected = ", ".join(types) or "JSON"
    raise _UsageError(f"Invalid value for --{key}: expected {expected}, got {raw!r}")


def _set_param_path(params: dict[str, Any], parts: Sequence[str], value: Any) -> None:
    current = params
    for part in parts[:-1]:
        nested = current.get(part)
        if not isinstance(nested, dict):
            nested = {}
            current[part] = nested
        current = nested
    current[parts[-1]] = value


def _deep_merge(base: dict[str, Any], extra: dict[str, Any]) -> None:
    for key, value in extra.items():
        existing = base.get(key)
        if isinstance(value, dict) and isinstance(existing, dict):
            _deep_merge(existing, value)
        else:
            base[key] = value


def _parse_params(spec: CommandSpec, args: Sequence[str]) -> dict[str, Any]:
    params: dict[str, Any] = {}
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == "--json" or arg.startswith("--json="):
            _matched, inline = _match_option(arg, "--json")
            raw, i = _take_option_value(args, i, inline, "--json")
            if raw == "-":
                raw = sys.stdin.read()
            try:
                payload = json.loads(raw)
            except json.JSONDecodeError as exc:
                raise _UsageError(f"Invalid JSON passed to --json: {exc}") from exc
            if not isinstance(payload, dict):
                raise _UsageError("--json must contain a JSON object of parameters")
            _deep_merge(params, payload)
            i += 1
            continue

        if arg.startswith("--"):
            key, equals, inline = arg[2:].partition("=")
            parts = key.split(".")
            if not key or any(not part for part in parts):
                raise _UsageError(f"Invalid parameter flag: {arg}")
            schema, known = _resolve_param_schema(spec.params_schema, parts)
            if not known:
                raise _UsageError(
                    f"Unknown parameter --{key} for command '{spec.name}'",
                    details={"command": spec.name, "parameter": key},
                )
            if equals:
                raw = inline
            else:
                next_value = args[i + 1] if i + 1 < len(args) else None
                if next_value is not None and not (next_value.startswith("--") and len(next_value) > 2):
                    raw = next_value
                    i += 1
                elif "boolean" in _schema_types(schema):
                    raw = "true"
                else:
                    raise _UsageError(f"Parameter --{key} requires a value")
            _set_param_path(params, parts, _coerce_value(raw, schema, key))
            i += 1
            continue

        raise _UsageError(f"Unexpected argument: {arg}")

    return params


# ---------------------------------------------------------------------------
# Output helpers
# ---------------------------------------------------------------------------


def _emit(payload: Any, pretty: bool, stream: Any = None) -> None:
    stream = stream or sys.stdout
    if pretty:
        text = json.dumps(payload, indent=2, sort_keys=False, ensure_ascii=False)
    else:
        text = json.dumps(payload, separators=(",", ":"), ensure_ascii=False)
    print(text, file=stream)


def _emit_error(
    code: str,
    message: str,
    details: dict[str, Any] | None,
    pretty: bool,
) -> None:
    error: dict[str, Any] = {"code": code, "message": message}
    if details:
        error["details"] = details
    _emit({"ok": False, "error": error}, pretty, stream=sys.stderr)


def _version() -> str:
    try:
        from importlib.metadata import version

        return version("blender-agent")
    except Exception:
        return "0.1.0"


# ---------------------------------------------------------------------------
# Daemon connection
# ---------------------------------------------------------------------------


def _new_manager(opts: _Options) -> Any:
    manager_cls = _SessionManager or _FallbackSessionManager
    try:
        parameters = inspect.signature(manager_cls).parameters
    except (TypeError, ValueError):
        parameters = {}
    kwargs: dict[str, Any] = {}
    if "runtime_dir" in parameters and opts.runtime_dir:
        kwargs["runtime_dir"] = opts.runtime_dir
    if "blender_bin" in parameters and opts.blender_bin:
        kwargs["blender_bin"] = opts.blender_bin
    return manager_cls(**kwargs)


def _token_roots(opts: _Options) -> list[Path]:
    roots: list[Path] = []
    if opts.runtime_dir:
        roots.append(Path(opts.runtime_dir).expanduser())
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg:
        roots.append(Path(xdg).expanduser() / "blender-agent")
    roots.append(Path(f"/tmp/blender-agent-{os.getuid()}"))
    return roots


def _discover_token(socket_path: str, opts: _Options) -> str | None:
    target = os.path.abspath(os.path.expanduser(socket_path))
    for root in _token_roots(opts):
        sessions_dir = root if root.name == "sessions" else root / "sessions"
        for state_file in sorted(sessions_dir.glob("*.json")):
            try:
                state = json.loads(state_file.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError):
                continue
            if not isinstance(state, dict):
                continue
            state_socket = state.get("socket_path")
            if isinstance(state_socket, str) and os.path.abspath(state_socket) == target:
                token = state.get("token")
                return token if isinstance(token, str) else None
    return None


def _run_remote(opts: _Options, cmd: str, params: dict[str, Any]) -> dict[str, Any]:
    if opts.socket:
        token = opts.token or os.environ.get("BLENDER_AGENT_TOKEN") or _discover_token(opts.socket, opts)
        client = BlenderClient(opts.socket, token=token)
        try:
            client.connect()
            return client.call(cmd, params)
        except BlenderRPCError:
            raise
        except (ConnectionError, OSError, TimeoutError) as exc:
            raise _RuntimeCLIError(
                "CONNECTION_ERROR",
                f"Could not connect to Blender daemon at {opts.socket}: {exc}",
                {"socket_path": opts.socket},
            ) from exc
        finally:
            with contextlib.suppress(Exception):
                client.close()

    try:
        manager = _new_manager(opts)
        client = manager.ensure_running(opts.session)
    except Exception as exc:
        raise _RuntimeCLIError(
            "DAEMON_START_FAILED",
            f"Could not start Blender daemon for session '{opts.session}': {exc}",
            {"session_id": opts.session},
        ) from exc

    try:
        if opts.token is not None and getattr(client, "token", None) != opts.token:
            socket_path = getattr(client, "socket_path", None)
            with contextlib.suppress(Exception):
                client.close()
            if not socket_path:
                raise _RuntimeCLIError("CONNECTION_ERROR", "Session client has no socket path for token override")
            client = BlenderClient(socket_path, token=opts.token)
        return client.call(cmd, params)
    except BlenderRPCError:
        raise
    except (ConnectionError, OSError, TimeoutError) as exc:
        raise _RuntimeCLIError(
            "CONNECTION_ERROR",
            f"Lost connection to Blender daemon for session '{opts.session}': {exc}",
            {"session_id": opts.session},
        ) from exc
    finally:
        with contextlib.suppress(Exception):
            client.close()


# ---------------------------------------------------------------------------
# Help formatting
# ---------------------------------------------------------------------------


def _format_type(schema: dict[str, Any] | None) -> str:
    types = _schema_types(schema)
    if not types:
        return "any"
    return "|".join(types)


def _format_param(name: str, schema: dict[str, Any], required: bool) -> str:
    details: list[str] = [_format_type(schema), "required" if required else "optional"]
    if "default" in schema:
        details.append(f"default={json.dumps(schema['default'], ensure_ascii=False)}")
    if "enum" in schema:
        details.append("one of " + json.dumps(schema["enum"], ensure_ascii=False))
    bounds: list[str] = []
    if "minimum" in schema:
        bounds.append(f"min={schema['minimum']}")
    if "maximum" in schema:
        bounds.append(f"max={schema['maximum']}")
    if bounds:
        details.append(", ".join(bounds))
    description = schema.get("description")
    suffix = f" - {description}" if description else ""
    return f"  {name} ({'; '.join(details)}){suffix}"


def _format_spec(spec: CommandSpec) -> str:
    lines = [
        f"{spec.name} - {spec.summary}",
        "",
        spec.description.strip(),
        "",
        f"Category: {spec.category}",
        f"Mutating: {'yes' if spec.mutating else 'no'}",
        f"Returns image: {'yes' if spec.returns_image else 'no'}",
        "",
        f"Usage: ba {spec.name} [--json '<json>'] [--param value ...]",
        "",
        "Parameters:",
    ]
    properties = spec.params_schema.get("properties") or {}
    required = set(spec.params_schema.get("required") or [])
    if properties:
        for name, schema in properties.items():
            if isinstance(schema, dict):
                lines.append(_format_param(name, schema, name in required))
    else:
        lines.append("  (none)")

    result_properties = spec.result_schema.get("properties") or {}
    if result_properties:
        result_required = set(spec.result_schema.get("required") or [])
        lines.extend(["", "Result fields:"])
        for name, schema in result_properties.items():
            if isinstance(schema, dict):
                marker = "required" if name in result_required else "optional"
                description = schema.get("description")
                suffix = f" - {description}" if description else ""
                lines.append(f"  {name} ({_format_type(schema)}; {marker}){suffix}")

    if spec.examples:
        lines.extend(["", "Examples:"])
        for example in spec.examples:
            example_params = example.get("params", {}) if isinstance(example, dict) else {}
            note = example.get("note") if isinstance(example, dict) else None
            suffix = f"  # {note}" if note else ""
            lines.append(f"  ba {spec.name} --json '{json.dumps(example_params, ensure_ascii=False)}'{suffix}")

    return "\n".join(lines)


def _print_help() -> None:
    lines = [
        "blender-agent CLI",
        "",
        "Usage:",
        "  ba [--session NAME] [--socket PATH] [--token TOKEN] [--pretty] <command> [--json '<json>' | --key value ...]",
        "  ba commands [--category CAT] [--json]",
        "  ba describe <command> [--json]",
        "  ba daemon <start|stop|status|restart|list> [--session NAME]",
        "  ba mcp [--session NAME]",
        "",
        "Options:",
        "  --session NAME    Persistent daemon session (default: default)",
        "  --socket PATH     Connect to an explicit daemon socket instead of managing a session",
        "  --token TOKEN     Authentication token for the daemon",
        "  --runtime-dir DIR Runtime directory for session state (default: $XDG_RUNTIME_DIR/blender-agent)",
        "  --pretty          Indent JSON output",
        "  -h, --help        Show help",
        "  --version         Show version",
        "",
        f"Commands ({len(SPEC_REGISTRY.names())}):",
    ]
    for category, specs in SPEC_REGISTRY.by_category().items():
        lines.append(f"  {category}:")
        for spec in specs:
            lines.append(f"    {spec.name:<28} {spec.summary}")
    print("\n".join(lines))


def _print_daemon_help() -> None:
    lines = [
        "Usage: ba daemon <start|stop|status|restart|list> [--session NAME]",
        "",
        "  start    Start a persistent detached daemon if not already running",
        "  stop     Gracefully stop the daemon for the session",
        "  status   Report daemon health and PID",
        "  restart  Stop and start the daemon",
        "  list     List known sessions",
    ]
    print("\n".join(lines))

# ---------------------------------------------------------------------------
# Subcommands
# ---------------------------------------------------------------------------


def _cmd_commands(opts: _Options, tail: Sequence[str]) -> int:
    category: str | None = None
    json_output = False
    i = 0
    while i < len(tail):
        arg = tail[i]
        if arg == "--json":
            json_output = True
            i += 1
            continue
        matched, inline = _match_option(arg, "--category")
        if not matched:
            matched, inline = _match_option(arg, "-c")
        if matched:
            category, i = _take_option_value(tail, i, inline, "--category")
            i += 1
            continue
        if arg in ("-h", "--help"):
            print("Usage: ba commands [--category CAT] [--json]")
            return 0
        raise _UsageError(f"Unexpected argument for 'commands': {arg}")

    specs = SPEC_REGISTRY.all()
    if category is not None:
        specs = [spec for spec in specs if spec.category == category]

    if json_output:
        _emit(
            {
                "count": len(specs),
                "names": [spec.name for spec in specs],
                "commands": [spec.to_dict() for spec in specs],
            },
            opts.pretty,
        )
        return 0

    for spec in specs:
        print(f"{spec.name}	{spec.category}	{spec.summary}")
    return 0


def _cmd_describe(opts: _Options, tail: Sequence[str]) -> int:
    json_output = False
    name: str | None = None
    for arg in tail:
        if arg == "--json":
            json_output = True
            continue
        if arg in ("-h", "--help"):
            print("Usage: ba describe <command> [--json]")
            return 0
        if arg.startswith("-"):
            raise _UsageError(f"Unexpected option for 'describe': {arg}")
        if name is not None:
            raise _UsageError(f"Unexpected argument for 'describe': {arg}")
        name = arg
    if not name:
        raise _UsageError("Usage: ba describe <command> [--json]")

    spec = SPEC_REGISTRY.get(name)
    if spec is None:
        raise _UsageError(
            f"Unknown command: {name}",
            code=ErrorCode.UNKNOWN_COMMAND,
            details={"command": name},
        )
    if json_output:
        _emit(spec.to_dict(), opts.pretty)
    else:
        print(_format_spec(spec))
    return 0


def _normalize_status(payload: Any, session_id: str, default_running: bool | None = None) -> dict[str, Any]:
    if isinstance(payload, dict):
        out = dict(payload)
        out.pop("token", None)
        out.setdefault("session_id", session_id)
        if "running" not in out and "alive" in out:
            out["running"] = bool(out["alive"])
        if "running" not in out:
            if "pid" in out:
                out["running"] = bool(out.get("pid"))
            elif default_running is not None:
                out["running"] = default_running
        return out
    return {"session_id": session_id, "running": bool(payload) if payload is not None else False}


def _cmd_daemon(opts: _Options, tail: Sequence[str]) -> int:
    args = [arg for arg in tail if arg != "--json"]
    if not args or args[0] in ("-h", "--help"):
        _print_daemon_help()
        return 0
    action = args[0]
    rest = args[1:]
    if rest:
        raise _UsageError(f"Unexpected argument for 'daemon {action}': {rest[0]}")

    try:
        manager = _new_manager(opts)
        if action == "start":
            payload = _normalize_status(manager.start(opts.session), opts.session, default_running=True)
        elif action == "stop":
            stopped = bool(manager.stop(opts.session))
            payload = {"session_id": opts.session, "stopped": stopped}
        elif action == "status":
            payload = _normalize_status(manager.status(opts.session), opts.session)
        elif action == "restart":
            payload = _normalize_status(manager.restart(opts.session), opts.session, default_running=True)
        elif action == "list":
            sessions = [
                _normalize_status(item, str(item.get("session_id", "default")))
                if isinstance(item, dict)
                else {"session_id": str(item), "running": None}
                for item in manager.list_sessions()
            ]
            payload = {"count": len(sessions), "sessions": sessions}
        else:
            raise _UsageError(f"Unknown daemon action: {action}")
    except _UsageError:
        raise
    except Exception as exc:
        raise _RuntimeCLIError("DAEMON_ERROR", str(exc), {"action": action}) from exc

    _emit(payload, opts.pretty)
    return 0


def _cmd_mcp(opts: _Options, tail: Sequence[str]) -> int:
    if any(arg in ("-h", "--help") for arg in tail):
        print("Usage: ba mcp [--session NAME]")
        return 0
    if tail:
        raise _UsageError(f"Unexpected argument for 'mcp': {tail[0]}")

    import importlib

    os.environ["BLENDER_AGENT_SESSION"] = opts.session
    if opts.runtime_dir:
        os.environ["BLENDER_AGENT_RUNTIME_DIR"] = opts.runtime_dir
    try:
        module = importlib.import_module("blender_agent.mcp.server")
        run_mcp_stdio = getattr(module, "run_mcp_stdio")
        try:
            parameters = inspect.signature(run_mcp_stdio).parameters
        except (TypeError, ValueError):
            parameters = {}
        kwargs: dict[str, Any] = {}
        if "session_id" in parameters:
            kwargs["session_id"] = opts.session
        elif "session" in parameters:
            kwargs["session"] = opts.session
        if "runtime_dir" in parameters and opts.runtime_dir:
            kwargs["runtime_dir"] = opts.runtime_dir
        result = run_mcp_stdio(**kwargs)
    except NotImplementedError as exc:
        raise _RuntimeCLIError("NOT_IMPLEMENTED", str(exc)) from exc
    except (ImportError, AttributeError) as exc:
        raise _RuntimeCLIError("NOT_IMPLEMENTED", f"MCP server unavailable: {exc}") from exc
    return int(result) if isinstance(result, int) and not isinstance(result, bool) else 0


def _cmd_call(opts: _Options, spec: CommandSpec, tail: Sequence[str]) -> int:
    if any(arg in ("-h", "--help") for arg in tail):
        print(_format_spec(spec))
        return 0
    params = _parse_params(spec, tail)
    errors = validate_params(params, spec.params_schema)
    if errors:
        raise _UsageError(
            f"Invalid parameters for '{spec.name}': " + "; ".join(errors),
            details={"command": spec.name, "errors": errors},
        )
    result = _run_remote(opts, spec.name, params)
    _emit(result, opts.pretty)
    return 0


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------


def _run(args: Sequence[str]) -> int:
    opts, rest, action = _parse_global(args)
    if action == "version":
        print(_version())
        return 0
    if action == "help" or not rest:
        _print_help()
        return 0

    command = rest[0]
    tail = _strip_late_globals(rest[1:], opts)

    if command == "help":
        if not tail:
            _print_help()
            return 0
        return _cmd_describe(opts, tail)
    if command == "commands":
        return _cmd_commands(opts, tail)
    if command == "describe":
        return _cmd_describe(opts, tail)
    if command == "daemon":
        return _cmd_daemon(opts, tail)
    if command == "mcp":
        return _cmd_mcp(opts, tail)

    spec = SPEC_REGISTRY.get(command)
    if spec is None:
        raise _UsageError(
            f"Unknown command: {command}",
            code=ErrorCode.UNKNOWN_COMMAND,
            details={"command": command},
        )
    return _cmd_call(opts, spec, tail)


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    pretty = "--pretty" in args
    try:
        return _run(args)
    except _UsageError as exc:
        _emit_error(exc.code, exc.message, exc.details, pretty)
        return EXIT_USAGE
    except BlenderRPCError as exc:
        _emit_error(exc.code, exc.message, exc.details, pretty)
        usage_codes = {ErrorCode.VALIDATION_ERROR, ErrorCode.PARSE_ERROR, ErrorCode.UNKNOWN_COMMAND}
        return EXIT_USAGE if exc.code in usage_codes else EXIT_RUNTIME
    except _RuntimeCLIError as exc:
        _emit_error(exc.code, exc.message, exc.details, pretty)
        return EXIT_RUNTIME
    except KeyboardInterrupt:
        _emit_error("INTERRUPTED", "Interrupted", None, pretty)
        return 130
    except BrokenPipeError:
        return EXIT_RUNTIME
    except Exception as exc:  # pragma: no cover - defensive
        _emit_error("INTERNAL_ERROR", str(exc), None, pretty)
        return EXIT_RUNTIME


if __name__ == "__main__":
    raise SystemExit(main())
