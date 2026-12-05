"""Core rendering command handlers: configure, preview, single frame (GPL-3.0-or-later)."""

from __future__ import annotations

import logging
import os
import time
from pathlib import Path
from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import compute_image_stats
from ..registry import handler
from ..state import DaemonState

LOG = logging.getLogger("blender_agent_daemon.render_core")

_ENGINES = ("BLENDER_EEVEE", "CYCLES")
_FORMAT_EXTENSIONS = {
    "PNG": ".png",
    "JPEG": ".jpg",
    "OPEN_EXR": ".exr",
    "TIFF": ".tif",
    "WEBP": ".webp",
    "BMP": ".bmp",
    "TARGA": ".tga",
    "HDR": ".hdr",
    "AVIF": ".avif",
}


def _active_scene() -> Any:
    scene = bpy.context.scene
    if scene is None:
        raise CommandError(ErrorCode.INVALID_STATE, "No active scene in the daemon", {})
    return scene


def _set_engine(scene: Any, engine: str) -> None:
    if engine not in _ENGINES:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Unsupported render engine '{engine}'",
            {"engine": engine, "available": list(_ENGINES)},
        )
    try:
        scene.render.engine = engine
    except (TypeError, ValueError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Unsupported render engine '{engine}'",
            {"engine": engine, "available": list(_ENGINES)},
        ) from exc


def _set_enum(target: Any, attr: str, value: str, label: str) -> None:
    try:
        setattr(target, attr, value)
    except (TypeError, ValueError) as exc:
        prop = None
        try:
            prop = target.bl_rna.properties.get(attr)
        except Exception:
            prop = None
        available = [item.identifier for item in prop.enum_items] if prop is not None else []
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid {label} '{value}'",
            {"param": attr, "value": value, "available": available},
        ) from exc


def _set_samples(scene: Any, samples: int) -> None:
    eevee = getattr(scene, "eevee", None)
    if eevee is not None and hasattr(eevee, "taa_render_samples"):
        eevee.taa_render_samples = int(samples)
    cycles = getattr(scene, "cycles", None)
    if cycles is not None and hasattr(cycles, "samples"):
        cycles.samples = int(samples)


def _current_samples(scene: Any) -> int:
    if scene.render.engine == "CYCLES":
        cycles = getattr(scene, "cycles", None)
        if cycles is not None and hasattr(cycles, "samples"):
            return int(cycles.samples)
    eevee = getattr(scene, "eevee", None)
    if eevee is not None and hasattr(eevee, "taa_render_samples"):
        return int(eevee.taa_render_samples)
    return 0


def _config_result(scene: Any) -> dict[str, Any]:
    render = scene.render
    view = scene.view_settings
    eevee = getattr(scene, "eevee", None)
    return {
        "engine": render.engine,
        "resolution": [
            int(render.resolution_x),
            int(render.resolution_y),
            int(render.resolution_percentage),
        ],
        "samples": _current_samples(scene),
        "fps": int(render.fps),
        "frame_start": int(scene.frame_start),
        "frame_end": int(scene.frame_end),
        "frame_step": int(scene.frame_step),
        "file_format": render.image_settings.file_format,
        "color_mode": render.image_settings.color_mode,
        "film_transparent": bool(render.film_transparent),
        "view_transform": view.view_transform,
        "look": view.look,
        "exposure": round(float(view.exposure), 5),
        "gamma": round(float(view.gamma), 5),
        "use_shadows": bool(getattr(eevee, "use_shadows", False)),
    }


def _capture_render_state(scene: Any) -> dict[str, Any]:
    render = scene.render
    cycles = getattr(scene, "cycles", None)
    return {
        "engine": render.engine,
        "resolution_x": int(render.resolution_x),
        "resolution_y": int(render.resolution_y),
        "resolution_percentage": int(render.resolution_percentage),
        "file_format": render.image_settings.file_format,
        "color_mode": render.image_settings.color_mode,
        "use_file_extension": bool(render.use_file_extension),
        "filepath": str(render.filepath),
        "taa_render_samples": int(scene.eevee.taa_render_samples),
        "cycles_samples": int(cycles.samples) if cycles is not None else None,
        "frame_current": int(scene.frame_current),
    }


def _restore_render_state(scene: Any, saved: dict[str, Any]) -> None:
    render = scene.render
    try:
        render.engine = saved["engine"]
    except Exception:  # pragma: no cover - engine addon edge cases
        LOG.warning("Could not restore render engine to %s", saved["engine"])
    try:
        render.resolution_x = saved["resolution_x"]
        render.resolution_y = saved["resolution_y"]
        render.resolution_percentage = saved["resolution_percentage"]
        render.image_settings.file_format = saved["file_format"]
        render.image_settings.color_mode = saved["color_mode"]
        render.use_file_extension = saved["use_file_extension"]
        render.filepath = saved["filepath"]
    except Exception:  # pragma: no cover - defensive restore
        LOG.exception("Could not restore render settings")
    try:
        scene.eevee.taa_render_samples = saved["taa_render_samples"]
    except Exception:  # pragma: no cover - defensive restore
        LOG.exception("Could not restore EEVEE samples")
    cycles_samples = saved.get("cycles_samples")
    if cycles_samples is not None:
        cycles = getattr(scene, "cycles", None)
        if cycles is not None:
            try:
                cycles.samples = cycles_samples
            except Exception:  # pragma: no cover - defensive restore
                LOG.exception("Could not restore Cycles samples")
    try:
        scene.frame_set(saved["frame_current"])
    except Exception:  # pragma: no cover - defensive restore
        LOG.exception("Could not restore current frame")


def _require_camera(scene: Any) -> Any:
    camera = scene.camera
    if camera is None or camera.type != "CAMERA":
        raise CommandError(
            ErrorCode.INVALID_STATE,
            "No active camera in the scene; configure a camera before rendering",
            {"scene": scene.name},
        )
    return camera


def _resolve_output(
    out: str | None,
    stem: str,
    frame: int,
    file_format: str,
    default_dir: str | os.PathLike[str],
) -> Path:
    extension = _FORMAT_EXTENSIONS.get(file_format.upper(), ".png")
    default_name = f"{stem}_{int(frame):04d}{extension}"
    if not out:
        return Path(default_dir) / default_name
    raw = os.path.expanduser(out)
    path = Path(os.path.abspath(raw))
    if path.is_dir() or raw.endswith(os.sep):
        path = path / default_name
    elif path.suffix == "":
        path = path.with_name(path.name + extension)
    return path


def _prepare_render_file(
    scene: Any,
    path: Path,
    file_format: str,
    color_mode: str | None = None,
) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    render = scene.render
    render.image_settings.file_format = file_format
    if color_mode is not None:
        render.image_settings.color_mode = color_mode
    # Use the exact path we return so Blender never rewrites the extension.
    render.use_file_extension = False
    render.filepath = str(path)


def _render_now(scene: Any, frame: int) -> float:
    scene.frame_set(int(frame))
    started = time.perf_counter()
    bpy.ops.render.render(write_still=True)
    return (time.perf_counter() - started) * 1000.0


def _render_result(path: Path, frame: int, render_ms: float) -> dict[str, Any]:
    if not path.is_file():
        raise CommandError(
            ErrorCode.BLENDER_ERROR,
            "Render completed but no output image was written",
            {"path": str(path), "frame": int(frame)},
        )
    stats = compute_image_stats(str(path))
    return {
        "path": str(path),
        "frame": int(frame),
        "width": int(stats.get("width", 0)),
        "height": int(stats.get("height", 0)),
        "bytes": int(os.path.getsize(path)),
        "render_ms": round(render_ms, 2),
        "stats": stats,
    }


@handler("render.configure")
def handle_configure(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = _active_scene()
    render = scene.render
    view = scene.view_settings

    if "engine" in params:
        _set_engine(scene, str(params["engine"]))
    if "width" in params:
        render.resolution_x = int(params["width"])
    if "height" in params:
        render.resolution_y = int(params["height"])
    if "percentage" in params:
        render.resolution_percentage = int(params["percentage"])
    if "samples" in params:
        _set_samples(scene, int(params["samples"]))
    if "fps" in params:
        render.fps = int(params["fps"])
        render.fps_base = 1.0
    if "frame_start" in params:
        scene.frame_start = int(params["frame_start"])
    if "frame_end" in params:
        scene.frame_end = int(params["frame_end"])
    if "frame_step" in params:
        scene.frame_step = int(params["frame_step"])
    if "file_format" in params:
        _set_enum(render.image_settings, "file_format", str(params["file_format"]), "file format")
    if "color_mode" in params:
        _set_enum(render.image_settings, "color_mode", str(params["color_mode"]), "color mode")
    if "film_transparent" in params:
        render.film_transparent = bool(params["film_transparent"])
    if "view_transform" in params:
        _set_enum(view, "view_transform", str(params["view_transform"]), "view transform")
    if "look" in params:
        _set_enum(view, "look", str(params["look"]), "look")
    if "exposure" in params:
        view.exposure = float(params["exposure"])
    if "gamma" in params:
        view.gamma = float(params["gamma"])
    if "use_shadows" in params:
        scene.eevee.use_shadows = bool(params["use_shadows"])

    return _config_result(scene)


@handler("render.preview")
def handle_preview(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = _active_scene()
    _require_camera(scene)

    frame = int(params.get("frame", scene.frame_current))
    width = int(params.get("width", 320))
    height = int(params.get("height", 180))
    samples = int(params.get("samples", 4))

    path = _resolve_output(params.get("out"), "preview", frame, "PNG", state.shm_dir)

    saved = _capture_render_state(scene)
    render = scene.render
    try:
        _set_engine(scene, "BLENDER_EEVEE")
        render.resolution_x = width
        render.resolution_y = height
        render.resolution_percentage = 100
        scene.eevee.taa_render_samples = samples
        color_mode = "RGBA" if render.film_transparent else "RGB"
        _prepare_render_file(scene, path, "PNG", color_mode)
        render_ms = _render_now(scene, frame)
    finally:
        _restore_render_state(scene, saved)

    return _render_result(path, frame, render_ms)


@handler("render.frame")
def handle_frame(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = _active_scene()
    _require_camera(scene)

    render = scene.render
    frame = int(params.get("frame", scene.frame_current))
    file_format = str(params.get("file_format", render.image_settings.file_format))

    path = _resolve_output(params.get("out"), "frame", frame, file_format, state.shm_dir)

    saved = _capture_render_state(scene)
    try:
        if "engine" in params:
            _set_engine(scene, str(params["engine"]))
        if "samples" in params:
            _set_samples(scene, int(params["samples"]))
        if "width" in params or "height" in params:
            if "width" in params:
                render.resolution_x = int(params["width"])
            if "height" in params:
                render.resolution_y = int(params["height"])
            render.resolution_percentage = int(params.get("percentage", 100))
        elif "percentage" in params:
            render.resolution_percentage = int(params["percentage"])

        if "file_format" in params:
            _set_enum(
                render.image_settings,
                "file_format",
                file_format,
                "file format",
            )
        _prepare_render_file(scene, path, file_format)
        render_ms = _render_now(scene, frame)
    finally:
        _restore_render_state(scene, saved)

    return _render_result(path, frame, render_ms)
