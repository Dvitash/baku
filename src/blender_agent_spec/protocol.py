"""Newline-delimited JSON-RPC wire protocol definitions (MIT)."""

from __future__ import annotations

from typing import Any

PROTOCOL_VERSION = "1.0"


class ErrorCode:
    AUTH_ERROR = "AUTH_ERROR"
    PARSE_ERROR = "PARSE_ERROR"
    UNKNOWN_COMMAND = "UNKNOWN_COMMAND"
    VALIDATION_ERROR = "VALIDATION_ERROR"
    NOT_FOUND = "NOT_FOUND"
    INVALID_STATE = "INVALID_STATE"
    DRIVER_UNSAFE = "DRIVER_UNSAFE"
    BLENDER_ERROR = "BLENDER_ERROR"
    INTERNAL_ERROR = "INTERNAL_ERROR"


class CommandError(Exception):
    """Structured domain error raised by daemon command handlers."""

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

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {"code": self.code, "message": self.message}
        if self.details:
            out["details"] = self.details
        return out


def make_request(
    req_id: str,
    cmd: str,
    params: dict[str, Any] | None = None,
    token: str | None = None,
) -> dict[str, Any]:
    req: dict[str, Any] = {
        "id": req_id,
        "cmd": cmd,
        "params": params if params is not None else {},
    }
    if token is not None:
        req["token"] = token
    return req


def make_success_response(
    req_id: str | None,
    result: Any,
    ms: float,
) -> dict[str, Any]:
    return {
        "id": req_id,
        "ok": True,
        "ms": round(ms, 3),
        "result": result,
    }


def make_error_response(
    req_id: str | None,
    code: str,
    message: str,
    ms: float,
    details: dict[str, Any] | None = None,
    tb: str | None = None,
) -> dict[str, Any]:
    err: dict[str, Any] = {"code": code, "message": message}
    if details:
        err["details"] = details
    if tb:
        err["traceback"] = tb
    return {
        "id": req_id,
        "ok": False,
        "ms": round(ms, 3),
        "error": err,
    }
