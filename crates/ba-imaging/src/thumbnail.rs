//! Fast thumbnails encoded as base64 PNG for MCP inline content (RS-02).

use base64::Engine as _;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder, RgbImage};
use std::path::Path;

/// Default resize filter used for thumbnails.
pub const THUMBNAIL_FILTER: image::imageops::FilterType = image::imageops::FilterType::Lanczos3;

/// PNG bytes for an RGB image, encoded with the fast profile used across
/// ba-imaging.
pub fn encode_png_rgb8(img: &RgbImage) -> Result<Vec<u8>, String> {
    let (width, height) = img.dimensions();
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(img.as_raw(), width, height, ExtendedColorType::Rgb8)
        .map_err(|e| format!("failed to encode PNG: {e}"))?;
    Ok(out)
}

/// Base64-encode arbitrary bytes with the standard alphabet and padding.
pub fn encode_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Resolve the target dimensions for a thumbnail: the longest side is capped at
/// max_dim while preserving aspect ratio. Images already within the cap are
/// never upscaled.
pub fn thumbnail_dimensions(width: u32, height: u32, max_dim: u32) -> Result<(u32, u32), String> {
    if max_dim == 0 {
        return Err("max_dim must be greater than 0".to_string());
    }
    if width == 0 || height == 0 {
        return Err(format!("image has an empty size ({width}x{height})"));
    }
    let longest = width.max(height);
    if longest <= max_dim {
        return Ok((width, height));
    }
    let scale = max_dim as f64 / longest as f64;
    let w = ((width as f64 * scale).round() as u32).max(1);
    let h = ((height as f64 * scale).round() as u32).max(1);
    Ok((w, h))
}

/// Load, downscale and return a thumbnail as an in-memory RGB image.
pub fn make_thumbnail_rgb8(path: &Path, max_dim: u32) -> Result<RgbImage, String> {
    let img = image::ImageReader::open(path)
        .map_err(|e| format!("failed to open image {}: {e}", path.display()))?
        .with_guessed_format()
        .map_err(|e| format!("failed to open image {}: {e}", path.display()))?
        .decode()
        .map_err(|e| format!("failed to open image {}: {e}", path.display()))?
        .to_rgb8();
    let (w, h) = img.dimensions();
    let (tw, th) = thumbnail_dimensions(w, h, max_dim)?;
    if (tw, th) == (w, h) {
        return Ok(img);
    }
    Ok(image::imageops::resize(&img, tw, th, THUMBNAIL_FILTER))
}

/// Width and height of an image file, read from its header.
pub fn image_dimensions(path: &Path) -> Result<(u32, u32), String> {
    image::image_dimensions(path)
        .map_err(|e| format!("failed to read image {}: {e}", path.display()))
}

/// Load an image and scale it to fit inside max_w x max_h, keeping its aspect
/// ratio (up or down; a contact-sheet cell centres the result).
pub fn fit_image_rgb8(path: &Path, max_w: u32, max_h: u32) -> Result<RgbImage, String> {
    if max_w == 0 || max_h == 0 {
        return Err("fit size must be greater than 0".to_string());
    }
    let img = image::open(path)
        .map_err(|e| format!("failed to open image {}: {e}", path.display()))?
        .to_rgb8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err(format!("image {} has an empty size", path.display()));
    }
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
    let tw = ((w as f64 * scale).round() as u32).clamp(1, max_w);
    let th = ((h as f64 * scale).round() as u32).clamp(1, max_h);
    if (tw, th) == (w, h) {
        return Ok(img);
    }
    Ok(image::imageops::resize(
        &img,
        tw,
        th,
        image::imageops::FilterType::Triangle,
    ))
}

/// Decode an encoded image (PNG, ...) into (width, height, top-down RGBA8).
pub fn decode_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("failed to decode image: {e}"))?
        .to_rgba8();
    let (w, h) = img.dimensions();
    Ok((w, h, img.into_raw()))
}

/// Load an image, downscale it so its longest side is at most max_dim, and
/// return PNG bytes.
pub fn make_thumbnail_png(path: &Path, max_dim: u32) -> Result<Vec<u8>, String> {
    let thumb = make_thumbnail_rgb8(path, max_dim)?;
    encode_png_rgb8(&thumb)
}

/// Load an image and return a base64-encoded PNG thumbnail. The returned string
/// is raw base64 (no data: prefix), ready for MCP ImageContent data.
pub fn make_thumbnail_base64(path: &Path, max_dim: u32) -> Result<String, String> {
    Ok(encode_base64(&make_thumbnail_png(path, max_dim)?))
}
