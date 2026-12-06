# blender-agent

Agent-first headless Blender, rewritten in pure Rust. Blender 5.3.0 runs **in the same
process** as the session daemon through a small C ABI shim (`libblender_agent`,
`ba_*` functions), so the scene, drivers, GPU device and shader caches stay warm
across commands.

- **100% pure Rust implementation.** CLI, daemon, supervisor, worker pool, command
  registry, validation, diffing, imaging, MCP server, docs generator and benchmarks.
- **Two native binaries, one in-process engine.** `ba` (about 760 KB, links only libc)
  talks over an owner-only local socket to `ba-daemon` (about 848 KB), which links Blender
  directly. A warm `session.ping` round trip measured **0.31 ms** end to end.
- **GPL-3.0-or-later.** Linking Blender in-process makes the combined work GPL. There
  is no MIT/GPL split any more; see [Licensing](#licensing).
- **Agent-first command registry.** Every command documents what it does, when to use
  it instead of an alternative, its side effects, its cost, exact units and an example.
  The same `ba-spec` registry drives validation, CLI help, MCP tool schemas and the
  generated command reference.
- **Embedded Python is an agent capability, not our implementation.** Blender is built
  with `WITH_PYTHON=ON` so agents can use add-ons and `python.exec` /
  `python.run_file`. No Python file or Python call exists in our own code.

Status: Milestone 2, the pure-Rust in-process rewrite, integrated on `main`
(all 83 commands backed by direct C++ C ABI primitives; embedded Python is used
only by `python.*` and `addon.*`). The Milestone 1 Python implementation is
archived at tag `python-m1`.

### GPU-free mode (default)

By default `BaConfig` starts with `gpu: false` and `pool_size: 0` so sessions,
tests, and `ba-bench` allocate **0 MiB of VRAM** on shared GPU hosts. Opt in to
GPU rendering (EEVEE/Workbench, Cycles GPU) with `BLENDER_AGENT_GPU=1`, `ba-daemon --gpu`,
`config.set {"gpu": true}`, or `ba-bench --gpu`.

A GPU-free session never opens the GPU, not even lazily: Workbench/EEVEE renders
(`render.preview`, contact sheets, and `render.frame` / `render.sequence` with those
engines), `session.ping {"init_gpu": true}` and GPU Cycles devices fail fast
with `INVALID_STATE` and a hint on how to restart with the GPU. Cycles renders run on
the CPU.

On machines with an NVIDIA driver, every daemon exports
`__GL_SHADER_DISK_CACHE_SIZE=4294967296` (4 GiB) when it is unset, before the GPU driver
loads (other drivers ignore the variable, so it is not exported for them). The NVIDIA default of 1 GiB is shared by all
daemons, and on a busy host other scenes' shaders evict yours, so each fresh daemon
recompiles them (one measured example: a contact sheet at ~9 s/frame cold vs ~0.3 s warm). An existing value
always wins; `config.gl_shader_cache_size` (or `BLENDER_AGENT_GL_SHADER_CACHE_SIZE`)
changes the budget, and `0` keeps the driver default. A session's warm workers
(`pool.scale`, `render.sequence {"workers": N}`) inherit its GPU mode, are capped by
`max_workers` (`BLENDER_AGENT_MAX_WORKERS`, default 8) and, with the GPU, by a free-VRAM
check; they stop with the session. GPU renders queue for a machine-wide GPU slot inside
blender-agent (`config.gpu_slots`, default 2, optional `gpu_min_free_mib`; see the Agent Guide)
and report the wait as `gpu_wait_ms`. Render results report
`first_frame_ms` / `steady_frame_ms` / `warmup_ms` and `first_render_in_session`, so
shader compilation is not confused with render time.

## Why in-process

A cold `blender -b` pays process start plus EEVEE shader compilation for every call.
Measured on an RTX 5090 / Ryzen 9 9950X3D; scene rows are one example 122-object production
scene (58 materials, 210 modifiers, 78 drivers), so treat them as an example, not a target
for every scene:

| Metric | Python M1 | Rust in-process | Target |
|---|---:|---:|---:|
| `session.ping` wall time | 26.9-33.0 ms | **0.31 ms** | <= 1.5 ms |
| Daemon init, no GPU / GPU (Vulkan) | 247 ms / n/a | **138 ms / 589 ms** | <= 250 / 700 ms |
| Open the 11 MB example scene (122 objects) | 17.9 ms | **19.4 ms** | <= 25 ms |
| Custom property set (in-process) | ~0.5 ms (IPC) | **0.43 us** | <= 1 us |
| Depsgraph update (122 objs, 78 drivers) | 0.53 ms | **0.39 ms** | <= 1 ms |
| `scene.inspect` (122 objects) | 1.90 ms / 41.9 KB | **0.25 ms / 22.1 KB** | <= 0.5 ms |
| `snapshot.diff` after keyframes | broken | drivers + layered fcurves + materials | accurate, <= 2 ms |
| 320x180 Workbench preview | n/a | **19.8 ms** | <= 35 ms |
| 320x180 EEVEE preview, `simplify=0` | n/a | **283 ms** | <= 300 ms |
| 320x180 EEVEE preview, full subdiv | 1013 ms | **1024 ms** | <= 1000 ms |
| 16-frame 320x180 EEVEE sequence | 1070 ms/frame | **370 ms/frame** (one `RE_RenderAnim`) | <= 400 ms/frame |
| 16-frame 1080p 12spp EEVEE sequence | ~21 s | **559 ms/frame** | <= 600 ms/frame |

The full table, methodology and findings are in `REWRITE.md` section 3. Targets
assume an idle host.

## Architecture

```text
  Agent / human / script
        |  MCP stdio (JSON-RPC 2.0)          |  CLI (ba, ~0.3-1.5 ms overhead)
        v                                    v
  +------------------------------------------------------------------+
  | ba        pure Rust client, MCP server, supervisor, docs         |
  |           ba batch (JSONL), commands/describe/search, daemon,    |
  |           job, pool, config, docs, mcp                            |
  +----------------------------------+-------------------------------+
                                     | owner-only local socket
                                     | 4-byte u32 BE length + JSON
                                     v
  +------------------------------------------------------------------+
  | ba-daemon   pure Rust session daemon                             |
  |  * main-thread Blender actor (one init per process)              |
  |  * priority job queue, per-frame progress, cancellation          |
  |  * RAM-backed snapshots + rich Rust snapshot.diff                 |
  |  * warm worker pool, shared GPU/Cycles cache, idle VRAM drop      |
  +----------------------------------+-------------------------------+
                                     | direct in-process C ABI (ba_*)
                                     v
  +------------------------------------------------------------------+
  | libblender_agent (Blender 5.3.0 + thin ba_shim.cc, GPL-3.0)      |
  | EEVEE/Workbench on Blender's GPU backend, Cycles (CPU or GPU),    |
  | embedded Python 3.13                                             |
  +------------------------------------------------------------------+
```

Splitting `ba` from `ba-daemon` matters: linking Blender into the CLI made Linux
`ld.so` spend 45 ms relocating the 227 MB library before `main()`. The two-binary
split made the CLI 106x faster than the old `uv run ba` path.

## Requirements

- Linux x86_64 (the measured target). macOS and Windows: see [docs/PLATFORMS.md](docs/PLATFORMS.md).
- Rust 1.85+ (edition 2024).
- Blender 5.3.0 built with the bundled recipe: `WITH_HEADLESS=ON`,
  `WITH_VULKAN_BACKEND=ON`, `WITH_CYCLES=ON` (CUDA + OptiX on NVIDIA machines), `WITH_PYTHON=ON`.
- A GPU Blender supports for EEVEE/Workbench renders. Cycles CPU works without a GPU;
  each Cycles GPU backend needs its vendor's driver (OptiX/CUDA: NVIDIA, HIP: AMD, oneAPI:
  Intel, Metal: Apple). `cycles_device: "AUTO"` (the default) picks the first available. The benchmark and most tests are
  GPU-free by default.

## Build

```bash
git clone <your-checkout-url> blender-agent
cd blender-agent

# 1. Build the in-process library from pinned Blender v5.3.0 (02f0899d78e3).
#    Clean build: ~6 min 27 s on 28 cores with ld.lld; installs to
#    ~/opt/blender-agent-lib.
tools/build-blender.sh

# 2. Build the Rust workspace.
cargo build --release
```

`.cargo/config.toml` adds an rpath for ~/opt/blender-agent-lib so no environment
variables are needed. Override the install location with `BLENDER_AGENT_LIB_DIR`.
The Rust binaries are small; almost all of the 1.2 GB bundle is Blender data and
`libblender_agent.so` (227 MB).

Upgrading Blender means rebasing the ~60-line patch in
`patches/blender-5.3-ba-lib.patch` onto the new tag, fixing any renamed internal
headers in `ba_shim.cc`, rebuilding, and running `cargo test --workspace`. The
`ba_*` ABI and the Rust crates do not change.

## Quickstart

```bash
export PATH="$PWD/target/release:$PATH"

# Start a named warm session (or let the first command auto-start it).
ba daemon start --session demo
ba --session demo --pretty session.ping
ba --session demo --pretty session.info

# Build a small scene.
ba --session demo session.reset --json '{"width": 640, "height": 360, "samples": 8}'
ba --session demo object.create --json '{
  "name": "Hero",
  "type": "ico_sphere",
  "location": [0, 0, 1],
  "params": {"subdivisions": 3}
}'
ba --session demo material.create --json '{
  "name": "Terracotta",
  "base_color": [0.8, 0.35, 0.2, 1.0],
  "roughness": 0.6,
  "noise_scale": 9.0,
  "bump_strength": 0.2,
  "objects": ["Hero"]
}'
ba --session demo camera.configure --json '{
  "name": "Cam",
  "location": [4, -4, 3],
  "look_at": [0, 0, 1],
  "set_active": true
}'
ba --session demo light.configure --json '{
  "name": "Key",
  "light_type": "AREA",
  "location": [3, -2, 4],
  "energy": 500,
  "look_at": [0, 0, 1]
}'

# Look at it, then iterate. preview_mode picks the cost/fidelity trade-off.
ba --session demo render.preview --json '{
  "width": 320,
  "height": 180,
  "samples": 4,
  "preview_mode": "eevee_fast"
}'

# Checkpoint and undo.
ba --session demo snapshot.save --json '{"name": "blockout"}'
ba --session demo snapshot.restore --json '{"name": "blockout"}'

ba daemon stop --session demo
```

Previews return the PNG path plus `mean_luma`, `clipped_pct` and `is_blank` so an
agent can judge the image without loading it. `preview_mode` is
`workbench` (~20 ms), `eevee_fast` (~280 ms, `simplify_subdiv = 0`) or
`eevee_full` (production fidelity). See `docs/AGENT_GUIDE.md` for the observe-act
loop, snapshots, jobs and pool habits.

### Code mode, batch and MCP

For agents, code mode is the recommended front door: an OpenCode agent writes a short
JavaScript program against `ba mcp` (`await tools.ba.camera_project({...})`), so loops,
checks and fixes run in one step with typed results. docs/AGENT_GUIDE.md, "Code mode",
has the setup, error handling, a complete tested example
(docs/examples/code-mode-shots.js) and recipes. The `ba` CLI above stays first-class
for shells and scripts.

```bash
# One socket connection, one JSON result per line.
printf '%s\n' \
  '{"cmd":"session.ping","params":{}}' \
  '{"cmd":"scene.inspect","params":{"limit":10}}' |
  ba --session demo batch

# Expose every registered command as an MCP tool (scene.inspect -> scene_inspect).
ba mcp --session agent
```

```json
{
  "mcpServers": {
    "blender-agent": {
      "command": "/path/to/blender-agent/target/release/ba",
      "args": ["mcp", "--session", "agent"]
    }
  }
}
```

Like the CLI, `ba mcp` auto-starts its session daemon with the GPU when its environment
sets `BLENDER_AGENT_GPU=1` (add `"env": {"BLENDER_AGENT_GPU": "1"}` above); EEVEE and
Cycles GPU renders need it.

Each tool carries an `outputSchema` (the result's shape) and returns its result as
`structuredContent` and as JSON text. Keep the default for code mode (OpenCode's
`tools.ba.*` scripts get typed return values from it) and for clients that use
`structuredContent`. For direct-MCP clients that send every tool definition to the
model on each step, start `ba mcp --no-output-schema` (stdio or `--listen`): tools/list
drops the outputSchemas (about half its size) and results are unchanged.

#### MCP over HTTP (agents on another machine)

`ba mcp --listen ADDR` serves the same tools over MCP Streamable HTTP at
`http://ADDR/mcp` instead of stdio. Run one long-lived server on the render machine
and point every agent's MCP client at it. Recommended for several agents:

```bash
ba mcp --listen 127.0.0.1:8765 --session-per-client \
  --token-file ~/.config/blender-agent/mcp-http.token
# stdout: {"url":"http://127.0.0.1:8765/mcp","session":"mcp","session_mode":"per-client",
#          "max_sessions":4,"token_file":"...","token_source":"file"}
```

**Which scene an agent drives.** Each MCP session (one per `initialize`, identified by
`Mcp-Session-Id`) is bound to one blender-agent session:

- `X-Blender-Agent-Session: NAME` on `initialize` binds it to session NAME for its
  lifetime (1-64 characters of `[A-Za-z0-9._-]`, starting with a letter or digit;
  anything else is a 400). The header is read only on `initialize`.
- Otherwise `--session-per-client` gives it a session of its own, named
  `<prefix>-<client>-<6 hex>`: the prefix is `--session` if given, else `mcp`; the
  client part is the initialize `clientInfo.name`, lower-cased, reduced to session-name
  characters and cut to 20 (OpenCode shows up as `mcp-opencode-1a2b3c` in
  `ba daemon list`).
- Without `--session-per-client` every MCP session uses the fixed `--session NAME`
  (default `default`), as before: all agents share one scene.
- The `ba_session_use` tool (answered by the server) shows the
  binding with `{}` and switches it with `{"name": "NAME"}` for that MCP session only.
  Over stdio it switches the whole `ba mcp` process; the session switched away from keeps
  running (a background job there continues) and idles out like any daemon.
  This is how an agent shares a scene across its own connections or with another agent
  when its client's headers are fixed per server config: both call
  `ba_session_use {"name": "shot-12"}`. The initialize result reports the binding in
  `_meta["blender-agent/session"]` and in `instructions`, and `session_ping` returns
  it as `session_id`.

**Lifetime.** A session's daemon is attached, or auto-started, on its first tool call.
A session that no MCP session uses any more (DELETE of the MCP session, a switch away,
or eviction of the oldest of 1024 MCP sessions) is stopped: a daemon the server started
gets `session.shutdown` and its record is removed; a daemon it only attached keeps
running. A session without tool calls for the config's `idle_shutdown_secs` (default
600; `BLENDER_AGENT_IDLE_SHUTDOWN_SECS`, 0 disables) is stopped the same way and starts
again, with a fresh scene, on its next call; snapshot work you want to keep. The fixed
`--session` session is never stopped by the server before it exits. SIGINT/SIGTERM shut
the server down and stop every daemon it started.

**Limits.** At most `--max-sessions N` (default 4) sessions have a running daemon at
once; a tool call that would start another fails with `SESSION_LIMIT` (and a hint)
until one stops. Each daemon is a full Blender, so size N to the machine's RAM/VRAM.
Requests run concurrently; 8 MiB request body (413), 16 KiB request head, 32
connections, 120 s idle connection timeout.

**GPU and config.** Daemons the server starts take their launch settings from the
server's environment, exactly like stdio `ba mcp` and the CLI: start the server with
`BLENDER_AGENT_GPU=1` for GPU renders, `BLENDER_AGENT_CONFIG` for another config file.
`BLENDER_AGENT_SOCKET` points every session at that one daemon, so leave it unset here.

**Token (required).** Every request needs `Authorization: Bearer <token>`; anything else
gets 401 before the body is read. The token comes from `--token-file PATH` (read; when
the file is missing a random 256-bit token is written there with mode 0600; a file
readable by group or others is refused), else `BLENDER_AGENT_MCP_HTTP_TOKEN`, else a
fresh token in `<runtime dir>/mcp-http-<session>.token` (0600, removed on exit). The
token is never printed or taken as a command-line value. Use `--token-file` so it
survives restarts.

**Network.** The server binds loopback; a non-loopback `--listen` needs
`--allow-remote` and prints a warning, since the transport is plain HTTP and the token
grants full control of Blender, `python.exec` included. To reach it from the agents'
machine, forward that loopback port with your tooling (a port-forwarding agent harness,
or for example `ssh -N -L 8765:127.0.0.1:8765 render-box`) and use
`http://127.0.0.1:8765/mcp` there. Browser requests with a non-loopback `Origin` are
refused.

systemd user unit (`~/.config/systemd/user/ba-mcp.service`, then
`systemctl --user daemon-reload && systemctl --user enable --now ba-mcp`):

```ini
[Unit]
Description=blender-agent MCP over HTTP

[Service]
ExecStart=%h/blender-agent/target/release/ba mcp --listen 127.0.0.1:8765 --session-per-client --token-file %h/.config/blender-agent/mcp-http.token
Environment=BLENDER_AGENT_GPU=1
Restart=on-failure

[Install]
WantedBy=default.target
```

OpenCode (`opencode.json`; `{file:...}` reads the token file, so no token is written
into the config; `~/...` and absolute paths both work):

```json
{
  "mcp": {
    "ba": {
      "type": "remote",
      "url": "http://127.0.0.1:8765/mcp",
      "headers": {"Authorization": "Bearer {file:~/.config/blender-agent/mcp-http.token}"}
    }
  }
}
```

The token file must be readable where OpenCode runs: copy it to that machine (mode 0600)
when the agents run elsewhere. Add `"X-Blender-Agent-Session": "NAME"` to `headers` to
pin every connection of that config to one named session.

Preview and contact-sheet tools return inline PNG `ImageContent` when the command's
result includes a path. Tool schemas are a compact projection of the specs (about 20k
tokens for the whole list); the `ba_describe` tool returns a command's full spec, and
the daemon validates every call against it (docs/AGENT_GUIDE.md, section 13).

## Benchmarks

`ba-bench` links Blender in-process and reproduces the REWRITE.md table. It is
**GPU-free by default** because the GPU may be training or otherwise busy:

```bash
# Default: no GPU context, no renders. Safe while the GPU is in use.
cargo run --release -p ba-bench

# Machine-readable or Markdown output.
cargo run --release -p ba-bench -- --json
cargo run --release -p ba-bench -- --md

# Render benchmarks, only when the GPU is free.
cargo run --release -p ba-bench -- --gpu
cargo run --release -p ba-bench -- --gpu --heavy    # 16-frame 1080p 12spp
cargo run --release -p ba-bench -- --gpu --cycles   # every Cycles GPU backend present

# Non-zero exit when a target is missed (CI).
cargo run --release -p ba-bench -- --strict
```

The GPU-free run measures no-GPU init (child process), the CLI/daemon socket round
trip, the toy scene build, custom-property and depsgraph costs, `scene.inspect`,
state digest plus diff walking, and RAM-backed snapshot save/restore on the toy scene
and, with `--scene PATH` (or `BA_BENCH_SCENE`), on any .blend of your own. `--gpu` adds Workbench/EEVEE previews, 16-frame sequences,
contact-sheet tile rendering and optional Cycles. The GPU smoke test is ignored:

```bash
cargo test -p ba-bench -- --ignored   # needs GPU; run after training
```

The benchmark never starts a daemon and exits before returning, so it holds no VRAM
afterwards. If you ran a manual session, stop it with `ba daemon stop`.

## Documentation

- `docs/AGENT_GUIDE.md` - how an agent should drive the tool: observe-act loop,
  preview modes, snapshots, jobs and pool, Python escape hatches, errors.
- `docs/COMMANDS.md` - generated reference for every registered command.
  `ba docs --check` fails when it is stale; `ba docs` regenerates it.
- `docs/ARCHITECTURE.md`, `docs/PROTOCOL.md` - process topology and socket framing.
- `REWRITE.md`, `WORKPACKAGES.md` - measured baseline and the 18-package map.
- `crates/ba-spec/src/specs/` - the single source of truth for commands.
- `.opencode/skills/blender-style-pack/` - skill: build, extend and film with a Blender style pack through ba.

## Development

```bash
cargo test --workspace -- --test-threads=1   # in-process Blender tests need one thread
cargo run --release -p ba-bench              # GPU-free by default
```

Tests that render use tiny frames (160x90 or 320x180, 2-4 samples) and prefer
Workbench or `eevee_fast`. GPU-dependent tests are marked
`#[ignore = "needs GPU; run after training"]`. Leave no `ba-daemon` or Blender
process running after a test or a manual session.

Adding a command means adding a `CommandSpec` in `ba-spec` and a handler in
`ba-commands`; validation, CLI help, MCP tools and the docs generator pick it up
automatically.

Property-based and model-based tests live in `tear/` (its own Cargo workspace;
the properties are listed in `tear/PROPERTIES.md`):

```bash
tear/check.sh                                  # the gate: every property + a short run of each model-based test (~3 min)
tear/run.sh --test render --runs 100 --time 8m # one model-based test; --gpu for render_gpu
tear/run.sh --test authoring --replay tpbt1_…  # replay a failure from its token
cargo test --manifest-path tear/Cargo.toml     # properties only (PBT_PROFILE=nightly for 1000 cases)
```

Run `tear/check.sh` before pushing any change to a command's behaviour or result shape.

## Licensing

blender-agent is **GPL-3.0-or-later**. It links Blender 5.3.0 in-process through
`libblender_agent.so`, so the binaries and the library form one combined work.
Blender itself is GPL-3.0-or-later. See `LICENSE` and `LICENSE-GPL-3.0`.

Images, movies and `.blend` files you create with the tools are your output and are
not covered by the GPL.

## Repository layout

```text
crates/
  blender-sys/     raw + safe RAII FFI for all ba_* C ABI functions
  ba-protocol/     framing, errors, config, transport, platform paths, shm meshes
  ba-spec/         CommandSpec registry + JSON Schema validator
  ba-imaging/      luminance stats, thumbnails, contact sheets
  ba-supervisor/   sessions, auto-start, crash recovery, worker pool
  ba-commands/     command handlers, snapshot diff, scene validation
  ba-daemon/       multi-client socket server + main-thread actor + job queue
  ba-mcp/          MCP server (stdio and Streamable HTTP)
  ba-docs/         deterministic docs/COMMANDS.md generator + --check
  ba-cli/          the ba binary
  ba-bench/        toy scene + optional external scene benchmark harness
  ba-proof/        end-to-end in-process proof binary
tools/build-blender.sh, patches/, docs/, REWRITE.md, WORKPACKAGES.md
```