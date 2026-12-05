# Agent Guide: Driving blender-agent

> Audience: an AI agent (or the human supervising one) that needs to build, inspect,
> animate and render a Blender scene through typed commands.
>
> Status: Milestone 1. Only the `session.*` commands are exercised by the tests in
> this branch. Every other command in this guide is written against the contracts in
> `WORKPACKAGES.md` and lands in parallel work packages. Treat `ba commands` and
> `ba describe <command>` as the final source of truth for parameter names.

## 1. Mental model

- One long-lived `blender -b --factory-startup` daemon owns the scene, the Vulkan
  device and the warm EEVEE shader cache. Commands are cheap; process restarts are not.
- Every action is a typed command in one registry. The same command is reachable over
  the Unix-socket JSON-RPC protocol, the `ba` CLI, and MCP. MCP tool names replace
  dots with underscores (`scene.inspect` becomes `scene_inspect`).
- The daemon is single-threaded on Blender's main thread. Long renders block other
  commands, so keep interactive look-dev small and offload final sequences.
- State persists between calls. There is no interactive undo stack in background
  Blender; snapshots are your undo and branch mechanism.

## 2. The observe-act loop

Use this loop for every meaningful change:

~~~text
inspect -> snapshot (if risky) -> act -> preview or contact sheet -> inspect/validate
   ^                                                                      |
   +-------------------------- restore on failure <----------------------+
~~~

1. **Inspect before touching anything.** `scene.inspect` for the object map,
   `scene.object_inspect` for one object's evaluated bounds, mesh stats, modifiers,
   drivers and fcurves.

   ~~~bash
   ba scene.inspect --json '{"limit": 30, "include_bounds": true}'
   ba scene.object_inspect --json '{"name": "Hero", "frame": 12}'
   ~~~

2. **Snapshot before a risky step.** Risky means destructive or hard to reverse:
   `modifier.apply`, `mesh.bmesh_ops`, `object.join`, `nodegraph.apply` with
   `mode: "replace"`, bulk `object.delete`, `script.exec`, or a long `ops.call` recipe.

   ~~~bash
   ba snapshot.save --json '{"name": "before-rig", "note": "working clay blockout"}'
   ~~~

3. **Act in small, coherent batches.** One feature at a time (a material, a rig, a
   pose) so a failure has an obvious cause. Prefer curated commands over escape
   hatches.

4. **Look at the result.** `render.preview` writes a small PNG and returns pixel stats.
   Use it for stills. For motion, render a `render.contact_sheet` instead of many
   individual frames.

   ~~~bash
   ba render.preview --json '{"width": 320, "height": 180, "samples": 4, "frame": 1}'
   ba render.contact_sheet --json '{"frames": [1, 6, 12, 18], "tile_width": 320, "tile_height": 180, "samples": 4}'
   ~~~

5. **Inspect and validate again.** `scene.inspect` / `scene.object_inspect` for the
   structural change, `scene.validate` before calling a milestone done. Check the
   preview's `is_blank`, `mean_luma` and `clipped_pct` fields rather than assuming.

6. **Keep or restore.** If the change is wrong, `snapshot.restore` the previous
   snapshot and try a different branch. Do not stack speculative changes on a broken
   scene.

A good first contact sequence:

~~~bash
ba session.ping --json '{}'
ba session.info --json '{}'
ba scene.inspect --json '{"limit": 20}'
ba snapshot.save --json '{"name": "start"}'
~~~

## 3. Snapshots: undo and branching

Snapshots are `.blend` copies in `/dev/shm`, so they are fast (single-digit
milliseconds in the prototype) and restoring one does not recompile EEVEE shaders.
They survive command crashes as long as the daemon process is alive; they are not a
substitute for `session.save` when you need a file on disk.

| Goal | Command | Notes |
| --- | --- | --- |
| Checkpoint | `snapshot.save` | Name it; add a note. Omit `name` for auto `snap-0001`. |
| Undo one step | `snapshot.restore` with `{"name": "-1"}`, `{"steps": -1}`, or `{"name": "undo"}` | Restores the parent/previous snapshot. |
| Restore a named state | `snapshot.restore` with `{"name": "before-rig"}` | Use `snapshot.list` to see names and branches. |
| List history | `snapshot.list` | Returns current branch, current snapshot, branches and metadata. |
| Branch an experiment | `snapshot.branch` | `action: "create"`, `"switch"` or `"delete"`; optional `from_snapshot`. |
| Compare live scene to a snapshot | `snapshot.diff` | Returns added, removed and modified objects/fields. |

Habits:

- Save before every destructive command, and before any experiment you might keep.
- Name snapshots for the decision they represent (`before-rig`, `clay-pass-2`), not
  just for the time.
- Use a branch for an alternative look or rig; switch back rather than rebuilding.
- After a failed escape hatch, restore immediately, then inspect the error before
  retrying.

## 4. Render budget

The warm daemon makes renders cheap, but full-resolution frames still cost time and
GPU memory. Spend resolution and samples only when they answer a question.

| Stage | Habit | Typical settings |
| --- | --- | --- |
| Look-dev / staging | `render.preview` after a coherent batch of edits | 320x180, 4 samples |
| Motion review | `render.contact_sheet` with 6-12 evenly spaced frames | 320x180 tiles, 4 samples |
| Hero still | `render.frame` once the look is locked | Scene resolution, final samples |
| Final sequence | `render.sequence` only after contact-sheet approval | Chunked workers, then encode MP4 |

- Start at `320x180` and 4 samples. Raise resolution only to judge silhouette or
  detail; raise samples only to judge noise.
- Read the returned stats. `is_blank: true` usually means a missing camera, zero
  light energy, a black world, or geometry outside the frame. Fix that before
  rendering again.
- `clipped_pct` near 100 means blown highlights; reduce light energy or exposure.
- `render.preview` restores the scene's original render settings after the call, so
  a cheap preview does not silently downgrade the final render.
- Keep one warm session for iteration. A cold `blender -b` render pays shader compile
  every time.
- Offload long sequences with `render.sequence` (`workers`, `chunk_size`) only after
  the look and timing are approved. Do not use it as a preview loop.

## 5. Build order that avoids rework

1. `session.reset` to a deterministic empty scene.
2. Materials and world first (`material.create`, `world.configure`), so previews
   show the intended light response.
3. Objects and layout (`object.create`, `object.transform`), then mesh edits
   (`mesh.bmesh_ops`, `mesh.from_data`).
4. Modifiers (`modifier.add`, `modifier.apply`) before rigging and animation.
5. Node graphs (`nodegraph.apply`, `geonodes.apply`) after the base mesh exists.
6. Camera, lights, render settings (`camera.configure`, `light.configure`,
   `render.configure`).
7. `scene.validate`, then a preview.
8. Rig controls, drivers, keyframes and F-modifiers.
9. Contact sheets, then final render.

Use `scene.validate` after each milestone. It reports missing cameras, unsafe or
invalid drivers, zero-energy lights and empty meshes before they waste a render.

## 6. Controls, drivers and animation

### Custom-property controls

Put animator-facing controls on an empty, conventionally named `CTRL_*`, with typed
UI metadata so the values are discoverable:

~~~bash
ba rig.define_controls --json '{
  "object": "CTRL_Hero",
  "create_empty_if_missing": true,
  "controls": [
    {"name": "jaw_open", "default": 0.0, "min": 0.0, "max": 1.0, "description": "Jaw opening 0-1"},
    {"name": "blink", "default": 0.0, "min": 0.0, "max": 1.0}
  ]
}'
~~~

Then drive the real property from the control:

~~~bash
ba rig.drive --json '{
  "object": "Hero",
  "data_path": "rotation_euler",
  "index": 0,
  "expression": "jaw_open * -0.45",
  "variables": [
    {"name": "jaw_open", "type": "SINGLE_PROP", "id": "CTRL_Hero", "data_path": "[\"jaw_open\"]"}
  ]
}'
~~~

**Driver guard:** `rig.drive` checks `driver.is_simple_expression` immediately. If the
expression needs Python (comprehensions, imports, arbitrary calls), the driver is
removed and the command raises `DRIVER_UNSAFE` unless you explicitly pass
`allow_python_expr: true`. Rewrite the expression in simple arithmetic first. Only
opt in for trusted, local work, because a saved `.blend` that needs Python will not
evaluate correctly with auto-exec disabled.

Check `scene.validate` after adding drivers. It flags invalid drivers and non-simple
expressions.

### Keyframes and stepped-on-2s

`anim.keyframe` accepts a single object/track or a declarative batch. Use
`stepped_on_2s: true` (or `frame_step: 2`) for stop-motion / on-2s timing; the
handler adds the `STEPPED` F-modifier and Blender 5.x layered-action channelbag
plumbing for you.

~~~bash
ba anim.keyframe --json '{
  "object": "Hero",
  "data_path": "location",
  "keys": [[1, [0, 0, 1]], [24, [0, 0, 2]], [48, [0, 0, 1]]],
  "interpolation": "BEZIER",
  "stepped_on_2s": true
}'
~~~

Verify motion numerically with `anim.pose_eval` instead of guessing from a render:
it returns evaluated world transforms, bounds and custom properties at a frame,
restoring the previous frame unless `keep_frame: true`.

~~~bash
ba anim.pose_eval --json '{"frame": 12, "objects": ["Hero"]}'
~~~

Use `anim.fmodifier` for procedural movement (`NOISE` for boil, `CYCLES` for loops,
`STEPPED` for holds). Clear or replace F-modifiers when their effect is no longer
needed.

## 7. Node graphs and geometry nodes

`nodegraph.apply` is declarative and idempotent. `mode: "replace"` rebuilds the graph
cleanly; `mode: "patch"` creates or updates named nodes and links. Links accept
`"Node.Socket"` strings or explicit `from_node`/`from_socket`/`to_node`/`to_socket`
dicts. If a socket name is wrong, the error lists the live socket names; read it
instead of guessing again.

~~~bash
ba nodegraph.apply --json '{
  "target_type": "material",
  "target": "Clay",
  "mode": "replace",
  "nodes": [
    {"id": "noise", "type": "ShaderNodeTexNoise", "inputs": {"Scale": 8.0, "Detail": 4.0}},
    {"id": "bump", "type": "ShaderNodeBump", "inputs": {"Strength": 0.2}},
    {"id": "bsdf", "type": "ShaderNodeBsdfPrincipled", "inputs": {"Roughness": 0.65}},
    {"id": "out", "type": "ShaderNodeOutputMaterial"}
  ],
  "links": [
    {"from": "noise.Fac", "to": "bump.Height"},
    {"from": "bump.Normal", "to": "bsdf.Normal"},
    {"from": "bsdf.BSDF", "to": "out.Surface"}
  ]
}'
~~~

`geonodes.apply` does the same for a geometry-nodes modifier, including declarative
group interface sockets and `input_values` keyed by human-readable socket name.
Inspect with `geonodes.inspect` or `nodegraph.inspect` before patching an unfamiliar
group.

## 8. Escape hatches, and when not to use them

The curated command set covers the common film-making path. When it does not, climb
this ladder in order, and snapshot first.

| Need | Tool | Use it when | Avoid it when |
| --- | --- | --- | --- |
| Discover an RNA property, operator or node socket | `schema.search`, `schema.describe` | You do not know the exact name/type; search is cheaper than guessing. Filter with `category` and `headless_only`. | The curated command already exists. |
| Read or write one property | `rna.get`, `rna.set` | A typed command does not expose the knob you need; path is simple. | Bulk scene edits or animation data. |
| Call a Blender operator | `ops.call` | No data-API equivalent exists (imports, some exporters), and `op.poll()` passes headless. | Anything a curated command covers; edit-mode operators. About 73% of `bpy.ops` fail `poll()` without a UI. |
| Run a one-off Python recipe | `script.exec` | Bespoke procedural math, a batch inspection, or a tiny bridge between commands. It returns stdout, stderr and a JSON `result`. | Persistent project logic, orchestration, or anything an agent should repeat reliably. Move repeatable logic into typed commands. |

Rules for escape hatches:

- Prefer data over operators. `bpy.data` / `bmesh` work in `-b`; most `bpy.ops` assume
  a viewport or an active edit mode.
- Use `schema.search` with `headless_only: true` before `ops.call`, and
  `schema.describe` to get the exact socket/property names.
- `ops.call` returns `INVALID_STATE` when `poll()` fails; that is information, not a
  reason to force a context override blindly.
- `script.exec` runs audited code inside the daemon. Snapshot before it, keep it
  deterministic, and return small JSON rather than printing huge dumps.
- Never use `allow_python_expr`, `ops.call` or `script.exec` to bypass a safety check
  whose purpose you do not understand.

## 9. Errors and recovery

Every error has a stable code. Read the code and details; do not retry the same call
unchanged.

| Code | Meaning | Next move |
| --- | --- | --- |
| `VALIDATION_ERROR` | Params failed the command's JSON Schema. | Run `ba describe <command>`, fix the field, retry. |
| `NOT_FOUND` | Object/material/snapshot/file does not exist. | Inspect the live names (`scene.inspect`, `material.list`, `snapshot.list`). |
| `INVALID_STATE` | Wrong object type, missing camera, failed `poll()`, etc. | Inspect the scene; fix prerequisites before retrying. |
| `DRIVER_UNSAFE` | Driver needs Python and `allow_python_expr` was not set. | Rewrite as a simple expression; only opt in deliberately. |
| `UNKNOWN_COMMAND` | Command is not in this build's registry. | `ba commands`; the package may not be merged yet. |
| `BLENDER_ERROR` / `INTERNAL_ERROR` | Blender or daemon bug. | Restore the last good snapshot, keep the traceback, report it. |
| `AUTH_ERROR` / `PARSE_ERROR` | Token or malformed request. | Fix the client/session wiring, not the scene. |

If the daemon dies, the supervisor (WP-17) is designed to detect EOF, respawn a warm
worker and recover the last tracked snapshot. After recovery, call `session.info`,
`scene.inspect` and `snapshot.list` before continuing. A crash is not a reason to
rebuild the scene from scratch.

## 10. Context and token budget

- Ask for less: `scene.inspect` supports `type_filter`, `name_prefix` and `limit`.
  Inspect one object with `scene.object_inspect` instead of dumping the scene.
- `schema.search` defaults to 20 results (max 100). Search narrowly, then
  `schema.describe` the one match you need.
- Do not echo base64 images or entire PNG paths repeatedly. The render commands
  return a path and compact stats; open the image once.
- Prefer `render.contact_sheet` over N separate preview calls for motion review.
- Keep command output in the conversation small; write large reports to files.

## 11. Anti-patterns

- Rendering at final resolution to check a layout.
- Making ten edits before the first preview and then guessing which one broke it.
- Using `script.exec` as the primary scene API.
- Calling `ops.call` for edit-mode mesh work when `mesh.bmesh_ops` exists.
- Forgetting `snapshot.save` before `modifier.apply`, `object.join`, or a replace-mode
  node graph.
- Enabling `allow_python_expr` to silence `DRIVER_UNSAFE` without rewriting the
  expression.
- Treating a blank preview as a render bug before checking camera, lights and world.

## 12. Verification status (read before trusting examples)

- `session.ping`, `session.info`, `session.reset`, `session.open`, `session.save` and
  `session.shutdown` are implemented in the skeleton and exercised by
  `tests/test_skeleton.py` on this branch.
- All other command names and field names in this guide come from the Milestone 1
  contracts in `WORKPACKAGES.md`. They are being built in parallel packages, so a
  command may be absent from your build. Check `ba commands` and
  `ba describe <command>`.
- `docs/COMMANDS.md` is generated from `SPEC_REGISTRY`; regenerate it after merging
  packages with `uv run python scripts/generate_docs.py`.
- Performance numbers quoted here (single-digit-ms snapshots, ~80 ms 540p preview,
  ~200 ms daemon boot) are prototype measurements from `docs/RESEARCH.md` on an
  RTX 5090. They are guidance, not guarantees.
