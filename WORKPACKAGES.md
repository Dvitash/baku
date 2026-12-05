# Work Packages (Milestone 1 — 20 Parallel Worker Packages)

All 20 packages branch from `main` (the verified skeleton commit) in separate git worktrees (`../ba-wpXX`, branch `wp/XX-name`). **File ownership is 100% disjoint** across all 20 packages so merges are clean and conflict-free.

## Shared Conventions (Every Worker Must Follow)

1. **Git hygiene:** Work ONLY in your assigned worktree & branch. Commit your changes to that branch. Do **NOT** push to origin and do **NOT** merge into `main`.
2. **Process/License boundary:**
   - `src/blender_agent_spec/**` and `src/blender_agent/**` are **MIT** and MUST NEVER import `bpy`, `bmesh`, `mathutils`, `gpu`, or `blender_agent_daemon`.
   - `src/blender_agent_daemon/**` is **GPL-3.0-or-later** and runs inside stock `blender -b --factory-startup`.
3. **Auto-discovery:**
   - Every spec module in `src/blender_agent_spec/specs/<name>.py` exports `SPECS: list[CommandSpec]`.
   - Every daemon handler module in `src/blender_agent_daemon/handlers/<name>.py` registers handlers via `@handler("<cmd>")` with signature `def handle_xxx(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:`.
   - Every command defined in `SPECS` MUST have a matching `@handler` and vice-versa.
4. **Error handling:** Raise `CommandError(ErrorCode.<CODE>, message, details)` for expected failures (`NOT_FOUND`, `INVALID_STATE`, `VALIDATION_ERROR`, `DRIVER_UNSAFE`).
5. **Headless safety:** Prefer `bpy.data` / `bmesh` / depsgraph over `bpy.ops` so commands never fail `poll()` in `-b` mode. Use helpers in `blender_agent_daemon.compat`.
6. **GPU-light testing:** Run tests with `uv run pytest tests/test_wpXX_*.py -v`. Render tests MUST use tiny frames (e.g. `160x90` or `320x180`, `2–4` samples). Never leave Blender daemons running.
7. **Schema quality:** Every `CommandSpec` must have accurate `params_schema`, `result_schema`, `summary`, `description`, at least one `example`, and accurate `mutating` / `returns_image` flags.

---

## Package Matrix

| WP | Branch | Owned Files | Commands / Deliverables |
|---|---|---|---|
| **WP-01** | `wp/01-snapshot` | `specs/snapshot.py`, `handlers/snapshot.py`, `tests/test_wp01_snapshot.py` | `snapshot.save`, `snapshot.restore`, `snapshot.list`, `snapshot.branch`, `snapshot.diff` |
| **WP-02** | `wp/02-scene` | `specs/scene.py`, `handlers/scene.py`, `tests/test_wp02_scene.py` | `scene.inspect`, `scene.object_inspect`, `scene.validate` |
| **WP-03** | `wp/03-objects` | `specs/objects.py`, `handlers/objects.py`, `tests/test_wp03_objects.py` | `object.create`, `object.transform`, `object.set`, `object.delete`, `object.duplicate`, `object.join` |
| **WP-04** | `wp/04-mesh` | `specs/mesh.py`, `handlers/mesh.py`, `tests/test_wp04_mesh.py` | `mesh.bmesh_ops`, `mesh.from_data` |
| **WP-05** | `wp/05-material` | `specs/material.py`, `handlers/material.py`, `tests/test_wp05_material.py` | `material.create`, `material.assign`, `material.list` |
| **WP-06** | `wp/06-nodegraph` | `specs/nodegraph.py`, `handlers/nodegraph.py`, `tests/test_wp06_nodegraph.py` | `nodegraph.inspect`, `nodegraph.apply` |
| **WP-07** | `wp/07-modifier` | `specs/modifier.py`, `handlers/modifier.py`, `tests/test_wp07_modifier.py` | `modifier.add`, `modifier.set`, `modifier.remove`, `modifier.apply` |
| **WP-08** | `wp/08-geonodes` | `specs/geonodes.py`, `handlers/geonodes.py`, `tests/test_wp08_geonodes.py` | `geonodes.apply`, `geonodes.inspect` |
| **WP-09** | `wp/09-constraint` | `specs/constraint.py`, `handlers/constraint.py`, `tests/test_wp09_constraint.py` | `constraint.add`, `constraint.set`, `constraint.remove` |
| **WP-10** | `wp/10-camera-light-world` | `specs/camera_light_world.py`, `handlers/camera_light_world.py`, `tests/test_wp10_camera_light_world.py` | `camera.configure`, `light.configure`, `world.configure` |
| **WP-11** | `wp/11-rig` | `specs/rig.py`, `handlers/rig.py`, `tests/test_wp11_rig.py` | `rig.define_controls`, `rig.drive`, `rig.undrive` |
| **WP-12** | `wp/12-anim` | `specs/anim.py`, `handlers/anim.py`, `tests/test_wp12_anim.py` | `anim.keyframe`, `anim.fmodifier`, `anim.pose_eval` |
| **WP-13** | `wp/13-render-core` | `specs/render_core.py`, `handlers/render_core.py`, `tests/test_wp13_render_core.py` | `render.configure`, `render.preview`, `render.frame` |
| **WP-14** | `wp/14-render-batch` | `specs/render_batch.py`, `handlers/render_batch.py`, `tests/test_wp14_render_batch.py` | `render.contact_sheet`, `render.sequence` |
| **WP-15** | `wp/15-oracle` | `specs/oracle.py`, `handlers/oracle.py`, `tests/test_wp15_oracle.py` | `schema.search`, `schema.describe` |
| **WP-16** | `wp/16-escape` | `specs/escape.py`, `handlers/escape.py`, `tests/test_wp16_escape.py` | `rna.get`, `rna.set`, `ops.call`, `script.exec` |
| **WP-17** | `wp/17-supervisor` | `src/blender_agent/supervisor.py`, `tests/test_wp17_supervisor.py` | Named sessions, state files, auto-start on demand, stale cleanup, crash recovery |
| **WP-18** | `wp/18-cli` | `src/blender_agent/cli/__init__.py`, `src/blender_agent/cli/main.py`, `tests/test_wp18_cli.py` | `ba` CLI (`ba <cmd> --json ...`, `--key val`, `ba daemon`, `ba commands`, `ba describe`, `ba mcp`) |
| **WP-19** | `wp/19-mcp` | `src/blender_agent/mcp/__init__.py`, `src/blender_agent/mcp/server.py`, `tests/test_wp19_mcp.py` | Zero-dep stdio MCP server, generated tool schemas, inline `ImageContent` |
| **WP-20** | `wp/20-docs` | `src/blender_agent/docs_gen.py`, `scripts/generate_docs.py`, `docs/AGENT_GUIDE.md`, `README.md`, `tests/test_wp20_docs.py` | `COMMANDS.md` generator, SKILL-style `AGENT_GUIDE.md`, `README.md` quickstart & licensing |

---

## Detailed Specifications & Acceptance Criteria

### WP-01: Snapshots (`/dev/shm` Undo & Branching)
- `snapshot.save`: saves current scene via `bpy.ops.wm.save_as_mainfile(filepath=..., copy=True)` into `state.shm_dir / f"{safe_name}.blend"`. Auto-generates `snap-0001` if `name` omitted. Records metadata in `state.snapshots[name]` including `name`, `path`, `branch`, `parent`, `note`, `created_at`, `bytes`, `summary` (compact object map for fast `snapshot.diff` without loading files!). Updates `state.branches[state.current_branch] = name`, `state.current_snapshot = name`, `state.snapshot_order`.
- `snapshot.restore`: restores by `name`, or `steps: -1` / `name: "-1"` / `name: "undo"` (restores parent or previous in `snapshot_order`). Calls `bpy.ops.wm.open_mainfile(filepath=..., load_ui=False)`. Returns `{name, branch, objects, restore_ms}`.
- `snapshot.list`: returns `{current_branch, current_snapshot, branches, snapshots: [...]}`.
- `snapshot.branch`: `action: "create" | "switch" | "delete"` (default create/switch) on named branch from optional `from_snapshot`; `delete` removes branch ref (or deletes snapshot if `snapshot` param given).
- `snapshot.diff`: compares live scene object summary against `state.snapshots[name]["summary"]`, returning `{snapshot, added, removed, modified: {obj: {field: {before, after}}}}`.
- **Tests:** save/mutate/restore round-trip, undo via `-1`, branch create/switch & diverge, diff detects added/removed/moved objects, missing snapshot returns `NOT_FOUND`.

### WP-02: Scene Inspection & Validation
- `scene.inspect`: returns compact JSON state: `scene_name`, `frame_current`, `frame_start`, `frame_end`, `fps`, `engine`, `resolution`, `samples`, `camera`, `world`, `collections`, `materials`, `objects` (each: `name`, `type`, `location`, `rotation_euler`, `scale`, `parent`, `hide_render`, `modifiers`, `constraints`, `materials`, `custom_props`, optional `world_bbox` when `include_bounds=True`). Optional filters: `type_filter`, `name_prefix`, `limit`.
- `scene.object_inspect`: deep details for one object (`name`, optional `frame`): transform, world matrix, evaluated world bbox (8 corners min/max/center/dimensions via depsgraph), mesh stats (verts/edges/polys/has_uv), custom_props with UI metadata (value/min/max/description), modifiers (name/type/show_viewport/show_render), constraints, materials, drivers (data_path/index/expression/is_simple_expression/is_valid/variables), fcurves (data_path/index/keyframe_count/modifiers).
- `scene.validate`: checks scene health and returns `{ok: bool, error_count, warning_count, issues: [{severity, code, object, message}]}`. Checks: missing active camera (error), non-simple drivers (`is_simple_expression == False`, warning/error), invalid drivers (`is_valid == False`, error), zero-energy lights (warning), empty mesh objects (warning), missing/unpacked image files (warning), render resolution <= 0 or samples <= 0 (error), objects with zero scale axis (warning).
- **Tests:** inspect empty & populated scene (setup via `session.reset` + `bpy` or minimal objects created via `session.open` / direct test helper — note: in isolated WP-02 branch, `object.create` isn't merged yet, so test can create a tiny temp `.blend` with Blender subprocess OR test via `session.open` / unit-test or call `bpy`? Wait: tests run against the live daemon! For isolated branch tests where other commands aren't merged yet, WP tests can create a minimal fixture `.blend` file in `tmp_path` using `blender -b --factory-startup --python-expr "..."` and load it with `client.call("session.open", ...)`! That works cleanly with ZERO dependencies on other WPs!).

### WP-03: Object CRUD & Transforms
- `object.create`: supports `type` in `["cube", "ico_sphere", "uv_sphere", "cylinder", "cone", "torus", "plane", "grid", "monkey", "empty", "camera", "light", "curve", "text", "mesh"]`. Build mesh primitives via `bmesh.ops.create_*` (100% headless-safe, zero `bpy.ops`!) except `monkey` (via `bmesh.ops.create_monkey`). Supports `name`, `location`, `rotation_euler`, `rotation_degrees`, `scale`, `smooth`, `parent`, `collection`, `params` (primitive-specific: `size`, `radius`, `subdivisions`, `segments`, `rings`, `depth`, `vertices`, `edges`, `faces`, `lens`, `light_type`, `energy`, `color`, `text`, `points`).
- `object.transform`: updates `location`, `rotation_euler`, `rotation_degrees`, `scale`, `delta: bool`, `look_at: [x,y,z]` (with `track_axis="-Z"`, `up_axis="Y"`), `apply_transform: bool` (bakes transform into mesh vertices via `mesh.transform(mat)`, zero `bpy.ops`!).
- `object.set`: updates `parent` (null to unparent, optional `keep_transform`), `collection`, `hide_viewport`, `hide_render`, `smooth`, `new_name`, `custom_props` (plain value or `{default, min, max, description}`).
- `object.delete`: deletes single `name` or `names: list[str]`, optional `purge_orphans: bool`.
- `object.duplicate`: duplicates `name` -> `new_name`, `linked: bool` (default False = deep copy data), optional `location` / `offset`.
- `object.join`: joins `sources: list[str]` mesh objects into `target: str` via pure `bmesh` merge in target local space (100% headless-safe!), removes sources by default.
- **Tests:** create every object type, transform + look_at + apply_transform, set parent/custom_props/visibility, duplicate linked & unlinked, join two meshes and verify vertex count, delete + NOT_FOUND.

### WP-04: BMesh Procedural Mesh Operations
- `mesh.bmesh_ops`: runs an ordered list of `ops` on a mesh object using `bmesh` (100% headless-safe!): `subdivide` (cuts, smoothness, fractal), `extrude` (offset, scale, selection), `bevel` (offset, segments, affect), `smooth` (factor, iterations), `triangulate`, `recalc_normals`, `scale_verts` (scale, center, axis_mask), `transform` (translate, rotate_degrees, scale), `noise_displace` (strength, scale, seed, octaves, along_normal — using `mathutils.noise`), `gaussian_deform` (center, radius, offset/delta — smooth Gaussian sculpt bump/jowl!), `merge_by_distance` (distance), `inset` (thickness, depth), `set_smooth_shading` (smooth). Returns updated `{object, verts, edges, faces, bbox}`.
- `mesh.from_data`: creates a new mesh object or replaces geometry on an existing mesh object from explicit `vertices`, `edges`, `faces`, optional `uvs`, `smooth`, `location`.
- **Tests:** `mesh.from_data` creates pyramid/cube, `mesh.bmesh_ops` pipeline (subdivide -> noise_displace -> gaussian_deform -> smooth -> bevel -> recalc_normals) updates geometry and vertex count cleanly, non-mesh raises `INVALID_STATE`.

### WP-05: Materials & Shader Shorthand
- `material.create`: creates or updates (idempotent) a Principled BSDF material with shorthand params (`base_color`, `roughness`, `metallic`, `ior`, `alpha`, `subsurface_weight`, `subsurface_scale`, `coat_weight`, `emission_color`, `emission_strength`, `bump_strength`, `noise_scale`, `noise_detail`, `voronoi_scale`, `clay_preset: bool`) plus optional `assign_to: list[str]`. Uses `compat.enable_nodes`.
- `material.assign`: assigns `material` to `object`, optional `slot_index` (default 0) and optional `face_indices: list[int]` (sets `poly.material_index`).
- `material.list`: lists all materials in `bpy.data.materials` with user count, node count, and assigned objects.
- **Tests:** create material with shorthand + procedural bump/clay preset, assign to mesh & specific faces, update existing material idempotently, list materials, missing material/object errors.

### WP-06: Declarative Node Graphs
- `nodegraph.inspect`: inspects `target_type` in `["material", "world", "node_group", "compositor", "geometry_nodes"]` and `target` name (plus optional `modifier` for `geometry_nodes`). Returns `{nodes: [{name, type, label, location, props, inputs, outputs}], links: [{from_node, from_socket, to_node, to_socket}]}`.
- `nodegraph.apply`: declarative graph spec for any of the 5 target types:
  - `mode: "replace" | "patch"` (default `"replace"`: clears existing nodes and rebuilds cleanly; `"patch"` updates/creates named nodes & links).
  - `nodes`: list of `{id/name, type, label?, location?, props?: {...}, inputs?: {socket_name_or_index: value}}`.
  - `links`: list of `{from: "node.socket" or [node, socket], to: "node.socket" or [node, socket]}` (accepts both string `"Node.Socket"` and explicit `from_node/from_socket/to_node/to_socket` dicts!).
  - Validates node types & socket names against live instantiated sockets and raises `VALIDATION_ERROR` with available socket names on typos!
- **Tests:** build a multi-node clay shader graph (TexCoord -> Noise + Voronoi -> Mix -> Bump -> Principled -> Output), inspect it back, patch a socket value, build a World node graph, verify typo socket gives helpful error listing valid sockets.

### WP-07: Modifiers
- `modifier.add`: adds any Blender modifier (`SUBSURF`, `DISPLACE`, `SOLIDIFY`, `BEVEL`, `MIRROR`, `ARRAY`, `SIMPLE_DEFORM`, `SMOOTH`, `NODES`, etc.) to `object`, sets `props` dict (coercing tuples/enums/object refs like `mirror_object` or `object`), plus convenience `texture` dict for `DISPLACE` (creates `bpy.data.textures.new` of type `CLOUDS`/`VORONOI`/`MARBLE`/`STUCCI`/`WOOD` with `noise_scale`, `noise_depth`, `noise_basis`).
- `modifier.set`: updates modifier `props`, `show_viewport`, `show_render`, and optional `index` (reorders via `modifiers.move(old_idx, new_idx)`).
- `modifier.remove`: removes modifier by name.
- `modifier.apply`: **100% headless-safe apply** via depsgraph evaluated `to_mesh()` — temporarily disables subsequent modifiers (or applies target/all) so the exact evaluated mesh replaces `obj.data`, removes applied modifier(s), and updates vertex count!
- **Tests:** add SUBSURF + DISPLACE with CLOUDS texture, set props & reorder, apply SUBSURF and verify vertex count multiplied, remove modifier, invalid modifier type error.

### WP-08: Geometry Nodes Graphs
- `geonodes.apply`: creates or updates a `NODES` modifier on `object` backed by a `GeometryNodeTree` (`group_name`). Supports:
  - `interface_inputs` / `interface_outputs`: declarative group sockets using Blender 5.x `nt.interface.new_socket(name=..., in_out="INPUT"|"OUTPUT", socket_type=...)` (e.g. `NodeSocketGeometry`, `NodeSocketFloat`, `NodeSocketInt`, `NodeSocketVector`, `NodeSocketColor`, `NodeSocketBool`), with default/min/max.
  - `nodes` and `links` (same clean declarative format as `nodegraph.apply`, automatically handling `NodeGroupInput` / `NodeGroupOutput`).
  - `input_values`: sets modifier socket values by human-readable socket name (resolving Blender's `Socket_2` identifier from `nt.interface.items_tree` automatically!).
- `geonodes.inspect`: dumps modifier name, node group name, interface sockets (with identifiers & current modifier values), nodes, and links.
- **Tests:** attach a Geometry Nodes graph that subdivides & offsets/transforms geometry (e.g. `Group Input -> GeometryNodeSetPosition` with a Float input controlling Z offset -> `Group Output`), inspect it, change `input_values` and verify evaluated depsgraph bbox shifts!

### WP-09: Constraints
- `constraint.add`: adds any object constraint (`TRACK_TO`, `DAMPED_TRACK`, `COPY_LOCATION`, `COPY_ROTATION`, `COPY_SCALE`, `COPY_TRANSFORMS`, `STRETCH_TO`, `LIMIT_LOCATION`, `LIMIT_ROTATION`, `CHILD_OF`, etc.) to `object`, resolves `target` object name -> `bpy.data.objects[target]`, sets `subtarget`, `influence`, and arbitrary `props`.
- `constraint.set`: updates existing constraint `name` on `object` (`target`, `influence`, `mute`, `props`).
- `constraint.remove`: removes constraint by `name`.
- **Tests:** add `TRACK_TO` and `COPY_LOCATION` constraints between two objects, verify evaluated matrix changes when target moves, update influence/mute, remove constraint, missing target returns `NOT_FOUND`.

### WP-10: Cameras, Lights & World
- `camera.configure`: creates or updates a camera object (`name`, optional `create_if_missing`, `set_active`, `location`, `look_at`, `type` PERSP/ORTHO, `lens`, `ortho_scale`, `sensor_width`, `clip_start`, `clip_end`, `shift_x`, `shift_y`, `dof: {enabled, focus_distance, focus_object, aperture_fstop}`).
- `light.configure`: creates or updates a light object (`name`, optional `create_if_missing`, `light_type` POINT/SUN/SPOT/AREA, `location`, `look_at`, `energy`, `color`, `use_shadow`, `shadow_soft_size`, `size`, `size_y`, `shape`, `spot_size_degrees`, `spot_blend`, `angle_degrees`).
- `world.configure`: configures active scene World (`color`, `strength`, optional `hdri_path` with `hdri_rotation_degrees` and `hdri_strength`, `use_ambient_occlusion`).
- **Tests:** configure camera with DOF & look_at, configure AREA & SPOT lights, configure World color & strength, verify properties via `bpy` / saved blend inspection.

### WP-11: Rigging — Custom-Property Controls & Guarded Drivers
- `rig.define_controls`: bulk-creates or updates typed custom properties on an object (e.g. `CTRL_Head`, optional `create_empty_if_missing: true`). Each control spec: `{name, default, min?, max?, soft_min?, soft_max?, description?, subtype?}`. Configures `obj.id_properties_ui(k).update(...)`.
- `rig.drive`: attaches (or replaces) a driver on `object`, `data_path`, optional `index` (-1 for scalar). Supports `expression` and `variables` (`SINGLE_PROP`, `TRANSFORMS`, `LOC_DIFF`, `ROTATION_DIFF`).
  - **CRITICAL GUARD:** Checks `bool(drv.is_simple_expression)` immediately after setting expression & variables. If `False` and `allow_python_expr` is not `True`, **removes the driver** and raises `CommandError(ErrorCode.DRIVER_UNSAFE, ...)` explaining how to rewrite as a simple expression or opt in with `allow_python_expr=True`!
  - Returns `{object, data_path, index, expression, is_simple_expression, is_valid, variables_count}`.
- `rig.undrive`: removes driver(s) on `object` by `data_path` (and optional `index`, or `all: true`).
- **Tests:** define controls with min/max/desc, attach valid simple-expression driver (`jaw_open * -0.45`) and verify `is_simple_expression == True` and changing control updates driven rotation on depsgraph eval, verify unsafe Python expression (e.g. `__import__('os').getpid()` or `[x for x in range(3)][0]`) is rejected with `DRIVER_UNSAFE` and driver is NOT left attached, verify `allow_python_expr=True` allows opt-in, test `rig.undrive`.

### WP-12: Animation — Keyframes (5.x Layered Actions), Stepped-on-2s & Pose Eval
- `anim.keyframe`: supports both single-track (`object`, `data_path`, `index`, `keys: [[frame, value, interp?, easing?], ...]`) AND declarative multi-object `batch: {obj_name: {data_path: [[frame, value, interp?, easing?], ...]}}`.
  - Handles custom property paths (`["jaw_open"]`), vector array paths (`location`, `rotation_euler`, `scale` with scalar + `index` OR 3-element value lists!), and scalar RNA paths.
  - Uses `compat.get_object_fcurves` for **Blender 5.x layered action channelbags**!
  - Supports `interpolation` default (`BEZIER`, `LINEAR`, `CONSTANT`) and `stepped_on_2s: bool` / `frame_step: number` shorthand (adds a `STEPPED` F-modifier with `frame_step=2, frame_offset=1`!).
- `anim.fmodifier`: adds, lists, or clears F-curve modifiers (`STEPPED`, `NOISE`, `CYCLES`, `LIMITS`, `GENERATOR`) on an object's fcurves (filtered by optional `data_path` and `index`).
- `anim.pose_eval`: sets scene to `frame` (restoring previous frame unless `keep_frame=True`), evaluates depsgraph, and returns evaluated world `location`, `rotation_euler`, `scale`, `world_bbox`, and `custom_props` for `objects` (or all objects if omitted).
- **Tests:** keyframe custom property and transform on Blender 5.3 layered actions, test `CONSTANT` interpolation and `stepped_on_2s=True` (verify odd/even frames hold via `anim.pose_eval`!), test `anim.fmodifier` (`NOISE`, `STEPPED`, `clear`), test batch keyframing.

### WP-13: Core Rendering — Configure, Preview & Single Frame
- `render.configure`: sets `engine` (`BLENDER_EEVEE` / `CYCLES`), `width`, `height`, `percentage`, `samples`, `fps`, `frame_start`, `frame_end`, `frame_step`, `file_format` (`PNG`/`JPEG`/`OPEN_EXR`), `color_mode`, `film_transparent`, `view_transform` (`AgX`/`Standard`/`Filmic`), `look`, `exposure`, `gamma`, `use_shadows`.
- `render.preview`: fast warm EEVEE preview! Temporarily overrides resolution (default `320x180` or caller-provided `width`/`height`, `percentage=100`), `samples` (default `4`), `engine="BLENDER_EEVEE"`, `file_format="PNG"`, renders `frame` (default current) to `out` (or auto temp path in `state.shm_dir`), **restores original scene render settings in `finally`**, and returns `{path, frame, width, height, bytes, render_ms, stats}` using `compat.compute_image_stats`. Spec has `returns_image=True`.
- `render.frame`: renders a single frame using scene settings (with optional per-call overrides that restore cleanly), returns `{path, frame, width, height, bytes, render_ms, stats}`.
- **Tests (GPU-light: 160x90 / 320x180, 2-4 samples):** configure AgX + resolution, render preview of a lit cube/sphere and verify PNG exists, exact dimensions, `is_blank == False`, scene resolution preserved after preview override, render single frame, missing camera returns `INVALID_STATE`.

### WP-14: Batch Rendering — Contact Sheet & Chunked Frame-Range Sequence
- `render.contact_sheet`: renders `frames: list[int]` OR `count: int` evenly sampled across `frame_start..frame_end` in the **same warm daemon** at lightweight tile resolution (default `tile_width=320, tile_height=180, samples=4`), loads each frame via `bpy.data.images` + `numpy`, tiles them into a `cols x rows` grid with a dark border and crisp 5x7 bitmap pixel-font label (`F001`, `F012`, ...) stamped on the top-left of every tile, writes the composite PNG via `bpy.data.images.new(...)` (ZERO PIL dependency inside Blender!), restores scene render settings, and returns `{path, width, height, cols, rows, frames, frame_ms, total_ms, bytes}`. Spec has `returns_image=True`.
- `render.sequence`: renders a frame range `frame_start..frame_end` (with `step`) to `out_dir` (`frame_####.png`) with **chunking** (`chunk_size`, `workers`):
  - When `workers == 1` (default): renders chunk-by-chunk in the warm daemon, reporting per-chunk timings.
  - When `workers > 1`: saves a temp `.blend` snapshot to `state.shm_dir`, fans out parallel `blender -b <snap.blend> -s <c_start> -e <c_end> -j <step> -a` worker subprocesses across chunks, cleans up temp snapshot, verifies all expected frame files exist.
  - Optional `encode_mp4: str` runs `ffmpeg` if available to encode the rendered frames into an H.264 MP4!
  - Returns `{out_dir, frames_rendered, frame_files, chunks: [{start, end, ms}], total_ms, video_path}`.
- **Tests (GPU-light: 160x90, 2 samples, 4 frames):** render 4-frame contact sheet and verify PNG dimensions (`2x2` grid) & non-blank pixels; render 4-frame sequence with `chunk_size=2, workers=1` and `chunk_size=2, workers=2` and verify all 4 PNGs exist.

### WP-15: RNA & Node-Socket Search Oracle
- `schema.search`: searches a lazy-built cached index (`state.schema_cache`, built once in ~185 ms on first query) covering:
  - All RNA structs (`bpy.types`)
  - All `bpy.ops` operators (tagged with `headless_safe: bool` from `op.poll()`)
  - All instantiable Shader, Geometry, Compositor, and Function node types + their dynamically extracted input/output socket names!
  - Params: `query: str`, `category: "all" | "struct" | "operator" | "shader_node" | "geometry_node" | "compositor_node" | "function_node" | "modifier" | "constraint"`, `headless_only: bool`, `limit: int` (default 20, max 100).
  - Returns ranked compact matches `{query, total_matches, index_build_ms, items: [{kind, id, name, description, headless_safe?, sockets_preview?}]}`.
- `schema.describe`: returns exact typed schema for one item (`kind` auto-detected or explicit, `id`), including full properties (type, subtype, readonly, animatable, min/max, enum values), operator params + `headless_safe`, or dynamically instantiated node input/output sockets (name, identifier, type, default_value).
- **Tests:** search for `"Principled"` finds `ShaderNodeBsdfPrincipled`, describe it and verify `"Base Color"` and `"Roughness"` sockets are present; search for `"Displace"` finds `DisplaceModifier`; search operators with `headless_only=True` vs `False`; describe a `GeometryNode*` and verify sockets.

### WP-16: Escape Hatches (`rna.get`, `rna.set`, `ops.call`, `script.exec`)
- `rna.get`: resolves dot/bracket path rooted at `bpy.data` or `bpy.context.scene` (e.g. `scene.render.fps`, `objects["Cube"].location`, `materials["Mat"].roughness`) — safe parser (no `eval`!), returns JSON-serialized value via `compat.serialize_value`.
- `rna.set`: resolves target RNA path and sets value, validating readonly/type/enum and returning previous + new serialized value.
- `ops.call`: invokes `bpy.ops.<cat>.<op>` with optional `args: dict` and optional `context_override: {active_object?, selected_objects?, mode?}` (via `bpy.context.temp_override`). Runs pre-flight `op.poll()` and returns clear `INVALID_STATE` error if `poll()` is `False`.
- `script.exec`: executes audited Python snippet inside Blender with `bpy`, `bmesh`, `mathutils`, `math`, `params` in globals; captures `stdout` and `stderr`; collects JSON-serializable `result` variable set by the script; returns `{stdout, stderr, result, exec_ms}`.
- **Tests:** `rna.get` / `rna.set` on `scene.render.fps` and `scene.frame_end`, readonly property raises error; `ops.call` on headless-safe op succeeds & UI-only op (e.g. `ed.undo`) fails cleanly with `INVALID_STATE`; `script.exec` creates a mesh, prints stdout, returns structured `result`.

### WP-17: Supervisor, Named Sessions, Auto-Start & Crash Recovery
- Upgrades `src/blender_agent/supervisor.py` while preserving 100% backward compatibility with `DaemonSupervisor(session_id, socket_path, blender_bin, token, log_file, boot_timeout)` and `find_blender_binary`.
- Adds persistent session registry under `$XDG_RUNTIME_DIR/blender-agent/sessions/<session_id>.json` (fallback `/tmp/blender-agent-<uid>/sessions/<session_id>.json`) storing `{session_id, pid, socket_path, token, blender_bin, started_at, log_file}` with `0600` permissions.
- Adds high-level session helpers:
  - `SessionManager(runtime_dir=None, blender_bin=None)`:
    - `ensure_running(session_id="default") -> BlenderClient`: reconnects to live daemon if healthy (pings it), cleans up stale state/socket if dead, or starts a new detached daemon process (`start_new_session=True`) so CLI invocations share a persistent warm daemon!
    - `status(session_id="default") -> dict`
    - `stop(session_id="default") -> bool`
    - `restart(session_id="default") -> BlenderClient`
    - `list_sessions() -> list[dict]`
    - `call_with_recovery(session_id, cmd, params)`: detects daemon crash (EOF/ConnectionError), respawns worker, restores last known snapshot if `last_snapshot_path` was tracked, and returns structured crash recovery info or raises clear error.
- **Tests:** detached auto-start persists across two separate `BlenderClient` calls, `status` reports running PID, `stop` kills cleanly and removes state/socket, stale state file auto-cleaned on `ensure_running`, forced `SIGKILL` crash triggers respawn cleanly! Always clean up all spawned daemons in `finally`.

### WP-18: Client CLI (`ba`)
- Implements `src/blender_agent/cli/main.py` (entry point `ba = blender_agent.cli.main:main`).
- Subcommands & flags:
  - `ba [--session NAME] [--socket PATH] [--token TOKEN] [--pretty] <command> [--json '{...}' | --param value ...]`: parses params from `--json` (or `--json -` for stdin) and/or `--key value` CLI flags coerced using `CommandSpec.params_schema` types (int/float/bool/JSON array/object/string)! Auto-starts daemon on demand via `SessionManager` (or falls back gracefully if `DaemonSupervisor` used with explicit `--socket`).
  - `ba commands [--category CAT] [--json]`: lists all commands from `SPEC_REGISTRY`.
  - `ba describe <command> [--json]`: prints full generated help, params schema, result schema, and examples from `SPEC_REGISTRY`.
  - `ba daemon start|stop|status|restart|list [--session NAME]`: manages persistent background daemon sessions.
  - `ba mcp [--session NAME]`: launches the MCP stdio server (`blender_agent.mcp.server.run_mcp_stdio`).
- Prints clean JSON to stdout, structured error JSON to stderr with non-zero exit code (2 for usage/validation, 1 for RPC/runtime error).
- **Tests:** invoke `ba` via `main([...])` and subprocess (`uv run ba ...`), test `commands`, `describe`, `session.ping`, `--json`, typed `--width 320 --samples 4` flags, `daemon start/status/stop` on an isolated `--session` and `XDG_RUNTIME_DIR` tmp dir, verify zero daemons left behind.

### WP-19: MCP Stdio Server
- Implements `src/blender_agent/mcp/server.py` (zero third-party dependencies, pure Python stdlib JSON-RPC 2.0 over stdin/stdout!).
- Supports MCP protocol methods:
  - `initialize` (protocolVersion `"2024-11-05"`, serverInfo `{"name": "blender-agent", "version": "0.1.0"}`, capabilities `{"tools": {}}`)
  - `notifications/initialized` (no response)
  - `ping`
  - `tools/list` (generates MCP Tool objects for EVERY command in `SPEC_REGISTRY`: `name = spec.mcp_tool_name()`, `description = f"{spec.summary}\n\n{spec.description}"`, `inputSchema = spec.params_schema`)
  - `tools/call` (maps `mcp_tool_name` -> `spec.name`, ensures daemon is running, calls command, returns `content: [{"type": "text", "text": json.dumps(result)}]`; **AND** when `spec.returns_image` is True and `result.get("path")` points to an existing PNG file, appends `{"type": "image", "data": base64_png, "mimeType": "image/png"}`! Returns `isError: true` with structured error JSON on `BlenderRPCError` without crashing the server!)
- Cleanly stops auto-started daemon on EOF if it owns it (configurable `keep_daemon_alive=False` default for clean tests/shutdown, or persistent when reusing an existing session).
- **Tests:** drive `MCPServer` directly over in-memory StringIO/pipes AND via real subprocess, test `initialize`, `tools/list` schema validity, `tools/call` for `session_ping` and `session_reset`, test `isError: true` on bad params, test inline base64 `ImageContent` attachment on a mocked/fake PNG result!

### WP-20: Docs Generator, Agent Guide & README
- `src/blender_agent/docs_gen.py` + `scripts/generate_docs.py`: generates `docs/COMMANDS.md` deterministically from `SPEC_REGISTRY` — table of contents by category, per-command anchor, summary, description, mutating/read-only badge, formatted parameters table (name, type, required, description), JSON example, and result fields. Supports `--check` mode (exits non-zero if `docs/COMMANDS.md` is out of date).
- `docs/AGENT_GUIDE.md`: concise, high-signal SKILL-style guide teaching AI agents how to drive `blender-agent` effectively: the observe-act loop (`scene.inspect` -> mutate -> `render.preview` -> inspect), `/dev/shm` snapshots as undo & branching, contact sheets for animation review, custom-property controls + simple-expression driver guards, Blender 5.x stepped-on-2s animation, and falling back to `schema.search` / `schema.describe` + `rna.set` / `ops.call` / `script.exec`.
- `README.md`: crisp quickstart (install with `uv`, `ba` CLI examples, MCP server config snippet, architecture summary, licensing boundary MIT vs GPL-3.0, links to `docs/ARCHITECTURE.md`, `docs/PROTOCOL.md`, `docs/COMMANDS.md`, `docs/AGENT_GUIDE.md`, `docs/RESEARCH.md`).
- **Tests:** verify `generate_commands_markdown()` covers every command in `SPEC_REGISTRY`, verify `scripts/generate_docs.py` runs cleanly and `--check` passes, verify `docs/AGENT_GUIDE.md` and `README.md` exist and contain key sections.
---

## Dispatch Ready: Pre-Created Worktrees & Contracts

All 20 git worktrees are already created on `linux` at `~/workspace/ba-wp01` .. `~/workspace/ba-wp20` on branches `wp/01-snapshot` .. `wp/20-docs`.

### Shared `SessionManager` Contract (WP-17 implements; WP-18 & WP-19 consume)

```python
class SessionManager:
    def __init__(self, runtime_dir: str | Path | None = None, blender_bin: str | None = None) -> None: ...
    def ensure_running(self, session_id: str = "default") -> BlenderClient: ...
    def start(self, session_id: str = "default", force_restart: bool = False) -> dict[str, Any]: ...
    def status(self, session_id: str = "default") -> dict[str, Any]: ...
    def stop(self, session_id: str = "default") -> bool: ...
    def restart(self, session_id: str = "default") -> dict[str, Any]: ...
    def list_sessions(self) -> list[dict[str, Any]]: ...
    def call(self, session_id: str, cmd: str, params: dict[str, Any] | None = None, recover: bool = True) -> dict[str, Any]: ...
```

WP-18 and WP-19 should import `SessionManager` from `blender_agent.supervisor` when available and fall back gracefully to `DaemonSupervisor` while running on their isolated branch before WP-17 merges.

### Isolated Branch Test Fixture Pattern

Because each worker branch only has `session.*` plus its own commands until integration, tests that need pre-existing objects/cameras/lights can create a tiny fixture `.blend` file in `tmp_path` and open it in the warm daemon:

```python
import subprocess
from pathlib import Path
from blender_agent.supervisor import find_blender_binary

def make_fixture_blend(tmp_path: Path, py_body: str, name: str = "fixture.blend") -> Path:
    out = tmp_path / name
    code = f"import bpy\nbpy.ops.wm.read_factory_settings(use_empty=True)\n{py_body}\nbpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    subprocess.run([find_blender_binary(), "-b", "--factory-startup", "--python-expr", code], check=True, capture_output=True)
    return out
```

Then load it in the test via `client.call("session.open", {"path": str(blend_path)})`.

### Worker Verification Command

```bash
uv sync --extra dev --python 3.13 && uv run pytest tests/test_skeleton.py tests/test_wpXX_*.py -v
```
