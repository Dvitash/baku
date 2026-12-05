"""WP-16 escape-hatch integration tests: rna.get, rna.set, ops.call, script.exec."""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode
from blender_agent_spec.registry import SPEC_REGISTRY

_FIXTURE_BODY = """
import bpy

scene = bpy.context.scene
verts = [
    (-1, -1, -1), (1, -1, -1), (1, 1, -1), (-1, 1, -1),
    (-1, -1, 1), (1, -1, 1), (1, 1, 1), (-1, 1, 1),
]
faces = [
    (0, 1, 2, 3), (4, 7, 6, 5), (0, 4, 5, 1),
    (1, 5, 6, 2), (2, 6, 7, 3), (3, 7, 4, 0),
]
mesh = bpy.data.meshes.new("CubeMesh")
mesh.from_pydata(verts, [], faces)
mesh.update()
cube = bpy.data.objects.new("Cube", mesh)
scene.collection.objects.link(cube)

material = bpy.data.materials.new("Mat")
material.use_nodes = True
mesh.materials.append(material)

cam_data = bpy.data.cameras.new("CamData")
cam = bpy.data.objects.new("Cam", cam_data)
scene.collection.objects.link(cam)

world = bpy.data.worlds.new("World")
world.use_nodes = True
scene.world = world
scene.render.fps = 24
scene.frame_end = 120

bpy.ops.wm.save_as_mainfile(filepath=__OUT__)
"""


def make_fixture_blend(tmp_path: Path, name: str = "wp16_fixture.blend") -> Path:
    """Build a tiny deterministic .blend fixture without relying on other WPs."""
    out = tmp_path / name
    code = (
        "import bpy\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        + _FIXTURE_BODY.replace("__OUT__", repr(str(out)))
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
        text=True,
        timeout=120,
    )
    assert out.is_file()
    return out


@pytest.fixture(scope="module")
def fixture_blend(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return make_fixture_blend(tmp_path_factory.mktemp("wp16"))


def _open(client: BlenderClient, blend: Path) -> None:
    opened = client.call("session.open", {"path": str(blend)})
    assert opened["objects"] >= 2
    assert opened["scene"]


def test_escape_specs_registered_with_complete_metadata() -> None:
    expected = {"rna.get", "rna.set", "ops.call", "script.exec"}
    assert expected.issubset(set(SPEC_REGISTRY.names()))
    for name in expected:
        spec = SPEC_REGISTRY.get(name)
        assert spec is not None
        assert spec.category == "escape"
        assert spec.summary
        assert spec.description
        assert spec.params_schema["type"] == "object"
        assert spec.result_schema["type"] == "object"
        assert spec.examples
        assert spec.returns_image is False
    assert SPEC_REGISTRY.get("rna.get").mutating is False
    assert SPEC_REGISTRY.get("rna.set").mutating is True
    assert SPEC_REGISTRY.get("ops.call").mutating is True
    assert SPEC_REGISTRY.get("script.exec").mutating is True


def test_rna_get_scene_data_brackets_and_errors(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open(client, fixture_blend)

    fps = client.call("rna.get", {"path": "scene.render.fps"})
    assert fps["value"] == 24
    assert fps["type"] == "int"
    assert fps["rna_type"] == "INT"
    assert fps["readonly"] is False

    location = client.call("rna.get", {"path": 'objects["Cube"].location'})
    assert location["value"] == [0.0, 0.0, 0.0]
    assert location["rna_type"] == "FLOAT"
    assert location["array_length"] == 3
    assert location["readonly"] is False

    data_name = client.call("rna.get", {"path": 'data.objects["Cube"].name'})
    assert data_name["value"] == "Cube"

    mesh_name = client.call("rna.get", {"path": 'objects["Cube"].data.name'})
    assert mesh_name["value"] == "CubeMesh"

    engine = client.call("rna.get", {"path": "scene.render.engine"})
    assert engine["rna_type"] == "ENUM"
    assert "BLENDER_EEVEE" in engine["enum"]

    node_name = client.call("rna.get", {"path": 'materials["Mat"].node_tree.nodes[0].name'})
    assert isinstance(node_name["value"], str) and node_name["value"]

    datablock = client.call("rna.get", {"path": 'objects["Cube"]'})
    assert datablock["value"]["name"] == "Cube"
    assert datablock["value"]["id_type"] == "Object"

    collection = client.call("rna.get", {"path": "objects"})
    assert {item["name"] for item in collection["value"]} == {"Cube", "Cam"}

    with pytest.raises(BlenderRPCError) as missing:
        client.call("rna.get", {"path": 'objects["Nope"].name'})
    assert missing.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as bad_attr:
        client.call("rna.get", {"path": "objects.nope"})
    assert bad_attr.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as bad_syntax:
        client.call("rna.get", {"path": "scene..render"})
    assert bad_syntax.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as bad_root:
        client.call("rna.get", {"path": "nonsense.property"})
    assert bad_root.value.code == ErrorCode.NOT_FOUND


def test_rna_set_scalars_vectors_custom_props_and_validation(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open(client, fixture_blend)

    fps = client.call("rna.set", {"path": "scene.render.fps", "value": 12})
    assert fps["previous"] == 24
    assert fps["value"] == 12
    assert fps["changed"] is True
    assert client.call("rna.get", {"path": "scene.render.fps"})["value"] == 12

    frame_end = client.call("rna.set", {"path": "scene.frame_end", "value": 240})
    assert frame_end["previous"] == 120
    assert frame_end["value"] == 240
    assert client.call("rna.get", {"path": "scene.frame_end"})["value"] == 240

    moved = client.call(
        "rna.set", {"path": 'objects["Cube"].location', "value": [1.5, -2, 3]}
    )
    assert moved["previous"] == [0.0, 0.0, 0.0]
    assert moved["value"] == [1.5, -2.0, 3.0]
    assert client.call("rna.get", {"path": 'objects["Cube"].location'})["value"] == [
        1.5,
        -2.0,
        3.0,
    ]

    indexed = client.call(
        "rna.set", {"path": 'objects["Cube"].location[2]', "value": 7}
    )
    assert indexed["previous"] == 3.0
    assert indexed["value"] == 7.0
    assert client.call("rna.get", {"path": 'objects["Cube"].location[2]'})["value"] == 7.0

    created = client.call(
        "rna.set", {"path": 'objects["Cube"]["jaw_open"]', "value": 0.35}
    )
    assert created["previous"] is None
    assert created["value"] == 0.35
    assert created["changed"] is True
    assert (
        client.call("rna.get", {"path": 'objects["Cube"]["jaw_open"]'})["value"] == 0.35
    )

    updated = client.call(
        "rna.set", {"path": 'objects["Cube"]["jaw_open"]', "value": 0.8}
    )
    assert updated["previous"] == 0.35
    assert updated["value"] == 0.8

    camera = client.call("rna.set", {"path": "scene.camera", "value": "Cam"})
    assert camera["previous"] is None
    assert camera["value"]["name"] == "Cam"
    assert client.call("rna.get", {"path": "scene.camera"})["value"]["name"] == "Cam"

    with pytest.raises(BlenderRPCError) as bad_type:
        client.call("rna.set", {"path": "scene.render.fps", "value": "fast"})
    assert bad_type.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as bad_vector:
        client.call(
            "rna.set", {"path": 'objects["Cube"].location', "value": [1.0, 2.0]}
        )
    assert bad_vector.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as bad_enum:
        client.call("rna.set", {"path": "scene.render.engine", "value": "NOT_AN_ENGINE"})
    assert bad_enum.value.code == ErrorCode.VALIDATION_ERROR
    assert "BLENDER_EEVEE" in bad_enum.value.details.get("available", [])

    with pytest.raises(BlenderRPCError) as readonly:
        client.call("rna.set", {"path": 'objects["Cube"].users', "value": 99})
    assert readonly.value.code == ErrorCode.INVALID_STATE
    assert "readonly" in readonly.value.message.lower()

    with pytest.raises(BlenderRPCError) as missing:
        client.call("rna.set", {"path": 'objects["Cube"].no_such_prop', "value": 1})
    assert missing.value.code == ErrorCode.NOT_FOUND


def test_ops_call_headless_safe_ui_only_and_override(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open(client, fixture_blend)
    before = client.call("session.info")["objects_count"]

    added = client.call(
        "ops.call", {"op": "mesh.primitive_cube_add", "args": {"size": 2.0}}
    )
    assert added["polled"] is True
    assert added["status"] == ["FINISHED"]
    assert added["ms"] >= 0.0
    assert client.call("session.info")["objects_count"] == before + 1

    with pytest.raises(BlenderRPCError) as ui_only:
        client.call("ops.call", {"op": "ed.undo"})
    assert ui_only.value.code == ErrorCode.INVALID_STATE
    assert "poll" in ui_only.value.message.lower()
    assert ui_only.value.details.get("op") == "ed.undo"

    with pytest.raises(BlenderRPCError) as unknown:
        client.call("ops.call", {"op": "mesh.not_a_real_operator"})
    assert unknown.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as unknown_category:
        client.call("ops.call", {"op": "not_a_category.some_operator"})
    assert unknown_category.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as bad_override:
        client.call(
            "ops.call",
            {
                "op": "object.mode_set",
                "args": {"mode": "EDIT"},
                "context_override": {"active_object": "MissingObject"},
            },
        )
    assert bad_override.value.code == ErrorCode.NOT_FOUND

    entered = client.call(
        "ops.call",
        {
            "op": "object.mode_set",
            "args": {"mode": "EDIT"},
            "context_override": {
                "active_object": "Cube",
                "selected_objects": ["Cube"],
            },
        },
    )
    assert entered["status"] == ["FINISHED"]
    entered_mode = client.call("script.exec", {"code": "result = bpy.context.mode"})
    assert entered_mode["result"] == "EDIT_MESH"

    # Make the real context active object explicit, then leave edit mode through
    # a plain ops.call (a temp_override mode_set does not restore the global mode).
    client.call(
        "script.exec",
        {
            "code": (
                "bpy.context.view_layer.objects.active = bpy.data.objects['Cube']\n"
                "result = bpy.context.active_object.name"
            )
        },
    )
    exited = client.call(
        "ops.call", {"op": "object.mode_set", "args": {"mode": "OBJECT"}}
    )
    assert exited["status"] == ["FINISHED"]
    mode = client.call("script.exec", {"code": "result = bpy.context.mode"})
    assert mode["result"] == "OBJECT"


def test_script_exec_creates_mesh_and_captures_output(client: BlenderClient) -> None:
    code = """
import bpy
import bmesh
import sys

mesh = bpy.data.meshes.new("ScriptMesh")
bm = bmesh.new()
bmesh.ops.create_cube(bm, size=2.0)
bm.to_mesh(mesh)
bm.free()
obj = bpy.data.objects.new("ScriptObj", mesh)
bpy.context.scene.collection.objects.link(obj)
print("created", obj.name)
print("diagnostic", file=sys.stderr)
result = {"name": obj.name, "verts": len(mesh.vertices), "location": list(obj.location)}
"""
    response = client.call("script.exec", {"code": code})
    assert "created ScriptObj" in response["stdout"]
    assert "diagnostic" in response["stderr"]
    assert response["result"]["name"] == "ScriptObj"
    assert response["result"]["verts"] == 8
    assert response["result"]["location"] == [0.0, 0.0, 0.0]
    assert response["serializable"] is True
    assert response["exec_ms"] >= 0.0
    assert client.call("session.info")["objects_count"] == 1
    assert client.call("rna.get", {"path": 'objects["ScriptObj"].type'})["value"] == "MESH"

    params_response = client.call(
        "script.exec",
        {"code": "result = params['a'] * params['b']", "params": {"a": 6, "b": 7}},
    )
    assert params_response["result"] == 42

    vector_response = client.call(
        "script.exec",
        {"code": "result = mathutils.Vector((1.0, 2.0, 3.0))"},
    )
    assert vector_response["result"] == [1.0, 2.0, 3.0]


def test_script_exec_errors_timeout_and_daemon_survival(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as failed:
        client.call(
            "script.exec",
            {"code": "print('before-failure')\nraise RuntimeError('boom')"},
        )
    assert failed.value.code == ErrorCode.BLENDER_ERROR
    assert "RuntimeError" in failed.value.message
    assert "before-failure" in failed.value.details.get("stdout", "")
    assert "RuntimeError" in failed.value.details.get("traceback", "")
    assert client.call("session.ping")["pong"] is True

    with pytest.raises(BlenderRPCError) as timed_out:
        client.call(
            "script.exec",
            {"code": "import time\ntime.sleep(5)", "timeout_ms": 100},
        )
    assert timed_out.value.code == ErrorCode.BLENDER_ERROR
    assert "timed out" in timed_out.value.message
    assert client.call("session.ping")["pong"] is True

    with pytest.raises(BlenderRPCError) as exited:
        client.call("script.exec", {"code": "raise SystemExit(3)"})
    assert exited.value.code == ErrorCode.BLENDER_ERROR
    assert client.call("session.ping")["pong"] is True
