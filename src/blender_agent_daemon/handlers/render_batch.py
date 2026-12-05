"""Batch rendering handlers: contact sheets and chunked frame sequences (GPL-3.0-or-later)."""

from __future__ import annotations

import contextlib
import math
import os
import shutil
import subprocess
import tempfile
import time
import uuid
from pathlib import Path
from typing import Any, Iterator

import bpy
import numpy as np

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..registry import handler
from ..state import DaemonState

# --------------------------------------------------------------------------- #
# Shared helpers
# --------------------------------------------------------------------------- #

_BORDER_COLOR = (0.045, 0.045, 0.055, 1.0)
_LABEL_COLOR = (1.0, 0.93, 0.55, 1.0)
_LABEL_PLATE = (0.02, 0.02, 0.025, 1.0)

# Crisp 5x7 bitmap glyphs (one string per row, left to right).
_FONT_5X7: dict[str, tuple[str, ...]] = {
    "F": ("11111", "10000", "10000", "11110", "10000", "10000", "10000"),
    "0": ("01110", "10001", "10011", "10101", "11001", "10001", "01110"),
    "1": ("00100", "01100", "00100", "00100", "00100", "00100", "01110"),
    "2": ("01110", "10001", "00001", "00010", "00100", "01000", "11111"),
    "3": ("11110", "00001", "00001", "01110", "00001", "00001", "11110"),
    "4": ("00010", "00110", "01010", "10010", "11111", "00010", "00010"),
    "5": ("11111", "10000", "11110", "00001", "00001", "10001", "01110"),
    "6": ("00110", "01000", "10000", "11110", "10001", "10001", "01110"),
    "7": ("11111", "00001", "00010", "00100", "01000", "01000", "01000"),
    "8": ("01110", "10001", "10001", "01110", "10001", "10001", "01110"),
    "9": ("01110", "10001", "10001", "01111", "00001", "00010", "01100"),
    "-": ("00000", "00000", "00000", "11111", "00000", "00000", "00000"),
}


def _abs_path(value: str | Path) -> Path:
    return Path(os.path.abspath(os.path.expanduser(str(value))))


def _tail(path: Path, limit: int = 1500) -> str:
    try:
        data = path.read_bytes()
    except OSError:
        return ""
    return data[-limit:].decode("utf-8", errors="replace")


def _current_frame(scene: Any) -> int:
    return int(scene.frame_current)


@contextlib.contextmanager
def _temporary_render_settings(
    scene: Any,
    *,
    width: int | None = None,
    height: int | None = None,
    percentage: int | None = None,
    samples: int | None = None,
    engine: str | None = None,
    force_png: bool = False,
) -> Iterator[None]:
    """Apply temporary scene render overrides and always restore them."""
    render = scene.render
    saved = {
        "engine": render.engine,
        "resolution_x": int(render.resolution_x),
        "resolution_y": int(render.resolution_y),
        "resolution_percentage": int(render.resolution_percentage),
        "filepath": str(render.filepath),
        "use_file_extension": bool(render.use_file_extension),
        "file_format": render.image_settings.file_format,
        "color_mode": render.image_settings.color_mode,
        "compression": int(render.image_settings.compression),
        "frame_current": _current_frame(scene),
    }
    eevee = getattr(scene, "eevee", None)
    saved_eevee = int(getattr(eevee, "taa_render_samples", 0) or 0) if eevee is not None else None
    cycles = getattr(scene, "cycles", None)
    saved_cycles = int(getattr(cycles, "samples", 0) or 0) if cycles is not None else None
    try:
        if engine:
            render.engine = engine
        if width is not None:
            render.resolution_x = int(width)
        if height is not None:
            render.resolution_y = int(height)
        if percentage is not None:
            render.resolution_percentage = int(percentage)
        if samples is not None:
            if eevee is not None:
                eevee.taa_render_samples = int(samples)
            if cycles is not None:
                cycles.samples = int(samples)
        if force_png:
            render.image_settings.file_format = "PNG"
            render.image_settings.color_mode = "RGB"
            render.image_settings.compression = 15
        yield
    finally:
        render.engine = saved["engine"]
        render.resolution_x = saved["resolution_x"]
        render.resolution_y = saved["resolution_y"]
        render.resolution_percentage = saved["resolution_percentage"]
        render.filepath = saved["filepath"]
        render.use_file_extension = saved["use_file_extension"]
        render.image_settings.file_format = saved["file_format"]
        render.image_settings.color_mode = saved["color_mode"]
        render.image_settings.compression = saved["compression"]
        if eevee is not None and saved_eevee is not None:
            eevee.taa_render_samples = saved_eevee
        if cycles is not None and saved_cycles is not None:
            cycles.samples = saved_cycles
        if _current_frame(scene) != saved["frame_current"]:
            scene.frame_set(saved["frame_current"])


def _render_still(scene: Any, frame: int, path: Path) -> float:
    """Render one frame to exactly path and return elapsed milliseconds."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    scene.frame_set(int(frame))
    scene.render.filepath = str(path)
    t0 = time.perf_counter()
    bpy.ops.render.render(write_still=True)
    ms = round((time.perf_counter() - t0) * 1000.0, 2)
    if not path.is_file():
        raise CommandError(
            ErrorCode.BLENDER_ERROR,
            f"Blender reported success but no image was written: {path}",
            {"path": str(path), "frame": int(frame)},
        )
    return ms


def _load_pixels(path: Path) -> np.ndarray:
    """Load an image through bpy.data.images and return an (h, w, 4) float array."""
    img = bpy.data.images.load(str(path), check_existing=False)
    try:
        width, height = int(img.size[0]), int(img.size[1])
        channels = int(img.channels)
        if width <= 0 or height <= 0 or channels == 0:
            raise CommandError(
                ErrorCode.BLENDER_ERROR,
                f"Could not read rendered image: {path}",
                {"path": str(path), "size": [width, height], "channels": channels},
            )
        buf = np.empty(width * height * channels, dtype=np.float32)
        img.pixels.foreach_get(buf)
        arr = buf.reshape((height, width, channels))
        if channels == 3:
            alpha = np.ones((height, width, 1), dtype=np.float32)
            arr = np.concatenate([arr, alpha], axis=2)
        return np.array(arr[:, :, :4], dtype=np.float32, copy=True)
    finally:
        bpy.data.images.remove(img)


def _save_png(canvas: np.ndarray, path: Path) -> None:
    height, width = int(canvas.shape[0]), int(canvas.shape[1])
    path.parent.mkdir(parents=True, exist_ok=True)
    image = bpy.data.images.new(
        name=f"ba-contact-{uuid.uuid4().hex[:8]}",
        width=width,
        height=height,
        alpha=False,
        float_buffer=False,
    )
    try:
        image.colorspace_settings.name = "sRGB"
        pixels = np.clip(np.ascontiguousarray(canvas, dtype=np.float32), 0.0, 1.0)
        image.pixels.foreach_set(pixels.ravel())
        image.file_format = "PNG"
        image.filepath_raw = str(path)
        image.save()
    finally:
        bpy.data.images.remove(image)


def _fill_rect(
    canvas: np.ndarray,
    x0: int,
    y0: int,
    x1: int,
    y1: int,
    color: tuple[float, float, float, float],
) -> None:
    height, width = canvas.shape[0], canvas.shape[1]
    x0, x1 = max(0, int(x0)), min(width, int(x1))
    y0, y1 = max(0, int(y0)), min(height, int(y1))
    if x1 <= x0 or y1 <= y0:
        return
    canvas[y0:y1, x0:x1, :] = np.asarray(color, dtype=np.float32)


def _label_text(frame: int) -> str:
    if frame < 0:
        return f"F{frame:03d}"
    if frame > 999:
        return f"F{frame:04d}"
    return f"F{frame:03d}"


def _draw_label(
    canvas: np.ndarray,
    tile_x: int,
    tile_top: int,
    tile_w: int,
    tile_h: int,
    frame: int,
    scale: int,
) -> None:
    """Stamp a crisp 5x7 bitmap label at the top-left of one tile."""
    text = _label_text(frame)
    pad = max(2, 2 * scale)
    left = tile_x + pad
    top = tile_top - pad
    bottom = tile_top - tile_h
    right = tile_x + tile_w
    glyph_h = 7 * scale
    advance = 6 * scale
    text_w = max(0, len(text) * advance - scale)

    # Dark plate for legibility on bright frames.
    _fill_rect(
        canvas,
        max(tile_x, left - scale),
        max(bottom, top - glyph_h - scale),
        min(right, left + text_w + scale),
        min(tile_top, top + scale),
        _LABEL_PLATE,
    )

    for ci, char in enumerate(text):
        glyph = _FONT_5X7.get(char)
        if glyph is None:
            continue
        gx = left + ci * advance
        for row_idx, row in enumerate(glyph):
            gy_top = top - row_idx * scale
            for col_idx, bit in enumerate(row):
                if bit != "1":
                    continue
                px0 = gx + col_idx * scale
                _fill_rect(
                    canvas,
                    px0,
                    gy_top - scale,
                    px0 + scale,
                    gy_top,
                    _LABEL_COLOR,
                )


def _compose_contact_sheet(
    tile_paths: list[Path],
    frames: list[int],
    *,
    tile_width: int,
    tile_height: int,
    cols: int,
    rows: int,
    border: int,
    label_scale: int,
) -> tuple[np.ndarray, int, int]:
    width = cols * tile_width + (cols + 1) * border
    height = rows * tile_height + (rows + 1) * border
    canvas = np.empty((height, width, 4), dtype=np.float32)
    canvas[:, :, :] = np.asarray(_BORDER_COLOR, dtype=np.float32)

    for index, (path, frame) in enumerate(zip(tile_paths, frames)):
        tile = _load_pixels(path)
        if tile.shape[0] != tile_height or tile.shape[1] != tile_width:
            raise CommandError(
                ErrorCode.BLENDER_ERROR,
                "Rendered contact-sheet tile has unexpected dimensions",
                {
                    "path": str(path),
                    "expected": [tile_width, tile_height],
                    "actual": [int(tile.shape[1]), int(tile.shape[0])],
                },
            )
        row = index // cols
        col = index % cols
        x0 = border + col * (tile_width + border)
        y0 = border + (rows - 1 - row) * (tile_height + border)
        canvas[y0 : y0 + tile_height, x0 : x0 + tile_width, :] = tile
        _draw_label(canvas, x0, y0 + tile_height, tile_width, tile_height, int(frame), label_scale)

    return canvas, width, height


def _resolve_frames(params: dict[str, Any], scene: Any) -> list[int]:
    raw_frames = params.get("frames")
    if raw_frames is not None:
        frames = [int(f) for f in raw_frames]
    else:
        count = int(params.get("count", 1))
        start = int(params.get("frame_start", scene.frame_start))
        end = int(params.get("frame_end", scene.frame_end))
        if end < start:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                "frame_end must be >= frame_start when sampling a contact sheet",
                {"frame_start": start, "frame_end": end},
            )
        if count <= 1:
            frames = [start]
        else:
            span = end - start
            sampled = [start + int(round(i * span / (count - 1))) for i in range(count)]
            frames = []
            for frame in sampled:
                if not frames or frames[-1] != frame:
                    frames.append(frame)
    if not frames:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "No frames selected for the contact sheet",
            {"frames": params.get("frames"), "count": params.get("count")},
        )
    return frames


# --------------------------------------------------------------------------- #
# render.contact_sheet
# --------------------------------------------------------------------------- #


@handler("render.contact_sheet")
def handle_contact_sheet(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    if scene.camera is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            "Cannot render a contact sheet without an active scene camera",
            {"scene": scene.name},
        )

    frames = _resolve_frames(params, scene)
    tile_width = int(params.get("tile_width", 320))
    tile_height = int(params.get("tile_height", 180))
    samples = int(params.get("samples", 4))
    border = int(params.get("border", 2))
    requested_cols = int(params.get("cols", 0))
    cols = requested_cols if requested_cols > 0 else int(math.ceil(math.sqrt(len(frames))))
    cols = max(1, min(cols, len(frames)))
    rows = int(math.ceil(len(frames) / cols))
    sheet_width = cols * tile_width + (cols + 1) * border
    sheet_height = rows * tile_height + (rows + 1) * border
    if sheet_width * sheet_height > 64_000_000:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "Contact sheet exceeds the 64 megapixel safety limit",
            {
                "width": sheet_width,
                "height": sheet_height,
                "tile_width": tile_width,
                "tile_height": tile_height,
                "cols": cols,
                "rows": rows,
            },
        )

    label_scale = int(params.get("label_scale", 0))
    if label_scale <= 0:
        label_scale = max(1, min(tile_width // 80, tile_height // 45))

    if params.get("out"):
        out_path = _abs_path(params["out"])
    else:
        out_path = _abs_path(
            state.shm_dir / f"contact-{int(time.time() * 1000)}-{uuid.uuid4().hex[:6]}.png"
        )

    tile_dir = Path(tempfile.mkdtemp(prefix="contact-", dir=str(state.shm_dir)))
    tile_paths: list[Path] = []
    frame_times: list[float] = []
    started = time.perf_counter()
    try:
        with _temporary_render_settings(
            scene,
            width=tile_width,
            height=tile_height,
            percentage=100,
            samples=samples,
            engine="BLENDER_EEVEE",
            force_png=True,
        ):
            for index, frame in enumerate(frames):
                path = tile_dir / f"tile_{index:04d}.png"
                tile_paths.append(path)
                frame_times.append(_render_still(scene, int(frame), path))

        canvas, width, height = _compose_contact_sheet(
            tile_paths,
            frames,
            tile_width=tile_width,
            tile_height=tile_height,
            cols=cols,
            rows=rows,
            border=border,
            label_scale=label_scale,
        )
        _save_png(canvas, out_path)
        if not out_path.is_file():
            raise CommandError(
                ErrorCode.BLENDER_ERROR,
                f"Failed to write contact sheet: {out_path}",
                {"path": str(out_path)},
            )
        size_bytes = out_path.stat().st_size
    finally:
        shutil.rmtree(tile_dir, ignore_errors=True)

    total_ms = round((time.perf_counter() - started) * 1000.0, 2)
    return {
        "path": str(out_path),
        "width": int(width),
        "height": int(height),
        "cols": int(cols),
        "rows": int(rows),
        "frames": [int(f) for f in frames],
        "frame_ms": round(sum(frame_times) / len(frame_times), 2) if frame_times else 0.0,
        "frame_times_ms": frame_times,
        "total_ms": total_ms,
        "bytes": int(size_bytes),
    }


# --------------------------------------------------------------------------- #
# render.sequence
# --------------------------------------------------------------------------- #


def _run_worker_chunks(
    snapshot: Path,
    chunks: list[list[int]],
    step: int,
    workers: int,
    ram_dir: Path,
) -> list[dict[str, Any]]:
    """Render chunks with parallel stock-Blender subprocesses."""
    blender_bin = bpy.app.binary_path
    log_dir = Path(tempfile.mkdtemp(prefix="workers-", dir=str(ram_dir)))
    results: list[dict[str, Any]] = []
    pending = list(enumerate(chunks))
    try:
        while pending:
            batch, pending = pending[:workers], pending[workers:]
            running: list[dict[str, Any]] = []
            for index, chunk in batch:
                log_path = log_dir / f"worker_{index:04d}.log"
                log_handle = open(log_path, "wb")
                cmd = [
                    blender_bin,
                    "-b",
                    "--factory-startup",
                    str(snapshot),
                    "-s",
                    str(int(chunk[0])),
                    "-e",
                    str(int(chunk[-1])),
                    "-j",
                    str(int(step)),
                    "-a",
                ]
                t0 = time.perf_counter()
                proc = subprocess.Popen(
                    cmd,
                    stdin=subprocess.DEVNULL,
                    stdout=log_handle,
                    stderr=subprocess.STDOUT,
                )
                running.append(
                    {
                        "index": index,
                        "chunk": chunk,
                        "proc": proc,
                        "log": log_handle,
                        "log_path": log_path,
                        "started": t0,
                    }
                )
            failure: dict[str, Any] | None = None
            try:
                for entry in running:
                    returncode = entry["proc"].wait()
                    entry["log"].close()
                    elapsed_ms = round((time.perf_counter() - entry["started"]) * 1000.0, 2)
                    if returncode != 0 and failure is None:
                        failure = {
                            "chunk": [int(entry["chunk"][0]), int(entry["chunk"][-1])],
                            "returncode": returncode,
                            "log": _tail(entry["log_path"]),
                        }
                    results.append(
                        {
                            "start": int(entry["chunk"][0]),
                            "end": int(entry["chunk"][-1]),
                            "ms": elapsed_ms,
                        }
                    )
            finally:
                for entry in running:
                    if entry["proc"].poll() is None:
                        entry["proc"].kill()
                        entry["proc"].wait()
                    if not entry["log"].closed:
                        entry["log"].close()
            if failure is not None:
                raise CommandError(
                    ErrorCode.BLENDER_ERROR,
                    (
                        "Blender render worker failed for chunk "
                        f"{failure['chunk'][0]}..{failure['chunk'][1]} "
                        f"(rc={failure['returncode']})"
                    ),
                    failure,
                )
        return results
    finally:
        shutil.rmtree(log_dir, ignore_errors=True)


def _encode_mp4(
    out_dir: Path,
    frames: list[int],
    fps: int,
    video_path: Path,
) -> str:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            "encode_mp4 requested but ffmpeg is not available on PATH",
            {"out_dir": str(out_dir)},
        )
    video_path.parent.mkdir(parents=True, exist_ok=True)
    list_path = out_dir / f".frames-{uuid.uuid4().hex[:8]}.txt"
    try:
        lines = []
        for frame in frames:
            frame_path = out_dir / f"frame_{int(frame):04d}.png"
            escaped = str(frame_path).replace("'", "'\\''")
            lines.append(f"file '{escaped}'")
        list_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        cmd = [
            ffmpeg,
            "-y",
            "-f",
            "concat",
            "-safe",
            "0",
            "-r",
            str(int(fps)),
            "-i",
            str(list_path),
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-crf",
            "20",
            "-r",
            str(int(fps)),
            str(video_path),
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=300)
        if proc.returncode != 0:
            raise CommandError(
                ErrorCode.BLENDER_ERROR,
                "ffmpeg failed to encode the rendered sequence",
                {
                    "returncode": proc.returncode,
                    "stderr": (proc.stderr or "")[-1500:],
                    "command": cmd,
                },
            )
        if not video_path.is_file() or video_path.stat().st_size == 0:
            raise CommandError(
                ErrorCode.BLENDER_ERROR,
                f"ffmpeg did not write a usable MP4: {video_path}",
                {"path": str(video_path)},
            )
        return str(video_path)
    finally:
        try:
            list_path.unlink()
        except OSError:
            pass


@handler("render.sequence")
def handle_sequence(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    scene = bpy.context.scene
    if scene.camera is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            "Cannot render a sequence without an active scene camera",
            {"scene": scene.name},
        )

    frame_start = int(params.get("frame_start", scene.frame_start))
    frame_end = int(params.get("frame_end", scene.frame_end))
    step = int(params.get("step", 1))
    chunk_size = int(params.get("chunk_size", 10))
    workers = int(params.get("workers", 1))
    if frame_end < frame_start:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "frame_end must be >= frame_start",
            {"frame_start": frame_start, "frame_end": frame_end},
        )

    frames = list(range(frame_start, frame_end + 1, step))
    if not frames:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "Frame range selects no frames",
            {"frame_start": frame_start, "frame_end": frame_end, "step": step},
        )

    out_dir = _abs_path(params["out_dir"])
    out_dir.mkdir(parents=True, exist_ok=True)
    chunks = [frames[i : i + chunk_size] for i in range(0, len(frames), chunk_size)]

    width = params.get("width")
    height = params.get("height")
    percentage = params.get("percentage")
    samples = params.get("samples")

    snapshot: Path | None = None
    started = time.perf_counter()
    try:
        with _temporary_render_settings(
            scene,
            width=int(width) if width is not None else None,
            height=int(height) if height is not None else None,
            percentage=int(percentage) if percentage is not None else None,
            samples=int(samples) if samples is not None else None,
            force_png=True,
        ):
            if workers > 1:
                scene.render.filepath = str(out_dir / "frame_####")
                scene.render.use_file_extension = True
                snapshot = Path(
                    state.shm_dir / f"sequence-{uuid.uuid4().hex[:10]}.blend"
                )
                bpy.ops.wm.save_as_mainfile(filepath=str(snapshot), copy=True)
                chunk_results = _run_worker_chunks(
                    snapshot, chunks, step, workers, state.shm_dir
                )
            else:
                chunk_results = []
                for chunk in chunks:
                    chunk_started = time.perf_counter()
                    for frame in chunk:
                        _render_still(
                            scene, frame, out_dir / f"frame_{int(frame):04d}.png"
                        )
                    chunk_results.append(
                        {
                            "start": int(chunk[0]),
                            "end": int(chunk[-1]),
                            "ms": round(
                                (time.perf_counter() - chunk_started) * 1000.0, 2
                            ),
                        }
                    )
    finally:
        if snapshot is not None:
            for candidate in (snapshot, Path(f"{snapshot}1")):
                try:
                    candidate.unlink()
                except OSError:
                    pass

    expected = [out_dir / f"frame_{int(frame):04d}.png" for frame in frames]
    missing = [str(path) for path in expected if not path.is_file()]
    if missing:
        raise CommandError(
            ErrorCode.BLENDER_ERROR,
            f"Sequence render finished with {len(missing)} missing frame file(s)",
            {"missing": missing, "out_dir": str(out_dir)},
        )

    video_path: str | None = None
    if params.get("encode_mp4"):
        requested = Path(os.path.expanduser(str(params["encode_mp4"])))
        if not requested.is_absolute():
            requested = out_dir / requested
        fps = int(params.get("fps", scene.render.fps))
        video_path = _encode_mp4(out_dir, frames, fps, requested)

    total_ms = round((time.perf_counter() - started) * 1000.0, 2)
    return {
        "out_dir": str(out_dir),
        "frames_rendered": len(frames),
        "frame_files": [str(path) for path in expected],
        "chunks": chunk_results,
        "total_ms": total_ms,
        "video_path": video_path,
    }
