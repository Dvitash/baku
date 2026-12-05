"""Unix-domain-socket newline-delimited JSON-RPC daemon server (GPL-3.0-or-later).

Uses `selectors.DefaultSelector` on Blender's main thread so multiple clients
(CLI, MCP, tests, health probes) can hold persistent connections simultaneously
while every bpy command still executes strictly on the main thread.
"""

from __future__ import annotations

import hmac
import json
import logging
import os
import selectors
import signal
import socket
import sys
import time
import traceback
from typing import Any

from blender_agent_spec.protocol import (
    CommandError,
    ErrorCode,
    make_error_response,
    make_success_response,
)

from .registry import dispatch, load_all_handlers, registered_handler_names
from .state import DaemonState

LOG = logging.getLogger("blender_agent_daemon")
MAX_LINE_BYTES = 16 * 1024 * 1024  # 16 MiB


def configure_logging(log_file: str | None = None) -> None:
    handlers: list[logging.Handler] = [logging.StreamHandler(sys.stderr)]
    if log_file:
        os.makedirs(os.path.dirname(os.path.abspath(log_file)), exist_ok=True)
        handlers.append(logging.FileHandler(log_file, encoding="utf-8"))
    logging.basicConfig(
        level=logging.INFO,
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
        handlers=handlers,
        force=True,
    )


def _check_auth(req: dict[str, Any], expected_token: str | None) -> bool:
    if not expected_token:
        return True
    provided = req.get("token")
    if not isinstance(provided, str):
        return False
    return hmac.compare_digest(provided, expected_token)


def handle_raw_line(
    raw_line: str,
    state: DaemonState,
    expected_token: str | None,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    req_id: str | None = None
    try:
        req = json.loads(raw_line)
    except json.JSONDecodeError as exc:
        ms = (time.perf_counter() - t0) * 1000.0
        return make_error_response(
            None,
            ErrorCode.PARSE_ERROR,
            f"Malformed JSON request: {exc}",
            ms,
        )

    if not isinstance(req, dict):
        ms = (time.perf_counter() - t0) * 1000.0
        return make_error_response(
            None,
            ErrorCode.PARSE_ERROR,
            "Request payload must be a JSON object",
            ms,
        )

    req_id = req.get("id")
    if not _check_auth(req, expected_token):
        ms = (time.perf_counter() - t0) * 1000.0
        return make_error_response(
            req_id,
            ErrorCode.AUTH_ERROR,
            "Invalid or missing authentication token",
            ms,
        )

    cmd = req.get("cmd")
    if not isinstance(cmd, str) or not cmd:
        ms = (time.perf_counter() - t0) * 1000.0
        return make_error_response(
            req_id,
            ErrorCode.VALIDATION_ERROR,
            "Missing or invalid 'cmd' field",
            ms,
        )

    params = req.get("params")
    try:
        result = dispatch(cmd, params, state)
        ms = (time.perf_counter() - t0) * 1000.0
        return make_success_response(req_id, result, ms)
    except CommandError as exc:
        ms = (time.perf_counter() - t0) * 1000.0
        return make_error_response(req_id, exc.code, exc.message, ms, details=exc.details)
    except Exception as exc:
        ms = (time.perf_counter() - t0) * 1000.0
        tb = traceback.format_exc()[-1500:]
        LOG.exception("Unhandled error in command %s", cmd)
        code = (
            ErrorCode.BLENDER_ERROR
            if isinstance(exc, (RuntimeError, ValueError, KeyError, TypeError))
            else ErrorCode.INTERNAL_ERROR
        )
        return make_error_response(req_id, code, str(exc), ms, tb=tb)


def _send_all_blocking(conn: socket.socket, data: bytes) -> None:
    conn.setblocking(True)
    try:
        conn.sendall(data)
    finally:
        conn.setblocking(False)


def serve(
    socket_path: str,
    session_id: str = "default",
    token: str | None = None,
    log_file: str | None = None,
) -> int:
    configure_logging(log_file)
    load_all_handlers()

    state = DaemonState.create(session_id=session_id, socket_path=socket_path)
    os.makedirs(os.path.dirname(os.path.abspath(socket_path)), exist_ok=True)
    if os.path.exists(socket_path):
        os.unlink(socket_path)

    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(socket_path)
    os.chmod(socket_path, 0o600)
    srv.listen(16)
    srv.setblocking(False)

    sel = selectors.DefaultSelector()
    sel.register(srv, selectors.EVENT_READ, data=None)
    buffers: dict[socket.socket, bytearray] = {}

    def _close_conn(conn: socket.socket) -> None:
        buffers.pop(conn, None)
        try:
            sel.unregister(conn)
        except Exception:
            pass
        try:
            conn.close()
        except Exception:
            pass

    def _on_signal(signum: int, _frame: Any) -> None:
        LOG.info("Received signal %s, requesting shutdown", signum)
        state.shutdown_requested = True

    signal.signal(signal.SIGTERM, _on_signal)
    signal.signal(signal.SIGINT, _on_signal)

    LOG.info(
        "Daemon ready session=%s socket=%s handlers=%d",
        session_id,
        socket_path,
        len(registered_handler_names()),
    )
    print(f"READY {socket_path}", flush=True)

    try:
        while not state.shutdown_requested:
            try:
                events = sel.select(timeout=0.25)
            except InterruptedError:
                continue

            for key, _mask in events:
                if key.data is None:
                    # Listening socket: accept new clients
                    try:
                        conn, _ = srv.accept()
                    except OSError:
                        continue
                    conn.setblocking(False)
                    buffers[conn] = bytearray()
                    sel.register(conn, selectors.EVENT_READ, data="client")
                else:
                    conn = key.fileobj
                    assert isinstance(conn, socket.socket)
                    try:
                        chunk = conn.recv(65536)
                    except BlockingIOError:
                        continue
                    except OSError:
                        _close_conn(conn)
                        continue

                    if not chunk:
                        _close_conn(conn)
                        continue

                    buf = buffers.get(conn)
                    if buf is None:
                        _close_conn(conn)
                        continue
                    buf.extend(chunk)

                    if len(buf) > MAX_LINE_BYTES:
                        resp = make_error_response(
                            None,
                            ErrorCode.PARSE_ERROR,
                            f"Request exceeds maximum frame size ({MAX_LINE_BYTES} bytes)",
                            0.0,
                        )
                        try:
                            _send_all_blocking(conn, (json.dumps(resp) + "\n").encode("utf-8"))
                        except OSError:
                            pass
                        _close_conn(conn)
                        continue

                    while b"\n" in buf:
                        nl = buf.index(b"\n")
                        raw_bytes = bytes(buf[:nl])
                        del buf[: nl + 1]
                        line = raw_bytes.decode("utf-8", errors="replace").strip()
                        if not line:
                            continue
                        resp = handle_raw_line(line, state, token)
                        wire = (json.dumps(resp, ensure_ascii=False) + "\n").encode("utf-8")
                        try:
                            _send_all_blocking(conn, wire)
                        except OSError:
                            _close_conn(conn)
                            break
                        if state.shutdown_requested:
                            break
                if state.shutdown_requested:
                    break
    finally:
        for conn in list(buffers.keys()):
            _close_conn(conn)
        try:
            sel.unregister(srv)
        except Exception:
            pass
        sel.close()
        try:
            srv.close()
        except Exception:
            pass
        if os.path.exists(socket_path):
            try:
                os.unlink(socket_path)
            except OSError:
                pass
        state.cleanup()
        LOG.info("Daemon stopped session=%s", session_id)
    return 0
