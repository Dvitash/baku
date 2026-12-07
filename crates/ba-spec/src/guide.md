blender-agent: what to use when

ba drives a warm Blender 5.3 per session (one daemon, one scene, started by the first call).
Every command is reachable three ways with the same names, parameters, results and errors:
the CLI (`ba render.frame --frame 12`), MCP tools (dots become _: render_frame) and, inside
scripts, `await ba.render.frame({frame: 12})`.

Which layer
  Build and edit in a script with bpy (bpy.data, bpy.context, bpy.ops; D and C are bpy.data and
  bpy.context), on Blender's thread:
  D.meshes.new, D.objects.new, C.scene.collection.objects.link, ob.location = [0, 0, 1],
  ob.modifiers.new, tree.nodes.new / tree.links.new, ob.keyframe_insert, and
  coll.foreach_get / foreach_set with typed arrays for bulk data (vertices, weights).
  ob.keyframe_insert recalculates the curve's handles on every key, so a long curve costs
  quadratic time (as in bpy): key long curves in bulk instead.
    ob.animation_data_create(); ob.animation_data.action = D.actions.new('a');  // if it has none
    const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'location', {index: 2});
    fc.keyframe_points.add(n);
    fc.keyframe_points.foreach_set('co', co);   // 2n floats: frame, value per key
    fc.update();                                // handles recalculated once, at the end
  Written handle_left / handle_right survive update only with the handle types FREE.
  Ask and produce with ba commands, which see the script's edits: inspect, validate,
  framing and occlusion, overlaps, renders, contact sheets, snapshots, sessions, files.
  Python is not available inside scripts.

One call per step: scripts
  ba script build.js [--params '{...}'] [--module-paths a:b] runs a JavaScript file in the
  daemon (MCP and the socket: script.run {path} runs the file, {code} the source, exactly one
  of them; path needs no shell, so a program with quotes or $' stays intact). Imports: './lib/x.js'
  (relative to the importing file) or 'pkg/x.js' under the module paths, read-only.
  fs.read / fs.write / fs.list / fs.exists work on text files under root (and read the
  module paths). ba.describe(name) and ba.search(words) look commands up from inside.
  A run is atomic: when it fails the scene is rolled back (atomic: false keeps the changes).
  await ba.step('name', fn, inputs?) checkpoints the scene after fn: a later run skips
  unchanged steps and resumes at the first edited or failed one. Make scene changes inside
  steps, and take D/C handles inside them (a skipped step restores the scene).
  The result is a digest: summary, your return value (8 KiB unless full_result: true),
  changed objects and materials, problems (top issues with their fix), files (image and
  video paths) and first_error; detail: true adds per-call logs.
  Return counts, names and paths, not whole results.
  images: true also returns the run's renders as PNG data in images, so one call can
  render and look. A run that sets a value an existing F-curve or driver overrides fails
  (details.overridden): key the channel instead of writing it.

Results
  Commands with a compact form return it by default: unset fields, defaults and long
  listings are left out, and a more field names what was omitted and the exact call that
  returns it (detail: true gives the full result; calls from scripts default to detail).

The loop (stills, product shots, turntables, animation alike)
  open    session.open {path} or session.reset {width, height, fps}
  build   script.run with D and C, in ba.step blocks
  check   the run's problems, scene.validate (issues carry a fix), scene.object_inspect
          (one object, or many objects at many frames), camera.project (framing,
          cropping, occlusion; without objects: everything in frame), scene.overlaps,
          object.drop to rest objects on surfaces, camera.fit to frame them
  look    render.contact_sheet: one labelled image of whatever the scene has (its shots,
          cameras, sampled frames or a still; or the frames you name, or existing images),
          with per-tile luma in cells (labels: one per tile, gutter: the pixels between
          them); render.frame with preset workbench / eevee_fast / eevee_full for one fast
          frame. Both fit 1536x1300 unless you pass a size, which is used exactly.
  render  render.frame (preset scene) for a still, render.sequence {out_dir} for a range
  save    session.save {path}
  snapshot.save before a risky edit outside scripts; snapshot.diff shows what changed,
  snapshot.restore goes back.

Physics
  bake.physics {kind: AUTO|RIGIDBODY|CLOTH|PARTICLE|FLUID|GEONODES, objects?, frame_start,
  frame_end, frame_step=1, overwrite=true} bakes the simulation over the range and leaves the
  scene frame where it was; the rigid-body world is one cache shared by its bodies, baked once
  (the baked row lists them in objects). to_keyframes: true (RIGIDBODY) instead writes LINEAR
  location/rotation keys on every sampled frame for the ACTIVE bodies and removes those bodies;
  PASSIVE bodies keep their own animation. bake.clear frees caches.
  A simulation only advances over consecutive frames, so bake before inspecting or rendering.

Key commands
{signatures}
Errors and exit codes
  An error is {code, message, fix_hint, retryable, params?, details?}. details.fix, when
  derivable, is the corrected call {cmd, params} or the accepted values {param, accepted}:
  apply it instead of re-reading docs. Retry unchanged only when retryable. Unambiguous
  strings ("true", "320") are read as the schema's type. A script error is at most three
  lines: file:line:col (and step), message, hint. Exit codes: 0 ok, 1 failure, 2 usage,
  3 not found, 5 state, 6 check failed (result ok: false, as scene.validate with errors).
  ba describe --errors lists every code.

Long work, sessions, GPU
  Any command except job.* takes background: true (and job_name) and returns a job_id;
  job.wait blocks until it ends (never sleep or poll). The job holds its session: use
  another one (ba --session NAME, MCP ba_session_use) meanwhile. Sessions use the GPU when
  the machine has one (config gpu auto; BLENDER_AGENT_GPU=1/0 forces it); GPU-free sessions
  render Cycles on the CPU and refuse EEVEE and Workbench, and session.info says why.
  Renders wait for a GPU slot themselves. Stop sessions you started: ba daemon stop
  --session NAME; an unused one shuts itself down (config idle_shutdown_secs) and
  ba daemon status/list report idle_seconds and gpu per session.

Scripts versus bpy (same spelling otherwise: coll['name'], coll[0], ob['prop'], bpy.ops.x.y(...))
  bpy                          here
  coll['missing'] KeyError     undefined
  coll['keys'] (object named)  collection members win (keys, get, find, new, length, ...): for names
                               that may clash or come from data, use coll.get(name)
  ob['k'] = 2.0 (FLOAT)        2 is INT for a new property (one number type); an existing FLOAT stays FLOAT
  del ob['k']                  ob['k'] = null
  ob.typo = v AttributeError   makes an ID property, unless it is near a property name (refused)
  ob.location (Vector)         ob.location writes through; .toArray() copies
  bpy.ops.x.y(k=v) {'FINISHED'} bpy.ops.x.y({k: v}, override) gives ['FINISHED']; Python ones refused
  temp_override(...)           the override object of the operator call: {active_object: ob, ...}
  Image.save, library load     refused: save and render with ba commands
  me.from_pydata(v, [], f)     ba.mesh.from_data, or bulk.mesh_upload for typed arrays:
                               from_pydata is bpy's own Python, not an RNA function
  sc.render.use_border, and      yours to reset: Blender keeps a render border for the
  sc.render.use_crop_to_border   session's life, so every later render of that session stays
                                 cropped (ba itself never sets one)
  A text that looks like JSON stays a string.

Find more
  ba search <words> (exact name first, then ranked; nearest names when nothing matches),
  ba describe <command> (signature, units, defaults, an example; --full for everything),
  ba commands (the groups below; --full for every summary).
{commands}Config keys (config.get / config.set): {config_keys}
