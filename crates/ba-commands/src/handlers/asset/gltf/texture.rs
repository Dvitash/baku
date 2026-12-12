//! Images and textures for glTF: a ShaderNodeTexImage node becomes image bytes, a sampler, a
//! texture and a textureInfo.
//!
//! Bytes come from the image's file when it exists (resolved like `bpy.path.abspath`, so `//...`
//! is relative to the .blend), or from packed/generated pixels re-encoded as PNG. A file is used
//! untouched when no channel rewrite is needed; otherwise its pixels are decoded, packed into the
//! channels glTF expects, and written as PNG. The channel sets are:
//!
//! - rgb: base color, opaque
//! - rgba: base color with alpha (always PNG)
//! - normal: tangent-space normal data, non-color
//! - roughness: source red -> green, blue = 1
//! - metallic: source red -> blue, green = 1
//! - orm: packed occlusion/roughness/metallic, non-color
//!
//! Texture objects (sampler + source) are shared between materials that reference the same image.

use super::{Doc, R, Result};
use image::ImageEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

/// How a glTF texture consumes the channels of its source image.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Channels {
    Rgb,
    Rgba,
    Normal,
    Roughness,
    Metallic,
    Orm,
}

impl Channels {
    fn parse(name: &str) -> Result<Self> {
        match name {
            "rgb" => Ok(Self::Rgb),
            "rgba" => Ok(Self::Rgba),
            "normal" => Ok(Self::Normal),
            "roughness" => Ok(Self::Roughness),
            "metallic" => Ok(Self::Metallic),
            "orm" => Ok(Self::Orm),
            other => Err(format!(
                "unknown texture channel set '{other}' (expected rgb, rgba, normal, roughness, metallic or orm)"
            )),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Rgb => "rgb",
            Self::Rgba => "rgba",
            Self::Normal => "normal",
            Self::Roughness => "roughness",
            Self::Metallic => "metallic",
            Self::Orm => "orm",
        }
    }

    /// Whether the layout differs from the source's R, G, B, A order.
    fn rewrite(self) -> bool {
        matches!(self, Self::Roughness | Self::Metallic)
    }

    /// Data textures are linear values, not color, and are written without an sRGB transfer.
    fn is_data(self) -> bool {
        matches!(
            self,
            Self::Normal | Self::Roughness | Self::Metallic | Self::Orm
        )
    }
}

/// Write the image, texture and sampler for an image texture node and return its `textureInfo`.
/// A node without an image has no texture, reported as JSON null.
pub(super) fn write(doc: &mut Doc, node: R, channels: &str) -> Result<Value> {
    let channels = Channels::parse(channels)?;
    let idname = node.string("bl_idname")?;
    if idname != "ShaderNodeTexImage" {
        return Err(format!(
            "texture::write expects a ShaderNodeTexImage node, got '{idname}'"
        ));
    }
    let name = node.string("name")?;
    let projection = node.string("projection")?;
    if projection != "FLAT" {
        doc.warnings.push(format!(
            "image texture node '{name}': {projection} projection is exported as UV mapping"
        ));
    }
    let Some(image) = node.opt("image")? else {
        return Ok(Value::Null);
    };

    let source = match image_index(doc, &image, channels) {
        Ok(index) => index,
        Err(error) => {
            doc.warnings
                .push(format!("image texture '{name}': {error}"));
            return Ok(Value::Null);
        }
    };
    info(doc, node, source)
}

fn info(doc: &mut Doc, node: R, source: usize) -> Result<Value> {
    let sampler = sampler(doc, &node)?;
    let transform = transform(doc, &node)?;
    let texture = texture_index(doc, source, sampler);

    let mut info = json!({ "index": texture });
    if let Some(transform) = transform {
        info["extensions"] = json!({ "KHR_texture_transform": transform });
    }
    Ok(info)
}

/// glTF shares a texture between base color and alpha, and between roughness
/// and metallic. When the inputs are separate images, match their resolutions
/// before copying the scalar map into its destination channel.
pub(super) fn combine(doc: &mut Doc, first: R, second: R, alpha: bool) -> Result<Value> {
    let left = first.ptr("image")?;
    let right = second.ptr("image")?;
    let key = format!("{}|{}|{alpha}", left.string("name")?, right.string("name")?);
    if let Some(&index) = doc.images.get(&key) {
        return info(doc, first, index);
    }
    let channels = if alpha {
        Channels::Rgb
    } else {
        Channels::Roughness
    };
    let (w, h, data) = pixel_rgba(&left, channels)?;
    let (w2, h2, data2) = pixel_rgba(&right, Channels::Metallic)?;
    let width = w.max(w2);
    let height = h.max(h2);
    let resize = |w, h, data| -> Result<image::RgbaImage> {
        let image = image::RgbaImage::from_raw(w, h, data).ok_or("invalid image dimensions")?;
        if (w, h) == (width, height) {
            return Ok(image);
        }
        Ok(image::imageops::resize(
            &image,
            width,
            height,
            image::imageops::FilterType::Triangle,
        ))
    };
    let mut output = resize(w, h, data)?;
    let other = resize(w2, h2, data2)?;
    for (dst, src) in output.pixels_mut().zip(other.pixels()) {
        if alpha {
            dst[3] = src[0];
        } else {
            *dst = image::Rgba([255, dst[0], src[0], 255]);
        }
    }
    let index = doc.image(&key, "image/png", encode_png(width, height, &output)?)?;
    info(doc, first, index)
}

/// The image index for these channels, encoded at most once per image and channel set.
fn image_index(doc: &mut Doc, image: &R, channels: Channels) -> Result<usize> {
    let filepath = image.string("filepath")?;
    let ident = if filepath.is_empty() {
        image.string("name")?
    } else {
        filepath
    };
    let colorspace = colorspace_name(image)?;
    let key = format!("{ident}|{}|{colorspace}", channels.label());
    if let Some(&index) = doc.images.get(&key) {
        return Ok(index);
    }
    let (mime, bytes) = gather(image, channels)?;
    doc.image(&key, mime, bytes)
}

fn gather(image: &R, channels: Channels) -> Result<(&'static str, Vec<u8>)> {
    let name = image.string("name")?;
    let source = image.string("source")?;
    if source == "TILED" {
        return Err(format!(
            "image '{name}' is a UDIM tile set; export its tiles as separate files first"
        ));
    }
    // A packed file is authoritative over a possibly stale file on disk, and its bytes are not
    // reachable through RNA, so those images go through pixels below. Generated and movie images
    // have no file of their own.
    let packed = image.opt("packed_file")?.is_some();
    let from_file = source == "FILE" || source == "SEQUENCE";
    let file = if !from_file || image.boolean("is_dirty")? || packed {
        None
    } else {
        read_file(&image.string("filepath")?)
    };

    if let Some(bytes) = &file {
        let mime = sniff(bytes);
        let passthrough = match mime {
            Some("image/png") => !channels.rewrite(),
            Some("image/jpeg") => {
                matches!(channels, Channels::Rgb | Channels::Normal | Channels::Orm)
            }
            _ => false,
        };
        if passthrough {
            return Ok((mime.unwrap(), bytes.clone()));
        }
    }

    let decoded = file.as_deref().and_then(decode_rgba);
    let (width, height, rgba) = match decoded {
        Some(decoded) => decoded,
        None => pixel_rgba(image, channels)?,
    };
    let packed = pack(&rgba, channels);
    Ok(("image/png", encode_png(width, height, &packed)?))
}

fn colorspace_name(image: &R) -> Result<String> {
    image.ptr("colorspace_settings")?.string("name")
}

/// `bpy.path.abspath` for the cases an image filepath uses: `//` against the .blend's folder,
/// absolute paths as they are, and a plain relative path against the .blend as well.
fn resolve(blend: &str, filepath: &str) -> PathBuf {
    if let Some(relative) = filepath.strip_prefix("//") {
        let base = Path::new(blend).parent().unwrap_or(Path::new(""));
        return base.join(relative);
    }
    let path = Path::new(filepath);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    Path::new(blend)
        .parent()
        .map(|base| base.join(path))
        .unwrap_or_else(|| path.to_path_buf())
}

fn read_file(filepath: &str) -> Option<Vec<u8>> {
    if filepath.is_empty() {
        return None;
    }
    let blend = R::data()
        .ok()
        .and_then(|data| data.string("filepath").ok())
        .unwrap_or_default();
    std::fs::read(resolve(&blend, filepath))
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else {
        None
    }
}

fn decode_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let decoded = image::load_from_memory(bytes).ok()?.to_rgba8();
    Some((decoded.width(), decoded.height(), decoded.into_raw()))
}

/// Pixels of a packed, generated or dirty image, as RGBA8 in the image file's encoding.
fn pixel_rgba(image: &R, channels: Channels) -> Result<(u32, u32, Vec<u8>)> {
    let name = image.string("name")?;
    // Reading the pixels loads the buffer, which the size and channel count describe.
    let pixels = image.pixels()?;
    let size = image.array("size")?;
    let width = size.first().copied().unwrap_or(0.0).max(0.0) as u32;
    let height = size.get(1).copied().unwrap_or(0.0).max(0.0) as u32;
    if width == 0 || height == 0 {
        return Err(format!("image '{name}' has no size"));
    }
    let source_channels = image.int("channels")?.max(0) as usize;
    if !matches!(source_channels, 1..=4) {
        return Err(format!(
            "image '{name}' has {source_channels} channels; expected 1 to 4"
        ));
    }
    let count = width as usize * height as usize * source_channels;
    if pixels.len() < count {
        return Err(format!(
            "image '{name}': expected {count} pixel values, got {}",
            pixels.len()
        ));
    }
    // Byte buffers already hold file-encoded values; float buffers are scene linear except for
    // data images, which stay raw.
    let to_srgb = !channels.is_data()
        && needs_srgb_encode(image.boolean("is_float")?, &colorspace_name(image)?);
    let transfer = |value: f32| {
        if to_srgb {
            linear_to_srgb(value)
        } else {
            value
        }
    };
    let mut rgba = vec![0_u8; width as usize * height as usize * 4];
    for (index, pixel) in pixels[..count].chunks_exact(source_channels).enumerate() {
        let (red, green, blue, alpha) = match source_channels {
            1 => (pixel[0], pixel[0], pixel[0], 1.0),
            2 => (pixel[0], pixel[0], pixel[0], pixel[1]),
            3 => (pixel[0], pixel[1], pixel[2], 1.0),
            _ => (pixel[0], pixel[1], pixel[2], pixel[3]),
        };
        // Blender's pixel array starts at the bottom left; PNG rows start at the top.
        let x = index % width as usize;
        let y = height as usize - 1 - index / width as usize;
        let index = y * width as usize + x;
        rgba[index * 4] = quantize(transfer(red));
        rgba[index * 4 + 1] = quantize(transfer(green));
        rgba[index * 4 + 2] = quantize(transfer(blue));
        rgba[index * 4 + 3] = quantize(alpha);
    }
    Ok((width, height, rgba))
}

fn needs_srgb_encode(is_float: bool, colorspace: &str) -> bool {
    match colorspace {
        "Non-Color" | "Raw" | "Utility - Raw" => false,
        name if !is_float && name.starts_with("sRGB") => false,
        _ => true,
    }
}

fn linear_to_srgb(value: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn quantize(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// Rearrange RGBA source channels into the layout the glTF texture expects.
fn pack(src: &[u8], channels: Channels) -> Vec<u8> {
    let count = src.len() / 4;
    let mut out = vec![255_u8; count * 4];
    match channels {
        Channels::Rgb | Channels::Normal | Channels::Orm => {
            for index in 0..count {
                out[index * 4..index * 4 + 3].copy_from_slice(&src[index * 4..index * 4 + 3]);
            }
        }
        Channels::Rgba => out.copy_from_slice(&src[..count * 4]),
        Channels::Roughness => {
            for index in 0..count {
                out[index * 4 + 1] = src[index * 4];
            }
        }
        Channels::Metallic => {
            for index in 0..count {
                out[index * 4 + 2] = src[index * 4];
            }
        }
    }
    out
}

fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Default, FilterType::Adaptive)
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|error| format!("PNG encoding failed: {error}"))?;
    Ok(out)
}

/// The sampler for this node's image sampling settings, shared by identical settings. The glTF
/// repeat wrap defaults need no explicit wrapS or wrapT.
fn sampler(doc: &mut Doc, node: &R) -> Result<Option<usize>> {
    let name = node.string("name")?;
    let interpolation = node.string("interpolation")?;
    if interpolation == "Cubic" {
        doc.warnings.push(format!(
            "image texture node '{name}': Cubic interpolation is exported as Linear"
        ));
    }
    let nearest = interpolation == "Closest";
    let mag_filter = if nearest { 9728 } else { 9729 };
    let min_filter = if nearest { 9984 } else { 9987 };
    let wrap = match node.string("extension")?.as_str() {
        "EXTEND" | "CLIP" => 33071,
        "MIRROR" => 33648,
        _ => 10497,
    };
    let mut value = json!({
        "magFilter": mag_filter,
        "minFilter": min_filter,
    });
    if wrap != 10497 {
        value["wrapS"] = json!(wrap);
        value["wrapT"] = json!(wrap);
    }
    if let Some(samplers) = doc.root.get("samplers").and_then(Value::as_array) {
        for (index, sampler) in samplers.iter().enumerate() {
            if sampler == &value {
                return Ok(Some(index));
            }
        }
    }
    Ok(Some(doc.push("samplers", value)))
}

/// The texture object for this image and sampler, shared when both already exist.
fn texture_index(doc: &mut Doc, source: usize, sampler: Option<usize>) -> usize {
    if let Some(textures) = doc.root.get("textures").and_then(Value::as_array) {
        for (index, texture) in textures.iter().enumerate() {
            let same_source = texture.get("source").and_then(Value::as_u64) == Some(source as u64);
            let same_sampler = texture
                .get("sampler")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                == sampler;
            if same_source && same_sampler {
                return index;
            }
        }
    }
    let mut texture = json!({ "source": source });
    if let Some(sampler) = sampler {
        texture["sampler"] = json!(sampler);
    }
    doc.push("textures", texture)
}

/// `KHR_texture_transform` from a Mapping node directly feeding the texture's Vector input.
fn transform(doc: &mut Doc, node: &R) -> Result<Option<Value>> {
    let inputs = node.ptr("inputs")?;
    let Some(vector) = inputs.named("Vector")? else {
        return Ok(None);
    };
    let links = vector.links()?;
    let Some(link) = links.first().copied() else {
        return Ok(None);
    };
    let mapping = link.ptr("from_socket")?.ptr("node")?;
    if mapping.string("bl_idname")? != "ShaderNodeMapping" {
        return Ok(None);
    }

    let name = node.string("name")?;
    let vector_type = mapping.string("vector_type")?;
    if !matches!(vector_type.as_str(), "POINT" | "TEXTURE" | "VECTOR") {
        doc.warnings.push(format!(
            "image texture node '{name}': Mapping type '{vector_type}' cannot be exported, texture transform skipped"
        ));
        return Ok(None);
    }

    let mapping_inputs = mapping.ptr("inputs")?;
    let location = socket_defaults(&mapping_inputs, "Location")?;
    let rotation = socket_defaults(&mapping_inputs, "Rotation")?;
    let scale = socket_defaults(&mapping_inputs, "Scale")?;
    if location.len() < 2 || rotation.len() < 3 || scale.len() < 2 {
        return Ok(None);
    }
    if rotation[0].abs() > 1e-6 || rotation[1].abs() > 1e-6 {
        doc.warnings.push(format!(
            "image texture node '{name}': only Z rotation can be exported as a texture transform"
        ));
        return Ok(None);
    }

    let mut offset = [location[0], location[1]];
    let mut angle = rotation[2];
    let mut factors = [scale[0], scale[1]];
    match vector_type.as_str() {
        "TEXTURE" => {
            // Invert the TRS mapping, which is only expressible for a Z rotation and uniform scale.
            if (angle.abs() > 1e-5 && (factors[0] - factors[1]).abs() > 1e-5)
                || factors[0].abs() < 1e-5
                || factors[1].abs() < 1e-5
            {
                doc.warnings.push(format!(
                    "image texture node '{name}': Mapping type TEXTURE cannot be inverted, texture transform skipped"
                ));
                return Ok(None);
            }
            let (sin, cos) = (-angle).sin_cos();
            let (x, y) = (-offset[0], -offset[1]);
            offset = [
                (cos * x - sin * y) / factors[0],
                (sin * x + cos * y) / factors[1],
            ];
            angle = -angle;
            factors = [1.0 / factors[0], 1.0 / factors[1]];
        }
        "VECTOR" => offset = [0.0, 0.0],
        _ => {}
    }

    // Blender's UV space to glTF's.
    let (sin, cos) = angle.sin_cos();
    let gltf_offset = [
        offset[0] - factors[1] * sin,
        1.0 - offset[1] - factors[1] * cos,
    ];
    let mut transform = Map::new();
    if gltf_offset.iter().any(|value| value.abs() > 1e-6) {
        transform.insert("offset".into(), json!(gltf_offset));
    }
    if angle.abs() > 1e-6 {
        transform.insert("rotation".into(), json!(angle));
    }
    if factors.iter().any(|value| (value - 1.0).abs() > 1e-6) {
        transform.insert("scale".into(), json!(factors));
    }
    if transform.is_empty() {
        return Ok(None);
    }
    doc.extension("KHR_texture_transform");
    Ok(Some(Value::Object(transform)))
}

fn socket_defaults(inputs: &R, name: &str) -> Result<Vec<f32>> {
    match inputs.named(name)? {
        Some(socket) => socket.array("default_value"),
        None => Ok(Vec::new()),
    }
}
