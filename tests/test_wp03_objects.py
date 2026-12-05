"""WP-03 integration tests: object CRUD, transforms, duplication, joining, and errors.

These tests drive the real warm headless daemon through the BlenderClient. Because the
WP-03 branch only contains the skeleton session commands plus this package, deeper scene
assertions are made by saving the daemon scene to a temp .blend and inspecting it in a
short-lived `blender -b` subprocess (the fixture pattern from WORKPACKAGES.md).
"""

from __future__ import annotations

import json
import math
import subprocess
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY

DUMP_MARKER = "BA_WP03_DUMP="

COMMAND_NAMES = [
    "object.create",
    "object.transform",
    "object.set",
    "object.delete",
    "object.duplicate",
    "object.join",
]

MESH_TYPES = {
    "cube",
    "ico_sphere",
    "uv_sphere",
    "cylinder",
    "cone",
    "torus",
    "plane",
    "grid",
    "monkey",
    "mesh",
}

EXPECTED_TYPES = {
    "cube": "MESH",
    "ico_sphere": "MESH",
    "uv_sphere": "MESH",
    "cylinder": "MESH",
    "cone": "MESH",
    "torus": "MESH",
    "plane": "MESH",
    "grid": "MESH",
    "monkey": "MESH",
    "empty": "EMPTY",
    "camera": "CAMERA",
    "light": "LIGHT",
    "curve": "CURVE",
    "text": "FONT",
}


def _run_blender_eval(blend_path: Path, body: str) -> dict:
    code = (
        "import bpy, json, math\n"
        "bpy.context.view_layer.update()\n"
        + body
        + "\nprint("
        + repr(DUMP_MARKER)
        + " + json.dumps(out, default=str))\n"
    )
    proc = subprocess.run(
        [
            find_blender_binary(),
            "-b",
            str(blend_path),
            "--python-exit-code",
            "1",
            "--python-expr",
            code,
        ],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert proc.returncode == 0, (
        "Blender inspection subprocess failed.\nstdout="
        + proc.stdout[-2000:]
        + "\nstderr="
        + proc.stderr[-2000:]
    )
    for line in proc.stdout.splitlines():
        if line.startswith(DUMP_MARKER):
            return json.loads(line[len(DUMP_MARKER) :])
    raise AssertionError(
        "No dump marker in Blender output.\nstdout="
        + proc.stdout[-3000:]
        + "\nstderr="
        + proc.stderr[-2000:]
    )


def dump_scene(client: BlenderClient, tmp_path: Path, body: str, name: str = "dump.blend") -> dict:
    blend = tmp_path / name
    client.call("session.save", {"path": str(blend), "copy": True})
    assert blend.is_file()
    return _run_blender_eval(blend, body)


def make_fixture_blend(tmp_path: Path, py_body: str, name: str = "fixture.blend") -> Path:
    out = tmp_path / name
    code = (
        "import bpy\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        + py_body
        + "\nbpy.ops.wm.save_as_mainfile(filepath="
        + repr(str(out))
        + ")\n"
    )
    proc = subprocess.run(
        [
            find_blender_binary(),
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "--python-expr",
            code,
        ],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert proc.returncode == 0, proc.stderr[-2000:]
    assert out.is_file()
    return out


def test_spec_registry_entries(client: BlenderClient) -> None:
    for name in COMMAND_NAMES:
        spec = SPEC_REGISTRY.get(name)
        assert spec is not None, f"missing spec {name}"
        assert spec.category == "object"
        assert spec.summary and spec.description
        assert spec.examples, f"{name} needs at least one example"
        assert spec.params_schema.get("type") == "object"
        assert spec.result_schema.get("type") == "object"
        assert spec.mutating is True
        assert spec.returns_image is False
        assert spec.name in SPEC_REGISTRY.names()

    info = client.call("session.info")
    assert set(COMMAND_NAMES).issubset(set(info["commands"]))


def test_create_every_object_type(client: BlenderClient, tmp_path: Path) -> None:
    created = {}
    for kind, expected_type in EXPECTED_TYPES.items():
        result = client.call("object.create", {"type": kind, "name": f"Type_{kind}"})
        assert result["name"] == f"Type_{kind}"
        assert result["type"] == expected_type, (kind, result)
        assert result["primitive"] == kind
        assert result["location"] == [0.0, 0.0, 0.0]
        assert result["scale"] == [1.0, 1.0, 1.0]
        if kind in MESH_TYPES:
            assert result["vertices"] > 0
            assert result["polygons"] > 0
            assert result["edges"] > 0
        else:
            assert "vertices" not in result
        created[kind] = result

    explicit = client.call(
        "object.create",
        {
            "type": "mesh",
            "name": "Type_mesh",
            "params": {
                "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0], [0, 0, 1]],
                "faces": [[0, 1, 2], [0, 1, 3], [1, 2, 3], [0, 2, 3]],
            },
        },
    )
    assert explicit["type"] == "MESH"
    assert explicit["vertices"] == 4
    assert explicit["polygons"] == 4

    dump = dump_scene(
        client,
        tmp_path,
        """
out = {
    "count": len(bpy.data.objects),
    "types": {o.name: o.type for o in bpy.data.objects},
    "cube_verts": len(bpy.data.objects["Type_cube"].data.vertices),
    "cube_faces": len(bpy.data.objects["Type_cube"].data.polygons),
    "torus_verts": len(bpy.data.objects["Type_torus"].data.vertices),
    "monkey_verts": len(bpy.data.objects["Type_monkey"].data.vertices),
}
""",
    )
    assert dump["count"] == 15
    assert dump["cube_verts"] == 8 and dump["cube_faces"] == 6
    assert dump["torus_verts"] == 48 * 12
    assert dump["monkey_verts"] == 507


def test_create_special_type_parameters(client: BlenderClient, tmp_path: Path) -> None:
    client.call(
        "object.create",
        {
            "type": "camera",
            "name": "Cam",
            "location": [0, -5, 2],
            "params": {"lens": 85, "sensor_width": 32, "clip_end": 250, "camera_type": "PERSP"},
        },
    )
    client.call(
        "object.create",
        {
            "type": "light",
            "name": "Sun",
            "params": {"light_type": "SUN", "energy": 4, "color": [1.0, 0.9, 0.8]},
        },
    )
    client.call(
        "object.create",
        {
            "type": "light",
            "name": "Spot",
            "params": {"light_type": "SPOT", "energy": 500, "spot_size_degrees": 30, "shadow_soft_size": 0.1},
        },
    )
    client.call(
        "object.create",
        {
            "type": "light",
            "name": "Area",
            "params": {"light_type": "AREA", "energy": 250, "size": 2},
        },
    )
    client.call(
        "object.create",
        {
            "type": "light",
            "name": "Point",
            "params": {"light_type": "POINT", "energy": 100, "radius": 0.5},
        },
    )
    client.call(
        "object.create",
        {
            "type": "empty",
            "name": "Empty",
            "params": {"empty_display_type": "SPHERE", "empty_display_size": 0.5},
        },
    )
    client.call(
        "object.create",
        {
            "type": "curve",
            "name": "Curve",
            "params": {"points": [[0, 0, 0], [0, 0, 1], [1, 1, 1]], "cyclic": False, "extrude": 0.05},
        },
    )
    client.call(
        "object.create",
        {
            "type": "text",
            "name": "Text",
            "params": {"text": "Hello Blender", "size": 1.5, "extrude": 0.02, "align_x": "CENTER"},
        },
    )

    dump = dump_scene(
        client,
        tmp_path,
        """
cam = bpy.data.objects["Cam"].data
sun = bpy.data.objects["Sun"].data
spot = bpy.data.objects["Spot"].data
area = bpy.data.objects["Area"].data
point = bpy.data.objects["Point"].data
empty = bpy.data.objects["Empty"]
curve = bpy.data.objects["Curve"].data
text = bpy.data.objects["Text"].data
out = {
    "cam": {
        "lens": cam.lens,
        "sensor_width": cam.sensor_width,
        "clip_end": cam.clip_end,
        "type": cam.type,
        "location": list(bpy.data.objects["Cam"].location),
    },
    "sun": {"type": sun.type, "energy": sun.energy, "color": list(sun.color)},
    "spot": {
        "type": spot.type,
        "energy": spot.energy,
        "spot_size": spot.spot_size,
        "soft": spot.shadow_soft_size,
    },
    "area": {"type": area.type, "energy": area.energy, "size": area.size},
    "point": {"type": point.type, "energy": point.energy, "soft": point.shadow_soft_size},
    "empty": {"display": empty.empty_display_type, "display_size": empty.empty_display_size},
    "curve": {
        "type": curve.splines[0].type,
        "points": [[round(c, 4) for c in p.co] for p in curve.splines[0].points],
        "cyclic": curve.splines[0].use_cyclic_u,
        "bevel": curve.bevel_depth,
    },
    "text": {"body": text.body, "size": text.size, "extrude": text.extrude, "align": text.align_x},
}
""",
    )
    assert dump["cam"]["lens"] == 85
    assert dump["cam"]["sensor_width"] == 32
    assert dump["cam"]["clip_end"] == 250
    assert dump["cam"]["type"] == "PERSP"
    assert dump["cam"]["location"] == [0.0, -5.0, 2.0]

    assert dump["sun"]["type"] == "SUN"
    assert dump["sun"]["energy"] == 4
    assert dump["sun"]["color"] == pytest.approx([1.0, 0.9, 0.8])

    assert dump["spot"]["type"] == "SPOT"
    assert dump["spot"]["energy"] == 500
    assert dump["spot"]["spot_size"] == pytest.approx(math.radians(30))
    assert dump["spot"]["soft"] == pytest.approx(0.1)

    assert dump["area"]["type"] == "AREA" and dump["area"]["size"] == 2
    assert dump["point"]["type"] == "POINT" and dump["point"]["energy"] == 100
    assert dump["point"]["soft"] == pytest.approx(0.5)

    assert dump["empty"]["display"] == "SPHERE"
    assert dump["empty"]["display_size"] == pytest.approx(0.5)

    assert dump["curve"]["type"] == "POLY"
    assert len(dump["curve"]["points"]) == 3
    assert dump["curve"]["points"][2] == pytest.approx([1.0, 1.0, 1.0, 1.0])
    assert dump["curve"]["cyclic"] is False
    assert dump["curve"]["bevel"] == pytest.approx(0.05)

    assert dump["text"]["body"] == "Hello Blender"
    assert dump["text"]["size"] == pytest.approx(1.5)
    assert dump["text"]["align"] == "CENTER"


def test_create_with_parent_collection_and_smooth(client: BlenderClient, tmp_path: Path) -> None:
    client.call(
        "object.create",
        {"type": "empty", "name": "Parent", "location": [5, 0, 0]},
    )
    result = client.call(
        "object.create",
        {
            "type": "uv_sphere",
            "name": "Child",
            "location": [1, 2, 3],
            "rotation_degrees": [0, 0, 45],
            "scale": [2, 2, 2],
            "smooth": True,
            "parent": "Parent",
            "collection": "Props",
            "params": {"segments": 16, "rings": 8},
        },
    )
    assert result["parent"] == "Parent"
    assert result["collection"] == "Props"
    assert result["smooth"] is True
    assert result["rotation_degrees"] == pytest.approx([0.0, 0.0, 45.0], abs=1e-4)

    dump = dump_scene(
        client,
        tmp_path,
        """
child = bpy.data.objects["Child"]
out = {
    "world_loc": list(child.matrix_world.translation),
    "local_loc": list(child.location),
    "parent": child.parent.name if child.parent else None,
    "collections": [c.name for c in child.users_collection],
    "all_collections": sorted(c.name for c in bpy.data.collections),
    "smooth": all(p.use_smooth for p in child.data.polygons),
    "scale": list(child.scale),
    "rotation_deg": [math.degrees(a) for a in child.rotation_euler],
}
""",
    )
    assert dump["world_loc"] == pytest.approx([1.0, 2.0, 3.0])
    assert dump["parent"] == "Parent"
    assert dump["collections"] == ["Props"]
    assert "Props" in dump["all_collections"]
    assert dump["smooth"] is True
    assert dump["scale"] == pytest.approx([2.0, 2.0, 2.0])
    assert dump["rotation_deg"] == pytest.approx([0.0, 0.0, 45.0], abs=1e-4)


def test_transform_absolute_delta_and_look_at(client: BlenderClient) -> None:
    client.call("object.create", {"type": "empty", "name": "Pivot"})
    client.call("object.create", {"type": "empty", "name": "Aim"})

    moved = client.call(
        "object.transform",
        {
            "name": "Pivot",
            "location": [1, 2, 3],
            "rotation_degrees": [0, 0, 90],
            "scale": [2, 2, 2],
        },
    )
    assert moved["location"] == pytest.approx([1.0, 2.0, 3.0])
    assert moved["rotation_degrees"] == pytest.approx([0.0, 0.0, 90.0], abs=1e-4)
    assert moved["scale"] == pytest.approx([2.0, 2.0, 2.0])
    assert moved["applied"] is False

    delta = client.call(
        "object.transform",
        {
            "name": "Pivot",
            "location": [1, 0, 0],
            "rotation_degrees": [0, 0, 90],
            "scale": [0.5, 1, 1],
            "delta": True,
        },
    )
    assert delta["location"] == pytest.approx([2.0, 2.0, 3.0])
    assert delta["rotation_degrees"] == pytest.approx([0.0, 0.0, 180.0], abs=1e-4)
    assert delta["scale"] == pytest.approx([1.0, 2.0, 2.0])

    aimed = client.call("object.transform", {"name": "Aim", "look_at": [0, 10, 0]})
    # Default track axis is -Z with +Y up: the object's -Z axis must point at +Y.
    matrix = aimed["matrix_world"]
    neg_z = [-matrix[0][2], -matrix[1][2], -matrix[2][2]]
    assert neg_z == pytest.approx([0.0, 1.0, 0.0], abs=1e-4)
    up_y = [matrix[0][1], matrix[1][1], matrix[2][1]]
    assert up_y == pytest.approx([0.0, 0.0, 1.0], abs=1e-4)

    aimed_x = client.call(
        "object.transform",
        {"name": "Pivot", "look_at": [20, 2, 3], "track_axis": "X", "up_axis": "Z"},
    )
    m2 = aimed_x["matrix_world"]
    assert [m2[0][0], m2[1][0], m2[2][0]] == pytest.approx([1.0, 0.0, 0.0], abs=1e-4)


def test_apply_transform_bakes_mesh(client: BlenderClient, tmp_path: Path) -> None:
    client.call(
        "object.create",
        {
            "type": "cube",
            "name": "Baked",
            "location": [2, 0, 0],
            "rotation_degrees": [0, 0, 90],
            "scale": [2, 1, 1],
        },
    )
    result = client.call("object.transform", {"name": "Baked", "apply_transform": True})
    assert result["applied"] is True
    assert result["location"] == pytest.approx([0.0, 0.0, 0.0])
    assert result["rotation_degrees"] == pytest.approx([0.0, 0.0, 0.0], abs=1e-5)
    assert result["scale"] == pytest.approx([1.0, 1.0, 1.0])
    identity = [[1.0 if r == c else 0.0 for c in range(4)] for r in range(4)]
    for row_idx, row in enumerate(identity):
        assert result["matrix_world"][row_idx] == pytest.approx(row)

    dump = dump_scene(
        client,
        tmp_path,
        """
o = bpy.data.objects["Baked"]
xs = [v.co.x for v in o.data.vertices]
ys = [v.co.y for v in o.data.vertices]
out = {
    "verts": len(o.data.vertices),
    "x": [min(xs), max(xs)],
    "y": [min(ys), max(ys)],
    "location": list(o.location),
}
""",
    )
    assert dump["verts"] == 8
    # Cube scaled 2x/1x, rotated 90 deg about Z, then translated to x=2.
    assert dump["x"] == pytest.approx([1.0, 3.0], abs=1e-4)
    assert dump["y"] == pytest.approx([-2.0, 2.0], abs=1e-4)
    assert dump["location"] == pytest.approx([0.0, 0.0, 0.0])


def test_apply_transform_unshares_linked_mesh(client: BlenderClient, tmp_path: Path) -> None:
    client.call("object.create", {"type": "cube", "name": "SharedSrc"})
    client.call(
        "object.duplicate",
        {"name": "SharedSrc", "new_name": "SharedDup", "linked": True, "offset": [3, 0, 0]},
    )
    client.call("object.transform", {"name": "SharedDup", "scale": [2, 2, 2]})
    client.call("object.transform", {"name": "SharedDup", "apply_transform": True})

    dump = dump_scene(
        client,
        tmp_path,
        """
src = bpy.data.objects["SharedSrc"]
dup = bpy.data.objects["SharedDup"]
out = {
    "same_data": src.data.as_pointer() == dup.data.as_pointer(),
    "mesh_count": len(bpy.data.meshes),
    "src_scale": list(src.scale),
    "dup_scale": list(dup.scale),
    "src_x": max(v.co.x for v in src.data.vertices),
    "dup_x": max(v.co.x for v in dup.data.vertices),
}
""",
    )
    assert dump["same_data"] is False
    assert dump["mesh_count"] == 2
    assert dump["src_scale"] == pytest.approx([1.0, 1.0, 1.0])
    assert dump["dup_scale"] == pytest.approx([1.0, 1.0, 1.0])
    assert dump["src_x"] == pytest.approx(1.0)
    # apply_transform bakes the duplicate's full local matrix (offset x=3 plus 2x scale).
    assert dump["dup_x"] == pytest.approx(5.0)


def test_set_parent_visibility_smooth_and_custom_props(
    client: BlenderClient, tmp_path: Path
) -> None:
    client.call("object.create", {"type": "empty", "name": "RigRoot", "location": [10, 0, 0]})
    client.call("object.create", {"type": "cube", "name": "Prop", "location": [1, 2, 3]})
    client.call("object.create", {"type": "cube", "name": "Jumper", "location": [1, 0, 0]})

    parented = client.call("object.set", {"name": "Prop", "parent": "RigRoot"})
    assert parented["parent"] == "RigRoot"

    updated = client.call(
        "object.set",
        {
            "name": "Prop",
            "new_name": "PropRenamed",
            "hide_viewport": True,
            "hide_render": True,
            "smooth": True,
            "custom_props": {
                "gain": {
                    "default": 2.0,
                    "min": 0.0,
                    "max": 10.0,
                    "soft_min": 0.5,
                    "soft_max": 9.0,
                    "description": "Gain control",
                },
                "jaw_open": 0.25,
            },
        },
    )
    assert updated["name"] == "PropRenamed"
    assert updated["hide_viewport"] is True
    assert updated["hide_render"] is True
    assert updated["smooth"] is True
    assert updated["custom_props"]["gain"] == pytest.approx(2.0)
    assert updated["custom_props"]["jaw_open"] == pytest.approx(0.25)

    dump = dump_scene(
        client,
        tmp_path,
        """
o = bpy.data.objects["PropRenamed"]
ui = o.id_properties_ui("gain").as_dict()
jumper = bpy.data.objects["Jumper"]
# hide_viewport removes the object from depsgraph evaluation, so derive its world
# matrix from the parent chain instead of the possibly stale evaluated cache.
world = o.parent.matrix_world @ o.matrix_parent_inverse @ o.matrix_basis
out = {
    "world_loc": list(world.translation),
    "parent": o.parent.name if o.parent else None,
    "hide_viewport": o.hide_viewport,
    "hide_render": o.hide_render,
    "smooth": all(p.use_smooth for p in o.data.polygons),
    "props": {k: o[k] for k in o.keys() if not k.startswith("_")},
    "gain_ui": {
        "default": ui.get("default"),
        "min": ui.get("min"),
        "max": ui.get("max"),
        "soft_min": ui.get("soft_min"),
        "soft_max": ui.get("soft_max"),
        "description": ui.get("description"),
    },
    "jumper_world": list(jumper.matrix_world.translation),
}
""",
    )
    assert dump["world_loc"] == pytest.approx([1.0, 2.0, 3.0])
    assert dump["parent"] == "RigRoot"
    assert dump["hide_viewport"] is True
    assert dump["hide_render"] is True
    assert dump["smooth"] is True
    assert dump["props"]["gain"] == pytest.approx(2.0)
    assert dump["props"]["jaw_open"] == pytest.approx(0.25)
    assert dump["gain_ui"]["default"] == pytest.approx(2.0)
    assert dump["gain_ui"]["min"] == pytest.approx(0.0)
    assert dump["gain_ui"]["max"] == pytest.approx(10.0)
    assert dump["gain_ui"]["soft_min"] == pytest.approx(0.5)
    assert dump["gain_ui"]["soft_max"] == pytest.approx(9.0)
    assert dump["gain_ui"]["description"] == "Gain control"

    unparented = client.call("object.set", {"name": "PropRenamed", "parent": None})
    assert unparented["parent"] is None

    moved_coll = client.call("object.set", {"name": "PropRenamed", "collection": "Moved"})
    assert moved_coll["collection"] == "Moved"

    jumped = client.call("object.set", {"name": "Jumper", "parent": "RigRoot", "keep_transform": False})
    assert jumped["parent"] == "RigRoot"

    removed = client.call("object.set", {"name": "PropRenamed", "custom_props": {"gain": None}})
    assert "gain" not in removed["custom_props"]
    assert removed["custom_props"]["jaw_open"] == pytest.approx(0.25)

    dump2 = dump_scene(
        client,
        tmp_path,
        """
o = bpy.data.objects["PropRenamed"]
j = bpy.data.objects["Jumper"]
if o.parent is not None:
    world = o.parent.matrix_world @ o.matrix_parent_inverse @ o.matrix_basis
else:
    world = o.matrix_basis
out = {
    "world_loc": list(world.translation),
    "parent": o.parent.name if o.parent else None,
    "collections": [c.name for c in o.users_collection],
    "jumper_world": list(j.matrix_world.translation),
}
""",
        name="dump2.blend",
    )
    assert dump2["world_loc"] == pytest.approx([1.0, 2.0, 3.0])
    assert dump2["parent"] is None
    assert dump2["collections"] == ["Moved"]
    assert dump2["jumper_world"] == pytest.approx([11.0, 0.0, 0.0])


def test_delete_single_batch_purge_and_not_found(client: BlenderClient, tmp_path: Path) -> None:
    for name in ["DelA", "DelB", "DelC"]:
        client.call("object.create", {"type": "cube", "name": name})

    single = client.call("object.delete", {"name": "DelA"})
    assert single["deleted"] == ["DelA"]
    assert single["count"] == 1

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("object.delete", {"name": "Missing"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info2:
        client.call("object.delete", {"names": ["DelB", "Missing"], "purge_orphans": True})
    assert exc_info2.value.code == ErrorCode.NOT_FOUND
    # Atomic: DelB must survive the rejected batch.
    info = client.call("session.info")
    assert info["objects_count"] == 2

    batch = client.call("object.delete", {"names": ["DelB", "DelC"], "purge_orphans": True})
    assert batch["deleted"] == ["DelB", "DelC"]
    assert batch["count"] == 2
    assert batch["purged"] >= 2

    with pytest.raises(BlenderRPCError) as exc_info3:
        client.call("object.delete", {})
    assert exc_info3.value.code == ErrorCode.VALIDATION_ERROR

    dump = dump_scene(
        client,
        tmp_path,
        """
out = {"objects": len(bpy.data.objects), "meshes": len(bpy.data.meshes)}
""",
    )
    assert dump["objects"] == 0
    assert dump["meshes"] == 0


def test_duplicate_deep_linked_and_offsets(client: BlenderClient, tmp_path: Path) -> None:
    client.call(
        "object.create",
        {"type": "cube", "name": "Src", "location": [0, 1, 0], "smooth": True},
    )
    deep = client.call(
        "object.duplicate", {"name": "Src", "new_name": "Deep", "offset": [2, 0, 0]}
    )
    assert deep["name"] == "Deep"
    assert deep["source"] == "Src"
    assert deep["linked"] is False
    assert deep["location"] == pytest.approx([2.0, 1.0, 0.0])
    assert deep["vertices"] == 8
    assert deep["polygons"] == 6

    linked = client.call(
        "object.duplicate",
        {"name": "Src", "new_name": "Linked", "linked": True, "location": [0, 4, 0]},
    )
    assert linked["linked"] is True
    assert linked["location"] == pytest.approx([0.0, 4.0, 0.0])

    dump = dump_scene(
        client,
        tmp_path,
        """
src = bpy.data.objects["Src"]
deep = bpy.data.objects["Deep"]
linked = bpy.data.objects["Linked"]
out = {
    "src_data": src.data.as_pointer(),
    "deep_data": deep.data.as_pointer(),
    "linked_data": linked.data.as_pointer(),
    "mesh_count": len(bpy.data.meshes),
    "object_count": len(bpy.data.objects),
    "deep_users": deep.data.users,
    "linked_users": linked.data.users,
    "deep_smooth": all(p.use_smooth for p in deep.data.polygons),
}
""",
    )
    assert dump["deep_data"] != dump["src_data"]
    assert dump["linked_data"] == dump["src_data"]
    assert dump["mesh_count"] == 2
    assert dump["object_count"] == 3
    assert dump["deep_users"] == 1
    assert dump["linked_users"] == 2
    assert dump["deep_smooth"] is True

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("object.duplicate", {"name": "Missing"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info2:
        client.call("object.duplicate", {"name": "Src", "new_name": "Deep"})
    assert exc_info2.value.code == ErrorCode.INVALID_STATE


def test_join_transforms_geometry_and_removes_sources(
    client: BlenderClient, tmp_path: Path
) -> None:
    client.call("object.create", {"type": "cube", "name": "JoinA"})
    client.call("object.create", {"type": "cube", "name": "JoinB", "location": [3, 0, 0]})

    joined = client.call("object.join", {"target": "JoinA", "sources": ["JoinB"]})
    assert joined["target"] == "JoinA"
    assert joined["joined"] == ["JoinB"]
    assert joined["removed_sources"] is True
    assert joined["vertices"] == 16
    assert joined["edges"] == 24
    assert joined["polygons"] == 12

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("object.delete", {"name": "JoinB"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    dump = dump_scene(
        client,
        tmp_path,
        """
o = bpy.data.objects["JoinA"]
xs = [v.co.x for v in o.data.vertices]
ys = [v.co.y for v in o.data.vertices]
out = {
    "objects": sorted(bpy.data.objects.keys()),
    "verts": len(o.data.vertices),
    "faces": len(o.data.polygons),
    "x": [min(xs), max(xs)],
    "y": [min(ys), max(ys)],
}
""",
    )
    assert dump["objects"] == ["JoinA"]
    assert dump["verts"] == 16
    assert dump["faces"] == 12
    assert dump["x"] == pytest.approx([-1.0, 4.0], abs=1e-4)
    assert dump["y"] == pytest.approx([-1.0, 1.0], abs=1e-4)

    client.call("object.create", {"type": "cube", "name": "JoinC"})
    client.call("object.create", {"type": "cube", "name": "JoinD", "location": [1, 0, 0]})
    kept = client.call(
        "object.join", {"target": "JoinC", "sources": ["JoinD"], "remove_sources": False}
    )
    assert kept["removed_sources"] is False
    assert kept["vertices"] == 16
    assert client.call("session.info")["objects_count"] == 3


def test_join_material_slot_remap(client: BlenderClient, tmp_path: Path) -> None:
    fixture = make_fixture_blend(
        tmp_path,
        """
import bmesh

def add_cube(name, location, material_name):
    mesh = bpy.data.meshes.new(name + "Mesh")
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=2.0)
    bm.to_mesh(mesh)
    bm.free()
    material = bpy.data.materials.new(material_name)
    mesh.materials.append(material)
    obj = bpy.data.objects.new(name, mesh)
    obj.location = location
    bpy.context.scene.collection.objects.link(obj)

add_cube("RedCube", (0, 0, 0), "MatRed")
add_cube("BlueCube", (3, 0, 0), "MatBlue")
""",
    )
    client.call("session.open", {"path": str(fixture)})

    result = client.call("object.join", {"target": "RedCube", "sources": ["BlueCube"]})
    assert result["vertices"] == 16
    assert result["materials"] == ["MatRed", "MatBlue"]

    dump = dump_scene(
        client,
        tmp_path,
        """
o = bpy.data.objects["RedCube"]
counts = {}
for p in o.data.polygons:
    key = str(p.material_index)
    counts[key] = counts.get(key, 0) + 1
out = {
    "materials": [m.name for m in o.data.materials],
    "counts": counts,
    "objects": sorted(bpy.data.objects.keys()),
}
""",
    )
    assert dump["materials"] == ["MatRed", "MatBlue"]
    assert dump["counts"] == {"0": 6, "1": 6}
    assert dump["objects"] == ["RedCube"]


def test_error_paths(client: BlenderClient) -> None:
    client.call("object.create", {"type": "cube", "name": "ErrCube"})
    client.call("object.create", {"type": "camera", "name": "ErrCam"})
    client.call("object.create", {"type": "empty", "name": "ErrParent"})
    before = client.call("session.info")["objects_count"]

    def expect(code: str, cmd: str, params: dict) -> None:
        with pytest.raises(BlenderRPCError) as exc_info:
            client.call(cmd, params)
        assert exc_info.value.code == code, (cmd, params, exc_info.value.code, exc_info.value.message)

    expect(ErrorCode.INVALID_STATE, "object.create", {"type": "cube", "name": "ErrCube"})
    expect(ErrorCode.NOT_FOUND, "object.create", {"type": "cube", "name": "Orphan", "parent": "Nope"})
    expect(
        ErrorCode.VALIDATION_ERROR,
        "object.create",
        {"type": "cube", "rotation_euler": [0, 0, 0], "rotation_degrees": [0, 0, 0]},
    )
    expect(ErrorCode.VALIDATION_ERROR, "object.create", {"type": "light", "name": "BadLight", "params": {"light_type": "LASER"}})
    expect(ErrorCode.VALIDATION_ERROR, "object.create", {"type": "cube", "bogus": 1})
    expect(ErrorCode.VALIDATION_ERROR, "object.create", {"type": "mesh", "name": "NoData"})
    assert client.call("session.info")["objects_count"] == before

    expect(ErrorCode.NOT_FOUND, "object.transform", {"name": "Missing", "location": [0, 0, 0]})
    expect(ErrorCode.INVALID_STATE, "object.transform", {"name": "ErrCam", "apply_transform": True})
    expect(
        ErrorCode.VALIDATION_ERROR,
        "object.transform",
        {"name": "ErrCube", "look_at": [0, 0, 0], "rotation_euler": [0, 0, 0], "rotation_degrees": [0, 0, 0]},
    )
    expect(ErrorCode.INVALID_STATE, "object.transform", {"name": "ErrCube", "look_at": [0, 0, 0]})

    expect(ErrorCode.NOT_FOUND, "object.set", {"name": "Missing"})
    expect(ErrorCode.INVALID_STATE, "object.set", {"name": "ErrCam", "smooth": True})
    expect(ErrorCode.INVALID_STATE, "object.set", {"name": "ErrCube", "parent": "ErrCube"})
    expect(
        ErrorCode.VALIDATION_ERROR,
        "object.set",
        {"name": "ErrCube", "custom_props": {"bad": {"default": 1, "bogus": 2}}},
    )
    # The rejected custom prop batch must not have been partially applied.
    assert "bad" not in client.call("object.set", {"name": "ErrCube"})["custom_props"]

    expect(ErrorCode.INVALID_STATE, "object.set", {"name": "ErrCube", "new_name": "ErrCam"})

    client.call("object.set", {"name": "ErrCube", "parent": "ErrParent"})
    expect(ErrorCode.INVALID_STATE, "object.set", {"name": "ErrParent", "parent": "ErrCube"})

    expect(ErrorCode.VALIDATION_ERROR, "object.join", {"target": "ErrCube", "sources": []})
    expect(ErrorCode.INVALID_STATE, "object.join", {"target": "ErrCam", "sources": ["ErrCube"]})
    expect(ErrorCode.INVALID_STATE, "object.join", {"target": "ErrCube", "sources": ["ErrCam"]})
    expect(ErrorCode.INVALID_STATE, "object.join", {"target": "ErrCube", "sources": ["ErrCube"]})
    expect(ErrorCode.NOT_FOUND, "object.join", {"target": "ErrCube", "sources": ["Missing"]})
    expect(ErrorCode.NOT_FOUND, "object.duplicate", {"name": "Missing"})
