"""WP-13 integration tests: render.configure, render.preview, render.frame.

Renders are deliberately tiny (160x90, 2-4 samples, EEVEE) because the GPU is shared.
"""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest
from PIL import Image

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY
from blender_agent_spec.schema import validate_params


def make_lit_scene_blend(tmp_path: Path, width: int = 160, height: int = 90, samples: int = 2) -> Path:
    """Create a tiny lit cube + camera + area light fixture .blend via a cold Blender."""
    out = tmp_path / "lit_scene.blend"
    code = f'''
import bmesh
import bpy
from mathutils import Vector

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene

mesh = bpy.data.meshes.new("HeroCube")
obj = bpy.data.objects.new("HeroCube", mesh)
scene.collection.objects.link(obj)
bm = bmesh.new()
bmesh.ops.create_cube(bm, size=2.0)
bm.to_mesh(mesh)
bm.free()

mat = bpy.data.materials.new("HeroMat")
mat.use_nodes = True
bsdf = mat.node_tree.nodes.get("Principled BSDF")
if bsdf is not None:
    bsdf.inputs["Base Color"].default_value = (0.85, 0.25, 0.10, 1.0)
    bsdf.inputs["Roughness"].default_value = 0.45
mesh.materials.append(mat)

cam_data = bpy.data.cameras.new("Camera")
cam = bpy.data.objects.new("Camera", cam_data)
scene.collection.objects.link(cam)
cam.location = (6.5, -6.5, 4.5)
cam.rotation_euler = (Vector((0.0, 0.0, 0.0)) - cam.location).to_track_quat("-Z", "Y").to_euler()
cam_data.lens = 50.0
scene.camera = cam

light_data = bpy.data.lights.new("KeyLight", "AREA")
light_data.energy = 900.0
light_data.size = 5.0
light = bpy.data.objects.new("KeyLight", light_data)
scene.collection.objects.link(light)
light.location = (4.0, -4.0, 6.0)
light.rotation_euler = (Vector((0.0, 0.0, 0.0)) - light.location).to_track_quat("-Z", "Y").to_euler()

world = bpy.data.worlds.new("World")
world.use_nodes = True
bg = world.node_tree.nodes.get("Background")
if bg is not None:
    bg.inputs[0].default_value = (0.02, 0.02, 0.03, 1.0)
    bg.inputs[1].default_value = 1.0
scene.world = world

scene.render.engine = "BLENDER_EEVEE"
scene.render.resolution_x = {width}
scene.render.resolution_y = {height}
scene.render.resolution_percentage = 100
scene.eevee.taa_render_samples = {samples}
scene.render.image_settings.file_format = "PNG"
scene.render.image_settings.color_mode = "RGB"
scene.view_settings.view_transform = "AgX"

bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})
'''
    proc = subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python-expr", code],
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, f"fixture Blender failed:\n{proc.stderr[-3000:]}"
    assert out.is_file(), "fixture .blend was not written"
    return out


@pytest.fixture(scope="session")
def lit_scene_path(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return make_lit_scene_blend(tmp_path_factory.mktemp("wp13-fixture"))


def test_specs_are_registered(client: BlenderClient) -> None:
    names = client.call("session.info")["commands"]
    assert {"render.configure", "render.preview", "render.frame"} <= set(names)


def test_render_specs_have_complete_metadata() -> None:
    expected = {"render.configure", "render.preview", "render.frame"}
    assert expected <= set(SPEC_REGISTRY.names())
    for name in expected:
        spec = SPEC_REGISTRY.get(name)
        assert spec is not None
        assert spec.category == "render"
        assert spec.summary and spec.description
        assert spec.examples
        assert spec.params_schema["type"] == "object"
        assert spec.result_schema["type"] == "object"
        for example in spec.examples:
            assert validate_params(example.get("params", {}), spec.params_schema) == []

    assert SPEC_REGISTRY.get("render.configure").mutating is True
    assert SPEC_REGISTRY.get("render.preview").returns_image is True
    assert SPEC_REGISTRY.get("render.frame").returns_image is True


def test_configure_updates_render_settings(client: BlenderClient) -> None:
    result = client.call(
        "render.configure",
        {
            "engine": "BLENDER_EEVEE",
            "width": 320,
            "height": 180,
            "percentage": 100,
            "samples": 4,
            "fps": 24,
            "frame_start": 1,
            "frame_end": 48,
            "frame_step": 2,
            "file_format": "PNG",
            "color_mode": "RGB",
            "film_transparent": False,
            "view_transform": "AgX",
            "look": "AgX - Medium High Contrast",
            "exposure": 0.5,
            "gamma": 1.0,
            "use_shadows": True,
        },
    )
    assert result["engine"] == "BLENDER_EEVEE"
    assert result["resolution"] == [320, 180, 100]
    assert result["samples"] == 4
    assert result["fps"] == 24
    assert result["frame_start"] == 1
    assert result["frame_end"] == 48
    assert result["frame_step"] == 2
    assert result["file_format"] == "PNG"
    assert result["color_mode"] == "RGB"
    assert result["film_transparent"] is False
    assert result["view_transform"] == "AgX"
    assert result["look"] == "AgX - Medium High Contrast"
    assert result["exposure"] == pytest.approx(0.5)
    assert result["gamma"] == pytest.approx(1.0)
    assert result["use_shadows"] is True


def test_configure_rejects_invalid_enum_values(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("render.configure", {"view_transform": "NotATransform"})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("render.configure", {"look": "Definitely Not A Look"})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR
    available = exc_info.value.details.get("available") or []
    assert available, "error should list the valid looks"
    assert any(value.lower() == "none" for value in available)


def test_configure_cycles_samples_and_switch_back(client: BlenderClient) -> None:
    cycles = client.call("render.configure", {"engine": "CYCLES", "samples": 6})
    assert cycles["engine"] == "CYCLES"
    assert cycles["samples"] == 6

    eevee = client.call("render.configure", {"engine": "BLENDER_EEVEE", "samples": 3})
    assert eevee["engine"] == "BLENDER_EEVEE"
    assert eevee["samples"] == 3


def test_preview_renders_tiny_png_and_restores_settings(
    client: BlenderClient, lit_scene_path: Path, tmp_path: Path
) -> None:
    client.call("session.open", {"path": str(lit_scene_path)})
    client.call(
        "render.configure",
        {"engine": "BLENDER_EEVEE", "width": 256, "height": 144, "percentage": 100, "samples": 8},
    )

    out = tmp_path / "preview_override.png"
    result = client.call(
        "render.preview",
        {"frame": 1, "width": 160, "height": 90, "samples": 2, "out": str(out)},
    )

    assert Path(result["path"]) == out
    assert out.is_file() and out.stat().st_size > 0
    assert result["path"] == str(out)
    assert result["frame"] == 1
    assert (result["width"], result["height"]) == (160, 90)
    assert result["bytes"] == out.stat().st_size
    assert result["render_ms"] >= 0.0
    assert set(result["stats"]) >= {"width", "height", "mean_luma", "is_blank"}
    assert result["stats"]["is_blank"] is False
    assert result["stats"]["max_luma"] > 0.05

    with Image.open(out) as image:
        assert image.format == "PNG"
        assert image.size == (160, 90)

    # Preview must restore the configured scene settings: a plain render.frame
    # should now use the 256x144 / 8-sample configuration again.
    restored_out = tmp_path / "restored_settings.png"
    frame = client.call("render.frame", {"frame": 1, "out": str(restored_out)})
    assert (frame["width"], frame["height"]) == (256, 144)
    assert frame["stats"]["is_blank"] is False


def test_preview_default_output_path(client: BlenderClient, lit_scene_path: Path) -> None:
    client.call("session.open", {"path": str(lit_scene_path)})
    result = client.call("render.preview", {"width": 160, "height": 90, "samples": 2})
    path = Path(result["path"])
    assert path.is_file()
    assert path.suffix == ".png"
    assert "blender-agent" in str(path)
    assert (result["width"], result["height"]) == (160, 90)
    assert result["stats"]["is_blank"] is False


def test_render_frame_overrides_jpeg_and_default_path(
    client: BlenderClient, lit_scene_path: Path, tmp_path: Path
) -> None:
    client.call("session.open", {"path": str(lit_scene_path)})

    jpeg_out = tmp_path / "shot.jpg"
    result = client.call(
        "render.frame",
        {
            "frame": 2,
            "out": str(jpeg_out),
            "width": 160,
            "height": 90,
            "samples": 2,
            "engine": "BLENDER_EEVEE",
            "file_format": "JPEG",
        },
    )
    assert Path(result["path"]) == jpeg_out
    assert jpeg_out.is_file() and jpeg_out.stat().st_size > 0
    assert result["frame"] == 2
    assert (result["width"], result["height"]) == (160, 90)

    with Image.open(jpeg_out) as image:
        assert image.format == "JPEG"
        assert image.size == (160, 90)

    auto = client.call("render.frame", {"frame": 3})
    auto_path = Path(auto["path"])
    assert auto_path.is_file()
    assert auto_path.name == "frame_0003.png"
    assert auto["stats"]["is_blank"] is False

    directory_out = client.call("render.frame", {"frame": 1, "out": str(tmp_path)})
    assert Path(directory_out["path"]).parent == tmp_path
    assert Path(directory_out["path"]).name == "frame_0001.png"


def test_render_without_camera_returns_invalid_state(client: BlenderClient) -> None:
    # The client fixture resets to an empty factory scene with no camera.
    for cmd in ("render.preview", "render.frame"):
        with pytest.raises(BlenderRPCError) as exc_info:
            client.call(cmd, {})
        assert exc_info.value.code == ErrorCode.INVALID_STATE
