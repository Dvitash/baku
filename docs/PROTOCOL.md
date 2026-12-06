# Wire Protocol Specification — blender-agent (v1.0)

## 1. Transport & Framing

- **Endpoint:** a filesystem path per session (the "socket path"). All clients and daemons reach it through `ba_protocol::transport`:
  - **Unix (Linux, macOS, BSD):** a Unix domain stream socket (`AF_UNIX`, `SOCK_STREAM`) at that path, mode `0600` in a `0700` directory.
  - **Other platforms (Windows):** loopback TCP. The daemon binds `127.0.0.1:0` and writes `tcp 127.0.0.1:<port>` into the endpoint file; clients read it and connect. Loopback ports are reachable by other local users, so set `BLENDER_AGENT_TOKEN` there. A named-pipe backend can replace it without changing the framing (see `docs/PLATFORMS.md`).
- **Framing:** each message is a 4-byte big-endian `u32` length followed by that many bytes of UTF-8 JSON (one object). Non-object bodies are rejected as invalid data.
- **Maximum frame size:** 32 MiB (`MAX_FRAME_BYTES`).
- **Readiness handshake:** On startup, the daemon prints `READY <socket_path>\n` to stdout once the endpoint is bound and listening.
- **Concurrency:** Multiple clients may remain connected concurrently. Each connection has a reader thread; every request executes atomically on Blender's main thread (one actor).

---

## 2. Authentication

When the daemon is launched with `BLENDER_AGENT_TOKEN` (or `--token-file`), every request object **must** include a matching `"token"` string field. Comparison is an exact string match. Missing or mismatched tokens return `AUTH_ERROR`.

---

## 3. Request Envelope

```json
{
  "id": "req-001",
  "cmd": "object.create",
  "params": {
    "name": "HeroHead",
    "type": "ico_sphere",
    "subdivisions": 3
  },
  "token": "<optional-shared-secret>"
}
```

| Field | Type | Required | Description |
|---|---|---:|---|
| `id` | string \| null | Optional | Caller-assigned correlation ID echoed in the response. |
| `cmd` | string | **Yes** | Dot-namespaced command name from `SPEC_REGISTRY`; an unknown or empty name is answered with `UNKNOWN_COMMAND`. |
| `params` | object | Optional | Command arguments validated against `CommandSpec.params_schema` (defaults to `{}`). |
| `token` | string | Conditional | Required whenever the daemon was started with an auth token. |
| `gpu_admitted` | boolean | Optional | `true` when an external scheduler already holds GPU admission for this call (clients copy `BLENDER_AGENT_GPU_ADMITTED=1` from their environment): its renders take no blender-agent GPU slot and report `gpu_slot.mode: "external"`. Background jobs keep the flag of the request that submitted them. Omitted (false) by default. |

A request body **must** be a JSON object. Arrays (including serde's positional
struct form, e.g. `[null, ""]`), strings, numbers, booleans and `null` are
malformed: the daemon answers that frame with `PARSE_ERROR` (no `id`), closes
the connection and keeps serving other clients.

---

## 4. Response Envelopes

### Success
```json
{
  "id": "req-001",
  "ok": true,
  "ms": 0.412,
  "result": {
    "name": "HeroHead",
    "type": "MESH"
  }
}
```

### Error
```json
{
  "id": "req-001",
  "ok": false,
  "ms": 0.085,
  "error": {
    "code": "VALIDATION_ERROR",
    "message": "Invalid parameters for 'object.create': params.name: missing required parameter",
    "details": {
      "command": "object.create",
      "errors": ["params.name: missing required parameter"]
    }
  }
}
```

`traceback` is included only for unexpected internal/Blender exceptions (`BLENDER_ERROR`, `INTERNAL_ERROR`), truncated to the last 1,500 characters.

---

## 5. Standard Error Codes

The one list of error codes. The daemon's codes are `ba_protocol::ErrorCode`; the
last three come from the MCP server's own connection to the daemon (`ba mcp`). Every
error carries `message`, usually a `fix_hint` more specific than the typical fix
below, and often `details`. *Retryable* means the same call may succeed unchanged
(`ErrorCode::is_retryable`); for every other code, change the call or the scene first.

| Code | Meaning | Typical fix | Retryable |
|---|---|---|---|
| `AUTH_ERROR` | Missing or invalid authentication token. | Set `BLENDER_AGENT_TOKEN` to the daemon's token. | no |
| `PARSE_ERROR` | Malformed JSON, non-object payload, or frame exceeding 32 MiB. | Send one length-prefixed JSON object per frame. | no |
| `UNKNOWN_COMMAND` | `cmd` (or the MCP tool name) is not registered. | `ba commands` / `ba search <term>`; `details.suggestions` lists near names. | no |
| `VALIDATION_ERROR` | `params` failed the command's `params_schema`, or a handler rejected a value. | `ba describe <command>` (MCP: `ba_describe`), fix the parameters named in `details.errors`. | no |
| `NOT_FOUND` | Referenced datablock, snapshot, job, RNA path or file does not exist. | Look up live names (`scene.inspect`, `material.list`, `snapshot.list`, `job.list`). | no |
| `INVALID_STATE` | Operation invalid in the current state (non-mesh target, no camera, failed `poll()`). | Satisfy the stated precondition, or `session.reset`. | no |
| `DRIVER_UNSAFE` | Driver expression needs Python but `allow_python_expr` is false. | Rewrite as a simple expression, or pass `allow_python_expr: true`. | no |
| `BLENDER_ERROR` | Blender raised an error or failed during execution (including GPU out of memory). | Read `details`; free GPU memory or simplify, then retry. | yes |
| `JOB_CANCELLED` | The job was cancelled. | Submit a new job. | no |
| `TIMEOUT` | The command, job wait or MCP call exceeded its deadline. | Raise `timeout_ms` / `BLENDER_AGENT_MCP_TIMEOUT_MS`, or split the work. | yes |
| `INTERNAL_ERROR` | Unexpected daemon bug. | Retry once; report the command and daemon log if it persists. | yes |
| `CONNECTION_ERROR` | MCP: cannot reach the session's daemon, or it closed the socket. | Start the session (`ba daemon start`) or fix `BLENDER_AGENT_SOCKET`; auto-start restarts it. | yes |
| `DAEMON_ERROR` | MCP: the session daemon could not be started. | Read the message and daemon log; check the Blender library path and config. | no |
| `PROTOCOL_ERROR` | MCP: the daemon answered with a malformed response. | Report it with the command; client and daemon versions may differ. | no |

---

## 6. MCP tool results

`ba mcp` (JSON-RPC 2.0, one tool per command) answers `tools/call` with:

- **Success:** `structuredContent` is the command's result object, exactly as on the
  socket. It validates against the tool's `outputSchema` in `tools/list`, a compact
  projection of the spec's `result_schema` (types, enums, `const`, the root's
  `required`, two levels of keys; `ba_describe` has the full schema). Every tool
  except `job_*` accepts `background: true` and then returns the job acceptance
  `{accepted, background: true, job_id, state, ...}` instead, so its `outputSchema` is
  `anyOf` [result, `{background: true, job_id}`]. The text block is the same JSON;
  rendering commands add an `image` block. `ba mcp --no-output-schema` omits
  `outputSchema` from `tools/list` (results are unchanged), for direct-MCP clients that
  send every tool definition to the model on each step.
- **Error:** `isError: true`, `structuredContent` is the error object below, and the
  text block is one line `CODE: message (params: ...) Fix: hint` followed by the
  error object as JSON on a second line. Errors raised in
  `ba mcp` (arguments that are not an object, an unknown `ba_describe` command) and
  errors returned by the daemon have the same shape. An unknown tool name is a
  JSON-RPC `-32602` error whose `data` is the same object.

```json
{
  "ok": false,
  "code": "VALIDATION_ERROR",
  "message": "Invalid parameters for 'render.frame': params.frame: expected type integer, got string",
  "retryable": false,
  "fix_hint": "Call ba_describe {\"command\": \"render.frame\"} to inspect required fields and types.",
  "params": ["params.frame"],
  "details": {"command": "render.frame", "errors": ["params.frame: expected type integer, got string"]},
  "describe": "Call ba_describe {\"command\": \"render.frame\"} for the full parameter schema (code mode: await tools.ba.ba_describe({command: \"render.frame\"}))."
}
```

Hints carry params objects, never shell quoting. `ba mcp` shows the daemon's `ba describe <command>`
hints as the `ba_describe` call and leaves out the CLI-only lines: an error's `details.cli`, the
`cli` of a ready-to-send `{command, params, cli}` fix, and a background acceptance's `cli` (its
hint names `ba_session_use` instead).

`code` (section 5), `message` and `retryable` are always present. `params` lists the
failing parameter paths when the error names them; `describe` comes with
`VALIDATION_ERROR`.

The text repeats the structured data because clients differ in what they pass on.
OpenCode's direct MCP tools show the model only text blocks. OpenCode code mode
returns `structuredContent` as the value of `await tools.ba.<tool>(...)` (typed from
`outputSchema`; the text is not used) and, on `isError`, throws an `Error` whose
`message` is the error's text, without `structuredContent`. A script branches on the
code at the start of the message or parses the second line:

```js
try {
  await tools.ba.object_transform({ name: "Cube", location: [0, 0, 1] })
} catch (e) {
  if (!e.message.startsWith("NOT_FOUND:")) throw e
  const error = JSON.parse(e.message.split("\n")[1]) // {code, message, fix_hint, details, ...}
  // look the name up and retry
}
```

OpenCode checks arguments against `inputSchema` itself before calling, so a wrong
type can throw its own `Invalid arguments for tool ...` message instead.
