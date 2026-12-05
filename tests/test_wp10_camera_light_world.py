"""WP-10 integration tests: camera.configure, light.configure, and world.configure."""

from __future__ import annotations

import json
import math
import subprocess
import textwrap
from pathlib import Path
from typing import Any

import pytest
from PIL import Image

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY
from blender_agent_spec.schema import validate_params

WP10_COMMANDS = ("camera.configure", "light.configure", "world.configure")


def _blender_json(code: str, blend: Path | None = None) -> dict[str, Any]:
    """Run an expression in stock Blender and return the JSON assigned to 'result'."""
    preamble = "import bpy, json, math, mathutils\n"
    if blend is not None:
        preamble += f"bpy.ops.wm.open_mainfile(filepath={str(blend)!r}, load_ui=False)\n"
    full = preamble + textwrap.dedent(code) + "\nprint('__BA_RESULT__' + json.dumps(result))\n"
    proc = subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python-expr", full],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert proc.returncode == 0, (proc.stdout[-2000:], proc.stderr[-3000:])
    lines = [line for line in proc.stdout.splitlines() if line.startswith("__BA_RESULT__")]
    assert lines, (proc.stdout[-2000:], proc.stderr[-3000:])
    return json.loads(lines[-1][len("__BA_RESULT__") :])


def _save_and_inspect(client: BlenderClient, tmp_path: Path, code: str) -> dict[str, Any]:
    blend = tmp_path / "inspect.blend"
    client.call("session.save", {"path": str(blend)})
    return _blender_json(code, blend)


def _make_fixture(tmp_path: Path, body: str, name: str = "fixture.blend") -> Path:
    out = tmp_path / name
    code = (
        "import bpy\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        f"{textwrap.dedent(body)}\n"
        f"bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    )
    proc = subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python-expr", code],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert proc.returncode == 0, (proc.stdout[-2000:], proc.stderr[-3000:])
    assert out.is_file()
    return out


def test_wp10_specs_are_complete_and_examples_validate(client: BlenderClient) -> None:
    info = client.call("session.info")
    for command in WP10_COMMANDS:
        spec = SPEC_REGISTRY.get(command)
        assert spec is not None, command
        assert spec.summary
        assert spec.description
        assert spec.examples, f"{command} needs at least one example"
        assert spec.mutating is True
        assert command in info["commands"]
        for example in spec.examples:
            assert validate_params(example["params"], spec.params_schema) == [], (
                command,
                example,
            )


def test_camera_configure_create_look_at_and_dof(client: BlenderClient, tmp_path: Path) -> None:
    result = client.call(
        "camera.configure",
        {
            "name": "HeroCam",
            "location": [7.0, -7.0, 5.0],
            "look_at": [0.0, 0.0, 1.0],
            "lens": 50.0,
            "sensor_width": 36.0,
            "clip_start": 0.1,
            "clip_end": 250.0,
            "shift_x": 0.05,
            "shift_y": -0.02,
            "dof": {"enabled": True, "focus_distance": 8.5, "aperture_fstop": 2.8},
        },
    )
    assert result["name"] == "HeroCam"
    assert result["camera"] == "HeroCam"
    assert result["created"] is True
    assert result["active"] is True
    assert result["type"] == "PERSP"
    assert result["lens"] == pytest.approx(50.0)
    assert result["sensor_width"] == pytest.approx(36.0)
    assert result["clip_start"] == pytest.approx(0.1)
    assert result["clip_end"] == pytest.approx(250.0)
    assert result["shift_x"] == pytest.approx(0.05)
    assert result["shift_y"] == pytest.approx(-0.02)
    assert result["dof"] == {
        "enabled": True,
        "focus_distance": pytest.approx(8.5),
        "focus_object": None,
        "aperture_fstop": pytest.approx(2.8),
    }

    state = _save_and_inspect(
        client,
        tmp_path,
        """
        obj = bpy.data.objects["HeroCam"]
        cam = obj.data
        forward = (
            obj.matrix_world.to_quaternion() @ mathutils.Vector((0.0, 0.0, -1.0))
        ).normalized()
        expected = (
            mathutils.Vector((0.0, 0.0, 1.0)) - obj.location
        ).normalized()
        result = {
            "scene_camera": bpy.context.scene.camera.name if bpy.context.scene.camera else None,
            "object_type": obj.type,
            "camera_type": cam.type,
            "lens": cam.lens,
            "sensor_width": cam.sensor_width,
            "clip_start": cam.clip_start,
            "clip_end": cam.clip_end,
            "shift_x": cam.shift_x,
            "shift_y": cam.shift_y,
            "dof_enabled": cam.dof.use_dof,
            "focus_distance": cam.dof.focus_distance,
            "focus_object": cam.dof.focus_object.name if cam.dof.focus_object else None,
            "aperture_fstop": cam.dof.aperture_fstop,
            "location": list(obj.location),
            "look_dot": forward.dot(expected),
        }
        """,
    )
    assert state["scene_camera"] == "HeroCam"
    assert state["object_type"] == "CAMERA"
    assert state["camera_type"] == "PERSP"
    assert state["lens"] == pytest.approx(50.0)
    assert state["clip_start"] == pytest.approx(0.1)
    assert state["clip_end"] == pytest.approx(250.0)
    assert state["dof_enabled"] is True
    assert state["focus_distance"] == pytest.approx(8.5)
    assert state["aperture_fstop"] == pytest.approx(2.8)
    assert state["look_dot"] > 0.99999


def test_camera_configure_update_ortho_focus_object_and_active_toggle(
    client: BlenderClient,
) -> None:
    client.call(
        "camera.configure",
        {"name": "HeroCam", "location": [5.0, 0.0, 2.0], "look_at": [0.0, 0.0, 1.0]},
    )
    updated = client.call(
        "camera.configure",
        {
            "name": "HeroCam",
            "type": "ORTHO",
            "ortho_scale": 12.0,
            "clip_start": 0.5,
            "clip_end": 60.0,
            "dof": {"enabled": True, "focus_object": "HeroCam", "aperture_fstop": 4.0},
        },
    )
    assert updated["created"] is False
    assert updated["active"] is True
    assert updated["type"] == "ORTHO"
    assert updated["ortho_scale"] == pytest.approx(12.0)
    assert updated["dof"]["focus_object"] == "HeroCam"

    second = client.call(
        "camera.configure",
        {"name": "SecondCam", "location": [-4.0, 2.0, 2.0], "set_active": False},
    )
    assert second["created"] is True
    assert second["active"] is False

    promoted = client.call("camera.configure", {"name": "SecondCam", "set_active": True})
    assert promoted["active"] is True
    assert promoted["created"] is False

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("camera.configure", {"name": "GhostCam", "create_if_missing": False})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("camera.configure", {"name": "HeroCam", "clip_end": 0.05})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "camera.configure",
            {"name": "HeroCam", "location": [0.0, 0.0, 0.0], "look_at": [0.0, 0.0, 0.0]},
        )
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "camera.configure",
            {"name": "HeroCam", "dof": {"focus_object": "MissingFocus"}},
        )
    assert exc_info.value.code == ErrorCode.NOT_FOUND


def test_camera_configure_rejects_non_camera_object(
    client: BlenderClient, tmp_path: Path
) -> None:
    fixture = _make_fixture(
        tmp_path,
        """
        mesh = bpy.data.meshes.new("PropMesh")
        obj = bpy.data.objects.new("Prop", mesh)
        bpy.context.scene.collection.objects.link(obj)
        """,
    )
    client.call("session.open", {"path": str(fixture)})
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("camera.configure", {"name": "Prop"})
    assert exc_info.value.code == ErrorCode.INVALID_STATE
    assert exc_info.value.details["type"] == "MESH"


def test_light_configure_area_spot_sun_point(client: BlenderClient, tmp_path: Path) -> None:
    area = client.call(
        "light.configure",
        {
            "name": "KeyArea",
            "light_type": "AREA",
            "location": [3.0, -3.0, 4.0],
            "look_at": [0.0, 0.0, 1.0],
            "energy": 500.0,
            "color": [1.0, 0.85, 0.7],
            "use_shadow": True,
            "size": 2.0,
            "size_y": 1.5,
        },
    )
    assert area["created"] is True
    assert area["light_type"] == "AREA"
    assert area["energy"] == pytest.approx(500.0)
    assert area["color"] == pytest.approx([1.0, 0.85, 0.7])
    assert area["size"] == pytest.approx(2.0)
    assert area["size_y"] == pytest.approx(1.5)
    assert area["shape"] == "RECTANGLE"
    assert area["spot_size_degrees"] is None
    assert area["angle_degrees"] is None

    spot = client.call(
        "light.configure",
        {
            "name": "RimSpot",
            "light_type": "SPOT",
            "location": [-3.0, 3.0, 4.0],
            "look_at": [0.0, 0.0, 1.0],
            "energy": 800.0,
            "spot_size_degrees": 45.0,
            "spot_blend": 0.3,
            "shadow_soft_size": 0.5,
        },
    )
    assert spot["light_type"] == "SPOT"
    assert spot["spot_size_degrees"] == pytest.approx(45.0)
    assert spot["spot_blend"] == pytest.approx(0.3)
    assert spot["shadow_soft_size"] == pytest.approx(0.5)
    assert spot["size"] is None

    sun = client.call(
        "light.configure",
        {
            "name": "SunKey",
            "light_type": "SUN",
            "location": [0.0, 0.0, 10.0],
            "look_at": [0.0, 1.0, 0.0],
            "energy": 3.0,
            "angle_degrees": 2.0,
        },
    )
    assert sun["light_type"] == "SUN"
    assert sun["angle_degrees"] == pytest.approx(2.0)
    assert sun["shape"] is None

    point = client.call(
        "light.configure",
        {
            "name": "FillPoint",
            "light_type": "POINT",
            "location": [0.0, -2.0, 2.0],
            "energy": 120.0,
            "color": [0.8, 0.9, 1.0],
            "shadow_soft_size": 0.25,
        },
    )
    assert point["light_type"] == "POINT"
    assert point["energy"] == pytest.approx(120.0)
    assert point["shadow_soft_size"] == pytest.approx(0.25)
    assert point["size"] is None

    state = _save_and_inspect(
        client,
        tmp_path,
        """
        def info(obj):
            data = obj.data
            item = {
                "type": data.type,
                "energy": data.energy,
                "color": list(data.color),
                "use_shadow": data.use_shadow,
                "shadow_soft_size": data.shadow_soft_size,
            }
            if hasattr(data, "size"):
                item["size"] = data.size
                item["size_y"] = data.size_y
                item["shape"] = data.shape
            if hasattr(data, "spot_size"):
                item["spot_size_degrees"] = math.degrees(data.spot_size)
                item["spot_blend"] = data.spot_blend
            if hasattr(data, "angle"):
                item["angle_degrees"] = math.degrees(data.angle)
            return item

        targets = {
            "KeyArea": (0.0, 0.0, 1.0),
            "RimSpot": (0.0, 0.0, 1.0),
            "SunKey": (0.0, 1.0, 0.0),
        }

        def look_dot(obj, target):
            forward = (
                obj.matrix_world.to_quaternion() @ mathutils.Vector((0.0, 0.0, -1.0))
            ).normalized()
            expected = (mathutils.Vector(target) - obj.location).normalized()
            return forward.dot(expected)

        result = {
            "lights": {
                obj.name: info(obj)
                for obj in bpy.data.objects
                if obj.type == "LIGHT"
            },
            "look": {
                name: look_dot(bpy.data.objects[name], target)
                for name, target in targets.items()
            },
        }
        """,
    )
    lights = state["lights"]
    assert sorted(lights) == ["FillPoint", "KeyArea", "RimSpot", "SunKey"]
    assert lights["KeyArea"]["type"] == "AREA"
    assert lights["KeyArea"]["shape"] == "RECTANGLE"
    assert lights["KeyArea"]["size"] == pytest.approx(2.0)
    assert lights["KeyArea"]["size_y"] == pytest.approx(1.5)
    assert lights["KeyArea"]["energy"] == pytest.approx(500.0)
    assert lights["RimSpot"]["type"] == "SPOT"
    assert lights["RimSpot"]["spot_size_degrees"] == pytest.approx(45.0)
    assert lights["RimSpot"]["spot_blend"] == pytest.approx(0.3)
    assert lights["SunKey"]["type"] == "SUN"
    assert lights["SunKey"]["angle_degrees"] == pytest.approx(2.0)
    assert lights["FillPoint"]["type"] == "POINT"
    assert lights["FillPoint"]["shadow_soft_size"] == pytest.approx(0.25)
    assert state["look"]["KeyArea"] > 0.99999
    assert state["look"]["RimSpot"] > 0.99999
    assert state["look"]["SunKey"] > 0.99999


def test_light_configure_update_type_and_validation(client: BlenderClient) -> None:
    client.call(
        "light.configure",
        {"name": "MorphLight", "light_type": "POINT", "energy": 50.0},
    )
    changed = client.call(
        "light.configure",
        {"name": "MorphLight", "light_type": "AREA", "size": 3.0, "shape": "DISK"},
    )
    assert changed["created"] is False
    assert changed["light_type"] == "AREA"
    assert changed["size"] == pytest.approx(3.0)
    assert changed["shape"] == "DISK"

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "light.configure",
            {"name": "MorphLight", "spot_size_degrees": 30.0},
        )
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR
    assert "spot_size_degrees" in exc_info.value.details["invalid_params"]

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "light.configure",
            {"name": "MorphLight", "light_type": "POINT", "size": 2.0},
        )
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR
    assert "size" in exc_info.value.details["invalid_params"]

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("light.configure", {"name": "MissingLight", "create_if_missing": False})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "light.configure",
            {"name": "MorphLight", "location": [1.0, 1.0, 1.0], "look_at": [1.0, 1.0, 1.0]},
        )
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR


def test_light_configure_rejects_non_light_object(
    client: BlenderClient, tmp_path: Path
) -> None:
    fixture = _make_fixture(
        tmp_path,
        """
        mesh = bpy.data.meshes.new("LampMesh")
        obj = bpy.data.objects.new("LampProp", mesh)
        bpy.context.scene.collection.objects.link(obj)
        """,
    )
    client.call("session.open", {"path": str(fixture)})
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("light.configure", {"name": "LampProp"})
    assert exc_info.value.code == ErrorCode.INVALID_STATE
    assert exc_info.value.details["type"] == "MESH"


def test_world_configure_color_strength_and_ao(client: BlenderClient, tmp_path: Path) -> None:
    result = client.call(
        "world.configure",
        {
            "color": [0.2, 0.3, 0.4],
            "strength": 1.5,
            "use_ambient_occlusion": True,
        },
    )
    assert result["created"] is False
    assert result["color"] == pytest.approx([0.2, 0.3, 0.4])
    assert result["strength"] == pytest.approx(1.5)
    assert result["hdri"] is None
    assert result["use_ambient_occlusion"] is True
    assert result["fast_gi_method"] == "AMBIENT_OCCLUSION_ONLY"

    off = client.call("world.configure", {"use_ambient_occlusion": False})
    assert off["use_ambient_occlusion"] is False
    assert off["color"] == pytest.approx([0.2, 0.3, 0.4])
    assert off["strength"] == pytest.approx(1.5)

    state = _save_and_inspect(
        client,
        tmp_path,
        """
        scene = bpy.context.scene
        world = scene.world
        tree = world.node_tree
        background = tree.nodes.get("Background")
        output = next(
            node for node in tree.nodes if node.bl_idname == "ShaderNodeOutputWorld"
        )
        surface = [
            link for link in tree.links if link.to_socket == output.inputs["Surface"]
        ]
        result = {
            "world": world.name,
            "color": list(background.inputs["Color"].default_value),
            "strength": background.inputs["Strength"].default_value,
            "surface_from": surface[0].from_node.name if surface else None,
            "surface_from_type": surface[0].from_node.bl_idname if surface else None,
            "use_fast_gi": scene.eevee.use_fast_gi,
            "viewport_color": list(world.color),
        }
        """,
    )
    assert state["color"] == pytest.approx([0.2, 0.3, 0.4, 1.0])
    assert state["strength"] == pytest.approx(1.5)
    assert state["surface_from_type"] == "ShaderNodeBackground"
    assert state["use_fast_gi"] is False
    assert state["viewport_color"] == pytest.approx([0.2, 0.3, 0.4])


def test_world_configure_creates_missing_world(
    client: BlenderClient, tmp_path: Path
) -> None:
    fixture = _make_fixture(tmp_path, "bpy.context.scene.world = None")
    opened = client.call("session.open", {"path": str(fixture)})
    assert opened["objects"] == 0
    result = client.call("world.configure", {"color": [0.1, 0.12, 0.14], "strength": 0.7})
    assert result["created"] is True
    assert result["world"] == "World"
    assert result["color"] == pytest.approx([0.1, 0.12, 0.14])
    assert result["strength"] == pytest.approx(0.7)


def test_world_configure_hdri_rotation_strength_and_errors(
    client: BlenderClient, tmp_path: Path
) -> None:
    hdri_path = tmp_path / "studio.png"
    image = Image.new("RGB", (16, 8))
    for x in range(16):
        for y in range(8):
            image.putpixel((x, y), (x * 15 % 256, y * 30 % 256, (x + y) * 10 % 256))
    image.save(hdri_path)

    result = client.call(
        "world.configure",
        {
            "hdri_path": str(hdri_path),
            "hdri_rotation_degrees": 90.0,
            "hdri_strength": 2.0,
        },
    )
    assert result["strength"] == pytest.approx(2.0)
    assert result["hdri"] is not None
    assert Path(result["hdri"]["path"]).resolve() == hdri_path.resolve()
    assert result["hdri"]["rotation_degrees"] == pytest.approx([0.0, 0.0, 90.0])

    state = _save_and_inspect(
        client,
        tmp_path,
        """
        world = bpy.context.scene.world
        tree = world.node_tree
        environment = next(
            node for node in tree.nodes if node.bl_idname == "ShaderNodeTexEnvironment"
        )
        mapping = next(
            node for node in tree.nodes if node.bl_idname == "ShaderNodeMapping"
        )
        background = tree.nodes.get("Background")
        env_color = [
            link
            for link in tree.links
            if link.to_socket == background.inputs["Color"]
            and link.from_node == environment
        ]
        env_vector = [
            link
            for link in tree.links
            if link.to_socket == environment.inputs["Vector"]
            and link.from_node == mapping
        ]
        result = {
            "image_path": bpy.path.abspath(environment.image.filepath),
            "rotation_degrees": [
                math.degrees(float(value))
                for value in mapping.inputs["Rotation"].default_value
            ],
            "strength": background.inputs["Strength"].default_value,
            "env_to_background": bool(env_color),
            "mapping_to_environment": bool(env_vector),
        }
        """,
    )
    assert Path(state["image_path"]).resolve() == hdri_path.resolve()
    assert state["rotation_degrees"] == pytest.approx([0.0, 0.0, 90.0])
    assert state["strength"] == pytest.approx(2.0)
    assert state["env_to_background"] is True
    assert state["mapping_to_environment"] is True

    rotated = client.call(
        "world.configure", {"hdri_rotation_degrees": [10.0, 20.0, 30.0]}
    )
    assert rotated["hdri"]["rotation_degrees"] == pytest.approx([10.0, 20.0, 30.0])

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("world.configure", {"hdri_path": str(tmp_path / "missing.hdr")})
    assert exc_info.value.code == ErrorCode.NOT_FOUND


def test_world_configure_rotation_without_hdri_is_invalid_state(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("world.configure", {"hdri_rotation_degrees": 45.0})
    assert exc_info.value.code == ErrorCode.INVALID_STATE
