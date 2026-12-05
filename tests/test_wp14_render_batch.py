"""WP-14 integration tests: render.contact_sheet and render.sequence."""

from __future__ import annotations

import shutil
import subprocess
from pathlib import Path

import pytest
from PIL import Image, ImageStat

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode


_FIXTURE_CODE = """
import math
import bpy
from mathutils import Vector

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene

bpy.ops.mesh.primitive_uv_sphere_add(segments=24, ring_count=12, radius=1.0)
sphere = bpy.context.object
sphere.name = "Sphere"
mat = bpy.data.materials.new("SphereMat")
mat.use_nodes = True
bsdf = mat.node_tree.nodes.get("Principled BSDF")
bsdf.inputs["Base Color"].default_value = (0.9, 0.3, 0.15, 1.0)
bsdf.inputs["Roughness"].default_value = 0.45
sphere.data.materials.append(mat)

if __WITH_CAMERA__:
    light_data = bpy.data.lights.new("Key", type="AREA")
    light_data.energy = 800.0
    light_data.size = 5.0
    light = bpy.data.objects.new("Key", light_data)
    scatter_collection = scene.collection
    scatter_collection.objects.link(light)
    light.location = (3.0, -3.0, 4.0)
    direction = Vector((0.0, 0.0, 0.0)) - light.location
    light.rotation_euler = direction.to_track_quat("-Z", "Y").to_euler()

    cam_data = bpy.data.cameras.new("Camera")
    cam_data.lens = 45.0
    cam = bpy.data.objects.new("Camera", cam_data)
    scatter_collection.objects.link(cam)
    cam.location = (4.0, -4.0, 2.8)
    look = Vector((0.0, 0.0, 0.0)) - cam.location
    cam.rotation_euler = look.to_track_quat("-Z", "Y").to_euler()
    scene.camera = cam

world = bpy.data.worlds.new("World")
scene.world = world
world.use_nodes = True
background = world.node_tree.nodes.get("Background")
background.inputs[0].default_value = (0.04, 0.045, 0.06, 1.0)
background.inputs[1].default_value = 1.0

scene.render.engine = "BLENDER_EEVEE"
scene.render.resolution_x = 160
scene.render.resolution_y = 90
scene.render.resolution_percentage = 100
scene.eevee.taa_render_samples = 2
scene.render.image_settings.file_format = "PNG"
scene.render.image_settings.color_mode = "RGB"
scene.view_settings.view_transform = "AgX"
scene.frame_start = 1
scene.frame_end = 4
scene.render.filepath = "__OUT__/frame_"
bpy.ops.wm.save_as_mainfile(filepath="__BLEND__")
"""


def _make_fixture_blend(path: Path, out_dir: Path, with_camera: bool = True) -> None:
    code = (
        _FIXTURE_CODE.replace("__WITH_CAMERA__", "True" if with_camera else "False")
        .replace("__OUT__", str(out_dir))
        .replace("__BLEND__", str(path))
    )
    subprocess.run(
        [
            find_blender_binary(),
            "-b",
            "--factory-startup",
            "--python-expr",
            code,
        ],
        check=True,
        capture_output=True,
        timeout=180,
    )
    assert path.is_file()


@pytest.fixture(scope="module")
def fixture_blend(tmp_path_factory: pytest.TempPathFactory) -> Path:
    base = tmp_path_factory.mktemp("wp14-fixture")
    out_dir = base / "fixture-out"
    out_dir.mkdir()
    path = base / "fixture.blend"
    _make_fixture_blend(path, out_dir, with_camera=True)
    return path


@pytest.fixture(scope="module")
def fixture_blend_no_camera(tmp_path_factory: pytest.TempPathFactory) -> Path:
    base = tmp_path_factory.mktemp("wp14-fixture-nocam")
    out_dir = base / "fixture-out"
    out_dir.mkdir()
    path = base / "no_camera.blend"
    _make_fixture_blend(path, out_dir, with_camera=False)
    return path


def _open(client: BlenderClient, blend: Path) -> None:
    client.call("session.open", {"path": str(blend)})


def _assert_render_image(path: Path, width: int, height: int) -> Image.Image:
    assert path.is_file(), f"missing render: {path}"
    assert path.stat().st_size > 500, f"suspiciously small render: {path}"
    with Image.open(path) as image:
        rgb = image.convert("RGB")
        assert rgb.size == (width, height)
    stats = ImageStat.Stat(rgb)
    assert max(channel[1] for channel in stats.extrema) > 20, "render is black"
    assert max(stats.stddev) > 2.0, "render is blank"
    return rgb


def test_contact_sheet_2x2_grid(client: BlenderClient, fixture_blend: Path, tmp_path: Path) -> None:
    _open(client, fixture_blend)
    out = tmp_path / "sheet.png"
    result = client.call(
        "render.contact_sheet",
        {
            "frames": [1, 2, 3, 4],
            "tile_width": 160,
            "tile_height": 90,
            "samples": 2,
            "out": str(out),
        },
    )

    assert Path(result["path"]) == out.resolve()
    assert result["frames"] == [1, 2, 3, 4]
    assert result["cols"] == 2
    assert result["rows"] == 2
    assert result["width"] == 2 * 160 + 3 * 2
    assert result["height"] == 2 * 90 + 3 * 2
    assert result["bytes"] == out.stat().st_size
    assert result["bytes"] > 1000
    assert result["frame_ms"] >= 0
    assert len(result["frame_times_ms"]) == 4
    assert result["total_ms"] >= result["frame_ms"]

    pixels = _assert_render_image(out, result["width"], result["height"])

    # Dark gutters separate the tiles.
    assert max(pixels.getpixel((0, 0))) < 40

    # The top-left tile carries a crisp bright F001 pixel-font label.
    label_area = pixels.crop((2, 2, 120, 40))
    data = label_area.load()
    label_pixels = 0
    for y in range(label_area.height):
        for x in range(label_area.width):
            r, g, b = data[x, y]
            if r > 200 and g > 170 and b < 210:
                label_pixels += 1
    assert label_pixels > 20


def test_contact_sheet_count_samples_scene_range(
    client: BlenderClient, fixture_blend: Path, tmp_path: Path
) -> None:
    _open(client, fixture_blend)
    result = client.call(
        "render.contact_sheet",
        {
            "count": 2,
            "frame_start": 1,
            "frame_end": 4,
            "tile_width": 160,
            "tile_height": 90,
            "samples": 2,
            "out": str(tmp_path / "sampled.png"),
        },
    )
    assert result["frames"] == [1, 4]
    assert result["cols"] == 2
    assert result["rows"] == 1
    _assert_render_image(Path(result["path"]), result["width"], result["height"])


def test_sequence_warm_daemon_chunks(
    client: BlenderClient, fixture_blend: Path, tmp_path: Path
) -> None:
    _open(client, fixture_blend)
    out_dir = tmp_path / "sequence-warm"
    params = {
        "frame_start": 1,
        "frame_end": 4,
        "step": 1,
        "out_dir": str(out_dir),
        "chunk_size": 2,
        "workers": 1,
        "width": 160,
        "height": 90,
        "samples": 2,
    }
    has_ffmpeg = shutil.which("ffmpeg") is not None
    video_path = tmp_path / "sequence-warm.mp4"
    if has_ffmpeg:
        params["encode_mp4"] = str(video_path)

    result = client.call("render.sequence", params)

    assert result["out_dir"] == str(out_dir.resolve())
    assert result["frames_rendered"] == 4
    assert [Path(p).name for p in result["frame_files"]] == [
        "frame_0001.png",
        "frame_0002.png",
        "frame_0003.png",
        "frame_0004.png",
    ]
    assert [(c["start"], c["end"]) for c in result["chunks"]] == [(1, 2), (3, 4)]
    assert all(c["ms"] >= 0 for c in result["chunks"])
    assert result["total_ms"] >= 0
    for frame_file in result["frame_files"]:
        _assert_render_image(Path(frame_file), 160, 90)

    if has_ffmpeg:
        assert result["video_path"] == str(video_path)
        assert video_path.is_file()
        assert video_path.stat().st_size > 500
    else:
        assert result["video_path"] is None


def test_sequence_parallel_workers(
    client: BlenderClient, fixture_blend: Path, tmp_path: Path
) -> None:
    _open(client, fixture_blend)
    out_dir = tmp_path / "sequence-parallel"
    result = client.call(
        "render.sequence",
        {
            "frame_start": 1,
            "frame_end": 4,
            "out_dir": str(out_dir),
            "chunk_size": 2,
            "workers": 2,
            "width": 160,
            "height": 90,
            "samples": 2,
        },
    )

    assert result["frames_rendered"] == 4
    assert len(result["chunks"]) == 2
    assert [(c["start"], c["end"]) for c in result["chunks"]] == [(1, 2), (3, 4)]
    for frame in range(1, 5):
        _assert_render_image(out_dir / f"frame_{frame:04d}.png", 160, 90)
    assert sorted(Path(p).name for p in result["frame_files"]) == [
        "frame_0001.png",
        "frame_0002.png",
        "frame_0003.png",
        "frame_0004.png",
    ]


def test_sequence_step_and_chunk_boundaries(
    client: BlenderClient, fixture_blend: Path, tmp_path: Path
) -> None:
    _open(client, fixture_blend)
    out_dir = tmp_path / "sequence-step"
    result = client.call(
        "render.sequence",
        {
            "frame_start": 1,
            "frame_end": 7,
            "step": 2,
            "out_dir": str(out_dir),
            "chunk_size": 2,
            "workers": 1,
            "width": 160,
            "height": 90,
            "samples": 2,
        },
    )
    assert [Path(p).name for p in result["frame_files"]] == [
        "frame_0001.png",
        "frame_0003.png",
        "frame_0005.png",
        "frame_0007.png",
    ]
    assert result["frames_rendered"] == 4
    assert [(c["start"], c["end"]) for c in result["chunks"]] == [(1, 3), (5, 7)]
    for frame in (1, 3, 5, 7):
        _assert_render_image(out_dir / f"frame_{frame:04d}.png", 160, 90)


def test_render_requires_camera(
    client: BlenderClient, fixture_blend_no_camera: Path, tmp_path: Path
) -> None:
    _open(client, fixture_blend_no_camera)
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "render.contact_sheet",
            {"frames": [1], "tile_width": 160, "tile_height": 90, "samples": 2},
        )
    assert exc_info.value.code == ErrorCode.INVALID_STATE

    with pytest.raises(BlenderRPCError) as exc_info2:
        client.call(
            "render.sequence",
            {"frame_start": 1, "frame_end": 2, "out_dir": str(tmp_path / "nope")},
        )
    assert exc_info2.value.code == ErrorCode.INVALID_STATE
