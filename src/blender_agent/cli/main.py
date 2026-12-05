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
`blender_agent.supervisor.SessionManager` and delegates MCP stdio serving to
`blender_agent.mcp.server.run_mcp_stdio`.
"""

from __future__ import annotations

import contextlib
import json
import math
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Sequence

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import SessionManager
from blender_agent_spec.protocol import ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY
from blender_agent_spec.schema import CommandSpec, validate_params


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
# CLI option parsing
# ---------------------------------------------------------------------------


@dataclass
class _Options:
    session: str = ""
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
    opts = _Options(session=os.environ.get("BLENDER_AGENT_SESSION") or "default")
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


def _merged_object_properties(schema: dict[str, Any] | None) -> tuple[dict[str, dict[str, Any]], set[str]]:
    """Collect properties across object schemas and anyOf/oneOf object unions."""
    if not isinstance(schema, dict):
        return {}, set()
    if isinstance(schema.get("properties"), dict):
        props = {k: v for k, v in schema["properties"].items() if isinstance(v, dict)}
        req = set(schema.get("required") or [])
        return props, req
    for union_key in ("anyOf", "oneOf"):
        branches = schema.get(union_key)
        if isinstance(branches, list) and branches:
            merged: dict[str, dict[str, Any]] = {}
            req_sets: list[set[str]] = []
            for branch in branches:
                if isinstance(branch, dict) and isinstance(branch.get("properties"), dict):
                    for k, v in branch["properties"].items():
                        if isinstance(v, dict) and k not in merged:
                            merged[k] = v
                    req_sets.append(set(branch.get("required") or []))
            common_req = set.intersection(*req_sets) if req_sets else set()
            return merged, common_req
    return {}, set()


def _resolve_param_schema(root: dict[str, Any], parts: Sequence[str]) -> tuple[dict[str, Any] | None, bool]:
    """Return (schema, known) for a possibly-dotted parameter path."""
    current: dict[str, Any] | None = root
    for part in parts:
        if not isinstance(current, dict):
            return None, False
        properties, _ = _merged_object_properties(current)
        if part in properties:
            current = properties[part]
            continue
        deref = _deref_object_schema(current)
        additional = deref.get("additionalProperties") if isinstance(deref, dict) else None
        if isinstance(additional, dict):
            current = additional
            continue
        if properties:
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


def _new_manager(opts: _Options) -> SessionManager:
    return SessionManager(runtime_dir=opts.runtime_dir, blender_bin=opts.blender_bin)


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
    except Exception as exc:
        raise _RuntimeCLIError(
            "DAEMON_START_FAILED",
            f"Could not initialize session manager for '{opts.session}': {exc}",
            {"session_id": opts.session},
        ) from exc

    if opts.token is not None:
        try:
            client = manager.ensure_running(opts.session)
        except Exception as exc:
            raise _RuntimeCLIError(
                "DAEMON_START_FAILED",
                f"Could not start Blender daemon for session '{opts.session}': {exc}",
                {"session_id": opts.session},
            ) from exc
        socket_path = client.socket_path
        client.close()
        override_client = BlenderClient(socket_path, token=opts.token)
        try:
            return override_client.call(cmd, params)
        except BlenderRPCError:
            raise
        except (ConnectionError, OSError, TimeoutError) as exc:
            raise _RuntimeCLIError(
                "CONNECTION_ERROR",
                f"Lost connection to Blender daemon for session '{opts.session}': {exc}",
                {"session_id": opts.session},
            ) from exc
        finally:
            override_client.close()

    try:
        return manager.call(opts.session, cmd, params, recover=True)
    except BlenderRPCError:
        raise
    except (ConnectionError, OSError, TimeoutError) as exc:
        raise _RuntimeCLIError(
            "CONNECTION_ERROR",
            f"Lost connection to Blender daemon for session '{opts.session}': {exc}",
            {"session_id": opts.session},
        ) from exc
    except Exception as exc:
        raise _RuntimeCLIError(
            "DAEMON_START_FAILED",
            f"Could not start Blender daemon for session '{opts.session}': {exc}",
            {"session_id": opts.session},
        ) from exc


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
    properties, required = _merged_object_properties(spec.params_schema)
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

    spec = SPEC_REGISTRY.get(name) or SPEC_REGISTRY.get_by_mcp_name(name)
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

    import blender_agent.mcp.server as mcp_server_mod

    os.environ["BLENDER_AGENT_SESSION"] = opts.session
    if opts.runtime_dir:
        os.environ["BLENDER_AGENT_RUNTIME_DIR"] = opts.runtime_dir
    try:
        kwargs: dict[str, Any] = {"session_id": opts.session}
        if opts.socket:
            kwargs["socket_path"] = opts.socket
        if opts.token is not None:
            kwargs["token"] = opts.token
        if opts.runtime_dir:
            kwargs["runtime_dir"] = opts.runtime_dir
        if opts.blender_bin:
            kwargs["blender_bin"] = opts.blender_bin
        result = mcp_server_mod.run_mcp_stdio(**kwargs)
    except NotImplementedError as exc:
        raise _RuntimeCLIError("NOT_IMPLEMENTED", str(exc)) from exc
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

    spec = SPEC_REGISTRY.get(command) or SPEC_REGISTRY.get_by_mcp_name(command)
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