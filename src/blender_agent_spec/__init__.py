"""MIT-licensed protocol, JSON schemas, and single-source-of-truth command registry.

This package has ZERO bpy imports and ZERO third-party dependencies so it can
be imported cleanly by both the MIT client/CLI/MCP side and the GPL-3.0
in-Blender daemon side.
"""

from .protocol import (
    PROTOCOL_VERSION,
    CommandError,
    ErrorCode,
    make_error_response,
    make_request,
    make_success_response,
)
from .registry import SPEC_REGISTRY, SpecRegistry
from .schema import CommandSpec, validate_params

__all__ = [
    "PROTOCOL_VERSION",
    "CommandError",
    "ErrorCode",
    "CommandSpec",
    "SPEC_REGISTRY",
    "SpecRegistry",
    "make_request",
    "make_success_response",
    "make_error_response",
    "validate_params",
]
