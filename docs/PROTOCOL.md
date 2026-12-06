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

| Code | Meaning |
|---|---|
| `AUTH_ERROR` | Missing or invalid authentication token. |
| `PARSE_ERROR` | Malformed JSON, non-object payload, or frame exceeding 16 MiB. |
| `UNKNOWN_COMMAND` | `cmd` is not registered in the daemon. |
| `VALIDATION_ERROR` | `params` failed JSON Schema validation against `CommandSpec.params_schema`. |
| `NOT_FOUND` | Referenced Blender datablock, snapshot, or file path does not exist. |
| `INVALID_STATE` | Operation invalid for current object/scene state (e.g. non-mesh target, failed `poll()`). |
| `DRIVER_UNSAFE` | Driver expression failed `is_simple_expression` guard without `allow_python_expr=True`. |
| `BLENDER_ERROR` | Blender raised a runtime/value error during execution. |
| `INTERNAL_ERROR` | Unexpected daemon bug. |
