"""WP-07 modifier command integration tests (real headless Blender daemon)."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode

_JSON_MARKER = "WP07_JSON:"

_FIXTURE_BODY = '''
import bpy
import bmesh

bpy.ops.wm.read_factory_settings(use_empty=True)

mesh = bpy.data.meshes.new("CubeMesh")
bm = bmesh.new()
bmesh.ops.create_cube(bm, size=2.0)
bm.to_mesh(mesh)
bm.free()
material = bpy.data.materials.new("Mat")
mesh.materials.append(material)

cube = bpy.data.objects.new("Cube", mesh)
bpy.context.scene.collection.objects.link(cube)
cube.location = (1.0, 0.0, 0.0)

target = bpy.data.objects.new("Target", None)
bpy.context.scene.collection.objects.link(target)
target.location = (0.0, 1.0, 0.0)

light_data = bpy.data.lights.new("LampData", type="POINT")
lamp = bpy.data.objects.new("Lamp", light_data)
bpy.context.scene.collection.objects.link(lamp)
lamp.location = (3.0, 3.0, 3.0)

bpy.ops.wm.save_as_mainfile(filepath={blend_path!r})
'''

_INSPECT_BODY = '''
import json

import bpy

obj = bpy.data.objects["Cube"]
summary = {
    "mesh_name": obj.data.name,
    "verts": len(obj.data.vertices),
    "polys": len(obj.data.polygons),
    "materials": [m.name for m in obj.data.materials],
    "modifiers": [],
}
for mod in obj.modifiers:
    entry = {
        "name": mod.name,
        "type": mod.type,
        "show_viewport": mod.show_viewport,
        "show_render": mod.show_render,
    }
    if mod.type == "SUBSURF":
        entry.update(
            levels=mod.levels,
            render_levels=mod.render_levels,
            subdivision_type=mod.subdivision_type,
        )
    elif mod.type == "BEVEL":
        entry.update(width=round(mod.width, 5), segments=mod.segments, limit_method=mod.limit_method)
    elif mod.type == "DISPLACE":
        entry.update(
            strength=round(mod.strength, 5),
            mid_level=round(mod.mid_level, 5),
            texture_coords=mod.texture_coords,
            texture=mod.texture.name if mod.texture else None,
        )
        if mod.texture:
            entry.update(
                texture_type=mod.texture.type,
                texture_noise_scale=round(mod.texture.noise_scale, 5),
                texture_noise_depth=mod.texture.noise_depth,
                texture_noise_basis=mod.texture.noise_basis,
            )
    elif mod.type == "MIRROR":
        entry.update(
            use_axis=list(mod.use_axis),
            use_clip=mod.use_clip,
            mirror_object=mod.mirror_object.name if mod.mirror_object else None,
        )
    summary["modifiers"].append(entry)

coords = [v.co for v in obj.data.vertices]
if coords:
    summary["bbox"] = [
        round(min(c.x for c in coords), 4),
        round(max(c.x for c in coords), 4),
        round(min(c.y for c in coords), 4),
        round(max(c.y for c in coords), 4),
        round(min(c.z for c in coords), 4),
        round(max(c.z for c in coords), 4),
    ]
else:
    summary["bbox"] = None

print("WP07_JSON:" + json.dumps(summary))
'''


@pytest.fixture(scope="session")
def cube_blend(tmp_path_factory: pytest.TempPathFactory) -> Path:
    """Create one tiny .blend fixture (cube + material + target empty + point light)."""
    fixture_dir = tmp_path_factory.mktemp("wp07-fixture")
    blend_path = fixture_dir / "modifier_fixture.blend"
    script_path = fixture_dir / "make_fixture.py"
    script_path.write_text(_FIXTURE_BODY.format(blend_path=str(blend_path)))
    proc = subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python", str(script_path)],
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert blend_path.is_file()
    return blend_path


def _open_cube(client: BlenderClient, cube_blend: Path) -> None:
    opened = client.call("session.open", {"path": str(cube_blend)})
    assert opened["objects"] == 3


def _inspect(tmp_path: Path, blend_path: Path) -> dict:
    """Load a saved .blend in a throwaway Blender process and dump the modifier summary."""
    script_path = tmp_path / "inspect_scene.py"
    script_path.write_text(_INSPECT_BODY)
    proc = subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", str(blend_path), "--python", str(script_path)],
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    for line in proc.stdout.splitlines():
        if line.startswith(_JSON_MARKER):
            return json.loads(line[len(_JSON_MARKER) :])
    raise AssertionError(f"No {_JSON_MARKER} line in Blender output:\n{proc.stdout}\n{proc.stderr}")


def _save_and_inspect(client: BlenderClient, tmp_path: Path, name: str = "scene.blend") -> dict:
    path = tmp_path / name
    client.call("session.save", {"path": str(path)})
    return _inspect(tmp_path, path)


def test_add_subsurf_and_clouds_displace(client: BlenderClient, cube_blend: Path, tmp_path: Path) -> None:
    _open_cube(client, cube_blend)

    added = client.call(
        "modifier.add",
        {
            "object": "Cube",
            "type": "SUBSURF",
            "name": "Subsurf",
            "props": {"levels": 2, "render_levels": 3, "subdivision_type": "CATMULL_CLARK"},
        },
    )
    assert added == {
        "object": "Cube",
        "modifier": "Subsurf",
        "type": "SUBSURF",
        "index": 0,
        "show_viewport": True,
        "show_render": True,
        "texture": None,
    }

    displaced = client.call(
        "modifier.add",
        {
            "object": "Cube",
            "type": "DISPLACE",
            "props": {"strength": 0.5, "mid_level": 0.4, "texture_coords": "LOCAL"},
            "texture": {
                "type": "CLOUDS",
                "noise_scale": 0.3,
                "noise_depth": 2,
                "noise_basis": "BLENDER_ORIGINAL",
            },
        },
    )
    assert displaced["modifier"] == "Displace"
    assert displaced["index"] == 1
    assert displaced["texture"] == "Displace_tex"

    summary = _save_and_inspect(client, tmp_path)
    assert summary["verts"] == 8  # modifiers are not baked yet
    assert summary["materials"] == ["Mat"]
    assert [m["name"] for m in summary["modifiers"]] == ["Subsurf", "Displace"]

    subsurf, displace = summary["modifiers"]
    assert subsurf["type"] == "SUBSURF"
    assert subsurf["levels"] == 2
    assert subsurf["render_levels"] == 3
    assert subsurf["subdivision_type"] == "CATMULL_CLARK"
    assert displace["strength"] == 0.5
    assert displace["mid_level"] == 0.4
    assert displace["texture_coords"] == "LOCAL"
    assert displace["texture"] == "Displace_tex"
    assert displace["texture_type"] == "CLOUDS"
    assert displace["texture_noise_scale"] == 0.3
    assert displace["texture_noise_depth"] == 2
    assert displace["texture_noise_basis"] == "BLENDER_ORIGINAL"


def test_set_props_toggle_and_reorder(client: BlenderClient, cube_blend: Path, tmp_path: Path) -> None:
    _open_cube(client, cube_blend)
    client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "name": "Subsurf", "props": {"levels": 1}})
    client.call("modifier.add", {"object": "Cube", "type": "BEVEL", "name": "Bevel"})

    updated = client.call(
        "modifier.set",
        {
            "object": "Cube",
            "name": "Bevel",
            "props": {"width": 0.02, "segments": 3, "limit_method": "NONE"},
            "show_render": False,
            "index": 0,
        },
    )
    assert updated["modifier"] == "Bevel"
    assert updated["previous_index"] == 1
    assert updated["index"] == 0
    assert updated["show_viewport"] is True
    assert updated["show_render"] is False

    toggled = client.call("modifier.set", {"object": "Cube", "name": "Subsurf", "show_viewport": False})
    assert toggled["index"] == 1
    assert toggled["show_viewport"] is False

    summary = _save_and_inspect(client, tmp_path)
    assert [m["name"] for m in summary["modifiers"]] == ["Bevel", "Subsurf"]
    bevel, subsurf = summary["modifiers"]
    assert bevel["width"] == 0.02
    assert bevel["segments"] == 3
    assert bevel["limit_method"] == "NONE"
    assert bevel["show_render"] is False
    assert subsurf["show_viewport"] is False


def test_apply_subsurf_multiplies_vertices_and_preserves_materials(
    client: BlenderClient, cube_blend: Path, tmp_path: Path
) -> None:
    _open_cube(client, cube_blend)
    client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "name": "Subsurf", "props": {"levels": 2}})

    applied = client.call("modifier.apply", {"object": "Cube", "name": "Subsurf"})
    assert applied["applied"] == ["Subsurf"]
    assert applied["remaining"] == []
    assert applied["verts"] == 98  # 8 -> 98 vertices after two Catmull-Clark levels
    assert applied["polys"] == 96
    assert applied["edges"] == 192

    summary = _save_and_inspect(client, tmp_path)
    assert summary["modifiers"] == []
    assert summary["verts"] == 98
    assert summary["polys"] == 96
    assert summary["materials"] == ["Mat"]
    assert summary["mesh_name"] == "CubeMesh"  # mesh datablock name preserved


def test_apply_leaves_later_modifiers_in_place(client: BlenderClient, cube_blend: Path, tmp_path: Path) -> None:
    _open_cube(client, cube_blend)
    client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "name": "Subsurf", "props": {"levels": 2}})
    client.call(
        "modifier.add",
        {"object": "Cube", "type": "SMOOTH", "name": "Smooth", "props": {"factor": 0.5, "iterations": 2}},
    )

    first = client.call("modifier.apply", {"object": "Cube", "name": "Subsurf"})
    assert first["applied"] == ["Subsurf"]
    assert first["remaining"] == ["Smooth"]
    assert first["verts"] == 98

    second = client.call("modifier.apply", {"object": "Cube", "all": True})
    assert second["applied"] == ["Smooth"]
    assert second["remaining"] == []
    assert second["verts"] == 98
    assert _save_and_inspect(client, tmp_path)["modifiers"] == []


def test_apply_all_bakes_displacement(client: BlenderClient, cube_blend: Path, tmp_path: Path) -> None:
    # Control: bake subsurf alone so the displaced result can be compared against it.
    _open_cube(client, cube_blend)
    client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "name": "Subsurf", "props": {"levels": 1}})
    control = client.call("modifier.apply", {"object": "Cube", "all": True})
    control_summary = _save_and_inspect(client, tmp_path, "control.blend")
    assert control_summary["bbox"] is not None

    _open_cube(client, cube_blend)
    client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "name": "Subsurf", "props": {"levels": 1}})
    client.call(
        "modifier.add",
        {
            "object": "Cube",
            "type": "DISPLACE",
            "name": "Displace",
            "props": {"strength": 0.6, "mid_level": 0.5, "texture_coords": "LOCAL"},
            "texture": {"type": "CLOUDS", "noise_scale": 0.3, "noise_depth": 2},
        },
    )

    applied = client.call("modifier.apply", {"object": "Cube", "all": True})
    assert applied["applied"] == ["Subsurf", "Displace"]
    assert applied["remaining"] == []
    assert applied["verts"] == control["verts"] > 8

    summary = _save_and_inspect(client, tmp_path, "displaced.blend")
    assert summary["modifiers"] == []
    assert summary["materials"] == ["Mat"]
    bbox = summary["bbox"]
    assert bbox is not None and control_summary["bbox"] is not None
    assert max(abs(a - b) for a, b in zip(bbox, control_summary["bbox"])) > 0.02


def test_remove_modifier(client: BlenderClient, cube_blend: Path) -> None:
    _open_cube(client, cube_blend)
    client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "name": "Subsurf"})
    client.call("modifier.add", {"object": "Cube", "type": "MIRROR", "name": "Mirror"})

    removed = client.call("modifier.remove", {"object": "Cube", "name": "Subsurf"})
    assert removed == {"object": "Cube", "removed": "Subsurf", "remaining": 1, "modifiers": ["Mirror"]}

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.remove", {"object": "Cube", "name": "Subsurf"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND
    assert exc_info.value.details["available"] == ["Mirror"]


def test_mirror_axis_shorthand_and_object_pointer(client: BlenderClient, cube_blend: Path, tmp_path: Path) -> None:
    _open_cube(client, cube_blend)
    added = client.call(
        "modifier.add",
        {
            "object": "Cube",
            "type": "MIRROR",
            "props": {"use_axis": "XY", "use_clip": True, "mirror_object": "Target"},
        },
    )
    assert added["type"] == "MIRROR"

    summary = _save_and_inspect(client, tmp_path)
    mirror = summary["modifiers"][0]
    assert mirror["use_axis"] == [True, True, False]
    assert mirror["use_clip"] is True
    assert mirror["mirror_object"] == "Target"


def test_errors_and_rollback(client: BlenderClient, cube_blend: Path) -> None:
    _open_cube(client, cube_blend)

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.add", {"object": "Cube", "type": "NOT_A_MODIFIER"})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR
    assert "SUBSURF" in exc_info.value.details["available"]

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "props": {"bogus_prop": 1}})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR
    assert "levels" in exc_info.value.details["available"]

    # Failed adds must be rolled back completely.
    rolled_back = client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "name": "Subsurf"})
    assert rolled_back["index"] == 0

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.add", {"object": "Cube", "type": "SUBSURF", "name": "TexFail", "texture": {"type": "CLOUDS"}})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR
    assert client.call("modifier.add", {"object": "Cube", "type": "SMOOTH", "name": "AfterFail"})["index"] == 1

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.add", {"object": "Missing", "type": "SUBSURF"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.add", {"object": "Cube", "type": "MIRROR", "props": {"mirror_object": "Nope"}})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.set", {"object": "Cube", "name": "MissingModifier"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.set", {"object": "Cube", "name": "Subsurf", "index": 99})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.apply", {"object": "Cube"})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.apply", {"object": "Cube", "name": "MissingModifier"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.apply", {"object": "Lamp", "all": True})
    assert exc_info.value.code == ErrorCode.INVALID_STATE

    client.call("modifier.set", {"object": "Cube", "name": "Subsurf", "show_viewport": False})
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("modifier.apply", {"object": "Cube", "name": "Subsurf"})
    assert exc_info.value.code == ErrorCode.INVALID_STATE
