// The shot review loop of code-mode-shots.js through the harness shell instead of MCP tools:
// ba runs one command per tools.shell call with its params as one JSON line on a quoted
// heredoc (nothing in them is shell-expanded), and ba batch runs many in one call.
async function ba(cmd, params = {}) {
  const r = await tools.shell({ command: `ba ${cmd} --json - <<'BA_JSON'\n${JSON.stringify(params)}\nBA_JSON` })
  if (r.outputPath) throw new Error(`${cmd}: output truncated; ask for less (limit, compact, one object)`)
  const reply = JSON.parse(r.output.trim().split("\n").pop())
  if (r.exitCode !== 0) throw Object.assign(new Error(), reply.error, { message: `${reply.error.code}: ${reply.error.message} Fix: ${reply.error.fix_hint}` })
  return reply
}
async function baBatch(calls) {
  const lines = calls.map(([cmd, params]) => JSON.stringify({ cmd, params })).join("\n")
  const r = await tools.shell({ command: `ba batch --stop-on-error <<'BA_JSON'\n${lines}\nBA_JSON` })
  if (r.outputPath) throw new Error("batch output truncated; ask for less")
  const replies = r.output.trim().split("\n").map((line) => JSON.parse(line))
  const failed = replies.find((reply) => reply.ok === false && reply.error)
  if (failed) throw Object.assign(new Error(), failed.error, { message: `${failed.id} ${failed.error.code}: ${failed.error.message} Fix: ${failed.error.fix_hint}` })
  return replies.slice(0, -1).map((reply) => reply.result)
}

const subject = ["Hero"]
await baBatch([
  ["session.reset", {}],
  ["render.configure", { engine: "CYCLES", samples: 4, width: 320, height: 180, frame_start: 1, frame_end: 24 }],
  ["object.create", { type: "plane", name: "Ground", params: { size: 20 } }],
  ["object.create", { type: "cube", name: "Hero", location: [0, 0, 1] }],
  ["object.create", { type: "light", name: "Sun", params: { light_type: "SUN", energy: 3 }, rotation_degrees: [40, 0, 30] }],
  ["anim.keyframe", { object: "Hero", data_path: "location", keys: [[1, [0, 0, 1]], [24, [3, 0, 1]]] }],
  ["camera.configure", { name: "CamWide", location: [0, -12, 4], look_at: [1.5, 0, 1] }],
  // CamClose starts too close: the cube leaves its frame as it moves.
  ["camera.configure", { name: "CamClose", location: [0, -4, 1.5], look_at: [0, 0, 1], lens: 70 }],
  ["marker.add", { name: "sh010", frame: 1, camera: "CamWide" }],
  ["marker.add", { name: "sh020", frame: 13, camera: "CamClose" }],
])

const py = await ba("python.exec", { code: "import tempfile\nresult = tempfile.mkdtemp(prefix='ba-shots-')" })
const outDir = py.result
const health = { no_material: py.health.no_material ?? null, invalid_drivers: py.health.invalid_drivers ?? null }

const { shots } = await ba("marker.shots", {})
const framing = []
for (const shot of shots) {
  const check = async () => {
    const frames = [shot.frame_start, shot.frame_end]
    const projected = await baBatch(frames.map((frame) => ["camera.project", { camera: shot.camera, objects: subject, frame }]))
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

const sheet = await ba("render.contact_sheet", { shots: true, per_shot: 2, preview_mode: "scene", tile_width: 160, tile_height: 90, path: outDir + "/shots.png" })
const job = await ba("render.sequence", { out_dir: outDir + "/seq", frame_start: 1, frame_end: 24, frame_step: 4, background: true })
const done = await ba("job.wait", { job_id: job.job_id, timeout_ms: 300000 })

return {
  health,
  shots: shots.map((s) => `${s.name} ${s.camera} ${s.frame_start}-${s.frame_end}`),
  framing,
  contact_sheet: { path: sheet.path, tiles_rendered: sheet.cache.tiles_rendered, tiles_reused: sheet.cache.tiles_reused },
  sequence: { state: done.state, frames: done.result?.frames_rendered, out_dir: done.result?.out_dir },
}
