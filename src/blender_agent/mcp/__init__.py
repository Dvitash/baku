"""MCP stdio server package for blender-agent (MIT).

The server is zero-dependency (Python standard library only) and exposes every
command in SPEC_REGISTRY as an MCP tool over newline-delimited JSON-RPC 2.0 on
stdin/stdout. Use run_mcp_stdio() as the "ba mcp" entry point.
"""

from .server import (
    DEFAULT_PROTOCOL_VERSION,
    MCPServer,
    SERVER_NAME,
    SERVER_VERSION,
    SUPPORTED_PROTOCOL_VERSIONS,
    run_mcp_stdio,
)

__all__ = [
    "DEFAULT_PROTOCOL_VERSION",
    "MCPServer",
    "SERVER_NAME",
    "SERVER_VERSION",
    "SUPPORTED_PROTOCOL_VERSIONS",
    "run_mcp_stdio",
]
