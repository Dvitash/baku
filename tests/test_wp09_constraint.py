"""WP-09 integration tests: object constraints over the live daemon."""

from __future__ import annotations

import subprocess
from pathlib import Path
from typing import Any

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode

FIXTURE_BODY = """
for name, location in (
    ("Tracker", (0.0, 0.0, 0.0)),
    ("TargetA", (5.0, 3.0, 0.0)),
    ("TargetB", (0.0, 7.0, 0.0)),
    ("Bystander", (-2.0, 0.0, 4.0)),
):
    obj = bpy.data.objects.new(name, None)
    obj.location = location
    bpy.context.scene.collection.objects.link(obj)
"""

_IDENTITY = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
]


def _make_fixture_blend(tmp_path: Path) -> Path:
    """Build a tiny .blend fixture with Blender outside the daemon (zero WP deps)."""
    out = tmp_path / "wp09_constraints.blend"
    code = (
        "import bpy\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        f"{FIXTURE_BODY}\n"
        f"bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    )
    result = subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python-expr", code],
        capture_output=True,
        text=True,
        timeout=120,
    )
    if result.returncode != 0:
        raise RuntimeError(f"Fixture build failed: {result.stderr[-2000:]}")
    assert out.is_file()
    return out


@pytest.fixture(scope="module")
def fixture_blend(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return _make_fixture_blend(tmp_path_factory.mktemp("wp09"))


def _open_fixture(client: BlenderClient, fixture_blend: Path) -> None:
    opened = client.call("session.open", {"path": str(fixture_blend)})
    assert opened["objects"] == 4


def _flat(matrix: list[list[float]]) -> list[float]:
    return [value for row in matrix for value in row]


def _matrix_delta(left: list[list[float]], right: list[list[float]]) -> float:
    return max(abs(a - b) for a, b in zip(_flat(left), _flat(right)))


def _assert_identity(matrix: list[list[float]]) -> None:
    assert _flat(matrix) == pytest.approx(_flat(_IDENTITY), abs=1e-4)


def test_track_to_evaluated_matrix_follows_target(client: BlenderClient, fixture_blend: Path) -> None:
    _open_fixture(client, fixture_blend)

    added = client.call(
        "constraint.add",
        {
            "object": "Tracker",
            "type": "TRACK_TO",
            "name": "Aim",
            "target": "TargetA",
            "influence": 1.0,
            "props": {"track_axis": "TRACK_NEGATIVE_Z", "up_axis": "UP_Y"},
        },
    )
    assert added["object"] == "Tracker"
    assert added["name"] == "Aim"
    assert added["type"] == "TRACK_TO"
    assert added["target"] == "TargetA"
    assert added["subtarget"] == ""
    assert added["influence"] == 1.0
    assert added["mute"] is False
    assert added["index"] == 0
    assert added["count"] == 1
    first_matrix = added["evaluated"]["matrix_world"]
    assert _matrix_delta(first_matrix, _IDENTITY) > 1e-3

    # The isolated branch has no object.transform yet, so "the target moves" is
    # exercised by retargeting the constraint to a second target at another location.
    retargeted = client.call(
        "constraint.set",
        {"object": "Tracker", "name": "Aim", "target": "TargetB", "subtarget": "LookAtBone"},
    )
    assert retargeted["target"] == "TargetB"
    assert retargeted["subtarget"] == "LookAtBone"
    assert retargeted["count"] == 1
    second_matrix = retargeted["evaluated"]["matrix_world"]
    assert _matrix_delta(first_matrix, second_matrix) > 1e-3

    cleared_subtarget = client.call(
        "constraint.set", {"object": "Tracker", "name": "Aim", "subtarget": ""}
    )
    assert cleared_subtarget["subtarget"] == ""

    off = client.call("constraint.set", {"object": "Tracker", "name": "Aim", "influence": 0.0})
    assert off["influence"] == 0.0
    _assert_identity(off["evaluated"]["matrix_world"])

    on = client.call("constraint.set", {"object": "Tracker", "name": "Aim", "influence": 1.0})
    assert _matrix_delta(on["evaluated"]["matrix_world"], _IDENTITY) > 1e-3

    removed = client.call("constraint.remove", {"object": "Tracker", "name": "Aim"})
    assert removed == {"object": "Tracker", "name": "Aim", "removed": True, "remaining": 0}


def test_copy_location_influence_mute_and_clear_target(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open_fixture(client, fixture_blend)

    added = client.call(
        "constraint.add",
        {"object": "Tracker", "type": "COPY_LOCATION", "name": "Follow", "target": "TargetA"},
    )
    assert added["type"] == "COPY_LOCATION"
    assert added["evaluated"]["location"] == pytest.approx([5.0, 3.0, 0.0], abs=1e-4)

    noop = client.call("constraint.set", {"object": "Tracker", "name": "Follow"})
    assert noop["target"] == "TargetA"
    assert noop["influence"] == 1.0

    retargeted = client.call(
        "constraint.set", {"object": "Tracker", "name": "Follow", "target": "TargetB"}
    )
    assert retargeted["evaluated"]["location"] == pytest.approx([0.0, 7.0, 0.0], abs=1e-4)
    assert _matrix_delta(
        added["evaluated"]["matrix_world"], retargeted["evaluated"]["matrix_world"]
    ) > 1e-3

    halfway = client.call(
        "constraint.set", {"object": "Tracker", "name": "Follow", "influence": 0.5}
    )
    assert halfway["influence"] == 0.5
    assert halfway["evaluated"]["location"] == pytest.approx([0.0, 3.5, 0.0], abs=1e-4)

    muted = client.call(
        "constraint.set",
        {"object": "Tracker", "name": "Follow", "influence": 1.0, "mute": True},
    )
    assert muted["mute"] is True
    assert muted["evaluated"]["location"] == pytest.approx([0.0, 0.0, 0.0], abs=1e-4)

    active = client.call(
        "constraint.set", {"object": "Tracker", "name": "Follow", "mute": False}
    )
    assert active["mute"] is False
    assert active["influence"] == 1.0
    assert active["evaluated"]["location"] == pytest.approx([0.0, 7.0, 0.0], abs=1e-4)

    cleared = client.call(
        "constraint.set", {"object": "Tracker", "name": "Follow", "target": None}
    )
    assert cleared["target"] is None
    assert cleared["evaluated"]["location"] == pytest.approx([0.0, 0.0, 0.0], abs=1e-4)

    removed = client.call("constraint.remove", {"object": "Tracker", "name": "Follow"})
    assert removed["remaining"] == 0


def test_constraint_follows_target_when_target_moves(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open_fixture(client, fixture_blend)

    # Move TargetA itself with a COPY_LOCATION constraint aimed at Bystander.
    moved_a = client.call(
        "constraint.add",
        {
            "object": "TargetA",
            "type": "COPY_LOCATION",
            "name": "MoveTargetA",
            "target": "Bystander",
        },
    )
    assert moved_a["evaluated"]["location"] == pytest.approx([-2.0, 0.0, 4.0], abs=1e-4)

    tracker = client.call(
        "constraint.add",
        {"object": "Tracker", "type": "COPY_LOCATION", "name": "Follow", "target": "TargetA"},
    )
    assert tracker["evaluated"]["location"] == pytest.approx([-2.0, 0.0, 4.0], abs=1e-4)
    before = tracker["evaluated"]["matrix_world"]

    # Retargeting TargetA's own constraint moves the target without touching Tracker.
    client.call(
        "constraint.set", {"object": "TargetA", "name": "MoveTargetA", "target": "TargetB"}
    )
    after = client.call("constraint.set", {"object": "Tracker", "name": "Follow"})
    assert after["evaluated"]["location"] == pytest.approx([0.0, 7.0, 0.0], abs=1e-4)
    assert _matrix_delta(before, after["evaluated"]["matrix_world"]) > 1e-3


def test_arbitrary_constraint_props_apply_to_evaluated_transform(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open_fixture(client, fixture_blend)

    added = client.call(
        "constraint.add",
        {
            "object": "Tracker",
            "type": "LIMIT_LOCATION",
            "name": "Clamp",
            "props": {
                "use_min_x": True,
                "min_x": 1.5,
                "use_max_y": True,
                "max_y": -2.0,
                "owner_space": "WORLD",
                "space_object": "Bystander",
            },
        },
    )
    assert added["type"] == "LIMIT_LOCATION"
    assert added["evaluated"]["location"] == pytest.approx([1.5, -2.0, 0.0], abs=1e-4)

    updated = client.call(
        "constraint.set",
        {"object": "Tracker", "name": "Clamp", "props": {"min_x": 4.0}},
    )
    assert updated["evaluated"]["location"] == pytest.approx([4.0, -2.0, 0.0], abs=1e-4)


def test_constraint_error_paths(client: BlenderClient, fixture_blend: Path) -> None:
    _open_fixture(client, fixture_blend)

    with pytest.raises(BlenderRPCError) as missing_obj:
        client.call("constraint.add", {"object": "NoSuchObject", "type": "TRACK_TO"})
    assert missing_obj.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as bad_type:
        client.call("constraint.add", {"object": "Tracker", "type": "NOT_A_CONSTRAINT"})
    assert bad_type.value.code == ErrorCode.VALIDATION_ERROR
    assert "TRACK_TO" in bad_type.value.details["available"]

    with pytest.raises(BlenderRPCError) as missing_target:
        client.call(
            "constraint.add",
            {"object": "Tracker", "type": "TRACK_TO", "target": "Ghost"},
        )
    assert missing_target.value.code == ErrorCode.NOT_FOUND
    assert missing_target.value.details["object"] == "Ghost"

    # A failed property must not leave a half-configured constraint behind.
    with pytest.raises(BlenderRPCError) as bad_prop:
        client.call(
            "constraint.add",
            {
                "object": "Tracker",
                "type": "TRACK_TO",
                "name": "Broken",
                "target": "TargetA",
                "props": {"bogus_property": 1},
            },
        )
    assert bad_prop.value.code == ErrorCode.VALIDATION_ERROR
    assert "bogus_property" in bad_prop.value.message
    assert "track_axis" in bad_prop.value.details["available"]

    retry = client.call(
        "constraint.add",
        {"object": "Tracker", "type": "TRACK_TO", "name": "Broken", "target": "TargetA"},
    )
    assert retry["name"] == "Broken"
    assert retry["count"] == 1

    with pytest.raises(BlenderRPCError) as duplicate:
        client.call(
            "constraint.add",
            {"object": "Tracker", "type": "COPY_LOCATION", "name": "Broken"},
        )
    assert duplicate.value.code == ErrorCode.INVALID_STATE

    with pytest.raises(BlenderRPCError) as unsupported_field:
        client.call(
            "constraint.add",
            {"object": "Tracker", "type": "LIMIT_LOCATION", "target": "TargetA"},
        )
    assert unsupported_field.value.code == ErrorCode.VALIDATION_ERROR
    assert unsupported_field.value.details["property"] == "target"
    survived = client.call(
        "constraint.set", {"object": "Tracker", "name": "Broken", "influence": 1.0}
    )
    assert survived["count"] == 1

    with pytest.raises(BlenderRPCError) as missing_constraint:
        client.call("constraint.set", {"object": "Tracker", "name": "Nope", "influence": 0.5})
    assert missing_constraint.value.code == ErrorCode.NOT_FOUND
    assert missing_constraint.value.details["available"] == ["Broken"]

    with pytest.raises(BlenderRPCError) as bad_enum:
        client.call(
            "constraint.set",
            {"object": "Tracker", "name": "Broken", "props": {"track_axis": "SIDEWAYS"}},
        )
    assert bad_enum.value.code == ErrorCode.VALIDATION_ERROR
    assert "TRACK_NEGATIVE_Z" in bad_enum.value.details["available"]

    with pytest.raises(BlenderRPCError) as read_only:
        client.call(
            "constraint.set",
            {"object": "Tracker", "name": "Broken", "props": {"is_valid": True}},
        )
    assert read_only.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as set_missing_target:
        client.call(
            "constraint.set", {"object": "Tracker", "name": "Broken", "target": "Ghost"}
        )
    assert set_missing_target.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as remove_missing:
        client.call("constraint.remove", {"object": "Tracker", "name": "Nope"})
    assert remove_missing.value.code == ErrorCode.NOT_FOUND
