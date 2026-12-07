// The shot review loop of code-mode-shots.js through the harness shell instead of MCP tools:
// ba runs one command per tools.shell call with its params as one JSON line on a quoted
// heredoc (nothing in them is shell-expanded), and baMany runs many in one ba script call.
async function ba(cmd, params = {}) {
  const r = await tools.shell({ command: `ba ${cmd} --json - <<'BA_JSON'\n${JSON.stringify(params)}\nBA_JSON` })
  if (r.outputPath) throw new Error(`${cmd}: output truncated; ask for less (limit, compact, one object)`)
  const reply = JSON.parse(r.output.trim().split("\n").pop())
  if (r.exitCode !== 0) throw Object.assign(new Error(), reply.error, { message: `${reply.error.code}: ${reply.error.message} Fix: ${reply.error.fix_hint}` })
  return reply
}
async function baMany(calls) {
  const rows = calls.map(([cmd, params]) => `rows.push(await ba.${cmd}(${JSON.stringify(params)}))`).join("\n")
  const code = `const rows = []\n${rows}\nreturn rows`
  const r = await tools.shell({ command: `ba script - --max_result_bytes 1000000 <<'BA_JS'\n${code}\nBA_JS` })
  if (r.outputPath) throw new Error("script output truncated; ask for less")
  const reply = JSON.parse(r.output.trim().split("\n").pop())
  if (r.exitCode !== 0) throw Object.assign(new Error(), reply.error, { message: `${reply.error.code}: ${reply.error.message} Fix: ${reply.error.fix_hint}` })
  return reply.result
}

const subject = ["Hero"]
await baMany([
  ["session.reset", {}],
  ["render.configure", { engine: "CYCLES", samples: 4, width: 320, height: 180, frame_start: 1, frame_end: 24 }],
  ["object.create", { type: "plane", name: "Ground", params: { size: 20 } }],
  ["object.create", { type: "cube", name: "Hero", location: [0, 0, 1] }],
  ["object.create", { type: "light", name: "Sun", params: { light_type: "SUN", energy: 3 }, rotation_degrees: [40, 0, 30] }],
  ["camera.configure", { name: "CamWide", location: [0, -12, 4], look_at: [1.5, 0, 1] }],
  // CamClose starts too close: the cube leaves its frame as it moves.
  ["camera.configure", { name: "CamClose", location: [0, -4, 1.5], look_at: [0, 0, 1], lens: 70 }],
  ["marker.add", { name: "sh010", frame: 1, camera: "CamWide" }],
  ["marker.add", { name: "sh020", frame: 13, camera: "CamClose" }],
])

// Keys go through the bpy binding in a script of its own (a script cannot nest script.run):
// add the points, write them in bulk, update once.
await ba("script.run", { code: "const ob = D.objects.get('Hero')\nob.animation_data_create()\nob.animation_data.action = D.actions.new('HeroMove')\nconst fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'location', {index: 0})\nfc.keyframe_points.add(2)\nfc.keyframe_points.foreach_set('co', new Float32Array([1, 0, 24, 3]))\nfc.update()\nreturn fc.keyframe_points.length" })
const outDir = (await tools.shell({ command: "mktemp -d /tmp/ba-shots-XXXXXX" })).output.trim()
const issues = (await ba("scene.validate", {})).issues ?? []
const named = (code) => issues.filter((i) => i.code === code).map((i) => i.object)
const health = { no_material: { items: named("no_material") }, invalid_drivers: { items: named("invalid_driver") } }

const { shots } = await ba("marker.shots", {})
const framing = []
for (const shot of shots) {
  const check = async () => {
    const frames = [shot.frame_start, shot.frame_end]
    const projected = await baMany(frames.map((frame) => ["camera.project", { camera: shot.camera, objects: subject, frame }]))
    return projected.map((p, i) => {
      const row = p.objects[0]
      return { frame: frames[i], in_frame: row.in_frame, cropped: row.cropped, visible_fraction: row.visible_fraction }
    })
  }
  const before = await check()
  const failing = before.filter((row) => !row.in_frame || row.cropped.length > 0)
  let fit = null
  if (failing.length > 0) {
    const params = { camera: shot.camera, objects: subject, frame_start: shot.frame_start, frame_end: shot.frame_end, frame_step: Math.max(1, shot.frame_end - shot.frame_start), fill: 0.5, apply: true }
    try {
      fit = await ba("camera.fit", params)
    } catch (e) {
      if (!e.retryable) throw e
      fit = await ba("camera.fit", params)
    }
  }
  framing.push({ shot: shot.name, camera: shot.camera, before, fixed: fit?.applied ?? false, after: fit ? await check() : before })
}

const sheet = await ba("render.contact_sheet", { shots: true, per_shot: 2, preset: "scene", tile_width: 160, tile_height: 90, path: outDir + "/shots.png" })
const job = await ba("render.sequence", { out_dir: outDir + "/seq", frame_start: 1, frame_end: 24, frame_step: 4, background: true })
const done = await ba("job.wait", { job_id: job.job_id, timeout_ms: 300000 })

return {
  health,
  shots: shots.map((s) => `${s.name} ${s.camera} ${s.frame_start}-${s.frame_end}`),
  framing,
  contact_sheet: { path: sheet.path, tiles_rendered: sheet.cache.tiles_rendered, tiles_reused: sheet.cache.tiles_reused },
  sequence: { state: done.state, frames: done.result?.frames_rendered, out_dir: done.result?.out_dir },
}
