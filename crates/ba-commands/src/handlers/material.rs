//! Material shorthand handlers: material.create, material.assign, material.list.
//!
//! The clay-preset values, colour parsing (linear RGBA or sRGB hex), numeric
//! range checks, target pre-validation and all error hints are pure Rust. The
//! generated bpy adapter only performs the Principled-BSDF node edits that need
//! Blender's node API.
//!
//! SHIM_TODO(ba_material_create_json):
//!   int32_t ba_material_create_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_material_probe_json):
//!   int32_t ba_material_probe_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_material_assign_json):
//!   int32_t ba_material_assign_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_material_list_json):
//!   int32_t ba_material_list_json(const char *payload_json, char **out_json);
//! Promoting these into ba_shim.cc removes the Python bridge from this module.

use super::nodegraph::{
    not_found, param_array, param_f64, param_i64, required_param_str, run_bpy, validation,
};
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::CommandError;
use serde_json::{Map, Value, json};

// Warm, matte clay defaults (linear scene-referred RGBA) from Milestone-1.
const CLAY_BASE_COLOR: [f64; 4] = [0.72, 0.58, 0.48, 1.0];
const CLAY_ROUGHNESS: f64 = 0.65;
const CLAY_SUBSURFACE_WEIGHT: f64 = 0.06;
const CLAY_SUBSURFACE_SCALE: f64 = 0.05;
const CLAY_BUMP_STRENGTH: f64 = 0.18;
const BUMP_STRENGTH_DEFAULT: f64 = 0.2;

const PROBE_BODY: &str = r##"
def _main(p):
    names = p.get("objects") or []
    objects = {}
    for name in names:
        obj = bpy.data.objects.get(name)
        if obj is None:
            objects[name] = None
            continue
        data = getattr(obj, "data", None)
        mats = getattr(data, "materials", None)
        polygons = 0
        if obj.type == "MESH" and data is not None:
            polygons = len(getattr(data, "polygons", []) or [])
        objects[name] = {"type": obj.type, "has_slots": mats is not None,
                         "slots": len(mats) if mats is not None else 0,
                         "polygons": polygons}
    return {"objects": objects,
            "object_names": sorted(o.name for o in bpy.data.objects)[:50]}
"##;

const ASSIGN_PROBE_BODY: &str = r##"
def _main(p):
    mat = bpy.data.materials.get(p.get("material") or "")
    obj = bpy.data.objects.get(p.get("object") or "")
    data = getattr(obj, "data", None) if obj is not None else None
    mats = getattr(data, "materials", None) if data is not None else None
    return {
        "material_exists": mat is not None,
        "material_names": sorted(m.name for m in bpy.data.materials)[:50],
        "object_exists": obj is not None,
        "object_names": sorted(o.name for o in bpy.data.objects)[:50],
        "object_type": obj.type if obj is not None else None,
        "has_slots": mats is not None,
        "slots": len(mats) if mats is not None else 0,
        "polygons": len(getattr(data, "polygons", []) or []) if obj is not None and obj.type == "MESH" else 0,
    }
"##;

const CREATE_HELPERS: &str = r##"
def _remove_node(nt, node):
    for link in list(nt.links):
        if link.from_node == node or link.to_node == node:
            nt.links.remove(link)
    nt.nodes.remove(node)


def _get_or_create_node(nt, name, bl_idname, location):
    node = nt.nodes.get(name)
    if node is not None and node.bl_idname == bl_idname:
        return node, False
    if node is not None:
        _remove_node(nt, node)
    node = nt.nodes.new(bl_idname)
    node.name = name
    node.label = name
    node.location = location
    return node, True


def _ensure_principled(nt):
    node = nt.nodes.get("BA_Principled")
    if node is not None and node.bl_idname == "ShaderNodeBsdfPrincipled":
        return node
    for candidate in nt.nodes:
        if candidate.bl_idname == "ShaderNodeBsdfPrincipled":
            return candidate
    node = nt.nodes.new("ShaderNodeBsdfPrincipled")
    node.name = "BA_Principled"
    node.label = "Principled BSDF"
    node.location = (-200.0, 100.0)
    return node


def _ensure_output(nt):
    node = nt.nodes.get("BA_Output")
    if node is not None and node.bl_idname == "ShaderNodeOutputMaterial":
        return node
    for candidate in nt.nodes:
        if candidate.bl_idname == "ShaderNodeOutputMaterial":
            return candidate
    node = nt.nodes.new("ShaderNodeOutputMaterial")
    node.name = "BA_Output"
    node.label = "Material Output"
    node.location = (200.0, 100.0)
    return node


def _set_input(node, socket_name, value):
    socket = node.inputs.get(socket_name)
    if socket is None:
        _invalid_state("Node '%s' has no input socket '%s'" % (node.name, socket_name),
                       {"node": node.name, "socket": socket_name})
    socket.default_value = value


def _link_replace(nt, from_socket, to_socket):
    for link in list(nt.links):
        if link.to_socket == to_socket:
            nt.links.remove(link)
    nt.links.new(from_socket, to_socket)


def _set_enum(datablock, attr, value):
    try:
        setattr(datablock, attr, value)
    except (AttributeError, TypeError):
        pass


def _socket_number(node, socket_name):
    socket = node.inputs.get(socket_name)
    if socket is None:
        return None
    return _ser(socket.default_value)


def _socket_rgba(node, socket_name):
    socket = node.inputs.get(socket_name)
    values = list(socket.default_value) if socket is not None else [0.0, 0.0, 0.0, 1.0]
    return [_ser(c) for c in values]


_PRINCIPLED_SOCKETS = (
    ("base_color", "Base Color"), ("metallic", "Metallic"), ("roughness", "Roughness"),
    ("ior", "IOR"), ("alpha", "Alpha"), ("subsurface_weight", "Subsurface Weight"),
    ("subsurface_scale", "Subsurface Scale"), ("coat_weight", "Coat Weight"),
    ("emission_color", "Emission Color"), ("emission_strength", "Emission Strength"),
)


def _principled_state(principled):
    out = {}
    for key, socket_name in _PRINCIPLED_SOCKETS:
        if socket_name in ("Base Color", "Emission Color"):
            out[key] = _socket_rgba(principled, socket_name)
        else:
            value = _socket_number(principled, socket_name)
            out[key] = 0.0 if value is None else value
    return out


def _bump_state(nt, principled):
    bump = nt.nodes.get("BA_Bump")
    normal = principled.inputs.get("Normal")
    linked = (bump is not None and normal is not None
              and any(link.from_node == bump and link.to_socket == normal for link in nt.links))
    if not linked:
        return {"enabled": False, "strength": None, "source": None, "scale": None, "detail": None}
    voronoi = nt.nodes.get("BA_Voronoi")
    noise = nt.nodes.get("BA_Noise")
    source = "voronoi" if voronoi is not None else ("noise" if noise is not None else None)
    texture = voronoi if source == "voronoi" else noise
    scale = _socket_number(texture, "Scale") if texture is not None else None
    detail = _socket_number(texture, "Detail") if source == "noise" and texture is not None else None
    return {"enabled": True, "strength": _socket_number(bump, "Strength"),
            "source": source, "scale": scale, "detail": detail}


def _build_bump(nt, principled, spec):
    if spec.get("source") == "voronoi":
        source = "voronoi"
    elif spec.get("source") == "noise":
        source = "noise"
    elif nt.nodes.get("BA_Voronoi") is not None and nt.nodes.get("BA_Noise") is None:
        source = "voronoi"
    else:
        source = "noise"
    preset = bool(spec.get("preset"))
    scale = spec.get("scale")
    detail = spec.get("detail")
    base_x = float(principled.location[0])
    base_y = float(principled.location[1])

    if source == "voronoi":
        stale = nt.nodes.get("BA_Noise")
        if stale is not None:
            _remove_node(nt, stale)
        texture, created = _get_or_create_node(nt, "BA_Voronoi", "ShaderNodeTexVoronoi",
                                               (base_x - 600.0, base_y - 200.0))
        if scale is None:
            if preset:
                scale = 6.0
            else:
                scale = float(texture.inputs["Scale"].default_value) if not created else 5.0
        _set_input(texture, "Scale", float(scale))
        height_socket = texture.outputs["Distance"]
    else:
        stale = nt.nodes.get("BA_Voronoi")
        if stale is not None:
            _remove_node(nt, stale)
        texture, created = _get_or_create_node(nt, "BA_Noise", "ShaderNodeTexNoise",
                                               (base_x - 600.0, base_y - 200.0))
        if scale is None:
            if preset:
                scale = 9.0
            else:
                scale = float(texture.inputs["Scale"].default_value) if not created else 8.0
        if detail is None:
            if preset:
                detail = 3.0
            else:
                detail = float(texture.inputs["Detail"].default_value) if not created else 2.0
        _set_input(texture, "Scale", float(scale))
        _set_input(texture, "Detail", float(detail))
        height_socket = texture.outputs["Factor"]

    bump, bump_created = _get_or_create_node(nt, "BA_Bump", "ShaderNodeBump",
                                             (base_x - 300.0, base_y - 200.0))
    _set_input(bump, "Strength", float(spec["strength"]))
    if bump_created:
        _set_input(bump, "Distance", 0.1)
    normal = principled.inputs.get("Normal")
    if normal is None:
        _invalid_state("Principled BSDF node has no Normal input socket", {"node": principled.name})
    _link_replace(nt, height_socket, bump.inputs["Height"])
    _link_replace(nt, bump.outputs["Normal"], normal)


def _clear_bump(nt):
    for name in ("BA_Bump", "BA_Noise", "BA_Voronoi"):
        node = nt.nodes.get(name)
        if node is not None:
            _remove_node(nt, node)


def _assign_slot(obj, material, slot_index):
    mats = getattr(getattr(obj, "data", None), "materials", None)
    if mats is None:
        _invalid_state("Object '%s' (%s) does not support material slots" % (obj.name, obj.type),
                       {"object": obj.name, "type": obj.type})
    while len(mats) < slot_index:
        mats.append(None)
    if slot_index < len(mats):
        mats[slot_index] = material
    else:
        mats.append(material)
    return len(mats)


def _main(p):
    name = p["name"]
    preset = bool(p.get("clay_preset"))
    material = bpy.data.materials.get(name)
    created = material is None
    if material is None:
        material = bpy.data.materials.new(name)
    nt = _enable_nodes(material, "Material")
    principled = _ensure_principled(nt)
    output = _ensure_output(nt)
    surface = output.inputs.get("Surface")
    if surface is not None and not any(link.to_socket == surface for link in nt.links):
        nt.links.new(principled.outputs["BSDF"], surface)

    ops = p.get("ops") or {}
    if "base_color" in ops:
        color = ops["base_color"]
        _set_input(principled, "Base Color", color)
        material.diffuse_color = color
    if "roughness" in ops:
        _set_input(principled, "Roughness", float(ops["roughness"]))
        material.roughness = float(ops["roughness"])
    if "metallic" in ops:
        _set_input(principled, "Metallic", float(ops["metallic"]))
        material.metallic = float(ops["metallic"])
    if "ior" in ops:
        _set_input(principled, "IOR", float(ops["ior"]))
    if "alpha" in ops:
        alpha = float(ops["alpha"])
        _set_input(principled, "Alpha", alpha)
        if alpha < 1.0:
            _set_enum(material, "blend_method", "BLEND")
            _set_enum(material, "surface_render_method", "BLENDED")
        else:
            _set_enum(material, "blend_method", "OPAQUE")
            _set_enum(material, "surface_render_method", "DITHERED")
    if "subsurface_weight" in ops:
        _set_input(principled, "Subsurface Weight", float(ops["subsurface_weight"]))
    if "subsurface_scale" in ops:
        _set_input(principled, "Subsurface Scale", float(ops["subsurface_scale"]))
    if "coat_weight" in ops:
        _set_input(principled, "Coat Weight", float(ops["coat_weight"]))
    if "emission_color" in ops:
        _set_input(principled, "Emission Color", ops["emission_color"])
    if "emission_strength" in ops:
        _set_input(principled, "Emission Strength", float(ops["emission_strength"]))

    bump = p.get("bump")
    if bump is not None:
        if bump.get("enabled"):
            _build_bump(nt, principled, bump)
        else:
            _clear_bump(nt)

    assigned = []
    for obj_name in p.get("assign_to") or []:
        obj = bpy.data.objects[obj_name]
        _assign_slot(obj, material, 0)
        assigned.append(obj.name)

    return {"name": material.name, "created": created, "clay_preset": preset,
            "node_count": len(nt.nodes), "assigned_to": assigned,
            "principled": _principled_state(principled), "bump": _bump_state(nt, principled)}
"##;

const ASSIGN_BODY: &str = r##"
def _assign_slot(obj, material, slot_index):
    mats = getattr(getattr(obj, "data", None), "materials", None)
    if mats is None:
        _invalid_state("Object '%s' (%s) does not support material slots" % (obj.name, obj.type),
                       {"object": obj.name, "type": obj.type})
    while len(mats) < slot_index:
        mats.append(None)
    if slot_index < len(mats):
        mats[slot_index] = material
    else:
        mats.append(material)
    return len(mats)


def _main(p):
    material = bpy.data.materials[p["material"]]
    obj = bpy.data.objects[p["object"]]
    slot_index = int(p.get("slot_index") or 0)
    slots = _assign_slot(obj, material, slot_index)
    faces = p.get("face_indices")
    mesh = obj.data if faces is not None else None
    assigned_faces = 0
    if mesh is not None:
        for idx in faces:
            mesh.polygons[int(idx)].material_index = slot_index
        mesh.update()
        assigned_faces = len(faces)
    materials = [m.name if m is not None else None for m in obj.data.materials]
    return {"object": obj.name, "material": material.name, "slot_index": slot_index,
            "slots": slots, "materials": materials, "assigned_faces": assigned_faces,
            "face_indices": list(faces) if faces is not None else []}
"##;

const LIST_BODY: &str = r##"
def _main(p):
    assigned = {}
    for obj in sorted(bpy.data.objects, key=lambda o: o.name):
        data = getattr(obj, "data", None)
        mats = getattr(data, "materials", None)
        if mats is None:
            continue
        for slot_idx, material in enumerate(mats):
            if material is None:
                continue
            info = assigned.setdefault(material.name, {"objects": [], "slots": []})
            if obj.name not in info["objects"]:
                info["objects"].append(obj.name)
            info["slots"].append({"object": obj.name, "slot": slot_idx})
    items = []
    for material in sorted(bpy.data.materials, key=lambda m: m.name):
        info = assigned.get(material.name, {"objects": [], "slots": []})
        nt = getattr(material, "node_tree", None)
        items.append({"name": material.name, "users": int(material.users),
                      "node_count": len(nt.nodes) if nt is not None else 0,
                      "assigned_objects": info["objects"], "assigned_slots": info["slots"]})
    return {"count": len(items), "materials": items}
"##;

// ---------------------------------------------------------------------------
// Rust validation helpers
// ---------------------------------------------------------------------------

fn numbered(params: &Value, key: &str) -> Result<Option<f64>, CommandError> {
    param_f64(params, key)?.map(|v| {
        if v.is_finite() { Ok(v) } else { Err(validation(format!("params.{key} must be finite"))) }
    }).transpose()
}

fn ranged(params: &Value, key: &str, min: f64, max: f64) -> Result<Option<f64>, CommandError> {
    let value = numbered(params, key)?;
    if let Some(v) = value {
        if v < min || v > max {
            return Err(validation(format!(
                "params.{key} must be between {min} and {max}, got {v}"
            ))
            .with_hint("Use scene-referred units documented on material.create."));
        }
    }
    Ok(value)
}

fn at_least(params: &Value, key: &str, min: f64) -> Result<Option<f64>, CommandError> {
    let value = numbered(params, key)?;
    if let Some(v) = value {
        if v < min {
            return Err(validation(format!("params.{key} must be >= {min}, got {v}"))
                .with_hint("Negative values are not meaningful for this property."));
        }
    }
    Ok(value)
}

fn srgb_to_linear(channel: f64) -> f64 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

/// Parse a linear RGBA array or an sRGB hex string into linear RGBA (pure Rust).
fn parse_color(value: &Value, field: &str) -> Result<[f64; 4], CommandError> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            let digits = trimmed.strip_prefix('#').unwrap_or("");
            if digits.len() != 6 && digits.len() != 8 {
                return Err(validation(format!(
                    "{field} must be an sRGB hex color like '#ff8800' or '#ff8800ff'"
                ))
                .with_hint("Pass 6 or 8 hex digits, or a numeric RGB/RGBA array.")
                .with_details(json!({"field": field, "value": value})));
            }
            let mut channels = [0.0f64; 4];
            for index in 0..digits.len() / 2 {
                let byte = u8::from_str_radix(&digits[index * 2..index * 2 + 2], 16)
                    .map_err(|_| {
                        validation(format!("{field} is not valid hexadecimal: {text:?}"))
                            .with_hint("Use 0-9 and a-f only.")
                            .with_details(json!({"field": field, "value": value}))
                    })?;
                channels[index] = byte as f64 / 255.0;
            }
            let alpha = if digits.len() == 8 { channels[3] } else { 1.0 };
            Ok([
                srgb_to_linear(channels[0]),
                srgb_to_linear(channels[1]),
                srgb_to_linear(channels[2]),
                alpha,
            ])
        }
        Value::Array(items) => {
            if items.len() != 3 && items.len() != 4 {
                return Err(validation(format!(
                    "{field} must have 3 (RGB) or 4 (RGBA) numeric channels"
                ))
                .with_hint("Pass an array such as [0.8, 0.4, 0.2] or [0.8, 0.4, 0.2, 1.0].")
                .with_details(json!({"field": field, "value": value})));
            }
            let mut rgba = [0.0f64; 4];
            for (index, item) in items.iter().enumerate() {
                rgba[index] = item.as_f64().ok_or_else(|| {
                    validation(format!("{field} channels must be numbers"))
                        .with_hint("Pass linear scene-referred floats.")
                        .with_details(json!({"field": field, "value": value}))
                })?;
            }
            if items.len() == 3 {
                rgba[3] = 1.0;
            }
            Ok(rgba)
        }
        _ => Err(validation(format!(
            "{field} must be a numeric RGBA array or an sRGB hex string"
        ))
        .with_hint("Pass [r, g, b] / [r, g, b, a] or '#rrggbb'.")
        .with_details(json!({"field": field, "value": value}))),
    }
}

fn parse_name_array(params: &Value, key: &str) -> Result<Vec<String>, CommandError> {
    let Some(items) = param_array(params, key)? else {
        return Ok(Vec::new());
    };
    let mut names = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let name = item.as_str().unwrap_or("");
        if name.is_empty() {
            return Err(validation(format!("params.{key}[{index}] must be a non-empty string"))
                .with_hint("Use exact object names from scene.inspect."));
        }
        names.push(name.to_string());
    }
    Ok(names)
}

fn insert_opt(map: &mut Map<String, Value>, key: &str, value: Option<f64>) {
    if let Some(v) = value {
        map.insert(key.to_string(), Value::from(v));
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub fn handle_create(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let name = required_param_str(params, "name")?;
    if name.len() > 255 {
        return Err(validation("params.name must be at most 255 bytes")
            .with_hint("Use a shorter material name."));
    }
    let preset = super::nodegraph::param_bool(params, "clay_preset", false)?;

    let base_color = match params.get("base_color") {
        None => None,
        Some(value) => Some(parse_color(value, "base_color")?),
    };
    let emission_color = match params.get("emission_color") {
        None => None,
        Some(value) => Some(parse_color(value, "emission_color")?),
    };

    let roughness = ranged(params, "roughness", 0.0, 1.0)?;
    let metallic = ranged(params, "metallic", 0.0, 1.0)?;
    let ior = ranged(params, "ior", 0.0, 5.0)?;
    let alpha = ranged(params, "alpha", 0.0, 1.0)?;
    let subsurface_weight = ranged(params, "subsurface_weight", 0.0, 1.0)?;
    let subsurface_scale = at_least(params, "subsurface_scale", 0.0)?;
    let coat_weight = ranged(params, "coat_weight", 0.0, 1.0)?;
    let emission_strength = at_least(params, "emission_strength", 0.0)?;
    let bump_strength = ranged(params, "bump_strength", 0.0, 10.0)?;
    let noise_scale = at_least(params, "noise_scale", 0.0)?;
    let noise_detail = ranged(params, "noise_detail", 0.0, 16.0)?;
    let voronoi_scale = at_least(params, "voronoi_scale", 0.0)?;
    if noise_scale == Some(0.0) {
        return Err(validation("params.noise_scale must be greater than 0")
            .with_hint("Noise scale is a frequency; use a positive number."));
    }
    if voronoi_scale == Some(0.0) {
        return Err(validation("params.voronoi_scale must be greater than 0")
            .with_hint("Voronoi scale is a frequency; use a positive number."));
    }
    let assign_to = parse_name_array(params, "assign_to")?;

    // Pre-validate assignment targets before creating/altering the material.
    if !assign_to.is_empty() {
        let probe = json!({"objects": assign_to});
        let facts = run_bpy(ctx.engine, &probe, PROBE_BODY)?;
        let available = facts
            .get("object_names")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for target in &assign_to {
            let info = facts
                .get("objects")
                .and_then(|o| o.get(target))
                .cloned()
                .unwrap_or(Value::Null);
            if info.is_null() {
                return Err(not_found(format!("Object '{target}' not found for assignment"))
                    .with_hint("Run scene.inspect to list object names.")
                    .with_details(json!({"object": target, "available": available})));
            }
            if info.get("has_slots").and_then(Value::as_bool) != Some(true) {
                let object_type = info.get("type").and_then(Value::as_str).unwrap_or("UNKNOWN");
                return Err(super::nodegraph::invalid_state(format!(
                    "Object '{target}' ({object_type}) does not support material slots"
                ))
                .with_hint("Only mesh/curve/text-style objects carry material slots.")
                .with_details(json!({"object": target, "type": object_type})));
            }
        }
    }

    let mut ops = Map::new();
    if let Some(color) = base_color {
        ops.insert("base_color".into(), json!(color));
    } else if preset {
        ops.insert("base_color".into(), json!(CLAY_BASE_COLOR));
    }
    let roughness = if preset {
        roughness.or(Some(CLAY_ROUGHNESS))
    } else {
        roughness
    };
    let metallic = if preset { metallic.or(Some(0.0)) } else { metallic };
    let subsurface_weight = if preset {
        subsurface_weight.or(Some(CLAY_SUBSURFACE_WEIGHT))
    } else {
        subsurface_weight
    };
    let subsurface_scale = if preset {
        subsurface_scale.or(Some(CLAY_SUBSURFACE_SCALE))
    } else {
        subsurface_scale
    };
    let emission_strength = if preset {
        emission_strength.or(Some(0.0))
    } else {
        emission_strength
    };
    insert_opt(&mut ops, "roughness", roughness);
    insert_opt(&mut ops, "metallic", metallic);
    insert_opt(&mut ops, "ior", ior);
    insert_opt(&mut ops, "alpha", alpha);
    insert_opt(&mut ops, "subsurface_weight", subsurface_weight);
    insert_opt(&mut ops, "subsurface_scale", subsurface_scale);
    insert_opt(&mut ops, "coat_weight", coat_weight);
    if let Some(color) = emission_color {
        ops.insert("emission_color".into(), json!(color));
    }
    insert_opt(&mut ops, "emission_strength", emission_strength);

    let texture_requested = params.get("noise_scale").is_some()
        || params.get("noise_detail").is_some()
        || params.get("voronoi_scale").is_some();
    let strength = if let Some(v) = bump_strength {
        Some(v)
    } else if preset {
        Some(CLAY_BUMP_STRENGTH)
    } else if texture_requested {
        Some(BUMP_STRENGTH_DEFAULT)
    } else {
        None
    };
    let bump = match strength {
        None => Value::Null,
        Some(v) if v <= 0.0 => json!({"enabled": false}),
        Some(v) => {
            let source = if voronoi_scale.is_some() {
                "voronoi"
            } else if noise_scale.is_some() || noise_detail.is_some() {
                "noise"
            } else {
                "auto"
            };
            json!({
                "enabled": true,
                "source": source,
                "strength": v,
                "scale": voronoi_scale.or(noise_scale),
                "detail": noise_detail,
                "preset": preset,
            })
        }
    };

    let payload = json!({
        "name": name,
        "clay_preset": preset,
        "ops": ops,
        "bump": bump,
        "assign_to": assign_to,
    });
    run_bpy(ctx.engine, &payload, CREATE_HELPERS)
}

pub fn handle_assign(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let material = required_param_str(params, "material")?;
    let object = required_param_str(params, "object")?;
    let slot_index = param_i64(params, "slot_index")?.unwrap_or(0);
    if !(0..=127).contains(&slot_index) {
        return Err(validation("params.slot_index must be between 0 and 127")
            .with_hint("Material slots are indexed from 0."));
    }
    let face_indices: Option<Vec<i64>> = match param_array(params, "face_indices")? {
        None => None,
        Some(items) => {
            if items.is_empty() {
                return Err(validation("params.face_indices must not be empty")
                    .with_hint("Omit face_indices to assign the whole object, or list polygon indices."));
            }
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let value = item.as_i64().ok_or_else(|| {
                    validation(format!("params.face_indices[{index}] must be an integer"))
                        .with_hint("Polygon indices are non-negative integers.")
                })?;
                if value < 0 {
                    return Err(validation(format!(
                        "params.face_indices[{index}] must be >= 0"
                    ))
                    .with_hint("Polygon indices are non-negative integers."));
                }
                out.push(value);
            }
            Some(out)
        }
    };

    let probe = json!({"material": material, "object": object});
    let facts = run_bpy(ctx.engine, &probe, ASSIGN_PROBE_BODY)?;
    if facts.get("material_exists").and_then(Value::as_bool) != Some(true) {
        return Err(not_found(format!("Material '{material}' not found"))
            .with_hint("Run material.list to list available materials.")
            .with_details(json!({
                "material": material,
                "available": facts.get("material_names").cloned().unwrap_or_default(),
            })));
    }
    if facts.get("object_exists").and_then(Value::as_bool) != Some(true) {
        return Err(not_found(format!("Object '{object}' not found"))
            .with_hint("Run scene.inspect to list object names.")
            .with_details(json!({
                "object": object,
                "available": facts.get("object_names").cloned().unwrap_or_default(),
            })));
    }
    let object_type = facts
        .get("object_type")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    if face_indices.is_some() && object_type != "MESH" {
        return Err(super::nodegraph::invalid_state(format!(
            "face_indices requires a mesh object; '{object}' is {object_type}"
        ))
        .with_hint("Assign whole-object materials on non-mesh objects.")
        .with_details(json!({"object": object, "type": object_type})));
    }
    if facts.get("has_slots").and_then(Value::as_bool) != Some(true) {
        return Err(super::nodegraph::invalid_state(format!(
            "Object '{object}' ({object_type}) does not support material slots"
        ))
        .with_hint("Only mesh/curve/text-style objects carry material slots.")
        .with_details(json!({"object": object, "type": object_type})));
    }
    if let Some(indices) = &face_indices {
        let polygon_count = facts
            .get("polygons")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let invalid: Vec<i64> = indices
            .iter()
            .copied()
            .filter(|i| *i < 0 || *i >= polygon_count)
            .collect();
        if !invalid.is_empty() {
            return Err(validation(format!(
                "face_indices out of range for '{object}' ({polygon_count} polygons)"
            ))
            .with_hint("Use scene.object_inspect to list polygon counts before painting faces.")
            .with_details(json!({
                "object": object,
                "invalid_indices": invalid,
                "polygon_count": polygon_count,
            })));
        }
    }

    let payload = json!({
        "material": material,
        "object": object,
        "slot_index": slot_index,
        "face_indices": face_indices,
    });
    run_bpy(ctx.engine, &payload, ASSIGN_BODY)
}

pub fn handle_list(ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    run_bpy(ctx.engine, &json!({}), LIST_BODY)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("material.create", handle_create);
    reg.register("material.assign", handle_assign);
    reg.register("material.list", handle_list);
}
