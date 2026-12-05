"""MIT-licensed blender-agent client, supervisor, CLI, and MCP server.

ZERO bpy imports and ZERO imports from blender_agent_daemon. Communicates
strictly over the Unix-domain-socket JSON-RPC protocol.
"""

from .client import BlenderClient, BlenderRPCError
from .supervisor import DaemonSupervisor, find_blender_binary

__all__ = [
    "BlenderClient",
    "BlenderRPCError",
    "DaemonSupervisor",
    "find_blender_binary",
]
