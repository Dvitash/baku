"""Unix-domain-socket newline-delimited JSON-RPC client transport (MIT)."""

from __future__ import annotations

import json
import socket
import uuid
from typing import Any

from blender_agent_spec.protocol import make_request


class BlenderRPCError(Exception):
    """Structured error returned by the headless Blender daemon."""

    def __init__(
        self,
        code: str,
        message: str,
        details: dict[str, Any] | None = None,
        remote_traceback: str | None = None,
        ms: float = 0.0,
    ) -> None:
        super().__init__(f"[{code}] {message}")
        self.code = code
        self.message = message
        self.details = details or {}
        self.remote_traceback = remote_traceback
        self.ms = ms


class BlenderClient:
    """Synchronous Unix-socket client for a running blender-agent daemon."""

    def __init__(
        self,
        socket_path: str,
        token: str | None = None,
        timeout: float = 120.0,
    ) -> None:
        self.socket_path = socket_path
        self.token = token
        self.timeout = timeout
        self._sock: socket.socket | None = None
        self._rfile: Any = None
        self._wfile: Any = None
        self.last_ms: float = 0.0

    def connect(self) -> None:
        if self._sock is not None:
            return
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self.socket_path)
        self._sock = sock
        self._rfile = sock.makefile("r", encoding="utf-8")
        self._wfile = sock.makefile("w", encoding="utf-8")

    def close(self) -> None:
        for handle in (self._rfile, self._wfile, self._sock):
            if handle is not None:
                try:
                    handle.close()
                except Exception:
                    pass
        self._rfile = None
        self._wfile = None
        self._sock = None

    def __enter__(self) -> "BlenderClient":
        self.connect()
        return self

    def __exit__(self, *_exc: Any) -> None:
        self.close()

    def call_raw(
        self,
        cmd: str,
        params: dict[str, Any] | None = None,
        timeout: float | None = None,
        req_id: str | None = None,
    ) -> dict[str, Any]:
        """Send one JSON-RPC request and return the raw response envelope."""
        payload = make_request(
            req_id=req_id or uuid.uuid4().hex[:12],
            cmd=cmd,
            params=params,
            token=self.token,
        )
        wire = json.dumps(payload, ensure_ascii=False) + "\n"

        last_err: Exception | None = None
        for attempt in range(2):
            try:
                if self._sock is None:
                    self.connect()
                assert self._sock is not None
                if timeout is not None:
                    self._sock.settimeout(timeout)
                else:
                    self._sock.settimeout(self.timeout)
                self._wfile.write(wire)
                self._wfile.flush()
                line = self._rfile.readline()
                if not line:
                    raise ConnectionError("Daemon closed socket before responding")
                resp = json.loads(line)
                self.last_ms = float(resp.get("ms", 0.0))
                return resp
            except (BrokenPipeError, ConnectionResetError, ConnectionError) as exc:
                last_err = exc
                self.close()
                if attempt == 1:
                    raise
        assert last_err is not None
        raise last_err

    def call(
        self,
        cmd: str,
        params: dict[str, Any] | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        """Call a daemon command and return its result dict or raise BlenderRPCError."""
        resp = self.call_raw(cmd, params=params, timeout=timeout)
        if not resp.get("ok"):
            err = resp.get("error") or {}
            raise BlenderRPCError(
                code=str(err.get("code", "UNKNOWN_ERROR")),
                message=str(err.get("message", "Unknown daemon error")),
                details=err.get("details") if isinstance(err.get("details"), dict) else {},
                remote_traceback=err.get("traceback"),
                ms=float(resp.get("ms", 0.0)),
            )
        return resp.get("result") or {}

    def ping(self, init_gpu: bool = False) -> dict[str, Any]:
        return self.call("session.ping", {"init_gpu": init_gpu} if init_gpu else {})
