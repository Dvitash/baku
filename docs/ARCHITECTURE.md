# Architecture — blender-agent

> **Historical record.** This is the Milestone 1 (Python, `blender -b` subprocess) architecture. It mentions the scenes, hardware and paths used at the time (for example a clay-style production scene and an RTX 5090 on Linux); those are examples, not requirements. The current interface is scene-, style- and platform-neutral: see [AGENT_GUIDE](AGENT_GUIDE.md), [COMMANDS](COMMANDS.md) and [PLATFORMS](PLATFORMS.md).

`blender-agent` is an agent-first headless Blender system inspired by FilmCraft's unified command-bus model. Stock `blender -b --factory-startup` runs as a long-lived headless daemon behind a Unix-domain-socket JSON-RPC boundary, keeping the scene, Vulkan GPU context, and EEVEE shader pipelines warm across commands.

---

## 1. High-Level Topology

```text
  +------------------------------------------------------------------------+
  |  AI Agent / Human / Script                                             |
  +-------------------+---------------------------------+------------------+
                      | MCP stdio (JSON-RPC 2.0)        | CLI (`ba <cmd>`)
                      v                                 v
  +------------------------------------------------------------------------+
  |  MIT Process Boundary  (src/blender_agent/ + src/blender_agent_spec/)  |
  |  * Single source of truth command registry (SPEC_REGISTRY)             |
  |  * CLI (`ba`), MCP stdio server (`ba mcp`), docs generator             |
  |  * DaemonSupervisor (named sessions, auto-start, crash recovery)       |
  |  * Unix-socket client transport (BlenderClient)                        |
  |  * ZERO bpy imports, ZERO blender_agent_daemon imports                 |
  +------------------------------------+-----------------------------------+
                                       | Unix domain socket (0600)
                                       | Newline-delimited JSON-RPC + token
                                       v
  +------------------------------------------------------------------------+
  |  GPL-3.0-or-later Process  (src/blender_agent_daemon/)                 |
  |  Stock `blender -b --factory-startup -P .../main.py`                   |
  |  * selectors-based main-thread socket loop (multi-client safe,         |
  |    strictly single-threaded bpy execution)                             |
  |  * Hot Vulkan GPU & EEVEE shader pipeline                              |
  |  * RAM-backed /dev/shm .blend snapshots (3-6 ms undo & branching)      |
  |  * Curated typed handlers (bpy.data / bmesh, headless-safe)            |
  |  * RNA + live node-socket search oracle & typed escape hatches         |
  +------------------------------------------------------------------------+
```

---

## 2. Package Layout & Licensing Boundary

| Package | License | Imports `bpy`? | Purpose |
|---|---|---:|---|
| `src/blender_agent_spec/` | **MIT** | No | Wire protocol, error codes, `CommandSpec`, JSON Schema validator, auto-discovered `SPEC_REGISTRY` (`specs/*.py`). Pure Python stdlib. |
| `src/blender_agent/` | **MIT** | No | `BlenderClient`, `DaemonSupervisor`, `ba` CLI, stdio MCP server, `COMMANDS.md` generator. Talks to Blender strictly via IPC socket. |
| `src/blender_agent_daemon/` | **GPL-3.0-or-later** | **Yes** | Runs only inside stock `blender -b`. Imports `bpy` + MIT `blender_agent_spec` (GPL-3.0-compatible when combined inside Blender). |

### Why process separation matters
1. **Clean licensing:** Blender and `bpy` are GPL-3.0-or-later. Keeping the client/CLI/MCP/spec packages in a separate OS process communicating over a documented JSON-RPC socket keeps the client side MIT-licensed.
2. **Crash isolation:** Native C/Vulkan crashes or OOMs inside Blender terminate only the worker subprocess. The supervisor detects EOF, respawns a fresh worker (~200 ms), and can restore the last `/dev/shm` snapshot.
3. **Zero C++ forks:** Stock Blender 5.3.0 headless already boots in ~203 ms and initializes Vulkan EEVEE with no X11/Wayland/EGL server.

---

## 3. Single Source of Truth

Every command is defined once as a `CommandSpec` in `src/blender_agent_spec/specs/<domain>.py`:
- `name` (dot-namespaced, e.g. `object.create`)
- `category`, `summary`, `description`
- `params_schema` and `result_schema` (JSON Schema)
- `examples`, `mutating`, `returns_image`

`SPEC_REGISTRY.load_all()` discovers all `specs/*.py` modules automatically via `pkgutil.iter_modules`. From this single registry we derive:
1. **Daemon input validation** (`blender_agent_daemon.registry.dispatch` validates every request against `params_schema`).
2. **CLI help & argument parsing** (`ba commands`, `ba describe <cmd>`, `ba <cmd> --json ...` or `--flag value`).
3. **MCP tool definitions** (`tools/list` emits every command with `inputSchema = spec.params_schema`).
4. **Reference documentation** (`scripts/generate_docs.py` generates `docs/COMMANDS.md`).

Daemon handlers live in `src/blender_agent_daemon/handlers/<domain>.py` using `@handler("<cmd>")` and are likewise auto-discovered. Tests assert 100% parity between `SPEC_REGISTRY.names()` and registered daemon handlers.

---

## 4. Warm GPU, Snapshots, and Headless-Safe Design

- **Main-thread selector loop:** `server.py` uses `selectors.DefaultSelector` on Blender's main thread so multiple clients (CLI, MCP, tests) can stay connected simultaneously while every `bpy` call runs sequentially on the main thread (avoiding Blender thread-safety crashes).
- **Snapshots in `/dev/shm`:** Blender's built-in undo stack is disabled in background mode (`bpy.ops.ed.undo.poll() == False`). `snapshot.save` writes a `.blend` copy to `/dev/shm/blender-agent/<session-pid>/` (~3 ms) and `snapshot.restore` calls `bpy.ops.wm.open_mainfile` (~4-6 ms) **without losing the hot Vulkan/EEVEE shader cache**.
- **`bpy.data` & `bmesh` over `bpy.ops`:** Over 72% of `bpy.ops` operators fail `poll()` without a 3D Viewport. All curated commands operate directly on `bpy.data`, `bmesh`, and depsgraph evaluation; `ops.call` exists as an escape hatch with pre-flight `poll()` reporting.
- **Blender 5.x compatibility:** Centralized in `src/blender_agent_daemon/compat.py` (layered action channelbags, safe `gpu.init()`, `node_tree` helpers, numpy image luminance stats).
- **Driver safety:** `rig.drive` enforces `driver.is_simple_expression == True` by default so saved `.blend` files evaluate without Python auto-exec (`allow_python_expr=True` available as explicit opt-in).
