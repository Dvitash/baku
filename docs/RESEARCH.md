# Agent-First Headless Blender — Feasibility Report & Prototype Benchmarks

> **Historical record.** This is the original feasibility study. It mentions the scenes, hardware and paths used at the time (for example a clay-style production scene and an RTX 5090 on Linux); those are examples, not requirements. The current interface is scene-, style- and platform-neutral: see [AGENT_GUIDE](AGENT_GUIDE.md), [COMMANDS](COMMANDS.md) and [PLATFORMS](PLATFORMS.md).

**Date:** 2026-12-05  
**Target host:** `linux` (32 CPU cores, NVIDIA GeForce RTX 5090 32 GB shared, portable Blender 5.3.0 at `~/opt/blender/blender`)  
**Prototype artifacts:** `~/work/blender-agent/`

---

## 1. Executive Verdict

**Verdict: Build our own thin, FilmCraft-inspired agent-first daemon + CLI/MCP facade wrapping stock `blender -b --factory-startup`** (do **not** fork/strip Blender's C++ source, and do **not** adopt `ahujasid/mcp-for-blender` or `sandraschi/blender-mcp` directly; selectively borrow implementation patterns from `storytold/filmcraft` and MIT-licensed helpers from `dcc-mcp/dcc-mcp-blender`).

### Why this is the clear winner
1. **Stock Blender 5.3.0 headless already solves the hardest problem.** Without any display server (no X11/Wayland/EGL), `blender -b --factory-startup` initializes Vulkan on the RTX 5090, boots a Unix-socket JSON-RPC daemon in **202.9 ms**, executes typed scene-building commands in **0.05–1.24 ms**, and renders EEVEE frames in **79.3 ms** (540p preview, 8 samples) and **169.1 ms** (1080p, 16 samples) once warm — a **13.4×** and **7.2×** speedup over cold `blender -b` per render.
2. **Snapshots in `/dev/shm` give 3–6 ms undo/branching without losing GPU warmth.** Blender's native undo stack is disabled in background mode (`bpy.ops.ed.undo.poll() == False`). Saving/restoring `.blend` snapshots in RAM (`/dev/shm`) takes **3.0–6.4 ms** and **preserves the hot Vulkan device and EEVEE shader pipeline** (60.5 ms post-restore render vs 1,443.4 ms cold compile).
3. **No existing project fits our workflow cleanly.** Existing Blender MCP tools fall into three buckets: (a) GUI-first addons (`ahujasid/mcp-for-blender`) relying on an open window + ad-hoc `execute_blender_code`; (b) cold-subprocess wrappers (`sandraschi/blender-mcp`, `cli-anything-blender`, `blender-cli`) that pay ~1.1–1.2 s cold start + shader recompile on every render; or (c) multi-DCC studio platforms (`dcc-mcp-blender` + `dcc-mcp-core`) carrying heavy Rust/gateway/49-DCC machinery while still missing our animation-first primitives (control-empty custom properties, simple-expression driver verification, stepped-on-2s F-modifiers, `/dev/shm` branching snapshots, contact sheets, and parallel chunked render dispatch).
4. **Custom C++ "stripped-down" builds (`WITH_HEADLESS`) are not worth maintaining.** Measured on `~/opt/blender` (1.3 GB), the bulk is core rendering/IO libraries (`libusd`, `libosl`, `libopenvdb`, `OIDN`, `Embree`, `Cycles`: 462 MB) and bundled Python (382 MB) — not UI. `WITH_HEADLESS` only removes X11/Wayland/SDL/OpenXR windowing; stock `blender -b` already boots in 203 ms.
5. **Process/IPC separation keeps GPL-3.0 cleanly bounded.** Running stock `blender -b` as a worker subprocess behind a JSON-RPC socket/stdio boundary lets our CLI/MCP server and orchestration code stay permissively licensed (or private), whereas importing the `bpy` Python wheel in-process pulls GPL-3.0 directly into the host process.

---

## 2. Landscape Analysis (Existing Work)

### What "FilmCraft" is — and why it's the right blueprint
[**FilmCraft**](https://github.com/storytold/filmcraft) (19.5k stars, Apache-2.0/MIT, pure Rust by ArtCraft) is an open-source nonlinear video editor **architected from the ground up to be driven by AI agents** (see [`docs/agents.md`](https://github.com/storytold/filmcraft/blob/main/docs/agents.md) and [`docs/control-protocol.md`](https://github.com/storytold/filmcraft/blob/main/docs/control-protocol.md)). Every action in the editor is a typed engine command (650+ commands discoverable via `filmcraft-cli commands`). The UI, CLI, newline-delimited JSON loopback control channel, and MCP stdio server (`filmcraft-cli mcp --headless`) all dispatch the exact same commands, returning structured state + snapshot IDs so agents never guess. Adjacent projects in the same ecosystem — [**Showrig**](https://github.com/tweakyourpc/showrig) and [**Reelwright**](https://github.com/mbaneshi/reelwright) — orchestrate headless Blender + FilmCraft together in film pipelines, but still drive Blender via bespoke templates/scripts rather than a FilmCraft-grade headless Blender engine.

### Comparison Table

| Project | Stars / Status (Dec 2026) | What it does | Headless? | Headless EEVEE? | Interface | License | Gaps for our use |
|---|---|---|---|---|---|---|---|
| [**storytold/filmcraft**](https://github.com/storytold/filmcraft) | 19.5k · Active | Pure-Rust NLE built agent-first (650+ typed commands, headless engine, snapshot IDs) | Yes (`--headless`) | N/A (video editor) | CLI, JSON-lines TCP, MCP stdio | Apache-2.0 / MIT | Not a 3D engine — **our design blueprint**, not a Blender replacement. |
| [**ahujasid/mcp-for-blender**](https://github.com/ahujasid/mcp-for-blender) *(ex `blender-mcp`)* | 37.2k · Active | Most popular Blender MCP plugin; TCP addon + FastMCP server + PolyHaven/Meshy/Tripo/Hyper3D | No (GUI-first addon via `bpy.app.timers`) | GUI viewport only | MCP stdio -> TCP :9876 | GPL-3.0 | Requires open UI; relies heavily on raw `execute_blender_code`; no headless daemon, no snapshots/undo, no animation/driver/contact-sheet primitives; GPL-3.0. |
| [**dcc-mcp/dcc-mcp-blender**](https://github.com/dcc-mcp/dcc-mcp-blender) (+ [`dcc-mcp-core`](https://github.com/dcc-mcp/dcc-mcp-core)) | 75 · Active | Typed Blender MCP adapter in 49-DCC catalog; covers mesh, UV, materials, node graphs, Blender 5.x layered actions, drivers, RNA query | Yes (`blender_bootstrap.py`) | Yes (inside `blender -b`) | Embedded Streamable HTTP MCP + `dcc-mcp-cli` | MIT (PyPI) / GPL-3.0 (Extensions ZIP) | Heavy dependency on `dcc-mcp-core` multi-DCC Rust/gateway/lease stack; HTTP server embedded in Blender; no `/dev/shm` branching snapshots, no stepped-on-2s/control-rig/contact-sheet workflow, no parallel chunked render. **Best code reference for layered-action & bounded RNA query helpers.** |
| [**sandraschi/blender-mcp**](https://github.com/sandraschi/blender-mcp) | 70 · Active | Headless-first FastMCP server with 41 portmanteau tools (mesh, VSE, GP, VRM, splats) + optional GUI bridge | Yes (default) | Yes (via `blender -b`) | MCP (stdio/HTTP) + React/Tauri app | MIT | Spawns cold `blender --background` subprocesses in headless mode (loses shader/GPU warmth); bloated with VRChat/Tauri/splat scope; lacks warm daemon + snapshots. |
| [**HKUDS/CLI-Anything**](https://github.com/HKUDS/CLI-Anything/blob/main/skills/cli-anything-blender/SKILL.md) (`cli-anything-blender`) | 71k (monorepo) · Active | Stateful CLI/REPL editing a JSON scene spec, generating `bpy` scripts and invoking `blender -b` on render | Yes | Yes (cold) | CLI / REPL (`--json`) | Apache-2.0 | Operates on a toy JSON subset rather than live Blender data; cannot inspect/edit real `.blend` rigs, GeoNodes, or modifiers; cold start every render. |
| [**renezander030/blender-cli**](https://github.com/renezander030/blender-cli) | 7 · Active (v0.9) | Zero-dependency single-file CLI running agent-authored `bpy` headless with clean JSON stdout & render passes | Yes | Yes (cold) | CLI (JSON in/out) | MIT | Explicitly "your agent writes the `bpy`"; cold process per call; no persistent scene/shader cache or typed command layer. |
| [**igamenovoer/blender-remote**](https://github.com/igamenovoer/blender-remote) | 9 · Maintained | JSON-RPC addon + CLI + MCP + Python client with `--background` keep-alive mode | Yes (`--background`) | Yes | JSON-RPC TCP :6688, CLI, MCP, Python | MIT | Explicitly does *not* provide a typed Blender API ("We DO NOT try to map all Blender Python API"); thin `execute_python` tunnel only. |
| [**mozi1924/blender_mcp**](https://github.com/mozi1924/blender_mcp) | 0 · Experimental | Rust + PyO3 embedded MCP server for Blender 5.x with RNA-driven Python runtime | Intended | Unverified | Embedded MCP | GPL-3.0 | Very early / 0 stars / experimental refactor branch; embedded Rust+PyO3 couples tightly to Blender's Python ABI and GPL. |
| [**PyPI `bpy` 5.3.0**](https://pypi.org/project/bpy/) (`WITH_PYTHON_MODULE`) | Official · Mature | Blender compiled as an importable Python C-extension (`import bpy`) | Yes | **Yes (verified! Vulkan RTX 5090, 41 ms warm)** | Python API | GPL-3.0 | Strict Python version lock (`==3.13.*` only); 408 MB wheel / 1.0 GB unpacked; in-process GPL virality; no crash isolation from host server. |
| [**Blender `WITH_HEADLESS`**](https://github.com/blender/blender/blob/main/build_files/cmake/config/blender_headless.cmake) | Official CMake flag | Builds Blender without X11/Wayland/SDL/OpenXR/audio | Yes | Yes (via `GHOST_SystemHeadless` + Vulkan [PR #131682](https://projects.blender.org/blender/blender/pulls/131682)) | CLI / Python | GPL-3.0 | Requires building & maintaining C++ Blender from source; saves almost nothing in startup time or size over stock `blender -b`. |
| [**DLR-RM/BlenderProc**](https://github.com/DLR-RM/BlenderProc) | 3.8k · Mature | Procedural synthetic CV training data pipeline on top of Blender | Yes | Cycles-focused | Python library + CLI | GPL-3.0 | Built for ML dataset generation (depth/segmentation/BOP), not interactive agent film authoring or animation rigging. |
| [**google-research/kubric**](https://github.com/google-research/kubric) | 2.9k · Low activity | Synthetic multi-object video dataset generator (PyBullet + Blender) | Yes | Cycles-focused | Python library (Docker) | Apache-2.0 *(note [issue #241](https://github.com/google-research/kubric/issues/241) on GPL interaction)* | Synthetic data abstraction hides Blender's native shader/modifier/GeoNodes/animation capabilities; older Blender lag. |
| [**princeton-vl/infinigen**](https://github.com/princeton-vl/infinigen) | 7.5k · Active | Procedural photorealistic 3D world & indoor generator (GeoNodes + Blender) | Yes | Cycles-focused | Python CLI / Gin configs | BSD-3-Clause | World/asset generator for CV research, not a general-purpose interactive agent command interface. |
| [**Blender Flamenco**](https://flamenco.blender.org/) ([source](https://projects.blender.org/studio/flamenco/)) | Official · Production | Studio render farm manager (Go Manager + Workers + OpenAPI + Blender addon) | Yes (workers) | Yes | REST OpenAPI + Web UI | GPL-3.0 | Render-farm job queue only — orthogonal to scene authoring/look-dev (useful later if we scale batch rendering across multiple GPU nodes). |

---

## 3. Hands-On Proof & Measured Benchmarks (on `linux`, RTX 5090, Blender 5.3.0)

All prototypes live in `~/work/blender-agent/` and were executed against `~/opt/blender/blender` (5.3.0, Vulkan backend, NVIDIA GeForce RTX 5090).

### (a) Long-Lived Headless Daemon vs Cold `blender -b` (`daemon.py`, `bench_warm_vs_cold.py`, `probe_extra.py`)

We implemented a blocking main-thread Unix-domain-socket JSON-RPC daemon running inside stock `blender -b --factory-startup -P daemon.py`, built a realistic procedural scene (ground plane, subsurfed + displaced hero mesh, procedural Noise+Voronoi+Bump+Principled materials with SSS, `CTRL_Hero` empty with typed custom properties, simple-expression drivers, Bezier + Stepped-on-2s F-modifiers, 2 area lights, tracked camera), saved/restored `/dev/shm` snapshots, and benchmarked EEVEE renders vs cold `blender -b`.

| Metric | Measured Result | Notes |
|---|---:|---|
| Daemon cold boot (`blender -b` -> `READY`) | **202.9 ms** | Stock portable Blender 5.3.0, `--factory-startup` |
| IPC round-trip (`ping`, median of 20) | **0.019 ms** | Unix socket, newline-delimited JSON |
| `scene.reset` (`read_factory_settings`) | **27.1 ms** | Full clean scene reset |
| `object.create` (mesh / light / cam / empty) | **0.05 – 1.00 ms** | Wall-clock round-trip |
| `modifier.add` (Displace+Noise, Subsurf) | **0.05 – 0.13 ms** | Direct `bpy.data` API |
| `material.create_procedural` (7-node graph) | **0.83 – 1.24 ms** | Noise + Voronoi + Mix + Bump + Principled |
| `object.set` (custom props + UI metadata / `look_at`) | **0.25 – 0.50 ms** | Includes `view_layer.update()` |
| `driver.add` (simple-expression validated) | **0.06 – 0.16 ms** | Returns `is_simple_expression: true` |
| `animation.keyframe` (4 keys + Stepped-2s F-mod) | **0.07 – 0.18 ms** | Handles Blender 5.x layered action channelbags |
| `scene.info` (structured scene graph dump) | **0.14 ms** | Full object/transform/modifier/prop JSON |
| Total scene build (20 typed commands) | **~5.5 ms** | Excluding initial `scene.reset` |
| `snapshot.save` to `/dev/shm` (105 KB `.blend`) | **2.96 ms** (warm) / **25.2 ms** (1st) | RAM-backed checkpoint |
| `snapshot.restore` from `/dev/shm` (`open_mainfile`) | **3.70 – 6.36 ms** | **Preserves hot Vulkan/EEVEE shaders!** |
| **Warm EEVEE Render #1** (1080p, 16 spp — cold shader compile) | **1,890.7 ms** | One-time per-process Vulkan + EEVEE shader compile |
| **Warm EEVEE Render steady-state** (1080p, 16 spp, median of 5) | **169.1 ms** (166.7–173.1 ms*) | *Frame 2 was 584 ms as pipeline settled; frames 3–6 were 167–173 ms* |
| **Cold `blender -b scene.blend -f 20`** (1080p, 16 spp, median of 3) | **1,224.0 ms** (1,134–1,229 ms) | **7.24× slower than warm daemon** |
| **Warm EEVEE Preview** (960×540, 8 spp, median of 5) | **79.3 ms** (74.8–86.4 ms) | Sub-100 ms look-dev feedback loop! |
| **Cold `blender -b` Preview** (960×540, 8 spp, median of 3) | **1,061.8 ms** (1,057–1,095 ms) | **13.39× slower than warm daemon** |
| **Warm 1080p render after procedural material edit** | **199.7 ms** | Only +31 ms shader delta vs +1,720 ms cold start |
| **Warm 540p render immediately after `snapshot.restore`** | **60.5 ms** (vs 64.1 ms pre-restore) | **0 ms shader recompile penalty on undo/branch!** |

**Important Blender 5.3 headless gotchas discovered during prototyping:**
- Calling `gpu.platform.backend_type_get()` before the first render raises `SystemError: GPU functions for drawing requires the gpu module to be initialized. See gpu.init.` Calling `gpu.init()` once on startup (or lazily on first render) resolves it cleanly.
- `bpy.ops.ed.undo.poll()` returns `False` in `-b` background mode, confirming that `/dev/shm` `.blend` snapshots are the right undo/checkpoint mechanism.
- Rendered output verified (`bench_out/warm_1080_f20.png`): 1920×1080, 1.8 MB PNG, non-blank lit pixels (mean 0.623, max 1.0).

### (b) RNA & Node Socket Introspection (`introspect_rna.py`, `probe_extra.py`)

| Metric | Measured Result |
|---|---:|
| Static RNA introspection runtime | **132 ms** |
| Dynamic node-socket introspection runtime (temp node groups) | **53 ms** |
| RNA structs (`bpy.types`) | **4,102** |
| Direct properties / methods / enum items | **10,285** / **2,310** / **14,438** |
| `bpy.ops` operators (across 78 categories) | **2,559** (**6,523** parameters) |
| Operators passing `poll()` in default headless mode | **693 (27.1%)** |
| Operators failing `poll()` in default headless mode | **1,866 (72.9%)** |
| Shader / Geometry / Compositor / Function nodes | **108** / **292** / **92** / **57** |
| Dynamically extracted node sockets (475 instantiable nodes) | **2,308** sockets |
| Modifiers / Constraints | **97** / **87** |
| Full schema JSON size (uncompressed / gzipped) | **3.83 MB** / **532.5 KB** |
| Compact searchable index JSON size | **206.0 KB** |

**Key usability conclusions from RNA introspection:**
1. **Do NOT expose 2,559 operators as MCP tools.** At 3.83 MB (~900K+ tokens), raw RNA explodes agent context, and **72.9% of `bpy.ops` operators fail `poll()` in headless mode** because they assume a UI area/region (`view3d`, `outliner`, `graph`, `node`, `sequencer`, `paint`) or active edit mode.
2. **Static RNA structs miss node sockets.** For example, `ShaderNodeBsdfPrincipled.bl_rna.properties` exposes only 2 enum settings (`distribution`, `subsurface_method`); all 30+ shader inputs (`Base Color`, `Roughness`, `Subsurface Weight`, etc.) exist only on instantiated `node.inputs`/`node.outputs`. Dynamic node instantiation extracts all 2,308 sockets in **53 ms**.
3. **Best hybrid design:** Use a **curated ~38-command high-level data-API layer** (backed by `bpy.data` / `bmesh` — 100% headless-safe, zero UI context fragility) **plus** an on-demand **RNA/Node schema oracle** (`schema.search`, `schema.describe`) and typed generic escape hatches (`rna.set`, `rna.get`, `ops.call` with optional context override, and audited `script.exec` for one-off procedural `bmesh` sculpts).

### (c) PyPI `bpy` Module Headless EEVEE Test (`test_bpy_module.py`)

Installed via `uv venv --python 3.13 .venv-bpy && uv pip install bpy==5.3.0`:
- **Wheel / Installed size:** **407.7 MiB** download (`bpy-5.3.0-cp313-cp313-manylinux_2_28_x86_64.whl`) / **1,003 MiB** unpacked venv.
- **Python constraint:** Strictly `==3.13.*` (incompatible with system Python 3.14 without a dedicated 3.13 venv).
- **`import bpy` time:** **553.3 ms**.
- **Headless EEVEE on RTX 5090:** **WORKS OUT OF THE BOX** — `VULKAN` backend, `NVIDIA GeForce RTX 5090`, zero X11/Wayland/EGL setup!
  - Render #1 (960×540, 8 spp, cold shaders): **1,617.8 ms**
  - Render #2 (warm shaders, mutated transform): **41.2 ms** (**39.2×** speedup!)
  - Verified non-blank PNG (531 KB, 4000/4000 sampled pixel channels > 0.01).

**Verdict on `bpy` wheel vs stock `blender -b`:** `bpy` works technically, so it is a viable packaging option if we ever want a `uv`-installable worker without a separate Blender tarball. However, **stock `blender -b` is strictly better as the primary runtime** because: (1) it avoids GPL-3.0 linking into our MCP/CLI host process; (2) it isolates Blender segfaults/OOMs behind a supervised subprocess boundary; (3) it decouples our host Python/Rust/TS version from Blender's pinned CPython 3.13; and (4) it boots faster (203 ms vs 553 ms `import bpy`) and already matches our production `~/opt/blender/blender` binary.

---

## 4. Feasibility Deep-Dive: "Stripped Down" Build & GPL Licensing

### What "stripped down" actually means in Blender
Disk breakdown of `~/opt/blender` (1.3 GB total):
- `blender` binary: **188 MB**
- `lib/`: **462 MB** — dominated by `libusd_ms.so` (78 MB), `liboslexec.so` + `liboslcomp.so` (111 MB), `libopenvdb.so` (56 MB), `libOpenImageDenoise_*` (61+ MB), `libcycles_kernel_oneapi_aot.so` (41 MB), `libembree4.so` (27 MB)
- `5.3/python/`: **382 MB** (embedded CPython + NumPy)
- `5.3/datafiles/`: **133 MB** (AgX/OCIO color management, studio lights, fonts, locales)
- `5.3/scripts/`: **96 MB** (core Python modules + UI scripts + bundled extensions)

In Blender's [`CMakeLists.txt`](https://github.com/blender/blender/blob/main/CMakeLists.txt) and [`blender_headless.cmake`](https://github.com/blender/blender/blob/main/build_files/cmake/config/blender_headless.cmake), `WITH_HEADLESS=ON` only disables X11/Wayland/SDL/DBus/IME/OpenXR windowing (and optionally audio/FFmpeg). It does **not** strip the heavy rendering/USD/OpenVDB/OSL/Cycles libraries (which we want to keep anyway for "everything Blender can do"). With stock `blender -b --factory-startup` already booting in **203 ms**, building and maintaining a custom C++ Blender binary yields negligible benefit for high ongoing maintenance cost.

### GPL-3.0 Licensing Implications
Blender (and `bpy`) is licensed under **GPL-3.0-or-later** ([Blender License FAQ](https://www.blender.org/about/license/)).
- **Inside Blender (worker script / addon):** Any Python code that imports `bpy` and is distributed must be GPL-compatible (GPL-3.0, or MIT/Apache-2.0 which are GPL-3.0-compatible when combined with Blender). For purely internal/private rendering (never distributing the software), GPL imposes no distribution obligations at all.
- **External CLI / MCP server / Agent SDK (`blenderctl`):** Communicates with the worker strictly over a documented **Unix-socket / stdio JSON-RPC protocol** (separate OS process, no `bpy` import, no shared address space). Under the FSF/Blender FAQ interpretation, an independent program communicating with a GPL process over standard IPC/sockets can carry any license (MIT/Apache-2.0/proprietary), just as `sandraschi/blender-mcp`, `dcc-mcp-core`, and `blender-remote` do.
- **Generated assets (`.blend`, PNGs, EXRs, MP4s):** Blender's output is **never** covered by the GPL; we own 100% of all rendered films and `.blend` scenes.

---

## 5. Proposed Architecture & Command Set

Inspired directly by **FilmCraft's** unified command-bus model (`CLI + MCP + JSON-lines socket -> single headless engine`):

```text
  +---------------------------------------------------------------------+
  |  AI Agent (OpenCode / Claude / Script / CI)                         |
  +---------------+-------------------------------+---------------------+
                  | MCP (stdio)                   | CLI (`blenderctl`)
                  v                               v
  +---------------------------------------------------------------------+
  |  blenderctl / blender-agent-mcp  (MIT / Apache-2.0, lightweight)    |
  |  * Session & worker supervisor (auto-start, crash recovery, auth)   |
  |  * Snapshot stack manager (/dev/shm/*.blend, named branches/undo)   |
  |  * Contact-sheet & ffmpeg encoder helper (preview MP4, strip.jpg)   |
  |  * Parallel chunked render fan-out (spawns N workers from .blend)   |
  |  * Compact schema cache & search index (RNA + node sockets)         |
  +-------------------------------+-------------------------------------+
                                  | Unix socket (newline-delimited JSON)
                                  | 0.02 ms IPC * token-authenticated
                                  v
  +---------------------------------------------------------------------+
  |  blenderd_worker.py  (stock `blender -b --factory-startup`, GPLv3)  |
  |  * Main-thread blocking JSON-RPC loop (zero timer polling overhead) |
  |  * Hot Vulkan GPU + EEVEE shader pipeline cache                     |
  |  * Layer 1: Curated typed commands (bpy.data / bmesh, headless-safe)|
  |  * Layer 2: Node-graph compiler (Shader / Geometry / Compositor)    |
  |  * Layer 3: Animation/Rigging (CTRL props, simple drivers, on-2s)   |
  |  * Layer 4: Validation + RNA/Op schema oracle & escape hatches      |
  +---------------------------------------------------------------------+
```

### Curated Command Set (~38 Typed Commands in 9 Namespaces)

Designed specifically around our real animation production patterns (`blender-kit/styles/{clay,paper,toon}`) plus full Blender generality:

1. **`session.*` (Lifecycle & Snapshots)**
   - `session.info` (Blender version, GPU backend/device, VRAM, dirty state, snapshot stack)
   - `session.reset` (empty/factory scene + render preset)
   - `session.open` / `session.save` (`.blend` I/O; inert by default without `--autoexec`)
   - `session.snapshot` (`name`, saves to `/dev/shm` in ~3 ms)
   - `session.restore` (`name` or `-1` for undo; restores in ~4–6 ms, keeps Vulkan warm)
   - `session.diff` (structured scene-graph diff against a named snapshot)
2. **`scene.*` (Inspection & Validation)**
   - `scene.inspect` (bounded JSON graph: objects, transforms, hierarchy, bounds, modifiers, constraints, materials, cameras, lights, frame range)
   - `scene.object_inspect` (deep details for 1 object: mesh stats, custom props + ranges, drivers, fcurves, evaluated world-space bbox at frame `F`)
   - `scene.validate` (checks: non-simple drivers = 0, missing camera, unlinked/broken textures, zero-area lights, objects outside camera frustum, render settings sanity)
3. **`object.*` (Scene Graph & Geometry)**
   - `object.create` (primitives, empty, camera, light, curve, text, mesh from vertices/faces)
   - `object.transform` / `object.set` (location, rotation, scale, parent, collection, visibility, `look_at`, custom properties with min/max/description UI metadata)
   - `object.delete` / `object.duplicate` / `object.join`
   - `mesh.bmesh_ops` (structured procedural mesh ops: subdivide, extrude, bevel, smooth, Gaussian/formula vertex deform, curve-to-tube)
4. **`modifier.*` & `constraint.*`**
   - `modifier.add` / `modifier.set` / `modifier.remove` / `modifier.apply` (supports all 97 modifiers including `NODES`, `SOLIDIFY`, `DISPLACE`, `SUBSURF`, `BEVEL`, physics)
   - `constraint.add` / `constraint.set` / `constraint.remove` (all 87 constraints, e.g. `STRETCH_TO`, `COPY_LOCATION`, `TRACK_TO`)
5. **`nodegraph.*` (Unified Shader, Geometry Nodes & Compositor)**
   - `nodegraph.inspect` (dump nodes, socket defaults, links of a Material, World, NodeGroup, GeoNodes modifier, or Compositor)
   - `nodegraph.apply` (**declarative graph patch/spec**: list of typed nodes + socket values + links, validated against live socket names; idempotent create-or-update, handles reusable NodeGroups like `ClaySurface` or `ToonMat`)
   - `material.assign` (assign material to object/slot/faces)
6. **`rig.*` & `anim.*` (Our Production Animation Core)**
   - `rig.define_controls` (bulk-create typed custom properties on a `CTRL_*` empty with default/min/max/desc)
   - `rig.drive` (attach driver to any RNA data path; enforces & reports `is_simple_expression` so `.blend` renders without Python auto-exec)
   - `anim.keyframe_batch` (declarative gag DSL: `{object: {prop: [[frame, val, interp, easing], ...]}}`, natively supports Blender 5.x layered action channelbags)
   - `anim.fmodifier` (apply `STEPPED` on 2s, `NOISE` boil, `CYCLES`, etc. across selected curves)
   - `anim.pose_eval` (evaluate scene at frame `F` and return evaluated world transforms/bounds/control values)
7. **`render.*` (Fast Observe Loop & Production Output)**
   - `render.configure` (engine `BLENDER_EEVEE` / `CYCLES`, resolution, samples, color management `AgX`/`Standard`, exposure, passes/AOVs, DOF)
   - `render.preview` (warm 540p/8spp PNG in ~80 ms, optionally returns inline MCP `ImageContent` + pixel luminance stats to detect black/clipped frames)
   - `render.frame` (full-res still to path)
   - `render.contact_sheet` (renders `K` frames — e.g. 6 or 12 — in the **same warm process** in ~0.5–1.0 s total and tiles them into a labeled grid PNG/JPG for instant visual inspection)
   - `render.sequence` (chunked parallel render: saves `.blend`, fans out `N` headless workers across frame ranges + encodes MP4/preview/strip via `ffmpeg`)
8. **`asset.*` & `addon.*`**
   - `asset.import` / `asset.export` (GLB/GLTF, USD, Alembic, FBX, OBJ, SVG, HDRI world setup, `.blend` append/link)
   - `addon.list` / `addon.enable` (manage installed Blender extensions/add-ons)
9. **`schema.*` & Escape Hatches ("Everything Blender Can Do")**
   - `schema.search` (keyword search across all 4,102 RNA structs, 2,559 operators, 475 node types + 2,308 sockets)
   - `schema.describe` (exact typed JSON schema for one struct, operator, or node's sockets)
   - `rna.get` / `rna.set` (typed dot-path read/write on any `bpy.data.*` object, validated against RNA metadata)
   - `ops.call` (invoke any `bpy.ops.*` with explicit context override dict and pre-flight `poll()` check)
   - `script.exec` (optional audited `bpy` Python escape hatch for bespoke `bmesh` sculpt functions, returning structured JSON + captured stdout)

---

## 6. Minimal Milestone Plan

| Milestone | Scope | Effort | Exit Criteria |
|---|---|---:|---|
| **M0: Daemon Core & Supervisor** | Package `blenderd_worker.py` + `blenderctl` supervisor (Unix socket, auth token, auto-restart on crash, `session.*`, `/dev/shm` snapshots, `scene.inspect`, `render.preview`, `render.contact_sheet`). | 2–3 days | Agent launches session, builds simple scene, snapshots/restores in <10 ms, gets 80 ms 540p preview & 6-frame contact sheet in <0.7 s. |
| **M1: NodeGraph + Rig/Anim Layer** | Implement `nodegraph.apply`, `modifier.*`, `constraint.*`, `rig.define_controls`, `rig.drive` (simple-expression guard), `anim.keyframe_batch` (Blender 5.x layered actions + `STEPPED`/`NOISE` F-modifiers), `scene.validate`. | 4–5 days | Recreate one full existing style gag (e.g. `styles/clay/gag_office.py` or `styles/toon/`) purely via typed JSON commands (zero bespoke `build.py` edits for gag/look-dev iterations). |
| **M2: MCP Server + RNA Oracle** | Add `blenderctl mcp` (stdio MCP returning inline `ImageContent` on previews/contact sheets), `schema.search`/`schema.describe` (185 ms startup index of RNA + 2,308 node sockets), `rna.get/set`, `ops.call`, and audited `script.exec`. | 3–4 days | OpenCode/Claude agent can discover an unfamiliar Geometry Node or modifier via `schema.search`, apply it, visually verify via `render.contact_sheet`, and roll back via `session.restore`. |
| **M3: Production Sequence & Multi-Engine** | Add `render.sequence` (chunked parallel worker fan-out + `ffmpeg` MP4/strip), Cycles/Compositor/Physics presets, asset import/export (GLB/USD/HDRI), and regression test suite against Blender 5.3. | 3–4 days | End-to-end short film rendered with parity against current `render.sh` throughput, with structured timing + validation report. |

**Total to production-ready v1:** ~2–3 weeks of focused work (~2,000–3,000 LOC total, zero C++ forks).

---

## 7. Open Risks & Mitigations

1. **GPU memory growth on shared RTX 5090:** A long-lived warm EEVEE worker holds ~1–3.6 GB VRAM while active. **Mitigation:** Supervisor tracks idle timeout (auto-saves snapshot and shuts down idle workers after e.g. 10 min, transparently respawning + restoring in ~210 ms on next command) and caps concurrent warm workers on shared hosts.
2. **Blender 5.x -> 6.0 API deprecations:** Even in our 5.3.0 prototype, Blender emitted `DeprecationWarning: 'Material.use_nodes' is expected to be removed in Blender 6.0`, and layered actions changed `action.fcurves` to `layers -> strips -> channelbags`. **Mitigation:** Centralize all version-compat shims in one small `_compat.py` module inside the worker (like `dcc-mcp-blender`'s `_core_compat.py`) and pin the Blender binary path per project.
3. **72.9% of `bpy.ops` require UI context:** Agents falling back to `ops.call` on UI-dependent operators (e.g. `mesh.subdivide` in Edit Mode) will hit `poll() == False`. **Mitigation:** Prefer `bpy.data` / `bmesh` in all Layer 1 curated commands; have `schema.search` tag every operator with `headless_safe: true|false` and suggest the data-API command instead.
4. **Crashes / segfaults in native C/Vulkan (e.g. corrupt mesh, heavy GeoNodes, OOM):** A single bad modifier can crash the Blender process. **Mitigation:** Supervisor auto-snapshots before destructive ops (or on an interval) to `/dev/shm`, detects socket EOF / non-zero exit, respawns a fresh `blender -b` worker in ~200 ms, reloads the last clean snapshot, and returns a structured crash error to the agent.
5. **Single-threaded main loop blocking during long renders:** `bpy` is strictly single-threaded; a 30-second Cycles render blocks the socket. **Mitigation:** Keep interactive previews fast (EEVEE 540p ~80 ms) on the warm session worker, and offload multi-frame sequences or heavy Cycles renders to forked batch worker(s) reading a saved `.blend` snapshot (just like `render.sh` does today).
6. **Bespoke procedural geometry (`bmesh` math sculpts):** Some hero characters (like `styles/clay/worker.py`'s Gaussian jowl sculpts) are still cleaner to express in 30 lines of Python math than 200 JSON commands. **Mitigation:** Keep a first-class, reusable `geometry.script` / `script.exec` primitive (or Geometry Nodes groups) alongside the typed command set so procedural rigs stay concise while staging, lighting, shaders, controls, animation, inspection, snapshots, and rendering are 100% typed commands.

---

## 8. Prototype Files Kept in `~/work/blender-agent/`

- `daemon.py` — Working Unix-socket JSON-RPC headless Blender 5.3.0 daemon (typed commands, layered-action keyframes, simple-expression drivers, `/dev/shm` snapshots, EEVEE rendering).
- `bench_warm_vs_cold.py` — Reproducible warm-daemon vs cold-`blender -b` benchmark (`bench_results.json`).
- `introspect_rna.py` — Full Blender 5.3.0 RNA + operator introspector (`rna_summary.json`, `rna_schema_full.json.gz`, `rna_index_compact.json`).
- `probe_extra.py` — Verification of headless undo `poll()`, post-restore Vulkan shader warmth, and 53 ms dynamic node-socket introspection.
- `test_bpy_module.py` — Verification of PyPI `bpy==5.3.0` headless Vulkan EEVEE rendering in `.venv-bpy`.
- `bench_out/` — Rendered verification PNGs (`warm_1080_f20.png`, `bpy_mod_eevee_1.png`, etc.) and `bench_scene.blend`.
