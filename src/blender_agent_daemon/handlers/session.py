"""Session & daemon lifecycle command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

import os
import time
from pathlib import Path
from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import enable_nodes, ensure_eevee, ensure_gpu_init, get_gpu_info
from ..registry import handler, registered_handler_names
from ..state import DaemonState


@handler("session.ping")
def handle_ping(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    if params.get("init_gpu"):
        ensure_gpu_init()
    gpu_info = get_gpu_info()
    return {
        "pong": True,
        "session_id": state.session_id,
        "blender_version": bpy.app.version_string,
        "uptime_s": round(time.monotonic() - state.started_at, 3),
        "gpu_backend": gpu_info["backend"],
        "gpu_renderer": gpu_info["renderer"],
        "gpu_vendor": gpu_info["vendor"],
    }


@handler("session.info")
def handle_info(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    return {
        "session_id": state.session_id,
        "pid": os.getpid(),
        "blender_version": bpy.app.version_string,
        "uptime_s": round(time.monotonic() - state.started_at, 3),
        "command_count": state.command_count,
        "registered_commands": len(registered_handler_names()),
        "commands": registered_handler_names(),
        "dirty": state.dirty,
        "filepath": bpy.data.filepath or "",
        "gpu": get_gpu_info(),
        "scene_name": scene.name if scene else "",
        "objects_count": len(bpy.data.objects),
        "current_branch": state.current_branch,
        "current_snapshot": state.current_snapshot,
        "snapshots_count": len(state.snapshots),
    }


@handler("session.reset")
def handle_reset(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    bpy.ops.wm.read_factory_settings(use_empty=True)
    scene = bpy.context.scene
    width = int(params.get("width", 1920))
    height = int(params.get("height", 1080))
    pct = int(params.get("percentage", 100))
    samples = int(params.get("samples", 16))
    ensure_eevee(scene, width=width, height=height, percentage=pct, samples=samples)
    scene.render.fps = int(params.get("fps", 24))
    scene.frame_start = int(params.get("frame_start", 1))
    scene.frame_end = int(params.get("frame_end", 120))
    scene.frame_set(scene.frame_start)

    if scene.world is None:
        scene.world = bpy.data.worlds.new("World")
    nt = enable_nodes(scene.world)
    if nt is not None:
        bg = nt.nodes.get("Background")
        if bg is not None:
            bg.inputs[0].default_value = (0.04, 0.04, 0.05, 1.0)
            bg.inputs[1].default_value = 0.5

    if params.get("clear_snapshots"):
        state.clear_snapshots()
    state.dirty = False
    return {
        "objects": len(bpy.data.objects),
        "engine": scene.render.engine,
        "resolution": [scene.render.resolution_x, scene.render.resolution_y, scene.render.resolution_percentage],
        "fps": scene.render.fps,
    }


@handler("session.open")
def handle_open(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    path = os.path.abspath(os.path.expanduser(params["path"]))
    if not os.path.isfile(path):
        raise CommandError(ErrorCode.NOT_FOUND, f"Blend file not found: {path}", {"path": path})
    bpy.ops.wm.open_mainfile(filepath=path, load_ui=False)
    state.dirty = False
    return {
        "path": path,
        "objects": len(bpy.data.objects),
        "scene": bpy.context.scene.name,
    }


@handler("session.save")
def handle_save(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    path = os.path.abspath(os.path.expanduser(params["path"]))
    Path(path).parent.mkdir(parents=True, exist_ok=True)
    copy = bool(params.get("copy", False))
    compress = bool(params.get("compress", False))
    bpy.ops.wm.save_as_mainfile(filepath=path, copy=copy, compress=compress)
    if not copy:
        state.dirty = False
    size = os.path.getsize(path) if os.path.exists(path) else 0
    return {"path": path, "bytes": size}


@handler("session.shutdown")
def handle_shutdown(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    state.shutdown_requested = True
    return {"bye": True, "session_id": state.session_id}
