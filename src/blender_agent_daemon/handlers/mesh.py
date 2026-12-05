"""Procedural mesh command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

import math
from typing import Any, Callable

import bmesh
import bpy
import mathutils.noise as mnoise
from mathutils import Euler, Matrix, Vector

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import get_object_or_raise
from ..registry import handler
from ..state import DaemonState

_MAX_OPS = 128
_AXIS_MASK = {
    "x": (1.0, 0.0, 0.0),
    "y": (0.0, 1.0, 0.0),
    "z": (0.0, 0.0, 1.0),
    "xy": (1.0, 1.0, 0.0),
    "xz": (1.0, 0.0, 1.0),
    "yz": (0.0, 1.0, 1.0),
    "xyz": (1.0, 1.0, 1.0),
}


# ---------------------------------------------------------------------------
# Small shared helpers
# ---------------------------------------------------------------------------


def _vec(value: Any, default: tuple[float, float, float] = (0.0, 0.0, 0.0)) -> Vector:
    if value is None:
        return Vector(default)
    return Vector((float(value[0]), float(value[1]), float(value[2])))


def _round_vec(value: Any, digits: int = 5) -> list[float]:
    return [round(float(x), digits) for x in value]


def _mesh_bbox(mesh: bpy.types.Mesh) -> dict[str, Any]:
    verts = [v.co for v in mesh.vertices]
    return _bbox_from_points(verts)


def _bbox_from_points(points: list[Any]) -> dict[str, Any]:
    if not points:
        zeros = [0.0, 0.0, 0.0]
        return {"min": zeros, "max": list(zeros), "center": list(zeros), "dimensions": list(zeros)}
    lo = Vector((min(float(p[0]) for p in points),
                 min(float(p[1]) for p in points),
                 min(float(p[2]) for p in points)))
    hi = Vector((max(float(p[0]) for p in points),
                 max(float(p[1]) for p in points),
                 max(float(p[2]) for p in points)))
    center = (lo + hi) * 0.5
    size = hi - lo
    return {
        "min": _round_vec(lo),
        "max": _round_vec(hi),
        "center": _round_vec(center),
        "dimensions": _round_vec(size),
    }


def _require_mesh(name: str) -> Any:
    obj = get_object_or_raise(name)
    if obj.type != "MESH" or obj.data is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Object '{name}' is a {obj.type} object, not a mesh",
            {"object": name, "type": obj.type},
        )
    return obj


# ---------------------------------------------------------------------------
# bmesh selection resolution
# ---------------------------------------------------------------------------


def _lookup(collection: Any) -> list[Any]:
    collection.ensure_lookup_table()
    return list(collection)


def _resolve_verts(bm: bmesh.types.BMesh, selection: Any) -> list[Any]:
    verts = _lookup(bm.verts)
    if selection is None or selection == "all":
        return verts
    if isinstance(selection, dict):
        if "verts" in selection:
            idxs = [int(i) for i in selection["verts"]]
            return _gather(verts, idxs, "verts")
        if "faces" in selection:
            face_idxs = [int(i) for i in selection["faces"]]
            faces = _gather(_lookup(bm.faces), face_idxs, "faces")
            seen: dict[Any, None] = {}
            for f in faces:
                for v in f.verts:
                    seen[v] = None
            return list(seen)
        if "edges" in selection:
            edge_idxs = [int(i) for i in selection["edges"]]
            edges = _gather(_lookup(bm.edges), edge_idxs, "edges")
            seen = {}
            for e in edges:
                for v in e.verts:
                    seen[v] = None
            return list(seen)
        if "indices" in selection:
            return _gather(verts, [int(i) for i in selection["indices"]], "verts")
    raise _bad_selection(selection, "verts")


def _resolve_edges(bm: bmesh.types.BMesh, selection: Any) -> list[Any]:
    edges = _lookup(bm.edges)
    if selection is None or selection == "all":
        return edges
    if isinstance(selection, dict):
        if "edges" in selection:
            return _gather(edges, [int(i) for i in selection["edges"]], "edges")
        if "faces" in selection:
            faces = _gather(_lookup(bm.faces), [int(i) for i in selection["faces"]], "faces")
            seen: dict[Any, None] = {}
            for f in faces:
                for e in f.edges:
                    seen[e] = None
            return list(seen)
        if "verts" in selection:
            wanted = set(_gather(_lookup(bm.verts), [int(i) for i in selection["verts"]], "verts"))
            return [e for e in edges if e.verts[0] in wanted and e.verts[1] in wanted]
        if "indices" in selection:
            return _gather(edges, [int(i) for i in selection["indices"]], "edges")
    raise _bad_selection(selection, "edges")


def _resolve_faces(bm: bmesh.types.BMesh, selection: Any) -> list[Any]:
    faces = _lookup(bm.faces)
    if selection is None or selection == "all":
        return faces
    if isinstance(selection, dict):
        if "faces" in selection:
            return _gather(faces, [int(i) for i in selection["faces"]], "faces")
        if "edges" in selection:
            wanted = set(_gather(_lookup(bm.edges), [int(i) for i in selection["edges"]], "edges"))
            return [f for f in faces if any(e in wanted for e in f.edges)]
        if "verts" in selection:
            wanted = set(_gather(_lookup(bm.verts), [int(i) for i in selection["verts"]], "verts"))
            return [f for f in faces if all(v in wanted for v in f.verts)]
        if "indices" in selection:
            return _gather(faces, [int(i) for i in selection["indices"]], "faces")
    raise _bad_selection(selection, "faces")


def _gather(items: list[Any], idxs: list[int], kind: str) -> list[Any]:
    out = []
    for idx in idxs:
        if idx < 0 or idx >= len(items):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"selection {kind} index {idx} out of range (0..{len(items) - 1})",
                {"kind": kind, "index": idx, "count": len(items)},
            )
        out.append(items[idx])
    return out


def _bad_selection(selection: Any, kind: str) -> CommandError:
    return CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"selection must contain '{kind}', 'indices', 'verts', 'edges' or 'faces'",
        {"selection": selection, "kind": kind},
    )


# ---------------------------------------------------------------------------
# Individual bmesh operations
# ---------------------------------------------------------------------------


def _op_subdivide(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    edges = _resolve_edges(bm, params.get("selection"))
    if not edges:
        return
    kwargs: dict[str, Any] = {
        "edges": edges,
        "cuts": int(params.get("cuts", 1)),
        "use_grid_fill": bool(params.get("use_grid_fill", True)),
        "smooth": float(params.get("smoothness", 0.0)),
    }
    fractal = float(params.get("fractal", 0.0))
    if fractal > 0.0:
        kwargs["fractal"] = fractal
        kwargs["seed"] = int(params.get("seed", 0))
    bmesh.ops.subdivide_edges(bm, **kwargs)


def _op_extrude(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    selection = params.get("selection")
    geom: list[Any] = []
    sel_is_edge_vert = isinstance(selection, dict) and (
        "edges" in selection or "verts" in selection
    )
    if sel_is_edge_vert and "faces" not in selection:
        if "edges" in selection:
            geom = _resolve_edges(bm, selection)
        else:
            geom = _resolve_verts(bm, selection)
    else:
        geom = _resolve_faces(bm, selection)
        if not geom and selection is None and len(bm.edges):
            # Edge-only meshes have no faces to extrude, so fall back to all edges.
            geom = _lookup(bm.edges)
    if not geom:
        return
    result = bmesh.ops.extrude_face_region(bm, geom=geom)
    new_verts = [g for g in result.get("geom", ()) if isinstance(g, bmesh.types.BMVert)]
    offset = _vec(params.get("offset"))
    scale = float(params.get("scale", 1.0))
    for vert in new_verts:
        vert.co += offset
    if scale != 1.0 and new_verts:
        center = Vector((0.0, 0.0, 0.0))
        for vert in new_verts:
            center += vert.co
        center /= len(new_verts)
        for vert in new_verts:
            vert.co = center + (vert.co - center) * scale


def _op_bevel(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    affect = str(params.get("affect", "EDGES"))
    selection = params.get("selection")
    geom = (
        _resolve_edges(bm, selection)
        if affect == "EDGES"
        else _resolve_verts(bm, selection)
    )
    if not geom:
        return
    bmesh.ops.bevel(
        bm,
        geom=geom,
        offset=float(params.get("offset", 0.05)),
        offset_type="OFFSET",
        segments=int(params.get("segments", 1)),
        profile=float(params.get("profile", 0.5)),
        affect=affect,
        clamp_overlap=bool(params.get("clamp_overlap", True)),
    )


def _op_smooth(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    verts = _resolve_verts(bm, params.get("selection"))
    if not verts:
        return
    factor = float(params.get("factor", 0.5))
    for _ in range(int(params.get("iterations", 1))):
        bmesh.ops.smooth_vert(
            bm,
            verts=verts,
            factor=factor,
            use_axis_x=True,
            use_axis_y=True,
            use_axis_z=True,
        )


def _op_triangulate(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    faces = _resolve_faces(bm, params.get("selection"))
    if not faces:
        return
    bmesh.ops.triangulate(
        bm,
        faces=faces,
        quad_method=str(params.get("quad_method", "BEAUTY")),
        ngon_method=str(params.get("ngon_method", "BEAUTY")),
    )


def _op_recalc_normals(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    faces = _resolve_faces(bm, params.get("selection"))
    if faces:
        bmesh.ops.recalc_face_normals(bm, faces=faces)


def _op_scale_verts(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    verts = _resolve_verts(bm, params.get("selection"))
    if not verts:
        return
    center = _vec(params.get("center"))
    raw_scale = params.get("scale", 1.0)
    if isinstance(raw_scale, (list, tuple)):
        factors = [float(raw_scale[0]), float(raw_scale[1]), float(raw_scale[2])]
    else:
        factors = [float(raw_scale)] * 3
    mask = _AXIS_MASK.get(str(params.get("axis_mask", "xyz")), (1.0, 1.0, 1.0))
    fx, fy, fz = (1.0 + (factors[i] - 1.0) * mask[i] for i in range(3))
    for vert in verts:
        delta = vert.co - center
        vert.co = center + Vector((delta.x * fx, delta.y * fy, delta.z * fz))


def _op_transform(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    verts = _resolve_verts(bm, params.get("selection"))
    if not verts:
        return
    translate = _vec(params.get("translate"))
    rotation = _vec(params.get("rotate_degrees"))
    raw_scale = params.get("scale", 1.0)
    if isinstance(raw_scale, (list, tuple)):
        scale = Vector((float(raw_scale[0]), float(raw_scale[1]), float(raw_scale[2])))
    else:
        scale = Vector((float(raw_scale),) * 3)
    rot = Euler((math.radians(rotation.x), math.radians(rotation.y), math.radians(rotation.z)), "XYZ")
    scale_mat = Matrix.Diagonal((*scale, 1.0))
    mat = Matrix.Translation(translate) @ rot.to_matrix().to_4x4() @ scale_mat
    bmesh.ops.transform(bm, matrix=mat, verts=verts)


def _noise_value(point: Vector, octaves: int) -> float:
    if octaves <= 1:
        return float(mnoise.noise(point))
    return float(mnoise.multi_fractal(point, 1.0, 2.0, float(octaves)))


def _op_noise_displace(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    verts = _resolve_verts(bm, params.get("selection"))
    if not verts:
        return
    bm.normal_update()
    strength = float(params.get("strength", 0.1))
    frequency = float(params.get("scale", 1.0))
    octaves = int(params.get("octaves", 1))
    seed = int(params.get("seed", 0))
    along_normal = bool(params.get("along_normal", True))
    direction = _vec(params.get("direction"), (0.0, 0.0, 1.0))
    if direction.length == 0.0:
        direction = Vector((0.0, 0.0, 1.0))
    direction.normalize()
    # Shift the sample domain deterministically from the integer seed so repeated
    # calls with different seeds produce different (but reproducible) patterns.
    offset = Vector((seed * 17.31, seed * 29.77, seed * 43.19))
    for vert in verts:
        value = _noise_value(vert.co * frequency + offset, octaves)
        disp = vert.normal if along_normal else direction
        vert.co += disp * (strength * value)


def _op_gaussian_deform(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    verts = _resolve_verts(bm, params.get("selection"))
    if not verts:
        return
    bm.normal_update()
    center = _vec(params.get("center"))
    radius = float(params.get("radius", 0.5))
    offset = _vec(params.get("offset"))
    delta = float(params.get("delta", 0.0))
    along_normal = bool(params.get("along_normal", True))
    sigma = max(radius * 0.5, 1e-6)
    cutoff = sigma * 4.0
    for vert in verts:
        distance = (vert.co - center).length
        if distance > cutoff:
            continue
        weight = math.exp(-(distance * distance) / (2.0 * sigma * sigma))
        vert.co += offset * weight
        if delta != 0.0:
            direction = vert.normal if along_normal else Vector((0.0, 0.0, 1.0))
            vert.co += direction * (delta * weight)


def _op_merge_by_distance(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    verts = _resolve_verts(bm, params.get("selection"))
    if not verts:
        return
    bmesh.ops.remove_doubles(bm, verts=verts, dist=float(params.get("distance", 0.0001)))


def _op_inset(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    faces = _resolve_faces(bm, params.get("selection"))
    if not faces:
        return
    kwargs = {
        "thickness": float(params.get("thickness", 0.05)),
        "depth": float(params.get("depth", 0.0)),
        "use_even_offset": bool(params.get("use_even_offset", False)),
    }
    if bool(params.get("individual", True)):
        bmesh.ops.inset_individual(bm, faces=faces, **kwargs)
    else:
        bmesh.ops.inset_region(bm, faces=faces, **kwargs)


def _op_set_smooth_shading(bm: bmesh.types.BMesh, params: dict[str, Any]) -> None:
    smooth = bool(params.get("smooth", True))
    for face in _resolve_faces(bm, params.get("selection")):
        face.smooth = smooth


_OPS: dict[str, Callable[[bmesh.types.BMesh, dict[str, Any]], None]] = {
    "subdivide": _op_subdivide,
    "extrude": _op_extrude,
    "bevel": _op_bevel,
    "smooth": _op_smooth,
    "triangulate": _op_triangulate,
    "recalc_normals": _op_recalc_normals,
    "scale_verts": _op_scale_verts,
    "transform": _op_transform,
    "noise_displace": _op_noise_displace,
    "gaussian_deform": _op_gaussian_deform,
    "merge_by_distance": _op_merge_by_distance,
    "inset": _op_inset,
    "set_smooth_shading": _op_set_smooth_shading,
}


@handler("mesh.bmesh_ops")
def handle_bmesh_ops(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = _require_mesh(params["object"])
    ops = params["ops"]
    if len(ops) > _MAX_OPS:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Too many ops ({len(ops)}); maximum is {_MAX_OPS}",
            {"count": len(ops), "max": _MAX_OPS},
        )

    mesh = obj.data
    bm = bmesh.new()
    applied: list[str] = []
    try:
        bm.from_mesh(mesh)
        bm.verts.ensure_lookup_table()
        bm.edges.ensure_lookup_table()
        bm.faces.ensure_lookup_table()
        for index, op_params in enumerate(ops):
            op_name = op_params.get("op") or op_params.get("type")
            fn = _OPS.get(op_name)
            if fn is None:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Unknown bmesh op '{op_name}'",
                    {"op": op_name, "available": sorted(_OPS), "index": index},
                )
            try:
                fn(bm, op_params)
            except CommandError:
                raise
            except Exception as exc:  # pragma: no cover - defensive Blender guard
                raise CommandError(
                    ErrorCode.BLENDER_ERROR,
                    f"bmesh op '{op_name}' failed: {exc}",
                    {"op": op_name, "index": index},
                ) from exc
            applied.append(op_name)

        bm.normal_update()
        verts = list(bm.verts)
        bbox = _bbox_from_points([v.co for v in verts])
        vert_count, edge_count, face_count = len(bm.verts), len(bm.edges), len(bm.faces)
        bm.to_mesh(mesh)
    finally:
        bm.free()

    mesh.update()
    return {
        "object": obj.name,
        "verts": vert_count,
        "edges": edge_count,
        "faces": face_count,
        "bbox": bbox,
        "ops_applied": applied,
    }


# ---------------------------------------------------------------------------
# mesh.from_data
# ---------------------------------------------------------------------------


def _validate_topology(
    vertices: list[Any],
    edges: list[Any],
    faces: list[Any],
) -> None:
    vcount = len(vertices)
    for i, vertex in enumerate(vertices):
        if len(vertex) != 3:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"vertices[{i}] must have exactly 3 components, got {len(vertex)}",
                {"index": i, "length": len(vertex)},
            )
    for i, edge in enumerate(edges):
        if len(edge) != 2:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"edges[{i}] must have exactly 2 indices, got {len(edge)}",
                {"index": i, "length": len(edge)},
            )
        a, b = int(edge[0]), int(edge[1])
        if not (0 <= a < vcount and 0 <= b < vcount):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"edges[{i}] references vertex outside 0..{vcount - 1}",
                {"index": i, "edge": [a, b], "vertex_count": vcount},
            )
        if a == b:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"edges[{i}] is a self-loop ({a}, {b})",
                {"index": i, "edge": [a, b]},
            )
    for i, face in enumerate(faces):
        if len(face) < 3:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"faces[{i}] must contain at least 3 vertices",
                {"index": i, "length": len(face)},
            )
        idxs = [int(x) for x in face]
        if len(set(idxs)) != len(idxs):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"faces[{i}] contains duplicate vertex indices",
                {"index": i, "face": idxs},
            )
        for idx in idxs:
            if not 0 <= idx < vcount:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"faces[{i}] references vertex {idx} outside 0..{vcount - 1}",
                    {"index": i, "vertex": idx, "vertex_count": vcount},
                )


def _build_mesh(mesh_name: str, params: dict[str, Any]) -> tuple[bpy.types.Mesh, int]:
    raw_vertices = params["vertices"]
    raw_edges = params.get("edges") or []
    raw_faces = params.get("faces") or []
    _validate_topology(raw_vertices, raw_edges, raw_faces)

    vertices = [(float(v[0]), float(v[1]), float(v[2])) for v in raw_vertices]
    edges = [(int(e[0]), int(e[1])) for e in raw_edges]
    faces = [tuple(int(i) for i in f) for f in raw_faces]

    mesh = bpy.data.meshes.new(mesh_name)
    try:
        mesh.from_pydata(vertices, edges, faces)
    except Exception as exc:
        bpy.data.meshes.remove(mesh)
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Invalid mesh topology: {exc}",
            {"error": str(exc)},
        ) from exc

    mesh.update()

    smooth = bool(params.get("smooth", False))
    if len(mesh.polygons):
        mesh.polygons.foreach_set("use_smooth", [smooth] * len(mesh.polygons))

    written_uvs = 0
    raw_uvs = params.get("uvs") or []
    if raw_uvs:
        if len(raw_uvs) == len(mesh.vertices):
            uv_values = [(float(uv[0]), float(uv[1])) for uv in raw_uvs]
            per_vertex = True
        elif len(raw_uvs) == len(mesh.loops):
            uv_values = [(float(uv[0]), float(uv[1])) for uv in raw_uvs]
            per_vertex = False
        else:
            vertex_count = len(mesh.vertices)
            loop_count = len(mesh.loops)
            bpy.data.meshes.remove(mesh)
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                (
                    f"uvs has {len(raw_uvs)} entries but must match either the vertex "
                    f"count ({vertex_count}) or the loop count ({loop_count})"
                ),
                {
                    "uv_count": len(raw_uvs),
                    "vertex_count": vertex_count,
                    "loop_count": loop_count,
                },
            )
        uv_layer = mesh.uv_layers.new(name=str(params.get("uv_name", "UVMap")))
        if per_vertex:
            for loop_index, loop in enumerate(mesh.loops):
                uv_layer.data[loop_index].uv = uv_values[loop.vertex_index]
        else:
            for loop_index, uv in enumerate(uv_values):
                uv_layer.data[loop_index].uv = uv
        written_uvs = len(uv_values)

    mesh.update()
    return mesh, written_uvs


@handler("mesh.from_data")
def handle_from_data(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    target_name = params.get("object")
    obj: Any = None
    old_mesh: Any = None

    if target_name:
        obj = bpy.data.objects.get(target_name)
        if obj is None:
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Object '{target_name}' not found",
                {"object": target_name, "available": sorted(o.name for o in bpy.data.objects)[:50]},
            )
        if obj.type != "MESH" or obj.data is None:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Object '{target_name}' is a {obj.type} object, not a mesh",
                {"object": target_name, "type": obj.type},
            )
        old_mesh = obj.data
    else:
        requested = str(params.get("name") or "Mesh")
        existing = bpy.data.objects.get(requested)
        if existing is not None:
            if existing.type != "MESH" or existing.data is None:
                raise CommandError(
                    ErrorCode.INVALID_STATE,
                    f"Object '{requested}' already exists and is a {existing.type}, not a mesh",
                    {"object": requested, "type": existing.type},
                )
            obj = existing
            old_mesh = existing.data
        else:
            target_name = requested

    created = obj is None
    if created:
        mesh, written_uvs = _build_mesh(target_name, params)
        obj = bpy.data.objects.new(target_name, mesh)
        bpy.context.scene.collection.objects.link(obj)
    else:
        old_name = old_mesh.name
        materials = [m for m in old_mesh.materials]
        mesh, written_uvs = _build_mesh(f"{old_name}_data", params)
        for material in materials:
            mesh.materials.append(material)
        obj.data = mesh
        if old_mesh.users == 0:
            bpy.data.meshes.remove(old_mesh)
            try:
                mesh.name = old_name
            except Exception:
                pass

    if params.get("location") is not None:
        obj.location = _vec(params["location"])

    return {
        "object": obj.name,
        "verts": len(mesh.vertices),
        "edges": len(mesh.edges),
        "faces": len(mesh.polygons),
        "uvs": written_uvs,
        "created": created,
        "bbox": _mesh_bbox(mesh),
    }
