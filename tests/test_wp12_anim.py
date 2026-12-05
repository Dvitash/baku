"""WP-12 animation tests: keyframes, F-curve modifiers, pose evaluation, stepped-on-2s."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode

FIXTURE_BODY = """
import bpy, bmesh

scene = bpy.context.scene


def add_cube(name, location):
    mesh = bpy.data.meshes.new(name + "Mesh")
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=1.0)
    bm.to_mesh(mesh)
    bm.free()
    obj = bpy.data.objects.new(name, mesh)
    obj.location = location
    scene.collection.objects.link(obj)
    obj["jaw_open"] = 0.0
    return obj


def add_ball(name, location):
    mesh = bpy.data.meshes.new(name + "Mesh")
    bm = bmesh.new()
    bmesh.ops.create_uvsphere(bm, u_segments=12, v_segments=8, radius=0.5)
    bm.to_mesh(mesh)
    bm.free()
    obj = bpy.data.objects.new(name, mesh)
    obj.location = location
    scene.collection.objects.link(obj)
    obj["jaw_open"] = 0.0
    return obj


add_cube("Cube", (0.0, 0.0, 0.0))
add_ball("Ball", (2.0, 0.0, 0.0))
scene.frame_start = 1
scene.frame_end = 48
"""

SAVED_BLEND_PROBE = """
import bpy, json

obj = bpy.data.objects["Cube"]
ad = obj.animation_data
action = ad.action
payload = {
    "layered": bool(action.is_action_layered),
    "slots": [slot.identifier for slot in action.slots],
    "fcurves": [],
}
for layer in action.layers:
    for strip in layer.strips:
        for bag in strip.channelbags:
            for fcurve in bag.fcurves:
                payload["fcurves"].append(
                    [fcurve.data_path, fcurve.array_index, len(fcurve.keyframe_points)]
                )
print("WP12_JSON:" + json.dumps(payload))
"""


def _make_fixture_blend(tmp_path: Path) -> Path:
    out = tmp_path / "wp12_fixture.blend"
    code = (
        "import bpy\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        + FIXTURE_BODY
        + f"\nbpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    )
    result = subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python-expr", code],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stderr[-2000:]
    assert out.is_file()
    return out


@pytest.fixture(scope="module")
def fixture_blend(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return _make_fixture_blend(tmp_path_factory.mktemp("wp12-fixture"))


def _load(client: BlenderClient, fixture_blend: Path) -> None:
    opened = client.call("session.open", {"path": str(fixture_blend)})
    assert opened["objects"] == 2


def _pose(client: BlenderClient, frame: float, objects: list[str] | None = None, **extra: object) -> dict:
    params: dict[str, object] = {"frame": frame, **extra}
    if objects is not None:
        params["objects"] = objects
    return client.call("anim.pose_eval", params)


def test_keyframe_custom_property_and_transform(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _load(client, fixture_blend)

    result = client.call(
        "anim.keyframe",
        {
            "object": "Cube",
            "data_path": "location",
            "index": 2,
            "keys": [[1, 0.0, "LINEAR"], [11, 2.0, "LINEAR"]],
        },
    )
    assert result["keys_inserted"] == 2
    assert result["frame_range"] == [1.0, 11.0]
    assert result["stepped"] is False
    entry = result["objects"][0]
    assert entry["name"] == "Cube"
    assert entry["layered_action"] is True
    assert any(
        fcurve["data_path"] == "location" and fcurve["index"] == 2 and fcurve["keyframe_count"] == 2
        for fcurve in entry["fcurves"]
    ), entry["fcurves"]

    custom = client.call(
        "anim.keyframe",
        {
            "object": "Cube",
            "data_path": '["jaw_open"]',
            "keys": [[1, 0.0, "LINEAR"], [11, 1.0, "LINEAR"]],
        },
    )
    assert custom["keys_inserted"] == 2
    assert any(
        fcurve["data_path"] == '["jaw_open"]' for fcurve in custom["objects"][0]["fcurves"]
    )

    pose = _pose(client, 6, ["Cube"])
    cube = pose["objects"]["Cube"]
    assert cube["location"] == pytest.approx([0.0, 0.0, 1.0], abs=1e-4)
    assert cube["local_location"] == pytest.approx([0.0, 0.0, 1.0], abs=1e-4)
    assert cube["custom_props"]["jaw_open"] == pytest.approx(0.5, abs=1e-4)
    assert cube["world_bbox"] is not None
    assert cube["world_bbox"]["dimensions"] == pytest.approx([1.0, 1.0, 1.0], abs=1e-4)
    assert pose["restored_frame"] == pose["previous_frame"]

    start = _pose(client, 1, ["Cube"])
    assert start["objects"]["Cube"]["location"][2] == pytest.approx(0.0, abs=1e-5)
    assert start["objects"]["Cube"]["custom_props"]["jaw_open"] == pytest.approx(0.0, abs=1e-5)


def test_constant_interpolation_and_stepped_on_2s(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _load(client, fixture_blend)

    constant = client.call(
        "anim.keyframe",
        {
            "object": "Ball",
            "data_path": "rotation_euler",
            "index": 2,
            "keys": [[1, 0.0, "CONSTANT"], [11, 1.0, "CONSTANT"]],
        },
    )
    assert constant["keys_inserted"] == 2
    for frame, expected in ((1, 0.0), (5, 0.0), (10, 0.0), (11, 1.0), (20, 1.0)):
        pose = _pose(client, frame, ["Ball"])
        assert pose["objects"]["Ball"]["local_rotation_euler"][2] == pytest.approx(
            expected, abs=1e-5
        ), f"frame {frame}"

    stepped = client.call(
        "anim.keyframe",
        {
            "object": "Ball",
            "data_path": "location",
            "index": 2,
            "keys": [[1, 0.0, "LINEAR"], [11, 10.0, "LINEAR"]],
            "stepped_on_2s": True,
        },
    )
    assert stepped["stepped"] is True
    assert stepped["stepped_frame_step"] == 2.0
    fcurve = next(
        fc for fc in stepped["objects"][0]["fcurves"] if fc["data_path"] == "location" and fc["index"] == 2
    )
    assert any(modifier["type"] == "STEPPED" for modifier in fcurve["modifiers"])
    assert fcurve["modifiers"][0]["props"]["frame_step"] == pytest.approx(2.0)
    assert fcurve["modifiers"][0]["props"]["frame_offset"] == pytest.approx(1.0)

    values = {frame: _pose(client, frame, ["Ball"])["objects"]["Ball"]["local_location"][2]
              for frame in range(1, 8)}
    assert values[1] == pytest.approx(0.0, abs=1e-5)
    assert values[2] == pytest.approx(0.0, abs=1e-5)
    assert values[3] == pytest.approx(values[4], abs=1e-5)
    assert values[5] == pytest.approx(values[6], abs=1e-5)
    assert values[3] > values[1]
    assert values[5] > values[3]
    assert values[3] == pytest.approx(2.0, abs=1e-4)
    assert values[5] == pytest.approx(4.0, abs=1e-4)


def test_fmodifier_add_list_and_clear(client: BlenderClient, fixture_blend: Path) -> None:
    _load(client, fixture_blend)
    client.call(
        "anim.keyframe",
        {
            "object": "Cube",
            "data_path": "location",
            "index": 2,
            "keys": [[1, 0.0, "LINEAR"], [21, 1.0, "LINEAR"]],
        },
    )

    added = client.call(
        "anim.fmodifier",
        {
            "object": "Cube",
            "action": "add",
            "type": "NOISE",
            "data_path": "location",
            "index": 2,
            "props": {"strength": 0.3, "scale": 8.0},
        },
    )
    assert added["count"] == 1
    assert added["fcurves"][0]["modifiers"][0]["type"] == "NOISE"
    assert added["fcurves"][0]["modifiers"][0]["props"]["strength"] == pytest.approx(0.3)
    assert added["fcurves"][0]["modifiers"][0]["props"]["scale"] == pytest.approx(8.0)

    listed = client.call(
        "anim.fmodifier",
        {"object": "Cube", "action": "list", "data_path": "location", "index": 2, "type": "NOISE"},
    )
    assert listed["count"] == 1
    assert listed["fcurves"][0]["modifiers"][0]["name"].startswith("Noise")

    cleared = client.call(
        "anim.fmodifier",
        {"object": "Cube", "action": "clear", "data_path": "location", "index": 2, "type": "NOISE"},
    )
    assert cleared["removed"] == 1
    assert cleared["count"] == 1
    empty = client.call(
        "anim.fmodifier",
        {"object": "Cube", "action": "list", "data_path": "location", "index": 2, "type": "NOISE"},
    )
    assert empty["fcurves"][0]["modifiers"] == []

    stepped = client.call(
        "anim.fmodifier",
        {
            "object": "Cube",
            "action": "add",
            "type": "STEPPED",
            "data_path": "location",
            "index": 2,
            "props": {"frame_step": 3, "frame_offset": 1},
        },
    )
    mod = stepped["fcurves"][0]["modifiers"][0]
    assert mod["type"] == "STEPPED"
    assert mod["props"]["frame_step"] == pytest.approx(3.0)
    assert mod["props"]["frame_offset"] == pytest.approx(1.0)

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "anim.fmodifier",
            {"object": "Cube", "action": "add", "type": "NOISE", "data_path": "scale"},
        )
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("anim.fmodifier", {"object": "Nope", "action": "list"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("anim.fmodifier", {"object": "Cube", "action": "add", "type": "BOGUS"})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR


def test_batch_keyframing(client: BlenderClient, fixture_blend: Path) -> None:
    _load(client, fixture_blend)

    result = client.call(
        "anim.keyframe",
        {
            "batch": {
                "Cube": {
                    "location": [[1, [0.0, 0.0, 0.0]], [11, [0.0, 0.0, 3.0]]],
                    '["jaw_open"]': [[1, 0.0], [11, 1.0]],
                },
                "Ball": {
                    "rotation_euler": {
                        "keys": [[1, [0.0, 0.0, 0.0]], [11, [0.0, 0.0, 1.0]]],
                        "interpolation": "LINEAR",
                    },
                    "location": {"keys": [[1, 4.0], [11, 6.0]], "index": 2},
                },
            },
            "interpolation": "LINEAR",
        },
    )
    assert result["keys_inserted"] == 6 + 2 + 6 + 2
    assert result["frame_range"] == [1.0, 11.0]
    assert {entry["name"] for entry in result["objects"]} == {"Cube", "Ball"}

    pose = _pose(client, 6)
    assert pose["count"] == 2
    cube = pose["objects"]["Cube"]
    ball = pose["objects"]["Ball"]
    assert cube["local_location"] == pytest.approx([0.0, 0.0, 1.5], abs=1e-4)
    assert cube["custom_props"]["jaw_open"] == pytest.approx(0.5, abs=1e-4)
    assert ball["local_rotation_euler"][2] == pytest.approx(0.5, abs=1e-4)
    assert ball["local_location"][2] == pytest.approx(5.0, abs=1e-4)


def test_pose_eval_keep_frame_and_errors(client: BlenderClient, fixture_blend: Path) -> None:
    _load(client, fixture_blend)
    client.call(
        "anim.keyframe",
        {
            "object": "Ball",
            "data_path": "location",
            "index": 0,
            "keys": [[1, 0.0, "LINEAR"], [11, 5.0, "LINEAR"]],
        },
    )

    kept = _pose(client, 6, ["Ball"], keep_frame=True)
    assert kept["keep_frame"] is True
    assert kept["restored_frame"] is None
    assert kept["objects"]["Ball"]["local_location"][0] == pytest.approx(2.5, abs=1e-4)
    # Scene is now on frame 6: the next evaluation at frame 6 must be stable.
    again = client.call("anim.pose_eval", {"frame": 6, "objects": ["Ball"], "keep_frame": True})
    assert again["previous_frame"] == pytest.approx(6.0)
    assert again["objects"]["Ball"]["local_location"][0] == pytest.approx(2.5, abs=1e-4)

    restored = _pose(client, 11, ["Ball"])
    assert restored["restored_frame"] == pytest.approx(6.0)
    at_six = _pose(client, 6, ["Ball"])
    assert at_six["objects"]["Ball"]["local_location"][0] == pytest.approx(2.5, abs=1e-4)

    with pytest.raises(BlenderRPCError) as exc_info:
        _pose(client, 3, ["MissingObject"])
    assert exc_info.value.code == ErrorCode.NOT_FOUND


def test_validation_errors(client: BlenderClient, fixture_blend: Path) -> None:
    _load(client, fixture_blend)

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("anim.keyframe", {"object": "Cube"})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "anim.keyframe",
            {"object": "Cube", "data_path": "location", "keys": [[1, 0.0]], "interpolation": "WONKY"},
        )
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "anim.keyframe",
            {"object": "Cube", "data_path": "[\"jaw_open\"]", "index": 2, "keys": [[1, 0.5]]},
        )
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "anim.keyframe",
            {"object": "Missing", "data_path": "location", "keys": [[1, 0.0]]},
        )
    assert exc_info.value.code == ErrorCode.NOT_FOUND


def test_layered_action_persisted_in_saved_blend(
    client: BlenderClient, fixture_blend: Path, tmp_path: Path
) -> None:
    _load(client, fixture_blend)
    client.call(
        "anim.keyframe",
        {
            "object": "Cube",
            "data_path": '["jaw_open"]',
            "keys": [[1, 0.0, "CONSTANT"], [12, 0.75, "CONSTANT"]],
        },
    )
    saved = client.call("session.save", {"path": str(tmp_path / "animated.blend")})
    assert saved["bytes"] > 1000

    probe = tmp_path / "probe_layered.py"
    probe.write_text(SAVED_BLEND_PROBE, encoding="utf-8")
    result = subprocess.run(
        [find_blender_binary(), "-b", str(tmp_path / "animated.blend"), "--python", str(probe)],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stderr[-2000:]
    lines = [line for line in result.stdout.splitlines() if line.startswith("WP12_JSON:")]
    assert lines, result.stdout[-2000:]
    payload = json.loads(lines[-1].split("WP12_JSON:", 1)[1])
    assert payload["layered"] is True
    assert payload["fcurves"], payload
    assert any(path == '["jaw_open"]' for path, _index, _count in payload["fcurves"])
