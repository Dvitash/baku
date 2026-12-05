# blender-agent

Agent-first headless Blender. Stock Blender 5.3 runs as a long-lived daemon behind a
Unix-domain-socket JSON-RPC boundary, keeping the scene, Vulkan GPU context and EEVEE
shader pipelines warm across commands. Agents drive it through typed, discoverable
commands instead of UI clicks or ad-hoc Python: build and inspect scenes, set up
materials, modifiers, geometry nodes, rigs and keyframes, render previews and contact
sheets, and branch or restore snapshots. The same commands are exposed over the
protocol, the `ba` CLI and the MCP server.

Status: Milestone 1 in progress across parallel work packages. `docs/COMMANDS.md` is
generated from the live command registry and reflects whatever is merged in your
checkout. If a command is missing from `ba commands`, it is not available in that
build yet.

## Why a warm daemon

- **Fast feedback.** The prototype boots in ~200 ms, snapshots to `/dev/shm` in single
  digits of milliseconds, and renders a warm 540p EEVEE preview in ~80 ms on an RTX
  5090. Cold `blender -b` pays ~1 s plus shader compilation per render.
- **Typed, not guessed.** Every command has a JSON Schema, an example and result
  fields. The same registry feeds daemon validation, CLI help, MCP tools and these
  docs.
- **Safe headless edits.** Curated handlers use `bpy.data` and `bmesh` rather than
  `bpy.ops`, because ~73% of operators fail `poll()` without a viewport.
- **Clean licensing boundary.** The client, spec, CLI and MCP packages are MIT; only
  the in-Blender daemon is GPL-3.0-or-later. They communicate over a documented
  socket protocol, never by importing each other.

## Requirements

- Linux (the measured target), a working Vulkan/EEVEE GPU recommended.
- Blender 5.3, either on `PATH`, at `~/opt/blender/blender`, or set `BLENDER_BIN`.
- Python 3.11+ and `uv`.

## Quickstart

### 1. Install

~~~bash
git clone <your-checkout-url> blender-agent
cd blender-agent
uv sync --extra dev --python 3.13
export BLENDER_BIN="$HOME/opt/blender/blender"   # if not already on PATH
~~~

### 2. Start a warm session and ping it

~~~bash
uv run ba daemon start --session demo
uv run ba --session demo --pretty session.ping
~~~

The daemon starts on demand for normal commands too; `ba daemon start` just makes the
warm session explicit. Reuse the same `--session` for the whole task.

### 3. Build a small scene

These are Milestone 1 commands. Check `uv run ba commands` first; only merged
commands respond.

~~~bash
uv run ba --session demo session.reset --json '{"width": 640, "height": 360, "samples": 8}'

uv run ba --session demo object.create --json '{
  "name": "Hero",
  "type": "ico_sphere",
  "location": [0, 0, 1],
  "subdivisions": 3
}'

uv run ba --session demo material.create --json '{
  "name": "Clay",
  "base_color": [0.8, 0.35, 0.2, 1.0],
  "roughness": 0.6,
  "clay_preset": true,
  "assign_to": ["Hero"]
}'

uv run ba --session demo camera.configure --json '{
  "name": "Cam",
  "location": [4, -4, 3],
  "look_at": [0, 0, 1],
  "set_active": true
}'

uv run ba --session demo light.configure --json '{
  "name": "Key",
  "light_type": "AREA",
  "location": [3, -2, 4],
  "energy": 500,
  "look_at": [0, 0, 1]
}'
~~~

### 4. Look at it, then iterate

~~~bash
uv run ba --session demo render.preview --json '{
  "width": 320,
  "height": 180,
  "samples": 4,
  "frame": 1
}'
~~~

The result contains the PNG `path` plus `mean_luma`, `clipped_pct` and `is_blank`.
Snapshot before the next risky edit and restore if the preview is wrong:

~~~bash
uv run ba --session demo snapshot.save --json '{"name": "clay-blockout"}'
uv run ba --session demo snapshot.restore --json '{"name": "clay-blockout"}'
~~~

### 5. Stop the session

~~~bash
uv run ba daemon stop --session demo
~~~

### Python quickstart (works with the skeleton)

If the CLI is still a stub in your checkout, the client and supervisor are already
usable:

~~~python
from blender_agent.supervisor import DaemonSupervisor

with DaemonSupervisor(session_id="demo") as client:
    client.call("session.reset", {"width": 320, "height": 180, "samples": 4})
    ping = client.call("session.ping")
    print(ping["blender_version"], ping["gpu_backend"])
~~~

## MCP server

The MCP server speaks stdio and exposes every registered command as a tool
(`scene.inspect` becomes `scene_inspect`). Point an MCP client at `ba mcp`:

~~~json
{
  "mcpServers": {
    "blender-agent": {
      "command": "ba",
      "args": ["mcp", "--session", "agent"],
      "env": {"BLENDER_BIN": "/home/you/opt/blender/blender"}
    }
  }
}
~~~

Preview and contact-sheet tools return an inline PNG image when the command's result
has a `path`. The server starts or reuses the named daemon session and cleans up only
what it owns.

## Documentation

- `docs/ARCHITECTURE.md` - process topology, warm daemon, licensing boundary.
- `docs/PROTOCOL.md` - socket framing, request/response envelopes, error codes.
- `docs/COMMANDS.md` - generated reference for every registered command.
- `docs/AGENT_GUIDE.md` - the observe-act loop, snapshots, render budget, escape
  hatches and animation habits for agents.
- `docs/RESEARCH.md` - landscape analysis, measurements and design rationale.
- `WORKPACKAGES.md` - Milestone 1 package contracts (the implementation map).

## Architecture at a glance

~~~text
Agent / CLI / MCP
        │  newline-delimited JSON-RPC over a 0600 Unix socket
        ▼
MIT process: transport, supervisor, CLI, MCP, docs generator
        │  token-authenticated, validated against SPEC_REGISTRY
        ▼
GPL-3.0 process: stock blender -b --factory-startup
  selectors loop on Blender's main thread
  curated bpy.data / bmesh handlers
  /dev/shm snapshots, RNA + node-socket oracle, render pipeline
~~~

The registry in `src/blender_agent_spec/specs/` is the single source of truth. Adding
a command spec and a matching daemon handler makes it available to the protocol, CLI,
MCP, validation and docs with no separate registration list to edit.

## Development

~~~bash
uv sync --extra dev --python 3.13
uv run pytest
uv run python scripts/generate_docs.py          # rewrite docs/COMMANDS.md
uv run python scripts/generate_docs.py --check  # fail if it is stale
~~~

Tests start a real headless Blender daemon and use tiny frames (typically 320x180,
4 samples). Leave no daemons running after a test or a manual session.

## Licensing

| Path | License | Runs inside Blender? |
| --- | --- | --- |
| `src/blender_agent_spec/`, `src/blender_agent/` | MIT | No |
| `src/blender_agent_daemon/` | GPL-3.0-or-later | Yes |

Blender and `bpy` are GPL-3.0-or-later. The daemon runs in a separate OS process and
communicates over the documented socket protocol; the MIT client side never imports
`bpy` or the daemon package. Rendered frames, movies and `.blend` scenes you create
are your output and are not covered by the GPL. See `LICENSE`, `LICENSE-GPL-3.0` and
`docs/RESEARCH.md` for the full reasoning.
