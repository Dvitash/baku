# blender-agent

Agent-first headless Blender 5.3. A warm `ba-daemon` per named session runs Blender in the
same process (scene, depsgraph, GPU device and shader caches stay warm between calls); `ba` is
a small libc-only client: a CLI with typed commands, `ba batch` for many commands per call, and
`ba mcp`, the same commands as MCP tools. Every command carries its own description,
parameter schema, result schema and examples, so an agent learns the tool from the tool.

## Install

Linux x86_64 (macOS and Windows: notes/PLATFORMS.md), Rust 1.85+.

```bash
tools/build-blender.sh      # builds libblender_agent from pinned Blender 5.3.0 into ~/opt/blender-agent-lib
cargo build --release       # ba and ba-daemon in target/release
export PATH="$PWD/target/release:$PATH"
```

Sessions are GPU-free by default (Cycles on the CPU); set `BLENDER_AGENT_GPU=1` for EEVEE,
Workbench and GPU Cycles.

## Start

```bash
ba --session demo session.ping     # the first call starts the session's warm daemon
ba --help                          # what ba is, the rules that matter, every command
ba search camera framing           # find a command
ba describe camera.fit             # its signature (types, units, defaults) and an example
ba describe camera.fit --full      # everything: parameter texts, result, examples, cost
ba describe --errors               # every error code
ba daemon stop --session demo
```

## From an agent

Both routes are first-class and drive the same commands; in a code-mode harness both are
called from the script inside `execute`.

- **CLI through the shell.** `tools.shell({command: "ba <cmd> --json - <<'EOF'\n{...}\nEOF"})`
  for one command (params as one JSON object on stdin, nothing shell-quoted), `ba batch` for
  many (one JSON line in and one result line out per command, then a summary). Results and
  errors are JSON; errors carry `code`, `message`, `fix_hint`, `retryable`.
- **MCP.** `ba mcp --session NAME` over stdio, or `ba mcp --listen 127.0.0.1:8765
  --session-per-client --token-file PATH` over HTTP for agents elsewhere (`ba mcp --help`).
  Tools are `tools.ba.<command with _>`; `ba_describe` serves the short form,
  `ba_describe {command, full: true}` the full spec.

OpenCode, MCP over stdio (`opencode.json`):

```json
{ "mcp": { "ba": { "type": "local", "command": ["ba", "mcp", "--session", "shots"], "environment": { "BLENDER_AGENT_GPU": "1" } } } }
```

## License

GPL-3.0-or-later: `ba-daemon` links Blender in-process, so the binaries and
`libblender_agent` form one combined work. What you make with it is yours. See `LICENSE`.
