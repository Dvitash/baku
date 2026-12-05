# blender-agent

Agent-first headless Blender. Stock Blender runs as a long-lived headless daemon (EEVEE on Vulkan, no display) that keeps the scene and GPU shaders warm, and agents drive it through typed commands instead of UI clicks or ad-hoc Python: build and inspect scenes, set up materials, modifiers, geometry nodes, rigs and keyframes, render previews and contact sheets, and branch or restore snapshots. The same commands are exposed as a CLI and as an MCP server.

Status: under construction. Start with `docs/RESEARCH.md` (landscape, measurements, proposed architecture) and `prototype/` (the measured spike).

Private. Blender is GPL-3.0; code that runs inside Blender's Python is GPL-3.0 as well (see docs/RESEARCH.md on licensing).
