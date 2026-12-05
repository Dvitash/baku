#!/usr/bin/env python3
"""Reproducible latency and warm-vs-cold EEVEE benchmark for blender-agent (MIT)."""

from __future__ import annotations

import json
import os
import statistics
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

from blender_agent.supervisor import DaemonSupervisor, find_blender_binary


def _ms(t0: float) -> float:
    return round((time.perf_counter() - t0) * 1000.0, 2)


def main() -> int:
    tmp = Path(tempfile.mkdtemp(prefix="ba-bench-"))
    sock = str(tmp / "bench.sock")
    sup = DaemonSupervisor(
        session_id=f"bench-{uuid.uuid4().hex[:8]}",
        socket_path=sock,
        log_file=str(tmp / "bench.log"),
    )
    results: dict[str, object] = {}
    try:
        client = sup.start()
        results["daemon_boot_ms"] = sup.boot_ms

        # 1. Ping latency (median of 20)
        ping_times = []
        for _ in range(20):
            t0 = time.perf_counter()
            ping = client.call("session.ping")
            ping_times.append((time.perf_counter() - t0) * 1000.0)
        results["blender_version"] = ping["blender_version"]
        results["ping_median_ms"] = round(statistics.median(ping_times), 3)

        # 2. Scene reset & typed scene-building commands
        cmd_times: dict[str, float] = {}
        t0 = time.perf_counter()
        client.call("session.reset", {"width": 1920, "height": 1080, "samples": 16, "fps": 24})
        cmd_times["session.reset"] = _ms(t0)

        t0 = time.perf_counter()
        client.call("object.create", {"name": "Head", "type": "ico_sphere", "location": [0, 0, 1], "smooth": True, "params": {"subdivisions": 3}})
        cmd_times["object.create"] = _ms(t0)

        t0 = time.perf_counter()
        client.call("mesh.bmesh_ops", {"object": "Head", "ops": [{"op": "noise_displace", "strength": 0.1, "scale": 2.2, "seed": 42}, {"op": "smooth", "factor": 0.4, "iterations": 2}]})
        cmd_times["mesh.bmesh_ops"] = _ms(t0)

        t0 = time.perf_counter()
        client.call("modifier.add", {"object": "Head", "type": "SUBSURF", "name": "Sub", "props": {"levels": 1, "render_levels": 1}})
        cmd_times["modifier.add"] = _ms(t0)

        t0 = time.perf_counter()
        client.call("material.create", {"name": "Clay", "base_color": [0.76, 0.38, 0.25, 1.0], "clay_preset": True, "assign_to": ["Head"]})
        cmd_times["material.create"] = _ms(t0)

        t0 = time.perf_counter()
        client.call("rig.define_controls", {"object": "CTRL_Head", "create_empty_if_missing": True, "controls": [{"name": "tilt", "default": 0.0, "min": -1.0, "max": 1.0}]})
        cmd_times["rig.define_controls"] = _ms(t0)

        t0 = time.perf_counter()
        client.call("rig.drive", {"object": "Head", "data_path": "rotation_euler", "index": 2, "expression": "tilt * 0.5", "variables": [{"name": "tilt", "type": "SINGLE_PROP", "target": "CTRL_Head", "data_path": '["tilt"]'}]})
        cmd_times["rig.drive"] = _ms(t0)

        t0 = time.perf_counter()
        client.call("anim.keyframe", {"object": "CTRL_Head", "data_path": '["tilt"]', "keys": [[1, -0.5], [12, 0.5], [24, -0.5]], "stepped_on_2s": True})
        cmd_times["anim.keyframe"] = _ms(t0)

        client.call("camera.configure", {"name": "Cam", "location": [0, -4.2, 1.3], "look_at": [0, 0, 1.0], "lens": 50.0})
        client.call("light.configure", {"name": "Key", "light_type": "AREA", "location": [3, -3, 4], "energy": 600, "size": 2.5, "look_at": [0, 0, 1]})
        client.call("light.configure", {"name": "Rim", "light_type": "AREA", "location": [-3, 3, 2.5], "energy": 350, "size": 2.0, "look_at": [0, 0, 1]})
        client.call("world.configure", {"color": [0.04, 0.04, 0.06], "strength": 0.5})

        t0 = time.perf_counter()
        client.call("scene.inspect")
        cmd_times["scene.inspect"] = _ms(t0)

        t0 = time.perf_counter()
        client.call("scene.validate")
        cmd_times["scene.validate"] = _ms(t0)

        # 3. RNA/Node oracle cold vs cached
        t0 = time.perf_counter()
        s1 = client.call("schema.search", {"query": "Principled"})
        cmd_times["schema.search_cold"] = _ms(t0)
        t0 = time.perf_counter()
        s2 = client.call("schema.search", {"query": "SetPosition", "category": "geometry_node"})
        cmd_times["schema.search_cached"] = _ms(t0)
        results["oracle_index_build_ms"] = s1["index_build_ms"]
        results["oracle_cached"] = s2["index_cached"]

        # 4. Snapshots
        t0 = time.perf_counter()
        client.call("snapshot.save", {"name": "s1"})
        cmd_times["snapshot.save_1st"] = _ms(t0)
        t0 = time.perf_counter()
        client.call("snapshot.save", {"name": "s2"})
        cmd_times["snapshot.save_warm"] = _ms(t0)
        t0 = time.perf_counter()
        client.call("snapshot.restore", {"name": "s1"})
        cmd_times["snapshot.restore"] = _ms(t0)
        results["command_ms"] = cmd_times

        # Save .blend for cold blender -b comparison
        blend_path = tmp / "bench_scene.blend"
        client.call("session.save", {"path": str(blend_path), "copy": True})

        # 5. Warm EEVEE 540p preview (8 spp): 1st compile + 3 warm steady-state
        p_cold = client.call("render.preview", {"out": str(tmp / "p_cold.png"), "width": 960, "height": 540, "samples": 8, "frame": 1})
        p_warm = []
        for idx, frame in enumerate((5, 9, 13)):
            r = client.call("render.preview", {"out": str(tmp / f"p_w{idx}.png"), "width": 960, "height": 540, "samples": 8, "frame": frame})
            p_warm.append(r["render_ms"])

        # Post-snapshot.restore render warmth check
        t0 = time.perf_counter()
        client.call("snapshot.restore", {"name": "s1"})
        restore_warm_ms = _ms(t0)
        p_post = client.call("render.preview", {"out": str(tmp / "p_post.png"), "width": 960, "height": 540, "samples": 8, "frame": 5})

        # 6. Warm EEVEE 1080p (16 spp): steady-state median of 3
        f_warm = []
        for idx, frame in enumerate((1, 5, 9)):
            r = client.call("render.frame", {"out": str(tmp / f"f_w{idx}.png"), "width": 1920, "height": 1080, "samples": 16, "frame": frame})
            f_warm.append(r["render_ms"])

        # 7. GPU info after warm render
        ping_after = client.call("session.ping")
        results["gpu_backend"] = ping_after["gpu_backend"]
        results["gpu_renderer"] = ping_after["gpu_renderer"]
        client.close()
    finally:
        sup.stop()

    # 8. Cold blender -b comparison (median of 2 for 1080p 16 spp & 540p 8 spp)
    blender_bin = find_blender_binary()
    cold_1080 = []
    for idx in range(2):
        out_pat = str(tmp / f"cold1080_{idx}_####")
        t0 = time.perf_counter()
        subprocess.run([blender_bin, "-b", str(blend_path), "-o", out_pat, "-f", "5"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        cold_1080.append(_ms(t0))

    cold_540 = []
    for idx in range(2):
        out_pat = str(tmp / f"cold540_{idx}_####")
        t0 = time.perf_counter()
        subprocess.run(
            [
                blender_bin, "-b", str(blend_path),
                "--python-expr", "import bpy; s=bpy.context.scene; s.render.resolution_x=960; s.render.resolution_y=540; s.eevee.taa_render_samples=8",
                "-o", out_pat, "-f", "5",
            ],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        cold_540.append(_ms(t0))

    warm_540_med = round(statistics.median(p_warm), 2)
    warm_1080_med = round(statistics.median(f_warm), 2)
    cold_540_med = round(statistics.median(cold_540), 2)
    cold_1080_med = round(statistics.median(cold_1080), 2)

    results["render"] = {
        "warm_540p_1st_compile_ms": p_cold["render_ms"],
        "warm_540p_steady_ms": p_warm,
        "warm_540p_median_ms": warm_540_med,
        "cold_540p_ms": cold_540,
        "cold_540p_median_ms": cold_540_med,
        "speedup_540p": round(cold_540_med / max(warm_540_med, 0.1), 2),
        "restore_then_540p_restore_ms": restore_warm_ms,
        "restore_then_540p_render_ms": p_post["render_ms"],
        "warm_1080p_steady_ms": f_warm,
        "warm_1080p_median_ms": warm_1080_med,
        "cold_1080p_ms": cold_1080,
        "cold_1080p_median_ms": cold_1080_med,
        "speedup_1080p": round(cold_1080_med / max(warm_1080_med, 0.1), 2),
    }

    for p in tmp.iterdir():
        try:
            p.unlink()
        except OSError:
            pass
    try:
        tmp.rmdir()
    except OSError:
        pass

    print(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
