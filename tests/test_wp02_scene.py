"""WP-02 integration tests: scene.inspect, scene.object_inspect and scene.validate."""

from __future__ import annotations

import subprocess
import textwrap
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY


def _run_fixture(tmp_path: Path, body: str, name: str) -> Path:
    """Build a fixture .blend with a separate factory-startup Blender process."""
    out = tmp_path / name
    script = tmp_path / f"{name}.py"
    script.write_text(
        textwrap.dedent(body).strip()
        + "\n"
        + f"bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n",
        encoding="utf-8",
    )
    subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python", str(script)],
        check=True,
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert out.is_file()
    return out


_CUBE_VERTS = """[
        (0.0, 0.0, 0.0), (2.0, 0.0, 0.0), (0.0, 2.0, 0.0), (2.0, 2.0, 0.0),
        (0.0, 0.0, 2.0), (2.0, 0.0, 2.0), (0.0, 2.0, 2.0), (2.0, 2.0, 2.0),
    ]"""
_CUBE_FACES = "[(0, 1, 3, 2), (4, 6, 7, 5), (0, 2, 6, 4), (1, 5, 7, 3), (0, 4, 5, 1), (2, 3, 7, 6)]"

_POPULATED_FIXTURE = f"""
import bpy

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene


def add_mesh(name, verts, faces):
    mesh = bpy.data.meshes.new(name + "Mesh")
    mesh.from_pydata(verts, [], faces)
    mesh.update()
    mesh.uv_layers.new(name="UVMap")
    obj = bpy.data.objects.new(name, mesh)
    scene.collection.objects.link(obj)
    return obj, mesh


cube, cube_mesh = add_mesh("Cube", {_CUBE_VERTS}, {_CUBE_FACES})
red = bpy.data.materials.new("RedMat")
cube_mesh.materials.append(red)

hollow, _ = add_mesh("HollowMesh", [], [])

rig = bpy.data.objects.new("Rig", None)
scene.collection.objects.link(rig)
rig["ctrl"] = 0.0
rig.id_properties_ui("ctrl").update(
    min=-1.0, max=1.0, soft_min=-0.8, soft_max=0.8, description="Jaw control"
)

camera_data = bpy.data.cameras.new("Cam")
camera = bpy.data.objects.new("Cam", camera_data)
scene.collection.objects.link(camera)
camera.location = (7.0, -7.0, 5.0)
scene.camera = camera

light_data = bpy.data.lights.new("KeyLight", type="AREA")
light_data.energy = 100.0
light = bpy.data.objects.new("KeyLight", light_data)
scene.collection.objects.link(light)
light.location = (4.0, -4.0, 6.0)

driver_fcurve = cube.driver_add("rotation_euler", 0)
driver = driver_fcurve.driver
driver.type = "SCRIPTED"
variable = driver.variables.new()
variable.name = "ctrl"
variable.type = "SINGLE_PROP"
variable.targets[0].id = rig
variable.targets[0].data_path = '["ctrl"]'
driver.expression = "ctrl * 0.45"

cube.location = (0.0, 0.0, 0.0)
cube.keyframe_insert("location", frame=1)
cube.location = (10.0, 0.0, 0.0)
cube.keyframe_insert("location", frame=10)
cube.location = (0.0, 0.0, 0.0)

scene.world = bpy.data.worlds.new("World")
scene.frame_start = 1
scene.frame_end = 20
scene.render.fps = 24
scene.render.engine = "BLENDER_EEVEE"
scene.render.resolution_x = 320
scene.render.resolution_y = 180
scene.render.resolution_percentage = 100
scene.eevee.taa_render_samples = 4
scene.frame_set(1)
"""

_HEALTHY_FIXTURE = f"""
import bpy

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene

mesh = bpy.data.meshes.new("FloorMesh")
mesh.from_pydata({_CUBE_VERTS}, [], {_CUBE_FACES})
mesh.update()
floor = bpy.data.objects.new("Floor", mesh)
scene.collection.objects.link(floor)

camera_data = bpy.data.cameras.new("Cam")
camera = bpy.data.objects.new("Cam", camera_data)
scene.collection.objects.link(camera)
camera.location = (7.0, -7.0, 5.0)
scene.camera = camera

scene.world = bpy.data.worlds.new("World")
scene.render.engine = "BLENDER_EEVEE"
scene.render.resolution_x = 320
scene.render.resolution_y = 180
scene.render.resolution_percentage = 100
scene.eevee.taa_render_samples = 4
"""

_PROBLEM_FIXTURE = f"""
import bpy

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene

mesh = bpy.data.meshes.new("CubeMesh")
mesh.from_pydata({_CUBE_VERTS}, [], {_CUBE_FACES})
mesh.update()
cube = bpy.data.objects.new("Cube", mesh)
scene.collection.objects.link(cube)

hollow_mesh = bpy.data.meshes.new("HollowMeshMesh")
hollow_mesh.from_pydata([], [], [])
hollow_mesh.update()
hollow = bpy.data.objects.new("HollowMesh", hollow_mesh)
scene.collection.objects.link(hollow)

rig = bpy.data.objects.new("Rig", None)
scene.collection.objects.link(rig)
rig.scale = (1.0, 0.0, 1.0)
rig["ctrl"] = 0.0

dead_data = bpy.data.lights.new("DeadLight", type="POINT")
dead_data.energy = 0.0
dead = bpy.data.objects.new("DeadLight", dead_data)
scene.collection.objects.link(dead)

unsafe = cube.driver_add("rotation_euler", 0).driver
unsafe.expression = "__import__('os').getpid()"
broken = cube.driver_add("rotation_euler", 1).driver
broken.expression = "1 +"

missing = bpy.data.images.new("MissingTex", 4, 4)
missing.source = "FILE"
missing.filepath = "/nonexistent/blender-agent/wp02-missing.png"
missing.use_fake_user = True

scene.camera = None
scene.world = bpy.data.worlds.new("World")
scene.render.engine = "BLENDER_EEVEE"
scene.render.resolution_x = 320
scene.render.resolution_y = 180
scene.render.resolution_percentage = 100
scene.eevee.taa_render_samples = 4
"""


@pytest.fixture()
def populated_scene(client: BlenderClient, tmp_path: Path) -> BlenderClient:
    path = _run_fixture(tmp_path, _POPULATED_FIXTURE, "populated.blend")
    client.call("session.open", {"path": str(path)})
    return client


@pytest.fixture()
def healthy_scene(client: BlenderClient, tmp_path: Path) -> BlenderClient:
    path = _run_fixture(tmp_path, _HEALTHY_FIXTURE, "healthy.blend")
    client.call("session.open", {"path": str(path)})
    return client


@pytest.fixture()
def problem_scene(client: BlenderClient, tmp_path: Path) -> BlenderClient:
    path = _run_fixture(tmp_path, _PROBLEM_FIXTURE, "problem.blend")
    client.call("session.open", {"path": str(path)})
    return client


def test_inspect_empty_scene(client: BlenderClient) -> None:
    result = client.call("scene.inspect")
    assert result["scene_name"] == "Scene"
    assert result["frame_current"] == 1
    assert result["frame_start"] == 1
    assert result["frame_end"] == 120
    assert result["fps"] == 24
    assert result["engine"] == "BLENDER_EEVEE"
    assert result["resolution"] == [320, 180, 100]
    assert result["samples"] == 4
    assert result["camera"] is None
    assert result["world"] == "World"
    assert result["materials"] == []
    assert result["objects"] == []
    assert result["objects_total"] == 0
    assert len(result["collections"]) == 1
    assert result["collections"][0]["name"] == "Scene Collection"


def test_inspect_populated_scene(populated_scene: BlenderClient) -> None:
    result = populated_scene.call("scene.inspect")
    assert result["scene_name"] == "Scene"
    assert result["camera"] == "Cam"
    assert result["world"] == "World"
    assert result["frame_start"] == 1
    assert result["frame_end"] == 20
    assert result["fps"] == 24
    assert result["samples"] == 4
    assert result["resolution"] == [320, 180, 100]
    assert result["materials"] == ["RedMat"]
    assert result["objects_total"] == 5
    names = [obj["name"] for obj in result["objects"]]
    assert names == ["Cube", "HollowMesh", "Rig", "Cam", "KeyLight"]

    cube = next(obj for obj in result["objects"] if obj["name"] == "Cube")
    assert cube["type"] == "MESH"
    assert cube["parent"] is None
    assert cube["hide_render"] is False
    assert cube["location"] == [0.0, 0.0, 0.0]
    assert cube["rotation_euler"] == [0.0, 0.0, 0.0]
    assert cube["scale"] == [1.0, 1.0, 1.0]
    assert cube["modifiers"] == []
    assert cube["constraints"] == []
    assert cube["materials"] == ["RedMat"]
    assert cube["custom_props"] == {}
    assert "world_bbox" not in cube

    rig = next(obj for obj in result["objects"] if obj["name"] == "Rig")
    assert rig["type"] == "EMPTY"
    assert rig["custom_props"] == {"ctrl": 0.0}

    camera = next(obj for obj in result["objects"] if obj["name"] == "Cam")
    assert camera["type"] == "CAMERA"
    light = next(obj for obj in result["objects"] if obj["name"] == "KeyLight")
    assert light["type"] == "LIGHT"


def test_inspect_filters(populated_scene: BlenderClient) -> None:
    meshes = populated_scene.call("scene.inspect", {"type_filter": ["MESH"]})
    assert [obj["name"] for obj in meshes["objects"]] == ["Cube", "HollowMesh"]
    assert meshes["objects_total"] == 5

    lights = populated_scene.call("scene.inspect", {"type_filter": "light"})
    assert [obj["name"] for obj in lights["objects"]] == ["KeyLight"]

    prefixed = populated_scene.call("scene.inspect", {"name_prefix": "C"})
    assert [obj["name"] for obj in prefixed["objects"]] == ["Cube", "Cam"]

    limited = populated_scene.call("scene.inspect", {"limit": 2})
    assert [obj["name"] for obj in limited["objects"]] == ["Cube", "HollowMesh"]

    none = populated_scene.call("scene.inspect", {"type_filter": ["ARMATURE"]})
    assert none["objects"] == []
    assert none["objects_total"] == 5


def test_inspect_include_bounds(populated_scene: BlenderClient) -> None:
    result = populated_scene.call("scene.inspect", {"include_bounds": True})
    for obj in result["objects"]:
        assert "world_bbox" in obj
        assert len(obj["world_bbox"]["corners"]) == 8

    cube = next(obj for obj in result["objects"] if obj["name"] == "Cube")
    bbox = cube["world_bbox"]
    assert bbox["min"] == [0.0, 0.0, 0.0]
    assert bbox["max"] == [2.0, 2.0, 2.0]
    assert bbox["center"] == [1.0, 1.0, 1.0]
    assert bbox["dimensions"] == [2.0, 2.0, 2.0]

    rig = next(obj for obj in result["objects"] if obj["name"] == "Rig")
    assert rig["world_bbox"]["dimensions"] == [0.0, 0.0, 0.0]


def test_object_inspect_cube(populated_scene: BlenderClient) -> None:
    result = populated_scene.call("scene.object_inspect", {"name": "Cube"})
    assert result["name"] == "Cube"
    assert result["type"] == "MESH"
    assert result["frame"] == 1
    assert result["parent"] is None
    assert result["hide_render"] is False
    assert result["hide_viewport"] is False
    assert result["transform"]["location"] == [0.0, 0.0, 0.0]
    assert result["transform"]["rotation_euler"] == [0.0, 0.0, 0.0]
    assert result["transform"]["rotation_degrees"] == [0.0, 0.0, 0.0]
    assert result["transform"]["rotation_mode"] == "XYZ"
    assert result["transform"]["scale"] == [1.0, 1.0, 1.0]
    assert len(result["world_matrix"]) == 4
    assert all(len(row) == 4 for row in result["world_matrix"])
    assert result["world_matrix"][3] == [0.0, 0.0, 0.0, 1.0]
    assert result["world_bbox"]["dimensions"] == [2.0, 2.0, 2.0]
    assert result["mesh"] == {"verts": 8, "edges": 12, "polys": 6, "has_uv": True}
    assert result["custom_props"] == {}
    assert result["modifiers"] == []
    assert result["constraints"] == []
    assert result["materials"] == ["RedMat"]

    assert len(result["drivers"]) == 1
    driver = result["drivers"][0]
    assert driver["source"] == "object"
    assert driver["data_path"] == "rotation_euler"
    assert driver["index"] == 0
    assert driver["expression"] == "ctrl * 0.45"
    assert driver["is_simple_expression"] is True
    assert driver["is_valid"] is True
    assert len(driver["variables"]) == 1
    variable = driver["variables"][0]
    assert variable["name"] == "ctrl"
    assert variable["type"] == "SINGLE_PROP"
    assert variable["targets"][0]["id"] == "Rig"
    assert variable["targets"][0]["data_path"] == '["ctrl"]'

    fcurves = {(f["data_path"], f["index"]): f for f in result["fcurves"]}
    assert set(fcurves) == {("location", 0), ("location", 1), ("location", 2)}
    for fcurve in fcurves.values():
        assert fcurve["keyframe_count"] == 2
        assert fcurve["modifiers"] == []


def test_object_inspect_custom_prop_metadata(populated_scene: BlenderClient) -> None:
    result = populated_scene.call("scene.object_inspect", {"name": "Rig"})
    assert result["type"] == "EMPTY"
    assert result["mesh"] is None
    assert result["materials"] == []
    assert result["drivers"] == []
    assert result["fcurves"] == []
    prop = result["custom_props"]["ctrl"]
    assert prop["value"] == 0.0
    assert prop["min"] == -1.0
    assert prop["max"] == 1.0
    assert prop["soft_min"] == -0.8
    assert prop["soft_max"] == 0.8
    assert prop["description"] == "Jaw control"
    assert prop["default"] == 0.0


def test_object_inspect_frame_restores_scene(populated_scene: BlenderClient) -> None:
    before = populated_scene.call("scene.inspect")
    assert before["frame_current"] == 1

    result = populated_scene.call("scene.object_inspect", {"name": "Cube", "frame": 10})
    assert result["frame"] == 10
    assert result["transform"]["location"] == [10.0, 0.0, 0.0]
    assert result["world_bbox"]["min"] == [10.0, 0.0, 0.0]
    assert result["world_bbox"]["max"] == [12.0, 2.0, 2.0]

    after = populated_scene.call("scene.inspect")
    assert after["frame_current"] == 1


def test_object_inspect_missing_object(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("scene.object_inspect", {"name": "DoesNotExist"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND


def test_validate_healthy_scene(healthy_scene: BlenderClient) -> None:
    result = healthy_scene.call("scene.validate")
    assert result["ok"] is True
    assert result["error_count"] == 0
    assert result["warning_count"] == 0
    assert result["issues"] == []


def test_validate_reports_problems(problem_scene: BlenderClient) -> None:
    result = problem_scene.call("scene.validate")
    assert result["ok"] is False
    assert result["error_count"] >= 1
    assert result["warning_count"] >= 1

    issues = result["issues"]
    codes = {issue["code"] for issue in issues}
    assert {
        "missing_camera",
        "non_simple_driver",
        "invalid_driver",
        "zero_energy_light",
        "empty_mesh",
        "missing_image",
        "zero_scale",
    } <= codes

    for issue in issues:
        assert issue["severity"] in {"error", "warning"}
        assert isinstance(issue["message"], str) and issue["message"]
        assert issue["object"] is None or isinstance(issue["object"], str)

    severity = {issue["code"]: issue["severity"] for issue in issues}
    assert severity["missing_camera"] == "error"
    assert severity["invalid_driver"] == "error"
    assert severity["non_simple_driver"] == "warning"
    assert severity["zero_energy_light"] == "warning"
    assert severity["empty_mesh"] == "warning"
    assert severity["missing_image"] == "warning"
    assert severity["zero_scale"] == "warning"
    assert any(issue["object"] == "DeadLight" for issue in issues)
    assert any(issue["object"] == "HollowMesh" for issue in issues)
    assert any(issue["object"] == "Rig" and issue["code"] == "zero_scale" for issue in issues)
    assert any(issue["object"] == "MissingTex" for issue in issues)


@pytest.mark.parametrize("command", ["scene.inspect", "scene.object_inspect", "scene.validate"])
def test_scene_specs_are_well_formed(command: str) -> None:
    spec = SPEC_REGISTRY.get(command)
    assert spec is not None
    assert spec.category == "scene"
    assert spec.summary
    assert spec.description
    assert spec.examples
    assert spec.mutating is False
    assert spec.returns_image is False
    assert spec.params_schema["type"] == "object"
    assert spec.result_schema["type"] == "object"
