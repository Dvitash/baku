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
   the command: ba mcp
   For OpenCode, use this global mcp.servers.baku entry to share one
   process across folders, with independent Blender sessions:
   {"type":"local","command":["ba","mcp"],"cwd":"~","pool":true}
   With stateless MCP (2026-07-28), sessions work like browser tabs.
   Start with session_open({session:"film7-shot04",path:"/film/04.blend"})
   or session_reset({session:"film7-shot04"}). Both create that name or
   replace its scene, losing unsaved edits. Omit session for a new ID;
   a foreground session_reset({}) starts Blender only on first use and
   expires after 10 minutes unused. Pass the returned ID to every Blender
   tool, e.g. script_run({session,code:"return C.scene.name"}).
   Use absolute paths. Names are shared across folders and with the CLI.
   Reconnect with session_list({}), never by reopening. For retries, set
   a unique request_key on the original open/reset and reuse it within
   24 hours. Save before idle shutdown (default 10 minutes); close only
   your own sessions with session_shutdown({session}).
   Legacy MCP (initialize) selects with --session, BAKU_SESSION or
   "default" and switches with ba_session_use. For direct tool clients,
   ba mcp --no-output-schema reduces the catalog size.
4. Check it: ba --session setup session.ping,
   then ba --session setup session.shutdown
5. Learn it from the tool: ba guide, ba --help, ba describe <command>.
```
