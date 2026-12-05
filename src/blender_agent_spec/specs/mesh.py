"""Procedural mesh command specifications (MIT)."""

from __future__ import annotations

from typing import Any

from ..schema import CommandSpec

_VEC3: dict[str, Any] = {
    "type": "array",
    "items": {"type": "number"},
    "minItems": 3,
    "maxItems": 3,
    "description": "Three-component vector.",
}

_SCALAR_OR_VEC3: dict[str, Any] = {
    "anyOf": [
        {"type": "number"},
        {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3},
    ]
}

_SELECTION: dict[str, Any] = {
    "type": ["object", "string"],
    "description": (
        "Geometry to affect: \"all\" (default) or an object with vertex/edge/face "
        "index lists such as {\"faces\": [0, 1]} or {\"verts\": [0, 2, 3]}. "
        "Indices refer to the current bmesh order. If a list of another geometry "
        "kind is supplied it is adapted (for example faces -> their vertices)."
    ),
    "properties": {
        "verts": {"type": "array", "items": {"type": "integer", "minimum": 0}},
        "edges": {"type": "array", "items": {"type": "integer", "minimum": 0}},
        "faces": {"type": "array", "items": {"type": "integer", "minimum": 0}},
        "indices": {"type": "array", "items": {"type": "integer", "minimum": 0}},
    },
    "additionalProperties": False,
}

_BBOX_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "min": _VEC3,
        "max": _VEC3,
        "center": _VEC3,
        "dimensions": _VEC3,
    },
    "required": ["min", "max", "center", "dimensions"],
}


def _op(name: str, description: str, props: dict[str, Any]) -> dict[str, Any]:
    # Both "op" and "type" are accepted as the operation discriminator; exactly
    # one of them must be supplied (oneOf rejects matches in several variants).
    return {
        "type": "object",
        "description": description,
        "properties": {
            "op": {"type": "string", "enum": [name]},
            "type": {"type": "string", "enum": [name]},
            **props,
        },
        "additionalProperties": False,
    }


_BMESH_OPS_SCHEMA: dict[str, Any] = {
    "type": "array",
    "minItems": 1,
    "maxItems": 128,
    "description": (
        "Ordered list of bmesh operations, applied sequentially. Each entry uses "
        "either an 'op' or 'type' discriminator plus that operation's parameters."
    ),
    "items": {
        "oneOf": [
            _op(
                "subdivide",
                "Subdivide selected edges with optional smoothing and fractal displacement.",
                {
                    "cuts": {"type": "integer", "minimum": 1, "maximum": 64},
                    "smoothness": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                    "fractal": {"type": "number", "minimum": 0.0},
                    "seed": {"type": "integer"},
                    "use_grid_fill": {"type": "boolean"},
                    "selection": _SELECTION,
                },
            ),
            _op(
                "extrude",
                "Extrude selected faces (or edges) and offset/scale the new geometry.",
                {
                    "offset": _VEC3,
                    "scale": {"type": "number"},
                    "selection": _SELECTION,
                },
            ),
            _op(
                "bevel",
                "Bevel selected edges or vertices.",
                {
                    "offset": {"type": "number", "minimum": 0.0},
                    "segments": {"type": "integer", "minimum": 1, "maximum": 32},
                    "affect": {"type": "string", "enum": ["EDGES", "VERTICES"]},
                    "profile": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                    "clamp_overlap": {"type": "boolean"},
                    "selection": _SELECTION,
                },
            ),
            _op(
                "smooth",
                "Relax vertex positions with iterative Laplacian-style smoothing.",
                {
                    "factor": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                    "iterations": {"type": "integer", "minimum": 1, "maximum": 64},
                    "selection": _SELECTION,
                },
            ),
            _op(
                "triangulate",
                "Triangulate selected (or all) faces.",
                {
                    "quad_method": {
                        "type": "string",
                        "enum": ["BEAUTY", "FIXED", "ALTERNATE", "SHORT_EDGE", "LONG_EDGE"],
                    },
                    "ngon_method": {"type": "string", "enum": ["BEAUTY", "EAR_CLIP"]},
                    "selection": _SELECTION,
                },
            ),
            _op(
                "recalc_normals",
                "Recalculate face normals so they point consistently outward.",
                {"selection": _SELECTION},
            ),
            _op(
                "scale_verts",
                "Scale vertices about a center, optionally restricted to axes.",
                {
                    "scale": _SCALAR_OR_VEC3,
                    "center": _VEC3,
                    "axis_mask": {
                        "type": "string",
                        "enum": ["x", "y", "z", "xy", "xz", "yz", "xyz"],
                    },
                    "selection": _SELECTION,
                },
            ),
            _op(
                "transform",
                "Translate, rotate (Euler degrees, XYZ) and scale vertices about the origin.",
                {
                    "translate": _VEC3,
                    "rotate_degrees": _VEC3,
                    "scale": _SCALAR_OR_VEC3,
                    "selection": _SELECTION,
                },
            ),
            _op(
                "noise_displace",
                "Displace vertices along their normals using procedural multi-fractal noise.",
                {
                    "strength": {"type": "number"},
                    "scale": {"type": "number", "exclusiveMinimum": 0.0},
                    "seed": {"type": "integer"},
                    "octaves": {"type": "integer", "minimum": 1, "maximum": 12},
                    "along_normal": {"type": "boolean"},
                    "direction": _VEC3,
                    "selection": _SELECTION,
                },
            ),
            _op(
                "gaussian_deform",
                "Apply a smooth Gaussian-weighted bump/dent (sculpt jowl, cheek or brow).",
                {
                    "center": _VEC3,
                    "radius": {"type": "number", "exclusiveMinimum": 0.0},
                    "offset": _VEC3,
                    "delta": {"type": "number"},
                    "along_normal": {"type": "boolean"},
                    "selection": _SELECTION,
                },
            ),
            _op(
                "merge_by_distance",
                "Merge vertices closer together than a distance threshold.",
                {
                    "distance": {"type": "number", "exclusiveMinimum": 0.0},
                    "selection": _SELECTION,
                },
            ),
            _op(
                "inset",
                "Inset selected faces (individually or as a region) with optional depth.",
                {
                    "thickness": {"type": "number", "minimum": 0.0},
                    "depth": {"type": "number"},
                    "individual": {"type": "boolean"},
                    "use_even_offset": {"type": "boolean"},
                    "selection": _SELECTION,
                },
            ),
            _op(
                "set_smooth_shading",
                "Toggle smooth/flat face shading for selected (or all) faces.",
                {
                    "smooth": {"type": "boolean"},
                    "selection": _SELECTION,
                },
            ),
        ]
    },
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="mesh.bmesh_ops",
        category="mesh",
        summary="Run an ordered pipeline of headless-safe bmesh operations on a mesh object.",
        description=(
            "Applies a sequential list of procedural bmesh edits to an existing mesh object "
            "without any bpy.ops calls. Supported operations: subdivide, extrude, bevel, "
            "smooth, triangulate, recalc_normals, scale_verts, transform, noise_displace "
            "(procedural multi-fractal noise along normals), gaussian_deform (smooth "
            "Gaussian-weighted sculpt bump/dent), merge_by_distance, inset and "
            "set_smooth_shading. Every operation accepts an optional selection of vertex, "
            "edge or face indices; defaults affect all geometry. Geometry is written back "
            "atomically, so a failing operation leaves the mesh untouched. Returns the "
            "updated element counts and the local-space bounding box."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string", "minLength": 1},
                "ops": _BMESH_OPS_SCHEMA,
            },
            "required": ["object", "ops"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "verts": {"type": "integer"},
                "edges": {"type": "integer"},
                "faces": {"type": "integer"},
                "bbox": _BBOX_SCHEMA,
                "ops_applied": {"type": "array", "items": {"type": "string"}},
            },
            "required": ["object", "verts", "edges", "faces", "bbox"],
        },
        examples=[
            {
                "params": {
                    "object": "Cube",
                    "ops": [
                        {"op": "subdivide", "cuts": 2},
                        {"op": "noise_displace", "strength": 0.05, "scale": 1.5, "seed": 3},
                        {"op": "gaussian_deform", "center": [0, 0, 1], "radius": 0.8, "delta": 0.2},
                        {"op": "smooth", "factor": 0.5, "iterations": 2},
                        {"op": "bevel", "offset": 0.02, "segments": 2, "affect": "EDGES"},
                        {"op": "recalc_normals"},
                    ],
                },
                "note": "Sculpt a bumpy rounded cube from a primitive.",
            },
            {
                "params": {
                    "object": "Head",
                    "ops": [
                        {"op": "extrude", "offset": [0, 0, 0.1], "selection": {"faces": [0]}},
                        {"op": "triangulate"},
                        {"op": "set_smooth_shading", "smooth": True},
                    ],
                },
                "note": "Extrude one face only, triangulate and smooth-shade.",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="mesh.from_data",
        category="mesh",
        summary="Create a mesh object (or replace mesh geometry) from explicit vertices, edges and faces.",
        description=(
            "Builds polygon geometry directly from explicit vertex coordinates, edge index "
            "pairs and face index lists. If 'object' names an existing mesh object its "
            "geometry is replaced in place (materials and transform are preserved); if "
            "'name' matches an existing mesh object its geometry is replaced; otherwise a "
            "new object is linked into the active scene collection. Optional per-vertex or "
            "per-loop UVs and smooth shading are written directly through bpy.data, with no "
            "bpy.ops dependency. The returned bbox is in object-local space."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Object name for a new mesh object (default 'Mesh').",
                },
                "object": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Existing mesh object whose geometry should be replaced.",
                },
                "vertices": {
                    "type": "array",
                    "minItems": 1,
                    "items": _VEC3,
                    "description": "Vertex coordinates as [x, y, z] triplets.",
                },
                "edges": {
                    "type": "array",
                    "items": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                    "description": "Explicit edges as [a, b] vertex-index pairs (optional).",
                },
                "faces": {
                    "type": "array",
                    "items": {"type": "array", "items": {"type": "integer"}, "minItems": 3},
                    "description": "Faces as lists of 3+ vertex indices.",
                },
                "uvs": {
                    "type": "array",
                    "items": {"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2},
                    "description": (
                        "UV coordinates as [u, v] pairs: either one pair per vertex or one "
                        "pair per mesh loop (len must match exactly)."
                    ),
                },
                "uv_name": {"type": "string", "minLength": 1},
                "smooth": {"type": "boolean"},
                "location": _VEC3,
            },
            "required": ["vertices"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "object": {"type": "string"},
                "verts": {"type": "integer"},
                "edges": {"type": "integer"},
                "faces": {"type": "integer"},
                "uvs": {"type": "integer", "description": "Number of written UV loop pairs (0 if none)."},
                "created": {"type": "boolean"},
                "bbox": _BBOX_SCHEMA,
            },
            "required": ["object", "verts", "edges", "faces", "created", "bbox"],
        },
        examples=[
            {
                "params": {
                    "name": "Pyramid",
                    "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0], [0, 0, 1.5]],
                    "faces": [[0, 1, 2, 3], [0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]],
                },
                "note": "Create a square pyramid with a quad base and four triangle sides.",
            },
            {
                "params": {
                    "name": "Quad",
                    "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0]],
                    "faces": [[0, 1, 2, 3]],
                    "uvs": [[0, 0], [1, 0], [1, 1], [0, 1]],
                    "smooth": False,
                },
                "note": "Create a single quad with per-vertex UVs.",
            },
        ],
        mutating=True,
    ),
]
