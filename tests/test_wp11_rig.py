"""WP-11 integration tests: controls, guarded drivers and undrive."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path
from typing import Any

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode

_JSON_PREFIX = "WP11_JSON="


def _run_blender_python(body: str, timeout: int = 180) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python-expr", body],
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def _make_fixture_blend(tmp_path: Path, body: str, name: str = "fixture.blend") -> Path:
    """Create a tiny .blend fixture with a cold Blender subprocess (no other WP needed)."""
    out = tmp_path / name
    code = (
        "import bpy\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        + body
        + "\n"
        + f"bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    )
    proc = _run_blender_python(code)
    assert proc.returncode == 0, proc.stderr[-2000:]
    assert out.is_file()
    return out


def _inspect_blend(blend: Path, body: str) -> dict[str, Any]:
    """Open a saved .blend in a cold Blender and return JSON collected by body."""
    code = (
        "import bpy, json\n"
        f"bpy.ops.wm.open_mainfile(filepath={str(blend)!r}, load_ui=False)\n"
        "bpy.context.scene.frame_set(bpy.context.scene.frame_current)\n"
        "out = {}\n"
        + body
        + "\nprint('"
        + _JSON_PREFIX
        + "' + json.dumps(out))\n"
    )
    proc = _run_blender_python(code)
    assert proc.returncode == 0, proc.stderr[-2000:]
    for line in proc.stdout.splitlines():
        if line.startswith(_JSON_PREFIX):
            return json.loads(line[len(_JSON_PREFIX):])
    raise AssertionError(f"No {_JSON_PREFIX} line in output:\n{proc.stdout[-2000:]}")


def _save_state(client: BlenderClient, tmp_path: Path, name: str = "state.blend") -> Path:
    path = tmp_path / name
    client.call("session.save", {"path": str(path)})
    return path


def _drivers_of(blend: Path, object_name: str) -> list[dict[str, Any]]:
    return _inspect_blend(
        blend,
        f"""
obj = bpy.data.objects[{object_name!r}]
ad = obj.animation_data
out["drivers"] = [
    {{"path": fc.data_path, "index": fc.array_index, "expression": fc.driver.expression,
      "simple": bool(fc.driver.is_simple_expression), "valid": bool(fc.driver.is_valid)}}
    for fc in (ad.drivers if ad is not None else [])
]
""",
    )["drivers"]


def _control_objects(client: BlenderClient, *names: str) -> None:
    for name in names:
        client.call(
            "rig.define_controls",
            {
                "object": name,
                "create_empty_if_missing": True,
                "controls": [{"name": "placeholder", "default": 0.0}],
            },
        )

def test_define_controls_creates_and_updates_typed_props(
    client: BlenderClient, tmp_path: Path
) -> None:
    result = client.call(
        "rig.define_controls",
        {
            "object": "CTRL_Head",
            "create_empty_if_missing": True,
            "controls": [
                {
                    "name": "jaw_open",
                    "default": 0.0,
                    "min": -1.0,
                    "max": 1.0,
                    "soft_min": -0.5,
                    "soft_max": 0.5,
                    "description": "Jaw opening amount",
                    "subtype": "FACTOR",
                    "step": 0.01,
                    "precision": 3,
                },
                {"name": "brow_raise", "default": 0.25, "min": 0.0, "max": 2.0},
            ],
        },
    )
    assert result["object"] == "CTRL_Head"
    assert result["object_type"] == "EMPTY"
    assert result["created_object"] is True
    assert result["created"] == ["jaw_open", "brow_raise"]
    assert result["updated"] == []
    by_name = {ctrl["name"]: ctrl for ctrl in result["controls"]}
    assert by_name["jaw_open"]["value"] == 0.0
    assert by_name["jaw_open"]["min"] == -1.0
    assert by_name["jaw_open"]["max"] == 1.0
    assert by_name["jaw_open"]["soft_min"] == -0.5
    assert by_name["jaw_open"]["soft_max"] == 0.5
    assert by_name["jaw_open"]["description"] == "Jaw opening amount"
    assert by_name["jaw_open"]["subtype"] == "FACTOR"
    assert by_name["brow_raise"]["value"] == pytest.approx(0.25)

    updated = client.call(
        "rig.define_controls",
        {"object": "CTRL_Head", "controls": [{"name": "jaw_open", "default": 0.4}]},
    )
    assert updated["created_object"] is False
    assert updated["created"] == []
    assert updated["updated"] == ["jaw_open"]
    assert updated["controls"][0]["value"] == pytest.approx(0.4)
    # Metadata survives an update that only changes the value.
    assert updated["controls"][0]["min"] == -1.0
    assert updated["controls"][0]["subtype"] == "FACTOR"

    blend = _save_state(client, tmp_path)
    inspected = _inspect_blend(
        blend,
        """
obj = bpy.data.objects["CTRL_Head"]
ui = obj.id_properties_ui("jaw_open")
out["jaw"] = obj["jaw_open"]
out["brow"] = obj["brow_raise"]
out["ui"] = {key: ui.as_dict().get(key) for key in
             ("min", "max", "soft_min", "soft_max", "description", "subtype", "step", "precision")}
""",
    )
    assert inspected["jaw"] == pytest.approx(0.4)
    assert inspected["brow"] == pytest.approx(0.25)
    assert inspected["ui"]["min"] == -1.0
    assert inspected["ui"]["max"] == 1.0
    assert inspected["ui"]["soft_min"] == -0.5
    assert inspected["ui"]["soft_max"] == 0.5
    assert inspected["ui"]["description"] == "Jaw opening amount"
    assert inspected["ui"]["subtype"] == "FACTOR"
    assert inspected["ui"]["step"] == pytest.approx(0.01)
    assert inspected["ui"]["precision"] == 3


def test_define_controls_errors(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as missing:
        client.call(
            "rig.define_controls",
            {"object": "NoSuchObject", "controls": [{"name": "x", "default": 0.0}]},
        )
    assert missing.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as bad_range:
        client.call(
            "rig.define_controls",
            {
                "object": "CTRL_Test",
                "create_empty_if_missing": True,
                "controls": [{"name": "bad", "default": 5.0, "min": 0.0, "max": 1.0}],
            },
        )
    assert bad_range.value.code == ErrorCode.VALIDATION_ERROR
    assert "default" in bad_range.value.message

    with pytest.raises(BlenderRPCError) as bad_name:
        client.call(
            "rig.define_controls",
            {
                "object": "CTRL_Test",
                "controls": [{"name": "not a name", "default": 0.0}],
            },
        )
    assert bad_name.value.code == ErrorCode.VALIDATION_ERROR


def test_drive_simple_expression_evaluates_and_replaces(
    client: BlenderClient, tmp_path: Path
) -> None:
    client.call(
        "rig.define_controls",
        {
            "object": "CTRL_Jaw",
            "create_empty_if_missing": True,
            "controls": [{"name": "jaw_open", "default": 0.0, "min": -1.0, "max": 1.0}],
        },
    )
    _control_objects(client, "Jaw")

    variables = [
        {
            "name": "jaw_open",
            "type": "SINGLE_PROP",
            "target": "CTRL_Jaw",
            "data_path": '["jaw_open"]',
        }
    ]
    driven = client.call(
        "rig.drive",
        {
            "object": "Jaw",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "jaw_open * -0.45",
            "variables": variables,
        },
    )
    assert driven["object"] == "Jaw"
    assert driven["data_path"] == "rotation_euler"
    assert driven["index"] == 0
    assert driven["expression"] == "jaw_open * -0.45"
    assert driven["is_simple_expression"] is True
    assert driven["is_valid"] is True
    assert driven["variables_count"] == 1

    # Re-driving the same channel replaces the driver instead of stacking one.
    replaced = client.call(
        "rig.drive",
        {
            "object": "Jaw",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "jaw_open * -0.45",
            "variables": variables,
        },
    )
    assert replaced["is_simple_expression"] is True

    # Updating the control value is the canonical way to pose the rig.
    client.call(
        "rig.define_controls",
        {"object": "CTRL_Jaw", "controls": [{"name": "jaw_open", "default": 1.0}]},
    )

    blend = _save_state(client, tmp_path)
    drivers = _drivers_of(blend, "Jaw")
    assert len(drivers) == 1
    assert drivers[0]["path"] == "rotation_euler"
    assert drivers[0]["index"] == 0
    assert drivers[0]["simple"] is True

    evaluated = _inspect_blend(
        blend,
        """
jaw = bpy.data.objects["Jaw"]
dg = bpy.context.evaluated_depsgraph_get()
out["rotation"] = round(float(jaw.rotation_euler[0]), 5)
out["evaluated_rotation"] = round(float(jaw.evaluated_get(dg).rotation_euler[0]), 5)
out["control"] = float(bpy.data.objects["CTRL_Jaw"]["jaw_open"])
""",
    )
    assert evaluated["control"] == pytest.approx(1.0)
    assert evaluated["rotation"] == pytest.approx(-0.45, abs=1e-3)
    assert evaluated["evaluated_rotation"] == pytest.approx(-0.45, abs=1e-3)


def test_drive_rejects_unsafe_python_expression(client: BlenderClient, tmp_path: Path) -> None:
    _control_objects(client, "CTRL_Unsafe", "Jaw_Unsafe")

    for expression in ("__import__('os').getpid()", "[x for x in range(3)][0]"):
        with pytest.raises(BlenderRPCError) as unsafe:
            client.call(
                "rig.drive",
                {
                    "object": "Jaw_Unsafe",
                    "data_path": "rotation_euler",
                    "index": 0,
                    "expression": expression,
                },
            )
        assert unsafe.value.code == ErrorCode.DRIVER_UNSAFE
        assert "allow_python_expr" in unsafe.value.message
        assert unsafe.value.details["is_simple_expression"] is False

    blend = _save_state(client, tmp_path)
    assert _drivers_of(blend, "Jaw_Unsafe") == []

    opted_in = client.call(
        "rig.drive",
        {
            "object": "Jaw_Unsafe",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "__import__('os').getpid()",
            "allow_python_expr": True,
        },
    )
    assert opted_in["is_simple_expression"] is False
    assert opted_in["is_valid"] is True

    blend2 = _save_state(client, tmp_path, "opted_in.blend")
    drivers = _drivers_of(blend2, "Jaw_Unsafe")
    assert len(drivers) == 1
    assert drivers[0]["simple"] is False


def test_undrive_by_path_index_and_all(client: BlenderClient, tmp_path: Path) -> None:
    _control_objects(client, "CTRL_Undrive", "Jaw_Undrive")
    common = {
        "object": "Jaw_Undrive",
        "expression": "v",
        "variables": [
            {
                "name": "v",
                "type": "SINGLE_PROP",
                "target": "CTRL_Undrive",
                "data_path": '["placeholder"]',
            }
        ],
    }
    client.call("rig.drive", {**common, "data_path": "rotation_euler", "index": 0})
    client.call("rig.drive", {**common, "data_path": "rotation_euler", "index": 1})
    client.call("rig.drive", {**common, "data_path": "rotation_euler", "index": 2})

    removed = client.call(
        "rig.undrive",
        {"object": "Jaw_Undrive", "data_path": "rotation_euler", "index": 1},
    )
    assert removed["removed"] == [{"data_path": "rotation_euler", "index": 1}]
    assert removed["removed_count"] == 1
    assert removed["remaining_count"] == 2

    blend = _save_state(client, tmp_path, "undrive_one.blend")
    remaining = _drivers_of(blend, "Jaw_Undrive")
    assert sorted(driver["index"] for driver in remaining) == [0, 2]

    idempotent = client.call(
        "rig.undrive",
        {"object": "Jaw_Undrive", "data_path": "rotation_euler", "index": 1},
    )
    assert idempotent["removed_count"] == 0
    assert idempotent["remaining_count"] == 2

    removed_all = client.call("rig.undrive", {"object": "Jaw_Undrive", "all": True})
    assert removed_all["removed_count"] == 2
    assert removed_all["remaining_count"] == 0

    blend2 = _save_state(client, tmp_path, "undrive_all.blend")
    assert _drivers_of(blend2, "Jaw_Undrive") == []

    with pytest.raises(BlenderRPCError) as missing_path:
        client.call("rig.undrive", {"object": "Jaw_Undrive"})
    assert missing_path.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as missing_object:
        client.call("rig.undrive", {"object": "NoSuchObject", "all": True})
    assert missing_object.value.code == ErrorCode.NOT_FOUND


def test_drive_transform_variable_types(client: BlenderClient, tmp_path: Path) -> None:
    fixture = _make_fixture_blend(
        tmp_path,
        """
scene = bpy.context.scene
for name, location, rotation in (
    ("A", (0.5, 0.0, 0.0), (0.0, 0.0, 0.0)),
    ("B", (1.0, 0.0, 0.0), (0.0, 0.0, 0.3)),
    ("T", (0.0, 0.0, 0.0), (0.0, 0.0, 0.0)),
    ("CTRL", (0.0, 0.0, 0.0), (0.0, 0.0, 0.0)),
):
    obj = bpy.data.objects.new(name, None)
    obj.location = location
    obj.rotation_euler = rotation
    scene.collection.objects.link(obj)
bpy.data.objects["CTRL"]["placeholder"] = 0.0
""",
    )
    client.call("session.open", {"path": str(fixture)})

    transforms = client.call(
        "rig.drive",
        {
            "object": "T",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "lx",
            "variables": [
                {
                    "name": "lx",
                    "type": "TRANSFORMS",
                    "target": "A",
                    "transform_type": "LOC_X",
                    "transform_space": "WORLD_SPACE",
                }
            ],
        },
    )
    assert transforms["is_simple_expression"] is True
    assert transforms["is_valid"] is True

    loc_diff = client.call(
        "rig.drive",
        {
            "object": "T",
            "data_path": "rotation_euler",
            "index": 1,
            "expression": "dx",
            "variables": [
                {
                    "name": "dx",
                    "type": "LOC_DIFF",
                    "target": "A",
                    "target2": "B",
                    "transform_space": "WORLD_SPACE",
                }
            ],
        },
    )
    assert loc_diff["is_simple_expression"] is True
    assert loc_diff["is_valid"] is True

    rot_diff = client.call(
        "rig.drive",
        {
            "object": "T",
            "data_path": "rotation_euler",
            "index": 2,
            "expression": "rd",
            "variables": [
                {
                    "name": "rd",
                    "type": "ROTATION_DIFF",
                    "target": "A",
                    "target2": "B",
                    "rotation_mode": "XYZ",
                    "transform_space": "WORLD_SPACE",
                }
            ],
        },
    )
    assert rot_diff["is_simple_expression"] is True
    assert rot_diff["is_valid"] is True

    blend = _save_state(client, tmp_path, "variables.blend")
    evaluated = _inspect_blend(
        blend,
        """
target = bpy.data.objects["T"]
out["rotation"] = [round(float(value), 4) for value in target.rotation_euler]
""",
    )
    assert evaluated["rotation"][0] == pytest.approx(0.5, abs=1e-3)
    assert abs(evaluated["rotation"][1]) == pytest.approx(0.5, abs=1e-3)
    assert abs(evaluated["rotation"][2]) == pytest.approx(0.3, abs=1e-3)

    with pytest.raises(BlenderRPCError) as missing_target:
        client.call(
            "rig.drive",
            {
                "object": "T",
                "data_path": "location",
                "index": 0,
                "expression": "v",
                "variables": [
                    {"name": "v", "type": "SINGLE_PROP", "target": "Ghost", "data_path": "location"}
                ],
            },
        )
    assert missing_target.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as missing_second:
        client.call(
            "rig.drive",
            {
                "object": "T",
                "data_path": "location",
                "index": 0,
                "expression": "dx",
                "variables": [{"name": "dx", "type": "LOC_DIFF", "target": "A"}],
            },
        )
    assert missing_second.value.code == ErrorCode.VALIDATION_ERROR
    assert "target2" in missing_second.value.message


def test_drive_validation_errors(client: BlenderClient) -> None:
    _control_objects(client, "CTRL_Validate", "Target_Validate")

    with pytest.raises(BlenderRPCError) as array_without_index:
        client.call(
            "rig.drive",
            {
                "object": "Target_Validate",
                "data_path": "location",
                "expression": "1.0",
            },
        )
    assert array_without_index.value.code == ErrorCode.VALIDATION_ERROR
    assert "index" in array_without_index.value.message

    with pytest.raises(BlenderRPCError) as bad_path:
        client.call(
            "rig.drive",
            {
                "object": "Target_Validate",
                "data_path": "no_such_property",
                "expression": "1.0",
            },
        )
    assert bad_path.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as readonly_path:
        client.call(
            "rig.drive",
            {
                "object": "Target_Validate",
                "data_path": "name",
                "expression": "1.0",
            },
        )
    assert readonly_path.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as duplicate:
        client.call(
            "rig.drive",
            {
                "object": "Target_Validate",
                "data_path": "rotation_euler",
                "index": 0,
                "expression": "v * 2.0",
                "variables": [
                    {
                        "name": "v",
                        "type": "SINGLE_PROP",
                        "target": "CTRL_Validate",
                        "data_path": '["placeholder"]',
                    },
                    {
                        "name": "v",
                        "type": "SINGLE_PROP",
                        "target": "CTRL_Validate",
                        "data_path": '["placeholder"]',
                    },
                ],
            },
        )
    assert duplicate.value.code == ErrorCode.VALIDATION_ERROR
    assert "Duplicate" in duplicate.value.message


def test_drive_custom_property_scalar(client: BlenderClient, tmp_path: Path) -> None:
    _control_objects(client, "CTRL_Custom", "Driver_On_Prop")
    driven = client.call(
        "rig.drive",
        {
            "object": "Driver_On_Prop",
            "data_path": '["placeholder"]',
            "expression": "v * 2.0",
            "variables": [
                {
                    "name": "v",
                    "type": "SINGLE_PROP",
                    "target": "CTRL_Custom",
                    "data_path": '["placeholder"]',
                }
            ],
        },
    )
    assert driven["index"] == -1
    assert driven["is_simple_expression"] is True
    assert driven["variables_count"] == 1

    client.call(
        "rig.define_controls",
        {"object": "CTRL_Custom", "controls": [{"name": "placeholder", "default": 0.75}]},
    )
    blend = _save_state(client, tmp_path, "custom_prop.blend")
    drivers = _drivers_of(blend, "Driver_On_Prop")
    assert len(drivers) == 1
    assert drivers[0]["path"] == '["placeholder"]'
    # Blender stores scalar (custom property) drivers with array_index 0.
    assert drivers[0]["index"] == 0

    evaluated = _inspect_blend(
        blend,
        """
target = bpy.data.objects["Driver_On_Prop"]
out["value"] = round(float(target["placeholder"]), 5)
""",
    )
    assert evaluated["value"] == pytest.approx(1.5, abs=1e-3)


def test_define_controls_duplicate_names(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as duplicate:
        client.call(
            "rig.define_controls",
            {
                "object": "CTRL_Dup",
                "create_empty_if_missing": True,
                "controls": [
                    {"name": "same", "default": 0.0},
                    {"name": "same", "default": 1.0},
                ],
            },
        )
    assert duplicate.value.code == ErrorCode.VALIDATION_ERROR
    assert "Duplicate" in duplicate.value.message
