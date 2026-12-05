"""WP-04 integration tests: procedural bmesh pipelines and mesh.from_data."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path
from typing import Any

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent.supervisor import find_blender_binary
from blender_agent_spec.protocol import ErrorCode


def make_fixture_blend(tmp_path: Path, py_body: str, name: str = "fixture.blend") -> Path:
    """Create a small .blend fixture with a stock Blender subprocess."""
    out = tmp_path / name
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
    assert proc.returncode == 0, proc.stderr
    assert out.is_file()
    return out


def inspect_blend(blend_path: Path, expr: str) -> dict[str, Any]:
    """Run a tiny read-only bpy expression against a saved .blend and parse JSON output."""
    code = (
        "import bpy, json\n"
        f"result = {expr}\n"
        "print('WP04JSON' + json.dumps(result))\n"
    )
    proc = subprocess.run(
        [find_blender_binary(), "-b", str(blend_path), "--python-expr", code],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert proc.returncode == 0, proc.stderr
    for line in proc.stdout.splitlines():
        if line.startswith("WP04JSON"):
            return json.loads(line[len("WP04JSON"):])
    raise AssertionError(f"no WP04JSON marker in output:\n{proc.stdout}")


@pytest.fixture(scope="session")
def fixture_blend(tmp_path_factory: pytest.TempPathFactory) -> Path:
    tmp = tmp_path_factory.mktemp("wp04-fixture")
    body = (
        "import bmesh\n"
        "me = bpy.data.meshes.new('CubeMesh')\n"
        "bm = bmesh.new()\n"
        "bmesh.ops.create_cube(bm, size=2.0)\n"
        "bm.to_mesh(me)\n"
        "bm.free()\n"
        "cube = bpy.data.objects.new('Cube', me)\n"
        "bpy.context.scene.collection.objects.link(cube)\n"
        "empty = bpy.data.objects.new('Empty', None)\n"
        "bpy.context.scene.collection.objects.link(empty)\n"
        "cam_data = bpy.data.cameras.new('CamData')\n"
        "cam = bpy.data.objects.new('Camera', cam_data)\n"
        "bpy.context.scene.collection.objects.link(cam)\n"
        "bpy.context.scene.camera = cam\n"
        "bpy.context.scene.render.resolution_x = 160\n"
        "bpy.context.scene.render.resolution_y = 90\n"
    )
    return make_fixture_blend(tmp, body)


@pytest.fixture()
def scene(client: BlenderClient, fixture_blend: Path) -> BlenderClient:
    client.call("session.open", {"path": str(fixture_blend)})
    return client


def assert_code(callable_obj: Any, code: str) -> BlenderRPCError:
    with pytest.raises(BlenderRPCError) as exc_info:
        callable_obj()
    assert exc_info.value.code == code, exc_info.value
    return exc_info.value


# ---------------------------------------------------------------------------
# mesh.from_data
# ---------------------------------------------------------------------------


def test_from_data_creates_pyramid(scene: BlenderClient) -> None:
    result = scene.call(
        "mesh.from_data",
        {
            "name": "Pyramid",
            "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0], [0, 0, 1.5]],
            "edges": [[0, 1], [1, 2], [2, 3], [3, 0], [0, 4], [1, 4], [2, 4], [3, 4]],
            "faces": [[0, 1, 2, 3], [0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]],
        },
    )
    assert result["object"] == "Pyramid"
    assert result["created"] is True
    assert result["verts"] == 5
    assert result["faces"] == 5
    assert result["edges"] == 8
    assert result["uvs"] == 0
    assert result["bbox"]["min"] == [-1, -1, 0]
    assert result["bbox"]["max"] == [1, 1, 1.5]
    assert result["bbox"]["center"] == [0, 0, 0.75]
    assert result["bbox"]["dimensions"] == [2, 2, 1.5]

    info = scene.call("session.info")
    assert info["objects_count"] == 4  # fixture Cube, Empty, Camera + Pyramid


def test_from_data_cube_with_uvs_replaces_and_persists(
    scene: BlenderClient, tmp_path: Path
) -> None:
    vertices = [
        [-1, -1, -1], [1, -1, -1], [1, 1, -1], [-1, 1, -1],
        [-1, -1, 1], [1, -1, 1], [1, 1, 1], [-1, 1, 1],
    ]
    faces = [
        [0, 3, 2, 1], [4, 5, 6, 7], [0, 1, 5, 4],
        [1, 2, 6, 5], [2, 3, 7, 6], [3, 0, 4, 7],
    ]
    uvs = [[0, 0], [1, 0], [1, 1], [0, 1], [0, 0], [1, 0], [1, 1], [0, 1]]
    result = scene.call(
        "mesh.from_data",
        {
            "name": "CubeUV",
            "vertices": vertices,
            "faces": faces,
            "uvs": uvs,
            "smooth": True,
            "location": [0, 0, 2],
        },
    )
    assert result["created"] is True
    assert result["verts"] == 8
    assert result["edges"] == 12
    assert result["faces"] == 6
    assert result["uvs"] == 8
    assert result["bbox"]["min"] == [-1, -1, -1]

    # Second call with the same name replaces geometry rather than duplicating it.
    replaced = scene.call(
        "mesh.from_data",
        {
            "name": "CubeUV",
            "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0]],
            "faces": [[0, 1, 2]],
            "uvs": [[0, 0], [1, 0], [0, 1]],
        },
    )
    assert replaced["created"] is False
    assert replaced["verts"] == 3
    assert replaced["faces"] == 1
    assert scene.call("session.info")["objects_count"] == 4

    blend_path = tmp_path / "uvexport.blend"
    scene.call("session.save", {"path": str(blend_path)})
    saved = inspect_blend(
        blend_path,
        "{'uv_layers': [uv.name for uv in bpy.data.objects['CubeUV'].data.uv_layers], "
        "'uv_count': len(bpy.data.objects['CubeUV'].data.uv_layers[0].data), "
        "'smooth': sum(1 for p in bpy.data.objects['CubeUV'].data.polygons if p.use_smooth), "
        "'location': list(bpy.data.objects['CubeUV'].location)}",
    )
    # The replacement mesh supplied its own per-vertex UVs, and smooth was not
    # requested on the replacement so faces are flat again.
    assert saved["uv_layers"] == ["UVMap"]
    assert saved["uv_count"] == 3
    assert saved["smooth"] == 0
    assert saved["location"] == [0.0, 0.0, 2.0]


def test_from_data_replaces_existing_object_geometry(scene: BlenderClient) -> None:
    result = scene.call(
        "mesh.from_data",
        {
            "object": "Cube",
            "vertices": [[0, 0, 0], [1, 0, 0], [1, 1, 0], [0, 1, 0]],
            "faces": [[0, 1, 2, 3]],
        },
    )
    assert result["object"] == "Cube"
    assert result["created"] is False
    assert result["verts"] == 4
    assert result["faces"] == 1
    assert result["bbox"]["dimensions"] == [1, 1, 0]


def test_from_data_invalid_topology_and_uvs(scene: BlenderClient) -> None:
    assert_code(
        lambda: scene.call(
            "mesh.from_data",
            {"name": "Bad", "vertices": [[0, 0, 0], [1, 0, 0]], "faces": [[0, 1, 5]]},
        ),
        ErrorCode.VALIDATION_ERROR,
    )
    assert_code(
        lambda: scene.call(
            "mesh.from_data",
            {
                "name": "Bad",
                "vertices": [[0, 0, 0], [1, 0, 0], [0, 1, 0]],
                "faces": [[0, 1, 2]],
                "uvs": [[0, 0], [1, 0]],
            },
        ),
        ErrorCode.VALIDATION_ERROR,
    )
    assert_code(
        lambda: scene.call(
            "mesh.from_data",
            {"name": "Bad", "vertices": [[0, 0, 0], [1, 0, 0]], "edges": [[0, 0]]},
        ),
        ErrorCode.VALIDATION_ERROR,
    )
    # No object named Bad should have been left behind by failed calls.
    info = scene.call("session.info")
    assert info["objects_count"] == 3


# ---------------------------------------------------------------------------
# mesh.bmesh_ops
# ---------------------------------------------------------------------------


def test_bmesh_ops_full_pipeline(scene: BlenderClient) -> None:
    result = scene.call(
        "mesh.bmesh_ops",
        {
            "object": "Cube",
            "ops": [
                {"op": "subdivide", "cuts": 2, "smoothness": 0.1},
                {"op": "noise_displace", "strength": 0.05, "scale": 1.5, "seed": 3, "octaves": 2},
                {"op": "gaussian_deform", "center": [0, 0, 1], "radius": 0.8, "delta": 0.2},
                {"op": "smooth", "factor": 0.5, "iterations": 2},
                {"op": "bevel", "offset": 0.02, "segments": 2, "affect": "EDGES"},
                {"op": "recalc_normals"},
            ],
        },
    )
    assert result["object"] == "Cube"
    assert result["ops_applied"] == [
        "subdivide",
        "noise_displace",
        "gaussian_deform",
        "smooth",
        "bevel",
        "recalc_normals",
    ]
    assert result["verts"] > 26
    assert result["edges"] > 48
    assert result["faces"] > 24
    assert all(value > 0.0 for value in result["bbox"]["dimensions"])


def test_bmesh_ops_subdivide_extrude_inset_counts(
    scene: BlenderClient, fixture_blend: Path
) -> None:
    subdivided = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"op": "subdivide", "cuts": 1}]},
    )
    assert (subdivided["verts"], subdivided["edges"], subdivided["faces"]) == (26, 48, 24)

    scene.call("session.open", {"path": str(fixture_blend)})

    extruded = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"op": "extrude", "offset": [0, 0, 1]}]},
    )
    assert extruded["verts"] == 16
    assert extruded["faces"] == 12
    assert extruded["bbox"]["max"][2] == 2.0

    scene.call("session.open", {"path": str(fixture_blend)})
    single = scene.call(
        "mesh.bmesh_ops",
        {
            "object": "Cube",
            "ops": [{"op": "extrude", "offset": [0, 0, 0.5], "selection": {"faces": [0]}}],
        },
    )
    assert single["verts"] == 12
    assert single["faces"] > 6

    scene.call("session.open", {"path": str(fixture_blend)})
    inset = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"op": "inset", "thickness": 0.1, "depth": 0.1}]},
    )
    assert inset["verts"] == 32
    assert inset["faces"] == 30


def test_bmesh_ops_scale_transform_triangulate(
    scene: BlenderClient, fixture_blend: Path
) -> None:
    scaled = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"op": "scale_verts", "scale": 2.0}]},
    )
    assert scaled["bbox"]["dimensions"] == [4.0, 4.0, 4.0]

    moved = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"op": "transform", "translate": [1, 2, 3]}]},
    )
    assert moved["bbox"]["center"] == [1.0, 2.0, 3.0]

    scene.call("session.open", {"path": str(fixture_blend)})
    stretched = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"op": "transform", "scale": [1.0, 2.0, 3.0]}]},
    )
    assert stretched["bbox"]["dimensions"] == [2.0, 4.0, 6.0]
    rotated = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"op": "transform", "rotate_degrees": [0, 0, 90]}]},
    )
    assert rotated["bbox"]["dimensions"] == [4.0, 2.0, 6.0]

    scene.call("session.open", {"path": str(fixture_blend)})
    triangulated = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"op": "triangulate"}, {"op": "set_smooth_shading"}]},
    )
    assert triangulated["faces"] == 12
    assert triangulated["verts"] == 8


def test_bmesh_ops_merge_by_distance(scene: BlenderClient) -> None:
    scene.call(
        "mesh.from_data",
        {
            "name": "Split",
            "vertices": [
                [0, 0, 0], [1, 0, 0], [1, 1, 0],
                [0, 0, 0], [1, 0, 0], [0, 1, 0],
            ],
            "faces": [[0, 1, 2], [3, 4, 5]],
        },
    )
    merged = scene.call(
        "mesh.bmesh_ops",
        {"object": "Split", "ops": [{"op": "merge_by_distance", "distance": 0.0001}]},
    )
    assert merged["verts"] == 4
    assert merged["faces"] == 2


def test_bmesh_ops_extrude_edge_only_mesh(scene: BlenderClient) -> None:
    scene.call(
        "mesh.from_data",
        {"name": "EdgeOnly", "vertices": [[0, 0, 0], [0, 0, 1]], "edges": [[0, 1]]},
    )
    extruded = scene.call(
        "mesh.bmesh_ops",
        {"object": "EdgeOnly", "ops": [{"op": "extrude", "offset": [1, 0, 0]}]},
    )
    assert extruded["verts"] >= 4
    assert extruded["faces"] >= 1


def test_bmesh_ops_noise_and_gaussian_change_shape(scene: BlenderClient) -> None:
    result = scene.call(
        "mesh.bmesh_ops",
        {
            "object": "Cube",
            "ops": [
                {"op": "subdivide", "cuts": 4},
                {"op": "noise_displace", "strength": 0.1, "scale": 2.0, "seed": 7},
                {
                    "op": "gaussian_deform",
                    "center": [0, -1, 0],
                    "radius": 0.7,
                    "offset": [0, -0.5, 0],
                },
            ],
        },
    )
    assert result["verts"] > 100
    assert result["bbox"]["min"][1] < -1.0
    assert result["bbox"]["max"][1] > 1.0


def test_bmesh_ops_invalid_selection(scene: BlenderClient) -> None:
    assert_code(
        lambda: scene.call(
            "mesh.bmesh_ops",
            {"object": "Cube", "ops": [{"op": "bevel", "selection": {"edges": [999]}}]},
        ),
        ErrorCode.VALIDATION_ERROR,
    )


def test_bmesh_ops_failure_is_atomic(scene: BlenderClient) -> None:
    assert_code(
        lambda: scene.call(
            "mesh.bmesh_ops",
            {
                "object": "Cube",
                "ops": [
                    {"op": "subdivide", "cuts": 3},
                    {"op": "bevel", "selection": {"edges": [10_000]}},
                ],
            },
        ),
        ErrorCode.VALIDATION_ERROR,
    )
    # The failing pipeline must not have written partial geometry back.
    unchanged = scene.call(
        "mesh.bmesh_ops", {"object": "Cube", "ops": [{"op": "recalc_normals"}]}
    )
    assert unchanged["verts"] == 8
    assert unchanged["faces"] == 6


def test_bmesh_ops_errors(scene: BlenderClient) -> None:
    assert_code(
        lambda: scene.call("mesh.bmesh_ops", {"object": "Empty", "ops": [{"op": "triangulate"}]}),
        ErrorCode.INVALID_STATE,
    )
    assert_code(
        lambda: scene.call("mesh.bmesh_ops", {"object": "Missing", "ops": [{"op": "triangulate"}]}),
        ErrorCode.NOT_FOUND,
    )
    assert_code(
        lambda: scene.call("mesh.bmesh_ops", {"object": "Cube", "ops": [{"op": "does_not_exist"}]}),
        ErrorCode.VALIDATION_ERROR,
    )
    assert_code(
        lambda: scene.call("mesh.bmesh_ops", {"object": "Cube", "ops": []}),
        ErrorCode.VALIDATION_ERROR,
    )


def test_bmesh_ops_bevel_vertices_and_selection(scene: BlenderClient) -> None:
    beveled = scene.call(
        "mesh.bmesh_ops",
        {
            "object": "Cube",
            "ops": [
                {"op": "bevel", "offset": 0.1, "segments": 2, "affect": "VERTICES"},
            ],
        },
    )
    assert beveled["verts"] > 8
    assert beveled["faces"] > 6

    selected = scene.call(
        "mesh.bmesh_ops",
        {
            "object": "Cube",
            "ops": [
                {"op": "bevel", "offset": 0.1, "segments": 2, "selection": {"faces": [0]}},
            ],
        },
    )
    assert selected["faces"] > 6

    # "type" is accepted as an alias for the "op" discriminator.
    aliased = scene.call(
        "mesh.bmesh_ops",
        {"object": "Cube", "ops": [{"type": "triangulate"}]},
    )
    assert aliased["faces"] > beveled["faces"]
