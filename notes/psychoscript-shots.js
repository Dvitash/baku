// Shot review loop (script.run port of docs/examples/code-mode-shots.js): build a
// two-shot scene, check every shot's framing at its first and last frame, fix the
// failing ones with camera.fit, review the shots on one contact sheet and render the
// sequence. Runs in the daemon: each ba call is in-process.
const subject = ["Hero"]
await ba.session.reset({})
await ba.render.configure({ engine: "CYCLES", samples: 4, width: 320, height: 180, frame_start: 1, frame_end: 24 })
await ba.object.create({ type: "plane", name: "Ground", params: { size: 20 } })
await ba.object.create({ type: "cube", name: "Hero", location: [0, 0, 1] })
await ba.object.create({ type: "light", name: "Sun", params: { light_type: "SUN", energy: 3 }, rotation_degrees: [40, 0, 30] })
// Keys go through bpy: add the points, write them in bulk, update the curve once.
const hero = D.objects.get("Hero")
hero.animation_data_create()
hero.animation_data.action = D.actions.new("HeroMove")
const fc = hero.animation_data.action.fcurve_ensure_for_datablock(hero, "location", { index: 0 })
fc.keyframe_points.add(2)
fc.keyframe_points.foreach_set("co", new Float32Array([1, 0, 24, 3]))
fc.update()
await ba.camera.configure({ name: "CamWide", location: [0, -12, 4], look_at: [1.5, 0, 1] })
// CamClose starts too close: the cube leaves its frame as it moves.
await ba.camera.configure({ name: "CamClose", location: [0, -4, 1.5], look_at: [0, 0, 1], lens: 70 })
await ba.marker.add({ name: "sh010", frame: 1, camera: "CamWide" })
await ba.marker.add({ name: "sh020", frame: 13, camera: "CamClose" })

const py = await ba.python.exec({ code: "import tempfile\nresult = tempfile.mkdtemp(prefix='ba-shots-')" })
const outDir = py.result
const health = { no_material: py.health.no_material ?? null, invalid_drivers: py.health.invalid_drivers ?? null }

const { shots } = await ba.marker.shots({})
const framing = []
for (const shot of shots) {
  const check = async () => {
    const rows = []
    for (const frame of [shot.frame_start, shot.frame_end]) {
      const p = await ba.camera.project({ camera: shot.camera, objects: subject, frame })
      const row = p.objects[0]
      rows.push({ frame, in_frame: row.in_frame, cropped: row.cropped, visible_fraction: row.visible_fraction })
    }
    return rows
  }
  const before = await check()
  const failing = before.filter((row) => !row.in_frame || row.cropped.length > 0)
  let fit = null
  if (failing.length > 0) {
    const args = { camera: shot.camera, objects: subject, frame_start: shot.frame_start, frame_end: shot.frame_end, frame_step: Math.max(1, shot.frame_end - shot.frame_start), fill: 0.5, apply: true }
    try {
      fit = await ba.camera.fit(args)
    } catch (e) {
      // Errors carry code, retryable, fix_hint and details as fields.
      if (!e.retryable) throw e
      fit = await ba.camera.fit(args)
    }
  }
  framing.push({ shot: shot.name, camera: shot.camera, before, fixed: fit?.applied ?? false, after: fit ? await check() : before })
}

const sheet = await ba.render.contact_sheet({ shots: true, per_shot: 2, preview_mode: "scene", tile_width: 160, tile_height: 90, path: outDir + "/shots.png" })
// In a script the render runs inline; job.* stay outside (the script holds the session).
const seq = await ba.render.sequence({ out_dir: outDir + "/seq", frame_start: 1, frame_end: 24, frame_step: 4 })

return {
  health,
  shots: shots.map((s) => `${s.name} ${s.camera} ${s.frame_start}-${s.frame_end}`),
  framing,
  contact_sheet: { path: sheet.path, tiles_rendered: sheet.cache.tiles_rendered, tiles_reused: sheet.cache.tiles_reused },
  sequence: { frames: seq.frames_rendered, out_dir: seq.out_dir },
}
