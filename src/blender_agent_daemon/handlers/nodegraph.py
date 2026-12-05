"""Declarative node-graph command handlers (GPL-3.0-or-later)."""

from __future__ import annotations

import difflib
from typing import Any

import bpy

from blender_agent_spec.protocol import CommandError, ErrorCode

from ..compat import enable_nodes, serialize_value
from ..registry import handler
from ..state import DaemonState

_TREE_TYPE_SUGGESTIONS = (
    "ShaderNodeTree",
    "GeometryNodeTree",
    "CompositorNodeTree",
    "TextureNodeTree",
)

# RNA properties that describe node UI/runtime plumbing rather than graph settings.
_NODE_PROP_SKIP = {
    "rna_type",
    "location",
    "location_absolute",
    "width",
    "height",
    "name",
    "label",
    "warning_propagation",
    "use_custom_color",
    "color",
    "select",
    "show_options",
    "show_preview",
    "hide",
    "mute",
    "show_texture",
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
    "inputs",
    "outputs",
    "internal_links",
    "type",
    "dimensions",
}

_SIMPLE_PROP_TYPES = {"BOOLEAN", "INT", "FLOAT", "STRING", "ENUM"}


# --------------------------------------------------------------------------- #
# Small helpers
# --------------------------------------------------------------------------- #


def _fail(message: str, details: dict[str, Any] | None = None) -> None:
    raise CommandError(ErrorCode.VALIDATION_ERROR, message, details or {})


def _not_found(kind: str, name: str, available: list[str], hint: str = "") -> None:
    message = f"{kind} '{name}' not found"
    if hint:
        message = f"{message}. {hint}"
    raise CommandError(
        ErrorCode.NOT_FOUND,
        message,
        {"kind": kind, "name": name, "available": available[:50]},
    )


def _names(items: Any) -> list[str]:
    return sorted(str(item.name) for item in items)


def _object_list() -> list[str]:
    return [str(o.name) for o in bpy.data.objects]


def _node_type_candidates() -> list[str]:
    prefixes = (
        "ShaderNode",
        "GeometryNode",
        "CompositorNode",
        "FunctionNode",
        "TextureNode",
        "NodeGroup",
    )
    return sorted(n for n in dir(bpy.types) if n.startswith(prefixes))


def _socket_type_candidates() -> list[str]:
    return sorted(
        n
        for n in dir(bpy.types)
        if n.startswith("NodeSocket") and n not in {"NodeSocketVirtual"}
    )


def _suggestions(value: str, candidates: list[str], limit: int = 6) -> list[str]:
    return difflib.get_close_matches(value, candidates, n=limit, cutoff=0.55)


def _unique_socket_names(sockets: Any) -> list[str]:
    seen: list[str] = []
    for sock in sockets:
        name = str(getattr(sock, "name", "") or "")
        if name and name not in seen:
            seen.append(name)
    return seen


# --------------------------------------------------------------------------- #
# Target resolution
# --------------------------------------------------------------------------- #


def _new_node_group(name: str, tree_type: str) -> Any:
    try:
        return bpy.data.node_groups.new(name, tree_type)
    except (TypeError, RuntimeError) as exc:
        suggestions = _suggestions(tree_type, list(_TREE_TYPE_SUGGESTIONS))
        message = f"Cannot create node group '{name}' of type '{tree_type}': {exc}"
        if suggestions:
            message += f" (did you mean {', '.join(suggestions)}?)"
        _fail(
            message,
            {
                "node_group_type": tree_type,
                "available": list(_TREE_TYPE_SUGGESTIONS),
                "suggestions": suggestions,
            },
        )
        raise AssertionError("unreachable")


def _new_interface_socket(nt: Any, name: str, in_out: str, socket_type: str) -> Any:
    try:
        return nt.interface.new_socket(name=name, in_out=in_out, socket_type=socket_type)
    except (TypeError, RuntimeError) as exc:
        suggestions = _suggestions(socket_type, _socket_type_candidates())
        message = f"Cannot create {in_out} socket '{name}' of type '{socket_type}': {exc}"
        if suggestions:
            message += f" (did you mean {', '.join(suggestions)}?)"
        _fail(
            message,
            {
                "socket": name,
                "in_out": in_out,
                "socket_type": socket_type,
                "suggestions": suggestions,
            },
        )
        raise AssertionError("unreachable")


def _ensure_default_compositor_interface(nt: Any) -> None:
    interface = getattr(nt, "interface", None)
    if interface is None:
        return
    has_output = any(
        getattr(item, "in_out", None) == "OUTPUT" for item in interface.items_tree
    )
    if not has_output:
        _new_interface_socket(nt, "Image", "OUTPUT", "NodeSocketColor")


def _ensure_default_geometry_interface(nt: Any) -> None:
    interface = getattr(nt, "interface", None)
    if interface is None:
        return
    items = list(interface.items_tree)
    if not any(getattr(i, "in_out", None) == "INPUT" for i in items):
        _new_interface_socket(nt, "Geometry", "INPUT", "NodeSocketGeometry")
    if not any(getattr(i, "in_out", None) == "OUTPUT" for i in items):
        _new_interface_socket(nt, "Geometry", "OUTPUT", "NodeSocketGeometry")


def _resolve_target(params: dict[str, Any], *, create: bool) -> dict[str, Any]:
    target_type = str(params["target_type"])
    target = params.get("target")
    modifier_name = params.get("modifier")
    node_group_type = params.get("node_group_type")

    if target_type != "geometry_nodes" and modifier_name:
        _fail(
            "params.modifier is only valid with target_type='geometry_nodes'",
            {"modifier": modifier_name},
        )
    if target_type != "node_group" and node_group_type:
        _fail(
            "params.node_group_type is only valid with target_type='node_group'",
            {"node_group_type": node_group_type},
        )

    if target_type == "material":
        if not target:
            _fail("target is required for target_type='material'")
        mat = bpy.data.materials.get(target)
        if mat is None:
            if not create:
                _not_found("Material", target, _names(bpy.data.materials))
            mat = bpy.data.materials.new(target)
        nt = enable_nodes(mat)
        if nt is None:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"Material '{mat.name}' has no node tree",
                {"target_type": target_type, "target": mat.name},
            )
        return {
            "target_type": target_type,
            "target": mat.name,
            "node_tree": nt,
            "id": mat,
        }

    if target_type == "world":
        scene = bpy.context.scene
        if target:
            world = bpy.data.worlds.get(target)
            if world is None and create:
                world = bpy.data.worlds.new(target)
            if world is None:
                _not_found("World", target, _names(bpy.data.worlds))
        else:
            world = scene.world
            if world is None and create:
                world = bpy.data.worlds.new("World")
                scene.world = world
            if world is None:
                _not_found(
                    "World",
                    "<active scene world>",
                    _names(bpy.data.worlds),
                    "Pass target to select a specific world or create a scene world first.",
                )
        nt = enable_nodes(world)
        if nt is None:
            raise CommandError(
                ErrorCode.INVALID_STATE,
                f"World '{world.name}' has no node tree",
                {"target_type": target_type, "target": world.name},
            )
        return {
            "target_type": target_type,
            "target": world.name,
            "node_tree": nt,
            "id": world,
        }

    if target_type == "node_group":
        if not target:
            _fail("target is required for target_type='node_group'")
        group = bpy.data.node_groups.get(target)
        if group is None:
            if not create:
                _not_found("Node group", target, _names(bpy.data.node_groups))
            tree_type = str(node_group_type or "ShaderNodeTree")
            group = _new_node_group(target, tree_type)
        elif node_group_type and str(node_group_type) != group.bl_idname:
            _fail(
                f"Node group '{group.name}' exists as {group.bl_idname}, not {node_group_type}",
                {
                    "target": group.name,
                    "node_group_type": group.bl_idname,
                    "requested": node_group_type,
                },
            )
        return {
            "target_type": target_type,
            "target": group.name,
            "node_tree": group,
            "id": group,
        }

    if target_type == "compositor":
        scene = bpy.context.scene
        group = None
        if target:
            group = bpy.data.node_groups.get(target)
            if group is None:
                if not create:
                    _not_found("Compositor node group", target, _names(bpy.data.node_groups))
                group = _new_node_group(target, "CompositorNodeTree")
                _ensure_default_compositor_interface(group)
            elif group.bl_idname != "CompositorNodeTree":
                raise CommandError(
                    ErrorCode.INVALID_STATE,
                    f"Node group '{group.name}' is {group.bl_idname}, not a compositor tree",
                    {"target": group.name, "node_tree_type": group.bl_idname},
                )
            if create:
                scene.compositing_node_group = group
        else:
            group = scene.compositing_node_group
            if group is None:
                if not create:
                    _not_found(
                        "Compositor node group",
                        "<scene compositor>",
                        _names(bpy.data.node_groups),
                        "Pass target to create/select a compositor node group.",
                    )
                group = _new_node_group("Compositor", "CompositorNodeTree")
                _ensure_default_compositor_interface(group)
                scene.compositing_node_group = group
        return {
            "target_type": target_type,
            "target": group.name,
            "node_tree": group,
            "id": group,
        }

    if target_type == "geometry_nodes":
        if not target:
            _fail("target (object name) is required for target_type='geometry_nodes'")
        obj = bpy.data.objects.get(target)
        if obj is None:
            _not_found("Object", target, _object_list())

        if modifier_name:
            mod = obj.modifiers.get(modifier_name)
            if mod is None:
                _not_found(
                    "Modifier",
                    modifier_name,
                    [str(m.name) for m in obj.modifiers],
                    f"Object '{obj.name}' has no such modifier.",
                )
            if mod.type != "NODES":
                raise CommandError(
                    ErrorCode.INVALID_STATE,
                    f"Modifier '{mod.name}' on '{obj.name}' is {mod.type}, not NODES",
                    {"object": obj.name, "modifier": mod.name, "type": mod.type},
                )
        else:
            node_mods = [m for m in obj.modifiers if m.type == "NODES"]
            if not node_mods:
                _not_found(
                    "NODES modifier",
                    obj.name,
                    [str(m.name) for m in obj.modifiers],
                    "Add a Geometry Nodes modifier first (e.g. geonodes.apply).",
                )
            mod = node_mods[0]

        group = mod.node_group
        if group is None:
            if not create:
                _not_found(
                    "Node group",
                    mod.name,
                    [],
                    f"Modifier '{mod.name}' has no node group assigned.",
                )
            group = _new_node_group(f"{obj.name}_{mod.name}", "GeometryNodeTree")
            mod.node_group = group
            _ensure_default_geometry_interface(group)
        return {
            "target_type": target_type,
            "target": obj.name,
            "node_tree": group,
            "id": group,
            "object": obj,
            "modifier": mod,
        }

    _fail(f"Unsupported target_type '{target_type}'")


# --------------------------------------------------------------------------- #
# Interface helpers
# --------------------------------------------------------------------------- #


def _find_interface_socket(nt: Any, name: str, in_out: str) -> Any | None:
    interface = getattr(nt, "interface", None)
    if interface is None:
        return None
    for item in interface.items_tree:
        if (
            getattr(item, "in_out", None) == in_out
            and getattr(item, "name", None) == name
            and hasattr(item, "socket_type")
        ):
            return item
    return None


def _set_interface_value(item: Any, attr: str, value: Any, socket_name: str) -> None:
    if not hasattr(item, attr):
        _fail(
            f"Interface socket '{socket_name}' ({item.socket_type}) does not support {attr}",
            {"socket": socket_name, "socket_type": item.socket_type, "attribute": attr},
        )
    current = getattr(item, attr)
    if isinstance(current, str):
        coerced = value if isinstance(value, str) else str(value)
    else:
        coerced = _coerce_value(current, value, f"{socket_name}.{attr}")
    try:
        setattr(item, attr, coerced)
    except Exception as exc:
        _fail(
            f"Invalid {attr} for interface socket '{socket_name}': {exc}",
            {"socket": socket_name, "attribute": attr, "value": value},
        )


def _apply_interface_socket(nt: Any, spec: dict[str, Any]) -> Any:
    if not hasattr(nt, "interface"):
        _fail(f"Node tree '{nt.name}' does not expose a group interface")
    name = str(spec["name"])
    in_out = str(spec["in_out"]).upper()
    socket_type = str(spec["socket_type"])
    item = _find_interface_socket(nt, name, in_out)
    if item is not None and getattr(item, "socket_type", None) != socket_type:
        nt.interface.remove(item)
        item = None
    if item is None:
        item = _new_interface_socket(nt, name, in_out, socket_type)
    if "description" in spec:
        try:
            item.description = str(spec["description"])
        except Exception as exc:
            _fail(
                f"Invalid description for interface socket '{name}': {exc}",
                {"socket": name},
            )
    for key, attr in (("default", "default_value"), ("min", "min_value"), ("max", "max_value")):
        if key in spec and spec[key] is not None:
            _set_interface_value(item, attr, spec[key], name)
    return item


def _rebuild_interface(nt: Any, specs: list[dict[str, Any]]) -> None:
    if not hasattr(nt, "interface"):
        _fail(f"Node tree '{nt.name}' does not expose a group interface")
    nt.interface.clear()
    for spec in specs:
        _apply_interface_socket(nt, spec)


def _patch_interface(nt: Any, specs: list[dict[str, Any]]) -> None:
    for spec in specs:
        _apply_interface_socket(nt, spec)


# --------------------------------------------------------------------------- #
# Node property / socket coercion
# --------------------------------------------------------------------------- #


def _settable_node_props(node: Any) -> list[str]:
    return sorted(
        prop.identifier
        for prop in node.bl_rna.properties
        if prop.identifier not in _NODE_PROP_SKIP
        and prop.type in _SIMPLE_PROP_TYPES
        and not prop.is_readonly
    )


def _coerce_prop_value(node: Any, prop: Any, value: Any) -> Any:
    label = f"node '{node.name}' property '{prop.identifier}'"
    if prop.type == "BOOLEAN":
        if isinstance(value, bool):
            return value
        if value in (0, 1):
            return bool(value)
        _fail(f"{label} expects a boolean, got {type(value).__name__}")
    if prop.type == "INT":
        if isinstance(value, bool):
            return int(value)
        if isinstance(value, int):
            return value
        if isinstance(value, float) and value.is_integer():
            return int(value)
        _fail(f"{label} expects an integer, got {value!r}")
    if prop.type == "FLOAT":
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            _fail(f"{label} expects a number, got {value!r}")
        return float(value)
    if prop.type == "STRING":
        if not isinstance(value, str):
            _fail(f"{label} expects a string, got {value!r}")
        return value
    if prop.type == "ENUM":
        if not isinstance(value, str):
            _fail(f"{label} expects an enum identifier string, got {value!r}")
        allowed = [item.identifier for item in prop.enum_items]
        if allowed and value not in allowed:
            _fail(
                f"{label} must be one of {allowed!r}, got {value!r}",
                {"node": node.name, "property": prop.identifier, "allowed": allowed},
            )
        return value
    _fail(f"{label} is not a supported property type ({prop.type})")


def _apply_node_props(node: Any, props: dict[str, Any]) -> None:
    for key, value in props.items():
        prop = node.bl_rna.properties.get(key)
        if prop is None:
            available = _settable_node_props(node)
            _fail(
                f"Node '{node.name}' ({node.bl_idname}) has no property '{key}'",
                {"node": node.name, "property": key, "available": available},
            )
        if prop.is_readonly:
            _fail(
                f"Node '{node.name}' property '{key}' is read-only",
                {"node": node.name, "property": key},
            )
        coerced = _coerce_prop_value(node, prop, value)
        try:
            setattr(node, key, coerced)
        except Exception as exc:
            _fail(
                f"Invalid value for node '{node.name}' property '{key}': {exc}",
                {"node": node.name, "property": key, "value": value},
            )


def _coerce_scalar_like(current: Any, value: Any, label: str) -> Any:
    if isinstance(current, bool):
        if isinstance(value, bool):
            return value
        if value in (0, 1):
            return bool(value)
        _fail(f"{label} expects a boolean component, got {value!r}")
    if isinstance(current, int):
        if isinstance(value, bool):
            return int(value)
        if isinstance(value, int):
            return value
        if isinstance(value, float) and value.is_integer():
            return int(value)
        _fail(f"{label} expects an integer component, got {value!r}")
    if isinstance(current, float):
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            _fail(f"{label} expects a numeric component, got {value!r}")
        return float(value)
    if isinstance(current, str):
        if not isinstance(value, str):
            _fail(f"{label} expects a string, got {value!r}")
        return value
    return value


def _coerce_value(current: Any, value: Any, label: str) -> Any:
    """Coerce a JSON scalar/array into the shape of an existing RNA value."""
    if isinstance(current, (bool, int, float, str)):
        return _coerce_scalar_like(current, value, label)
    try:
        length = len(current)
    except TypeError:
        return value

    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if length >= 4:
            return [float(value)] * (length - 1) + [1.0]
        return [value] * length
    if isinstance(value, (list, tuple)):
        values = list(value)
        if length == 4 and len(values) == 3:
            values.append(1.0)
        if len(values) != length:
            _fail(f"{label} expects {length} components, got {len(values)}")
        return [
            _coerce_scalar_like(current[index], item, label)
            for index, item in enumerate(values)
        ]
    _fail(f"{label} expects {length} numeric components, got {value!r}")


def _resolve_socket(
    sockets: Any,
    key: Any,
    *,
    node: Any,
    direction: str,
) -> Any:
    items = list(sockets)
    if isinstance(key, int) and not isinstance(key, bool):
        if 0 <= key < len(items):
            return items[key]
        _fail(
            f"Socket index {key} out of range on node '{node.name}' ({direction})",
            {
                "node": node.name,
                "direction": direction,
                "index": key,
                "count": len(items),
            },
        )

    text = str(key)
    matches = [sock for sock in items if str(getattr(sock, "name", "")) == text]
    if not matches:
        matches = [sock for sock in items if str(getattr(sock, "identifier", "")) == text]
    if not matches:
        matches = [
            sock for sock in items if str(getattr(sock, "name", "")).lower() == text.lower()
        ]
    if not matches and text.lstrip("-").isdigit():
        index = int(text)
        if 0 <= index < len(items):
            return items[index]
    if not matches:
        available = _unique_socket_names(items)
        message = (
            f"Socket '{text}' not found on node '{node.name}' ({node.bl_idname}) "
            f"{direction}s; valid {direction}s: {', '.join(available) or '<none>'}"
        )
        _fail(
            message,
            {
                "node": node.name,
                "node_type": node.bl_idname,
                "direction": direction,
                "socket": text,
                "available": available,
            },
        )
    enabled = [sock for sock in matches if bool(getattr(sock, "enabled", True))]
    return (enabled or matches)[0]


def _set_input_default(node: Any, key: str, value: Any) -> None:
    sock = _resolve_socket(node.inputs, key, node=node, direction="input")
    if not hasattr(sock, "default_value"):
        _fail(
            f"Input socket '{sock.name}' on node '{node.name}' ({sock.bl_idname}) has no "
            "default_value; connect a link to it instead",
            {
                "node": node.name,
                "socket": sock.name,
                "socket_type": sock.bl_idname,
            },
        )

    if isinstance(value, dict) and "index" in value:
        index = int(value["index"])
        current = sock.default_value
        try:
            length = len(current)
        except TypeError:
            _fail(
                f"Input socket '{sock.name}' on node '{node.name}' is scalar; index is invalid",
                {"node": node.name, "socket": sock.name},
            )
            return
        if not 0 <= index < length:
            _fail(
                f"Socket component index {index} out of range (0..{length - 1}) for "
                f"'{sock.name}' on node '{node.name}'",
                {"node": node.name, "socket": sock.name, "index": index, "count": length},
            )
        values = list(current)
        values[index] = _coerce_scalar_like(
            values[index],
            value.get("value"),
            f"node '{node.name}' input '{sock.name}'[{index}]",
        )
        try:
            sock.default_value = values
        except Exception as exc:
            _fail(
                f"Invalid value for input '{sock.name}' on node '{node.name}': {exc}",
                {"node": node.name, "socket": sock.name},
            )
        return

    if isinstance(value, dict) and "value" in value:
        value = value["value"]

    coerced = _coerce_value(
        sock.default_value, value, f"node '{node.name}' input '{sock.name}'"
    )
    try:
        sock.default_value = coerced
    except Exception as exc:
        _fail(
            f"Invalid value for input '{sock.name}' on node '{node.name}' "
            f"({sock.bl_idname}): {exc}",
            {
                "node": node.name,
                "socket": sock.name,
                "socket_type": sock.bl_idname,
                "value": value,
            },
        )


# --------------------------------------------------------------------------- #
# Node / link construction
# --------------------------------------------------------------------------- #


def _requested_node_name(spec: dict[str, Any], index: int) -> str:
    name = spec.get("name")
    alt = spec.get("id")
    if name and alt and name != alt:
        _fail(
            f"nodes[{index}] has conflicting 'name' and 'id' values",
            {"index": index, "name": name, "id": alt},
        )
    resolved = name or alt
    if not isinstance(resolved, str) or not resolved:
        _fail(f"nodes[{index}] requires a non-empty 'name' (or 'id')", {"index": index})
    return resolved


def _create_node(nt: Any, name: str, type_name: str) -> Any:
    try:
        node = nt.nodes.new(type_name)
    except (RuntimeError, TypeError) as exc:
        suggestions = _suggestions(type_name, _node_type_candidates())
        message = f"Unknown or incompatible node type '{type_name}' for {nt.bl_idname}: {exc}"
        if suggestions:
            message += f" (did you mean {', '.join(suggestions)}?)"
        _fail(
            message,
            {
                "type": type_name,
                "node_tree_type": nt.bl_idname,
                "suggestions": suggestions,
            },
        )
        raise AssertionError("unreachable")
    node.name = name
    if node.name != name:
        _fail(
            f"Could not create node named '{name}' (Blender chose '{node.name}')",
            {"requested": name, "actual": node.name},
        )
    return node


def _apply_node_spec(
    nt: Any,
    spec: dict[str, Any],
    name: str,
    created: list[str],
    updated: list[str],
) -> Any:
    node = nt.nodes.get(name)
    type_name = spec.get("type")
    if node is None:
        if not type_name:
            _fail(
                f"Node '{name}' does not exist; 'type' is required to create it",
                {"node": name},
            )
        node = _create_node(nt, name, str(type_name))
        created.append(name)
    else:
        if type_name and str(type_name) != node.bl_idname:
            _fail(
                f"Node '{name}' already exists as {node.bl_idname}, not {type_name}",
                {
                    "node": name,
                    "existing_type": node.bl_idname,
                    "requested_type": type_name,
                },
            )
        updated.append(name)

    if "label" in spec:
        node.label = str(spec["label"])
    if "location" in spec:
        location = spec["location"]
        if not isinstance(location, (list, tuple)) or len(location) != 2:
            _fail(
                f"Node '{name}' location must be [x, y]",
                {"node": name, "location": location},
            )
        node.location = (float(location[0]), float(location[1]))
    if "mute" in spec:
        node.mute = bool(spec["mute"])
    props = spec.get("props") or {}
    if props:
        _apply_node_props(node, props)
    inputs = spec.get("inputs") or {}
    for key, value in inputs.items():
        _set_input_default(node, key, value)
    return node


def _split_endpoint(text: str, nt: Any) -> tuple[str, Any]:
    node_names = [str(node.name) for node in nt.nodes]
    prefixes = [name for name in node_names if text.startswith(name + ".")]
    if prefixes:
        node_name = max(prefixes, key=len)
        return node_name, text[len(node_name) + 1 :]
    if "." in text:
        node_name, socket = text.rsplit(".", 1)
        return node_name, socket
    _fail(
        f"Link endpoint '{text}' must be 'Node.Socket', [node, socket], or an explicit "
        "{from_node, from_socket, ...} dict",
        {"endpoint": text, "available_nodes": node_names},
    )
    raise AssertionError("unreachable")


def _parse_endpoint(endpoint: Any, nt: Any) -> tuple[str, Any]:
    if isinstance(endpoint, str):
        return _split_endpoint(endpoint, nt)
    if isinstance(endpoint, (list, tuple)) and len(endpoint) == 2:
        return str(endpoint[0]), endpoint[1]
    if isinstance(endpoint, dict) and "node" in endpoint and "socket" in endpoint:
        return str(endpoint["node"]), endpoint["socket"]
    _fail(
        "Link endpoint must be a 'Node.Socket' string, [node, socket] pair, or "
        "{node, socket} dict",
        {"endpoint": endpoint},
    )
    raise AssertionError("unreachable")


def _link_endpoint(link: dict[str, Any], side: str) -> Any:
    if side in link:
        return link[side]
    node_key = f"{side}_node"
    socket_key = f"{side}_socket"
    if node_key in link and socket_key in link:
        return (link[node_key], link[socket_key])
    _fail(
        f"Each link requires '{side}' or '{node_key}' + '{socket_key}'",
        {"link": link, "missing": side},
    )
    raise AssertionError("unreachable")


def _resolve_endpoint(endpoint: Any, nt: Any, side: str) -> Any:
    node_name, socket_key = _parse_endpoint(endpoint, nt)
    node = nt.nodes.get(node_name)
    if node is None:
        _fail(
            f"Link references unknown node '{node_name}'",
            {"node": node_name, "available": [str(n.name) for n in nt.nodes]},
        )
    sockets = node.outputs if side == "from" else node.inputs
    direction = "output" if side == "from" else "input"
    return _resolve_socket(sockets, socket_key, node=node, direction=direction)


def _apply_links(nt: Any, links: list[dict[str, Any]]) -> int:
    applied = 0
    for index, link in enumerate(links):
        if not isinstance(link, dict):
            _fail(f"links[{index}] must be an object", {"index": index})
        from_ep = _link_endpoint(link, "from")
        to_ep = _link_endpoint(link, "to")
        try:
            out_sock = _resolve_endpoint(from_ep, nt, "from")
            in_sock = _resolve_endpoint(to_ep, nt, "to")
            nt.links.new(out_sock, in_sock)
        except CommandError:
            raise
        except (RuntimeError, TypeError) as exc:
            _fail(f"links[{index}] could not be created: {exc}", {"index": index, "link": link})
        applied += 1
    return applied


# --------------------------------------------------------------------------- #
# Inspection payload
# --------------------------------------------------------------------------- #


def _node_props(node: Any) -> dict[str, Any]:
    props: dict[str, Any] = {}
    for prop in node.bl_rna.properties:
        identifier = prop.identifier
        if identifier in _NODE_PROP_SKIP:
            continue
        if prop.type not in _SIMPLE_PROP_TYPES or prop.is_readonly:
            continue
        try:
            value = getattr(node, identifier)
        except Exception:
            continue
        if isinstance(value, bool) or isinstance(value, (int, float, str)):
            props[identifier] = serialize_value(value)
    return props


def _socket_payloads(sockets: Any) -> list[dict[str, Any]]:
    payloads: list[dict[str, Any]] = []
    for sock in sockets:
        if getattr(sock, "bl_idname", "") == "NodeSocketVirtual":
            continue
        if getattr(sock, "identifier", "") == "__extend__":
            continue
        payload: dict[str, Any] = {
            "name": sock.name,
            "identifier": sock.identifier,
            "type": sock.bl_idname,
            "linked": bool(sock.is_linked),
            "enabled": bool(getattr(sock, "enabled", True)),
        }
        if bool(getattr(sock, "is_multi_input", False)):
            payload["is_multi_input"] = True
        if hasattr(sock, "default_value"):
            try:
                payload["default_value"] = serialize_value(sock.default_value)
            except Exception:
                pass
        payloads.append(payload)
    return payloads


def _interface_payloads(nt: Any) -> list[dict[str, Any]]:
    interface = getattr(nt, "interface", None)
    if interface is None:
        return []
    payloads: list[dict[str, Any]] = []
    for item in interface.items_tree:
        if not hasattr(item, "in_out"):
            continue
        payload: dict[str, Any] = {
            "name": item.name,
            "identifier": item.identifier,
            "in_out": item.in_out,
            "socket_type": getattr(item, "socket_type", ""),
        }
        for attr in ("default_value", "min_value", "max_value"):
            if hasattr(item, attr):
                try:
                    payload[attr] = serialize_value(getattr(item, attr))
                except Exception:
                    pass
        description = getattr(item, "description", "")
        if description:
            payload["description"] = description
        payloads.append(payload)
    return payloads


def _link_payloads(nt: Any) -> list[dict[str, Any]]:
    payloads: list[dict[str, Any]] = []
    for link in nt.links:
        if link.from_node is None or link.to_node is None:
            continue
        payloads.append(
            {
                "from_node": link.from_node.name,
                "from_socket": link.from_socket.name,
                "from_identifier": link.from_socket.identifier,
                "to_node": link.to_node.name,
                "to_socket": link.to_socket.name,
                "to_identifier": link.to_socket.identifier,
            }
        )
    return payloads


def _graph_payload(meta: dict[str, Any]) -> dict[str, Any]:
    nt = meta["node_tree"]
    payload: dict[str, Any] = {
        "target_type": meta["target_type"],
        "target": meta["target"],
        "node_tree": nt.name,
        "node_tree_type": nt.bl_idname,
        "nodes": [
            {
                "name": node.name,
                "type": node.bl_idname,
                "label": node.label,
                "location": serialize_value(node.location),
                "mute": bool(node.mute),
                "props": _node_props(node),
                "inputs": _socket_payloads(node.inputs),
                "outputs": _socket_payloads(node.outputs),
            }
            for node in nt.nodes
        ],
        "links": _link_payloads(nt),
        "interface": _interface_payloads(nt),
        "node_count": len(nt.nodes),
        "link_count": len(nt.links),
    }
    if meta.get("object") is not None:
        payload["object"] = meta["object"].name
    if meta.get("modifier") is not None:
        payload["modifier"] = meta["modifier"].name
    return payload


# --------------------------------------------------------------------------- #
# Commands
# --------------------------------------------------------------------------- #


@handler("nodegraph.inspect")
def handle_inspect(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    meta = _resolve_target(params, create=False)
    return _graph_payload(meta)


@handler("nodegraph.apply")
def handle_apply(params: dict[str, Any], state: DaemonState) -> dict[str, Any]:
    mode = str(params.get("mode") or "replace")
    interface = params.get("interface")
    if interface is not None and params["target_type"] in {"material", "world"}:
        _fail(
            "params.interface is only supported for node_group, geometry_nodes, and "
            "compositor targets",
            {"target_type": params["target_type"]},
        )

    meta = _resolve_target(params, create=True)
    nt = meta["node_tree"]

    node_specs = params.get("nodes") or []
    requested: list[str] = []
    seen: set[str] = set()
    for index, spec in enumerate(node_specs):
        if not isinstance(spec, dict):
            _fail(f"nodes[{index}] must be an object", {"index": index})
        name = _requested_node_name(spec, index)
        if name in seen:
            _fail(f"Duplicate node name '{name}' in nodes[]", {"node": name, "index": index})
        seen.add(name)
        requested.append(name)

    removed = 0
    if mode == "replace":
        removed = len(nt.nodes)
        if interface is not None:
            _rebuild_interface(nt, interface)
        nt.nodes.clear()
    elif interface is not None:
        _patch_interface(nt, interface)

    created: list[str] = []
    updated: list[str] = []
    for spec, name in zip(node_specs, requested):
        _apply_node_spec(nt, spec, name, created, updated)

    links = params.get("links") or []
    _apply_links(nt, links)

    result = _graph_payload(meta)
    result.update(
        {
            "mode": mode,
            "created_nodes": created,
            "updated_nodes": updated,
            "removed_nodes": removed,
        }
    )
    return result
