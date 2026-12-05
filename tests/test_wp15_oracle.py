"""WP-15 integration tests: schema.search and schema.describe oracle."""

from __future__ import annotations

import pytest

from blender_agent.client import BlenderClient, BlenderRPCError
from blender_agent_spec.protocol import ErrorCode


def _search(client: BlenderClient, **params: object) -> dict:
    return client.call("schema.search", params)


def test_search_principled_and_describe_sockets(client: BlenderClient) -> None:
    result = _search(client, query="Principled", limit=20)
    assert result["query"] == "Principled"
    assert result["total_matches"] >= 1
    ids = [item["id"] for item in result["items"]]
    assert "ShaderNodeBsdfPrincipled" in ids

    top = next(item for item in result["items"] if item["id"] == "ShaderNodeBsdfPrincipled")
    assert top["kind"] == "shader_node"
    assert "Base Color" in top["sockets_preview"]["inputs"]
    assert "Roughness" in top["sockets_preview"]["inputs"]
    assert "BSDF" in top["sockets_preview"]["outputs"]

    # Second query is served from the per-daemon cache.
    cached = _search(client, query="Principled", limit=20)
    assert cached["index_cached"] is True
    assert cached["index_build_ms"] == 0.0
    assert [item["id"] for item in cached["items"]] == ids

    described = client.call("schema.describe", {"id": "ShaderNodeBsdfPrincipled"})
    assert described["kind"] == "shader_node"
    assert described["name"] == "Principled BSDF"
    inputs = {socket["name"]: socket for socket in described["inputs"]}
    outputs = {socket["name"]: socket for socket in described["outputs"]}
    assert "Base Color" in inputs
    assert "Roughness" in inputs
    assert inputs["Base Color"]["type"] == "RGBA"
    assert len(inputs["Base Color"]["default_value"]) == 4
    assert inputs["Roughness"]["type"] == "VALUE"
    assert abs(float(inputs["Roughness"]["default_value"]) - 0.5) < 1e-6
    assert outputs["BSDF"]["type"] == "SHADER"


def test_search_displace_modifier_and_describe(client: BlenderClient) -> None:
    result = _search(client, query="Displace", limit=100)
    assert any(
        item["id"] == "DisplaceModifier" and item["kind"] == "modifier"
        for item in result["items"]
    )

    described = client.call("schema.describe", {"id": "DisplaceModifier"})
    assert described["kind"] == "modifier"
    assert described["base"] == "Modifier"
    props = {prop["name"]: prop for prop in described["properties"]}
    assert props["strength"]["type"] == "FLOAT"
    assert isinstance(props["strength"]["readonly"], bool)
    assert "min" in props["strength"] and "max" in props["strength"]
    assert props["texture"]["type"] == "POINTER"
    assert props["texture"]["fixed_type"] == "Texture"
    assert "CLOUDS" in props["texture"].get("enum", []) or props["texture"]["fixed_type"] == "Texture"

    # Explicit kind + case-insensitive id resolve to the canonical identifier.
    explicit = client.call(
        "schema.describe", {"id": "displacemodifier", "kind": "modifier"}
    )
    assert explicit["id"] == "DisplaceModifier"

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("schema.describe", {"id": "DisplaceModifier", "kind": "operator"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND


def test_operator_search_headless_filter(client: BlenderClient) -> None:
    everything = _search(client, query="cube", category="operator", limit=100)
    all_ids = [item["id"] for item in everything["items"]]
    assert "mesh.primitive_cube_add" in all_ids
    assert all(item["kind"] == "operator" for item in everything["items"])

    safe = _search(
        client, query="cube", category="operator", headless_only=True, limit=100
    )
    safe_ids = [item["id"] for item in safe["items"]]
    assert all(item["headless_safe"] is True for item in safe["items"])
    assert set(safe_ids) <= set(all_ids)
    assert "mesh.primitive_cube_add" in safe_ids

    # UI-only undo operator is visible normally but filtered by headless_only.
    undo = _search(client, query="undo", category="operator", limit=100)
    undo_items = {item["id"]: item for item in undo["items"]}
    assert "ed.undo" in undo_items
    assert undo_items["ed.undo"]["headless_safe"] is False
    undo_safe = _search(
        client, query="undo", category="operator", headless_only=True, limit=100
    )
    assert "ed.undo" not in [item["id"] for item in undo_safe["items"]]

    described = client.call("schema.describe", {"id": "ed.undo"})
    assert described["kind"] == "operator"
    assert described["headless_safe"] is False

    cube = client.call("schema.describe", {"id": "mesh.primitive_cube_add"})
    assert cube["headless_safe"] is True
    params = {param["name"]: param for param in cube["parameters"]}
    assert params["size"]["type"] == "FLOAT"
    assert abs(float(params["size"]["default"]) - 2.0) < 1e-6
    assert "WORLD" in params["align"]["enum"]


def test_geometry_node_describe_sockets(client: BlenderClient) -> None:
    result = _search(client, query="Set Position", category="geometry_node", limit=20)
    ids = [item["id"] for item in result["items"]]
    assert "GeometryNodeSetPosition" in ids
    assert result["items"][0]["id"] == "GeometryNodeSetPosition"
    assert all(item["kind"] == "geometry_node" for item in result["items"])

    described = client.call("schema.describe", {"id": "GeometryNodeSetPosition"})
    assert described["kind"] == "geometry_node"
    inputs = {socket["name"]: socket for socket in described["inputs"]}
    assert inputs["Geometry"]["type"] == "GEOMETRY"
    assert inputs["Offset"]["type"] == "VECTOR"
    assert len(inputs["Offset"]["default_value"]) == 3
    assert described["outputs"][0]["type"] == "GEOMETRY"

    subdivide = _search(
        client, query="Subdivide Mesh", category="geometry_node", limit=10
    )
    assert "GeometryNodeSubdivideMesh" in [item["id"] for item in subdivide["items"]]


def test_search_categories_limits_and_validation(client: BlenderClient) -> None:
    limited = _search(client, query="Noise", category="shader_node", limit=5)
    assert len(limited["items"]) <= 5
    assert limited["total_matches"] >= len(limited["items"])
    assert all(item["kind"] == "shader_node" for item in limited["items"])
    assert any(item["id"] == "ShaderNodeTexNoise" for item in limited["items"])

    empty = _search(client, query="zzzxq_no_such_api_item")
    assert empty["total_matches"] == 0
    assert empty["items"] == []

    with pytest.raises(BlenderRPCError) as bad_category:
        _search(client, query="cube", category="nonsense")
    assert bad_category.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as bad_limit:
        _search(client, query="cube", limit=500)
    assert bad_limit.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as empty_query:
        _search(client, query="")
    assert empty_query.value.code == ErrorCode.VALIDATION_ERROR

    with pytest.raises(BlenderRPCError) as blank_query:
        _search(client, query="   ")
    assert blank_query.value.code == ErrorCode.VALIDATION_ERROR


def test_describe_struct_and_not_found(client: BlenderClient) -> None:
    described = client.call("schema.describe", {"id": "Object"})
    assert described["kind"] == "struct"
    props = {prop["name"]: prop for prop in described["properties"]}
    assert props["location"]["type"] == "FLOAT"
    assert props["location"]["array_length"] == 3
    assert props["location"]["subtype"] == "TRANSLATION"
    assert props["location"]["animatable"] is True
    assert "rotation_euler" in props
    assert "MESH" in props["type"]["enum"]
    assert props["name"]["inherited_from"] == "ID"
    assert any(function["name"] == "copy" for function in described["functions"])

    constraint = client.call("schema.describe", {"id": "TrackToConstraint"})
    assert constraint["kind"] == "constraint"
    assert any(prop["name"] == "target" for prop in constraint["properties"])

    with pytest.raises(BlenderRPCError) as exc_info:
        client.call("schema.describe", {"id": "NoSuchThingXYZ"})
    assert exc_info.value.code == ErrorCode.NOT_FOUND
    assert exc_info.value.details["id"] == "NoSuchThingXYZ"
    assert "suggestions" in exc_info.value.details
