import json, os, socket, subprocess, sys, time, statistics
from pathlib import Path

BLENDER = os.path.expanduser("~/opt/blender/blender")
WORK = Path(os.path.expanduser("~/work/blender-agent"))
SOCK = "/tmp/blender_agent_proto.sock"
OUT = WORK / "bench_out"
OUT.mkdir(exist_ok=True)
SNAP = "/dev/shm/blender_agent_snap.blend"

class Client:
    def __init__(self, sock_path):
        self.s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.s.connect(sock_path)
        self.r = self.s.makefile("r", encoding="utf-8")
        self.w = self.s.makefile("w", encoding="utf-8")
        self.seq = 0

    def call(self, cmd, params=None):
        self.seq += 1
        t0 = time.perf_counter()
        self.w.write(json.dumps({"id": self.seq, "cmd": cmd, "params": params or {}}) + "\n")
        self.w.flush()
        line = self.r.readline()
        wall_ms = (time.perf_counter() - t0) * 1000.0
        resp = json.loads(line)
        resp["wall_ms"] = round(wall_ms, 3)
        if not resp.get("ok"):
            raise RuntimeError(f"Command {cmd} failed: {resp}")
        return resp

    def close(self):
        self.s.close()

results = {}

# --- PART A: Warm Daemon ---
t_boot0 = time.perf_counter()
proc = subprocess.Popen(
    [BLENDER, "-b", "--factory-startup", "-P", str(WORK / "daemon.py"), "--", "--socket", SOCK],
    stdout=subprocess.PIPE,
    stderr=subprocess.STDOUT,
    text=True,
)
while True:
    line = proc.stdout.readline()
    if not line:
        raise RuntimeError("Daemon exited prematurely")
    if line.startswith("READY"):
        break
boot_ms = (time.perf_counter() - t_boot0) * 1000.0
results["daemon_boot_ms"] = round(boot_ms, 2)

cli = Client(SOCK)
try:
    timings = {}
    def run(label, cmd, params=None):
        r = cli.call(cmd, params)
        timings[label] = {"server_ms": r["ms"], "wall_ms": r["wall_ms"], "result": r["result"]}
        return r["result"]

    ping_res = run("ping", "ping")
    results["gpu_info"] = ping_res
    run("scene.reset", "scene.reset", {"width": 1920, "height": 1080, "pct": 100, "samples": 16})
    run("create.plane", "object.create", {"type": "plane", "name": "Floor", "size": 12.0, "location": [0, 0, -1.0]})
    run("create.hero", "object.create", {"type": "ico_sphere", "name": "Hero", "subdivisions": 3, "radius": 0.8, "location": [0, 0, 0.2], "smooth": True})
    run("mod.displace", "modifier.add", {"object": "Hero", "name": "Lumps", "type": "DISPLACE", "noise_texture": True, "noise_scale": 0.45, "props": {"strength": 0.25}})
    run("mod.subsurf", "modifier.add", {"object": "Hero", "name": "Sub", "type": "SUBSURF", "props": {"levels": 1, "render_levels": 2}})
    run("mat.clay", "material.create_procedural", {"name": "ClayMat", "color": [0.78, 0.42, 0.30, 1.0], "roughness": 0.6, "sss": 0.15, "bump": 0.25, "assign_to": ["Hero"]})
    run("mat.floor", "material.create_procedural", {"name": "FloorMat", "color": [0.22, 0.24, 0.28, 1.0], "roughness": 0.8, "bump": 0.08, "assign_to": ["Floor"]})
    run("create.ctrl", "object.create", {"type": "empty", "name": "CTRL_Hero", "location": [0, 0, 2.0]})
    run("set.ctrl_props", "object.set", {"name": "CTRL_Hero", "custom_props": {"squash": {"default": 0.0, "min": -0.5, "max": 0.5, "desc": "Squash and stretch"}, "bounce": {"default": 0.0, "min": 0.0, "max": 2.0, "desc": "Vertical jump"}}})
    run("driver.scale_z", "driver.add", {"object": "Hero", "data_path": "scale", "index": 2, "expression": "1.0 - squash", "vars": [{"name": "squash", "target": "CTRL_Hero", "data_path": '["squash"]'}]})
    run("driver.loc_z", "driver.add", {"object": "Hero", "data_path": "location", "index": 2, "expression": "0.2 + bounce", "vars": [{"name": "bounce", "target": "CTRL_Hero", "data_path": '["bounce"]'}]})
    run("keyframe.squash", "animation.keyframe", {"object": "CTRL_Hero", "data_path": '["squash"]', "keys": [[1, 0.0, "BEZIER"], [10, 0.35, "BEZIER"], [20, -0.25, "BEZIER"], [30, 0.0, "BEZIER"]], "stepped": 2})
    run("keyframe.bounce", "animation.keyframe", {"object": "CTRL_Hero", "data_path": '["bounce"]', "keys": [[1, 0.0, "BEZIER"], [10, 0.0, "BEZIER"], [20, 1.1, "BEZIER"], [30, 0.0, "BEZIER"]], "stepped": 2})
    run("create.key_light", "object.create", {"type": "light", "name": "KeyLight", "light_type": "AREA", "energy": 350.0, "color": [1.0, 0.92, 0.82], "size": 3.0, "location": [3.0, -3.0, 4.0]})
    run("aim.key_light", "object.set", {"name": "KeyLight", "look_at": [0, 0, 0.2]})
    run("create.rim_light", "object.create", {"type": "light", "name": "RimLight", "light_type": "AREA", "energy": 200.0, "color": [0.75, 0.88, 1.0], "size": 2.0, "location": [-3.0, 2.5, 3.0]})
    run("aim.rim_light", "object.set", {"name": "RimLight", "look_at": [0, 0, 0.2]})
    run("create.cam", "object.create", {"type": "camera", "name": "Cam", "lens": 55.0, "location": [0.0, -4.5, 1.4], "active": True})
    run("aim.cam", "object.set", {"name": "Cam", "look_at": [0, 0, 0.4]})
    run("scene.info", "scene.info")
    run("snapshot.save_shm", "snapshot.save", {"path": SNAP})
    # Also save persistent blend for cold-load benchmark
    blend_disk = str(OUT / "bench_scene.blend")
    run("snapshot.save_disk", "snapshot.save", {"path": blend_disk})
    run("snapshot.restore_shm", "snapshot.restore", {"path": SNAP})

    # Warm Render #1 (cold GPU shader compile in warm daemon) - 1080p 16 samples
    r1 = run("render_1080p_first_cold_shader", "render.frame", {"frame": 1, "pct": 100, "samples": 16, "out": str(OUT / "warm_1080_f01.png")})

    # Warm Renders #2..#6 (steady-state warm shaders, different frames) - 1080p 16 samples
    warm_1080_ms = []
    for f in [5, 10, 15, 20, 25]:
        r = cli.call("render.frame", {"frame": f, "pct": 100, "samples": 16, "out": str(OUT / f"warm_1080_f{f:02d}.png")})
        warm_1080_ms.append(r["wall_ms"])

    # Warm Preview Renders (540p, 8 samples — interactive look-dev loop)
    warm_540_ms = []
    for f in [1, 10, 20, 25, 30]:
        r = cli.call("render.frame", {"frame": f, "pct": 50, "samples": 8, "out": str(OUT / f"warm_540_f{f:02d}.png")})
        warm_540_ms.append(r["wall_ms"])

    # Edit material + re-render in warm process (shader recompile check)
    run("mat.edit_hero", "material.create_procedural", {"name": "ClayMat", "color": [0.25, 0.65, 0.45, 1.0], "roughness": 0.4, "sss": 0.2, "bump": 0.35, "assign_to": ["Hero"]})
    r_edit = run("render_1080p_after_mat_edit", "render.frame", {"frame": 20, "pct": 100, "samples": 16, "out": str(OUT / "warm_1080_edited.png")})

    # Ping latency stats (20 pings)
    pings = [cli.call("ping")["wall_ms"] for _ in range(20)]
    results["ping_median_ms"] = round(statistics.median(pings), 3)
    results["command_timings"] = {k: {"server_ms": v["server_ms"], "wall_ms": v["wall_ms"]} for k, v in timings.items()}
    results["warm_1080p_first_ms"] = timings["render_1080p_first_cold_shader"]["wall_ms"]
    results["warm_1080p_steady_ms"] = warm_1080_ms
    results["warm_1080p_steady_median_ms"] = round(statistics.median(warm_1080_ms), 2)
    results["warm_540p_steady_ms"] = warm_540_ms
    results["warm_540p_steady_median_ms"] = round(statistics.median(warm_540_ms), 2)
    results["warm_1080p_after_mat_edit_ms"] = timings["render_1080p_after_mat_edit"]["wall_ms"]
    results["snapshot_shm_bytes"] = timings["snapshot.save_shm"]["result"]["bytes"]
    results["first_png_bytes"] = r1["bytes"]

    results["gpu_info_after_render"] = cli.call("ping")["result"]
    cli.call("shutdown")
finally:
    cli.close()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()

# --- PART B: Cold blender -b per render (loading saved .blend) ---
cold_1080_load_ms = []
for i in range(3):
    out_p = str(OUT / f"cold_load_1080_{i}.png")
    t0 = time.perf_counter()
    subprocess.run(
        [BLENDER, "-b", "--factory-startup", str(OUT / "bench_scene.blend"), "-o", str(OUT / f"cold_load_1080_{i}_####"), "-f", "20"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True
    )
    cold_1080_load_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))

cold_540_load_ms = []
for i in range(3):
    t0 = time.perf_counter()
    subprocess.run(
        [BLENDER, "-b", "--factory-startup", str(OUT / "bench_scene.blend"), "--python-expr",
         f"import bpy; s=bpy.context.scene; s.render.resolution_percentage=50; s.eevee.taa_render_samples=8; s.frame_set(20); s.render.filepath='{OUT}/cold_load_540_{i}.png'; bpy.ops.render.render(write_still=True)"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True
    )
    cold_540_load_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))

results["cold_load_1080p_ms"] = cold_1080_load_ms
results["cold_load_1080p_median_ms"] = round(statistics.median(cold_1080_load_ms), 2)
results["cold_load_540p_ms"] = cold_540_load_ms
results["cold_load_540p_median_ms"] = round(statistics.median(cold_540_load_ms), 2)
results["speedup_1080p_warm_vs_cold"] = round(results["cold_load_1080p_median_ms"] / results["warm_1080p_steady_median_ms"], 2)
results["speedup_540p_warm_vs_cold"] = round(results["cold_load_540p_median_ms"] / results["warm_540p_steady_median_ms"], 2)

if os.path.exists(SNAP):
    os.unlink(SNAP)

(WORK / "bench_results.json").write_text(json.dumps(results, indent=2))
print("BENCH_RESULTS_START")
print(json.dumps(results, indent=2))
print("BENCH_RESULTS_END")
