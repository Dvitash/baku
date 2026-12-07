// Shot review loop: build a two-shot scene, check every shot's framing at its first
// and last frame, fix the failing ones with camera.fit, review the shots on one
// contact sheet and render the sequence as a background job.
const subject = ["Hero"]
await tools.ba.session_reset({})
await tools.ba.render_configure({ engine: "CYCLES", samples: 4, width: 320, height: 180, frame_start: 1, frame_end: 24 })
await tools.ba.object_create({ type: "plane", name: "Ground", params: { size: 20 } })
await tools.ba.object_create({ type: "cube", name: "Hero", location: [0, 0, 1] })
await tools.ba.object_create({ type: "light", name: "Sun", params: { light_type: "SUN", energy: 3 }, rotation_degrees: [40, 0, 30] })
// Keys go through the bpy binding in a script: add the points, write them in bulk, update once.
await tools.ba.script_run({ code: "const ob = D.objects.get('Hero')\nob.animation_data_create()\nob.animation_data.action = D.actions.new('HeroMove')\nconst fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'location', {index: 0})\nfc.keyframe_points.add(2)\nfc.keyframe_points.foreach_set('co', new Float32Array([1, 0, 24, 3]))\nfc.update()\nreturn fc.keyframe_points.length" })
await tools.ba.camera_configure({ name: "CamWide", location: [0, -12, 4], look_at: [1.5, 0, 1] })
// CamClose starts too close: the cube leaves its frame as it moves.
await tools.ba.camera_configure({ name: "CamClose", location: [0, -4, 1.5], look_at: [0, 0, 1], lens: 70 })
await tools.ba.marker_add({ name: "sh010", frame: 1, camera: "CamWide" })
await tools.ba.marker_add({ name: "sh020", frame: 13, camera: "CamClose" })

// scene.validate reports the scene's facts; render commands create the output dir.
const outDir = "/tmp/ba-shots-" + Date.now()
const issues = (await tools.ba.scene_validate({})).issues ?? []
const named = (code) => issues.filter((i) => i.code === code).map((i) => i.object)
const health = { no_material: { items: named("no_material") }, invalid_drivers: { items: named("invalid_driver") } }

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

const sheet = await tools.ba.render_contact_sheet({ shots: true, per_shot: 2, preset: "scene", tile_width: 160, tile_height: 90, path: outDir + "/shots.png" })
const job = await tools.ba.render_sequence({ out_dir: outDir + "/seq", frame_start: 1, frame_end: 24, frame_step: 4, background: true })
const done = await tools.ba.job_wait({ job_id: job.job_id, timeout_ms: 300000 })

return {
  health,
  shots: shots.map((s) => `${s.name} ${s.camera} ${s.frame_start}-${s.frame_end}`),
  framing,
  contact_sheet: { path: sheet.path, tiles_rendered: sheet.cache.tiles_rendered, tiles_reused: sheet.cache.tiles_reused },
  sequence: { state: done.state, frames: done.result?.frames_rendered, out_dir: done.result?.out_dir },
}
