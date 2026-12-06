# Wire Protocol Specification — blender-agent (v1.0)

## 1. Transport & Framing

- **Socket type:** Unix domain stream socket (`AF_UNIX`, `SOCK_STREAM`), created with mode `0600`.
- **Encoding:** UTF-8 JSON, **newline-delimited** (`\n`, 0x0A). One JSON object per line; payloads must not contain raw unescaped newlines.
- **Maximum line length:** 16 MiB (`16 * 1024 * 1024` bytes).
- **Readiness handshake:** On startup, the daemon prints `READY <socket_path>\n` to stdout once the socket is bound and listening.
- **Concurrency:** Multiple clients may remain connected concurrently. The daemon multiplexes reads with `selectors` and executes each request atomically on Blender's main thread.

---

## 2. Authentication

When the daemon is launched with `BLENDER_AGENT_TOKEN` (or `--token-file`), every request object **must** include a matching `"token"` string field. Comparison uses constant-time `hmac.compare_digest`. Missing or mismatched tokens return `AUTH_ERROR`.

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
