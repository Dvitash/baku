"""WP-06 integration tests: declarative node graphs for materials, worlds, groups,
compositor, and geometry nodes."""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode


def make_fixture_blend(tmp_path: Path, py_body: str, name: str = "fixture.blend") -> Path:
    """Create a tiny .blend fixture with a cold Blender subprocess (zero WP deps)."""
    out = tmp_path / name
    code = (
        "import bpy, bmesh\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        f"{py_body}\n"
        f"bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    )
    proc = subprocess.run(
        [
            find_blender_binary(),
            "-b",
            "--factory-startup",
            "--python-expr",
            code,
        ],
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, proc.stderr[-3000:]
    assert out.is_file()
    return out


CLAY_NODES = [
    {"name": "TexCoord", "type": "ShaderNodeTexCoord", "location": [-900, 200]},
    {
        "name": "Noise",
        "type": "ShaderNodeTexNoise",
        "label": "Clay Noise",
        "location": [-650, 300],
        "props": {"noise_dimensions": "3D"},
        "inputs": {"Scale": 12.0, "Detail": 6.0, "Roughness": 0.62},
    },
    {
        "name": "Voronoi",
        "type": "ShaderNodeTexVoronoi",
        "location": [-650, -50],
        "inputs": {"Scale": 18.0, "Randomness": 0.9},
    },
    {
        "name": "Mix",
        "type": "ShaderNodeMixRGB",
        "location": [-380, 150],
        "props": {"blend_type": "MULTIPLY"},
        "inputs": {"Factor": 0.45},
    },
    {
        "name": "Bump",
        "type": "ShaderNodeBump",
        "location": [-150, 150],
        "inputs": {"Strength": 0.35, "Distance": 0.05},
    },
    {
        "name": "Principled",
        "type": "ShaderNodeBsdfPrincipled",
        "location": [100, 150],
        "inputs": {
            "Base Color": [0.78, 0.42, 0.24, 1.0],
            "Roughness": 0.72,
            "Subsurface Weight": 0.08,
        },
    },
    {"name": "Output", "type": "ShaderNodeOutputMaterial", "location": [380, 150]},
]

CLAY_LINKS = [
    {"from": "TexCoord.Generated", "to": "Noise.Vector"},
    {"from": "TexCoord.Generated", "to": "Voronoi.Vector"},
    {"from": "Noise.Color", "to": "Mix.Color1"},
    {"from": ["Voronoi", "Color"], "to": {"node": "Mix", "socket": "Color2"}},
    {"from": "Mix.Color", "to": "Principled.Base Color"},
    {"from": "Noise.Factor", "to": "Bump.Height"},
    {"from": "Bump.Normal", "to": "Principled.Normal"},
    {"from": "Principled.BSDF", "to": "Output.Surface"},
]


def apply_clay(client: BlenderClient) -> dict:
    return client.call(
        "nodegraph.apply",
        {
            "target_type": "material",
            "target": "ClayMat",
            "mode": "replace",
            "nodes": CLAY_NODES,
            "links": CLAY_LINKS,
        },
    )


def test_apply_material_graph_and_inspect(client: BlenderClient, tmp_path: Path) -> None:
    blend = make_fixture_blend(tmp_path, "bpy.data.materials.new('ClayMat')")
    client.call("session.open", {"path": str(blend)})

    result = apply_clay(client)
    assert result["target_type"] == "material"
    assert result["target"] == "ClayMat"
    assert result["node_tree_type"] == "ShaderNodeTree"
    assert result["mode"] == "replace"
    assert result["removed_nodes"] == 2  # factory Principled BSDF + Material Output
    assert sorted(result["created_nodes"]) == sorted(n["name"] for n in CLAY_NODES)
    assert result["node_count"] == 7
    assert result["link_count"] == 8

    graph = client.call(
        "nodegraph.inspect", {"target_type": "material", "target": "ClayMat"}
    )
    assert graph["node_count"] == 7
    assert graph["link_count"] == 8
    nodes = {node["name"]: node for node in graph["nodes"]}
    assert set(nodes) == {n["name"] for n in CLAY_NODES}
    assert nodes["Noise"]["type"] == "ShaderNodeTexNoise"
    assert nodes["Noise"]["label"] == "Clay Noise"
    assert nodes["Noise"]["props"]["noise_dimensions"] == "3D"
    assert nodes["Mix"]["props"]["blend_type"] == "MULTIPLY"
    assert nodes["TexCoord"]["location"] == [-900.0, 200.0]

    noise_inputs = {sock["name"]: sock for sock in nodes["Noise"]["inputs"]}
    assert noise_inputs["Scale"]["default_value"] == pytest.approx(12.0)
    assert noise_inputs["Detail"]["default_value"] == pytest.approx(6.0)
    assert noise_inputs["Vector"]["linked"] is True
    assert noise_inputs["Vector"]["type"] == "NodeSocketVector"

    principled_inputs = {sock["name"]: sock for sock in nodes["Principled"]["inputs"]}
    assert principled_inputs["Base Color"]["default_value"] == pytest.approx(
        [0.78, 0.42, 0.24, 1.0], abs=1e-4
    )
    assert principled_inputs["Normal"]["linked"] is True

    links = {
        (link["from_node"], link["from_socket"], link["to_node"], link["to_socket"])
        for link in graph["links"]
    }
    assert ("TexCoord", "Generated", "Noise", "Vector") in links
    assert ("Noise", "Factor", "Bump", "Height") in links
    assert ("Principled", "BSDF", "Output", "Surface") in links

    # A second inspect must be stable and read-only.
    assert client.call(
        "nodegraph.inspect", {"target_type": "material", "target": "ClayMat"}
    )["node_count"] == 7


def test_patch_socket_value_keeps_existing_graph(client: BlenderClient, tmp_path: Path) -> None:
    blend = make_fixture_blend(tmp_path, "bpy.data.materials.new('ClayMat')")
    client.call("session.open", {"path": str(blend)})
    apply_clay(client)

    patch = client.call(
        "nodegraph.apply",
        {
            "target_type": "material",
            "target": "ClayMat",
            "mode": "patch",
            "nodes": [
                {
                    "name": "Noise",
                    "inputs": {"Scale": 28.5},
                },
                {
                    "name": "Base Color",
                    "type": "ShaderNodeRGB",
                    "location": [-380, -300],
                },
                {
                    "name": "Principled",
                    "inputs": {"Base Color": {"index": 1, "value": 0.9}},
                },
                {"name": "Voronoi", "inputs": {"Randomness": 0.2}},
            ],
            "links": [
                {"from": "Base Color.Color", "to": "Mix.Color1"},
            ],
        },
    )
    assert patch["mode"] == "patch"
    assert patch["removed_nodes"] == 0
    assert patch["created_nodes"] == ["Base Color"]
    assert sorted(patch["updated_nodes"]) == ["Noise", "Principled", "Voronoi"]
    assert patch["node_count"] == 8
    assert patch["link_count"] == 8  # one link replaced, none added

    graph = client.call(
        "nodegraph.inspect", {"target_type": "material", "target": "ClayMat"}
    )
    nodes = {node["name"]: node for node in graph["nodes"]}
    noise_inputs = {sock["name"]: sock for sock in nodes["Noise"]["inputs"]}
    assert noise_inputs["Scale"]["default_value"] == pytest.approx(28.5)
    assert nodes["Noise"]["label"] == "Clay Noise"  # untouched

    principled_inputs = {sock["name"]: sock for sock in nodes["Principled"]["inputs"]}
    assert principled_inputs["Base Color"]["default_value"] == pytest.approx(
        [0.78, 0.9, 0.24, 1.0], abs=1e-4
    )

    links = {
        (link["from_node"], link["from_socket"], link["to_node"], link["to_socket"])
        for link in graph["links"]
    }
    assert ("Base Color", "Color", "Mix", "Color1") in links
    assert ("TexCoord", "Generated", "Noise", "Vector") in links


def test_world_graph_replace_and_inspect(client: BlenderClient) -> None:
    result = client.call(
        "nodegraph.apply",
        {
            "target_type": "world",
            "mode": "replace",
            "nodes": [
                {"name": "Sky", "type": "ShaderNodeTexSky", "location": [-500, 100]},
                {
                    "name": "Background",
                    "type": "ShaderNodeBackground",
                    "location": [-200, 100],
                    "inputs": {"Color": [0.05, 0.2, 0.6, 1.0], "Strength": 2.5},
                },
                {"name": "World Output", "type": "ShaderNodeOutputWorld", "location": [100, 100]},
            ],
            "links": [
                {"from": "Sky.Color", "to": "Background.Color"},
                {"from": "Background.Background", "to": "World Output.Surface"},
            ],
        },
    )
    assert result["target_type"] == "world"
    assert result["target"] == "World"
    assert result["node_count"] == 3
    assert result["link_count"] == 2

    graph = client.call("nodegraph.inspect", {"target_type": "world"})
    assert graph["target"] == "World"
    assert graph["node_count"] == 3
    nodes = {node["name"]: node for node in graph["nodes"]}
    bg_inputs = {sock["name"]: sock for sock in nodes["Background"]["inputs"]}
    assert bg_inputs["Color"]["default_value"] == pytest.approx(
        [0.05, 0.2, 0.6, 1.0], abs=1e-4
    )
    assert bg_inputs["Strength"]["default_value"] == pytest.approx(2.5)


def test_socket_typo_lists_available_sockets(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "nodegraph.apply",
            {
                "target_type": "material",
                "target": "TypoMat",
                "nodes": [
                    {
                        "name": "P",
                        "type": "ShaderNodeBsdfPrincipled",
                        "inputs": {"Roughnes": 0.5},
                    }
                ],
            },
        )
    err = exc_info.value
    assert err.code == ErrorCode.VALIDATION_ERROR
    assert "Roughness" in err.message
    assert "Roughness" in err.details["available"]
    assert err.details["direction"] == "input"


def test_node_type_typo_has_suggestions(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "nodegraph.apply",
            {
                "target_type": "material",
                "target": "TypoMat2",
                "nodes": [{"name": "Bad", "type": "ShaderNodeBsdfPrincipld"}],
            },
        )
    err = exc_info.value
    assert err.code == ErrorCode.VALIDATION_ERROR
    assert any("Principled" in item for item in err.details["suggestions"])


def test_link_to_unknown_socket_reports_available(client: BlenderClient, tmp_path: Path) -> None:
    blend = make_fixture_blend(tmp_path, "bpy.data.materials.new('LinkMat')")
    client.call("session.open", {"path": str(blend)})
    client.call(
        "nodegraph.apply",
        {
            "target_type": "material",
            "target": "LinkMat",
            "nodes": [
                {"name": "Noise", "type": "ShaderNodeTexNoise"},
                {"name": "Output", "type": "ShaderNodeOutputMaterial"},
            ],
        },
    )
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "nodegraph.apply",
            {
                "target_type": "material",
                "target": "LinkMat",
                "mode": "patch",
                "links": [{"from": "Noise.Facy", "to": "Output.Surface"}],
            },
        )
    err = exc_info.value
    assert err.code == ErrorCode.VALIDATION_ERROR
    assert "Factor" in err.details["available"]
    assert err.details["direction"] == "output"


def test_node_names_with_dots_and_explicit_link_dict(client: BlenderClient) -> None:
    # Also exercises apply creating a missing material target.
    result = client.call(
        "nodegraph.apply",
        {
            "target_type": "material",
            "target": "DotMat",
            "mode": "replace",
            "nodes": [
                {"name": "Value", "type": "ShaderNodeValue"},

                {
                    "name": "Math.001",
                    "type": "ShaderNodeMath",
                    "props": {"operation": "MULTIPLY"},
                    "inputs": {"Value": 2.0},
                },
                {"name": "Principled", "type": "ShaderNodeBsdfPrincipled"},
                {"name": "Output", "type": "ShaderNodeOutputMaterial"},
            ],
            "links": [
                {"from": "Value.Value", "to": "Math.001.Value"},
                {
                    "from_node": "Math.001",
                    "from_socket": "Value",
                    "to_node": "Principled",
                    "to_socket": "Roughness",
                },
                {
                    "from_node": "Principled",
                    "from_socket": "BSDF",
                    "to_node": "Output",
                    "to_socket": "Surface",
                },
            ],
        },
    )
    assert result["target"] == "DotMat"
    assert "Math.001" in {node["name"] for node in result["nodes"]}
    links = {
        (link["from_node"], link["from_socket"], link["to_node"], link["to_socket"])
        for link in result["links"]
    }
    assert ("Value", "Value", "Math.001", "Value") in links
    assert ("Math.001", "Value", "Principled", "Roughness") in links

    graph = client.call("nodegraph.inspect", {"target_type": "material", "target": "DotMat"})
    assert graph["node_count"] == 4
    assert graph["link_count"] == 3


def test_inspect_missing_material_returns_not_found(client: BlenderClient) -> None:
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "nodegraph.inspect", {"target_type": "material", "target": "DoesNotExist"}
        )
    assert exc_info.value.code == ErrorCode.NOT_FOUND
    assert exc_info.value.details["kind"] == "Material"


def test_node_group_interface_and_inspect(client: BlenderClient) -> None:
    result = client.call(
        "nodegraph.apply",
        {
            "target_type": "node_group",
            "target": "ClaySurface",
            "node_group_type": "ShaderNodeTree",
            "mode": "replace",
            "interface": [
                {
                    "name": "Scale",
                    "in_out": "INPUT",
                    "socket_type": "NodeSocketFloat",
                    "default": 2.5,
                    "min": 0.0,
                    "max": 10.0,
                    "description": "Clay noise scale",
                },
                {"name": "Shader", "in_out": "OUTPUT", "socket_type": "NodeSocketShader"},
            ],
            "nodes": [
                {"name": "Group Input", "type": "NodeGroupInput", "location": [-400, 0]},
                {"name": "Group Output", "type": "NodeGroupOutput", "location": [300, 0]},
            ],
            "links": [],
        },
    )
    assert result["node_tree_type"] == "ShaderNodeTree"
    assert result["node_count"] == 2
    assert {item["name"] for item in result["interface"]} == {"Scale", "Shader"}

    graph = client.call(
        "nodegraph.inspect", {"target_type": "node_group", "target": "ClaySurface"}
    )
    interface = {item["name"]: item for item in graph["interface"]}
    assert interface["Scale"]["in_out"] == "INPUT"
    assert interface["Scale"]["default_value"] == pytest.approx(2.5)
    assert interface["Scale"]["min_value"] == pytest.approx(0.0)
    assert interface["Scale"]["description"] == "Clay noise scale"
    assert interface["Scale"]["identifier"] != ""
    assert interface["Shader"]["socket_type"] == "NodeSocketShader"

    nodes = {node["name"]: node for node in graph["nodes"]}
    group_input_outputs = {sock["name"]: sock for sock in nodes["Group Input"]["outputs"]}
    assert "Scale" in group_input_outputs
    group_output_inputs = {sock["name"]: sock for sock in nodes["Group Output"]["inputs"]}
    assert "Shader" in group_output_inputs


def test_compositor_graph(client: BlenderClient) -> None:
    result = client.call(
        "nodegraph.apply",
        {
            "target_type": "compositor",
            "target": "Comp",
            "mode": "replace",
            "nodes": [
                {
                    "name": "Render Layers",
                    "type": "CompositorNodeRLayers",
                    "location": [-500, 0],
                },
                {
                    "name": "Glare",
                    "type": "CompositorNodeGlare",
                    "location": [-200, 0],
                    "inputs": {"Threshold": 0.8, "Strength": 0.6},
                },
                {"name": "Viewer", "type": "CompositorNodeViewer", "location": [100, 0]},
            ],
            "links": [
                {"from": "Render Layers.Image", "to": "Glare.Image"},
                {"from": "Glare.Image", "to": "Viewer.Image"},
            ],
        },
    )
    assert result["target"] == "Comp"
    assert result["node_tree_type"] == "CompositorNodeTree"
    assert result["node_count"] == 3
    assert result["link_count"] == 2

    graph = client.call("nodegraph.inspect", {"target_type": "compositor"})
    assert graph["target"] == "Comp"
    assert graph["node_tree_type"] == "CompositorNodeTree"
    assert graph["node_count"] == 3
    links = {
        (link["from_node"], link["from_socket"], link["to_node"], link["to_socket"])
        for link in graph["links"]
    }
    assert ("Render Layers", "Image", "Glare", "Image") in links
    assert ("Glare", "Image", "Viewer", "Image") in links


GEOMETRY_FIXTURE = """
me = bpy.data.meshes.new("CubeMesh")
bm = bmesh.new()
bmesh.ops.create_cube(bm, size=1.0)
bm.to_mesh(me)
bm.free()
ob = bpy.data.objects.new("Cube", me)
bpy.context.scene.collection.objects.link(ob)
gt = bpy.data.node_groups.new("Geo", "GeometryNodeTree")
gt.interface.new_socket(name="Geometry", in_out="INPUT", socket_type="NodeSocketGeometry")
gt.interface.new_socket(name="Geometry", in_out="OUTPUT", socket_type="NodeSocketGeometry")
gi = gt.nodes.new("NodeGroupInput")
go = gt.nodes.new("NodeGroupOutput")
gt.links.new(gi.outputs["Geometry"], go.inputs["Geometry"])
mod = ob.modifiers.new("GeoNodes", "NODES")
mod.node_group = gt
"""


def test_geometry_nodes_inspect_and_patch(client: BlenderClient, tmp_path: Path) -> None:
    blend = make_fixture_blend(tmp_path, GEOMETRY_FIXTURE, name="geo.blend")
    client.call("session.open", {"path": str(blend)})

    before = client.call(
        "nodegraph.inspect",
        {"target_type": "geometry_nodes", "target": "Cube", "modifier": "GeoNodes"},
    )
    assert before["object"] == "Cube"
    assert before["modifier"] == "GeoNodes"
    assert before["node_tree"] == "Geo"
    assert before["node_count"] == 2
    assert before["link_count"] == 1

    patched = client.call(
        "nodegraph.apply",
        {
            "target_type": "geometry_nodes",
            "target": "Cube",
            "modifier": "GeoNodes",
            "mode": "patch",
            "nodes": [
                {
                    "name": "Set Position",
                    "type": "GeometryNodeSetPosition",
                    "inputs": {"Offset": [0.0, 0.0, 0.5]},
                }
            ],
            "links": [
                {"from": "Group Input.Geometry", "to": "Set Position.Geometry"},
                {"from": "Set Position.Geometry", "to": "Group Output.Geometry"},
            ],
        },
    )
    assert patched["created_nodes"] == ["Set Position"]
    assert patched["node_count"] == 3
    assert patched["link_count"] == 2
    assert patched["target"] == "Cube"

    graph = client.call(
        "nodegraph.inspect", {"target_type": "geometry_nodes", "target": "Cube"}
    )
    nodes = {node["name"]: node for node in graph["nodes"]}
    offset = {sock["name"]: sock for sock in nodes["Set Position"]["inputs"]}["Offset"]
    assert offset["default_value"] == pytest.approx([0.0, 0.0, 0.5], abs=1e-5)
    links = {
        (link["from_node"], link["from_socket"], link["to_node"], link["to_socket"])
        for link in graph["links"]
    }
    assert ("Group Input", "Geometry", "Set Position", "Geometry") in links
    assert ("Set Position", "Geometry", "Group Output", "Geometry") in links

    # Replacing clears the graph and can rebuild the default Geometry in/out pair.
    replaced = client.call(
        "nodegraph.apply",
        {
            "target_type": "geometry_nodes",
            "target": "Cube",
            "mode": "replace",
            "nodes": [
                {"name": "Group Input", "type": "NodeGroupInput"},
                {"name": "Group Output", "type": "NodeGroupOutput"},
            ],
            "links": [{"from": "Group Input.Geometry", "to": "Group Output.Geometry"}],
        },
    )
    assert replaced["removed_nodes"] == 3
    assert replaced["node_count"] == 2
    assert replaced["link_count"] == 1
