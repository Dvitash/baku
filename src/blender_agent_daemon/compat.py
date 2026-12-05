"""Blender 5.x compatibility shims and shared bpy helpers (GPL-3.0-or-later)."""

from __future__ import annotations

import math
from typing import Any

import bpy
import gpu
from mathutils import Color, Euler, Matrix, Quaternion, Vector


def ensure_gpu_init() -> bool:
    """Initialize Blender's GPU module safely if available."""
    if hasattr(gpu, "init"):
        try:
            gpu.init()
            return True
        except Exception:
            return False
    return False


def get_gpu_info() -> dict[str, str]:
    """Return GPU backend/renderer/vendor without crashing when uninitialized."""
    try:
        return {
            "backend": str(gpu.platform.backend_type_get()),
            "renderer": str(gpu.platform.renderer_get()),
            "vendor": str(gpu.platform.vendor_get()),
        }
    except SystemError:
        return {
            "backend": "uninitialized",
            "renderer": "uninitialized",
            "vendor": "uninitialized",
        }


def enable_nodes(datablock: Any) -> Any:
    """Ensure a Material or World has a node_tree without crashing across 5.x/6.x."""
    if getattr(datablock, "node_tree", None) is None and hasattr(datablock, "use_nodes"):
        datablock.use_nodes = True
    return datablock.node_tree


def ensure_eevee(
    scene: Any,
    width: int = 1920,
    height: int = 1080,
    percentage: int = 100,
    samples: int = 16,
) -> None:
    """Configure deterministic EEVEE render defaults."""
    scene.render.engine = "BLENDER_EEVEE"
    scene.render.resolution_x = int(width)
    scene.render.resolution_y = int(height)
    scene.render.resolution_percentage = int(percentage)
    scene.render.image_settings.file_format = "PNG"
    scene.render.image_settings.color_mode = "RGB"
    scene.render.image_settings.compression = 15
    scene.eevee.taa_render_samples = int(samples)
    scene.eevee.use_shadows = True


def set_smooth_shading(mesh: Any, smooth: bool = True) -> None:
    """Set polygon smooth shading directly via bpy.data (headless-safe)."""
    n = len(mesh.polygons)
    if n > 0:
        mesh.polygons.foreach_set("use_smooth", [bool(smooth)] * n)
        mesh.update()


def get_action_fcurves(action: Any, slot: Any = None) -> list[Any]:
    """Return fcurves from either a Blender 5.x layered action or a legacy action."""
    if action is None:
        return []
    if getattr(action, "is_action_layered", False):
        fcurves: list[Any] = []
        for layer in action.layers:
            for strip in layer.strips:
                for bag in getattr(strip, "channelbags", ()):
                    if slot is None or bag.slot_handle == slot.handle:
                        fcurves.extend(bag.fcurves)
        return fcurves
    return list(getattr(action, "fcurves", ()))


def get_object_fcurves(obj: Any) -> list[Any]:
    """Return all fcurves bound to an object's active action."""
    ad = getattr(obj, "animation_data", None)
    if not ad or not ad.action:
        return []
    return get_action_fcurves(ad.action, getattr(ad, "action_slot", None))


def get_object_or_raise(name: str) -> Any:
    """Look up an object by name or raise CommandError(NOT_FOUND)."""
    from blender_agent_spec.protocol import CommandError, ErrorCode

    obj = bpy.data.objects.get(name)
    if obj is None:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Object '{name}' not found",
            {"object": name, "available": sorted(o.name for o in bpy.data.objects)[:50]},
        )
    return obj


def serialize_value(val: Any, round_digits: int = 5) -> Any:
    """Convert Blender RNA / mathutils types into JSON-serializable primitives."""
    if val is None or isinstance(val, (bool, int, str)):
        return val
    if isinstance(val, float):
        if math.isnan(val) or math.isinf(val):
            return None
        return round(val, round_digits)
    if isinstance(val, (Vector, Euler, Color, Quaternion)):
        return [round(float(x), round_digits) for x in val]
    if isinstance(val, Matrix):
        return [[round(float(c), round_digits) for c in row] for row in val]
    if isinstance(val, bpy.types.ID):
        return {"id_type": type(val).__name__, "name": val.name}
    if isinstance(val, dict):
        return {str(k): serialize_value(v, round_digits) for k, v in val.items()}
    if hasattr(val, "__iter__") and not isinstance(val, (bytes, bytearray)):
        try:
            return [serialize_value(x, round_digits) for x in val]
        except Exception:
            return str(val)
    return str(val)


def compute_image_stats(image_path: str) -> dict[str, Any]:
    """Compute width, height, and luminance stats for a rendered PNG using Blender+NumPy."""
    import numpy as np

    img = bpy.data.images.load(image_path, check_existing=False)
    try:
        w, h = int(img.size[0]), int(img.size[1])
        ch = int(img.channels)
        n_pixels = w * h
        if n_pixels == 0 or ch == 0:
            return {
                "width": w,
                "height": h,
                "mean_luma": 0.0,
                "min_luma": 0.0,
                "max_luma": 0.0,
                "clipped_pct": 0.0,
                "is_blank": True,
            }
        buf = np.empty(n_pixels * ch, dtype=np.float32)
        img.pixels.foreach_get(buf)
        rgba = buf.reshape((n_pixels, ch))
        if ch >= 3:
            luma = 0.2126 * rgba[:, 0] + 0.7152 * rgba[:, 1] + 0.0722 * rgba[:, 2]
        else:
            luma = rgba[:, 0]
        mean_l = float(np.mean(luma))
        min_l = float(np.min(luma))
        max_l = float(np.max(luma))
        clipped_pct = float(np.mean(luma >= 0.995) * 100.0)
        std_l = float(np.std(luma))
        return {
            "width": w,
            "height": h,
            "mean_luma": round(mean_l, 4),
            "min_luma": round(min_l, 4),
            "max_luma": round(max_l, 4),
            "std_luma": round(std_l, 4),
            "clipped_pct": round(clipped_pct, 2),
            "is_blank": bool(max_l < 0.002 or std_l < 1e-5),
        }
    finally:
        bpy.data.images.remove(img)
