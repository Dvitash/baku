"""Geometry-node graph command handlers (GPL-3.0-or-later).

The declarative graph builder is intentionally self-contained (it does not
depend on WP-06's nodegraph handlers) so this work package stays mergeable.
Blender 5.3 exposes geometry-modifier inputs through
modifier.properties.inputs.<Socket_N>.value; older IDProperty access is kept
as a fallback.
"""

from __future__ import annotations

import difflib
from typing import Any

import bpy
from mathutils import Vector

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import get_object_or_raise, serialize_value
from ..registry import handler
from ..state import DaemonState

# Blender base Node/NodeTree properties that are not useful as "node props".
_BASE_NODE_PROPS = {
    "name",
    "label",
    "location",
    "location_absolute",
    "width",
    "height",
    "color",
    "select",
    "show_options",
    "show_preview",
    "hide",
    "mute",
    "show_texture",
    "use_custom_color",
    "warning_propagation",
    "bl_idname",
    "bl_label",
    "bl_description",
    "bl_icon",
    "bl_width_default",
    "bl_width_min",
    "bl_width_max",
    "bl_height_default",
    "bl_height_min",
    "bl_height_max",
    "parent",
    "rna_type",
    "type",
    "inputs",
    "outputs",
    "internal_links",
    "dimensions",
    "is_active_output",
}

_GROUP_IO_TYPES = ("NodeGroupInput", "NodeGroupOutput")

_SOCKET_TYPE_SUGGESTIONS = [
    "NodeSocketGeometry",
    "NodeSocketFloat",
    "NodeSocketInt",
    "NodeSocketBool",
    "NodeSocketVector",
    "NodeSocketColor",
    "NodeSocketString",
    "NodeSocketRotation",
    "NodeSocketMatrix",
    "NodeSocketMenu",
    "NodeSocketObject",
    "NodeSocketMaterial",
    "NodeSocketCollection",
    "NodeSocketTexture",
    "NodeSocketImage",
    "NodeSocketScene",
    "NodeSocketText",
    "NodeSocketFont",
]

_ID_COLLECTIONS = {
    "NodeSocketObject": "objects",
    "NodeSocketMaterial": "materials",
    "NodeSocketCollection": "collections",
    "NodeSocketTexture": "textures",
    "NodeSocketImage": "images",
    "NodeSocketScene": "scenes",
    "NodeSocketText": "texts",
    "NodeSocketFont": "fonts",
}


# ---------------------------------------------------------------------------
# Small shared helpers
# ---------------------------------------------------------------------------


def _suggest(value: str, options: list[str], limit: int = 8) -> list[str]:
    close = difflib.get_close_matches(value, options, n=limit, cutoff=0.25)
    if close:
        return close
    return options[:limit]


def _available_node_types() -> list[str]:
    cached = getattr(_available_node_types, "_cache", None)
    if cached is not None:
        return cached
    names: list[str] = []
    for attr in dir(bpy.types):
        if not attr.startswith(
            ("GeometryNode", "FunctionNode", "ShaderNode", "CompositorNode", "NodeGroup")
        ):
            continue
        typ = getattr(bpy.types, attr, None)
        try:
            if isinstance(typ, type) and issubclass(typ, bpy.types.Node):
                names.append(attr)
        except TypeError:
            continue
    _available_node_types._cache = sorted(set(names))  # type: ignore[attr-defined]
    return _available_node_types._cache  # type: ignore[attr-defined]


def _unique_node_name(nt: bpy.types.NodeTree, base: str) -> str:
    candidate = base
    idx = 1
    while nt.nodes.get(candidate) is not None:
        candidate = f"{base}.{idx:03d}"
        idx += 1
    return candidate


def _interface_sockets(
    nt: bpy.types.NodeTree, direction: str | None = None
) -> list[Any]:
    out = []
    for item in nt.interface.items_tree:
        if getattr(item, "item_type", "SOCKET") != "SOCKET":
            continue
        if direction is not None and item.in_out != direction:
            continue
        out.append(item)
    return out


def _default_socket_type(name: str) -> str:
    if name.strip().lower() in {
        "geometry",
        "mesh",
        "instances",
        "points",
        "curve",
        "volume",
        "grease pencil",
    }:
        return "NodeSocketGeometry"
    return "NodeSocketFloat"


def _parse_endpoint(link: dict[str, Any], side: str) -> tuple[Any, Any]:
    if side in link:
        endpoint = link[side]
        if isinstance(endpoint, str):
            if "." not in endpoint:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"Link '{side}' must be 'NodeName.SocketName' or a [node, socket] pair",
                    {"link": link, "value": endpoint},
                )
            node_ref, socket_ref = endpoint.rsplit(".", 1)
            return node_ref, socket_ref
        if isinstance(endpoint, (list, tuple)) and len(endpoint) == 2:
            return endpoint[0], endpoint[1]
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Link '{side}' must be a string or a 2-item array",
            {"link": link},
        )

    node_ref = link.get(f"{side}_node")
    socket_ref = link.get(f"{side}_socket")
    if node_ref is None or socket_ref is None:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Link needs either '{side}' or '{side}_node' + '{side}_socket'",
            {"link": link},
        )
    return node_ref, socket_ref


def _resolve_node(
    nt: bpy.types.NodeTree, ref: Any, aliases: dict[str, Any]
) -> Any:
    if not isinstance(ref, str):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR, "Node references must be strings", {"reference": ref}
        )
    node = aliases.get(ref)
    if node is not None:
        return node
    node = nt.nodes.get(ref)
    if node is not None:
        return node

    lowered = ref.strip().lower()
    if lowered in {"group input", "groupinput", "input"}:
        for candidate in nt.nodes:
            if candidate.bl_idname == "NodeGroupInput":
                return candidate
    if lowered in {"group output", "groupoutput", "output"}:
        for candidate in nt.nodes:
            if candidate.bl_idname == "NodeGroupOutput":
                return candidate
    for candidate in nt.nodes:
        if candidate.name.lower() == lowered:
            return candidate
    raise CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"Node '{ref}' not found in node group '{nt.name}'",
        {
            "node_group": nt.name,
            "node": ref,
            "available": [n.name for n in nt.nodes],
        },
    )


def _resolve_socket(node: Any, key: Any, role: str) -> Any:
    sockets = node.inputs if role == "input" else node.outputs
    if isinstance(key, int) and not isinstance(key, bool):
        try:
            return sockets[key]
        except IndexError:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Node '{node.name}' has no {role} socket at index {key}",
                {"node": node.name, "role": role, "count": len(sockets)},
            ) from None
    if not isinstance(key, str):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "Socket references must be a name or integer index",
            {"node": node.name, "role": role, "socket": key},
        )

    for sock in sockets:
        if sock.name == key:
            return sock
    for sock in sockets:
        if getattr(sock, "identifier", None) == key:
            return sock
    for sock in sockets:
        if sock.name.lower() == key.lower():
            return sock
    raise CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"Node '{node.name}' has no {role} socket '{key}'",
        {
            "node": node.name,
            "node_type": node.bl_idname,
            "role": role,
            "socket": key,
            "available": [s.name for s in sockets],
            "identifiers": [getattr(s, "identifier", "") for s in sockets],
        },
    )


def _coerce_sequence(value: Any, length: int, where: str) -> list[float]:
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if length == 4:
            return [float(value), float(value), float(value), 1.0]
        return [float(value)] * length
    if not isinstance(value, (list, tuple)) or len(value) != length:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"{where} expects {length} numeric values",
            {"value": value, "expected_length": length},
        )
    try:
        return [float(v) for v in value]
    except (TypeError, ValueError):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"{where} expects {length} numeric values",
            {"value": value},
        ) from None


def _resolve_id_value(socket_type: str, value: Any, where: str) -> Any:
    if value is None or not isinstance(value, str):
        return value
    collection_name = _ID_COLLECTIONS.get(socket_type)
    if not collection_name:
        return value
    collection = getattr(bpy.data, collection_name, None)
    if collection is None:
        return value
    datablock = collection.get(value)
    if datablock is None:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"{where}: {socket_type} datablock '{value}' not found",
            {"value": value, "available": sorted(d.name for d in collection)[:50]},
        )
    return datablock


def _coerce_value(socket_type: str, value: Any, *, where: str) -> Any:
    if socket_type == "NodeSocketGeometry":
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"{where}: geometry sockets cannot hold default values",
            {"socket_type": socket_type},
        )
    if value is None:
        return None
    if socket_type == "NodeSocketFloat":
        try:
            return float(value)
        except (TypeError, ValueError):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR, f"{where} expects a number", {"value": value}
            ) from None
    if socket_type == "NodeSocketInt":
        try:
            return int(value)
        except (TypeError, ValueError):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR, f"{where} expects an integer", {"value": value}
            ) from None
    if socket_type == "NodeSocketBool":
        if isinstance(value, bool):
            return value
        if isinstance(value, (int, float)) and value in (0, 1):
            return bool(value)
        raise CommandError(
            ErrorCode.VALIDATION_ERROR, f"{where} expects a boolean", {"value": value}
        )
    if socket_type in {"NodeSocketString", "NodeSocketMenu"}:
        return str(value)
    if socket_type in {"NodeSocketVector", "NodeSocketColor"}:
        return _coerce_sequence(value, 3 if socket_type == "NodeSocketVector" else 4, where)
    if socket_type == "NodeSocketRotation":
        return _coerce_sequence(value, 4, where)
    if socket_type == "NodeSocketMatrix":
        return _coerce_sequence(value, 16, where)
    if socket_type in _ID_COLLECTIONS:
        return _resolve_id_value(socket_type, value, where)
    return value


def _set_interface_attr(item: Any, attr: str, value: Any, where: str) -> None:
    if not hasattr(item, attr):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"{where}: socket type {item.socket_type} does not support '{attr}'",
            {"socket_type": item.socket_type, "attribute": attr},
        )
    try:
        setattr(item, attr, value)
    except (TypeError, ValueError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"{where}: invalid {attr} value {value!r}: {exc}",
            {"socket_type": item.socket_type, "attribute": attr},
        ) from None


def _apply_interface_definition(item: Any, spec: dict[str, Any], where: str) -> None:
    if "description" in spec:
        item.description = str(spec["description"])
    if "subtype" in spec and spec["subtype"] is not None:
        _set_interface_attr(item, "subtype", str(spec["subtype"]), where)
    if "min" in spec:
        _set_interface_attr(item, "min_value", _coerce_limit(item, spec["min"]), where)
    if "max" in spec:
        _set_interface_attr(item, "max_value", _coerce_limit(item, spec["max"]), where)
    if "default" in spec:
        coerced = _coerce_value(item.socket_type, spec["default"], where=f"{where}.default")
        _check_interface_range(item, coerced, f"{where}.default")
        _set_interface_attr(item, "default_value", coerced, where)


def _coerce_limit(item: Any, value: Any) -> Any:
    if item.socket_type == "NodeSocketInt":
        return int(value)
    return float(value)


def _check_interface_range(item: Any, value: Any, where: str) -> None:
    if value is None or isinstance(value, (list, tuple, str, bool)):
        return
    try:
        if hasattr(item, "min_value") and float(value) < float(item.min_value):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{where} is below the socket minimum {item.min_value}",
                {"value": value, "min": item.min_value},
            )
        if hasattr(item, "max_value") and float(value) > float(item.max_value):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{where} is above the socket maximum {item.max_value}",
                {"value": value, "max": item.max_value},
            )
    except (TypeError, ValueError):
        return


def _sync_interface(
    nt: bpy.types.NodeTree,
    specs: list[dict[str, Any]],
    direction: str,
    mode: str,
) -> list[tuple[Any, dict[str, Any]]]:
    """Upsert interface sockets; return newly created (item, spec) pairs."""
    created: list[tuple[Any, dict[str, Any]]] = []
    where_side = "interface_inputs" if direction == "INPUT" else "interface_outputs"
    seen: set[str] = set()
    for idx, spec in enumerate(specs):
        if not isinstance(spec, dict):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{where_side}[{idx}] must be an object",
                {"value": spec},
            )
        name = spec.get("name")
        if not isinstance(name, str) or not name:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{where_side}[{idx}].name must be a non-empty string",
                {"value": spec},
            )
        if name in seen:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"{where_side} contains duplicate socket name '{name}'",
                {"name": name},
            )
        seen.add(name)

    for idx, spec in enumerate(specs):
        name = spec["name"]
        socket_type = spec.get("socket_type") or _default_socket_type(name)
        where = f"{where_side}[{idx}] ({name})"
        item = next(
            (it for it in _interface_sockets(nt, direction) if it.name == name),
            None,
        )
        if item is not None and item.socket_type != socket_type:
            nt.interface.remove(item)
            item = None
        if item is None:
            try:
                item = nt.interface.new_socket(
                    name=name, in_out=direction, socket_type=socket_type
                )
                created.append((item, spec))
            except (RuntimeError, TypeError, ValueError) as exc:
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"{where}: cannot create socket type '{socket_type}': {exc}",
                    {
                        "socket_type": socket_type,
                        "available_socket_types": _SOCKET_TYPE_SUGGESTIONS,
                    },
                ) from None
        _apply_interface_definition(item, spec, where)

    if mode == "replace":
        for item in list(_interface_sockets(nt, direction)):
            if item.name not in seen:
                nt.interface.remove(item)
    return created


def _ensure_geometry_io(nt: bpy.types.NodeTree) -> None:
    inputs = _interface_sockets(nt, "INPUT")
    if not any(item.socket_type == "NodeSocketGeometry" for item in inputs):
        nt.interface.new_socket(
            name="Geometry", in_out="INPUT", socket_type="NodeSocketGeometry"
        )
    outputs = _interface_sockets(nt, "OUTPUT")
    if not any(item.socket_type == "NodeSocketGeometry" for item in outputs):
        nt.interface.new_socket(
            name="Geometry", in_out="OUTPUT", socket_type="NodeSocketGeometry"
        )


def _ensure_group_nodes(nt: bpy.types.NodeTree) -> None:
    for node_type, name in (
        ("NodeGroupInput", "Group Input"),
        ("NodeGroupOutput", "Group Output"),
    ):
        if not any(node.bl_idname == node_type for node in nt.nodes):
            node = nt.nodes.new(node_type)
            if nt.nodes.get(name) is None:
                node.name = name


def _node_prop_identifiers(node: Any) -> list[str]:
    return [
        p.identifier
        for p in node.bl_rna.properties
        if p.identifier not in _BASE_NODE_PROPS and not p.is_readonly
    ]


def _set_node_props(node: Any, props: dict[str, Any]) -> None:
    for key, value in props.items():
        prop = node.bl_rna.properties.get(key)
        if prop is None:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Node '{node.name}' ({node.bl_idname}) has no property '{key}'",
                {
                    "node": node.name,
                    "node_type": node.bl_idname,
                    "property": key,
                    "available": _node_prop_identifiers(node),
                },
            )
        if prop.is_readonly:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Node property '{key}' on '{node.name}' is read-only",
                {"node": node.name, "property": key},
            )
        try:
            if prop.type == "ENUM":
                if not isinstance(value, str):
                    raise TypeError("enum properties expect a string identifier")
                valid = [item.identifier for item in prop.enum_items]
                if valid and value not in valid:
                    raise TypeError(f"value {value!r} is not one of {valid}")
                setattr(node, key, value)
            elif prop.type in {"FLOAT", "INT"} and prop.is_array:
                seq = _coerce_sequence(value, prop.array_length or 3, f"props.{key}")
                setattr(node, key, seq)
            elif prop.type == "FLOAT":
                setattr(node, key, float(value))
            elif prop.type == "INT":
                setattr(node, key, int(value))
            elif prop.type == "BOOLEAN":
                setattr(node, key, bool(value))
            elif prop.type == "STRING":
                setattr(node, key, str(value))
            elif prop.type == "POINTER":
                resolved = value
                if isinstance(value, str) and prop.fixed_type is not None:
                    collection_name = {
                        "Object": "objects",
                        "Material": "materials",
                        "Collection": "collections",
                        "Texture": "textures",
                        "Image": "images",
                    }.get(prop.fixed_type.identifier)
                    collection = (
                        getattr(bpy.data, collection_name, None)
                        if collection_name
                        else None
                    )
                    if collection is not None:
                        resolved = collection.get(value)
                        if resolved is None:
                            raise ValueError(
                                f"{prop.fixed_type.identifier} '{value}' not found"
                            )
                setattr(node, key, resolved)
            else:
                setattr(node, key, value)
        except (TypeError, ValueError, AttributeError) as exc:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Invalid value for node property '{key}' on '{node.name}': {exc}",
                {
                    "node": node.name,
                    "property": key,
                    "value": value,
                    "available": _node_prop_identifiers(node),
                },
            ) from None


def _set_socket_default(node: Any, sock: Any, value: Any) -> None:
    where = f"node '{node.name}' input '{sock.name}'"
    if not hasattr(sock, "default_value"):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"{where}: socket type {sock.bl_idname} has no default value",
            {"node": node.name, "socket": sock.name, "socket_type": sock.bl_idname},
        )
    coerced = _coerce_value(sock.bl_idname, value, where=where)
    try:
        sock.default_value = coerced
    except (TypeError, ValueError) as exc:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"{where}: invalid value {value!r}: {exc}",
            {"node": node.name, "socket": sock.name, "socket_type": sock.bl_idname},
        ) from None


def _create_or_update_node(
    nt: bpy.types.NodeTree, entry: dict[str, Any], mode: str
) -> Any:
    node_type = entry["type"]
    requested = entry.get("name") or entry.get("id")
    if requested is not None and not isinstance(requested, str):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "Node name/id must be a string",
            {"value": requested},
        )

    node = nt.nodes.get(requested) if requested else None
    if node is not None and node.bl_idname != node_type:
        if mode == "replace":
            nt.nodes.remove(node)
            node = None
        else:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Node '{requested}' already exists as {node.bl_idname}, not {node_type}",
                {
                    "node": requested,
                    "existing_type": node.bl_idname,
                    "requested_type": node_type,
                },
            )

    if node is None and node_type in _GROUP_IO_TYPES:
        existing = next((n for n in nt.nodes if n.bl_idname == node_type), None)
        if existing is not None:
            if requested and nt.nodes.get(requested) is None:
                existing.name = requested
            node = existing

    if node is None:
        try:
            node = nt.nodes.new(node_type)
        except (RuntimeError, TypeError) as exc:
            available = _available_node_types()
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Unknown or non-instantiable node type '{node_type}': {exc}",
                {
                    "node_type": node_type,
                    "available": _suggest(node_type, available),
                    "available_count": len(available),
                },
            ) from None
        if requested:
            conflict = nt.nodes.get(requested)
            if conflict not in (None, node):
                if mode == "replace":
                    nt.nodes.remove(conflict)
                else:
                    nt.nodes.remove(node)
                    raise CommandError(
                        ErrorCode.VALIDATION_ERROR,
                        f"Node name '{requested}' is already taken",
                        {"node": requested},
                    )
            node.name = requested
        else:
            base = (
                node_type.replace("GeometryNode", "")
                .replace("FunctionNode", "")
                .replace("ShaderNode", "")
                .lower()
                or "node"
            )
            node.name = _unique_node_name(nt, base)

    if "label" in entry and entry["label"] is not None:
        node.label = str(entry["label"])
    if entry.get("location") is not None:
        loc = entry["location"]
        if not isinstance(loc, (list, tuple)) or len(loc) != 2:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Node '{node.name}' location must be [x, y]",
                {"value": loc},
            )
        node.location = (float(loc[0]), float(loc[1]))
    if entry.get("props"):
        _set_node_props(node, entry["props"])
    if entry.get("inputs"):
        for key, value in entry["inputs"].items():
            sock = _resolve_socket(
                node, int(key) if key.isdigit() else key, "input"
            )
            _set_socket_default(node, sock, value)
    return node


def _apply_links(
    nt: bpy.types.NodeTree, links: list[dict[str, Any]], aliases: dict[str, Any]
) -> None:
    for idx, link in enumerate(links):
        if not isinstance(link, dict):
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"links[{idx}] must be an object",
                {"value": link},
            )
        from_ref, from_socket = _parse_endpoint(link, "from")
        to_ref, to_socket = _parse_endpoint(link, "to")
        src_node = _resolve_node(nt, from_ref, aliases)
        dst_node = _resolve_node(nt, to_ref, aliases)
        src = _resolve_socket(src_node, from_socket, "output")
        dst = _resolve_socket(dst_node, to_socket, "input")
        if any(existing.from_socket == src for existing in dst.links):
            continue
        try:
            nt.links.new(src, dst)
        except (RuntimeError, TypeError) as exc:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Cannot link '{src_node.name}.{src.name}' -> "
                f"'{dst_node.name}.{dst.name}': {exc}",
                {"link": link},
            ) from None


def _auto_wire_single_node(nt: bpy.types.NodeTree, declared: list[Any]) -> None:
    geometry_nodes = [
        node for node in declared if node.bl_idname not in _GROUP_IO_TYPES
    ]
    if len(geometry_nodes) != 1:
        return
    node = geometry_nodes[0]
    group_in = next((n for n in nt.nodes if n.bl_idname == "NodeGroupInput"), None)
    group_out = next((n for n in nt.nodes if n.bl_idname == "NodeGroupOutput"), None)
    src = (
        next((s for s in group_in.outputs if s.bl_idname == "NodeSocketGeometry"), None)
        if group_in
        else None
    )
    dst_in = next(
        (s for s in node.inputs if s.bl_idname == "NodeSocketGeometry"), None
    )
    dst_out = next(
        (s for s in node.outputs if s.bl_idname == "NodeSocketGeometry"), None
    )
    dst_group = (
        next((s for s in group_out.inputs if s.bl_idname == "NodeSocketGeometry"), None)
        if group_out
        else None
    )
    if src is not None and dst_in is not None:
        nt.links.new(src, dst_in)
    if dst_out is not None and dst_group is not None:
        nt.links.new(dst_out, dst_group)


# ---------------------------------------------------------------------------
# Modifier inputs
# ---------------------------------------------------------------------------


def _modifier_input_prop(modifier: Any, identifier: str) -> Any:
    props = getattr(modifier, "properties", None)
    if props is not None:
        inputs = getattr(props, "inputs", None)
        if inputs is not None:
            try:
                return getattr(inputs, identifier)
            except AttributeError:
                return None
    return None


def _read_modifier_value(modifier: Any, identifier: str) -> tuple[bool, Any]:
    prop = _modifier_input_prop(modifier, identifier)
    if prop is not None:
        if hasattr(prop, "value"):
            try:
                return True, serialize_value(prop.value)
            except Exception:
                return False, None
        return False, None
    # Blender < 5.0 style IDProperty sockets.
    try:
        return True, serialize_value(modifier[identifier])
    except Exception:
        return False, None


def _resolve_interface_input(nt: bpy.types.NodeTree, key: Any) -> Any:
    inputs = _interface_sockets(nt, "INPUT")
    if isinstance(key, int) and not isinstance(key, bool):
        try:
            return inputs[key]
        except IndexError:
            key = str(key)
    if not isinstance(key, str):
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "input_values keys must be socket names or identifiers",
            {"value": key},
        )
    for item in inputs:
        if item.name == key or item.identifier == key:
            return item
    for item in inputs:
        if item.name.lower() == key.lower():
            return item
    raise CommandError(
        ErrorCode.VALIDATION_ERROR,
        f"Node group '{nt.name}' has no input socket '{key}'",
        {
            "node_group": nt.name,
            "socket": key,
            "available": [i.name for i in inputs],
            "identifiers": [i.identifier for i in inputs],
        },
    )


def _set_modifier_input(
    nt: bpy.types.NodeTree, modifier: Any, key: Any, value: Any
) -> Any:
    item = _resolve_interface_input(nt, key)
    if item.socket_type == "NodeSocketGeometry":
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            f"Modifier input '{item.name}' is a geometry socket and cannot be set directly",
            {"socket": item.name, "socket_type": item.socket_type},
        )
    coerced = _coerce_value(
        item.socket_type,
        value,
        where=f"input_values['{item.name}']",
    )
    _check_interface_range(item, coerced, f"input_values['{item.name}']")
    prop = _modifier_input_prop(modifier, item.identifier)
    if prop is not None and hasattr(prop, "value"):
        try:
            setattr(prop, "value", coerced)
        except (TypeError, ValueError) as exc:
            raise CommandError(
                ErrorCode.VALIDATION_ERROR,
                f"Cannot set modifier input '{item.name}': {exc}",
                {"socket": item.name, "socket_type": item.socket_type, "value": value},
            ) from None
    else:
        try:
            modifier[item.identifier] = coerced
        except Exception as exc:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Modifier does not expose input '{item.name}' ({item.identifier}): {exc}",
                {"socket": item.name, "identifier": item.identifier},
            ) from None
    return item


def _input_values_dump(nt: bpy.types.NodeTree, modifier: Any) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for item in _interface_sockets(nt, "INPUT"):
        found, value = _read_modifier_value(modifier, item.identifier)
        if found:
            out[item.name] = value
    return out


# ---------------------------------------------------------------------------
# Inspection helpers
# ---------------------------------------------------------------------------


def _interface_dump(
    nt: bpy.types.NodeTree, modifier: Any, direction: str
) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for item in _interface_sockets(nt, direction):
        rec: dict[str, Any] = {
            "name": item.name,
            "identifier": item.identifier,
            "socket_type": item.socket_type,
            "description": getattr(item, "description", ""),
        }
        if hasattr(item, "default_value"):
            try:
                rec["default"] = serialize_value(item.default_value)
            except Exception:
                rec["default"] = None
        else:
            rec["default"] = None
        if hasattr(item, "min_value"):
            rec["min"] = serialize_value(item.min_value)
        else:
            rec["min"] = None
        if hasattr(item, "max_value"):
            rec["max"] = serialize_value(item.max_value)
        else:
            rec["max"] = None
        try:
            rec["subtype"] = str(item.subtype)
        except AttributeError:
            rec["subtype"] = ""
        if direction == "INPUT":
            found, value = _read_modifier_value(modifier, item.identifier)
            if found:
                rec["value"] = value
            rec["hide_in_modifier"] = bool(getattr(item, "hide_in_modifier", False))
        out.append(rec)
    return out


def _socket_dump(sock: Any, role: str) -> dict[str, Any]:
    rec: dict[str, Any] = {
        "name": sock.name,
        "identifier": getattr(sock, "identifier", ""),
        "type": str(sock.type),
        "socket_type": sock.bl_idname,
        "linked": bool(sock.is_linked),
    }
    if role == "input" and hasattr(sock, "default_value"):
        try:
            rec["default"] = serialize_value(sock.default_value)
        except Exception:
            rec["default"] = None
    else:
        rec["default"] = None
    link_from = None
    if role == "input" and sock.is_linked:
        link = sock.links[0]
        link_from = {"node": link.from_node.name, "socket": link.from_socket.name}
    rec["link_from"] = link_from
    return rec


def _node_props_dump(node: Any) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for prop in node.bl_rna.properties:
        if prop.identifier in _BASE_NODE_PROPS or prop.is_readonly:
            continue
        if prop.type not in {"ENUM", "BOOLEAN", "INT", "FLOAT", "STRING"}:
            continue
        try:
            out[prop.identifier] = serialize_value(getattr(node, prop.identifier))
        except Exception:
            continue
    return out


def _node_dump(node: Any) -> dict[str, Any]:
    return {
        "name": node.name,
        "type": node.bl_idname,
        "label": node.label,
        "location": serialize_value(node.location),
        "mute": bool(node.mute),
        "hide": bool(node.hide),
        "props": _node_props_dump(node),
        "inputs": [_socket_dump(s, "input") for s in node.inputs],
        "outputs": [_socket_dump(s, "output") for s in node.outputs],
    }


def _links_dump(nt: bpy.types.NodeTree) -> list[dict[str, Any]]:
    return [
        {
            "from_node": link.from_node.name,
            "from_socket": link.from_socket.name,
            "from_identifier": getattr(link.from_socket, "identifier", ""),
            "to_node": link.to_node.name,
            "to_socket": link.to_socket.name,
            "to_identifier": getattr(link.to_socket, "identifier", ""),
        }
        for link in nt.links
    ]


def _bbox_dict(points: list[Vector]) -> dict[str, Any] | None:
    if not points:
        return None
    xs = [p.x for p in points]
    ys = [p.y for p in points]
    zs = [p.z for p in points]
    mn = [min(xs), min(ys), min(zs)]
    mx = [max(xs), max(ys), max(zs)]
    center = [(mn[i] + mx[i]) / 2.0 for i in range(3)]
    dims = [mx[i] - mn[i] for i in range(3)]
    return {
        "min": serialize_value(mn),
        "max": serialize_value(mx),
        "center": serialize_value(center),
        "dimensions": serialize_value(dims),
    }


def _evaluated_geometry(obj: Any) -> dict[str, Any] | None:
    try:
        bpy.context.view_layer.update()
        depsgraph = bpy.context.evaluated_depsgraph_get()
        evaluated = obj.evaluated_get(depsgraph)
    except Exception:
        return None

    vertex_count = 0
    face_count = 0
    mesh = None
    try:
        mesh = evaluated.to_mesh()
    except Exception:
        mesh = None
    if mesh is not None:
        try:
            vertex_count = len(mesh.vertices)
            face_count = len(mesh.polygons)
        finally:
            evaluated.to_mesh_clear()

    bbox = None
    try:
        matrix = evaluated.matrix_world
        corners = [matrix @ Vector(corner) for corner in evaluated.bound_box]
        bbox = _bbox_dict(corners)
    except Exception:
        bbox = None

    return {
        "vertex_count": vertex_count,
        "face_count": face_count,
        "world_bbox": bbox,
    }


def _find_modifier(obj: Any, name: str | None, *, required: bool = True) -> Any:
    if name:
        modifier = obj.modifiers.get(name)
        if modifier is None:
            if not required:
                return None
            raise CommandError(
                ErrorCode.NOT_FOUND,
                f"Object '{obj.name}' has no modifier '{name}'",
                {
                    "object": obj.name,
                    "modifier": name,
                    "available": [m.name for m in obj.modifiers],
                },
            )
        if modifier.type != "NODES":
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Modifier '{name}' on '{obj.name}' is {modifier.type}, not NODES",
                {"object": obj.name, "modifier": name, "type": modifier.type},
            )
        return modifier
    for modifier in obj.modifiers:
        if modifier.type == "NODES":
            return modifier
    return None


def _create_modifier(obj: Any, name: str | None) -> Any:
    modifier = _find_modifier(obj, name, required=False)
    if modifier is not None:
        return modifier
    modifier = obj.modifiers.new(name or "GeometryNodes", "NODES")
    if modifier is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Object '{obj.name}' ({obj.type}) does not support geometry node modifiers",
            {"object": obj.name, "object_type": obj.type},
        )
    return modifier


def _resolve_group(obj: Any, modifier: Any, group_name: str | None) -> Any:
    existing = getattr(modifier, "node_group", None)
    if not group_name:
        if existing is not None:
            return existing
        group_name = f"{obj.name}_GeometryNodes"
    name = str(group_name)
    group = bpy.data.node_groups.get(name)
    if group is not None:
        if group.bl_idname != "GeometryNodeTree":
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Node group '{name}' exists but is {group.bl_idname}, not GeometryNodeTree",
                {"node_group": name, "type": group.bl_idname},
            )
        return group
    return bpy.data.node_groups.new(name, "GeometryNodeTree")


# ---------------------------------------------------------------------------
# Handlers
# ---------------------------------------------------------------------------


@handler("geonodes.apply")
def handle_apply(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    mode = str(params.get("mode", "replace"))
    if mode not in {"replace", "patch"}:
        raise CommandError(
            ErrorCode.VALIDATION_ERROR,
            "mode must be 'replace' or 'patch'",
            {"mode": mode},
        )

    modifier = _create_modifier(obj, params.get("modifier"))
    group = _resolve_group(obj, modifier, params.get("group_name"))
    modifier.node_group = group

    new_inputs: list[tuple[Any, dict[str, Any]]] = []
    if params.get("interface_inputs") is not None:
        new_inputs = _sync_interface(
            group, params["interface_inputs"], "INPUT", mode
        )
    if params.get("interface_outputs") is not None:
        _sync_interface(group, params["interface_outputs"], "OUTPUT", mode)
    _ensure_geometry_io(group)

    # A brand-new modifier socket starts at Blender's zero value; seed it from
    # the declarative interface default unless input_values overrides it below.
    for item, spec in new_inputs:
        if "default" in spec:
            _set_modifier_input(group, modifier, item.identifier, spec["default"])

    node_entries = params.get("nodes")
    declared_nodes: list[Any] = []
    aliases: dict[str, Any] = {}
    if node_entries is not None:
        if mode == "replace":
            group.nodes.clear()
        for idx, entry in enumerate(node_entries):
            if not isinstance(entry, dict) or not entry.get("type"):
                raise CommandError(
                    ErrorCode.VALIDATION_ERROR,
                    f"nodes[{idx}] must be an object with a 'type'",
                    {"value": entry},
                )
            node = _create_or_update_node(group, entry, mode)
            declared_nodes.append(node)
            for alias in (entry.get("id"), entry.get("name"), node.name):
                if isinstance(alias, str) and alias:
                    aliases[alias] = node

    _ensure_group_nodes(group)

    links = params.get("links")
    if links is not None:
        if mode == "replace" and node_entries is None:
            # replace links only: drop existing wiring, keep nodes.
            for link in list(group.links):
                group.links.remove(link)
        _apply_links(group, links, aliases)
    elif node_entries is not None and mode == "replace":
        _auto_wire_single_node(group, declared_nodes)

    if params.get("show_viewport") is not None:
        modifier.show_viewport = bool(params["show_viewport"])
    if params.get("show_render") is not None:
        modifier.show_render = bool(params["show_render"])

    for key, value in (params.get("input_values") or {}).items():
        _set_modifier_input(group, modifier, key, value)

    return {
        "object": obj.name,
        "object_type": obj.type,
        "modifier": modifier.name,
        "node_group": group.name,
        "mode": mode,
        "nodes": len(group.nodes),
        "links": len(group.links),
        "interface_inputs": _interface_dump(group, modifier, "INPUT"),
        "interface_outputs": _interface_dump(group, modifier, "OUTPUT"),
        "input_values": _input_values_dump(group, modifier),
    }


@handler("geonodes.inspect")
def handle_inspect(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    obj = get_object_or_raise(params["object"])
    modifier = _find_modifier(obj, params.get("modifier"))
    if modifier is None:
        raise CommandError(
            ErrorCode.NOT_FOUND,
            f"Object '{obj.name}' has no NODES modifier",
            {"object": obj.name, "available": [m.name for m in obj.modifiers]},
        )
    group = getattr(modifier, "node_group", None)
    if group is None:
        raise CommandError(
            ErrorCode.INVALID_STATE,
            f"Modifier '{modifier.name}' on '{obj.name}' has no geometry node group",
            {"object": obj.name, "modifier": modifier.name},
        )

    evaluate = params.get("evaluate", True)
    return {
        "object": obj.name,
        "object_type": obj.type,
        "modifier": modifier.name,
        "modifier_type": modifier.type,
        "node_group": group.name,
        "show_viewport": bool(modifier.show_viewport),
        "show_render": bool(modifier.show_render),
        "interface_inputs": _interface_dump(group, modifier, "INPUT"),
        "interface_outputs": _interface_dump(group, modifier, "OUTPUT"),
        "input_values": _input_values_dump(group, modifier),
        "nodes": [_node_dump(node) for node in group.nodes],
        "links": _links_dump(group),
        "evaluated": _evaluated_geometry(obj) if evaluate else None,
    }
