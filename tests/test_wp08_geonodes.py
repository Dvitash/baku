"""WP-08: declarative Geometry Nodes graphs (integration tests)."""

from __future__ import annotations

import subprocess
import textwrap
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode


@pytest.fixture(scope="session")
def fixture_blend(tmp_path_factory: pytest.TempPathFactory) -> Path:
    """A tiny scene: Cube (mesh), Sphere (mesh), Camera, and a ShaderNodeTree."""
    out = tmp_path_factory.mktemp("wp08") / "geonodes_fixture.blend"
    body = textwrap.dedent(
        f"""
        import bpy
        bpy.ops.wm.read_factory_settings(use_empty=True)

        bpy.ops.mesh.primitive_cube_add(size=2, location=(0, 0, 0))
        cube = bpy.context.object
        cube.name = "Cube"

        bpy.ops.mesh.primitive_uv_sphere_add(radius=0.5, location=(3, 0, 0))
        sphere = bpy.context.object
        sphere.name = "Sphere"

        bpy.ops.object.camera_add(location=(0, -6, 2))
        camera = bpy.context.object
        camera.name = "Camera"
        bpy.context.scene.camera = camera

        shader_group = bpy.data.node_groups.new("WP08ShaderGroup", "ShaderNodeTree")
        shader_group.use_fake_user = True

        bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})
        """
    )
    proc = subprocess.run(
        [
            find_blender_binary(),
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "--python-expr",
            body,
        ],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"fixture build failed:\n{proc.stdout}\n{proc.stderr}")
    assert out.is_file()
    return out


def _open(client: BlenderClient, fixture: Path) -> None:
    client.call("session.open", {"path": str(fixture)})


def _standard_graph(object_name: str = "Cube", group_name: str = "WP08_TestGraph") -> dict:
    return {
        "object": object_name,
        "group_name": group_name,
        "interface_inputs": [
            {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
            {
                "name": "Amount",
                "socket_type": "NodeSocketFloat",
                "default": 0.0,
                "min": -4.0,
                "max": 4.0,
                "description": "Signed Z offset",
            },
        ],
        "interface_outputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}],
        "nodes": [
            {"name": "Combine", "type": "ShaderNodeCombineXYZ"},
            {"name": "Set Position", "type": "GeometryNodeSetPosition"},
            {
                "name": "Subdivide",
                "type": "GeometryNodeSubdivideMesh",
                "inputs": {"Level": 2},
            },
        ],
        "links": [
            {"from": "Group Input.Geometry", "to": "Subdivide.Mesh"},
            {"from": "Subdivide.Mesh", "to": "Set Position.Geometry"},
            {"from": "Group Input.Amount", "to": "Combine.Z"},
            {"from": "Combine.Vector", "to": "Set Position.Offset"},
            {"from": "Set Position.Geometry", "to": "Group Output.Geometry"},
        ],
        "input_values": {"Amount": 0.0},
    }


def test_geonodes_apply_and_inspect_roundtrip(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open(client, fixture_blend)
    applied = client.call("geonodes.apply", _standard_graph())

    assert applied["object"] == "Cube"
    assert applied["object_type"] == "MESH"
    assert applied["node_group"] == "WP08_TestGraph"
    assert applied["modifier"] == "GeometryNodes"
    assert applied["nodes"] == 5  # 3 declared + auto Group Input/Output
    assert applied["links"] == 5
    assert applied["input_values"]["Amount"] == pytest.approx(0.0)
    amount = next(s for s in applied["interface_inputs"] if s["name"] == "Amount")
    assert amount["identifier"].startswith("Socket_")
    assert amount["default"] == pytest.approx(0.0)
    assert amount["min"] == pytest.approx(-4.0)
    assert amount["max"] == pytest.approx(4.0)
    assert amount["description"] == "Signed Z offset"
    assert amount["value"] == pytest.approx(0.0)

    inspected = client.call("geonodes.inspect", {"object": "Cube"})
    assert inspected["node_group"] == "WP08_TestGraph"
    assert inspected["modifier_type"] == "NODES"
    names = {node["name"]: node for node in inspected["nodes"]}
    assert names["Combine"]["type"] == "ShaderNodeCombineXYZ"
    assert names["Set Position"]["type"] == "GeometryNodeSetPosition"
    assert names["Subdivide"]["type"] == "GeometryNodeSubdivideMesh"
    assert any(node["type"] == "NodeGroupInput" for node in inspected["nodes"])
    assert any(node["type"] == "NodeGroupOutput" for node in inspected["nodes"])

    set_position = names["Set Position"]
    offset = next(sock for sock in set_position["inputs"] if sock["name"] == "Offset")
    assert offset["linked"] is True
    assert offset["link_from"] == {"node": "Combine", "socket": "Vector"}
    sub_level = next(
        sock for sock in names["Subdivide"]["inputs"] if sock["name"] == "Level"
    )
    assert sub_level["default"] == 2

    assert len(inspected["links"]) == 5
    topo = {(link["from_node"], link["to_node"]) for link in inspected["links"]}
    assert ("Group Input", "Subdivide") in topo
    assert ("Set Position", "Group Output") in topo

    evaluated = inspected["evaluated"]
    assert evaluated["vertex_count"] > 8  # SubdivideMesh actually ran
    assert evaluated["face_count"] > 6
    bbox = evaluated["world_bbox"]
    assert bbox["min"][2] == pytest.approx(-1.0, abs=1e-4)
    assert bbox["max"][2] == pytest.approx(1.0, abs=1e-4)

    # Updating only input_values must reuse the existing graph and move geometry.
    again = client.call(
        "geonodes.apply", {"object": "Cube", "input_values": {"Amount": 1.5}}
    )
    assert again["modifier"] == applied["modifier"]
    assert again["node_group"] == applied["node_group"]
    assert again["nodes"] == 5
    assert again["links"] == 5
    assert again["input_values"]["Amount"] == pytest.approx(1.5)

    moved = client.call("geonodes.inspect", {"object": "Cube"})
    moved_bbox = moved["evaluated"]["world_bbox"]
    assert moved_bbox["min"][2] == pytest.approx(0.5, abs=1e-4)
    assert moved_bbox["max"][2] == pytest.approx(2.5, abs=1e-4)
    assert moved["evaluated"]["vertex_count"] == evaluated["vertex_count"]


def test_geonodes_auto_group_io_and_single_node_wiring(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open(client, fixture_blend)
    applied = client.call(
        "geonodes.apply",
        {
            "object": "Cube",
            "group_name": "WP08_Auto",
            "nodes": [
                {
                    "name": "Lift",
                    "type": "GeometryNodeSetPosition",
                    "inputs": {"Offset": [0.0, 0.0, 0.5]},
                }
            ],
        },
    )
    assert applied["nodes"] == 3
    assert applied["links"] == 2
    assert [s["name"] for s in applied["interface_inputs"]] == ["Geometry"]
    assert [s["name"] for s in applied["interface_outputs"]] == ["Geometry"]

    inspected = client.call("geonodes.inspect", {"object": "Cube"})
    assert {node["type"] for node in inspected["nodes"]} == {
        "NodeGroupInput",
        "GeometryNodeSetPosition",
        "NodeGroupOutput",
    }
    assert inspected["evaluated"]["world_bbox"]["min"][2] == pytest.approx(-0.5)
    assert inspected["evaluated"]["world_bbox"]["max"][2] == pytest.approx(1.5)

    # Explicit [node, socket] endpoints and explicit from_/to_ fields also work.
    applied2 = client.call(
        "geonodes.apply",
        {
            "object": "Cube",
            "group_name": "WP08_Auto2",
            "nodes": [
                {"id": "src", "type": "GeometryNodeSubdivideMesh", "inputs": {"Level": 1}},
                {"id": "dst", "type": "GeometryNodeSetPosition"},
            ],
            "links": [
                {"from": ["src", "Mesh"], "to": ["dst", "Geometry"]},
                {
                    "from_node": "dst",
                    "from_socket": "Geometry",
                    "to_node": "Group Output",
                    "to_socket": "Geometry",
                },
                {
                    "from_node": "Group Input",
                    "from_socket": "Geometry",
                    "to_node": "src",
                    "to_socket": "Mesh",
                },
            ],
        },
    )
    assert applied2["nodes"] == 4
    assert applied2["links"] == 3
    names = {node["name"]: node["type"] for node in client.call(
        "geonodes.inspect", {"object": "Cube"}
    )["nodes"]}
    assert names["src"] == "GeometryNodeSubdivideMesh"
    assert names["dst"] == "GeometryNodeSetPosition"


def test_geonodes_interface_socket_types_and_values(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open(client, fixture_blend)
    applied = client.call(
        "geonodes.apply",
        {
            "object": "Cube",
            "group_name": "WP08_Interface",
            "interface_inputs": [
                {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
                {
                    "name": "Count",
                    "socket_type": "NodeSocketInt",
                    "default": 3,
                    "min": 1,
                    "max": 8,
                },
                {
                    "name": "Offset",
                    "socket_type": "NodeSocketVector",
                    "default": [0.0, 0.0, 0.25],
                },
                {"name": "Enabled", "socket_type": "NodeSocketBool", "default": True},
                {"name": "Label", "socket_type": "NodeSocketString", "default": "hi"},
                {
                    "name": "Tint",
                    "socket_type": "NodeSocketColor",
                    "default": [1.0, 0.5, 0.2, 1.0],
                },
            ],
            "interface_outputs": [
                {"name": "Geometry", "socket_type": "NodeSocketGeometry"}
            ],
            "input_values": {
                "Count": 5,
                "Offset": [0.0, 0.0, 1.25],
                "Enabled": False,
                "Label": "hello",
                "Tint": [0.1, 0.2, 0.3, 1.0],
            },
        },
    )
    by_name = {s["name"]: s for s in applied["interface_inputs"]}
    assert by_name["Count"]["identifier"].startswith("Socket_")
    assert by_name["Count"]["min"] == 1
    assert by_name["Count"]["max"] == 8
    assert by_name["Offset"]["default"] == pytest.approx([0.0, 0.0, 0.25])
    assert by_name["Tint"]["default"] == pytest.approx([1.0, 0.5, 0.2, 1.0])
    assert applied["input_values"]["Count"] == 5
    assert applied["input_values"]["Offset"] == pytest.approx([0.0, 0.0, 1.25])
    assert applied["input_values"]["Enabled"] is False
    assert applied["input_values"]["Label"] == "hello"
    assert applied["input_values"]["Tint"] == pytest.approx([0.1, 0.2, 0.3, 1.0])

    # Setting by Blender identifier is supported too.
    count_identifier = by_name["Count"]["identifier"]
    updated = client.call(
        "geonodes.apply",
        {"object": "Cube", "input_values": {count_identifier: 7}},
    )
    assert updated["input_values"]["Count"] == 7

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "geonodes.apply", {"object": "Cube", "input_values": {"Count": 99}}
        )
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info2:
        client.call(
            "geonodes.apply", {"object": "Cube", "input_values": {"Nope": 1}}
        )
    assert exc_info2.value.code == ErrorCode.VALIDATION_ERROR
    assert "Count" in exc_info2.value.details["available"]


def test_geonodes_patch_preserves_links_and_updates_props(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open(client, fixture_blend)
    first = client.call(
        "geonodes.apply",
        {
            "object": "Cube",
            "group_name": "WP08_Patch",
            "nodes": [
                {
                    "name": "Smooth",
                    "type": "GeometryNodeSetShadeSmooth",
                    "props": {"domain": "FACE"},
                    "inputs": {"Shade Smooth": True},
                }
            ],
        },
    )
    assert first["links"] == 2  # auto-wired single node

    patched = client.call(
        "geonodes.apply",
        {
            "object": "Cube",
            "group_name": "WP08_Patch",
            "mode": "patch",
            "nodes": [
                {
                    "name": "Smooth",
                    "type": "GeometryNodeSetShadeSmooth",
                    "props": {"domain": "EDGE"},
                    "inputs": {"Shade Smooth": False},
                },
                {
                    "name": "Delete",
                    "type": "GeometryNodeDeleteGeometry",
                    "props": {"domain": "POINT", "mode": "ALL"},
                },
            ],
        },
    )
    assert patched["links"] == 2  # patch does not rewrite existing wiring
    inspected = client.call("geonodes.inspect", {"object": "Cube", "evaluate": False})
    nodes = {node["name"]: node for node in inspected["nodes"]}
    assert "Smooth" in nodes and "Delete" in nodes
    assert nodes["Smooth"]["props"]["domain"] == "EDGE"
    smooth_input = next(
        sock for sock in nodes["Smooth"]["inputs"] if sock["name"] == "Shade Smooth"
    )
    assert smooth_input["default"] is False
    assert nodes["Delete"]["props"]["domain"] == "POINT"
    assert nodes["Delete"]["props"]["mode"] == "ALL"
    assert inspected["evaluated"] is None


def test_geonodes_replace_rebuilds_nodes_but_keeps_interface(
    client: BlenderClient, fixture_blend: Path
) -> None:
    _open(client, fixture_blend)
    client.call("geonodes.apply", _standard_graph(group_name="WP08_Replace"))

    replaced = client.call(
        "geonodes.apply",
        {
            "object": "Cube",
            "group_name": "WP08_Replace",
            "nodes": [{"name": "Smooth", "type": "GeometryNodeSetShadeSmooth"}],
        },
    )
    assert replaced["nodes"] == 3
    assert replaced["links"] == 2
    # interface_inputs omitted -> preserved, including the original modifier value
    inputs = {s["name"]: s for s in replaced["interface_inputs"]}
    assert set(inputs) >= {"Geometry", "Amount"}
    assert replaced["input_values"]["Amount"] == pytest.approx(0.0)

    inspected = client.call("geonodes.inspect", {"object": "Cube", "evaluate": False})
    types = {node["type"] for node in inspected["nodes"]}
    assert "GeometryNodeSubdivideMesh" not in types
    assert "GeometryNodeSetPosition" not in types
    assert "GeometryNodeSetShadeSmooth" in types

    # An explicit replace of the interface drops sockets that are not declared.
    client.call(
        "geonodes.apply",
        {
            "object": "Cube",
            "group_name": "WP08_Replace",
            "interface_inputs": [
                {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
                {"name": "Only", "socket_type": "NodeSocketFloat", "default": 2.0},
            ],
            "interface_outputs": [
                {"name": "Geometry", "socket_type": "NodeSocketGeometry"}
            ],
        },
    )
    after = client.call("geonodes.inspect", {"object": "Cube", "evaluate": False})
    assert {s["name"] for s in after["interface_inputs"]} == {"Geometry", "Only"}
    assert after["input_values"]["Only"] == pytest.approx(2.0)


def test_geonodes_error_cases(client: BlenderClient, fixture_blend: Path) -> None:
    _open(client, fixture_blend)

    with pytest.raises(BlenderRPCError) as missing:
        client.call(
            "geonodes.apply",
            {"object": "DoesNotExist", "nodes": []},
        )
    assert missing.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as camera:
        client.call("geonodes.apply", {"object": "Camera", "nodes": []})
    assert camera.value.code == ErrorCode.INVALID_STATE

    with pytest.raises(BlenderRPCError) as wrong_group:
        client.call(
            "geonodes.apply",
            {"object": "Cube", "group_name": "WP08ShaderGroup", "nodes": []},
        )
    assert wrong_group.value.code == ErrorCode.INVALID_STATE

    with pytest.raises(BlenderRPCError) as bad_node:
        client.call(
            "geonodes.apply",
            {
                "object": "Cube",
                "group_name": "WP08_BadNode",
                "nodes": [{"name": "Nope", "type": "GeometryNodeDoesNotExist"}],
            },
        )
    assert bad_node.value.code == ErrorCode.VALIDATION_ERROR
    assert bad_node.value.details["available"]

    with pytest.raises(BlenderRPCError) as bad_socket:
        client.call(
            "geonodes.apply",
            {
                "object": "Cube",
                "group_name": "WP08_BadSocket",
                "nodes": [
                    {"name": "Set Position", "type": "GeometryNodeSetPosition"}
                ],
                "links": [
                    {"from": "Group Input.Nope", "to": "Set Position.Geometry"}
                ],
            },
        )
    assert bad_socket.value.code == ErrorCode.VALIDATION_ERROR
    assert "Geometry" in bad_socket.value.details["available"]

    with pytest.raises(BlenderRPCError) as bad_prop:
        client.call(
            "geonodes.apply",
            {
                "object": "Cube",
                "group_name": "WP08_BadProp",
                "nodes": [
                    {
                        "name": "Smooth",
                        "type": "GeometryNodeSetShadeSmooth",
                        "props": {"domain": "NOT_A_DOMAIN"},
                    }
                ],
            },
        )
    assert bad_prop.value.code == ErrorCode.VALIDATION_ERROR
    assert "domain" in bad_prop.value.details["available"]

    with pytest.raises(BlenderRPCError) as no_modifier:
        client.call("geonodes.inspect", {"object": "Sphere"})
    assert no_modifier.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as bad_modifier:
        client.call(
            "geonodes.inspect", {"object": "Cube", "modifier": "NoSuchModifier"}
        )
    assert bad_modifier.value.code == ErrorCode.NOT_FOUND
