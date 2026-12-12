//! glTF materials: trace a shader graph from Material Output to Principled BSDF.
//!
//! Mirrors the parts of Blender's glTF exporter that drive a Principled surface:
//! PBR factors and packed textures, normal/occlusion, emission, alpha mode,
//! double sided, and the common KHR material extensions. Node groups and
//! reroutes are followed; vertices colors, UDIMs and animation pointers are not.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::texture;
use super::{Doc, R, Result};

const MAX_STEPS: usize = 64;
const MAX_DEPTH: usize = 16;

/// Writes one material into the document, cached by material name.
pub(super) fn write(doc: &mut Doc, mat: R) -> Result<usize> {
    let name = mat.string("name")?;
    if let Some(&index) = doc.materials.get(&name) {
        return Ok(index);
    }
    let value = gather(doc, mat, &name)?;
    let index = doc.push("materials", value);
    doc.materials.insert(name, index);
    Ok(index)
}

fn gather(doc: &mut Doc, mat: R, name: &str) -> Result<Value> {
    let tree = mat.opt("node_tree")?;
    let (principled, emission) = match tree {
        Some(tree) => surface_shaders(tree),
        None => (None, None),
    };

    let alpha = alpha_info(principled.and_then(|p| input(p, "Alpha")));
    let mut out = Map::new();
    if !name.is_empty() {
        out.insert("name".into(), json!(name));
    }

    let mut pbr = Map::new();
    let metallic_roughness = match principled {
        Some(p) => {
            base_color(doc, p, &alpha, &mut pbr)?;
            metal_rough(doc, p, &mut pbr)?
        }
        None => {
            if emission.is_some() {
                // An emission-only material has no diffuse component.
                pbr.insert("baseColorFactor".into(), json!([0.0, 0.0, 0.0, 1.0]));
            }
            None
        }
    };
    if !pbr.is_empty() {
        out.insert("pbrMetallicRoughness".into(), Value::Object(pbr));
    }

    if let Some(p) = principled {
        normal_texture(doc, p, name, &mut out)?;
        if let Some(tree) = tree {
            occlusion_texture(doc, tree, metallic_roughness.as_ref(), &mut out)?;
        }
    }

    let mut extensions = Map::new();
    if let Some(strength) = emission_factor(doc, principled, emission, &mut out)? {
        add_extension(
            doc,
            &mut extensions,
            "KHR_materials_emissive_strength",
            json!({ "emissiveStrength": strength }),
        );
    }
    material_extensions(doc, principled, name, &mut extensions)?;
    if !extensions.is_empty() {
        out.insert("extensions".into(), Value::Object(extensions));
    }

    if alpha.mode != AlphaMode::Opaque {
        out.insert("alphaMode".into(), json!(alpha.mode.as_str()));
        if alpha.mode == AlphaMode::Mask && (alpha.cutoff - 0.5).abs() > 1e-6 {
            out.insert("alphaCutoff".into(), json!(alpha.cutoff));
        }
    }
    if !mat.boolean("use_backface_culling").unwrap_or(false) {
        out.insert("doubleSided".into(), json!(true));
    }

    Ok(Value::Object(out))
}

fn surface_shaders(tree: R) -> (Option<R>, Option<R>) {
    let nodes = sockets(tree, "nodes");
    let mut output = None;
    let mut first_output = None;
    for node in &nodes {
        if node_kind(*node) != "ShaderNodeOutputMaterial" {
            continue;
        }
        if node.boolean("is_active_output").unwrap_or(false) {
            output = Some(*node);
            break;
        }
        if first_output.is_none() {
            first_output = Some(*node);
        }
    }

    let surface = output
        .or(first_output)
        .and_then(|node| input(node, "Surface"));
    let principled = surface.and_then(|socket| find_shader(socket, "ShaderNodeBsdfPrincipled"));
    let emission = surface.and_then(|socket| find_shader(socket, "ShaderNodeEmission"));
    if principled.is_some() || emission.is_some() || surface.is_some() {
        return (principled, emission);
    }

    // An unlinked output still has usable shader nodes; exporting the first one
    // is more useful than a blank material.
    let principled = nodes
        .iter()
        .copied()
        .find(|node| node_kind(*node) == "ShaderNodeBsdfPrincipled");
    let emission = nodes
        .iter()
        .copied()
        .find(|node| node_kind(*node) == "ShaderNodeEmission");
    (principled, emission)
}

fn find_shader(socket: R, want: &str) -> Option<R> {
    let mut pending = vec![socket];
    let mut seen = HashSet::new();
    for _ in 0..MAX_STEPS {
        let Some(socket) = pending.pop() else { break };
        let Some(feed) = trace_back(socket) else {
            continue;
        };
        if !seen.insert(feed.node.0.to_bits()) {
            continue;
        }
        if node_kind(feed.node) == want {
            return Some(feed.node);
        }
        for input in sockets(feed.node, "inputs") {
            if sock_type(input) == "SHADER" && is_linked(input) {
                pending.push(input);
            }
        }
    }
    None
}

/// The output socket feeding a socket, following reroutes and node groups.
struct Feed {
    node: R,
    socket: R,
}

fn trace_back(mut socket: R) -> Option<Feed> {
    let mut groups: Vec<R> = Vec::new();
    for _ in 0..MAX_STEPS {
        if !is_linked(socket) {
            return None;
        }
        let link = socket.links().ok()?.into_iter().next()?;
        let node = link.ptr("from_node").ok()?;
        let from_socket = link.ptr("from_socket").ok()?;

        match node_kind(node).as_str() {
            "NodeReroute" => {
                socket = input_at(node, 0)?;
            }
            "ShaderNodeGroup" => {
                let index = sockets(node, "outputs")
                    .iter()
                    .position(|output| output.0 == from_socket.0)?;
                let tree = node.opt("node_tree").ok()??;
                let output = sockets(tree, "nodes")
                    .into_iter()
                    .find(|candidate| node_kind(*candidate) == "NodeGroupOutput")?;
                socket = input_at(output, index)?;
                groups.push(node);
            }
            "NodeGroupInput" => {
                let index = sockets(node, "outputs")
                    .iter()
                    .position(|output| output.0 == from_socket.0)?;
                let group = groups.pop()?;
                socket = input_at(group, index)?;
            }
            _ => {
                return Some(Feed {
                    node,
                    socket: from_socket,
                });
            }
        }
    }
    None
}

fn find_texture(socket: R) -> Option<R> {
    let mut pending = vec![socket];
    let mut seen = HashSet::new();
    for _ in 0..MAX_STEPS {
        let Some(socket) = pending.pop() else { break };
        let Some(feed) = trace_back(socket) else {
            continue;
        };
        if !seen.insert(feed.node.0.to_bits()) {
            continue;
        }
        if node_kind(feed.node) == "ShaderNodeTexImage"
            && feed.node.opt("image").ok().flatten().is_some()
        {
            return Some(feed.node);
        }
        for input in sockets(feed.node, "inputs") {
            if sock_type(input) != "SHADER" && is_linked(input) {
                pending.push(input);
            }
        }
    }
    None
}

fn find_back(socket: R, want: &str) -> Option<R> {
    let mut pending = vec![socket];
    let mut seen = HashSet::new();
    for _ in 0..MAX_STEPS {
        let Some(socket) = pending.pop() else { break };
        let Some(feed) = trace_back(socket) else {
            continue;
        };
        if !seen.insert(feed.node.0.to_bits()) {
            continue;
        }
        if node_kind(feed.node) == want {
            return Some(feed.node);
        }
        for input in sockets(feed.node, "inputs") {
            if sock_type(input) != "SHADER" && is_linked(input) {
                pending.push(input);
            }
        }
    }
    None
}

fn node_kind(node: R) -> String {
    node.string("bl_idname").unwrap_or_default()
}

fn sock_type(socket: R) -> String {
    socket.string("type").unwrap_or_default()
}

fn is_linked(socket: R) -> bool {
    socket.boolean("is_linked").unwrap_or(false)
}

fn sockets(node: R, property: &str) -> Vec<R> {
    node.ptr(property)
        .ok()
        .and_then(|collection| collection.items().ok())
        .unwrap_or_default()
}

fn input(node: R, name: &str) -> Option<R> {
    node.ptr("inputs").ok()?.named(name).ok()?
}

fn input_id(node: R, identifier: &str) -> Option<R> {
    sockets(node, "inputs").into_iter().find(|socket| {
        socket
            .string("identifier")
            .is_ok_and(|value| value == identifier)
    })
}

fn input_at(node: R, index: usize) -> Option<R> {
    node.ptr("inputs").ok()?.at(index).ok()
}

fn unlinked_num(socket: R) -> Option<f32> {
    if is_linked(socket) {
        None
    } else {
        socket.num("default_value").ok()
    }
}

fn const_input(node: R, index: usize) -> Option<f32> {
    unlinked_num(input_at(node, index)?)
}

/// A constant value, or the constant of a value-times-factor math node.
fn scalar_of(socket: R) -> Option<f32> {
    if !is_linked(socket) {
        return socket.num("default_value").ok();
    }
    let feed = trace_back(socket)?;
    match node_kind(feed.node).as_str() {
        "ShaderNodeValue" => feed.socket.num("default_value").ok(),
        "ShaderNodeMath" => {
            if feed.node.string("operation").ok().as_deref() != Some("MULTIPLY") {
                return None;
            }
            match (const_input(feed.node, 0), const_input(feed.node, 1)) {
                (Some(a), Some(b)) => Some(a * b),
                (Some(value), None) | (None, Some(value)) => Some(value),
                (None, None) => None,
            }
        }
        _ => None,
    }
}

fn default_color(socket: R) -> Option<[f32; 3]> {
    let value = socket.array("default_value").ok()?;
    Some([
        *value.first().unwrap_or(&0.0),
        *value.get(1).unwrap_or(&0.0),
        *value.get(2).unwrap_or(&0.0),
    ])
}

/// A constant color, or the constant color multiplied into a texture.
fn color_of(socket: R) -> Option<[f32; 3]> {
    color_at(socket, 0)
}

fn color_at(socket: R, depth: usize) -> Option<[f32; 3]> {
    if depth > MAX_DEPTH {
        return None;
    }
    if !is_linked(socket) {
        return default_color(socket);
    }
    let feed = trace_back(socket)?;
    match node_kind(feed.node).as_str() {
        "ShaderNodeRGB" => default_color(feed.socket),
        "ShaderNodeValue" => feed
            .socket
            .num("default_value")
            .ok()
            .map(|value| [value, value, value]),
        "ShaderNodeMix" => {
            if feed.node.string("data_type").ok().as_deref() != Some("RGBA")
                || feed.node.string("blend_type").ok().as_deref() != Some("MULTIPLY")
            {
                return None;
            }
            let a = input_id(feed.node, "A_Color")?;
            let b = input_id(feed.node, "B_Color")?;
            color_at(a, depth + 1).or_else(|| color_at(b, depth + 1))
        }
        "ShaderNodeMixRGB" => {
            if feed.node.string("blend_type").ok().as_deref() != Some("MULTIPLY") {
                return None;
            }
            let a = input(feed.node, "Color1")?;
            let b = input(feed.node, "Color2")?;
            color_at(a, depth + 1).or_else(|| color_at(b, depth + 1))
        }
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AlphaMode {
    Opaque,
    Mask,
    Blend,
}

impl AlphaMode {
    fn as_str(self) -> &'static str {
        match self {
            AlphaMode::Opaque => "OPAQUE",
            AlphaMode::Mask => "MASK",
            AlphaMode::Blend => "BLEND",
        }
    }
}

struct Alpha {
    mode: AlphaMode,
    cutoff: f32,
    factor: f32,
}

fn alpha_info(socket: Option<R>) -> Alpha {
    let Some(socket) = socket else {
        return Alpha {
            mode: AlphaMode::Opaque,
            cutoff: 0.5,
            factor: 1.0,
        };
    };
    if !is_linked(socket) {
        let value = socket.num("default_value").unwrap_or(1.0);
        let mode = if value >= 1.0 {
            AlphaMode::Opaque
        } else if value <= 0.0 {
            AlphaMode::Mask
        } else {
            AlphaMode::Blend
        };
        return Alpha {
            mode,
            cutoff: 0.5,
            factor: value,
        };
    }
    if let Some(cutoff) = alpha_cutoff(socket) {
        return Alpha {
            mode: AlphaMode::Mask,
            cutoff,
            factor: scalar_of(socket).unwrap_or(1.0),
        };
    }
    Alpha {
        mode: AlphaMode::Blend,
        cutoff: 0.5,
        factor: scalar_of(socket).unwrap_or(1.0),
    }
}

/// Detects the alpha greater-than-cutoff node idioms: round, greater/less than,
/// and one minus a less-than comparison.
fn alpha_cutoff(socket: R) -> Option<f32> {
    let feed = trace_back(socket)?;
    if node_kind(feed.node) != "ShaderNodeMath" {
        return None;
    }
    let operation = feed.node.string("operation").ok()?;
    match operation.as_str() {
        "ROUND" => Some(0.5),
        "GREATER_THAN" => const_input(feed.node, 1),
        "LESS_THAN" => const_input(feed.node, 0),
        "SUBTRACT" => {
            if const_input(feed.node, 0)? != 1.0 {
                return None;
            }
            let inner = trace_back(input_at(feed.node, 1)?)?;
            if node_kind(inner.node) != "ShaderNodeMath" {
                return None;
            }
            match inner.node.string("operation").ok()?.as_str() {
                "LESS_THAN" => const_input(inner.node, 0),
                "GREATER_THAN" => const_input(inner.node, 1),
                _ => None,
            }
        }
        _ => None,
    }
}

fn base_color(
    doc: &mut Doc,
    principled: R,
    alpha: &Alpha,
    pbr: &mut Map<String, Value>,
) -> Result<()> {
    let base = input(principled, "Base Color").or_else(|| input(principled, "BaseColor"));
    let alpha_socket = input(principled, "Alpha");
    let base_texture = base.and_then(find_texture);
    let alpha_texture = alpha_socket.and_then(find_texture);
    let texture = match (base_texture, alpha_texture) {
        (Some(base), Some(alpha)) if !same_image(base, alpha) => {
            texture::combine(doc, base, alpha, true)?
        }
        (Some(base), None) => texture::write(doc, base, "rgb")?,
        (_, Some(node)) => texture::write(doc, node, "rgba")?,
        _ => Value::Null,
    };
    if !texture.is_null() {
        pbr.insert("baseColorTexture".into(), texture);
    }

    let color = base
        .and_then(color_of)
        .unwrap_or([1.0, 1.0, 1.0])
        .map(|channel| channel.clamp(0.0, 1.0));
    let factor = alpha.factor.clamp(0.0, 1.0);
    if color != [1.0, 1.0, 1.0] || factor != 1.0 {
        pbr.insert(
            "baseColorFactor".into(),
            json!([color[0], color[1], color[2], factor]),
        );
    }
    Ok(())
}

fn metal_rough(
    doc: &mut Doc,
    principled: R,
    pbr: &mut Map<String, Value>,
) -> Result<Option<(R, Value)>> {
    let metallic_socket = input(principled, "Metallic");
    let roughness_socket = input(principled, "Roughness");
    let metallic = metallic_socket.and_then(scalar_of);
    let roughness = roughness_socket.and_then(scalar_of);
    let metallic_texture = metallic_socket.and_then(find_texture);
    let roughness_texture = roughness_socket.and_then(find_texture);

    let texture = match (metallic_texture, roughness_texture) {
        (Some(metal), Some(rough)) if !same_image(metal, rough) => {
            Some((rough, texture::combine(doc, rough, metal, false)?))
        }
        (Some(metal), Some(_)) => Some((metal, texture::write(doc, metal, "orm")?)),
        (Some(metal), None) => Some((metal, texture::write(doc, metal, "metallic")?)),
        (None, Some(rough)) => Some((rough, texture::write(doc, rough, "roughness")?)),
        _ => None,
    }
    .filter(|(_, info)| !info.is_null());
    if let Some((_, value)) = &texture {
        pbr.insert("metallicRoughnessTexture".into(), value.clone());
    }
    if let Some(value) = metallic
        && (value - 1.0).abs() > 1e-6
    {
        pbr.insert("metallicFactor".into(), json!(value));
    }
    if let Some(value) = roughness
        && (value - 1.0).abs() > 1e-6
    {
        pbr.insert("roughnessFactor".into(), json!(value));
    }
    Ok(texture)
}

fn same_image(a: R, b: R) -> bool {
    if a.0 == b.0 {
        return true;
    }
    match (a.opt("image").ok().flatten(), b.opt("image").ok().flatten()) {
        (Some(a), Some(b)) => a.0 == b.0,
        _ => false,
    }
}

fn normal_texture(
    doc: &mut Doc,
    principled: R,
    name: &str,
    out: &mut Map<String, Value>,
) -> Result<()> {
    let Some(socket) = input(principled, "Normal") else {
        return Ok(());
    };
    if !is_linked(socket) {
        return Ok(());
    }
    let (texture, scale, bump) = normal_of(socket);
    if bump {
        doc.warnings.push(format!(
            "material {name}: bump mapping is not exported as a normal texture"
        ));
        return Ok(());
    }
    let Some(node) = texture else {
        return Ok(());
    };
    let mut info = texture::write(doc, node, "normal")?;
    if info.is_null() {
        return Ok(());
    }
    if let Some(scale) = scale
        && (scale - 1.0).abs() > 1e-6
    {
        info["scale"] = json!(scale);
    }
    out.insert("normalTexture".into(), info);
    Ok(())
}

fn normal_of(socket: R) -> (Option<R>, Option<f32>, bool) {
    if let Some(map) = find_back(socket, "ShaderNodeNormalMap") {
        let texture = input(map, "Color").and_then(find_texture);
        let scale = input(map, "Strength").and_then(scalar_of);
        return (texture, scale, false);
    }
    if find_back(socket, "ShaderNodeBump").is_some() {
        return (None, None, true);
    }
    (find_texture(socket), None, false)
}

fn occlusion_texture(
    doc: &mut Doc,
    tree: R,
    metallic_roughness: Option<&(R, Value)>,
    out: &mut Map<String, Value>,
) -> Result<()> {
    let Some(socket) = gltf_occlusion(tree) else {
        return Ok(());
    };
    let Some(node) = find_texture(socket) else {
        return Ok(());
    };
    let info = match metallic_roughness {
        Some((used, info)) if same_image(*used, node) => info.clone(),
        _ => texture::write(doc, node, "orm")?,
    };
    if !info.is_null() {
        out.insert("occlusionTexture".into(), info);
    }
    Ok(())
}

/// The Occlusion input of the glTF Material Output settings node group.
fn gltf_occlusion(tree: R) -> Option<R> {
    for node in sockets(tree, "nodes") {
        if node_kind(node) != "ShaderNodeGroup" {
            continue;
        }
        let Some(subtree) = node.opt("node_tree").ok().flatten() else {
            continue;
        };
        let name = subtree.string("name").unwrap_or_default();
        if (name == "glTF Settings" || name.starts_with("glTF Material Output"))
            && let Some(socket) = input(node, "Occlusion")
        {
            return Some(socket);
        }
    }
    None
}

fn emission_factor(
    doc: &mut Doc,
    principled: Option<R>,
    emission: Option<R>,
    out: &mut Map<String, Value>,
) -> Result<Option<f32>> {
    let (color, strength) = if let Some(node) = emission {
        (input(node, "Color"), input(node, "Strength"))
    } else if let Some(node) = principled {
        (
            input(node, "Emission Color").or_else(|| input(node, "Emission")),
            input(node, "Emission Strength"),
        )
    } else {
        (None, None)
    };
    let Some(socket) = color else {
        return Ok(None);
    };

    let texture = find_texture(socket);
    let strength = strength.and_then(scalar_of).unwrap_or(1.0).max(0.0);
    let base = color_of(socket).unwrap_or(if texture.is_some() {
        [1.0, 1.0, 1.0]
    } else {
        [0.0, 0.0, 0.0]
    });
    let mut factor = base.map(|value| (value * strength).max(0.0));
    let peak = factor.iter().copied().fold(0.0_f32, f32::max);
    let mut extension = None;
    if peak > 1.0 {
        extension = Some(peak);
        factor = factor.map(|value| value / peak);
    }
    if factor.iter().any(|value| *value > 0.0) {
        out.insert(
            "emissiveFactor".into(),
            json!([factor[0], factor[1], factor[2]]),
        );
    }
    if let Some(node) = texture {
        let info = texture::write(doc, node, "rgb")?;
        if !info.is_null() {
            out.insert("emissiveTexture".into(), info);
            if factor.iter().all(|value| *value <= 0.0) {
                out.insert("emissiveFactor".into(), json!([1.0, 1.0, 1.0]));
            }
        }
    }
    Ok(extension)
}

fn material_extensions(
    doc: &mut Doc,
    principled: Option<R>,
    name: &str,
    extensions: &mut Map<String, Value>,
) -> Result<()> {
    let Some(principled) = principled else {
        return Ok(());
    };
    transmission(doc, principled, extensions)?;
    clearcoat(doc, principled, extensions)?;
    sheen(doc, principled, extensions)?;
    specular(doc, principled, extensions);
    ior(doc, principled, name, extensions);
    Ok(())
}

fn transmission(doc: &mut Doc, principled: R, extensions: &mut Map<String, Value>) -> Result<()> {
    let Some(socket) = input(principled, "Transmission Weight") else {
        return Ok(());
    };
    let linked = is_linked(socket);
    let factor = scalar_of(socket);
    if !linked && !factor.is_some_and(|value| value != 0.0) {
        return Ok(());
    }

    let texture = find_texture(socket);
    let mut extension = Map::new();
    let value = if texture.is_some() {
        factor.unwrap_or(1.0)
    } else {
        factor.unwrap_or(0.0)
    };
    if value != 0.0 || texture.is_some() {
        extension.insert("transmissionFactor".into(), json!(value));
    }
    if let Some(node) = texture {
        let info = texture::write(doc, node, "orm")?;
        if !info.is_null() {
            extension.insert("transmissionTexture".into(), info);
        }
    }
    if !extension.is_empty() {
        add_extension(
            doc,
            extensions,
            "KHR_materials_transmission",
            Value::Object(extension),
        );
    }
    Ok(())
}

fn clearcoat(doc: &mut Doc, principled: R, extensions: &mut Map<String, Value>) -> Result<()> {
    let Some(socket) = input(principled, "Coat Weight") else {
        return Ok(());
    };
    let linked = is_linked(socket);
    let factor = scalar_of(socket);
    if !linked && !factor.is_some_and(|value| value != 0.0) {
        return Ok(());
    }

    let texture = find_texture(socket);
    let mut extension = Map::new();
    let value = if texture.is_some() {
        factor.unwrap_or(1.0)
    } else {
        factor.unwrap_or(0.0)
    };
    if value != 0.0 || texture.is_some() {
        extension.insert("clearcoatFactor".into(), json!(value));
    }
    if let Some(node) = texture {
        let info = texture::write(doc, node, "orm")?;
        if !info.is_null() {
            extension.insert("clearcoatTexture".into(), info);
        }
    }
    if let Some(roughness) = input(principled, "Coat Roughness") {
        let value = scalar_of(roughness).unwrap_or(0.03);
        if (value - 0.03).abs() > 1e-6 {
            extension.insert("clearcoatRoughnessFactor".into(), json!(value));
        }
        if let Some(node) = find_texture(roughness) {
            let info = texture::write(doc, node, "orm")?;
            if !info.is_null() {
                extension.insert("clearcoatRoughnessTexture".into(), info);
            }
        }
    }
    if let Some(normal) = input(principled, "Coat Normal") {
        let (texture, scale, bump) = normal_of(normal);
        if !bump && let Some(node) = texture {
            let mut info = texture::write(doc, node, "normal")?;
            if !info.is_null() {
                if let Some(scale) = scale
                    && (scale - 1.0).abs() > 1e-6
                {
                    info["scale"] = json!(scale);
                }
                extension.insert("clearcoatNormalTexture".into(), info);
            }
        }
    }
    if !extension.is_empty() {
        add_extension(
            doc,
            extensions,
            "KHR_materials_clearcoat",
            Value::Object(extension),
        );
    }
    Ok(())
}

fn sheen(doc: &mut Doc, principled: R, extensions: &mut Map<String, Value>) -> Result<()> {
    let Some(weight) = input(principled, "Sheen Weight") else {
        return Ok(());
    };
    let linked = is_linked(weight);
    if !linked && !scalar_of(weight).is_some_and(|value| value != 0.0) {
        return Ok(());
    }

    let mut extension = Map::new();
    if let Some(tint) = input(principled, "Sheen Tint") {
        let color = color_of(tint).unwrap_or([1.0, 1.0, 1.0]);
        if color.iter().any(|channel| *channel > 0.0) {
            extension.insert(
                "sheenColorFactor".into(),
                json!([color[0], color[1], color[2]]),
            );
        }
        if let Some(node) = find_texture(tint) {
            let info = texture::write(doc, node, "rgb")?;
            if !info.is_null() {
                extension.insert("sheenColorTexture".into(), info);
            }
        }
    }
    if let Some(roughness) = input(principled, "Sheen Roughness") {
        let value = scalar_of(roughness).unwrap_or(0.5);
        if value != 0.0 {
            extension.insert("sheenRoughnessFactor".into(), json!(value));
        }
    }
    if !extension.is_empty() {
        add_extension(
            doc,
            extensions,
            "KHR_materials_sheen",
            Value::Object(extension),
        );
    }
    Ok(())
}

/// Specular level 0.5 in Blender is the glTF default of 1.0.
fn specular(doc: &mut Doc, principled: R, extensions: &mut Map<String, Value>) {
    let (Some(level), Some(tint)) = (
        input(principled, "Specular IOR Level"),
        input(principled, "Specular Tint"),
    ) else {
        return;
    };
    let factor = scalar_of(level).unwrap_or(0.5) * 2.0;
    let mut color = color_of(tint).unwrap_or([1.0, 1.0, 1.0]);
    let mut extension = Map::new();
    if factor < 1.0 {
        extension.insert("specularFactor".into(), json!(factor.max(0.0)));
    } else if factor > 1.0 {
        color = color.map(|channel| channel * factor);
    }
    if color != [1.0, 1.0, 1.0] {
        extension.insert(
            "specularColorFactor".into(),
            json!([color[0], color[1], color[2]]),
        );
    }
    if !extension.is_empty() {
        add_extension(
            doc,
            extensions,
            "KHR_materials_specular",
            Value::Object(extension),
        );
    }
}

fn ior(doc: &mut Doc, principled: R, name: &str, extensions: &mut Map<String, Value>) {
    let needed = extensions.contains_key("KHR_materials_transmission")
        || extensions.contains_key("KHR_materials_specular")
        || extensions.contains_key("KHR_materials_volume");
    if !needed {
        return;
    }
    let Some(socket) = input(principled, "IOR") else {
        return;
    };
    if is_linked(socket) {
        doc.warnings
            .push(format!("material {name}: a linked IOR is not exported"));
        return;
    }
    let value = scalar_of(socket).unwrap_or(1.5);
    if (value - 1.5).abs() <= 1e-6 {
        return;
    }
    add_extension(
        doc,
        extensions,
        "KHR_materials_ior",
        json!({ "ior": value }),
    );
}

fn add_extension(doc: &mut Doc, extensions: &mut Map<String, Value>, name: &str, value: Value) {
    doc.extension(name);
    extensions.insert(name.to_string(), value);
}
