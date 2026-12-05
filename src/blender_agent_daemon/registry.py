"""Decorator-based handler registry and validated command dispatcher (GPL-3.0-or-later)."""

from __future__ import annotations

import importlib
import pkgutil
from typing import Any, Callable

from blender_agent_spec.protocol import CommandError, ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY
from blender_agent_spec.schema import validate_params

from . import handlers as _handlers_pkg
from .state import DaemonState

HandlerFn = Callable[[dict[str, Any], DaemonState], dict[str, Any]]

_HANDLERS: dict[str, HandlerFn] = {}
_LOADED = False


def handler(name: str) -> Callable[[HandlerFn], HandlerFn]:
    """Register a daemon handler function for command `name`."""

    def decorator(fn: HandlerFn) -> HandlerFn:
        if name in _HANDLERS and _HANDLERS[name] is not fn:
            raise ValueError(f"Duplicate daemon handler registered for '{name}'")
        _HANDLERS[name] = fn
        return fn

    return decorator


def load_all_handlers(force: bool = False) -> None:
    global _LOADED
    SPEC_REGISTRY.load_all(force=force)
    if _LOADED and not force:
        return
    for modinfo in sorted(pkgutil.iter_modules(_handlers_pkg.__path__), key=lambda m: m.name):
        if modinfo.name.startswith("_"):
            continue
        importlib.import_module(f"{_handlers_pkg.__name__}.{modinfo.name}")
    _LOADED = True


def registered_handler_names() -> list[str]:
    load_all_handlers()
    return sorted(_HANDLERS)


def dispatch(cmd: str, params: Any, state: DaemonState) -> dict[str, Any]:
    load_all_handlers()
    spec = SPEC_REGISTRY.get(cmd)
    fn = _HANDLERS.get(cmd)
    if spec is None or fn is None:
        raise CommandError(
            ErrorCode.UNKNOWN_COMMAND,
            f"Unknown command '{cmd}'",
            {"command": cmd, "available_count": len(_HANDLERS)},
        )

    clean_params = {} if params is None else params
    errors = validate_params(clean_params, spec.params_schema)
    if errors:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid parameters for '{cmd}': {'; '.join(errors)}",
            {"command": cmd, "errors": errors},
        )

    prev_dirty = state.dirty
    if spec.mutating:
        state.dirty = True
    try:
        result = fn(clean_params, state)
    except Exception:
        state.dirty = prev_dirty
        raise
    state.command_count += 1
    return result
