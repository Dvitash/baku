//! Geometry Nodes handlers: geonodes.apply and geonodes.inspect.
//!
//! These reuse the node-graph bridge helpers from nodegraph.rs. Rust validates the
//! declarative request (modes, socket declarations, ranges, node/link/input shapes)
//! and Blender 5.3's interface-socket + modifier.properties.inputs API is driven by
//! a thin generated adapter.
//!
//! SHIM_TODO(ba_geonodes_apply_json):
//!   int32_t ba_geonodes_apply_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_geonodes_inspect_json):
//!   int32_t ba_geonodes_inspect_json(const char *payload_json, char **out_json);

use super::nodegraph::{
    param_array, param_bool, param_object, param_str, required_param_str, run_bpy,
    validate_link, validate_node_spec, validation,
};
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::CommandError;
use serde_json::Value;

const GN_HELPERS: &str = r##"
_GROUP_IO_TYPES = ("NodeGroupInput", "NodeGroupOutput")

_SOCKET_TYPE_SUGGESTIONS = [
    "NodeSocketGeometry", "NodeSocketFloat", "NodeSocketInt", "NodeSocketBool", "NodeSocketVector",
    "NodeSocketColor", "NodeSocketString", "NodeSocketRotation", "NodeSocketMatrix", "NodeSocketMenu",
    "NodeSocketObject", "NodeSocketMaterial", "NodeSocketCollection", "NodeSocketTexture",
    "NodeSocketImage", "NodeSocketScene", "NodeSocketText", "NodeSocketFont",
]

_ID_COLLECTIONS = {
    "NodeSocketObject": "objects", "NodeSocketMaterial": "materials",
    "NodeSocketCollection": "collections", "NodeSocketTexture": "textures",
    "NodeSocketImage": "images", "NodeSocketScene": "scenes", "NodeSocketText": "texts",
    "NodeSocketFont": "fonts",
}

_GN_BASE_NODE_PROPS = {
    "name", "label", "location", "location_absolute", "width", "height", "color", "select",
    "show_options", "show_preview", "hide", "mute", "show_texture", "use_custom_color",
    "warning_propagation", "bl_idname", "bl_label", "bl_description", "bl_icon",
    "bl_width_default", "bl_width_min", "bl_width_max", "bl_height_default", "bl_height_min",
    "bl_height_max", "parent", "rna_type", "type", "inputs", "outputs", "internal_links",
    "dimensions", "is_active_output",
}


def _gn_suggest(value, options, limit=8):
    close = difflib.get_close_matches(value, options, n=limit, cutoff=0.25)
    if close:
        return close
    return options[:limit]


def _gn_available_node_types():
    cached = getattr(_gn_available_node_types, "_cache", None)
    if cached is not None:
        return cached
    names = []
    for attr in dir(bpy.types):
        if not attr.startswith(("GeometryNode", "FunctionNode", "ShaderNode", "CompositorNode", "NodeGroup")):
            continue
        typ = getattr(bpy.types, attr, None)
        try:
            if isinstance(typ, type) and issubclass(typ, bpy.types.Node):
                names.append(attr)
        except TypeError:
            continue
    cache = sorted(set(names))
    _gn_available_node_types._cache = cache
    return cache


def _gn_unique_node_name(nt, base):
    candidate = base
    idx = 1
    while nt.nodes.get(candidate) is not None:
        candidate = "%s.%03d" % (base, idx)
        idx += 1
    return candidate


def _interface_sockets(nt, direction=None):
    out = []
    for item in nt.interface.items_tree:
        if getattr(item, "item_type", "SOCKET") != "SOCKET":
            continue
        if direction is not None and item.in_out != direction:
            continue
        out.append(item)
    return out


def _default_socket_type(name):
    if name.strip().lower() in {"geometry", "mesh", "instances", "points", "curve", "volume", "grease pencil"}:
        return "NodeSocketGeometry"
    return "NodeSocketFloat"


def _gn_parse_endpoint(link, side):
    if side in link:
        endpoint = link[side]
        if isinstance(endpoint, str):
            if "." not in endpoint:
                _fail("Link '%s' must be 'NodeName.SocketName' or a [node, socket] pair" % side,
                      {"link": link, "value": endpoint})
            node_ref, socket_ref = endpoint.rsplit(".", 1)
            return node_ref, socket_ref
        if isinstance(endpoint, (list, tuple)) and len(endpoint) == 2:
            return endpoint[0], endpoint[1]
        _fail("Link '%s' must be a string or a 2-item array" % side, {"link": link})
    node_ref = link.get(side + "_node")
    socket_ref = link.get(side + "_socket")
    if node_ref is None or socket_ref is None:
        _fail("Link needs either '%s' or '%s_node' + '%s_socket'" % (side, side, side), {"link": link})
    return node_ref, socket_ref


def _gn_resolve_node(nt, ref, aliases):
    if not isinstance(ref, str):
        _fail("Node references must be strings", {"reference": ref})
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
    _fail("Node '%s' not found in node group '%s'" % (ref, nt.name),
          {"node_group": nt.name, "node": ref, "available": [n.name for n in nt.nodes]})


def _gn_resolve_socket(node, key, role):
    sockets = node.inputs if role == "input" else node.outputs
    if isinstance(key, int) and not isinstance(key, bool):
        try:
            return sockets[key]
        except IndexError:
            _fail("Node '%s' has no %s socket at index %d" % (node.name, role, key),
                  {"node": node.name, "role": role, "count": len(sockets)})
    if not isinstance(key, str):
        _fail("Socket references must be a name or integer index",
              {"node": node.name, "role": role, "socket": key})
    for sock in sockets:
        if sock.name == key:
            return sock
    for sock in sockets:
        if getattr(sock, "identifier", None) == key:
            return sock
    for sock in sockets:
        if sock.name.lower() == key.lower():
            return sock
    _fail("Node '%s' has no %s socket '%s'" % (node.name, role, key),
          {"node": node.name, "node_type": node.bl_idname, "role": role, "socket": key,
           "direction": role, "available": [s.name for s in sockets],
           "identifiers": [getattr(s, "identifier", "") for s in sockets]})


def _gn_coerce_sequence(value, length, where):
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if length == 4:
            return [float(value), float(value), float(value), 1.0]
        return [float(value)] * length
    if not isinstance(value, (list, tuple)) or len(value) != length:
        _fail("%s expects %d numeric values" % (where, length), {"value": value, "expected_length": length})
    try:
        return [float(v) for v in value]
    except (TypeError, ValueError):
        _fail("%s expects %d numeric values" % (where, length), {"value": value})


def _gn_resolve_id_value(socket_type, value, where):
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
        _not_found(socket_type, value, [d.name for d in collection], where + ":")
    return datablock


def _gn_coerce_value(socket_type, value, where):
    if socket_type == "NodeSocketGeometry":
        _fail("%s: geometry sockets cannot hold default values" % where, {"socket_type": socket_type})
    if value is None:
        return None
    if socket_type == "NodeSocketFloat":
        try:
            return float(value)
        except (TypeError, ValueError):
            _fail("%s expects a number" % where, {"value": value})
    if socket_type == "NodeSocketInt":
        try:
            return int(value)
        except (TypeError, ValueError):
            _fail("%s expects an integer" % where, {"value": value})
    if socket_type == "NodeSocketBool":
        if isinstance(value, bool):
            return value
        if isinstance(value, (int, float)) and value in (0, 1):
            return bool(value)
        _fail("%s expects a boolean" % where, {"value": value})
    if socket_type in {"NodeSocketString", "NodeSocketMenu"}:
        return str(value)
    if socket_type in {"NodeSocketVector", "NodeSocketColor"}:
        return _gn_coerce_sequence(value, 3 if socket_type == "NodeSocketVector" else 4, where)
    if socket_type == "NodeSocketRotation":
        return _gn_coerce_sequence(value, 4, where)
    if socket_type == "NodeSocketMatrix":
        return _gn_coerce_sequence(value, 16, where)
    if socket_type in _ID_COLLECTIONS:
        return _gn_resolve_id_value(socket_type, value, where)
    return value


def _set_interface_attr(item, attr, value, where):
    if not hasattr(item, attr):
        _fail("%s: socket type %s does not support '%s'" % (where, item.socket_type, attr),
              {"socket_type": item.socket_type, "attribute": attr})
    try:
        setattr(item, attr, value)
    except (TypeError, ValueError) as exc:
        _fail("%s: invalid %s value %r: %s" % (where, attr, value, exc),
              {"socket_type": item.socket_type, "attribute": attr})


def _coerce_limit(item, value):
    if item.socket_type == "NodeSocketInt":
        return int(value)
    return float(value)


def _check_interface_range(item, value, where):
    if value is None or isinstance(value, (list, tuple, str, bool)):
        return
    try:
        if hasattr(item, "min_value") and float(value) < float(item.min_value):
            _fail("%s is below the socket minimum %s" % (where, item.min_value),
                  {"value": value, "min": item.min_value})
        if hasattr(item, "max_value") and float(value) > float(item.max_value):
            _fail("%s is above the socket maximum %s" % (where, item.max_value),
                  {"value": value, "max": item.max_value})
    except (TypeError, ValueError):
        return


def _apply_interface_definition(item, spec, where):
    if "description" in spec:
        item.description = str(spec["description"])
    if "subtype" in spec and spec["subtype"] is not None:
        _set_interface_attr(item, "subtype", str(spec["subtype"]), where)
    if "min" in spec:
        _set_interface_attr(item, "min_value", _coerce_limit(item, spec["min"]), where)
    if "max" in spec:
        _set_interface_attr(item, "max_value", _coerce_limit(item, spec["max"]), where)
    if "default" in spec:
        coerced = _gn_coerce_value(item.socket_type, spec["default"], where + ".default")
        _check_interface_range(item, coerced, where + ".default")
        _set_interface_attr(item, "default_value", coerced, where)


def _sync_interface(nt, specs, direction, mode):
    created = []
    where_side = "interface_inputs" if direction == "INPUT" else "interface_outputs"
    seen = set()
    for idx, spec in enumerate(specs):
        if not isinstance(spec, dict):
            _fail("%s[%d] must be an object" % (where_side, idx), {"value": spec})
        name = spec.get("name")
        if not isinstance(name, str) or not name:
            _fail("%s[%d].name must be a non-empty string" % (where_side, idx), {"value": spec})
        if name in seen:
            _fail("%s contains duplicate socket name '%s'" % (where_side, name), {"name": name})
        seen.add(name)
    for idx, spec in enumerate(specs):
        name = spec["name"]
        socket_type = spec.get("socket_type") or _default_socket_type(name)
        where = "%s[%d] (%s)" % (where_side, idx, name)
        item = next((it for it in _interface_sockets(nt, direction) if it.name == name), None)
        if item is not None and item.socket_type != socket_type:
            nt.interface.remove(item)
            item = None
        if item is None:
            try:
                item = nt.interface.new_socket(name=name, in_out=direction, socket_type=socket_type)
                created.append((item, spec))
            except (RuntimeError, TypeError, ValueError) as exc:
                _fail("%s: cannot create socket type '%s': %s" % (where, socket_type, exc),
                      {"socket_type": socket_type, "available_socket_types": _SOCKET_TYPE_SUGGESTIONS})
        _apply_interface_definition(item, spec, where)
    if mode == "replace":
        for item in list(_interface_sockets(nt, direction)):
            if item.name not in seen:
                nt.interface.remove(item)
    return created


def _ensure_geometry_io(nt):
    inputs = _interface_sockets(nt, "INPUT")
    if not any(item.socket_type == "NodeSocketGeometry" for item in inputs):
        nt.interface.new_socket(name="Geometry", in_out="INPUT", socket_type="NodeSocketGeometry")
    outputs = _interface_sockets(nt, "OUTPUT")
    if not any(item.socket_type == "NodeSocketGeometry" for item in outputs):
        nt.interface.new_socket(name="Geometry", in_out="OUTPUT", socket_type="NodeSocketGeometry")


def _ensure_group_nodes(nt):
    for node_type, name in (("NodeGroupInput", "Group Input"), ("NodeGroupOutput", "Group Output")):
        if not any(node.bl_idname == node_type for node in nt.nodes):
            node = nt.nodes.new(node_type)
            if nt.nodes.get(name) is None:
                node.name = name


def _node_prop_identifiers(node):
    return [p.identifier for p in node.bl_rna.properties
            if p.identifier not in _GN_BASE_NODE_PROPS and not p.is_readonly]


def _gn_set_node_props(node, props):
    for key, value in props.items():
        prop = node.bl_rna.properties.get(key)
        if prop is None:
            _fail("Node '%s' (%s) has no property '%s'" % (node.name, node.bl_idname, key),
                  {"node": node.name, "node_type": node.bl_idname, "property": key,
                   "available": _node_prop_identifiers(node)})
        if prop.is_readonly:
            _fail("Node property '%s' on '%s' is read-only" % (key, node.name),
                  {"node": node.name, "property": key})
        try:
            if prop.type == "ENUM":
                if not isinstance(value, str):
                    raise TypeError("enum properties expect a string identifier")
                valid = [item.identifier for item in prop.enum_items]
                if valid and value not in valid:
                    raise TypeError("value %r is not one of %r" % (value, valid))
                setattr(node, key, value)
            elif prop.type in ("FLOAT", "INT") and prop.is_array:
                seq = _gn_coerce_sequence(value, prop.array_length or 3, "props.%s" % key)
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
                    collection_name = {"Object": "objects", "Material": "materials",
                                       "Collection": "collections", "Texture": "textures",
                                       "Image": "images"}.get(prop.fixed_type.identifier)
                    collection = getattr(bpy.data, collection_name, None) if collection_name else None
                    if collection is not None:
                        resolved = collection.get(value)
                        if resolved is None:
                            raise ValueError("%s '%s' not found" % (prop.fixed_type.identifier, value))
                setattr(node, key, resolved)
            else:
                setattr(node, key, value)
        except (TypeError, ValueError, AttributeError) as exc:
            _fail("Invalid value for node property '%s' on '%s': %s" % (key, node.name, exc),
                  {"node": node.name, "property": key, "value": value,
                   "available": _node_prop_identifiers(node)})


def _set_socket_default(node, sock, value):
    where = "node '%s' input '%s'" % (node.name, sock.name)
    if not hasattr(sock, "default_value"):
        _fail("%s: socket type %s has no default value" % (where, sock.bl_idname),
              {"node": node.name, "socket": sock.name, "socket_type": sock.bl_idname})
    coerced = _gn_coerce_value(sock.bl_idname, value, where)
    try:
        sock.default_value = coerced
    except (TypeError, ValueError) as exc:
        _fail("%s: invalid value %r: %s" % (where, value, exc),
              {"node": node.name, "socket": sock.name, "socket_type": sock.bl_idname})


def _create_or_update_node(nt, entry, mode):
    node_type = entry["type"]
    requested = entry.get("name") or entry.get("id")
    if requested is not None and not isinstance(requested, str):
        _fail("Node name/id must be a string", {"value": requested})
    node = nt.nodes.get(requested) if requested else None
    if node is not None and node.bl_idname != node_type:
        if mode == "replace":
            nt.nodes.remove(node)
            node = None
        else:
            _fail("Node '%s' already exists as %s, not %s" % (requested, node.bl_idname, node_type),
                  {"node": requested, "existing_type": node.bl_idname, "requested_type": node_type})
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
            available = _gn_available_node_types()
            _fail("Unknown or non-instantiable node type '%s': %s" % (node_type, exc),
                  {"node_type": node_type, "available": _gn_suggest(node_type, available),
                   "available_count": len(available)})
        if requested:
            conflict = nt.nodes.get(requested)
            if conflict not in (None, node):
                if mode == "replace":
                    nt.nodes.remove(conflict)
                else:
                    nt.nodes.remove(node)
                    _fail("Node name '%s' is already taken" % requested, {"node": requested})
            node.name = requested
        else:
            base = (node_type.replace("GeometryNode", "").replace("FunctionNode", "")
                    .replace("ShaderNode", "").lower() or "node")
            node.name = _gn_unique_node_name(nt, base)
    if "label" in entry and entry["label"] is not None:
        node.label = str(entry["label"])
    if entry.get("location") is not None:
        loc = entry["location"]
        if not isinstance(loc, (list, tuple)) or len(loc) != 2:
            _fail("Node '%s' location must be [x, y]" % node.name, {"value": loc})
        node.location = (float(loc[0]), float(loc[1]))
    if entry.get("props"):
        _gn_set_node_props(node, entry["props"])
    if entry.get("inputs"):
        for key, value in entry["inputs"].items():
            sock = _gn_resolve_socket(node, int(key) if key.isdigit() else key, "input")
            _set_socket_default(node, sock, value)
    return node


def _gn_apply_links(nt, links, aliases):
    for idx, link in enumerate(links):
        if not isinstance(link, dict):
            _fail("links[%d] must be an object" % idx, {"value": link})
        from_ref, from_socket = _gn_parse_endpoint(link, "from")
        to_ref, to_socket = _gn_parse_endpoint(link, "to")
        src_node = _gn_resolve_node(nt, from_ref, aliases)
        dst_node = _gn_resolve_node(nt, to_ref, aliases)
        src = _gn_resolve_socket(src_node, from_socket, "output")
        dst = _gn_resolve_socket(dst_node, to_socket, "input")
        if any(existing.from_socket == src for existing in dst.links):
            continue
        try:
            nt.links.new(src, dst)
        except (RuntimeError, TypeError) as exc:
            _fail("Cannot link '%s.%s' -> '%s.%s': %s"
                  % (src_node.name, src.name, dst_node.name, dst.name, exc), {"link": link})


def _auto_wire_single_node(nt, declared):
    geometry_nodes = [node for node in declared if node.bl_idname not in _GROUP_IO_TYPES]
    if len(geometry_nodes) != 1:
        return
    node = geometry_nodes[0]
    group_in = next((n for n in nt.nodes if n.bl_idname == "NodeGroupInput"), None)
    group_out = next((n for n in nt.nodes if n.bl_idname == "NodeGroupOutput"), None)
    src = next((s for s in group_in.outputs if s.bl_idname == "NodeSocketGeometry"), None) if group_in else None
    dst_in = next((s for s in node.inputs if s.bl_idname == "NodeSocketGeometry"), None)
    dst_out = next((s for s in node.outputs if s.bl_idname == "NodeSocketGeometry"), None)
    dst_group = next((s for s in group_out.inputs if s.bl_idname == "NodeSocketGeometry"), None) if group_out else None
    if src is not None and dst_in is not None:
        nt.links.new(src, dst_in)
    if dst_out is not None and dst_group is not None:
        nt.links.new(dst_out, dst_group)


def _modifier_input_prop(modifier, identifier):
    props = getattr(modifier, "properties", None)
    if props is not None:
        inputs = getattr(props, "inputs", None)
        if inputs is not None:
            try:
                return getattr(inputs, identifier)
            except AttributeError:
                return None
    return None


def _read_modifier_value(modifier, identifier):
    prop = _modifier_input_prop(modifier, identifier)
    if prop is not None:
        if hasattr(prop, "value"):
            try:
                return True, _ser(prop.value)
            except Exception:
                return False, None
        return False, None
    try:
        return True, _ser(modifier[identifier])
    except Exception:
        return False, None


def _resolve_interface_input(nt, key):
    inputs = _interface_sockets(nt, "INPUT")
    if isinstance(key, int) and not isinstance(key, bool):
        try:
            return inputs[key]
        except IndexError:
            key = str(key)
    if not isinstance(key, str):
        _fail("input_values keys must be socket names or identifiers", {"value": key})
    for item in inputs:
        if item.name == key or item.identifier == key:
            return item
    for item in inputs:
        if item.name.lower() == key.lower():
            return item
    _fail("Node group '%s' has no input socket '%s'" % (nt.name, key),
          {"node_group": nt.name, "socket": key, "available": [i.name for i in inputs],
           "identifiers": [i.identifier for i in inputs]})


def _set_modifier_input(nt, modifier, key, value):
    item = _resolve_interface_input(nt, key)
    if item.socket_type == "NodeSocketGeometry":
        _fail("Modifier input '%s' is a geometry socket and cannot be set directly" % item.name,
              {"socket": item.name, "socket_type": item.socket_type})
    coerced = _gn_coerce_value(item.socket_type, value, "input_values['%s']" % item.name)
    _check_interface_range(item, coerced, "input_values['%s']" % item.name)
    prop = _modifier_input_prop(modifier, item.identifier)
    if prop is not None and hasattr(prop, "value"):
        try:
            setattr(prop, "value", coerced)
        except (TypeError, ValueError) as exc:
            _fail("Cannot set modifier input '%s': %s" % (item.name, exc),
                  {"socket": item.name, "socket_type": item.socket_type, "value": value})
    else:
        try:
            modifier[item.identifier] = coerced
        except Exception as exc:
            _invalid_state("Modifier does not expose input '%s' (%s): %s"
                           % (item.name, item.identifier, exc),
                           {"socket": item.name, "identifier": item.identifier})
    return item


def _input_values_dump(nt, modifier):
    out = {}
    for item in _interface_sockets(nt, "INPUT"):
        found, value = _read_modifier_value(modifier, item.identifier)
        if found:
            out[item.name] = value
    return out


def _interface_dump(nt, modifier, direction):
    out = []
    for item in _interface_sockets(nt, direction):
        rec = {"name": item.name, "identifier": item.identifier, "socket_type": item.socket_type,
               "description": getattr(item, "description", "")}
        if hasattr(item, "default_value"):
            try:
                rec["default"] = _ser(item.default_value)
            except Exception:
                rec["default"] = None
        else:
            rec["default"] = None
        rec["min"] = _ser(item.min_value) if hasattr(item, "min_value") else None
        rec["max"] = _ser(item.max_value) if hasattr(item, "max_value") else None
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


def _socket_dump(sock, role):
    rec = {"name": sock.name, "identifier": getattr(sock, "identifier", ""),
           "type": str(sock.type), "socket_type": sock.bl_idname, "linked": bool(sock.is_linked)}
    if role == "input" and hasattr(sock, "default_value"):
        try:
            rec["default"] = _ser(sock.default_value)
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


def _node_props_dump(node):
    out = {}
    for prop in node.bl_rna.properties:
        if prop.identifier in _GN_BASE_NODE_PROPS or prop.is_readonly:
            continue
        if prop.type not in ("ENUM", "BOOLEAN", "INT", "FLOAT", "STRING"):
            continue
        try:
            out[prop.identifier] = _ser(getattr(node, prop.identifier))
        except Exception:
            continue
    return out


def _node_dump(node):
    return {"name": node.name, "type": node.bl_idname, "label": node.label,
            "location": _ser(node.location), "mute": bool(node.mute), "hide": bool(node.hide),
            "props": _node_props_dump(node),
            "inputs": [_socket_dump(s, "input") for s in node.inputs],
            "outputs": [_socket_dump(s, "output") for s in node.outputs]}


def _links_dump(nt):
    return [{"from_node": link.from_node.name, "from_socket": link.from_socket.name,
             "from_identifier": getattr(link.from_socket, "identifier", ""),
             "to_node": link.to_node.name, "to_socket": link.to_socket.name,
             "to_identifier": getattr(link.to_socket, "identifier", "")} for link in nt.links]


def _bbox_dict(points):
    if not points:
        return None
    xs = [p.x for p in points]
    ys = [p.y for p in points]
    zs = [p.z for p in points]
    mn = [min(xs), min(ys), min(zs)]
    mx = [max(xs), max(ys), max(zs)]
    center = [(mn[i] + mx[i]) / 2.0 for i in range(3)]
    dims = [mx[i] - mn[i] for i in range(3)]
    return {"min": _ser(mn), "max": _ser(mx), "center": _ser(center), "dimensions": _ser(dims)}


def _evaluated_geometry(obj):
    try:
        bpy.context.view_layer.update()
        depsgraph = bpy.context.evaluated_depsgraph_get()
        evaluated = obj.evaluated_get(depsgraph)
    except Exception:
        return None
    vertex_count = 0
    face_count = 0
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
        from mathutils import Vector
        matrix = evaluated.matrix_world
        corners = [matrix @ Vector(corner) for corner in evaluated.bound_box]
        bbox = _bbox_dict(corners)
    except Exception:
        bbox = None
    return {"vertex_count": vertex_count, "face_count": face_count, "world_bbox": bbox}


def _find_modifier(obj, name, required=True):
    if name:
        modifier = obj.modifiers.get(name)
        if modifier is None:
            if not required:
                return None
            _not_found("Modifier", name, [m.name for m in obj.modifiers],
                       "Object '%s' has no such modifier." % obj.name)
        if modifier.type != "NODES":
            _invalid_state("Modifier '%s' on '%s' is %s, not NODES" % (name, obj.name, modifier.type),
                           {"object": obj.name, "modifier": name, "type": modifier.type})
        return modifier
    for modifier in obj.modifiers:
        if modifier.type == "NODES":
            return modifier
    return None


def _create_modifier(obj, name):
    modifier = _find_modifier(obj, name, required=False)
    if modifier is not None:
        return modifier
    try:
        modifier = obj.modifiers.new(name or "GeometryNodes", "NODES")
    except (RuntimeError, TypeError):
        modifier = None
    if modifier is None:
        _invalid_state("Object '%s' (%s) does not support geometry node modifiers" % (obj.name, obj.type),
                       {"object": obj.name, "object_type": obj.type})
    return modifier


def _resolve_group(obj, modifier, group_name):
    existing = getattr(modifier, "node_group", None)
    if not group_name:
        if existing is not None:
            return existing
        group_name = "%s_GeometryNodes" % obj.name
    name = str(group_name)
    group = bpy.data.node_groups.get(name)
    if group is not None:
        if group.bl_idname != "GeometryNodeTree":
            _invalid_state("Node group '%s' exists but is %s, not GeometryNodeTree"
                           % (name, group.bl_idname), {"node_group": name, "type": group.bl_idname})
        return group
    return bpy.data.node_groups.new(name, "GeometryNodeTree")


def _gn_require_object(p):
    name = p.get("object")
    obj = bpy.data.objects.get(name)
    if obj is None:
        _not_found("Object", name, [o.name for o in bpy.data.objects])
    return obj
"##;

const APPLY_MAIN: &str = r##"
def _main(p):
    obj = _gn_require_object(p)
    mode = str(p.get("mode") or "replace")
    modifier = _create_modifier(obj, p.get("modifier"))
    group = _resolve_group(obj, modifier, p.get("group_name"))
    modifier.node_group = group

    new_inputs = []
    if p.get("interface_inputs") is not None:
        new_inputs = _sync_interface(group, p["interface_inputs"], "INPUT", mode)
    if p.get("interface_outputs") is not None:
        _sync_interface(group, p["interface_outputs"], "OUTPUT", mode)
    _ensure_geometry_io(group)

    for item, spec in new_inputs:
        if "default" in spec:
            _set_modifier_input(group, modifier, item.identifier, spec["default"])

    node_entries = p.get("nodes")
    declared_nodes = []
    aliases = {}
    if node_entries is not None:
        if mode == "replace":
            group.nodes.clear()
        for idx, entry in enumerate(node_entries):
            if not isinstance(entry, dict) or not entry.get("type"):
                _fail("nodes[%d] must be an object with a 'type'" % idx, {"value": entry})
            node = _create_or_update_node(group, entry, mode)
            declared_nodes.append(node)
            for alias in (entry.get("id"), entry.get("name"), node.name):
                if isinstance(alias, str) and alias:
                    aliases[alias] = node

    _ensure_group_nodes(group)

    links = p.get("links")
    if links is not None:
        if mode == "replace" and node_entries is None:
            for link in list(group.links):
                group.links.remove(link)
        _gn_apply_links(group, links, aliases)
    elif node_entries is not None and mode == "replace":
        _auto_wire_single_node(group, declared_nodes)

    if p.get("show_viewport") is not None:
        modifier.show_viewport = bool(p["show_viewport"])
    if p.get("show_render") is not None:
        modifier.show_render = bool(p["show_render"])

    for key, value in (p.get("input_values") or {}).items():
        _set_modifier_input(group, modifier, key, value)

    return {"object": obj.name, "object_type": obj.type, "modifier": modifier.name,
            "node_group": group.name, "mode": mode, "nodes": len(group.nodes),
            "links": len(group.links),
            "interface_inputs": _interface_dump(group, modifier, "INPUT"),
            "interface_outputs": _interface_dump(group, modifier, "OUTPUT"),
            "input_values": _input_values_dump(group, modifier)}
"##;

const INSPECT_MAIN: &str = r##"
def _main(p):
    obj = _gn_require_object(p)
    modifier = _find_modifier(obj, p.get("modifier"))
    if modifier is None:
        _not_found("NODES modifier", obj.name, [m.name for m in obj.modifiers],
                   "Add one with geonodes.apply first.")
    group = getattr(modifier, "node_group", None)
    if group is None:
        _invalid_state("Modifier '%s' on '%s' has no geometry node group" % (modifier.name, obj.name),
                       {"object": obj.name, "modifier": modifier.name})
    evaluate = p.get("evaluate", True)
    return {"object": obj.name, "object_type": obj.type, "modifier": modifier.name,
            "modifier_type": modifier.type, "node_group": group.name,
            "show_viewport": bool(modifier.show_viewport), "show_render": bool(modifier.show_render),
            "interface_inputs": _interface_dump(group, modifier, "INPUT"),
            "interface_outputs": _interface_dump(group, modifier, "OUTPUT"),
            "input_values": _input_values_dump(group, modifier),
            "nodes": [_node_dump(node) for node in group.nodes],
            "links": _links_dump(group),
            "evaluated": _evaluated_geometry(obj) if evaluate else None}
"##;

// ---------------------------------------------------------------------------
// Rust validation
// ---------------------------------------------------------------------------

fn socket_spec_default_ok(socket_type: &str, value: &Value) -> bool {
    match socket_type {
        "NodeSocketFloat" => value.is_number(),
        "NodeSocketInt" => value.as_i64().is_some(),
        "NodeSocketBool" => value.is_boolean(),
        "NodeSocketString" | "NodeSocketMenu" => value.is_string(),
        "NodeSocketVector" => value
            .as_array()
            .is_some_and(|a| a.len() == 3 && a.iter().all(Value::is_number)),
        "NodeSocketColor" => value
            .as_array()
            .is_some_and(|a| a.len() == 4 && a.iter().all(Value::is_number)),
        "NodeSocketRotation" => value
            .as_array()
            .is_some_and(|a| a.len() == 4 && a.iter().all(Value::is_number)),
        "NodeSocketMatrix" => value
            .as_array()
            .is_some_and(|a| a.len() == 16 && a.iter().all(Value::is_number)),
        _ => true,
    }
}

fn validate_socket_specs(params: &Value, key: &str) -> Result<(), CommandError> {
    let Some(items) = param_array(params, key)? else {
        return Ok(());
    };
    for (index, spec) in items.iter().enumerate() {
        let map = spec.as_object().ok_or_else(|| {
            validation(format!("{key}[{index}] must be an object"))
                .with_hint("Each socket is {name, socket_type, default?, min?, max?}.")
        })?;
        let name = map.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            return Err(validation(format!("{key}[{index}].name must be a non-empty string"))
                .with_hint("Name every interface socket so it can be addressed by name."));
        }
        if let Some(st) = map.get("socket_type") {
            if st.as_str().is_none_or(str::is_empty) {
                return Err(validation(format!(
                    "{key}[{index}].socket_type must be a non-empty string"
                ))
                .with_hint("Use a Blender socket type such as NodeSocketFloat."));
            }
        }
        let socket_type = map
            .get("socket_type")
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                if name.trim().eq_ignore_ascii_case("geometry") {
                    "NodeSocketGeometry"
                } else {
                    "NodeSocketFloat"
                }
            });
        if let Some(default) = map.get("default") {
            if socket_type == "NodeSocketGeometry" {
                return Err(validation(format!(
                    "{key}[{index}].default is not allowed on a geometry socket"
                ))
                .with_hint("Geometry values only flow through links, not defaults."));
            }
            if !default.is_null() && !socket_spec_default_ok(socket_type, default) {
                return Err(validation(format!(
                    "{key}[{index}].default does not match socket type {socket_type}"
                ))
                .with_hint("Match the declared socket type (floats, ints, bools, strings, or fixed arrays)."));
            }
        }
        for limit in ["min", "max"] {
            if let Some(value) = map.get(limit) {
                if !value.is_null() && !value.is_number() {
                    return Err(validation(format!(
                        "{key}[{index}].{limit} must be a number"
                    ))
                    .with_hint("Socket limits are numeric."));
                }
            }
        }
    }
    Ok(())
}

fn validate_common(params: &Value) -> Result<(), CommandError> {
    if let Some(mode) = params.get("mode") {
        let mode = mode.as_str().unwrap_or("");
        if mode != "replace" && mode != "patch" {
            return Err(validation("mode must be 'replace' or 'patch'")
                .with_hint("replace rebuilds supplied nodes; patch updates them in place."));
        }
    }
    if let Some(nodes) = params.get("nodes") {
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
            if spec.get("type").and_then(Value::as_str).is_none_or(str::is_empty) {
                return Err(validation(format!("nodes[{index}].type is required"))
                    .with_hint("Geometry nodes always need an explicit node type."));
            }
        }
    }
    if let Some(links) = params.get("links") {
        let items = links.as_array().ok_or_else(|| {
            validation("params.links must be an array")
                .with_hint("Pass an ordered array of link specs.")
        })?;
        for (index, link) in items.iter().enumerate() {
            validate_link(link, index)?;
        }
    }
    if let Some(inputs) = param_object(params, "input_values")? {
        for key in inputs.as_object().map(|m| m.keys()).into_iter().flatten() {
            if key.is_empty() {
                return Err(validation("input_values keys must be non-empty socket names")
                    .with_hint("Use the interface socket names or identifiers."));
            }
        }
    }
    Ok(())
}

pub fn handle_apply(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    required_param_str(params, "object")?;
    param_str(params, "group_name")?;
    param_str(params, "modifier")?;
    param_bool(params, "show_viewport", true)?;
    param_bool(params, "show_render", true)?;
    validate_common(params)?;
    validate_socket_specs(params, "interface_inputs")?;
    validate_socket_specs(params, "interface_outputs")?;
    let mut body = String::with_capacity(GN_HELPERS.len() + APPLY_MAIN.len());
    body.push_str(GN_HELPERS);
    body.push_str(APPLY_MAIN);
    run_bpy(ctx.engine, params, &body)
}

pub fn handle_inspect(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    required_param_str(params, "object")?;
    param_str(params, "modifier")?;
    param_bool(params, "evaluate", true)?;
    let mut body = String::with_capacity(GN_HELPERS.len() + INSPECT_MAIN.len());
    body.push_str(GN_HELPERS);
    body.push_str(INSPECT_MAIN);
    run_bpy(ctx.engine, params, &body)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("geonodes.apply", handle_apply);
    reg.register("geonodes.inspect", handle_inspect);
}
