<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/baku-dark.svg">
    <img alt="Baku" src="assets/logo/baku-light.svg" width="440">
  </picture>
</p>

Agents write [Psychoscript](https://github.com/anomalyco/psychoscript). Blender does the rest.

No add-on, no arbitrary Python: agents get a confined language, exact rollback and snapshots in a headless Blender that stays warm.

Runs on Linux x86_64 and macOS on Apple silicon.

## Install

```sh
curl -fsSL https://anoma.ly/release/baku/cli/stable/install | sh
```

## Set up your agent

Paste this to your agent:

```text
Set up Baku, a headless Blender for agents
(https://github.com/anomalyco/baku):
1. Install it:
   curl -fsSL https://anoma.ly/release/baku/cli/stable/install | sh
2. Add the skill: copy ~/.local/share/baku/current/skills/baku into your
   skills folder.
3. Connect it: use the ba CLI, or add the MCP server "baku" with
   the command: ba mcp --session film7-shot04
   Give each client its own session name: legacy MCP without
   --session shares "default" with every other client.
   For OpenCode, use this global mcp.servers.baku entry to share one
   process across folders, with independent Blender sessions:
   {"type":"local","command":["ba","mcp"],"cwd":"~","pool":true}
   Stateless MCP has no default session: create one with
   session_open({session:"film7-shot04",path}) or session_reset({}).
   A supplied name creates or replaces its scene. Omit it for a new id.
   An anonymous foreground reset expires after 10 minutes unused. Pass the id to every
   Blender tool, and reconnect with session_list({}), never by opening
   again. Use absolute paths. Retry a lost open/reset with the same
   request_key; schema_search/schema_describe take an optional session
   (any live one answers). ba session.list is the same local view from
   the CLI, for this runtime root. Save before a session ends, and
   close only your own with session_shutdown({session}).
4. Check it: ba --session setup session.ping,
   then ba --session setup session.shutdown
5. Learn it from the tool: ba guide, ba --help, ba describe <command>.
```
