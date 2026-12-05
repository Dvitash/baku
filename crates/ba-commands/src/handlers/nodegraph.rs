//! Declarative node-graph handlers: nodegraph.inspect and nodegraph.apply.
//!
//! Ports the Milestone-1 behaviour to Rust on top of blender-sys. All parameter
//! validation, target policy, error classification and hints live in Rust; only the
//! mechanical Blender bpy calls (instantiating nodes, setting sockets, wiring
//! links, reading RNA) are executed through the in-process Python bridge.
//!
//! SHIM_TODO(ba_nodegraph_apply_json):
//!   int32_t ba_nodegraph_apply_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_nodegraph_inspect_json):
//!   int32_t ba_nodegraph_inspect_json(const char *payload_json, char **out_json);
//! These two C entry points would replace run_bpy for this module and let the
//! daemon drive node graphs with zero Python-compile overhead.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

/// Node trees a declarative graph can target.
pub(crate) const TARGET_TYPES: [&str; 5] =
    ["material", "world", "node_group", "compositor", "geometry_nodes"];

/// Shared bpy mechanics used by every node-graph-flavoured handler.
///
/// The Python below never decides *what* to do: it only turns a JSON payload
/// (already validated in Rust) into Blender data-block operations and reports
/// live-RNA facts back as JSON, including the valid socket/property lists that
/// make agent-facing error hints possible.
pub(crate) const PY_PRELUDE: &str = r##"
_TREE_TYPE_SUGGESTIONS = ("ShaderNodeTree", "GeometryNodeTree", "CompositorNodeTree", "TextureNodeTree")

_NODE_PROP_SKIP = {
    "rna_type", "location", "location_absolute", "width", "height", "name", "label",
    "warning_propagation", "use_custom_color", "color", "select", "show_options",
    "show_preview", "hide", "mute", "show_texture", "bl_idname", "bl_label",
    "bl_description", "bl_icon", "bl_width_default", "bl_width_min", "bl_width_max",
    "bl_height_default", "bl_height_min", "bl_height_max", "parent", "inputs", "outputs",
    "internal_links", "type", "dimensions", "is_active_output",
}

_SIMPLE_PROP_TYPES = ("BOOLEAN", "INT", "FLOAT", "STRING", "ENUM")


class _BaErr(Exception):
    def __init__(self, kind, message, details):
        Exception.__init__(self, message)
        self.kind = kind
        self.message = message
        self.details = details or {}


def _fail(message, details=None):
    raise _BaErr("validation", message, details or {})


def _invalid_state(message, details=None):
    raise _BaErr("invalid_state", message, details or {})


def _not_found(kind, name, available, hint=""):
    message = "%s '%s' not found" % (kind, name)
    if hint:
        message = message + ". " + hint
    raise _BaErr("not_found", message, {"kind": kind, "name": name, "available": list(available)[:50]})


def _ba_wrap(fn, payload):
    try:
        return fn(payload)
    except _BaErr as exc:
        return {"__ba_error__": {"kind": exc.kind, "message": exc.message, "details": exc.details}}
    except Exception:
        return {"__ba_error__": {"kind": "blender", "message": "Blender rejected the operation", "details": {"traceback": traceback.format_exc()[-4000:]}}}


def _ser(value, digits=5):
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        if math.isnan(value) or math.isinf(value):
            return None
        return round(value, digits)
    if isinstance(value, bpy.types.ID):
        return {"id_type": type(value).__name__, "name": value.name}
    if isinstance(value, dict):
        return {str(k): _ser(v, digits) for k, v in value.items()}
    try:
        items = list(value)
    except TypeError:
        return str(value)
    return [_ser(v, digits) for v in items]


def _names(items):
    return sorted(str(item.name) for item in items)


def _unique_socket_names(sockets):
    seen = []
    for sock in sockets:
        name = str(getattr(sock, "name", "") or "")
        if name and name not in seen:
            seen.append(name)
    return seen


def _suggestions(value, candidates, limit=6):
    return difflib.get_close_matches(value, candidates, n=limit, cutoff=0.55)


def _node_type_candidates():
    prefixes = ("ShaderNode", "GeometryNode", "CompositorNode", "FunctionNode", "TextureNode", "NodeGroup")
    return sorted(n for n in dir(bpy.types) if n.startswith(prefixes))


def _socket_type_candidates():
    return sorted(n for n in dir(bpy.types) if n.startswith("NodeSocket") and n != "NodeSocketVirtual")


def _enable_nodes(datablock, kind="Data-block"):
    if getattr(datablock, "node_tree", None) is None and hasattr(datablock, "use_nodes"):
        datablock.use_nodes = True
    tree = getattr(datablock, "node_tree", None)
    if tree is None:
        _invalid_state("%s '%s' has no node tree" % (kind, datablock.name), {"target": datablock.name})
    return tree


def _coerce_scalar_like(current, value, label):
    if isinstance(current, bool):
        if isinstance(value, bool):
            return value
        if value in (0, 1):
            return bool(value)
        _fail("%s expects a boolean component, got %r" % (label, value))
    if isinstance(current, int):
        if isinstance(value, bool):
            return int(value)
        if isinstance(value, int):
            return value
        if isinstance(value, float) and value.is_integer():
            return int(value)
        _fail("%s expects an integer component, got %r" % (label, value))
    if isinstance(current, float):
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            _fail("%s expects a numeric component, got %r" % (label, value))
        return float(value)
    if isinstance(current, str):
        if not isinstance(value, str):
            _fail("%s expects a string, got %r" % (label, value))
        return value
    return value


def _coerce_value(current, value, label):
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
            _fail("%s expects %d components, got %d" % (label, length, len(values)))
        return [_coerce_scalar_like(current[index], item, label) for index, item in enumerate(values)]
    _fail("%s expects %d numeric components, got %r" % (label, length, value))


def _resolve_socket(sockets, key, node, direction):
    items = list(sockets)
    if isinstance(key, int) and not isinstance(key, bool):
        if 0 <= key < len(items):
            return items[key]
        _fail("Socket index %d out of range on node '%s' (%s)" % (key, node.name, direction),
              {"node": node.name, "direction": direction, "index": key, "count": len(items)})
    text = str(key)
    matches = [sock for sock in items if str(getattr(sock, "name", "")) == text]
    if not matches:
        matches = [sock for sock in items if str(getattr(sock, "identifier", "")) == text]
    if not matches:
        matches = [sock for sock in items if str(getattr(sock, "name", "")).lower() == text.lower()]
    if not matches and text.lstrip("-").isdigit():
        index = int(text)
        if 0 <= index < len(items):
            return items[index]
    if not matches:
        available = _unique_socket_names(items)
        message = ("Socket '%s' not found on node '%s' (%s) %ss; valid %ss: %s"
                   % (text, node.name, node.bl_idname, direction, direction, ", ".join(available) or "<none>"))
        _fail(message, {"node": node.name, "node_type": node.bl_idname, "direction": direction,
                        "socket": text, "available": available})
    enabled = [sock for sock in matches if bool(getattr(sock, "enabled", True))]
    return (enabled or matches)[0]


def _set_input_default(node, key, value):
    sock = _resolve_socket(node.inputs, key, node, "input")
    if not hasattr(sock, "default_value"):
        _fail("Input socket '%s' on node '%s' (%s) has no default_value; connect a link instead"
              % (sock.name, node.name, sock.bl_idname),
              {"node": node.name, "socket": sock.name, "socket_type": sock.bl_idname})
    if isinstance(value, dict) and "index" in value:
        index = int(value["index"])
        current = sock.default_value
        try:
            length = len(current)
        except TypeError:
            _fail("Input socket '%s' on node '%s' is scalar; index is invalid" % (sock.name, node.name),
                  {"node": node.name, "socket": sock.name})
        if not 0 <= index < length:
            _fail("Socket component index %d out of range (0..%d) for '%s' on node '%s'"
                  % (index, length - 1, sock.name, node.name),
                  {"node": node.name, "socket": sock.name, "index": index, "count": length})
        values = list(current)
        values[index] = _coerce_scalar_like(values[index], value.get("value"),
                                            "node '%s' input '%s'[%d]" % (node.name, sock.name, index))
        try:
            sock.default_value = values
        except Exception as exc:
            _fail("Invalid value for input '%s' on node '%s': %s" % (sock.name, node.name, exc),
                  {"node": node.name, "socket": sock.name})
        return
    if isinstance(value, dict) and "value" in value:
        value = value["value"]
    coerced = _coerce_value(sock.default_value, value, "node '%s' input '%s'" % (node.name, sock.name))
    try:
        sock.default_value = coerced
    except Exception as exc:
        _fail("Invalid value for input '%s' on node '%s' (%s): %s"
              % (sock.name, node.name, sock.bl_idname, exc),
              {"node": node.name, "socket": sock.name, "socket_type": sock.bl_idname, "value": value})


def _settable_node_props(node):
    return sorted(prop.identifier for prop in node.bl_rna.properties
                  if prop.identifier not in _NODE_PROP_SKIP
                  and prop.type in _SIMPLE_PROP_TYPES and not prop.is_readonly)


def _coerce_prop_value(node, prop, value):
    label = "node '%s' property '%s'" % (node.name, prop.identifier)
    if prop.type == "BOOLEAN":
        if isinstance(value, bool):
            return value
        if value in (0, 1):
            return bool(value)
        _fail("%s expects a boolean, got %s" % (label, type(value).__name__))
    if prop.type == "INT":
        if isinstance(value, bool):
            return int(value)
        if isinstance(value, int):
            return value
        if isinstance(value, float) and value.is_integer():
            return int(value)
        _fail("%s expects an integer, got %r" % (label, value))
    if prop.type == "FLOAT":
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            _fail("%s expects a number, got %r" % (label, value))
        return float(value)
    if prop.type == "STRING":
        if not isinstance(value, str):
            _fail("%s expects a string, got %r" % (label, value))
        return value
    if prop.type == "ENUM":
        if not isinstance(value, str):
            _fail("%s expects an enum identifier string, got %r" % (label, value))
        allowed = [item.identifier for item in prop.enum_items]
        if allowed and value not in allowed:
            _fail("%s must be one of %r, got %r" % (label, allowed, value),
                  {"node": node.name, "property": prop.identifier, "allowed": allowed,
                   "available": _settable_node_props(node)})
        return value
    _fail("%s is not a supported property type (%s)" % (label, prop.type))


def _apply_node_props(node, props):
    for key, value in props.items():
        prop = node.bl_rna.properties.get(key)
        if prop is None:
            _fail("Node '%s' (%s) has no property '%s'" % (node.name, node.bl_idname, key),
                  {"node": node.name, "property": key, "available": _settable_node_props(node)})
        if prop.is_readonly:
            _fail("Node '%s' property '%s' is read-only" % (node.name, key),
                  {"node": node.name, "property": key})
        coerced = _coerce_prop_value(node, prop, value)
        try:
            setattr(node, key, coerced)
        except Exception as exc:
            _fail("Invalid value for node '%s' property '%s': %s" % (node.name, key, exc),
                  {"node": node.name, "property": key, "value": value,
                   "available": _settable_node_props(node)})


def _new_interface_socket(nt, name, in_out, socket_type):
    try:
        return nt.interface.new_socket(name=name, in_out=in_out, socket_type=socket_type)
    except (TypeError, RuntimeError, ValueError) as exc:
        suggestions = _suggestions(socket_type, _socket_type_candidates())
        message = "Cannot create %s socket '%s' of type '%s': %s" % (in_out, name, socket_type, exc)
        if suggestions:
            message = message + " (did you mean %s?)" % ", ".join(suggestions)
        _fail(message, {"socket": name, "in_out": in_out, "socket_type": socket_type,
                        "suggestions": suggestions, "available_socket_types": _socket_type_candidates()[:200]})


def _find_interface_socket(nt, name, in_out):
    interface = getattr(nt, "interface", None)
    if interface is None:
        return None
    for item in interface.items_tree:
        if (getattr(item, "in_out", None) == in_out and getattr(item, "name", None) == name
                and hasattr(item, "socket_type")):
            return item
    return None


def _set_interface_value(item, attr, value, socket_name):
    if not hasattr(item, attr):
        _fail("Interface socket '%s' (%s) does not support %s"
              % (socket_name, item.socket_type, attr),
              {"socket": socket_name, "socket_type": item.socket_type, "attribute": attr})
    current = getattr(item, attr)
    if isinstance(current, str):
        coerced = value if isinstance(value, str) else str(value)
    else:
        coerced = _coerce_value(current, value, "%s.%s" % (socket_name, attr))
    try:
        setattr(item, attr, coerced)
    except Exception as exc:
        _fail("Invalid %s for interface socket '%s': %s" % (attr, socket_name, exc),
              {"socket": socket_name, "attribute": attr, "value": value})


def _apply_interface_socket(nt, spec):
    if not hasattr(nt, "interface"):
        _fail("Node tree '%s' does not expose a group interface" % nt.name, {"node_tree": nt.name})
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
            _fail("Invalid description for interface socket '%s': %s" % (name, exc), {"socket": name})
    for key, attr in (("default", "default_value"), ("min", "min_value"), ("max", "max_value")):
        if key in spec and spec[key] is not None:
            _set_interface_value(item, attr, spec[key], name)
    return item


def _rebuild_interface(nt, specs):
    if not hasattr(nt, "interface"):
        _fail("Node tree '%s' does not expose a group interface" % nt.name, {"node_tree": nt.name})
    nt.interface.clear()
    for spec in specs:
        _apply_interface_socket(nt, spec)


def _patch_interface(nt, specs):
    for spec in specs:
        _apply_interface_socket(nt, spec)


def _ensure_default_compositor_interface(nt):
    interface = getattr(nt, "interface", None)
    if interface is None:
        return
    if not any(getattr(item, "in_out", None) == "OUTPUT" for item in interface.items_tree):
        _new_interface_socket(nt, "Image", "OUTPUT", "NodeSocketColor")


def _ensure_default_geometry_interface(nt):
    interface = getattr(nt, "interface", None)
    if interface is None:
        return
    items = list(interface.items_tree)
    if not any(getattr(i, "in_out", None) == "INPUT" for i in items):
        _new_interface_socket(nt, "Geometry", "INPUT", "NodeSocketGeometry")
    if not any(getattr(i, "in_out", None) == "OUTPUT" for i in items):
        _new_interface_socket(nt, "Geometry", "OUTPUT", "NodeSocketGeometry")


def _new_node_group(name, tree_type):
    try:
        return bpy.data.node_groups.new(name, tree_type)
    except (TypeError, RuntimeError) as exc:
        suggestions = _suggestions(tree_type, list(_TREE_TYPE_SUGGESTIONS))
        message = "Cannot create node group '%s' of type '%s': %s" % (name, tree_type, exc)
        if suggestions:
            message = message + " (did you mean %s?)" % ", ".join(suggestions)
        _fail(message, {"node_group_type": tree_type,
                        "available": list(_TREE_TYPE_SUGGESTIONS), "suggestions": suggestions})


def _resolve_target(p, create):
    target_type = str(p["target_type"])
    target = p.get("target")
    modifier_name = p.get("modifier")
    node_group_type = p.get("node_group_type")
    if target_type != "geometry_nodes" and modifier_name:
        _fail("params.modifier is only valid with target_type='geometry_nodes'", {"modifier": modifier_name})
    if target_type != "node_group" and node_group_type:
        _fail("params.node_group_type is only valid with target_type='node_group'",
              {"node_group_type": node_group_type})

    if target_type == "material":
        mat = bpy.data.materials.get(target)
        if mat is None:
            if not create:
                _not_found("Material", target, _names(bpy.data.materials),
                           "Use nodegraph.apply to create it.")
            mat = bpy.data.materials.new(target)
        nt = _enable_nodes(mat, "Material")
        return {"target_type": target_type, "target": mat.name, "node_tree": nt, "id": mat}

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
                _not_found("World", "<active scene world>", _names(bpy.data.worlds),
                           "Pass target to select a specific world or create a scene world first.")
        nt = _enable_nodes(world, "World")
        return {"target_type": target_type, "target": world.name, "node_tree": nt, "id": world}

    if target_type == "node_group":
        group = bpy.data.node_groups.get(target)
        if group is None:
            if not create:
                _not_found("Node group", target, _names(bpy.data.node_groups))
            group = _new_node_group(target, str(node_group_type or "ShaderNodeTree"))
        elif node_group_type and str(node_group_type) != group.bl_idname:
            _fail("Node group '%s' exists as %s, not %s"
                  % (group.name, group.bl_idname, node_group_type),
                  {"target": group.name, "node_group_type": group.bl_idname, "requested": node_group_type})
        return {"target_type": target_type, "target": group.name, "node_tree": group, "id": group}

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
                _invalid_state("Node group '%s' is %s, not a compositor tree" % (group.name, group.bl_idname),
                               {"target": group.name, "node_tree_type": group.bl_idname})
            if create:
                scene.compositing_node_group = group
        else:
            group = scene.compositing_node_group
            if group is None:
                if not create:
                    _not_found("Compositor node group", "<scene compositor>", _names(bpy.data.node_groups),
                               "Pass target to create/select a compositor node group.")
                group = _new_node_group("Compositor", "CompositorNodeTree")
                _ensure_default_compositor_interface(group)
                scene.compositing_node_group = group
        return {"target_type": target_type, "target": group.name, "node_tree": group, "id": group}

    if target_type == "geometry_nodes":
        obj = bpy.data.objects.get(target)
        if obj is None:
            _not_found("Object", target, _names(bpy.data.objects))
        if modifier_name:
            mod = obj.modifiers.get(modifier_name)
            if mod is None:
                _not_found("Modifier", modifier_name, [str(m.name) for m in obj.modifiers],
                           "Object '%s' has no such modifier." % obj.name)
            if mod.type != "NODES":
                _invalid_state("Modifier '%s' on '%s' is %s, not NODES" % (mod.name, obj.name, mod.type),
                               {"object": obj.name, "modifier": mod.name, "type": mod.type})
        else:
            node_mods = [m for m in obj.modifiers if m.type == "NODES"]
            if not node_mods:
                _not_found("NODES modifier", obj.name, [str(m.name) for m in obj.modifiers],
                           "Add a Geometry Nodes modifier first (e.g. geonodes.apply).")
            mod = node_mods[0]
        group = mod.node_group
        if group is None:
            if not create:
                _not_found("Node group", mod.name, [],
                           "Modifier '%s' has no node group assigned." % mod.name)
            group = _new_node_group("%s_%s" % (obj.name, mod.name), "GeometryNodeTree")
            mod.node_group = group
            _ensure_default_geometry_interface(group)
        return {"target_type": target_type, "target": obj.name, "node_tree": group, "id": group,
                "object": obj, "modifier": mod}

    _fail("Unsupported target_type '%s'" % target_type, {"target_type": target_type,
          "available": list(_TARGET_TYPES)})


def _requested_node_name(spec, index):
    name = spec.get("name")
    alt = spec.get("id")
    if name and alt and name != alt:
        _fail("nodes[%d] has conflicting 'name' and 'id' values" % index, {"index": index, "name": name, "id": alt})
    resolved = name or alt
    if not isinstance(resolved, str) or not resolved:
        _fail("nodes[%d] requires a non-empty 'name' (or 'id')" % index, {"index": index})
    return resolved


def _create_node(nt, name, type_name):
    try:
        node = nt.nodes.new(type_name)
    except (RuntimeError, TypeError) as exc:
        suggestions = _suggestions(type_name, _node_type_candidates())
        message = "Unknown or incompatible node type '%s' for %s: %s" % (type_name, nt.bl_idname, exc)
        if suggestions:
            message = message + " (did you mean %s?)" % ", ".join(suggestions)
        _fail(message, {"type": type_name, "node_tree_type": nt.bl_idname,
                        "suggestions": suggestions, "available": _node_type_candidates()[:200]})
    node.name = name
    if node.name != name:
        _fail("Could not create node named '%s' (Blender chose '%s')" % (name, node.name),
              {"requested": name, "actual": node.name})
    return node


def _apply_node_spec(nt, spec, name, created, updated):
    node = nt.nodes.get(name)
    type_name = spec.get("type")
    if node is None:
        if not type_name:
            _fail("Node '%s' does not exist; 'type' is required to create it" % name, {"node": name})
        node = _create_node(nt, name, str(type_name))
        created.append(name)
    else:
        if type_name and str(type_name) != node.bl_idname:
            _fail("Node '%s' already exists as %s, not %s" % (name, node.bl_idname, type_name),
                  {"node": name, "existing_type": node.bl_idname, "requested_type": type_name})
        updated.append(name)
    if "label" in spec:
        node.label = str(spec["label"])
    if "location" in spec:
        loc = spec["location"]
        if not isinstance(loc, (list, tuple)) or len(loc) != 2:
            _fail("Node '%s' location must be [x, y]" % name, {"node": name, "location": loc})
        node.location = (float(loc[0]), float(loc[1]))
    if "mute" in spec:
        node.mute = bool(spec["mute"])
    props = spec.get("props") or {}
    if props:
        _apply_node_props(node, props)
    inputs = spec.get("inputs") or {}
    for key, value in inputs.items():
        _set_input_default(node, key, value)
    return node


def _split_endpoint(text, nt):
    node_names = [str(node.name) for node in nt.nodes]
    prefixes = [name for name in node_names if text.startswith(name + ".")]
    if prefixes:
        node_name = max(prefixes, key=len)
        return node_name, text[len(node_name) + 1:]
    if "." in text:
        node_name, socket = text.rsplit(".", 1)
        return node_name, socket
    _fail("Link endpoint '%s' must be 'Node.Socket', [node, socket], or an explicit dict" % text,
          {"endpoint": text, "available_nodes": node_names})


def _parse_endpoint(endpoint, nt):
    if isinstance(endpoint, str):
        return _split_endpoint(endpoint, nt)
    if isinstance(endpoint, (list, tuple)) and len(endpoint) == 2:
        return str(endpoint[0]), endpoint[1]
    if isinstance(endpoint, dict) and "node" in endpoint and "socket" in endpoint:
        return str(endpoint["node"]), endpoint["socket"]
    _fail("Link endpoint must be a 'Node.Socket' string, [node, socket] pair, or {node, socket} dict",
          {"endpoint": endpoint})


def _link_endpoint(link, side):
    if side in link:
        return link[side]
    node_key = side + "_node"
    socket_key = side + "_socket"
    if node_key in link and socket_key in link:
        return (link[node_key], link[socket_key])
    _fail("Each link requires '%s' or '%s' + '%s'" % (side, node_key, socket_key),
          {"link": link, "missing": side})


def _resolve_endpoint(endpoint, nt, side):
    node_name, socket_key = _parse_endpoint(endpoint, nt)
    node = nt.nodes.get(node_name)
    if node is None:
        _fail("Link references unknown node '%s'" % node_name,
              {"node": node_name, "available": [str(n.name) for n in nt.nodes]})
    sockets = node.outputs if side == "from" else node.inputs
    direction = "output" if side == "from" else "input"
    return _resolve_socket(sockets, socket_key, node, direction)


def _apply_links(nt, links):
    applied = 0
    for index, link in enumerate(links):
        if not isinstance(link, dict):
            _fail("links[%d] must be an object" % index, {"index": index})
        from_ep = _link_endpoint(link, "from")
        to_ep = _link_endpoint(link, "to")
        try:
            out_sock = _resolve_endpoint(from_ep, nt, "from")
            in_sock = _resolve_endpoint(to_ep, nt, "to")
            nt.links.new(out_sock, in_sock)
        except _BaErr:
            raise
        except (RuntimeError, TypeError) as exc:
            _fail("links[%d] could not be created: %s" % (index, exc), {"index": index, "link": link})
        applied += 1
    return applied


def _node_props(node):
    props = {}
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
        if isinstance(value, (bool, int, float, str)):
            props[identifier] = _ser(value)
    return props


def _socket_payloads(sockets):
    payloads = []
    for sock in sockets:
        if getattr(sock, "bl_idname", "") == "NodeSocketVirtual":
            continue
        if getattr(sock, "identifier", "") == "__extend__":
            continue
        payload = {"name": sock.name, "identifier": sock.identifier, "type": sock.bl_idname,
                   "linked": bool(sock.is_linked), "enabled": bool(getattr(sock, "enabled", True))}
        if bool(getattr(sock, "is_multi_input", False)):
            payload["is_multi_input"] = True
        if hasattr(sock, "default_value"):
            try:
                payload["default_value"] = _ser(sock.default_value)
            except Exception:
                pass
        payloads.append(payload)
    return payloads


def _interface_payloads(nt):
    interface = getattr(nt, "interface", None)
    if interface is None:
        return []
    payloads = []
    for item in interface.items_tree:
        if not hasattr(item, "in_out"):
            continue
        payload = {"name": item.name, "identifier": item.identifier, "in_out": item.in_out,
                   "socket_type": getattr(item, "socket_type", "")}
        for attr in ("default_value", "min_value", "max_value"):
            if hasattr(item, attr):
                try:
                    payload[attr] = _ser(getattr(item, attr))
                except Exception:
                    pass
        description = getattr(item, "description", "")
        if description:
            payload["description"] = description
        payloads.append(payload)
    return payloads


def _link_payloads(nt):
    payloads = []
    for link in nt.links:
        if link.from_node is None or link.to_node is None:
            continue
        payloads.append({"from_node": link.from_node.name, "from_socket": link.from_socket.name,
                         "from_identifier": link.from_socket.identifier,
                         "to_node": link.to_node.name, "to_socket": link.to_socket.name,
                         "to_identifier": link.to_socket.identifier})
    return payloads


def _graph_payload(meta):
    nt = meta["node_tree"]
    payload = {
        "target_type": meta["target_type"], "target": meta["target"],
        "node_tree": nt.name, "node_tree_type": nt.bl_idname,
        "nodes": [{"name": node.name, "type": node.bl_idname, "label": node.label,
                   "location": _ser(node.location), "mute": bool(node.mute),
                   "props": _node_props(node), "inputs": _socket_payloads(node.inputs),
                   "outputs": _socket_payloads(node.outputs)} for node in nt.nodes],
        "links": _link_payloads(nt), "interface": _interface_payloads(nt),
        "node_count": len(nt.nodes), "link_count": len(nt.links),
    }
    if meta.get("object") is not None:
        payload["object"] = meta["object"].name
    if meta.get("modifier") is not None:
        payload["modifier"] = meta["modifier"].name
    return payload
"##;

const APPLY_MAIN: &str = r##"
def _main(p):
    meta = _resolve_target(p, True)
    nt = meta["node_tree"]
    mode = p.get("mode") or "replace"
    node_specs = p.get("nodes") or []
    requested = []
    seen = set()
    for index, spec in enumerate(node_specs):
        name = _requested_node_name(spec, index)
        if name in seen:
            _fail("Duplicate node name '%s' in nodes[]" % name, {"node": name, "index": index})
        seen.add(name)
        requested.append(name)
    interface = p.get("interface")
    removed = 0
    if mode == "replace":
        removed = len(nt.nodes)
        if interface is not None:
            _rebuild_interface(nt, interface)
        nt.nodes.clear()
    elif interface is not None:
        _patch_interface(nt, interface)
    created = []
    updated = []
    for spec, name in zip(node_specs, requested):
        _apply_node_spec(nt, spec, name, created, updated)
    _apply_links(nt, p.get("links") or [])
    result = _graph_payload(meta)
    result.update({"mode": mode, "created_nodes": created, "updated_nodes": updated,
                   "removed_nodes": removed})
    return result
"##;

const INSPECT_MAIN: &str = r##"
def _main(p):
    return _graph_payload(_resolve_target(p, False))
"##;

// ---------------------------------------------------------------------------
// Rust-side validation and error plumbing
// ---------------------------------------------------------------------------

pub(crate) fn validation(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message)
}

pub(crate) fn invalid_state(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::InvalidState, message)
}

pub(crate) fn not_found(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::NotFound, message)
}

/// JSON literal embedded into generated Python (also a valid Python literal).
pub(crate) fn py_literal(value: &Value) -> String {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    serde_json::to_string(&json).unwrap_or_else(|_| "\"null\"".to_string())
}

fn shim_error(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::BlenderError, message)
        .with_hint("Check that the session is initialized and retry; run session.ping if unsure.")
}

fn python_error(error: &Value) -> CommandError {
    let kind = error.get("kind").and_then(Value::as_str).unwrap_or("blender");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Node graph operation failed");
    let details = error.get("details").cloned().unwrap_or_else(|| json!({}));
    let code = match kind {
        "not_found" => ErrorCode::NotFound,
        "invalid_state" => ErrorCode::InvalidState,
        "validation" => ErrorCode::ValidationError,
        _ => ErrorCode::BlenderError,
    };
    let hint = if let Some(kind) = details.get("kind").and_then(Value::as_str) {
        format!(
            "Use nodegraph.inspect with target_type and a valid {kind} name (see details.available)."
        )
    } else if let Some(available) = details.get("available").and_then(Value::as_array) {
        let direction = details
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("value");
        let names: Vec<String> = available
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        format!(
            "Re-run nodegraph.inspect to list the live {direction}s. Supported here: {}",
            names.join(", ")
        )
    } else if let Some(suggestions) = details.get("suggestions").and_then(Value::as_array) {
        let names: Vec<String> = suggestions
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        format!("Did you mean one of: {}?", names.join(", "))
    } else if details.get("traceback").is_some() {
        "This is a Blender-side rejection; inspect the graph state and retry with valid parameters."
            .to_string()
    } else {
        "Re-run nodegraph.inspect and use the reported node/socket names.".to_string()
    };
    CommandError::new(code, message).with_hint(hint).with_details(details)
}

/// Run a generated bpy adapter. body must define fn _main(payload) -> JSON.
pub(crate) fn run_bpy(
    engine: &BlenderEngine,
    payload: &Value,
    body: &str,
) -> Result<Value, CommandError> {
    let mut code = String::with_capacity(PY_PRELUDE.len() + body.len() + 1024);
    code.push_str("import bpy, json, math, difflib, traceback\n");
    code.push_str("_P = json.loads(");
    code.push_str(&py_literal(payload));
    code.push_str(")\n");
    code.push_str(PY_PRELUDE);
    code.push_str(body);
    code.push_str("\nresult = _ba_wrap(_main, _P)\n");
    let raw = engine
        .python_exec(&code)
        .map_err(|e| shim_error(format!("Blender python bridge failed: {}", e.message)))?;
    let envelope: Value = serde_json::from_str(&raw).map_err(|e| {
        shim_error(format!("Blender python bridge returned invalid JSON: {e}"))
    })?;
    if envelope.get("ok").and_then(Value::as_bool) != Some(true) {
        let traceback = envelope
            .get("traceback")
            .and_then(Value::as_str)
            .unwrap_or("unknown python failure");
        return Err(shim_error(format!(
            "Blender python bridge failed: {}",
            traceback.lines().last().unwrap_or(traceback)
        ))
        .with_details(json!({"traceback": traceback})));
    }
    let result = envelope.get("result").cloned().unwrap_or(Value::Null);
    if let Some(error) = result.get("__ba_error__") {
        return Err(python_error(error));
    }
    Ok(result)
}

pub(crate) fn param_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(validation(format!("params.{key} must be a string"))
            .with_hint(format!("Provide {key} as a JSON string."))),
    }
}

pub(crate) fn required_param_str<'a>(
    params: &'a Value,
    key: &str,
) -> Result<&'a str, CommandError> {
    let value = param_str(params, key)?.unwrap_or("");
    if value.is_empty() {
        return Err(validation(format!("params.{key} is required"))
            .with_hint(format!("Pass a non-empty '{key}' string.")));
    }
    Ok(value)
}

pub(crate) fn param_bool(
    params: &Value,
    key: &str,
    default: bool,
) -> Result<bool, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(validation(format!("params.{key} must be a boolean"))
            .with_hint(format!("Use true or false for {key}."))),
    }
}

pub(crate) fn param_f64(params: &Value, key: &str) -> Result<Option<f64>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(_) => Err(validation(format!("params.{key} must be a number"))
            .with_hint(format!("Provide {key} as a JSON number."))),
    }
}

pub(crate) fn param_i64(params: &Value, key: &str) -> Result<Option<i64>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_i64().map(Some).ok_or_else(|| {
            validation(format!("params.{key} must be an integer"))
                .with_hint(format!("Provide whole-number {key}."))
        }),
        Some(_) => Err(validation(format!("params.{key} must be an integer"))
            .with_hint(format!("Provide whole-number {key}."))),
    }
}

pub(crate) fn param_object<'a>(
    params: &'a Value,
    key: &str,
) -> Result<Option<&'a Value>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v)),
        Some(_) => Err(validation(format!("params.{key} must be an object"))
            .with_hint(format!("Pass {key} as a JSON object keyed by socket name."))),
    }
}

pub(crate) fn param_array<'a>(
    params: &'a Value,
    key: &str,
) -> Result<Option<&'a Vec<Value>>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items)),
        Some(_) => Err(validation(format!("params.{key} must be an array"))
            .with_hint(format!("Pass {key} as a JSON array."))),
    }
}

fn validate_endpoint(value: &Value, field: &str, index: usize) -> Result<(), CommandError> {
    let ok = match value {
        Value::String(s) => !s.is_empty() && s.contains('.'),
        Value::Array(items) => items.len() == 2,
        Value::Object(map) => map.get("node").is_some() && map.get("socket").is_some(),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(validation(format!(
            "links[{index}].{field} must be 'Node.Socket', [node, socket], or {{node, socket}}"
        ))
        .with_hint("Run nodegraph.inspect first to see node and socket names."))
    }
}

pub(crate) fn validate_link(link: &Value, index: usize) -> Result<(), CommandError> {
    let map = link.as_object().ok_or_else(|| {
        validation(format!("links[{index}] must be an object"))
            .with_hint("Each link is {from, to} or {from_node, from_socket, to_node, to_socket}.")
    })?;
    for side in ["from", "to"] {
        if let Some(endpoint) = map.get(side) {
            validate_endpoint(endpoint, side, index)?;
        } else {
            let node = map.get(format!("{side}_node").as_str());
            let socket = map.get(format!("{side}_socket").as_str());
            if node.and_then(Value::as_str).is_none_or(str::is_empty) || socket.is_none() {
                return Err(validation(format!(
                    "links[{index}] needs '{side}' or '{side}_node' + '{side}_socket'"
                ))
                .with_hint("Provide both endpoint node and socket names."));
            }
        }
    }
    Ok(())
}

fn validate_interface_spec(spec: &Value, index: usize) -> Result<(), CommandError> {
    let map = spec.as_object().ok_or_else(|| {
        validation(format!("interface[{index}] must be an object"))
            .with_hint("Each interface item is {name, in_out, socket_type, ...}.")
    })?;
    let name = map.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return Err(validation(format!("interface[{index}].name must be a non-empty string"))
            .with_hint("Name every group input/output socket so agents can address it."));
    }
    let in_out = map.get("in_out").and_then(Value::as_str).unwrap_or("");
    if in_out != "INPUT" && in_out != "OUTPUT" {
        return Err(validation(format!(
            "interface[{index}].in_out must be INPUT or OUTPUT"
        ))
        .with_hint("Use in_out='INPUT' for group inputs and 'OUTPUT' for group outputs."));
    }
    let socket_type = map.get("socket_type").and_then(Value::as_str).unwrap_or("");
    if socket_type.is_empty() {
        return Err(validation(format!(
            "interface[{index}].socket_type must be a non-empty string"
        ))
        .with_hint("Use a Blender socket type such as NodeSocketFloat or NodeSocketGeometry."));
    }
    Ok(())
}

pub(crate) fn validate_node_spec(spec: &Value, index: usize) -> Result<String, CommandError> {
    let map = spec.as_object().ok_or_else(|| {
        validation(format!("nodes[{index}] must be an object"))
            .with_hint("Each node is {name, type, label?, location?, props?, inputs?}.")
    })?;
    let name = map.get("name").and_then(Value::as_str);
    let alt = map.get("id").and_then(Value::as_str);
    if let (Some(a), Some(b)) = (name, alt) {
        if a != b {
            return Err(validation(format!(
                "nodes[{index}] has conflicting 'name' and 'id' values"
            ))
            .with_hint("Use one identifier per node."));
        }
    }
    let resolved = name.or(alt).unwrap_or("");
    if resolved.is_empty() {
        return Err(validation(format!(
            "nodes[{index}] requires a non-empty 'name' (or 'id')"
        ))
        .with_hint("Name every node so links can address it."));
    }
    if let Some(t) = map.get("type") {
        if t.as_str().is_none_or(str::is_empty) {
            return Err(validation(format!(
                "nodes[{index}].type must be a non-empty string"
            ))
            .with_hint("Use a Blender node bl_idname such as ShaderNodeBsdfPrincipled."));
        }
    }
    if let Some(loc) = map.get("location") {
        let ok = loc
            .as_array()
            .is_some_and(|a| a.len() == 2 && a.iter().all(Value::is_number));
        if !ok {
            return Err(validation(format!(
                "nodes[{index}].location must be [x, y]"
            ))
            .with_hint("Node locations are two numbers."));
        }
    }
    if let Some(props) = map.get("props") {
        if !props.is_object() {
            return Err(validation(format!("nodes[{index}].props must be an object"))
                .with_hint("Pass RNA properties keyed by identifier."));
        }
    }
    if let Some(inputs) = map.get("inputs") {
        if !inputs.is_object() {
            return Err(validation(format!("nodes[{index}].inputs must be an object"))
                .with_hint("Pass socket defaults keyed by socket name or index."));
        }
    }
    Ok(resolved.to_string())
}

/// Validate every declarative graph field before touching Blender.
pub(crate) fn validate_graph_request(
    params: &Value,
    _create: bool,
) -> Result<(), CommandError> {
    let map = params.as_object().ok_or_else(|| {
        validation("Parameters must be a JSON object")
            .with_hint("Pass an object with target_type and optional nodes/links.")
    })?;
    let target_type = map
        .get("target_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !TARGET_TYPES.contains(&target_type) {
        return Err(validation(format!(
            "target_type must be one of {}",
            TARGET_TYPES.join(", ")
        ))
        .with_hint("Choose material, world, node_group, compositor, or geometry_nodes."));
    }
    let target_required = matches!(target_type, "material" | "node_group" | "geometry_nodes");
    match map.get("target") {
        Some(Value::String(s)) if !s.is_empty() => {}
        Some(Value::String(_)) => {
            return Err(validation("params.target must not be empty")
                .with_hint("Pass the exact data-block or object name."));
        }
        Some(Value::Null) | None => {
            if target_required {
                return Err(validation(format!(
                    "target is required for target_type='{target_type}'"
                ))
                .with_hint("Pass the exact data-block or object name."));
            }
        }
        Some(_) => {
            return Err(validation("params.target must be a string")
                .with_hint("Pass the exact data-block or object name."));
        }
    }
    let modifier = map.get("modifier").and_then(Value::as_str);
    if target_type != "geometry_nodes" && modifier.is_some() {
        return Err(validation(
            "params.modifier is only valid with target_type='geometry_nodes'",
        )
        .with_hint("Drop modifier or target the object's NODES modifier via geometry_nodes."));
    }
    let node_group_type = map.get("node_group_type").and_then(Value::as_str);
    if target_type != "node_group" && node_group_type.is_some() {
        return Err(validation(
            "params.node_group_type is only valid with target_type='node_group'",
        )
        .with_hint("Drop node_group_type for other targets."));
    }
    if let Some(mode) = map.get("mode") {
        let mode = mode.as_str().unwrap_or("");
        if mode != "replace" && mode != "patch" {
            return Err(validation("mode must be 'replace' or 'patch'")
                .with_hint("replace rebuilds the graph; patch updates named nodes in place."));
        }
    }
    if map.contains_key("interface") && matches!(target_type, "material" | "world") {
        return Err(validation(
            "params.interface is only supported for node_group, geometry_nodes, and compositor targets",
        )
        .with_hint("Material/world node trees have no group interface; drop interface."));
    }
    if let Some(nodes) = map.get("nodes") {
        let items = nodes.as_array().ok_or_else(|| {
            validation("params.nodes must be an array")
                .with_hint("Pass an ordered array of node specs.")
        })?;
        let mut seen = std::collections::BTreeSet::new();
        for (index, spec) in items.iter().enumerate() {
            let name = validate_node_spec(spec, index)?;
            if !seen.insert(name.clone()) {
                return Err(validation(format!("Duplicate node name '{name}' in nodes[]"))
                    .with_hint("Every node name in one apply call must be unique."));
            }
        }
    }
    if let Some(links) = map.get("links") {
        let items = links.as_array().ok_or_else(|| {
            validation("params.links must be an array")
                .with_hint("Pass an ordered array of link specs.")
        })?;
        for (index, link) in items.iter().enumerate() {
            validate_link(link, index)?;
        }
    }
    if let Some(interface) = map.get("interface") {
        let items = interface.as_array().ok_or_else(|| {
            validation("params.interface must be an array")
                .with_hint("Pass interface socket specs.")
        })?;
        let mut seen = std::collections::BTreeSet::new();
        for (index, spec) in items.iter().enumerate() {
            validate_interface_spec(spec, index)?;
            let key = format!(
                "{}:{}",
                spec.get("in_out").and_then(Value::as_str).unwrap_or(""),
                spec.get("name").and_then(Value::as_str).unwrap_or("")
            );
            if !seen.insert(key) {
                return Err(validation(format!(
                    "interface contains duplicate socket '{}'",
                    spec.get("name").and_then(Value::as_str).unwrap_or("")
                ))
                .with_hint("Each (in_out, name) pair must be unique."));
            }
        }
    }
    Ok(())
}

pub fn handle_inspect(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    validate_graph_request(params, false)?;
    let mut payload = params.clone();
    if let Some(map) = payload.as_object_mut() {
        map.insert("create".to_string(), Value::Bool(false));
        map.remove("nodes");
        map.remove("links");
        map.remove("interface");
    }
    run_bpy(ctx.engine, &payload, INSPECT_MAIN)
}

pub fn handle_apply(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    validate_graph_request(params, true)?;
    let mut payload = params.clone();
    if let Some(map) = payload.as_object_mut() {
        map.insert("create".to_string(), Value::Bool(true));
    }
    run_bpy(ctx.engine, &payload, APPLY_MAIN)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("nodegraph.inspect", handle_inspect);
    reg.register("nodegraph.apply", handle_apply);
}
