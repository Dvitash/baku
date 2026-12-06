# Agent Guide: driving blender-agent

> Audience: an AI agent (or the human supervising one) building, inspecting,
> animating and rendering a Blender scene through typed commands.
>
> The Rust rewrite keeps Blender in-process. `ba` is a thin client; a warm
> `ba-daemon` owns the scene, GPU context and shader caches. Drive it from code mode
> (`tools.ba.*` over `ba mcp`, next section) when your harness has it; the `ba` CLI
> is the first-class alternative for shells. Treat
> `ba commands`, `ba describe <command>`, `ba search <text>` and the generated
> `docs/COMMANDS.md` as the single source of truth for parameters.

## Code mode (recommended)

Code mode is the recommended way in: the agent writes a short JavaScript program that
calls blender-agent's MCP tools as `await tools.ba.<tool>(args)` (OpenCode's code
mode, the `execute` tool), so loops, checks and fixes run in one program instead of one
model step per call. Tool names are command names with `_` for `.`
(`camera.project` -> `tools.ba.camera_project`); arguments and results are the
commands' params and results. The CLI below stays first-class for shells and scripts.

**Wire it.** Name the server `ba` so the tools are `tools.ba.*`. A local OpenCode
starts `ba mcp` over stdio (project `opencode.json`):

```json
{
  "mcp": {
    "ba": {
      "type": "local",
      "command": ["ba", "mcp", "--session", "shots"],
      "environment": { "BLENDER_AGENT_GPU": "1" }
    }
  }
}
```

Leave out `BLENDER_AGENT_GPU` for a GPU-free session (Cycles renders on the CPU). For
agents on another machine, run `ba mcp --listen 127.0.0.1:8765 --session-per-client
--token-file PATH` on the render machine and point the client at it (`"type":
"remote", "url": "http://HOST:8765/mcp"`, `"headers": {"Authorization": "Bearer
<token>"}`); README, "MCP over HTTP", has the details. Keep the default tool list:
the `outputSchema`s are what give scripts typed results. `ba mcp --no-output-schema`
is only for direct-MCP clients (no code mode) that send every tool definition to the
model on each step.

**Find tools.** `await search({ query: "camera framing", namespace: "ba" })` lists
matching tools with their signatures; `tools.ba.ba_describe({ command: "camera.fit" })`
returns one command's full spec (long parameter text, examples, side effects, cost).

**Work beside a background job.** A background job holds its session: later scene calls
there wait for it. `await tools.ba.ba_session_use({ name: "side" })` moves this connection
to another session (started on first use) and `ba_session_use` with the job's session
(the acceptance's `session`) brings it back for `job_wait`; the CLI form is `--session NAME`.

**Errors.** A failed call throws an `Error` whose `message` is the error line
`CODE: message (params: ...) Fix: hint`, then the error object as JSON on the second
line (`{code, message, retryable, fix_hint?, params?, details?}`; docs/PROTOCOL.md
section 6). Branch on the code, follow `fix_hint`, and retry unchanged only when
`retryable` is true. OpenCode checks arguments against the tool's input schema
before calling, so a wrong type can throw its own `Invalid arguments ...` message,
which has no JSON line.

```js
async function call(tool, args, attempts = 2) {
  for (let attempt = 1; ; attempt++) {
    try {
      return await tools.ba[tool](args)
    } catch (e) {
      const json = e.message.split("\n")[1]
      const error = json ? JSON.parse(json) : { code: "INVALID_ARGUMENTS", retryable: false }
      if (!error.retryable || attempt >= attempts) throw e
    }
  }
}
```

### Example: check, fix and render every shot

Builds a two-shot scene, runs a Python step and reads its health block, lists the
shots, projects the subject at each shot's first and last frame, fixes failing
framings with `camera.fit`, reviews the shots on one contact sheet and renders the
sequence as a background job. It runs as is in a GPU-free session (Cycles on the CPU,
tiny frames). The file is docs/examples/code-mode-shots.js;
`node docs/examples/run-code-mode.mjs docs/examples/code-mode-shots.js --session demo`
runs it outside OpenCode the way code mode does, and a test runs it on every
`cargo test`.

<!-- docs/examples/code-mode-shots.js (kept identical by crates/ba-cli/tests/code_mode_example.rs) -->
```js
// Shot review loop: build a two-shot scene, check every shot's framing at its first
// and last frame, fix the failing ones with camera.fit, review the shots on one
// contact sheet and render the sequence as a background job.
const subject = ["Hero"]
await tools.ba.session_reset({})
await tools.ba.render_configure({ engine: "CYCLES", samples: 4, width: 320, height: 180, frame_start: 1, frame_end: 24 })
await tools.ba.object_create({ type: "plane", name: "Ground", params: { size: 20 } })
await tools.ba.object_create({ type: "cube", name: "Hero", location: [0, 0, 1] })
await tools.ba.object_create({ type: "light", name: "Sun", params: { light_type: "SUN", energy: 3 }, rotation_degrees: [40, 0, 30] })
await tools.ba.anim_keyframe({ object: "Hero", data_path: "location", keys: [[1, [0, 0, 1]], [24, [3, 0, 1]]] })
await tools.ba.camera_configure({ name: "CamWide", location: [0, -12, 4], look_at: [1.5, 0, 1] })
// CamClose starts too close: the cube leaves its frame as it moves.
await tools.ba.camera_configure({ name: "CamClose", location: [0, -4, 1.5], look_at: [0, 0, 1], lens: 70 })
await tools.ba.marker_add({ name: "sh010", frame: 1, camera: "CamWide" })
await tools.ba.marker_add({ name: "sh020", frame: 13, camera: "CamClose" })

// Python only for what no command covers (here: a temp dir); read its health block
// instead of writing a check script.
const py = await tools.ba.python_exec({ code: "import tempfile\nresult = tempfile.mkdtemp(prefix='ba-shots-')" })
const outDir = py.result
const health = { no_material: py.health.no_material ?? null, invalid_drivers: py.health.invalid_drivers ?? null }

const { shots } = await tools.ba.marker_shots({})
const framing = []
for (const shot of shots) {
  const check = async () => {
    const rows = []
    for (const frame of [shot.frame_start, shot.frame_end]) {
      const p = await tools.ba.camera_project({ camera: shot.camera, objects: subject, frame })
      const row = p.objects[0]
      rows.push({ frame, in_frame: row.in_frame, cropped: row.cropped, visible_fraction: row.visible_fraction })
    }
    return rows
  }
  const before = await check()
  const failing = before.filter((row) => !row.in_frame || row.cropped.length > 0)
  let fit = null
  if (failing.length > 0) {
    try {
      // One framing for both ends of the shot (fill applies to their union).
      fit = await tools.ba.camera_fit({ camera: shot.camera, objects: subject, frame_start: shot.frame_start, frame_end: shot.frame_end, frame_step: Math.max(1, shot.frame_end - shot.frame_start), fill: 0.5, apply: true })
    } catch (e) {
      // Errors throw "CODE: message ... Fix: hint" with the error JSON on line 2.
      const error = JSON.parse(e.message.split("\n")[1])
      if (!error.retryable) throw e
      fit = await tools.ba.camera_fit({ camera: shot.camera, objects: subject, frame_start: shot.frame_start, frame_end: shot.frame_end, frame_step: Math.max(1, shot.frame_end - shot.frame_start), fill: 0.5, apply: true })
    }
  }
  framing.push({ shot: shot.name, camera: shot.camera, before, fixed: fit?.applied ?? false, after: fit ? await check() : before })
}

const sheet = await tools.ba.render_contact_sheet({ shots: true, per_shot: 2, preview_mode: "scene", tile_width: 160, tile_height: 90, path: outDir + "/shots.png" })
const job = await tools.ba.render_sequence({ out_dir: outDir + "/seq", frame_start: 1, frame_end: 24, frame_step: 4, background: true })
const done = await tools.ba.job_wait({ job_id: job.job_id, timeout_ms: 300000 })

return {
  health,
  shots: shots.map((s) => `${s.name} ${s.camera} ${s.frame_start}-${s.frame_end}`),
  framing,
  contact_sheet: { path: sheet.path, tiles_rendered: sheet.cache.tiles_rendered, tiles_reused: sheet.cache.tiles_reused },
  sequence: { state: done.state, frames: done.result?.frames_rendered, out_dir: done.result?.out_dir },
}
```

It returns the health facts (`no_material: Ground, Hero`), the shots
(`sh010 CamWide 1-12`, `sh020 CamClose 13-24`), sh020's framing before (cropped at
frame 13, out of frame at 24) and after the fit (in frame, uncropped at both ends),
the contact-sheet path with its tile counts and the finished sequence job.

### Recipes

Apply each validation issue's ready-made fix, then check again (placeholders in
`<angle brackets>` need a value only you can choose):

```js
const { issues } = await tools.ba.scene_validate({})
for (const issue of issues) {
  if (!issue.fix || JSON.stringify(issue.fix.params).includes("<")) continue
  await tools.ba[issue.fix.command.replaceAll(".", "_")](issue.fix.params)
}
return (await tools.ba.scene_validate({})).issues
```

Framing of one subject through every camera over a range:

```js
const cameras = await tools.ba.scene_inspect({ type_filter: "CAMERA", compact: true })
const report = []
for (const { name } of cameras.objects) {
  const p = await tools.ba.camera_project({ camera: name, objects: ["Hero"], frame_start: 1, frame_end: 48 })
  const row = p.objects[0]
  report.push({ camera: name, frames_in_frame: row.frames_in_frame, cropped: row.cropped })
}
return report
```

Rest many objects on whatever is below them:

```js
const props = await tools.ba.scene_inspect({ name_prefix: "Crate", compact: true })
const missed = []
for (const { name } of props.objects) {
  const drop = await tools.ba.object_drop({ name })
  if (!drop.moved) missed.push({ name, reason: drop.reason })
}
return missed
```

Snapshot, change, see exactly what changed, undo if it is not what you meant:

```js
await tools.ba.snapshot_save({ name: "before-move" })
await tools.ba.object_transform({ name: "Hero", location: [2, 0, 1] })
const diff = await tools.ba.snapshot_diff({ name: "before-move" })
const others = diff.modified.filter((m) => m.name !== "Hero")
if (others.length > 0) await tools.ba.snapshot_restore({ name: "before-move" })
return { changed: diff.modified, restored: others.length > 0 }
```

Render only the shots whose tiles changed since the last shot contact sheet (the
first sheet in a session renders every shot; shot tiles default to eevee_fast, so a
GPU-free session passes `preview_mode: "scene"` with a Cycles scene):

```js
const sheet = await tools.ba.render_contact_sheet({ shots: true })
const jobs = []
for (const shot of sheet.shots.filter((s) => s.rendered_frames.length > 0)) {
  const job = await tools.ba.render_sequence({ out_dir: "/tmp/seq/" + shot.name, frame_start: shot.frame_start, frame_end: shot.frame_end, background: true })
  jobs.push(job.job_id)
}
for (const job_id of jobs) {
  const done = await tools.ba.job_wait({ job_id, timeout_ms: 600000 })
  if (done.state !== "succeeded") throw new Error(job_id + " " + JSON.stringify(done.error))
}
return jobs
```

## CLI fast path: use these instead of scripts and loops

```bash
# Long work: queue it and block on the job; never sleep-loop or poll job.status.
ba render.sequence --frame_start 1 --frame_end 48 --out_dir /tmp/seq --background   # -> job_id
ba job.wait --job_id job-000001 --timeout_ms 600000

# One object's world matrix, bounds, mesh stats, drivers and F-curves at a frame.
ba scene.object_inspect --name Hero --frame 24

# Shots: camera-bound markers define them; one preview tile per shot.
ba marker.add --name sh010 --frame 1 --camera CamA
ba marker.shots
ba render.contact_sheet --shots --path /tmp/shots.png
ba render.contact_sheet --images '/tmp/seq/frame_*.png' --count 12   # frames on disk, no render

# Spatial questions without rendering.
ba camera.project --objects '["Hero"]' --frame_start 1 --frame_end 48   # in frame? cropped?
ba camera.visible                                                       # what the camera sees
ba camera.fit --objects '["Hero"]' --fill 0.6                           # dry run; --apply writes it
ba scene.raycast --origin '[0, 0, 10]' --direction '[0, 0, -1]'
ba object.drop --name Crate                                             # rest on the surface below
ba scene.overlaps --exact

# Checkpoints instead of rebuilding.
ba snapshot.save --name before-light
ba snapshot.diff --name before-light
ba snapshot.restore --name before-light
```

- After `python.exec` / `python.run_file`, read the result's `health` block (invalid
  drivers, dependency cycles, missing images and materials, zero scale, diff against the
  previous run) instead of writing a check script; `scene.validate` reports the same facts.
  Its `gpu.enabled` (also in `session.ping`) says whether the session has the GPU before
  the first render.
- Run renders directly. ba queues GPU work for a machine-wide slot itself (results report
  `gpu_wait_ms`), so don't wrap ba in a GPU lock script and don't stop and restart
  sessions around renders.
- Not sure a command exists? `ba search <words>` before writing Python.
- Nested params or Python code: write them to a file and pass `--json @params.json` (or
  pipe them in with `--json -`) instead of quoting JSON or code in the shell.

## 1. Mental model

- **Two binaries, one engine.** `ba` (CLI/MCP client, links only libc) talks over a
  owner-only local socket (Unix socket on Linux and macOS) to `ba-daemon`, which links Blender 5.3.0 in-process through
  `libblender_agent` (.so, .dylib or .dll). There is no `blender -b` subprocess and no per-call
  startup or shader compile.
- **Warm state.** The scene, depsgraph, GPU device and EEVEE pipeline cache persist
  between commands. Use one named session (`--session NAME`) for a whole task.
- **One main-thread actor.** Commands execute on Blender's main thread, in order.
  Cheap edits and small previews are milliseconds; long renders are queued as
  background jobs (section 6).
- **Everything is a registered command.** The same `CommandSpec` drives JSON Schema
  validation, CLI help, MCP tool schemas and `docs/COMMANDS.md`. MCP tool names
  replace dots with underscores (`scene.inspect` -> `scene_inspect`); see section 13
  for what the MCP tool schemas leave out.
- **State persists; snapshots are undo.** Background Blender has no interactive undo
  stack. Snapshot before destructive work and restore or branch instead of rebuilding.
- **The GPU is shared (GPU-free by default).** `BaConfig` defaults to
  `gpu: false` and `pool_size: 0`, so headless scene authoring, inspection,
  validation, rigging, animation, and `ba-bench` hold 0 MiB of VRAM. Opt in to
  GPU rendering only when the GPU is free (`BLENDER_AGENT_GPU=1`,
  `ba-daemon --gpu`, or `config.set {"gpu": true}`). Never leave daemons,
  workers or renders running; `ba daemon stop` releases resources immediately.
  Renders queue for a machine-wide GPU slot inside the daemon (section 4).

## 2. Find the right command

```bash
ba commands                         # names, grouped by category
ba search "contact sheet"           # filter by name, summary, description, category
ba describe render.preview          # full schema, cost, side effects, example
ba docs --check                     # is docs/COMMANDS.md current?
```

Inside a scene you can also ask Blender itself:

- `schema.search` - search RNA properties, operators and node sockets; cheaper than
  guessing a name.
- `schema.describe` - exact type, enum values and socket names for one match.
- `nodegraph.inspect` / `geonodes.inspect` - live socket names before patching.

### Passing parameters on the CLI

```bash
ba render.preview --width 320 --height 180 --preview_mode eevee_fast   # typed flags
ba camera.configure --dof.aperture_fstop 2.8 --location '[7, -7, 5]'   # dotted keys nest
ba scene.inspect --json '{"limit": 30}'                                # whole object
ba anim.keyframe --json @keys.json --frame_step=3                      # file + override
```

- **Typed flags.** Every parameter is a flag, `--name value` or `--name=value`. The text
  is read as the parameter's schema type: a bare boolean flag means true, arrays and
  objects are JSON, `null` is null where the schema allows it, and an untyped
  parameter takes JSON or else the raw text (so `rna.set --value '["lift"]'` sends an
  array; send the text `["lift"]` as `--value '"[\"lift\"]"'` or with `--json`). A union type such as
  `["number", "boolean"]` tries its types in declared order and the first that reads
  the text wins (a `string` member takes any text the earlier members rejected).
  Dotted flags nest: `--dof.aperture_fstop 2.8` sets `{"dof": {"aperture_fstop": 2.8}}`.
- **Whole object.** `--json OBJ` (alias `--params OBJ`) gives the whole params object;
  `OBJ` may also be `-` (stdin) or `@file`.
- **Merge rule.** The `--json`/`--params` object is the base. Typed flags override it
  per key wherever they stand on the line (before or after `--json`), and every other
  key of the base is kept. A flag replaces the value at its own path:
  `--dof '{"enabled": true}'` replaces `dof`, while `--dof.enabled true` changes only
  `enabled`. Two whole-object sources (`--json A --json B`, or `--json` with
  `--params`) deep-merge in order: nested objects merge, and B wins per key.
- **A parameter named `params`.** On `python.exec`, `python.run_file` and
  `object.create`, which declare a `params` parameter, `--params` is that parameter's
  typed flag (`ba object.create --type uv_sphere --params '{"segments": 48}'`); pass the
  whole object there with `--json`.
- **One name per concept.** The same idea uses the same key in every command, in
  parameters and results: `name` for the object an `object.*` command acts on (`object`
  plus `name` for a modifier or constraint on it), `objects` for object lists,
  `object_count` for counts, `camera`, `frame`, `frame_start`/`frame_end`/`frame_step`,
  `path` for a file written or read, `vertices`/`edges`/`polygons` for mesh counts.
  Times are milliseconds: request timeouts are `timeout_ms` (`job.wait`, `python.*`, like
  the config's `python_timeout_ms`), a call's or row's wall time is `elapsed_ms`, and a
  named part of it is `<phase>_ms` (`render_ms`, `queued_ms`). Job options are top-level
  keys on any command: `background`, `priority`, `job_name`.
  Lists come back as arrays of plain objects (`branches: [{name, head}]`), and created
  things come back under their final name (`Cube.001`), so a script can chain results.
  Old parameter names still work for now; the result's `warnings` then names the key
  to use, and the old names are not listed anywhere.
- **Errors.** Params are validated locally with the same validator the daemon uses,
  before any daemon starts. Every parameter or usage error is a `VALIDATION_ERROR`
  or `PARSE_ERROR` with exit status 2. Its message says what is wrong (the expected
  type, enum values or range), and its `fix_hint` names the flag to change and how.

## 3. The observe-act loop

```text
inspect -> snapshot (if risky) -> act -> preview / contact sheet -> inspect + validate
   ^                                                                    |
   +-------------------------- restore on failure <---------------------+
```

1. **Inspect before touching anything.**

   ```bash
   ba scene.inspect --json '{"limit": 30, "include_bounds": true}'
   ba scene.object_inspect --json '{"name": "Hero", "frame": 12}'
   ```

2. **Snapshot before a risky step.** Risky means destructive or hard to reverse:
   `modifier.apply`, `mesh.bmesh_ops`, `object.join`, `nodegraph.apply` with
   `mode: "replace"`, bulk `object.delete`, or any long `ops.call` recipe.

   ```bash
   ba snapshot.save --json '{"name": "before-rig", "note": "working blockout"}'
   ```

3. **Act in small, coherent batches.** One feature at a time (a material, a rig, a
   pose). A failure then has an obvious cause.

4. **Look at the result.** Previews write a small PNG and return pixel stats. For
   motion, render a contact sheet instead of many separate previews.

   ```bash
   ba render.preview --json '{"width": 320, "height": 180, "samples": 4, "preview_mode": "eevee_fast"}'
   ba render.contact_sheet --json '{"frames": [1, 6, 12, 18], "tile_width": 320, "tile_height": 180, "samples": 4}'
   ```

   Framing and placement can be checked with numbers before any render:
   `camera.project` (where objects land in a camera's frame, also over a frame
   range, through each frame's marker camera), `camera.visible` (what a camera
   sees), `camera.fit` (a framing as a dry run, at one frame or one camera for a
   frame range; `apply: true` writes it), `scene.raycast` and `object.drop` (surfaces, and
   resting an object on one) and `scene.overlaps` (interpenetrating objects).
   For a rigged character or any parented group, `include_children: true` treats
   each listed object as itself plus its descendants with geometry (an armature
   reads as the meshes it deforms) in `camera.project`, `camera.fit` and
   `scene.overlaps`; `ignore_same_hierarchy: true` keeps a figure's own parts
   out of `scene.overlaps`.

   ```bash
   ba camera.project --json '{"objects": ["Hero"], "frame_start": 1, "frame_end": 48}'
   ba object.drop --json '{"name": "Crate"}'
   ba scene.overlaps --json '{"objects": ["Rig"], "against": ["Desk"], "include_children": true, "exact": true}'
   ```

5. **Inspect and validate again.** `scene.inspect` or `scene.object_inspect` for
   structure, `snapshot.diff` for a precise change list, `scene.validate` before
   calling a milestone done. Read `is_blank`, `mean_luma` and `clipped_pct` rather
   than assuming a render worked (`render.sequence` reports them per frame, with the
   file path, in `frames`). Also read every render result's `warnings`: they carry the warnings
   and errors Blender printed (EEVEE shadow buffer full, too many lights). ba doesn't
   judge image content: whether a dark, bright or changed frame is intended is your
   call, so compare the numbers or look at the image.

6. **Keep or restore.** If wrong, `snapshot.restore` and try a different branch.
   Do not stack speculative changes on a broken scene.

A good first contact sequence:

```bash
ba session.ping --json '{}'
ba session.info --json '{}'
ba scene.inspect --json '{"limit": 20}'
ba snapshot.save --json '{"name": "start"}'
```

## 4. Preview modes and the render budget

`render.preview` accepts `preview_mode`. Pick the cheapest mode that answers the
question:

| `preview_mode` | Example cost, 320x180 (122-object scene, RTX 5090) | What it shows |
| --- | ---: | --- |
| `workbench` | ~20 ms | Layout, silhouette, framing, object placement. No materials or lighting. |
| `eevee_fast` | ~280 ms | Materials and lights with `simplify_subdiv = 0`. The default look-dev choice. |
| `eevee_full` | ~1 s | Full fidelity, including every subdivision and displacement modifier. Use only to judge final detail. |

- `workbench` and `eevee_fast` never toggle shadows or raytracing; changing those
  settings forces EEVEE to recompile shaders (measured 3.3 s).
- `render.preview` restores the scene's render settings after the call, so a cheap
  preview does not silently downgrade the final render.
- `render.frame` renders one final still at scene resolution/samples.
- `render.contact_sheet` renders a frame range with **one** `RE_RenderAnim` call
  (builds the render depsgraph once), then tiles and labels it in pure Rust. Cheaper
  than N separate previews. By default (`preview_mode: "scene"`) tiles use the scene's
  own engine, samples and compositor, so each tile matches `render.frame` of that frame
  at the tile size (Cycles, shader and compositor looks included); pass
  `preview_mode` `workbench` / `eevee_fast` / `eevee_full` for a fast preview sheet.
- The Cycles compute backend (CPU, OPTIX, CUDA, ...) is a Blender preference, not saved
  in the .blend. `render.configure {"cycles_device": ...}` sets it. In a GPU session the
  first Cycles render with no backend chosen yet applies the config default
  (`cycles_device`, AUTO), also for a .blend that opens already on Cycles; GPU denoising
  uses the same device, in pool workers too.
- Renders use the scene's own Simplify settings, as stock `blender -b` does. Only the
  preview modes override them per call (`eevee_fast`/`workbench`: subdivision 0,
  `eevee_full`: Simplify off).
- `render.sequence` renders a frame range in chunks (one `RE_RenderAnim` per chunk) and
  can encode MP4. With `workers: N` (default: the pool size) it splits the frames across
  the session's warm workers (section 6). Use it only after the look and timing are
  approved.
- `inline_thumbnail` returns a base64 PNG in the result for MCP clients. Keep it small.

**Shots and per-shot sheets.** Camera-bound timeline markers are a sequence's shot list.
`marker.add` / `marker.move` (to a frame or by an offset) / `marker.remove` /
`marker.bind_camera` edit them, `marker.list` lists every marker and `marker.shots` returns
the shots (marker, frame_start, frame_end, frame_count, camera) exactly as Blender switches the render camera: only
markers with a camera that is not hidden for render count; at a frame the latest marker at or
before it wins, the first in `scene.timeline_markers` order when several share a frame (the
others are listed as skipped); the first shot starts at `frame_start` even when its marker
comes later, a marker before `frame_start` opens the first shot if no other marker precedes
`frame_start`, markers after `frame_end` are no shots, unbound markers are timing marks only,
and time remapping applies. `render.contact_sheet {"shots": true}` renders one tile per shot
(its middle frame, or `per_shot` frames at the centres of equal parts), labelled
`shot / camera`, in `eevee_fast` unless `preview_mode` says otherwise. Its tiles are cached for
the session: the next call renders only tiles whose inputs changed and reports per shot
`reused_frames` / `rendered_frames`. The key is a digest of the saved scene (every datablock
byte for byte, pointers resolved, so animation, drivers, node values, materials, world,
render and colour settings and modifiers all count; the active camera, markers, current
frame number and output path don't, the key carries camera and frame itself), the size and
modification time of external images, libraries, volumes, cache files, fonts and movie
clips, and the render options. A shot camera nothing else points at (no children,
constraints, drivers, modifiers or node/ID-property inputs, not in an instanced collection,
its name in no driver expression) is digested on its own with camera data and actions only
it uses, so retuning that camera re-renders only its shots (`cache.isolated_cameras`). Scenes
with point caches (physics, particles), geometry-node simulations or bakes, or sequencer
strips are never cached (`cache.reason`), and Python state outside the scene (handlers,
add-on globals, drivers reading external data) is not covered: pass `cache: false` after
changing such state. The cache keeps at most 256 MiB of tiles (least recently used out) and
ends with the daemon.

**GPU hygiene.** Renders need a GPU backend Blender supports here (Vulkan or OpenGL on Linux and Windows, Metal on macOS), or Cycles CPU, which is slower. Before a
render-heavy task, check `session.ping` / `session.info` for the GPU backend. When
the GPU is needed elsewhere, stay GPU-free: scene edits, inspection, validation,
snapshots, diffs, drivers and keyframes all work without rendering. Never retry a
render in a tight loop; fix the scene and render once.

**Renders queue for a GPU slot inside ba.** A GPU session takes one machine-wide GPU slot
only while a command renders (`render.preview`, `render.frame`, `render.contact_sheet`,
`render.sequence`, `pool.prewarm`, the VRAM probe of `pool.scale`, and `ops.call` with
`render.render`, `render.opengl`, `object.bake` or `object.bake_image`) and releases it
when the command returns. When every slot is taken the render waits in the daemon, and its
result reports `gpu_wait_ms` and `gpu_slot` (slot, what it waited for, free VRAM). So:

- **Don't wrap ba renders** in GPU-slot scripts (such as `gpu-slot.sh`), and don't start
  and stop daemons per render. Keep one warm GPU session and send renders to it; ba admits
  each render itself, and an idle session holds no slot.
- A synchronous render gives up after `config.gpu_wait_timeout_ms` (default 60 s, capped by
  `default_timeout_ms`) with `TIMEOUT`, `details.reason: "GPU_BUSY"`, free vs required VRAM
  and what to do. While it waits it holds the session: `session.ping`, `config.get` and
  `job.*` answer, `config.set` and scene commands queue behind it. A background render
  (`background: true`) waits in `job.status` stage `gpu_wait` until it gets a slot, and
  `job.cancel` stops it; it also holds the session, so do other scene work in another
  session. Stopping the session also ends the wait.
- A session's worker pool counts as one GPU job: the session holds its slot while its
  workers render. The pool's VRAM check decides how many workers start.
- Renders run from `python.exec` / `python.run_file` (`bpy.ops.render.render`) take no
  slot. Use the render commands.

Config (`config.set`, or env): `gpu_slots` (default 2, `0` = off), `gpu_min_free_mib` (after
getting a slot, also wait until the card has this much free VRAM; default 0 = no check),
`gpu_slot_prefix` (lock files `<prefix>-<n>.lock`, default `/tmp/ba-<uid>/gpu-slot`) and
`gpu_slots_for_cpu_renders` (CPU renders in GPU-free daemons take slots too). Slots are
`flock` locks, so every process that uses the same prefix shares them, other users and
`flock`-based wrapper scripts included: give ba the wrapper's prefix and slot count and both
count against one budget. The free-VRAM reading is the whole card's (`nvidia-smi`), so VRAM
that idle warm daemons and pool workers hold counts as used. Where VRAM cannot be measured
(non-NVIDIA GPUs today) the check is skipped, the first render reports a `VRAM_UNKNOWN`
warning, and the slots still apply.

For external schedulers: a scheduler that already holds GPU admission for the command it
runs sets `BLENDER_AGENT_GPU_ADMITTED=1` in that command's environment. ba then takes no
slot for those calls and reports `gpu_slot.mode: "external"` (otherwise `"slot"`).
Admission is per call: the `ba` CLI and the MCP server copy the variable into each request
(`gpu_admitted` in the request envelope), so it also applies when they talk to a daemon
started earlier without it. A daemon the CLI auto-starts does not inherit the variable,
because it outlives the scheduler's admission, so its later calls without the variable queue
for slots as usual. A `ba-daemon` started with the variable in its own environment treats
all its calls as admitted.

**Shader compilation vs render time.** A fresh daemon compiles EEVEE shaders on its
first render unless the on-disk caches still hold them. On machines with an NVIDIA driver, daemons set the NVIDIA cache
budget `__GL_SHADER_DISK_CACHE_SIZE` to 4 GiB when it is unset
(`config.gl_shader_cache_size`, `0` = driver default of 1 GiB, which busy shared hosts
overflow; other drivers ignore it and it is not exported for them). Read `first_render_in_session`, `first_frame_ms`, `steady_frame_ms` and
`warmup_ms` in render results before you judge a scene slow: a large `warmup_ms` is
one-off compilation, not per-frame cost. Pass `warmup: true` to
`render.contact_sheet` to render a throwaway frame first (`warmup_render_ms`) so the
tile times are steady-state. `warmup` only changes the timing report: every final render
path (`render.frame`, `render.preview`, `render.contact_sheet`, `render.sequence`) waits
for EEVEE's shaders, including ones for a material changed just before, so cold tiles
match warm renders and stock Blender (GPU test `gpu_cold_shaders`).

**Speckled soft shadows are EEVEE sampling, not frame order.** At low samples
(8-16) with `Light.use_shadow_jitter` off, soft shadows and penumbrae from large or
filtered lights speckle (for example objects lit through a window or by an off-screen key light). A frame
renders the same alone or inside a contact sheet or sequence; stock Blender's animation
render gives the same speckle with persistent data on or off. To clean it up, raise
`samples`, turn on `use_shadow_jitter` for the offending lights, or raise
`scene.eevee.shadow_ray_count` / `shadow_step_count`. Don't re-render the tile on its
own: that doesn't help.

## 5. Snapshots: undo, branching and diff

Snapshots are `.blend` files in a RAM-backed directory (`/dev/shm` on Linux, the temp dir elsewhere, or `BLENDER_AGENT_SHM_DIR`) written through the in-process C ABI, so
they are fast and restoring one does not recompile shaders. They survive command
crashes while the daemon lives; they are not a substitute for `session.save`.

| Goal | Command | Notes |
| --- | --- | --- |
| Checkpoint | `snapshot.save` | Name it and add a note. Auto-name if omitted. |
| Undo one step | `snapshot.restore` with `{"name": "-1"}` or `{"steps": -1}` | Restores the previous snapshot. |
| Restore a named state | `snapshot.restore` with `{"name": "before-rig"}` | See `snapshot.list` for names. |
| List history | `snapshot.list` | Current branch, current snapshot, branches, metadata. |
| Branch an experiment | `snapshot.branch` | `action: "create"`, `"switch"` or `"delete"`. |
| Compare live scene to a snapshot | `snapshot.diff` | Added/removed/renamed objects, transforms, custom props, drivers, layered fcurves/keyframes and materials. |

`snapshot.diff` is a pure-Rust comparison of two rich scene digests and runs in a few
milliseconds. Read it after an edit instead of re-inspecting the whole scene.

Habits: name snapshots for the decision (`before-rig`, `lighting-pass-2`), branch for
alternative looks, and restore immediately after a failed escape hatch before retrying.

## 6. Jobs and the worker pool

Long operations (sequences, bakes, physics, big Python scripts) must not block
interactive look-dev:

- `job.list`, `job.status`, `job.wait`, `job.cancel` manage background work. Jobs
  report per-frame progress and renders can be cancelled mid-flight through the C ABI.
- Any command except `job.*` runs as a job with `"background": true` (plus optional
  `priority`, `job_name`; see the job options in COMMANDS.md), e.g.
  `ba render.sequence --json '{"frame_start": 1, "frame_end": 48, "background": true}'`
  returns `{"job_id": ...}`; then `ba job.wait --json '{"job_id": "<job_id>"}'`.
- `job.wait` takes `timeout_ms` in milliseconds like every request timeout (default 600000;
  `0` polls once and returns the current record with `timed_out`). A `timed_out: true` result does not cancel the job.
- Cancellation is cooperative: a running render or sequence stops at its next
  frame/checkpoint, but a running `python.exec`, `object.*` or other command with no
  checkpoint has no safe point and runs to completion (it reports `succeeded`).
- Ordering follows each command's plane (`ba describe <cmd>` shows it):
  - **Scene** commands read or write Blender/scene state. A synchronous scene
    command runs only after every job queued before it, so a read sent after a
    background write sees that write. Queued jobs run back to back.
  - **Control** commands never wait behind jobs, so you can watch and stop a long
    job: `job.list`, `job.status`, `job.wait`, `job.cancel`, `session.ping`
    (without `init_gpu`), `session.shutdown`, `config.get` and `pool.status`.
    `ba describe`/`ba help` read the specs locally, and `ba daemon status`/`stop`
    use only `session.ping` and `session.shutdown`.
  - `session.shutdown` (`ba daemon stop`) asks a running job to stop and cancels
    queued jobs.
- **Worker pool.** A session daemon owns its warm workers:
  - `pool.scale {"size": N}` starts or stops warm `ba-daemon` workers. They are
    sessions `<session>.pool-0..N-1`, each with its own socket and token, and they use
    the session's config file and GPU mode. They also share its shader cache (`XDG_CACHE_HOME`), so
    GPU and Cycles shaders compile once (one example: 63 s cold -> 1.55 s warm). Each new worker
    opens a copy of the session's current state. `pool.status` lists them (pid, state,
    GPU, current job, uptime, last VRAM).
  - `render.sequence {"workers": N}` (default: the pool size, 1 without a pool) grows the
    pool if needed. It saves the session's state, has each worker open it, and gives each
    worker a contiguous slice of the frames. It then merges the results in frame order:
    the same `frames` (files and stats) and optional MP4 as a single-daemon render. The frames are pixel-identical
    (tested with Cycles CPU, EEVEE and Workbench). Progress sums the workers' frames, and
    `job.cancel` cancels every slice.
  - `pool.prewarm` warms this daemon and every worker (`workers: N` grows the pool first).
  - Limits: `max_workers` (config, default 8, env `BLENDER_AGENT_MAX_WORKERS`) caps the
    pool. In a GPU session the first worker renders one frame while its peak VRAM is
    measured (at least the session daemon's own VRAM; later pool renders raise the
    estimate to the highest peak). More workers
    start only while the card's free VRAM (measured with `nvidia-smi` on NVIDIA; other GPUs have no probe yet and get a `VRAM_UNKNOWN` warning instead of a limit), minus what running workers may
    still grow by) fits that estimate per worker plus 1024 MiB. Fewer workers than asked come with a structured
    `MAX_WORKERS` / `VRAM_LIMIT` warning (`warnings` of `pool.scale`, `pool_warnings`
    of `render.sequence` and `pool.prewarm`), never an out-of-memory render.
  - Lifetime: workers stop with their session (`session.shutdown`, idle shutdown,
    `ba daemon stop --session NAME`, which never touches another session's workers). A
    crashed session's workers stop themselves within a second (they watch the owner's
    pid). They also idle out after `idle_shutdown_secs`, and the next render or
    `pool.prewarm` starts them again. A worker refuses `pool.scale`.
  - Run `pool.prewarm` after growing the pool. A fresh worker compiles the scene's EEVEE
    shaders on its first render. On one example scene that took ~30 s per process when the
    shaders were new, and up to 80 s when 8 fresh workers compiled at once. Once they are
    in the shared disk cache it takes ~1.5 s.
  - One example measurement (a 122-object production scene, numbers depend on the scene):
    225 frames at 960x540, EEVEE with volumes and the GPU compositor, `chunk_size` 10,
    every daemon prewarmed, RTX 5090 shared with other jobs, two runs:

    | workers | wall time | frames/s | speedup | peak VRAM (session + workers) |
    |---:|---:|---:|---:|---:|
    | 1 | 65.6 / 67.3 s | 3.43 / 3.34 | 1.0x | 1677 MiB |
    | 2 | 37.2 / 44.4 s | 6.05 / 5.07 | 1.76x / 1.52x | 3719 MiB |
    | 4 | 22.8 / 23.8 s | 9.88 / 9.47 | 2.88x / 2.83x | 7345 MiB |

    Each worker peaked at ~1.65 GiB while rendering. `pool.scale 2` plus `pool.prewarm`
    took 6.0 s with warm shaders, and growing from 2 to 4 took 2.7 s. With 15153 MiB free,
    `pool.scale 16` (`max_workers` 16) started 8 and returned `VRAM_LIMIT` ("Started 8 of
    16 GPU workers: 12341 MiB VRAM free, about 1419 MiB per worker and 1024 MiB kept
    free"); those 8 rendered without running out of memory.
  - Pixels: pool renders equal single-daemon renders exactly for Cycles CPU and Workbench.
    EEVEE frames from different processes (pool workers, fresh daemons, stock `blender -b`)
    can differ slightly, as stock Blender's do (light order follows object addresses); within
    one daemon they are exact. The tests allow at most 12/255 per channel and 0.5% of pixels
    off by more than 1/255 (`ba_imaging::PixelTolerance::CROSS_PROCESS`); use
    `workers: 1` when a sequence must match bit for bit.
- Scale the pool back to 0 when the sequence is done. Workers hold RAM, and VRAM in GPU
  sessions.
- Use small previews while iterating; submit the final sequence as one job rather than
  many synchronous calls.
- Don't wrap ba renders, sequences or pool work in GPU-slot scripts or start a daemon per
  render: renders queue for a GPU slot inside ba (section 4).
- Always stop what you started: `ba daemon stop --session NAME` (it stops the session's
  workers too). Never leave a daemon or render holding VRAM for the next task.

## 7. Embedded Python is an agent capability

Blender includes Python 3.13, and that is deliberate: agents can use the ecosystem
without our implementation depending on it.

| Command | Use it for | Avoid it for |
| --- | --- | --- |
| `python.exec` | A one-off procedural recipe, a batch inspection, a bridge between typed commands. Returns stdout/stderr and a JSON result. | Persistent project logic or anything another agent must repeat reliably. |
| `python.run_file` | Running a trusted script supplied by the user, with a configurable timeout (no 60 s cap). | Untrusted code, or work a typed command already covers. |
| `addon.list` / `addon.enable` / `addon.disable` / `addon.install` | Enabling extension-provided operators, importers/exporters, Cycles preferences. | Bypassing a safety check you do not understand. |

Rules:

- Snapshot before `python.exec` or a long script; keep scripts deterministic and
  return small JSON instead of printing large dumps.
- Loading a `.blend` with `session.open` disables auto-exec by default
  (`allow_scripts: false`). Drivers that need Python will not evaluate unless you
  deliberately opt in; prefer simple-expression drivers (section 8).
- Python is a capability, never our implementation layer. The CLI, daemon, pool,
  validation, diffing, imaging, MCP and docs are 100% Rust.

After a successful run, `python.exec` and `python.run_file` results carry a
`health` block: whether the session has the GPU (`gpu: {enabled, backend}`),
datablock counts, a diff against the previous python run in the
session (objects/materials added, removed, changed; count changes per type), and,
only when found, invalid drivers (with the reason), dependency cycles, missing image
files, render-visible objects without a material and zero-scale objects (lists capped
at 10, totals exact). Read it after every build instead of probing for broken
drivers or stray objects; `scene.validate` reports the same facts. Pass
`"health": false` (or set `config.python_health` to false) for tight probe loops.

## 8. Controls, drivers and animation

Controls are typed custom properties on any object (an empty is a common choice; ba imposes no naming convention):

```bash
ba rig.define_controls --json '{
  "object": "Controls",
  "create_empty_if_missing": true,
  "controls": [
    {"name": "jaw_open", "default": 0.0, "min": 0.0, "max": 1.0, "description": "Jaw opening 0-1"}
  ]
}'

ba rig.drive --json '{
  "object": "Hero",
  "data_path": "rotation_euler",
  "index": 0,
  "expression": "jaw_open * -0.45",
  "variables": [
    {"name": "jaw_open", "type": "SINGLE_PROP", "target": "Controls", "data_path": "[\"jaw_open\"]"}
  ]
}'
```

Array paths (`rotation_euler`, `location`, `scale`) need an explicit `index`.

**Driver guard:** `rig.drive` checks Blender's `is_simple_expression`. Expressions
that need Python (comprehensions, imports, arbitrary calls) are rejected with
`DRIVER_UNSAFE` unless `allow_python_expr: true` is passed. Rewrite the arithmetic
first; opt in only for trusted local work, and expect the driver not to evaluate in a
`.blend` opened with auto-exec disabled. `scene.validate` flags unsafe drivers.

**Repairing a driver:** `scene.validate` reports an invalid driver with the unresolved
target and a `fix` (`{command, params, cli}`) that repairs it in place; send the params as-is as
MCP arguments (the value is the string `["lift"]`, not an array), or run `fix.cli`, the same
call as one shell-quoted line (MCP results leave it out), e.g.
`ba rna.set --json '{"path":"objects[\"Crate\"].animation_data.drivers[0].driver.variables[0].targets[0].data_path","value":"[\"lift\"]"}'`.
The value is the nearest resolving name on the target when one is close, else a
`<placeholder>`. `rna.set` on a driver path returns `driver.is_valid` after re-evaluating it.
`scene.object_inspect` lists each driver's `rna_path`, variables and targets (with
per-target `is_valid`). `rig.drive` on an already-driven channel replaces the expression and
variables in place.

**Driver values near 0 and 1 snap (stock Blender).** A new driver's F-curve maps the
expression's value through two default keyframes, (0, 0) and (1, 1), and Blender's
keyframe lookup treats any input within 0.0001 of a key as on that key. So an
expression that evaluates to `0.0001` (or `1e-4`, `0.00009`) gives 0.0 and `0.99995`
gives 1.0, while `0.00015` or `-0.0001` pass through. This is the same in stock
`blender -b` (Python `driver_add`) and for simple and Python expressions alike. For tiny
values, scale them up in the expression and down elsewhere, or drop the keyframes
(`python.exec`: `fcurve.keyframe_points.clear()`) so the value passes through as is.

Keyframes use Blender 5.x layered actions with per-key interpolation and easing.
`frame_step: N` adds a `STEPPED` F-modifier that holds each pose for N frames
(`frame_offset` aligns the holds, default 1; omit both for continuous motion):

```bash
ba anim.keyframe --json '{
  "object": "Hero",
  "data_path": "location",
  "keys": [[1, [0, 0, 1]], [24, [0, 0, 2]], [48, [0, 0, 1]]],
  "interpolation": "BEZIER",
  "frame_step": 2
}'

ba anim.pose_eval --json '{"frame": 12, "objects": ["Hero"]}'
ba anim.fmodifier --json '{"object": "Hero", "data_path": "location", "index": 2, "action": "add", "type": "NOISE"}'
```

`anim.pose_eval` evaluates transforms, bounds and custom properties numerically and
restores the previous frame unless `keep_frame: true`. Trust it over a render when
checking motion.

## 9. Node graphs, geometry nodes and materials

`nodegraph.apply` is declarative and idempotent. `mode: "replace"` rebuilds,
`mode: "patch"` creates or updates named nodes and links. Links accept
`"Node.Socket"` strings or explicit node/socket objects. A wrong socket name returns
an error listing the live names; read it instead of guessing again.

```bash
ba nodegraph.apply --json '{
  "target_type": "material",
  "target": "Surface",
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
```

`geonodes.apply` does the same for a geometry-nodes modifier, including interface
sockets and `input_values` keyed by socket name. Inspect an unfamiliar group first.

## 10. Escape hatches, in order

Climb this ladder only when the curated command set does not cover the need. Snapshot
first.

| Need | Tool | Use it when | Avoid it when |
| --- | --- | --- | --- |
| Discover a property/operator/socket | `schema.search`, `schema.describe` | You do not know the exact name or type. | A curated command exists. |
| Read/write one property | `rna.get`, `rna.set` | A typed command does not expose that knob. | Bulk scene edits or animation data. |
| Call a Blender operator | `ops.call` | No data-API equivalent exists and `op_poll` passes headless. | Anything a curated command covers; edit-mode operators. About 73% of operators fail poll without a UI. |
| Run a Python recipe | `python.exec` | Bespoke math, batch inspection, a tiny bridge. | Persistent logic; move it into typed commands. |

`ops.call` takes `{"op": "category.operator", "args": {...}}` and fails with
`INVALID_STATE` when the operator's poll fails. That is information, not a reason to
force a context override blindly.

## 11. Build order that avoids rework

1. `session.reset` to a deterministic empty scene.
2. World and materials first (`world.configure`, `material.create`), so previews
   show the intended light response.
3. Objects and layout (`object.create`, `object.transform`), then mesh edits
   (`mesh.from_data`, `mesh.bmesh_ops`).
4. Modifiers (`modifier.add`, `modifier.apply`) before rigging and animation.
5. Node graphs (`nodegraph.apply`, `geonodes.apply`) once the base mesh exists.
6. Camera, lights, render settings (`camera.configure`, `light.configure`,
   `render.configure`).
7. `scene.validate`, then a preview.
8. Controls, drivers, keyframes and F-modifiers.
9. Contact sheets, then the final sequence.

`scene.validate` reports missing cameras, unsafe/invalid drivers, zero-energy lights
and empty meshes before they waste a render. Zero-scale objects are an `info` note
(scale 0 is a common way to hide something; `hide_render` / `hide_viewport` hide it
and keep the transform); info never makes `ok` false.

## 12. Errors and recovery

Every error has a stable code and, usually, a `fix_hint`. Read both; do not retry the
same call unchanged unless the code is retryable (`BLENDER_ERROR`, `TIMEOUT`,
`INTERNAL_ERROR`, MCP `CONNECTION_ERROR`). docs/PROTOCOL.md section 5 lists every
code with its meaning and typical fix; section 6 shows the MCP error object
(`code`, `message`, `retryable`, `fix_hint`, failing `params`, `details`).

**GPU out of memory during a render.** On a shared GPU, EEVEE can fail to allocate
its shadow atlas or buffers and still write a frame, which then looks wrong: unlit
characters, fog only, missing shadows. Render commands catch the messages Blender
prints for this and fail with `BLENDER_ERROR`, `details.gpu_out_of_memory=true`,
`details.gpu_messages` and the would-be result in `details.result`. The image file
may still exist; do not use it. Check free VRAM (`nvidia-smi` on NVIDIA, the vendor's tool elsewhere), wait until other GPU
jobs have finished, then render again. If VRAM stays tight, lower resolution, samples,
shadow resolution or volume quality. Do not tweak the scene to fix this. Not every
allocation failure is printed (Vulkan texture allocations, for one, fail silently), so a
luminance warning on a final frame can have the same cause: retry it once with more
free VRAM before you debug lighting.

If the daemon dies, the supervisor detects EOF, respawns a warm worker and recovers
the last snapshot (the newest one the dead daemon saved, whether through `ba`, MCP or
the socket); the first result afterwards carries `_recovered: true` and `_recovery`.
If a `ba` command's connection drops before any reply, a read-only command is retried
once on the recovered session; a mutating one is not (it may have run) and fails with
`CONNECTION_ERROR`, `details.retried: false`. After recovery call `session.info`,
`scene.inspect` and `snapshot.list` before continuing. A crash is not a reason to
rebuild from scratch. Stopping a session (`ba daemon stop`, `session.shutdown`)
discards its snapshots, crashed daemons' included.

## 13. Context and token budget

- Ask for less: `scene.inspect` supports type filters, name prefixes and limits.
  Inspect one object with `scene.object_inspect` instead of dumping the scene.
- `schema.search` is narrow; then `schema.describe` the one match.
- Do not echo base64 thumbnails or whole PNGs repeatedly. Open an image once, or rely
  on the returned stats.
- Prefer `render.contact_sheet` over N preview calls for motion review.
- Keep large reports in files; put only decisions and numbers in the conversation.
- MCP: the tool list is a compact projection of the specs (about 20k tokens for every
  tool). Each tool keeps its summary and every parameter with its type, enum, bounds,
  required keys, short defaults and a short phrase; long parameter text, examples, side
  effects and cost stay in the `ba_describe` tool (`{"command": "render.frame"}`,
  the same JSON as `ba describe --json`), and a validation error names it. The job
  options (`background`, `priority`, `job_name`) are listed only on long-running
  tools (renders, bakes, python.*, asset import/export, session open/save, pool.prewarm,
  ops.call), but every tool except `job_*` accepts them. The daemon validates each
  call against the full spec, exactly as for the CLI.
- MCP from another machine: a `ba mcp --listen 127.0.0.1:8765 --session-per-client
  --token-file PATH` server on the render machine gives every MCP connection its own
  session (scene); `session_ping` (`session_id`) and the initialize result tell you
  which. To share one scene across connections or agents, call
  `ba_session_use {"name": "<session>"}` in each (`{}` shows the current one); a
  session nobody uses or calls for `idle_shutdown_secs` is stopped, so snapshot what
  you want to keep. `SESSION_LIMIT` means the server's `--max-sessions` daemons are
  running: switch to one of them or wait. Same tools and results as stdio; pass
  `_meta.progressToken` with `job_wait {"stream_progress": true}` for
  `notifications/progress` over SSE. README, "MCP over HTTP", has the setup.
- MCP results are `structuredContent` (typed by each tool's `outputSchema`, so code
  mode can chain `(await tools.ba.scene_inspect({})).objects`) and the same JSON as
  text. A failed call's text starts with its code (`NOT_FOUND: ...`), then the error
  object as JSON on the next line; OpenCode code mode throws that text as the Error
  message (docs/PROTOCOL.md section 6). `ba mcp --no-output-schema` leaves the
  outputSchemas out of tools/list for direct-MCP clients that send every tool
  definition to the model each step; keep the default for code mode.

## 14. Anti-patterns

- Rendering at final resolution to check layout.
- Ten edits before the first preview, then guessing which one broke it.
- Using `python.exec` as the primary scene API.
- Calling `ops.call` for edit-mode mesh work when `mesh.bmesh_ops` exists.
- Forgetting `snapshot.save` before `modifier.apply`, `object.join` or a
  replace-mode node graph.
- Enabling `allow_python_expr` to silence `DRIVER_UNSAFE` without rewriting.
- Treating a blank preview as a render bug before checking camera, lights and world.
- Leaving a daemon, worker pool or background job holding VRAM.
- Starting a heavy render while the GPU is busy with training.
- Wrapping renders in GPU-slot scripts or starting and stopping a GPU daemon per render;
  renders already queue for a GPU slot inside ba.

## 15. Verification and benchmarks

- All commands are registered in the Rust `ba-spec` registry and covered by the
  integration suites. Run `cargo test --workspace -- --test-threads=1` (in-process
  Blender needs one test thread).
- `docs/COMMANDS.md` is generated by `ba-docs`; `ba docs --check` fails when it is
  stale. Regenerate with `ba docs` after changing a spec.
- `ba-bench` reproduces the REWRITE.md table. It is **GPU-free by default**:

  ```bash
  cargo run --release -p ba-bench                 # no GPU context, no renders
  cargo run --release -p ba-bench -- --json       # machine-readable
  cargo run --release -p ba-bench -- --gpu        # only when the GPU is free
  cargo test -p ba-bench -- --ignored             # GPU smoke test, after training
  ```

  The GPU-free table covers no-GPU init, CLI/daemon socket round trip, scene build,
  custom properties, depsgraph, `scene.inspect`, state digest plus diff walking, and
  RAM-backed snapshot save/restore. `--gpu` adds previews, sequences, contact-sheet
  tiles and optional Cycles. Targets assume an idle host.