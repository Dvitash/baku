"""WP-05 integration tests: material shorthand, assignment, and listing."""

from __future__ import annotations

import json
import subprocess
import textwrap
from pathlib import Path

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode

FIXTURE_BODY = """
import bmesh

mesh = bpy.data.meshes.new("CubeMesh")
bm = bmesh.new()
bmesh.ops.create_cube(bm, size=2.0)
bm.to_mesh(mesh)
bm.free()
cube = bpy.data.objects.new("Cube", mesh)
bpy.context.scene.collection.objects.link(cube)

cam_data = bpy.data.cameras.new("CameraData")
camera = bpy.data.objects.new("Camera", cam_data)
bpy.context.scene.collection.objects.link(camera)
bpy.context.scene.camera = camera
"""

CLAY_BASE_COLOR = [0.72, 0.58, 0.48, 1.0]


def make_fixture_blend(out_dir: Path, py_body: str, name: str = "fixture.blend") -> Path:
    """Build a tiny .blend with a subprocess Blender (no dependency on other WPs)."""
    out = Path(out_dir) / name
    code = (
        "import bpy\n"
        "bpy.ops.wm.read_factory_settings(use_empty=True)\n"
        f"{py_body}\n"
        f"bpy.ops.wm.save_as_mainfile(filepath={str(out)!r})\n"
    )
    proc = subprocess.run(
        [find_blender_binary(), "-b", "--factory-startup", "--python-expr", code],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert proc.returncode == 0, f"fixture blend failed:\n{proc.stderr[-3000:]}"
    assert out.is_file()
    return out


def inspect_blend(path: Path, body: str) -> dict:
    """Open a saved .blend in a short-lived Blender and return a dict set as _result."""
    expr = (
        "import bpy, json\n"
        + textwrap.dedent(body)
        + "\nprint('__BA__' + json.dumps(_result))"
    )
    proc = subprocess.run(
        [find_blender_binary(), "-b", str(path), "--python-expr", expr],
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, proc.stderr[-3000:]
    for line in proc.stdout.splitlines():
        if line.startswith("__BA__"):
            return json.loads(line[len("__BA__") :])
    raise AssertionError(f"No __BA__ marker found:\n{proc.stdout[-3000:]}\n{proc.stderr[-3000:]}")


@pytest.fixture(scope="session")
def material_fixture(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return make_fixture_blend(tmp_path_factory.mktemp("wp05-fixtures"), FIXTURE_BODY)


def open_fixture(client: BlenderClient, fixture: Path) -> None:
    client.call("session.open", {"path": str(fixture)})


def test_material_create_shorthand_and_node_links(
    client: BlenderClient, material_fixture: Path, tmp_path: Path
) -> None:
    open_fixture(client, material_fixture)
    result = client.call(
        "material.create",
        {
            "name": "Copper",
            "base_color": [0.95, 0.55, 0.35],
            "roughness": 0.28,
            "metallic": 1.0,
            "ior": 1.45,
            "coat_weight": 0.4,
            "emission_color": [1.0, 0.2, 0.1],
            "emission_strength": 2.0,
            "alpha": 0.6,
            "assign_to": ["Cube"],
        },
    )
    assert result["created"] is True
    assert result["name"] == "Copper"
    assert result["clay_preset"] is False
    assert result["node_count"] >= 2
    assert result["assigned_to"] == ["Cube"]
    assert result["bump"] == {
        "enabled": False,
        "strength": None,
        "source": None,
        "scale": None,
        "detail": None,
    }

    principled = result["principled"]
    assert principled["base_color"] == pytest.approx([0.95, 0.55, 0.35, 1.0])
    assert principled["roughness"] == pytest.approx(0.28)
    assert principled["metallic"] == pytest.approx(1.0)
    assert principled["ior"] == pytest.approx(1.45)
    assert principled["coat_weight"] == pytest.approx(0.4)
    assert principled["emission_color"] == pytest.approx([1.0, 0.2, 0.1, 1.0])
    assert principled["emission_strength"] == pytest.approx(2.0)
    assert principled["alpha"] == pytest.approx(0.6)

    saved = tmp_path / "copper.blend"
    client.call("session.save", {"path": str(saved)})
    data = inspect_blend(
        saved,
        """
        mat = bpy.data.materials["Copper"]
        nt = mat.node_tree
        p = next(n for n in nt.nodes if n.bl_idname == "ShaderNodeBsdfPrincipled")
        out = next(n for n in nt.nodes if n.bl_idname == "ShaderNodeOutputMaterial")
        _result = {
            "nodes": sorted(n.bl_idname for n in nt.nodes),
            "surface_from_principled": any(
                l.from_node == p and l.to_node == out and l.to_socket.name == "Surface"
                for l in nt.links
            ),
            "blend_method": mat.blend_method,
            "diffuse_color": list(mat.diffuse_color),
        }
        """,
    )
    assert "ShaderNodeBsdfPrincipled" in data["nodes"]
    assert "ShaderNodeOutputMaterial" in data["nodes"]
    assert data["surface_from_principled"] is True
    assert data["blend_method"] == "BLEND"
    # Viewport diffuse_color carries the base color's alpha (1.0 for a 3-channel color).
    assert data["diffuse_color"] == pytest.approx([0.95, 0.55, 0.35, 1.0])


def test_material_create_clay_preset_with_procedural_bump(
    client: BlenderClient, material_fixture: Path, tmp_path: Path
) -> None:
    open_fixture(client, material_fixture)
    result = client.call(
        "material.create", {"name": "Clay", "clay_preset": True, "assign_to": ["Cube"]}
    )
    assert result["created"] is True
    assert result["clay_preset"] is True
    assert result["node_count"] >= 4
    assert result["principled"]["base_color"] == pytest.approx(CLAY_BASE_COLOR)
    assert result["principled"]["roughness"] == pytest.approx(0.65)
    assert result["principled"]["subsurface_weight"] == pytest.approx(0.06)
    assert result["bump"]["enabled"] is True
    assert result["bump"]["source"] == "noise"
    assert result["bump"]["strength"] == pytest.approx(0.18)
    assert result["bump"]["scale"] == pytest.approx(9.0)
    assert result["bump"]["detail"] == pytest.approx(3.0)

    saved = tmp_path / "clay.blend"
    client.call("session.save", {"path": str(saved)})
    data = inspect_blend(
        saved,
        """
        mat = bpy.data.materials["Clay"]
        nt = mat.node_tree
        p = next(n for n in nt.nodes if n.bl_idname == "ShaderNodeBsdfPrincipled")
        out = next(n for n in nt.nodes if n.bl_idname == "ShaderNodeOutputMaterial")
        bump = nt.nodes.get("BA_Bump")
        noise = nt.nodes.get("BA_Noise")
        _result = {
            "nodes": sorted(n.bl_idname for n in nt.nodes),
            "bump_strength": bump.inputs["Strength"].default_value if bump else None,
            "bump_to_principled_normal": bool(
                bump and noise and any(
                    l.from_node == bump and l.to_node == p and l.to_socket.name == "Normal"
                    for l in nt.links
                )
            ),
            "noise_to_bump_height": bool(
                bump and noise and any(
                    l.from_node == noise
                    and l.from_socket.name == "Factor"
                    and l.to_node == bump
                    and l.to_socket.name == "Height"
                    for l in nt.links
                )
            ),
            "surface_from_principled": any(
                l.from_node == p and l.to_node == out and l.to_socket.name == "Surface"
                for l in nt.links
            ),
            "principled_roughness": p.inputs["Roughness"].default_value,
        }
        """,
    )
    assert data["nodes"].count("ShaderNodeTexNoise") == 1
    assert data["nodes"].count("ShaderNodeBump") == 1
    assert data["bump_to_principled_normal"] is True
    assert data["noise_to_bump_height"] is True
    assert data["surface_from_principled"] is True
    assert data["bump_strength"] == pytest.approx(0.18, abs=1e-5)
    assert data["principled_roughness"] == pytest.approx(0.65, abs=1e-5)


def test_material_create_is_idempotent_on_update(
    client: BlenderClient, material_fixture: Path, tmp_path: Path
) -> None:
    open_fixture(client, material_fixture)
    first = client.call(
        "material.create", {"name": "Twin", "clay_preset": True, "assign_to": ["Cube"]}
    )
    second = client.call("material.create", {"name": "Twin", "clay_preset": True})
    assert second["created"] is False
    assert second["node_count"] == first["node_count"]
    assert second["principled"] == first["principled"]
    assert second["bump"] == first["bump"]

    updated = client.call("material.create", {"name": "Twin", "roughness": 0.9})
    assert updated["created"] is False
    assert updated["principled"]["roughness"] == pytest.approx(0.9)
    # Unspecified shorthand values survive the partial update.
    assert updated["principled"]["base_color"] == pytest.approx(CLAY_BASE_COLOR)
    assert updated["bump"]["enabled"] is True
    assert updated["node_count"] == first["node_count"]

    disabled = client.call("material.create", {"name": "Twin", "bump_strength": 0.0})
    assert disabled["bump"]["enabled"] is False
    assert disabled["node_count"] == first["node_count"] - 2

    saved = tmp_path / "twin.blend"
    client.call("session.save", {"path": str(saved)})
    data = inspect_blend(
        saved,
        """
        nt = bpy.data.materials["Twin"].node_tree
        _result = {
            "bump_nodes": sum(1 for n in nt.nodes if n.bl_idname == "ShaderNodeBump"),
            "noise_nodes": sum(1 for n in nt.nodes if n.bl_idname == "ShaderNodeTexNoise"),
            "roughness": next(
                n for n in nt.nodes if n.bl_idname == "ShaderNodeBsdfPrincipled"
            ).inputs["Roughness"].default_value,
        }
        """,
    )
    assert data["bump_nodes"] == 0
    assert data["noise_nodes"] == 0
    assert data["roughness"] == pytest.approx(0.9, abs=1e-5)


def test_material_create_voronoi_json_hex_color(
    client: BlenderClient, material_fixture: Path, tmp_path: Path
) -> None:
    open_fixture(client, material_fixture)
    result = client.call(
        "material.create",
        {
            "name": "Coral",
            "base_color": "#ff6600",
            "roughness": 0.55,
            "voronoi_scale": 12.0,
            "bump_strength": 0.4,
            "assign_to": ["Cube"],
        },
    )
    assert result["bump"]["enabled"] is True
    assert result["bump"]["source"] == "voronoi"
    assert result["bump"]["scale"] == pytest.approx(12.0)
    assert result["bump"]["strength"] == pytest.approx(0.4)

    color = result["principled"]["base_color"]
    assert color[0] == pytest.approx(1.0, abs=1e-4)
    assert color[1] == pytest.approx(0.1329, abs=1e-3)  # sRGB 0x66 -> linear
    assert color[2] == pytest.approx(0.0, abs=1e-6)
    assert color[3] == pytest.approx(1.0)

    saved = tmp_path / "coral.blend"
    client.call("session.save", {"path": str(saved)})
    data = inspect_blend(
        saved,
        """
        nt = bpy.data.materials["Coral"].node_tree
        bump = nt.nodes.get("BA_Bump")
        voronoi = nt.nodes.get("BA_Voronoi")
        _result = {
            "nodes": sorted(n.bl_idname for n in nt.nodes),
            "voronoi_to_bump_height": bool(
                bump and voronoi and any(
                    l.from_node == voronoi
                    and l.from_socket.name == "Distance"
                    and l.to_node == bump
                    and l.to_socket.name == "Height"
                    for l in nt.links
                )
            ),
        }
        """,
    )
    assert "ShaderNodeTexVoronoi" in data["nodes"]
    assert "ShaderNodeTexNoise" not in data["nodes"]
    assert data["voronoi_to_bump_height"] is True


def test_material_assign_to_mesh_slots_and_faces(
    client: BlenderClient, material_fixture: Path, tmp_path: Path
) -> None:
    open_fixture(client, material_fixture)
    client.call("material.create", {"name": "Body"})
    client.call("material.create", {"name": "Accent"})
    client.call("material.create", {"name": "Trim"})

    first = client.call("material.assign", {"material": "Body", "object": "Cube"})
    assert first["slot_index"] == 0
    assert first["slots"] == 1
    assert first["materials"] == ["Body"]
    assert first["assigned_faces"] == 0

    painted = client.call(
        "material.assign",
        {"material": "Accent", "object": "Cube", "slot_index": 1, "face_indices": [0, 2, 4]},
    )
    assert painted["slots"] == 2
    assert painted["materials"] == ["Body", "Accent"]
    assert painted["assigned_faces"] == 3
    assert painted["face_indices"] == [0, 2, 4]

    padded = client.call(
        "material.assign", {"material": "Trim", "object": "Cube", "slot_index": 3}
    )
    assert padded["slots"] == 4
    assert padded["materials"] == ["Body", "Accent", None, "Trim"]

    saved = tmp_path / "assigned.blend"
    client.call("session.save", {"path": str(saved)})
    data = inspect_blend(
        saved,
        """
        obj = bpy.data.objects["Cube"]
        _result = {
            "materials": [m.name if m else None for m in obj.data.materials],
            "face_material_indices": [p.material_index for p in obj.data.polygons],
            "slot_count": len(obj.material_slots),
        }
        """,
    )
    assert data["materials"] == ["Body", "Accent", None, "Trim"]
    assert data["face_material_indices"] == [1, 0, 1, 0, 1, 0]
    assert data["slot_count"] == 4


def test_material_create_assign_to_and_list(client: BlenderClient, material_fixture: Path) -> None:
    open_fixture(client, material_fixture)
    created = client.call(
        "material.create",
        {"name": "Body", "base_color": [0.2, 0.4, 0.8], "assign_to": ["Cube"]},
    )
    assert created["assigned_to"] == ["Cube"]
    client.call("material.create", {"name": "Unused"})

    listing = client.call("material.list")
    assert listing["count"] == len(listing["materials"])
    assert listing["count"] >= 2
    by_name = {item["name"]: item for item in listing["materials"]}
    assert set(by_name) >= {"Body", "Unused"}

    body = by_name["Body"]
    assert body["users"] >= 1
    assert body["node_count"] >= 2
    assert body["assigned_objects"] == ["Cube"]
    assert body["assigned_slots"] == [{"object": "Cube", "slot": 0}]

    unused = by_name["Unused"]
    assert unused["users"] == 0
    assert unused["assigned_objects"] == []
    assert unused["assigned_slots"] == []


def test_material_missing_and_invalid_errors(client: BlenderClient, material_fixture: Path) -> None:
    open_fixture(client, material_fixture)
    client.call("material.create", {"name": "Known"})

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("material.assign", {"material": "Missing", "object": "Cube"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("material.assign", {"material": "Known", "object": "Ghost"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "material.assign",
            {"material": "Known", "object": "Cube", "face_indices": [99]},
        )
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR
    assert 99 in exc_info.value.details["invalid_indices"]

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call(
            "material.assign",
            {"material": "Known", "object": "Camera", "face_indices": [0]},
        )
    assert exc_info.value.code == ErrorCode.INVALID_STATE

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("material.assign", {"material": "Known", "object": "Camera"})
    assert exc_info.value.code == ErrorCode.INVALID_STATE

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("material.create", {"name": "BadHex", "base_color": "#abc"})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("material.create", {"name": "ShortColor", "base_color": [0.1, 0.2]})
    assert exc_info.value.code == ErrorCode.VALIDATION_ERROR

    # Assignment targets are validated before the material is created.
    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("material.create", {"name": "GhostMat", "assign_to": ["Ghost"]})
    assert exc_info.value.code == ErrorCode.NOT_FOUND

    names = {item["name"] for item in client.call("material.list")["materials"]}
    assert "Known" in names
    assert "GhostMat" not in names
