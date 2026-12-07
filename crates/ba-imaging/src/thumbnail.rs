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

/// PNG bytes for row-major, top-down RGBA8 pixels. `with_alpha = false` writes
/// RGB8 and drops the alpha channel (the format non-transparent renders expect).
pub fn encode_png_rgba8(
    width: u32,
    height: u32,
    rgba: &[u8],
    with_alpha: bool,
) -> Result<Vec<u8>, String> {
    if rgba.len() != width as usize * height as usize * 4 {
        return Err(format!(
            "RGBA buffer has {} bytes for a {width}x{height} image",
            rgba.len()
        ));
    }
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive);
    if with_alpha {
        encoder
            .write_image(rgba, width, height, ExtendedColorType::Rgba8)
            .map_err(|e| format!("failed to encode PNG: {e}"))?;
    } else {
        let rgb: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[1], px[2]])
            .collect();
        encoder
            .write_image(&rgb, width, height, ExtendedColorType::Rgb8)
            .map_err(|e| format!("failed to encode PNG: {e}"))?;
    }
    Ok(out)
}

/// Box-filter downscale of top-down RGBA8 pixels so the longest side is at most
/// `max_dim`, preserving the aspect ratio; upscaling and `max_dim == 0` are
/// no-ops. Returns the new width, height and pixels.
pub fn downscale_rgba8(width: u32, height: u32, rgba: &[u8], max_dim: u32) -> (u32, u32, Vec<u8>) {
    if width == 0 || height == 0 || max_dim == 0 || width.max(height) <= max_dim {
        return (width, height, rgba.to_vec());
    }
    let scale = max_dim as f64 / width.max(height) as f64;
    let nw = ((width as f64 * scale).round() as u32).max(1);
    let nh = ((height as f64 * scale).round() as u32).max(1);
    let mut out = vec![0u8; nw as usize * nh as usize * 4];
    for dy in 0..nh {
        let sy0 = (dy as u64 * height as u64 / nh as u64) as u32;
        let sy1 = (((dy as u64 + 1) * height as u64 / nh as u64) as u32)
            .max(sy0 + 1)
            .min(height);
        for dx in 0..nw {
            let sx0 = (dx as u64 * width as u64 / nw as u64) as u32;
            let sx1 = (((dx as u64 + 1) * width as u64 / nw as u64) as u32)
                .max(sx0 + 1)
                .min(width);
            let mut acc = [0u64; 4];
            let mut count = 0u64;
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let si = (sy as usize * width as usize + sx as usize) * 4;
                    for (channel, sum) in acc.iter_mut().enumerate() {
                        *sum += rgba[si + channel] as u64;
                    }
                    count += 1;
                }
            }
            let count = count.max(1);
            let di = (dy as usize * nw as usize + dx as usize) * 4;
            for (channel, value) in out[di..di + 4].iter_mut().enumerate() {
                *value = (acc[channel] / count) as u8;
            }
        }
    }
    (nw, nh, out)
}

/// Decode a Blender TARGA/TARGA_RAW file (24/32-bit uncompressed or RLE) into
/// top-down RGBA8: (width, height, pixels).
pub fn decode_tga(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let u16_le = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    if bytes.len() < 18 {
        return Err("TGA file is shorter than its 18-byte header".to_string());
    }
    let id_len = bytes[0] as usize;
    if bytes[1] != 0 {
        return Err("TGA color-mapped images are not supported".to_string());
    }
    let image_type = bytes[2];
    let width = u16_le(12) as u32;
    let height = u16_le(14) as u32;
    let bpp = bytes[16];
    let descriptor = bytes[17];
    if width == 0 || height == 0 {
        return Err("TGA image has zero width or height".to_string());
    }
    if bpp != 24 && bpp != 32 {
        return Err(format!(
            "Unsupported TGA bit depth {} (expected 24 or 32)",
            bpp
        ));
    }
    let bytes_pp = (bpp / 8) as usize;
    let mut offset = 18 + id_len;
    let total = width as usize * height as usize;
    let mut pixels = vec![0u8; total * bytes_pp];

    match image_type {
        2 => {
            let needed = total * bytes_pp;
            if bytes.len() < offset + needed {
                return Err(format!(
                    "TGA pixel data truncated: need {} bytes, have {}",
                    needed,
                    bytes.len().saturating_sub(offset)
                ));
            }
            pixels.copy_from_slice(&bytes[offset..offset + needed]);
        }
        10 => {
            let mut written = 0usize;
            while written < total {
                if offset >= bytes.len() {
                    return Err("TGA RLE stream ended early".to_string());
                }
                let packet = bytes[offset];
                offset += 1;
                let count = (packet & 0x7F) as usize + 1;
                let run = packet & 0x80 != 0;
                if written + count > total {
                    return Err("TGA RLE packet overruns the image".to_string());
                }
                if run {
                    if offset + bytes_pp > bytes.len() {
                        return Err("TGA RLE run is truncated".to_string());
                    }
                    let value = &bytes[offset..offset + bytes_pp];
                    for _ in 0..count {
                        pixels[written * bytes_pp..(written + 1) * bytes_pp].copy_from_slice(value);
                        written += 1;
                    }
                    offset += bytes_pp;
                } else {
                    let needed = count * bytes_pp;
                    if offset + needed > bytes.len() {
                        return Err("TGA RLE literal packet is truncated".to_string());
                    }
                    pixels[written * bytes_pp..written * bytes_pp + needed]
                        .copy_from_slice(&bytes[offset..offset + needed]);
                    offset += needed;
                    written += count;
                }
            }
        }
        other => {
            return Err(format!(
                "Unsupported TGA image type {} (expected 2 or 10)",
                other
            ));
        }
    }

    let top_origin = descriptor & 0x20 != 0;
    let right_origin = descriptor & 0x10 != 0;
    let mut out = vec![0u8; total * 4];
    for y in 0..height {
        let src_y = if top_origin { y } else { height - 1 - y };
        for x in 0..width {
            let src_x = if right_origin { width - 1 - x } else { x };
            let si = (src_y as usize * width as usize + src_x as usize) * bytes_pp;
            let di = (y as usize * width as usize + x as usize) * 4;
            out[di] = pixels[si + 2];
            out[di + 1] = pixels[si + 1];
            out[di + 2] = pixels[si];
            out[di + 3] = if bytes_pp == 4 { pixels[si + 3] } else { 255 };
        }
    }
    Ok((width, height, out))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(encode_base64(b"Man"), "TWFu");
        assert_eq!(encode_base64(b"Ma"), "TWE=");
        assert_eq!(encode_base64(b"M"), "TQ==");
        assert_eq!(encode_base64(b""), "");
    }

    #[test]
    fn png_rgba8_roundtrips_with_and_without_alpha() {
        let rgba = [
            255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 10, 20, 30, 255,
        ];
        for with_alpha in [true, false] {
            let png = encode_png_rgba8(2, 2, &rgba, with_alpha).unwrap();
            assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
            let (w, h, decoded) = decode_rgba8(&png).unwrap();
            assert_eq!((w, h), (2, 2));
            for at in [0, 4, 8] {
                assert_eq!(&decoded[at..at + 3], &rgba[at..at + 3]);
            }
            assert_eq!(decoded[7], if with_alpha { 128 } else { 255 });
            assert_eq!(decoded[11], if with_alpha { 0 } else { 255 });
        }
        assert!(encode_png_rgba8(2, 2, &rgba[..15], true).is_err());
    }

    #[test]
    fn downscale_shrinks_by_box_filter_and_never_upscales() {
        let pixels = vec![9u8; 320 * 180 * 4];
        let (w, h, out) = downscale_rgba8(320, 180, &pixels, 64);
        assert_eq!((w, h), (64, 36));
        assert!(out.iter().all(|v| *v == 9));
        let (w, h, same) = downscale_rgba8(320, 180, &pixels, 400);
        assert_eq!((w, h), (320, 180));
        assert_eq!(same, pixels);
    }

    #[test]
    fn tga_24bit_bottom_up_decodes_flipped_and_converted() {
        // 2x2, bottom-up origin (descriptor 0), BGR order.
        let mut bytes = vec![0u8; 18];
        bytes[2] = 2;
        bytes[12] = 2;
        bytes[14] = 2;
        bytes[16] = 24;
        // bottom row: blue, green ; top row: red, white
        bytes.extend_from_slice(&[255, 0, 0, 0, 255, 0]);
        bytes.extend_from_slice(&[0, 0, 255, 255, 255, 255]);
        let (w, h, rgba) = decode_tga(&bytes).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(&rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&rgba[4..8], &[255, 255, 255, 255]);
        assert_eq!(&rgba[8..12], &[0, 0, 255, 255]);
    }

    #[test]
    fn tga_32bit_top_down_rle() {
        let mut bytes = vec![0u8; 18];
        bytes[2] = 10;
        bytes[12] = 2;
        bytes[14] = 2;
        bytes[16] = 32;
        bytes[17] = 0x28; // top-down + 8 alpha bits
        bytes.extend_from_slice(&[0x81, 0, 0, 255, 128]);
        bytes.extend_from_slice(&[0x01, 255, 0, 0, 255, 0, 255, 0, 200]);
        let (w, h, rgba) = decode_tga(&bytes).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(&rgba[0..4], &[255, 0, 0, 128]);
        assert_eq!(&rgba[4..8], &[255, 0, 0, 128]);
        assert_eq!(&rgba[8..12], &[0, 0, 255, 255]);
        assert_eq!(&rgba[12..16], &[0, 255, 0, 200]);
    }
}
