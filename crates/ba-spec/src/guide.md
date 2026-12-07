blender-agent (ba): reference

Model
  One warm Blender 5.3 per session: one daemon, one scene, started by the first call.
  Same names, parameters, results and errors on three surfaces:
    CLI     ba render.frame --frame 12
    MCP     render_frame (dots become _)
    script  await ba.render.frame({frame: 12})

Which layer
  build, edit: bpy inside a script, on Blender's thread. D and C are bpy.data and
    bpy.context: D.meshes.new, D.objects.new, C.scene.collection.objects.link,
    ob.location = [0, 0, 1], ob.modifiers.new, tree.nodes.new / tree.links.new,
    ob.keyframe_insert, coll.foreach_get / coll.foreach_set with typed arrays for bulk
    data (vertices, weights).
  ask, produce: ba commands, which see the script's edits. Inspect, validate, framing and
    occlusion, overlaps, renders, contact sheets, snapshots, sessions, files.
  not available: Python inside scripts.

Bulk keying (ob.keyframe_insert recalculates the curve's handles on every key)
  ob.animation_data_create(); ob.animation_data.action = D.actions.new('a');  // if it has none
  const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'location', {index: 2});
  fc.keyframe_points.add(n);
  fc.keyframe_points.foreach_set('co', co);   // 2n floats: frame, value per key
  fc.update();                                // handles recalculated once, at the end
  Written handle_left / handle_right survive update only with the handle types FREE.
  Slots: fcurve_ensure_for_datablock makes the action's slot and binds it
  (animation_data.action_slot). Assigning an action that already has slots binds none, so set
  animation_data.action_slot = act.slots[0] yourself (action_suitable_slots lists the candidates);
  a slot keeps the name of the object it was made on, which is history, not a binding.
  Keys come out BEZIER, and CONSTANT on boolean channels; set keyframe_points[i].interpolation
  for anything else.
  Hiding over time: key hide_render (what renders obey) or hide_viewport, not scale.

Scripts
  run: ba script build.js [--params '{...}'] [--module-paths a:b]; script.run
    {code | path, params} from MCP and from scripts.
  imports: './lib/x.js' relative to the importing file, or 'pkg/x.js' under the module
    paths; read-only.
  files: fs.read / fs.write / fs.list / fs.exists, on text files under root (the module
    paths are readable).
  lookup: ba.describe(name), ba.search(words).
  atomic: a failed run rolls the scene back; atomic: false keeps the changes.
  steps: await ba.step('name', fn, inputs?) checkpoints the scene after fn; a later run
    skips unchanged steps and resumes at the first edited or failed one. Make scene
    changes inside steps, and take D and C handles inside them.
  result: a digest. summary, your return value (8 KiB unless full_result: true), changed
    objects and materials, problems (top issues with their fix), files (image and video
    paths; images are never attached), first_error; detail: true adds per-call logs.
    Return counts, names and paths, not whole results.

Results
  Compact by default: unset fields, defaults and long listings are left out, and 'more'
  names what was omitted and the exact call that returns it. detail: true gives the full
  result; calls from scripts default to detail: true.

The loop (stills, product shots, turntables, animation alike)
  open    session.open {path}, or session.reset {width, height, fps}
  build   script.run with D and C, in ba.step blocks
  check   the run's problems; scene.validate (issues carry a fix); scene.object_inspect
          (one object, or many objects at many frames); camera.project (framing, cropping,
          occlusion; without objects: everything in frame); scene.overlaps; object.drop to
          rest objects on surfaces; camera.fit to frame them
  look    render.contact_sheet: one labelled image of whatever the scene has (its shots,
          cameras, sampled frames or a still; or the frames you name, or existing images),
          with per-tile luma in cells. render.frame with preset workbench, eevee_fast or
          eevee_full for one fast frame
  render  render.frame with preset scene for a still; render.sequence {out_dir} for a range
  save    session.save {path}
  undo    snapshot.save before a risky edit outside scripts; snapshot.diff shows what
          changed, snapshot.restore goes back

Assets and libraries (data from another .blend)
  D.libraries.load(path) lists what a library offers: data-block names per bpy.data
  collection, plus its assets with description, author, catalog and tags. It reads the file's
  index, never opens it as a scene (asset.library outside a script).
  D.libraries.load(path, {<collection>: [names], link, override, relative, assets_only,
  reuse_local}) appends, or with link links, those data-blocks with their dependencies: a
  rigged character keeps its action, drivers, constraints, modifiers, vertex groups, materials
  and custom properties. It returns them keyed the same way, under their final names (Blender
  suffixes a name that is taken), and a name the library has not got is an error. As in bpy
  nothing is instantiated, so link what you got or it is in the file but not in the scene:
    const got = D.libraries.load(LIB, {collections: ['Hero']});
    C.scene.collection.children.link(got.collections[0]);
  Linked data is read-only. {link: true, override: true} also creates a fully editable library
  override of each data-block's hierarchy, puts it in the scene collection and returns the
  overrides, so the rig poses while the library stays the reference. For data linked earlier:
  id.override_hierarchy_create(C.scene, C.view_layer, null, true) — without that last argument
  every property of the override stays read-only, and an uninstantiated linked ID gives null.
  Marking is RNA: id.asset_mark(); id.asset_data.description = '...', .author, .tags.new('x').
  A catalog goes on one asset at a time, by path, in the file being authored (save it first,
  since catalogs live in blender_assets.cats.txt beside it):
    D.libraries.catalog(D.collections.get('ada'), 'cast/ada');
  which creates that catalog if the file has not got it, marks the data-block as an asset if it
  is not one, sets its catalog_id, and returns {id, path, simple_name, created}. The same path
  twice is one catalog; lines already in the file are kept as they are.
  D.libraries.catalog(id) with no path reads that asset's catalog back (null when it has none),
  and D.libraries.load(path).catalogs lists a library's catalogs. ba owns that file
  (asset.catalog): Blender's own catalog operator needs an asset browser.
  asset.export writes glTF/USD/FBX/OBJ/STL/Alembic for other tools; it is the only way out of ba.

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
Errors
  shape: {code, message, fix_hint, retryable, params?, details?}.
  details.fix: the corrected call {cmd, params}, or the accepted values {param, accepted};
    apply it instead of re-reading docs.
  retry: unchanged only when retryable.
  coercion: an unambiguous string ("true", "320") is read as the schema's type.
  in scripts: at most three lines. file:line:col (and step), message, hint.
  exit codes: {exit_codes}.
  every code: ba describe --errors.

Long work, sessions, GPU
  background: every command except job.* takes background: true (and job_name) and returns
    a job_id; job.wait blocks until it ends. Never sleep or poll.
  session: a job holds its session; use another one meanwhile (ba --session NAME, MCP
    ba_session_use).
  gpu: a session uses the GPU when the machine has one (config gpu auto;
    BLENDER_AGENT_GPU=1/0 forces it). A GPU-free session renders Cycles on the CPU and
    refuses EEVEE and Workbench; session.info says why.
  slots: renders wait for a GPU slot themselves.
  stop: ba daemon stop --session NAME, for the sessions you started. An unused session
    shuts itself down (config idle_shutdown_secs); ba daemon status and ba daemon list
    report idle_seconds and gpu per session.

Blender 5.3 itself (the same from bpy)
  sockets: by name, never by index. 5.x renamed them (Subsurface Weight, Specular IOR Level,
    Emission Color, Emission Strength, which defaults to 0), and type-polymorphic nodes repeat a
    name, where the identifier picks one: a Mix node's A_Color / B_Color / Result_Color /
    Factor_Float.
  matrix_world: stale after writing location, rotation or scale until C.view_layer.update().
  EEVEE refraction (glass, water): needs the material's use_raytrace_refraction and
    C.scene.eevee.use_raytracing both on; with either off the surface renders black.
  drivers: rig.drive checks the expression (at most 255 bytes, compiles, and a simple expression,
    because Python auto-execution is off, so a Python one never evaluates). From the binding,
    animation_data.drivers.new makes an AVERAGE driver that ignores its expression until
    driver.type = 'SCRIPTED'.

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
  Image.save                   refused: save and render with ba commands
  A text that looks like JSON stays a string.
  Python syntax with no JS spelling:
  with libraries.load(...)     JS has no with: D.libraries.load(path, {collections: [...], link,
                               override}) does it in one call and returns what it loaded

Find more
  ba search <words>: exact name first, then ranked; nearest names when nothing matches.
  ba describe <command>: signature, units, defaults, an example; --full for everything.
  ba commands: the groups below; --full for every summary.
{commands}Config keys (config.get / config.set): {config_keys}
