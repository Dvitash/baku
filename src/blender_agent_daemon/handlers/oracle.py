"""RNA & live node-socket search oracle handlers (GPL-3.0-or-later)."""

from __future__ import annotations

import re
import time
from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import enable_nodes, serialize_value
from ..registry import handler
from ..state import DaemonState

# Prefix -> oracle kind for node classes.
_NODE_PREFIXES: tuple[tuple[str, str], ...] = (
    ("ShaderNode", "shader_node"),
    ("GeometryNode", "geometry_node"),
    ("CompositorNode", "compositor_node"),
    ("FunctionNode", "function_node"),
)

_NODE_KINDS = ("shader_node", "geometry_node", "compositor_node", "function_node")
_STRUCT_KINDS = ("struct", "modifier", "constraint")
_DESCRIPTION_PREVIEW = 240
_SOCKET_PREVIEW = 8


# ---------------------------------------------------------------------------
# Index construction
# ---------------------------------------------------------------------------


def _collect_structs() -> dict[str, Any]:
    """Map every unique bpy.types RNA struct identifier to compact metadata."""
    structs: dict[str, Any] = {}
    rna_by_id: dict[str, Any] = {}
    for type_name in dir(bpy.types):
        cls = getattr(bpy.types, type_name, None)
        rna = getattr(cls, "bl_rna", None)
        if rna is None:
            continue
        identifier = rna.identifier
        if identifier in structs:
            continue
        structs[identifier] = {
            "name": rna.name,
            "description": rna.description or "",
            "base": rna.base.identifier if rna.base else None,
        }
        rna_by_id[identifier] = rna
    return structs, rna_by_id


def _collect_operators() -> dict[str, Any]:
    """Map every bpy.ops operator id to metadata including headless poll() status."""
    operators: dict[str, Any] = {}
    for category in dir(bpy.ops):
        if category.startswith("_"):
            continue
        category_obj = getattr(bpy.ops, category, None)
        if category_obj is None:
            continue
        for op_name in dir(category_obj):
            if op_name.startswith("_"):
                continue
            op = getattr(category_obj, op_name, None)
            if op is None:
                continue
            try:
                rna = op.get_rna_type()
            except Exception:
                continue
            poll_error: str | None = None
            try:
                headless_safe = bool(op.poll())
            except Exception as exc:  # pragma: no cover - depends on Blender internals
                headless_safe = False
                poll_error = f"{type(exc).__name__}: {exc}"[:300]
            operators[f"{category}.{op_name}"] = {
                "name": rna.name,
                "description": rna.description or "",
                "category": category,
                "headless_safe": headless_safe,
                "poll_error": poll_error,
            }
    return operators


def _socket_entry(socket: Any) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "name": str(getattr(socket, "name", "")),
        "identifier": str(getattr(socket, "identifier", "")),
        "type": str(getattr(socket, "type", "")),
    }
    try:
        default = getattr(socket, "default_value", None)
        if default is not None:
            entry["default_value"] = serialize_value(default)
    except Exception:
        pass
    for attr in ("is_multi_input", "enabled", "is_unavailable"):
        try:
            value = getattr(socket, attr, None)
            if value is not None:
                entry[attr] = bool(value)
        except Exception:
            pass
    return entry


def _collect_nodes() -> dict[str, Any]:
    """Instantiate every node type in its native tree and capture live sockets."""
    nodes: dict[str, Any] = {}
    material = None
    probe_trees: list[Any] = []
    try:
        material = bpy.data.materials.new("__ba_schema_probe_shader__")
        try:
            enable_nodes(material)
        except Exception:
            pass
        shader_nt = getattr(material, "node_tree", None)
        geo_nt = None
        comp_nt = None
        try:
            geo_nt = bpy.data.node_groups.new("__ba_schema_probe_geo__", "GeometryNodeTree")
            probe_trees.append(geo_nt)
        except Exception:
            geo_nt = None
        try:
            comp_nt = bpy.data.node_groups.new("__ba_schema_probe_comp__", "CompositorNodeTree")
            probe_trees.append(comp_nt)
        except Exception:
            comp_nt = None

        tree_for_kind = {
            "shader_node": shader_nt,
            "geometry_node": geo_nt,
            "compositor_node": comp_nt,
            "function_node": geo_nt,
        }

        for class_name in sorted(dir(bpy.types)):
            kind = None
            for prefix, candidate_kind in _NODE_PREFIXES:
                if class_name.startswith(prefix):
                    kind = candidate_kind
                    break
            if kind is None:
                continue
            tree = tree_for_kind.get(kind)
            if tree is None:
                continue
            node = None
            try:
                node = tree.nodes.new(class_name)
            except Exception:
                # Function nodes also live in shader trees in some Blender builds.
                if kind == "function_node" and shader_nt is not None and tree is not shader_nt:
                    try:
                        node = shader_nt.nodes.new(class_name)
                    except Exception:
                        node = None
                if node is None:
                    continue
            try:
                try:
                    rna = node.bl_rna
                except Exception:
                    rna = None
                description = ""
                name = class_name
                if rna is not None:
                    description = rna.description or ""
                    name = rna.name or class_name
                try:
                    label = getattr(node, "bl_label", "") or ""
                    if label:
                        name = label
                except Exception:
                    pass
                nodes[class_name] = {
                    "kind": kind,
                    "name": name,
                    "description": description,
                    "inputs": [_socket_entry(s) for s in node.inputs],
                    "outputs": [_socket_entry(s) for s in node.outputs],
                }
            except Exception:
                # A node whose sockets cannot be read is not useful to the oracle.
                nodes.pop(class_name, None)
            finally:
                try:
                    node.id_data.nodes.remove(node)
                except Exception:
                    try:
                        tree.nodes.remove(node)
                    except Exception:
                        pass
    finally:
        for tree in probe_trees:
            try:
                bpy.data.node_groups.remove(tree)
            except Exception:
                pass
        if material is not None:
            try:
                bpy.data.materials.remove(material)
            except Exception:
                pass
    return nodes


def _build_search_index() -> dict[str, Any]:
    """Build the full oracle index. Runs once per daemon process."""
    started = time.perf_counter()
    structs, rna_by_id = _collect_structs()
    operators = _collect_operators()
    nodes = _collect_nodes()

    modifiers = {
        identifier: info
        for identifier, info in structs.items()
        if identifier.endswith("Modifier") and identifier != "Modifier"
    }
    constraints = {
        identifier: info
        for identifier, info in structs.items()
        if identifier.endswith("Constraint") and identifier != "Constraint"
    }

    entries: list[dict[str, Any]] = []

    def add_entry(kind: str, identifier: str, name: str, description: str) -> None:
        entries.append(
            {
                "kind": kind,
                "id": identifier,
                "name": name,
                "description": description,
                "id_lower": identifier.lower(),
                "name_lower": name.lower(),
                "haystack": f"{identifier} {name} {description}".lower(),
            }
        )

    for identifier, info in structs.items():
        if identifier in nodes:
            kind = nodes[identifier]["kind"]
        elif identifier in modifiers:
            kind = "modifier"
        elif identifier in constraints:
            kind = "constraint"
        else:
            kind = "struct"
        add_entry(kind, identifier, info["name"], info["description"])

    for identifier, info in operators.items():
        add_entry("operator", identifier, info["name"], info["description"])

    build_ms = round((time.perf_counter() - started) * 1000.0, 1)
    return {
        "blender_version": bpy.app.version_string,
        "build_ms": build_ms,
        "structs": structs,
        "operators": operators,
        "nodes": nodes,
        "modifiers": modifiers,
        "constraints": constraints,
        "entries": entries,
        "rna_by_id": rna_by_id,
        "counts": {
            "structs": len(structs),
            "operators": len(operators),
            "nodes": len(nodes),
            "modifiers": len(modifiers),
            "constraints": len(constraints),
        },
    }


def _get_index(state: DaemonState) -> tuple[dict[str, Any], float]:
    """Return (index, build_ms_this_call). Cached in state.schema_cache."""
    cache = state.schema_cache
    if isinstance(cache, dict) and "entries" in cache and "rna_by_id" in cache:
        return cache, 0.0
    index = _build_search_index()
    state.schema_cache = index
    return index, float(index["build_ms"])


# ---------------------------------------------------------------------------
# Search
# ---------------------------------------------------------------------------


def _tokenize(query: str) -> list[str]:
    return [token for token in re.split(r"[^a-z0-9]+", query.lower()) if token]


def _score(entry: dict[str, Any], query_lower: str, tokens: list[str]) -> float | None:
    haystack = entry["haystack"]
    for token in tokens:
        if token not in haystack:
            return None
    identifier = entry["id_lower"]
    name = entry["name_lower"]
    if identifier == query_lower:
        score = 1000.0
    elif identifier.startswith(query_lower):
        score = 850.0
    elif name == query_lower:
        score = 800.0
    elif name.startswith(query_lower):
        score = 720.0
    elif query_lower in identifier:
        score = 600.0
    elif query_lower in name:
        score = 520.0
    else:
        score = 260.0
    for token in tokens:
        if identifier == token or identifier.endswith("." + token):
            score += 60.0
        elif identifier.startswith(token):
            score += 45.0
        elif token in identifier:
            score += 15.0
        if name.startswith(token):
            score += 30.0
        elif token in name:
            score += 12.0
    return score - len(identifier) * 0.01


def _search_item(index: dict[str, Any], entry: dict[str, Any]) -> dict[str, Any]:
    description = entry["description"] or ""
    if len(description) > _DESCRIPTION_PREVIEW:
        description = description[: _DESCRIPTION_PREVIEW - 3].rstrip() + "..."
    item: dict[str, Any] = {
        "kind": entry["kind"],
        "id": entry["id"],
        "name": entry["name"],
        "description": description,
    }
    if entry["kind"] == "operator":
        info = index["operators"].get(entry["id"], {})
        item["headless_safe"] = bool(info.get("headless_safe", False))
    elif entry["kind"] in _NODE_KINDS:
        node = index["nodes"].get(entry["id"], {})
        item["sockets_preview"] = {
            "inputs": [socket["name"] for socket in node.get("inputs", [])[:_SOCKET_PREVIEW]],
            "outputs": [socket["name"] for socket in node.get("outputs", [])[:_SOCKET_PREVIEW]],
        }
    return item


@handler("schema.search")
def handle_search(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    index, build_ms = _get_index(state)
    query = str(params["query"])
    tokens = _tokenize(query)
    if not tokens:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "query must contain at least one letter or digit",
            {"query": query},
        )
    query_lower = " ".join(tokens)
    category = params.get("category") or "all"
    headless_only = bool(params.get("headless_only", False))
    limit = int(params.get("limit", 20))

    ranked: list[tuple[float, dict[str, Any]]] = []
    for entry in index["entries"]:
        if category != "all" and entry["kind"] != category:
            continue
        if headless_only and entry["kind"] == "operator":
            if not index["operators"].get(entry["id"], {}).get("headless_safe", False):
                continue
        score = _score(entry, query_lower, tokens)
        if score is not None:
            ranked.append((score, entry))
    ranked.sort(key=lambda pair: (-pair[0], len(pair[1]["id"]), pair[1]["id"]))

    return {
        "query": query,
        "total_matches": len(ranked),
        "index_build_ms": build_ms,
        "index_cached": build_ms == 0.0,
        "items": [_search_item(index, entry) for _, entry in ranked[:limit]],
    }


# ---------------------------------------------------------------------------
# Describe
# ---------------------------------------------------------------------------


def _detect_kind(index: dict[str, Any], identifier: str) -> str | None:
    if identifier in index["operators"]:
        return "operator"
    if identifier in index["nodes"]:
        return index["nodes"][identifier]["kind"]
    if identifier in index["modifiers"]:
        return "modifier"
    if identifier in index["constraints"]:
        return "constraint"
    if identifier in index["structs"]:
        return "struct"
    return None


def _resolve(index: dict[str, Any], identifier: str, pool_names: tuple[str, ...]) -> str | None:
    """Resolve an id exactly, then case-insensitively, within the given pools."""
    for pool_name in pool_names:
        if identifier in index[pool_name]:
            return identifier
    lowered = identifier.lower()
    candidates: list[str] = []
    for pool_name in pool_names:
        candidates.extend(key for key in index[pool_name] if key.lower() == lowered)
    if candidates:
        return sorted(candidates, key=lambda key: (len(key), key))[0]
    return None


def _suggest(index: dict[str, Any], identifier: str, kind: str | None) -> list[str]:
    import difflib

    pools = {
        "operator": ("operators",),
        "struct": ("structs",),
        "modifier": ("modifiers",),
        "constraint": ("constraints",),
        "shader_node": ("nodes",),
        "geometry_node": ("nodes",),
        "compositor_node": ("nodes",),
        "function_node": ("nodes",),
    }
    pool_names = pools.get(kind or "", ("structs", "operators", "nodes", "modifiers", "constraints"))
    candidates: list[str] = []
    for pool_name in pool_names:
        for key in index[pool_name]:
            if key not in candidates:
                candidates.append(key)
    matches = difflib.get_close_matches(identifier, candidates, n=8, cutoff=0.4)
    if not matches:
        lowered = identifier.lower()
        matches = [key for key in candidates if lowered in key.lower()][:8]
    return matches


def _not_found(index: dict[str, Any], identifier: str, kind: str | None, note: str | None = None) -> CommandError:
    detected = _detect_kind(index, identifier)
    message = f"No {kind or 'API item'} named '{identifier}'"
    if note:
        message += f" ({note})"
    details: dict[str, Any] = {"id": identifier, "kind": kind, "detected_kind": detected}
    suggestions = _suggest(index, identifier, kind)
    if suggestions:
        details["suggestions"] = suggestions
    return CommandError(ErrorCode.NOT_FOUND, message, details)


def _property_owner(rna: Any, identifier: str) -> str:
    owner = rna
    base = getattr(rna, "base", None)
    while base is not None:
        try:
            if identifier in set(base.properties.keys()):
                owner = base
        except Exception:
            break
        base = getattr(base, "base", None)
    return owner.identifier


def _number_or_none(value: Any) -> float | int | None:
    try:
        if value is None or isinstance(value, bool):
            return None
        if isinstance(value, (int, float)):
            return value
    except Exception:
        pass
    return None


def _property_entry(prop: Any, rna: Any, owner_id: str) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "name": prop.identifier,
        "type": prop.type,
        "subtype": prop.subtype,
        "description": prop.description or "",
        "readonly": bool(getattr(prop, "is_readonly", False)),
        "animatable": bool(getattr(prop, "is_animatable", False)),
        "required": bool(getattr(prop, "is_required", False)),
    }
    inherited_from = _property_owner(rna, prop.identifier)
    entry["inherited_from"] = inherited_from if inherited_from != owner_id else None

    if prop.type in ("INT", "FLOAT"):
        entry["min"] = _number_or_none(getattr(prop, "soft_min", None))
        entry["max"] = _number_or_none(getattr(prop, "soft_max", None))
        entry["hard_min"] = _number_or_none(getattr(prop, "hard_min", None))
        entry["hard_max"] = _number_or_none(getattr(prop, "hard_max", None))
    if getattr(prop, "is_array", False) or getattr(prop, "array_length", 0) > 1:
        entry["array_length"] = int(getattr(prop, "array_length", 0) or 0)

    if prop.type == "ENUM":
        try:
            entry["enum"] = [item.identifier for item in prop.enum_items]
        except Exception:
            entry["enum"] = []
        try:
            entry["default"] = serialize_value(prop.default)
        except Exception:
            pass
    elif prop.type == "POINTER" or prop.type == "COLLECTION":
        fixed_type = getattr(prop, "fixed_type", None)
        entry["fixed_type"] = fixed_type.identifier if fixed_type is not None else None

    if prop.type in ("BOOLEAN", "INT", "FLOAT", "STRING") and "default" not in entry:
        try:
            if getattr(prop, "array_length", 0) > 1:
                entry["default"] = serialize_value(list(prop.default_array))
            else:
                entry["default"] = serialize_value(prop.default)
        except Exception:
            pass
    return entry


def _struct_payload(index: dict[str, Any], identifier: str, kind: str) -> dict[str, Any]:
    rna = index["rna_by_id"].get(identifier)
    info = index["structs"].get(identifier, {})
    if rna is None:
        return {
            "kind": kind,
            "id": identifier,
            "name": info.get("name", identifier),
            "description": info.get("description", ""),
            "blender_version": index["blender_version"],
            "base": info.get("base"),
            "properties": [],
            "functions": [],
        }
    properties = [
        _property_entry(prop, rna, identifier)
        for prop in rna.properties
        if prop.identifier != "rna_type"
    ]
    functions = []
    for function in rna.functions:
        functions.append(
            {
                "name": function.identifier,
                "description": function.description or "",
                "parameters": [
                    {
                        "name": parameter.identifier,
                        "type": parameter.type,
                        "required": bool(parameter.is_required),
                        "output": bool(parameter.is_output),
                    }
                    for parameter in function.parameters
                ],
            }
        )
    return {
        "kind": kind,
        "id": identifier,
        "name": rna.name,
        "description": rna.description or "",
        "blender_version": index["blender_version"],
        "base": rna.base.identifier if rna.base else None,
        "properties": properties,
        "functions": functions,
    }


def _operator_payload(index: dict[str, Any], identifier: str) -> dict[str, Any]:
    info = index["operators"][identifier]
    parameters: list[dict[str, Any]] = []
    rna = None
    try:
        category, op_name = identifier.split(".", 1)
        op = getattr(getattr(bpy.ops, category), op_name)
        rna = op.get_rna_type()
    except Exception:
        rna = None
    if rna is not None:
        for prop in rna.properties:
            if prop.identifier == "rna_type":
                continue
            entry: dict[str, Any] = {
                "name": prop.identifier,
                "type": prop.type,
                "subtype": prop.subtype,
                "description": prop.description or "",
                "readonly": bool(getattr(prop, "is_readonly", False)),
                "required": bool(getattr(prop, "is_required", False)),
                "animatable": False,
                "inherited_from": None,
            }
            if getattr(prop, "is_array", False) or getattr(prop, "array_length", 0) > 1:
                entry["array_length"] = int(getattr(prop, "array_length", 0) or 0)
            if prop.type == "ENUM":
                try:
                    entry["enum"] = [item.identifier for item in prop.enum_items]
                except Exception:
                    entry["enum"] = []
                try:
                    entry["default"] = serialize_value(prop.default)
                except Exception:
                    pass
            elif prop.type in ("INT", "FLOAT"):
                entry["min"] = _number_or_none(getattr(prop, "hard_min", None))
                entry["max"] = _number_or_none(getattr(prop, "hard_max", None))
            try:
                if "default" not in entry:
                    if getattr(prop, "array_length", 0) > 1:
                        entry["default"] = serialize_value(list(prop.default_array))
                    else:
                        entry["default"] = serialize_value(prop.default)
            except Exception:
                pass
            parameters.append(entry)
    return {
        "kind": "operator",
        "id": identifier,
        "name": info["name"],
        "description": info["description"],
        "blender_version": index["blender_version"],
        "base": None,
        "headless_safe": bool(info["headless_safe"]),
        "poll_error": info.get("poll_error"),
        "parameters": parameters,
    }


def _node_payload(index: dict[str, Any], identifier: str, kind: str) -> dict[str, Any]:
    info = index["nodes"][identifier]
    rna = index["rna_by_id"].get(identifier)
    properties: list[dict[str, Any]] = []
    if rna is not None:
        properties = [
            _property_entry(prop, rna, identifier)
            for prop in rna.properties
            if prop.identifier != "rna_type"
        ]
    return {
        "kind": kind,
        "id": identifier,
        "name": info["name"],
        "description": info["description"],
        "blender_version": index["blender_version"],
        "base": rna.base.identifier if rna is not None and rna.base else None,
        "inputs": info["inputs"],
        "outputs": info["outputs"],
        "properties": properties,
    }


@handler("schema.describe")
def handle_describe(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    index, _ = _get_index(state)
    identifier = str(params["id"])
    requested_kind = params.get("kind")

    if requested_kind is None:
        resolved = _resolve(index, identifier, ("operators", "nodes", "modifiers", "constraints", "structs"))
        if resolved is None:
            raise _not_found(index, identifier, None)
        kind = _detect_kind(index, resolved)
        if kind is None:
            raise _not_found(index, identifier, None)
        identifier = resolved
    else:
        kind = str(requested_kind)
        if kind == "operator":
            resolved = _resolve(index, identifier, ("operators",))
        elif kind in _NODE_KINDS:
            resolved = _resolve(index, identifier, ("nodes",))
            if resolved is not None and index["nodes"][resolved]["kind"] != kind:
                raise _not_found(
                    index,
                    identifier,
                    kind,
                    note=f"it is a {index['nodes'][resolved]['kind']}",
                )
        elif kind == "modifier":
            resolved = _resolve(index, identifier, ("modifiers",))
        elif kind == "constraint":
            resolved = _resolve(index, identifier, ("constraints",))
        elif kind == "struct":
            resolved = _resolve(index, identifier, ("structs",))
        else:  # pragma: no cover - params schema rejects other kinds
            raise CommandError(ErrorCode.VALIDATION_ERROR, f"Unknown kind '{kind}'", {"kind": kind})
        if resolved is None:
            raise _not_found(index, identifier, kind)
        identifier = resolved

    if kind == "operator":
        return _operator_payload(index, identifier)
    if kind in _NODE_KINDS:
        return _node_payload(index, identifier, kind)
    return _struct_payload(index, identifier, kind)
