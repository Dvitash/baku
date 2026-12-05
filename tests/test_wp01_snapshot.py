"""WP-01 integration tests: /dev/shm snapshots, undo, branches, and diffs.

Scenes are built as tiny fixture .blend files with a separate headless Blender
subprocess (see WORKPACKAGES.md "Isolated Branch Test Fixture Pattern") and
loaded through session.open, because object.create is not part of this branch.
"""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode


def _make_blend(out: Path, py_body: str) -> Path:
    code = (
        "import bpy, bmesh\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        f"{py_body}\n"
        f"bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    )
    subprocess.run(
        [
            find_blender_binary(),
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "--python-expr",
            code,
        ],
        check=True,
        capture_output=True,
        timeout=120,
    )
    assert out.is_file(), f"fixture blend was not written: {out}"
    return out


def _add_cube(
    name: str,
    location: tuple[float, float, float],
    material: str | None = None,
) -> str:
    material_lines = ""
    if material is not None:
        material_lines = (
            f"\nmat = bpy.data.materials.new({material!r})"
            f"\nob.data.materials.append(mat)"
        )
    return (
        "\nbm = bmesh.new()"
        "\nbmesh.ops.create_cube(bm, size=2.0)"
        f"\nme = bpy.data.meshes.new({name!r} + 'Mesh')"
        "\nbm.to_mesh(me)"
        "\nbm.free()"
        f"\nob = bpy.data.objects.new({name!r}, me)"
        "\nbpy.context.scene.collection.objects.link(ob)"
        f"\nob.location = {location!r}"
        f"{material_lines}"
    )


_ADD_EXTRA = (
    "\nextra = bpy.data.objects.new('Extra', None)"
    "\nbpy.context.scene.collection.objects.link(extra)"
    "\nextra.location = (0.0, 0.0, 1.0)"
)


@pytest.fixture(scope="module")
def blend_pair(tmp_path_factory: pytest.TempPathFactory) -> tuple[Path, Path]:
    """Scene A: Cube at origin (Clay material) + Blob sphere-ish cube.

    Scene B: Cube moved to x=2 with no material + an Extra empty.
    """
    tmp = tmp_path_factory.mktemp("wp01-blends")
    scene_a = _make_blend(
        tmp / "scene_a.blend",
        _add_cube("Cube", (0.0, 0.0, 0.0), "Clay")
        + _add_cube("Blob", (1.5, 0.0, 0.0)),
    )
    scene_b = _make_blend(
        tmp / "scene_b.blend",
        _add_cube("Cube", (2.0, 0.0, 0.0)) + _ADD_EXTRA,
    )
    return scene_a, scene_b


def _open(client: BlenderClient, path: Path) -> dict:
    opened = client.call("session.open", {"path": str(path)})
    assert opened["path"] == str(path)
    return opened


def _assert_clean_diff(client: BlenderClient, snapshot: str, expected_objects: int) -> None:
    diff = client.call("snapshot.diff", {"name": snapshot})
    assert diff["added"] == []
    assert diff["removed"] == []
    assert diff["modified"] == {}
    assert diff["unchanged"] == expected_objects


def _listing(client: BlenderClient) -> dict:
    return client.call("snapshot.list")


def test_save_restore_round_trip(
    client: BlenderClient, blend_pair: tuple[Path, Path]
) -> None:
    scene_a, scene_b = blend_pair
    _open(client, scene_a)

    saved = client.call("snapshot.save", {"name": "base", "note": "clean blockout"})
    assert saved["name"] == "base"
    assert saved["branch"] == "main"
    assert saved["parent"] is None
    assert saved["objects"] == 2
    assert saved["bytes"] > 1000
    assert Path(saved["path"]).is_file()
    assert Path(saved["path"]).name == "base.blend"
    assert saved["ms"] >= 0.0

    _open(client, scene_b)
    listing = _listing(client)
    assert listing["current_branch"] == "main"
    assert listing["current_snapshot"] == "base"
    assert listing["branches"] == {"main": "base"}
    entry = listing["snapshots"][0]
    assert entry["name"] == "base"
    assert entry["note"] == "clean blockout"
    assert entry["object_names"] == ["Blob", "Cube"]
    assert entry["objects"] == 2

    restored = client.call("snapshot.restore", {"name": "base"})
    assert restored["name"] == "base"
    assert restored["branch"] == "main"
    assert restored["objects"] == 2
    assert restored["restore_ms"] >= 0.0

    _assert_clean_diff(client, "base", 2)


def test_auto_naming_and_undo_steps(
    client: BlenderClient, blend_pair: tuple[Path, Path]
) -> None:
    scene_a, scene_b = blend_pair
    _open(client, scene_a)
    first = client.call("snapshot.save")
    assert first["name"] == "snap-0001"
    assert first["parent"] is None

    _open(client, scene_b)
    second = client.call("snapshot.save")
    assert second["name"] == "snap-0002"
    assert second["parent"] == "snap-0001"

    undone = client.call("snapshot.restore", {"steps": -1})
    assert undone["name"] == "snap-0001"
    listing = _listing(client)
    assert listing["current_snapshot"] == "snap-0001"
    _assert_clean_diff(client, "snap-0001", 2)

    # Live scene is scene A again; scene B snapshot still exists and diffs cleanly.
    diff_b = client.call("snapshot.diff", {"name": "snap-0002"})
    assert diff_b["added"] == ["Blob"]
    assert diff_b["removed"] == ["Extra"]
    assert "Cube" in diff_b["modified"]

    # Both the "-1" and "undo" aliases resolve to the previous snapshot.
    _open(client, scene_b)
    third = client.call("snapshot.save", {"name": "snap-0003"})
    assert third["parent"] == "snap-0001"
    via_alias = client.call("snapshot.restore", {"name": "-1"})
    assert via_alias["name"] == "snap-0001"

    # No parent left on snap-0001.
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("snapshot.restore", {"name": "undo"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND


def test_branch_create_switch_and_diverge(
    client: BlenderClient, blend_pair: tuple[Path, Path]
) -> None:
    scene_a, scene_b = blend_pair
    _open(client, scene_a)
    client.call("snapshot.save", {"name": "base"})

    created = client.call(
        "snapshot.branch", {"action": "create", "name": "detail", "from_snapshot": "base"}
    )
    assert created["action"] == "create"
    assert created["branch"] == "detail"
    assert created["snapshot"] == "base"
    assert created["branches"]["detail"] == "base"
    assert created["branches"]["main"] == "base"

    _open(client, scene_b)
    diverged = client.call("snapshot.save", {"name": "detail-1"})
    assert diverged["branch"] == "detail"
    assert diverged["parent"] == "base"

    listing = _listing(client)
    assert listing["current_branch"] == "detail"
    assert listing["current_snapshot"] == "detail-1"
    assert listing["branches"] == {"main": "base", "detail": "detail-1"}

    # Undo stays on the branch it was invoked from (moves the branch head).
    undone = client.call("snapshot.restore", {"steps": -1})
    assert undone["name"] == "base"
    assert undone["branch"] == "detail"
    listing = _listing(client)
    assert listing["current_branch"] == "detail"
    assert listing["current_snapshot"] == "base"
    assert listing["branches"] == {"main": "base", "detail": "base"}
    _assert_clean_diff(client, "base", 2)

    _open(client, scene_b)
    diverged_again = client.call("snapshot.save", {"name": "detail-2"})
    assert diverged_again["branch"] == "detail"
    assert diverged_again["parent"] == "base"

    switched_main = client.call("snapshot.branch", {"action": "switch", "name": "main"})
    assert switched_main["branch"] == "main"
    assert switched_main["snapshot"] == "base"
    assert switched_main["restored"] is True
    _assert_clean_diff(client, "base", 2)

    switched_detail = client.call("snapshot.branch", {"action": "switch", "name": "detail"})
    assert switched_detail["branch"] == "detail"
    assert switched_detail["snapshot"] == "detail-2"
    _assert_clean_diff(client, "detail-2", 2)

    # Cannot delete the branch we are on.
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("snapshot.branch", {"action": "delete", "name": "detail"})
    assert exc_info.value.code == ErrorCode.INVALID_STATE

    client.call("snapshot.branch", {"action": "switch", "name": "main"})
    deleted = client.call("snapshot.branch", {"action": "delete", "name": "detail"})
    assert deleted["action"] == "delete"
    assert "detail" not in deleted["branches"]

    with pytest.raises(BlenderRPCError) as exc_info2:
        client.call("snapshot.branch", {"action": "switch", "name": "detail"})
    assert exc_info2.value.code == ErrorCode.NOT_FOUND

    # Deleting a snapshot removes the file and metadata.
    snapshot_path = Path(
        next(s["path"] for s in _listing(client)["snapshots"] if s["name"] == "detail-1")
    )
    removed = client.call("snapshot.branch", {"action": "delete", "snapshot": "detail-1"})
    assert removed["snapshot"] == "detail-1"
    assert not snapshot_path.exists()
    assert all(s["name"] != "detail-1" for s in _listing(client)["snapshots"])
    with pytest.raises(BlenderRPCError) as exc_info3:
        client.call("snapshot.restore", {"name": "detail-1"})
    assert exc_info3.value.code == ErrorCode.NOT_FOUND


def test_diff_detects_added_removed_and_moved(
    client: BlenderClient, blend_pair: tuple[Path, Path]
) -> None:
    scene_a, scene_b = blend_pair
    _open(client, scene_a)
    client.call("snapshot.save", {"name": "base"})

    _open(client, scene_b)
    diff = client.call("snapshot.diff", {"name": "base"})
    assert diff["snapshot"] == "base"
    assert diff["branch"] == "main"
    assert diff["added"] == ["Extra"]
    assert diff["removed"] == ["Blob"]
    assert diff["unchanged"] == 0  # Cube exists in both, but is modified

    cube_changes = diff["modified"]["Cube"]
    assert cube_changes["location"] == {
        "before": [0.0, 0.0, 0.0],
        "after": [2.0, 0.0, 0.0],
    }
    assert cube_changes["materials"]["before"] == ["Clay"]
    assert cube_changes["materials"]["after"] == []

    # Diffing against the current snapshot is the default.
    current = client.call("snapshot.diff")
    assert current["snapshot"] == "base"
    assert current["added"] == ["Extra"]


def test_missing_snapshots_and_branches_raise_not_found(
    client: BlenderClient, blend_pair: tuple[Path, Path]
) -> None:
    scene_a, _ = blend_pair
    _open(client, scene_a)

    with pytest.raises(BlenderRPCError) as restore_err:
        client.call("snapshot.restore", {"name": "does-not-exist"})
    assert restore_err.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as undo_err:
        client.call("snapshot.restore", {"steps": -1})
    assert undo_err.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as diff_err:
        client.call("snapshot.diff", {"name": "does-not-exist"})
    assert diff_err.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as branch_create_err:
        client.call(
            "snapshot.branch",
            {"action": "create", "name": "ghost", "from_snapshot": "does-not-exist"},
        )
    assert branch_create_err.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as branch_switch_err:
        client.call("snapshot.branch", {"action": "switch", "name": "does-not-exist"})
    assert branch_switch_err.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as branch_delete_err:
        client.call("snapshot.branch", {"action": "delete", "name": "does-not-exist"})
    assert branch_delete_err.value.code == ErrorCode.NOT_FOUND

    # Nothing to restore and no current snapshot.
    with pytest.raises(BlenderRPCError) as no_target_err:
        client.call("snapshot.restore", {})
    assert no_target_err.value.code == ErrorCode.VALIDATION_ERROR


def test_snapshot_name_is_sanitized(
    client: BlenderClient, blend_pair: tuple[Path, Path]
) -> None:
    scene_a, _ = blend_pair
    _open(client, scene_a)
    saved = client.call("snapshot.save", {"name": "hero/head"})
    assert saved["name"] == "hero/head"
    assert Path(saved["path"]).name == "hero_head.blend"
    assert Path(saved["path"]).is_file()
    assert saved["parent"] is None

    restored = client.call("snapshot.restore", {"name": "hero/head"})
    assert restored["name"] == "hero/head"
    _assert_clean_diff(client, "hero/head", 2)


def test_delete_current_snapshot_restores_parent(
    client: BlenderClient, blend_pair: tuple[Path, Path]
) -> None:
    scene_a, scene_b = blend_pair
    _open(client, scene_a)
    client.call("snapshot.save", {"name": "base"})
    _open(client, scene_b)
    client.call("snapshot.save", {"name": "second"})

    removed = client.call("snapshot.branch", {"action": "delete", "snapshot": "second"})
    assert removed["snapshot"] == "second"
    assert removed["branches"] == {"main": "base"}
    listing = _listing(client)
    assert listing["current_snapshot"] == "base"
    _assert_clean_diff(client, "base", 2)
