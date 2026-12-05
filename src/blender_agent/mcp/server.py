"""Zero-dependency MCP stdio server for blender-agent (MIT).

Implements the Model Context Protocol over newline-delimited JSON-RPC 2.0 on
stdin/stdout. Tool definitions are generated directly from SPEC_REGISTRY so
the MCP surface can never drift from the daemon/CLI command surface.

This module lives on the MIT side of the process boundary: it imports neither
bpy nor blender_agent_daemon. Blender is reached only through BlenderClient
over the Unix-domain-socket JSON-RPC protocol.

The server prefers blender_agent.supervisor.SessionManager (WP-17) when that
contract is available. Until it is merged, a small local
_FallbackSessionManager wraps DaemonSupervisor so MCP works on this isolated
branch; see the class docstring for the integration note.
"""

from __future__ import annotations

import base64
import copy
import json
import os
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any, TextIO

from blender_agent_spec.registry import SPEC_REGISTRY, SpecRegistry
from blender_agent_spec.schema import CommandSpec

from ..client import BlenderClient, BlenderRPCError
from ..supervisor import DaemonSupervisor

SERVER_NAME = "blender-agent"
SERVER_VERSION = "0.1.0"

# WP-19 requires 2024-11-05. Newer revisions are negotiated when the client
# asks for one; an unknown version falls back to the required default.
DEFAULT_PROTOCOL_VERSION = "2024-11-05"
SUPPORTED_PROTOCOL_VERSIONS: tuple[str, ...] = (
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
)

# JSON-RPC 2.0 reserved error codes.
PARSE_ERROR = -32700
INVALID_REQUEST = -32600
METHOD_NOT_FOUND = -32601
INVALID_PARAMS = -32602
INTERNAL_ERROR = -32603

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
MAX_TOOL_NAME_LENGTH = 128


class _RPCError(Exception):
    """A protocol-level JSON-RPC error (as opposed to a tool execution error)."""

    def __init__(self, code: int, message: str, data: Any | None = None) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.data = data


# ---------------------------------------------------------------------------
# Session management
# ---------------------------------------------------------------------------


def _safe_session_filename(session_id: str) -> str:
    safe = "".join(ch if (ch.isalnum() or ch in "-_.") else "_" for ch in session_id)
    return safe or "default"


class _FallbackSessionManager:
    """Minimal SessionManager fallback used until WP-17 lands.

    This intentionally implements only the parts the MCP server needs. It
    starts a daemon as a child of this process and stops it again on shutdown;
    unlike the real SessionManager it cannot discover daemons started by other
    processes because the reference DaemonSupervisor does not write a session
    registry. Once WP-17 is merged, _create_session_manager uses the real
    implementation automatically and this class is dead code.
    """

    def __init__(
        self,
        runtime_dir: str | Path | None = None,
        blender_bin: str | None = None,
    ) -> None:
        self.runtime_dir = Path(
            runtime_dir
            or os.environ.get("XDG_RUNTIME_DIR")
            or f"/tmp/blender-agent-{os.getuid()}"
        ).expanduser()
        self.blender_bin = blender_bin
        self._supervisors: dict[str, DaemonSupervisor] = {}

    def _socket_path(self, session_id: str) -> Path:
        return self.runtime_dir / f"ba-{_safe_session_filename(session_id)}.sock"

    def ensure_running(self, session_id: str = "default") -> BlenderClient:
        supervisor = self._supervisors.get(session_id)
        if (
            supervisor is not None
            and supervisor.proc is not None
            and supervisor.proc.poll() is None
        ):
            return supervisor.client()

        if supervisor is not None:
            try:
                supervisor.stop()
            except Exception:
                pass
            self._supervisors.pop(session_id, None)

        self.runtime_dir.mkdir(parents=True, exist_ok=True)
        socket_path = self._socket_path(session_id)
        supervisor = DaemonSupervisor(
            session_id=session_id,
            socket_path=str(socket_path),
            blender_bin=self.blender_bin,
            log_file=str(
                self.runtime_dir / f"ba-{_safe_session_filename(session_id)}.log"
            ),
        )
        client = supervisor.start()
        self._supervisors[session_id] = supervisor
        return client

    def start(
        self,
        session_id: str = "default",
        force_restart: bool = False,
    ) -> dict[str, Any]:
        if force_restart:
            self.stop(session_id)
        self.ensure_running(session_id)
        return self.status(session_id)

    def status(self, session_id: str = "default") -> dict[str, Any]:
        supervisor = self._supervisors.get(session_id)
        running = bool(
            supervisor is not None
            and supervisor.proc is not None
            and supervisor.proc.poll() is None
        )
        pid = supervisor.proc.pid if running and supervisor and supervisor.proc else None
        return {
            "session_id": session_id,
            "running": running,
            "pid": pid,
            "socket_path": str(self._socket_path(session_id)),
        }

    def stop(self, session_id: str = "default") -> bool:
        supervisor = self._supervisors.pop(session_id, None)
        if supervisor is None:
            return False
        supervisor.stop()
        return True

    def restart(self, session_id: str = "default") -> dict[str, Any]:
        self.stop(session_id)
        self.ensure_running(session_id)
        return self.status(session_id)

    def list_sessions(self) -> list[dict[str, Any]]:
        return [self.status(session_id) for session_id in list(self._supervisors)]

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
        except (ConnectionError, BrokenPipeError, OSError):
            if not recover:
                raise
            self.stop(session_id)
            return self.ensure_running(session_id).call(cmd, params)


def _create_session_manager(
    runtime_dir: str | Path | None,
    blender_bin: str | None,
) -> Any:
    """Create WP-17's SessionManager when present, else the local fallback."""
    from .. import supervisor as supervisor_module

    manager_cls = getattr(supervisor_module, "SessionManager", None)
    if manager_cls is not None:
        try:
            return manager_cls(runtime_dir=runtime_dir, blender_bin=blender_bin)
        except TypeError:
            # Tolerate a constructor that only accepts positional args.
            try:
                return manager_cls(runtime_dir, blender_bin)
            except TypeError:
                return manager_cls()
    return _FallbackSessionManager(runtime_dir=runtime_dir, blender_bin=blender_bin)


class _ManagerBackend:
    """Adapter around the shared SessionManager contract."""

    def __init__(
        self,
        manager: Any,
        session_id: str,
        owns_manager: bool,
        keep_daemon_alive: bool,
    ) -> None:
        self.manager = manager
        self.session_id = session_id
        self.owns_manager = owns_manager
        self.keep_daemon_alive = keep_daemon_alive
        self.started_by_us = False
        self._probed = False

    def _probe_ownership(self) -> None:
        if self._probed:
            return
        self._probed = True

        running: bool | None = None
        status_fn = getattr(self.manager, "status", None)
        if callable(status_fn):
            try:
                status = status_fn(self.session_id)
            except Exception:
                status = None
            if isinstance(status, Mapping):
                for key in ("running", "alive", "is_running"):
                    if key in status:
                        running = bool(status[key])
                        break
                else:
                    if status.get("pid"):
                        running = True
                    elif "pid" in status:
                        running = False

        if running is None:
            # Unknown status shape. Only claim ownership for a manager we
            # created ourselves; never stop a manager supplied by the caller.
            self.started_by_us = self.owns_manager
        else:
            self.started_by_us = not running

    def call(self, cmd: str, params: dict[str, Any]) -> dict[str, Any]:
        self._probe_ownership()
        call_fn = getattr(self.manager, "call", None)
        if callable(call_fn):
            return call_fn(self.session_id, cmd, params, recover=True)
        client = self.manager.ensure_running(self.session_id)
        return client.call(cmd, params)

    def close(self) -> None:
        if self.started_by_us and not self.keep_daemon_alive:
            try:
                self.manager.stop(self.session_id)
            except Exception:
                pass


# ---------------------------------------------------------------------------
# MCP server
# ---------------------------------------------------------------------------


class MCPServer:
    """Model Context Protocol server over newline-delimited JSON-RPC 2.0.

    Parameters
    ----------
    client:
        Optional pre-connected BlenderClient (or compatible object with a
        call(cmd, params) method). When supplied, the server borrows it and
        does not manage daemon lifecycle unless close_client=True.
    session_id:
        Named daemon session used when no client is supplied.
    session_manager:
        Optional injected manager implementing the shared SessionManager
        contract. Useful for tests and embedding.
    keep_daemon_alive:
        Keep an auto-started daemon running after EOF. Defaults to False so
        stdio servers shut down cleanly and tests leave no Blender process.
    specs:
        Optional command specs to expose instead of the global registry.
    registry:
        Optional registry to read specs from when specs is not supplied.
    close_client:
        Close an injected client when the server closes.
    debug:
        Write diagnostics to stderr (never stdout, which carries MCP frames).
    """

    def __init__(
        self,
        client: Any | None = None,
        *,
        session_id: str = "default",
        session_manager: Any | None = None,
        runtime_dir: str | Path | None = None,
        blender_bin: str | None = None,
        keep_daemon_alive: bool = False,
        specs: Sequence[CommandSpec] | None = None,
        registry: SpecRegistry | None = None,
        close_client: bool = False,
        debug: bool = False,
    ) -> None:
        if client is not None and session_manager is not None:
            raise ValueError("Pass either client or session_manager, not both")

        self.session_id = session_id
        self.keep_daemon_alive = bool(keep_daemon_alive)
        self.debug = bool(debug)
        self._client = client
        self._close_client = bool(close_client)
        self._closed = False
        self._initialized = False
        self._protocol_version = DEFAULT_PROTOCOL_VERSION

        if client is not None:
            self._manager_backend: _ManagerBackend | None = None
        elif session_manager is not None:
            self._manager_backend = _ManagerBackend(
                session_manager,
                session_id,
                owns_manager=False,
                keep_daemon_alive=self.keep_daemon_alive,
            )
        else:
            manager = _create_session_manager(runtime_dir, blender_bin)
            self._manager_backend = _ManagerBackend(
                manager,
                session_id,
                owns_manager=True,
                keep_daemon_alive=self.keep_daemon_alive,
            )

        if specs is not None:
            spec_list = list(specs)
        elif registry is not None:
            spec_list = registry.all()
        else:
            spec_list = SPEC_REGISTRY.all()

        self._specs_by_mcp_name: dict[str, CommandSpec] = {}
        self._specs_by_name: dict[str, CommandSpec] = {}
        for spec in spec_list:
            mcp_name = spec.mcp_tool_name()
            if mcp_name in self._specs_by_mcp_name:
                raise ValueError(f"Duplicate MCP tool name: {mcp_name}")
            self._specs_by_mcp_name[mcp_name] = spec
            self._specs_by_name[spec.name] = spec

    # -- tool definitions ---------------------------------------------------

    @staticmethod
    def _input_schema(spec: CommandSpec) -> dict[str, Any]:
        schema = spec.params_schema
        if not isinstance(schema, Mapping):
            return {"type": "object", "properties": {}}
        out = copy.deepcopy(dict(schema))
        out.setdefault("type", "object")
        return out

    def tool_definition(self, spec: CommandSpec) -> dict[str, Any]:
        description = f"{spec.summary}\n\n{spec.description}"
        return {
            "name": spec.mcp_tool_name(),
            "description": description,
            "inputSchema": self._input_schema(spec),
        }

    def tool_definitions(self) -> list[dict[str, Any]]:
        return [
            self.tool_definition(spec)
            for spec in sorted(
                self._specs_by_mcp_name.values(), key=lambda s: s.mcp_tool_name()
            )
        ]

    def _resolve_spec(self, name: str) -> CommandSpec | None:
        spec = self._specs_by_mcp_name.get(name)
        if spec is not None:
            return spec
        # Be forgiving with the dotted daemon name as well as the MCP name.
        return self._specs_by_name.get(name)

    # -- JSON-RPC handling --------------------------------------------------

    @staticmethod
    def _error(
        request_id: Any,
        code: int,
        message: str,
        data: Any | None = None,
    ) -> dict[str, Any]:
        error: dict[str, Any] = {"code": code, "message": message}
        if data is not None:
            error["data"] = data
        return {"jsonrpc": "2.0", "id": request_id, "error": error}

    def handle_message(self, message: Any) -> Any | None:
        """Handle one decoded JSON-RPC message. Returns a response or None."""
        if isinstance(message, list):
            if not message:
                return self._error(
                    None, INVALID_REQUEST, "JSON-RPC batch must not be empty"
                )
            responses: list[Any] = []
            for item in message:
                response = self.handle_message(item)
                if response is not None:
                    responses.append(response)
            return responses or None

        if not isinstance(message, Mapping):
            return self._error(
                None, INVALID_REQUEST, "JSON-RPC message must be an object"
            )

        has_id = "id" in message
        request_id = message.get("id")
        jsonrpc = message.get("jsonrpc", "2.0")
        method = message.get("method")
        params = message.get("params", {})

        if jsonrpc != "2.0":
            if has_id:
                return self._error(
                    request_id,
                    INVALID_REQUEST,
                    f"Unsupported JSON-RPC version: {jsonrpc!r}",
                )
            return None

        if not isinstance(method, str) or not method:
            if has_id:
                return self._error(
                    request_id, INVALID_REQUEST, "Missing or invalid 'method'"
                )
            return None

        if not has_id:
            self._handle_notification(method, params)
            return None

        try:
            result = self._dispatch(method, params)
        except _RPCError as exc:
            return self._error(request_id, exc.code, exc.message, exc.data)
        except Exception as exc:  # never let one request kill the server
            return self._error(
                request_id,
                INTERNAL_ERROR,
                f"Internal error: {exc}",
                {"error_type": type(exc).__name__},
            )
        return {"jsonrpc": "2.0", "id": request_id, "result": result}

    def _handle_notification(self, method: str, params: Any) -> None:
        if method == "notifications/initialized":
            self._initialized = True
        # Unknown notifications are ignored per JSON-RPC 2.0.

    def _dispatch(self, method: str, params: Any) -> Any:
        if method == "initialize":
            return self._initialize(params)
        if method == "ping":
            return {}
        if method == "tools/list":
            return self._list_tools(params)
        if method == "tools/call":
            return self._call_tool(params)
        if method in ("notifications/initialized", "notifications/cancelled"):
            self._initialized = True
            return {}
        raise _RPCError(METHOD_NOT_FOUND, f"Method not found: {method}")

    # -- MCP methods --------------------------------------------------------

    def _initialize(self, params: Any) -> dict[str, Any]:
        if params is None:
            params = {}
        if not isinstance(params, Mapping):
            raise _RPCError(INVALID_PARAMS, "'params' must be an object")

        requested = params.get("protocolVersion")
        if isinstance(requested, str) and requested in SUPPORTED_PROTOCOL_VERSIONS:
            version = requested
        else:
            version = DEFAULT_PROTOCOL_VERSION

        self._initialized = True
        self._protocol_version = version
        return {
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION,
            },
        }

    def _list_tools(self, params: Any) -> dict[str, Any]:
        if params is None:
            params = {}
        if not isinstance(params, Mapping):
            raise _RPCError(INVALID_PARAMS, "'params' must be an object")
        cursor = params.get("cursor")
        if cursor is not None and not isinstance(cursor, str):
            raise _RPCError(INVALID_PARAMS, "'cursor' must be a string")
        # The command surface fits in one page; no nextCursor is returned.
        return {"tools": self.tool_definitions()}

    def _call_tool(self, params: Any) -> dict[str, Any]:
        if not isinstance(params, Mapping):
            raise _RPCError(INVALID_PARAMS, "'params' must be an object")

        name = params.get("name")
        if not isinstance(name, str) or not name:
            raise _RPCError(INVALID_PARAMS, "'name' must be a non-empty string")
        if len(name) > MAX_TOOL_NAME_LENGTH:
            raise _RPCError(INVALID_PARAMS, "Tool name is too long")

        spec = self._resolve_spec(name)
        if spec is None:
            raise _RPCError(INVALID_PARAMS, f"Unknown tool: {name}")

        arguments = params.get("arguments", {})
        if arguments is None:
            arguments = {}
        if not isinstance(arguments, Mapping):
            raise _RPCError(INVALID_PARAMS, "'arguments' must be an object")

        try:
            result = self._call_daemon(spec.name, dict(arguments))
        except BlenderRPCError as exc:
            return self._tool_error(exc.code, exc.message, exc.details)
        except TimeoutError as exc:
            return self._tool_error(
                "TIMEOUT",
                str(exc) or "Timed out waiting for the Blender daemon",
                {"error_type": type(exc).__name__},
            )
        except (ConnectionError, BrokenPipeError) as exc:
            return self._tool_error(
                "CONNECTION_ERROR",
                str(exc) or "Lost connection to the Blender daemon",
                {"error_type": type(exc).__name__},
            )
        except OSError as exc:
            return self._tool_error(
                "DAEMON_ERROR",
                str(exc) or "Could not start the Blender daemon",
                {"error_type": type(exc).__name__},
            )
        except Exception as exc:  # keep the stdio server alive at all costs
            return self._tool_error(
                "INTERNAL_ERROR",
                str(exc) or type(exc).__name__,
                {"error_type": type(exc).__name__},
            )

        return self._tool_result(spec, result)

    def _call_daemon(self, cmd: str, params: dict[str, Any]) -> dict[str, Any]:
        if self._client is not None:
            return self._client.call(cmd, params)
        assert self._manager_backend is not None
        return self._manager_backend.call(cmd, params)

    # -- tool results -------------------------------------------------------

    @staticmethod
    def _tool_error(
        code: str,
        message: str,
        details: Any | None = None,
    ) -> dict[str, Any]:
        details_out = details if isinstance(details, dict) else {}
        error = {
            "code": str(code),
            "message": str(message),
            "details": details_out,
        }
        # Keep both the protocol-style nested error and convenient top-level
        # fields so agents can read either without special-casing MCP.
        payload = {
            "ok": False,
            "code": error["code"],
            "message": error["message"],
            "details": details_out,
            "error": error,
        }
        return {
            "content": [{"type": "text", "text": json.dumps(payload)}],
            "isError": True,
        }

    @staticmethod
    def _image_content(result: Any) -> dict[str, Any] | None:
        if not isinstance(result, Mapping):
            return None
        path = result.get("path")
        if not isinstance(path, str) or not path:
            return None
        try:
            file_path = Path(path).expanduser()
            if not file_path.is_file():
                return None
            data = file_path.read_bytes()
        except OSError:
            return None
        if not data.startswith(PNG_SIGNATURE):
            return None
        return {
            "type": "image",
            "data": base64.b64encode(data).decode("ascii"),
            "mimeType": "image/png",
        }

    def _tool_result(self, spec: CommandSpec, result: Any) -> dict[str, Any]:
        try:
            text = json.dumps(result)
        except (TypeError, ValueError) as exc:
            return self._tool_error(
                "INTERNAL_ERROR",
                f"Tool result is not JSON serializable: {exc}",
                {"tool": spec.name},
            )

        content: list[dict[str, Any]] = [{"type": "text", "text": text}]
        if spec.returns_image:
            image = self._image_content(result)
            if image is not None:
                content.append(image)
        return {"content": content, "isError": False}

    # -- stdio serving ------------------------------------------------------

    def _write(self, stdout: TextIO, payload: Any) -> None:
        stdout.write(
            json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n"
        )
        stdout.flush()

    def serve(
        self,
        stdin: TextIO | None = None,
        stdout: TextIO | None = None,
        stderr: TextIO | None = None,
        *,
        max_messages: int | None = None,
    ) -> int:
        """Read newline-delimited JSON-RPC from stdin until EOF.

        Returns the number of input lines handled. The server does not close
        itself; callers should call close() afterwards when they own the
        daemon lifecycle (run_mcp_stdio does).
        """
        stdin = stdin if stdin is not None else sys.stdin
        stdout = stdout if stdout is not None else sys.stdout
        stderr = stderr if stderr is not None else sys.stderr

        handled = 0
        while max_messages is None or handled < max_messages:
            try:
                line = stdin.readline()
            except (KeyboardInterrupt, SystemExit):
                raise
            except Exception as exc:
                if self.debug:
                    print(f"[blender-agent-mcp] stdin error: {exc}", file=stderr)
                break
            if not line:
                break
            handled += 1
            line = line.strip()
            if not line:
                continue

            try:
                message = json.loads(line)
            except json.JSONDecodeError as exc:
                response: Any | None = self._error(
                    None, PARSE_ERROR, f"Parse error: {exc}"
                )
            else:
                try:
                    response = self.handle_message(message)
                except Exception as exc:  # defensive: see handle_message
                    response = self._error(
                        None,
                        INTERNAL_ERROR,
                        f"Internal error: {exc}",
                        {"error_type": type(exc).__name__},
                    )

            if response is None:
                continue
            try:
                self._write(stdout, response)
            except (BrokenPipeError, ConnectionError, OSError, ValueError):
                break

        return handled

    def close(self) -> None:
        """Release owned resources, stopping an auto-started daemon."""
        if self._closed:
            return
        self._closed = True
        if self._client is not None:
            if self._close_client:
                try:
                    self._client.close()
                except Exception:
                    pass
            return
        if self._manager_backend is not None:
            self._manager_backend.close()

    def __enter__(self) -> "MCPServer":
        return self

    def __exit__(self, *_exc: Any) -> None:
        self.close()


# ---------------------------------------------------------------------------
# Entry point used by the ba mcp CLI subcommand
# ---------------------------------------------------------------------------


def _env_flag(name: str, default: bool = False) -> bool:
    raw = os.environ.get(name)
    if raw is None:
        return default
    return raw.strip().lower() in {"1", "true", "yes", "on"}


def _configure_std_streams() -> None:
    """Force UTF-8 on the stdio transport (MCP frames are UTF-8 JSON)."""
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except (AttributeError, ValueError, OSError):
            pass


def run_mcp_stdio(
    session_id: str | None = None,
    *,
    session: str | None = None,
    socket_path: str | None = None,
    socket: str | None = None,
    token: str | None = None,
    keep_daemon_alive: bool | None = None,
    keep_daemon: bool | None = None,
    runtime_dir: str | Path | None = None,
    blender_bin: str | None = None,
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Run the MCP server on stdio until EOF and return a process exit code.

    With an explicit socket (argument or BLENDER_AGENT_SOCKET) the server
    attaches to an existing daemon. Otherwise it uses the shared
    SessionManager (or the local fallback) to auto-start one and stops it on
    EOF unless keep_daemon_alive / BLENDER_AGENT_KEEP_DAEMON is set.
    """
    _configure_std_streams()

    resolved_session = (
        session
        or session_id
        or os.environ.get("BLENDER_AGENT_SESSION")
        or "default"
    )
    resolved_socket = (
        socket_path or socket or os.environ.get("BLENDER_AGENT_SOCKET") or None
    )
    resolved_token = (
        token if token is not None else os.environ.get("BLENDER_AGENT_TOKEN")
    )
    if keep_daemon is not None:
        resolved_keep = bool(keep_daemon)
    elif keep_daemon_alive is not None:
        resolved_keep = bool(keep_daemon_alive)
    else:
        resolved_keep = _env_flag("BLENDER_AGENT_KEEP_DAEMON")

    debug = _env_flag("BLENDER_AGENT_MCP_DEBUG")
    server: MCPServer
    if resolved_socket:
        server = MCPServer(
            client=BlenderClient(resolved_socket, token=resolved_token),
            close_client=True,
            keep_daemon_alive=resolved_keep,
            debug=debug,
        )
    else:
        server = MCPServer(
            session_id=resolved_session,
            runtime_dir=runtime_dir,
            blender_bin=blender_bin,
            keep_daemon_alive=resolved_keep,
            debug=debug,
        )

    try:
        server.serve(stdin=stdin, stdout=stdout, stderr=stderr)
        return 0
    except KeyboardInterrupt:
        return 130
    finally:
        server.close()


__all__ = [
    "DEFAULT_PROTOCOL_VERSION",
    "MCPServer",
    "SERVER_NAME",
    "SERVER_VERSION",
    "SUPPORTED_PROTOCOL_VERSIONS",
    "run_mcp_stdio",
]
