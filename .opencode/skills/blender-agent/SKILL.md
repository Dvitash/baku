---
name: blender-agent
description: Drive Blender through blender-agent (ba) for any production - stills, product shots, turntables, animation: open and read a .blend, append or link assets from library .blends, make many edits in one script.run with bpy-identical JavaScript, render frames and a contact sheet to look at the picture, render a clip, and save. Use whenever work goes through the ba CLI, its MCP tools or script.run.
---

# blender-agent

`ba guide` is the reference: layers, scripts, results, errors, sessions, GPU and where JavaScript
differs from bpy. `ba describe <command>` and `ba search <words>` look commands up. This skill is
the order the work goes in.

## Rules

- One session holds one warm Blender and one scene. Name it (`ba --session NAME`) and stop it when
  you are done (`ba daemon stop --session NAME`).
- Read the scene on open. That is the only read you owe.
- After your own successful edits, do not re-read the scene: an edit that returned no error left
  the scene as you set it, and `script.run` names what changed.
- Look at renders to judge the picture, never to confirm an edit landed.
- Many edits go in one `script.run`, not one command per edit.
- An error carries the fix (`details.fix`, `fix_hint`). Apply it instead of guessing again.

## 1. Open and read

```sh
ba --session s1 session.open --path scene.blend     # or session.reset for an empty scene
ba --session s1 scene.inspect                       # the structural read: what is in the file
```

Then `scene.object_inspect` for one object in depth (world matrix, bounds, custom properties,
drivers, F-curves), `marker.shots` for the shots camera-bound markers define.

## 2. Append or link from a library .blend

```js
const held = D.libraries.load('lib.blend');   // names per bpy.data collection, .catalogs, .assets
const got = D.libraries.load('lib.blend', {collections: ['Hero']});  // editable copies, with
C.scene.collection.children.link(got.collections[0]);                // dependencies; nothing is
                                                                     // instantiated for you
// or, to keep the library as the reference and still pose the rig:
const over = D.libraries.load('lib.blend', {collections: ['Hero'], link: true, override: true});
// linked plus a fully editable override, already in the scene; over.shadowed names what it shadows
```

Loaded data is in the file, not in a scene, until something links it. Always name what to load
(`collections`, `objects`, `materials`, ... ): options alone list the file and load nothing. Not
`bpy.ops.wm.append`: it returns FINISHED for a name that does not exist, appends nothing, and never
reports the final names.

## 3. Edit in one script

```js
// build.js: ba script build.js   (MCP and scripts: script.run {path | code, params})
await ba.step('stage', async () => {
  await ba.render.configure({ width: 1920, height: 1080, samples: 64, frame_start: 1, frame_end: 48 });
  await ba.camera.configure({ name: 'Cam', location: [0, -7, 2], look_at: [0, 0, 1], lens: 50,
    create_if_missing: true, set_active: true });
  await ba.light.configure({ name: 'Key', light_type: 'AREA', energy: 400, size: 3,
    location: [3, -3, 4], look_at: [0, 0, 1], create_if_missing: true });
});
return await ba.step('spin', () => {
  const ob = D.objects.get('Cam');                  // D and C are bpy.data and bpy.context
  ob.animation_data_create();
  ob.animation_data.action = D.actions.new('CamSpin');
  const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'location', { index: 0 });
  const n = 48;
  fc.keyframe_points.add(n);                        // bulk: add, foreach_set, one update
  const co = new Float32Array(2 * n);               // 2n floats: frame, value per key
  for (let i = 0; i < n; i++) { co[2 * i] = i + 1; co[2 * i + 1] = Math.sin(i / 6) * 2; }
  fc.keyframe_points.foreach_set('co', co);
  fc.update();
  return { keys: n };
});
```

A run is atomic: a failure rolls the scene back. `ba.step` checkpoints, so a later run skips
unchanged steps. Return counts, names and paths, not whole results. A value an animation overrides
fails the run instead of looking applied.

## 4. Look

```sh
ba script build.js --images true                     # the run's own renders come back as PNG data
ba --session s1 render.contact_sheet --count 8 --path sheet.png   # one labelled grid + cells.json
ba --session s1 render.frame --frame 12 --preset eevee_full --path hero.png
```

Without `frames`/`count`/`shots` the sheet shows whatever the scene has (shots, cameras, sampled
frames or the still) and `source` says which; `gutter` is the pixels between tiles. `render.frame`
and `render.contact_sheet` fit a default look inside 1536x1300, and explicit `width`/`height` is
honoured as a deliberate override. `preset scene` is the final look.

## 5. Render out

```sh
ba --session s1 render.sequence --frame_start 1 --frame_end 48 --out_dir frames --encode_mp4 clip.mp4
```

`encode_mp4` is a file name inside `out_dir`. For a still, `render.frame --preset scene`. Long work
takes `--background true` and a `job.wait`; never sleep or poll.

## 6. Save, and publish assets

```sh
ba --session s1 session.save --path scene.blend
```

`.blend` is `session.save`; `asset.export` writes the exchange formats it cannot (glTF/GLB, USD,
Alembic, OBJ, STL, FBX).

Catalogs live in a file beside the .blend, so marking assets needs a saved path first: build,
`session.save`, mark, `session.save` again.

```js
// after the first session.save
const cat = D.libraries.catalog(D.collections.get('ada'), 'cast/ada');
// -> {id, path, simple_name, created}: creates the catalog (nested paths included) if missing,
//    marks the datablock as an asset if it is not one, and sets its catalog.
const now = D.libraries.catalog(D.collections.get('ada'));   // read back, or null if unmarked
```

## Not settled yet

`scene.inspect`'s structural read in step 1 is being rebuilt (nested collections, objects by role,
rigs with their control ranges, materials, actions with ranges and users, cameras, markers, frame
range, output settings, and an indicator of whether the file changed since you last read it). Check
`ba describe scene.inspect` before relying on its shape; the drill-down stays `scene.object_inspect`.

