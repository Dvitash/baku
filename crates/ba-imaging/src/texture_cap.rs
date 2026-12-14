//! Downscaling a texture to a longest edge, by what it holds (asset.export's max_texture_edge):
//! colour in linear light with premultiplied alpha, data as raw values, normal maps as raw values
//! renormalised to unit vectors. The aspect is kept and the encoding is the source's.

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPEncoder;
use image::{ColorType, DynamicImage, ImageFormat, ImageReader, Rgba32FImage};
use std::io::Cursor;

/// What a texture's pixels mean, for how they are filtered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureUse {
    /// sRGB colour (base colour, emissive): filtered in linear light, alpha premultiplied.
    Colour,
    /// Raw values (metallic-roughness, occlusion, ...): every channel filtered as it is.
    Data,
    /// A tangent- or object-space normal map: raw values, then each texel's XYZ renormalised.
    Normal,
}

/// `(width, height)` scaled so the longest side is `max_edge`, the aspect kept (each side
/// rounded, at least 1); None when it already fits.
pub fn capped_size(width: u32, height: u32, max_edge: u32) -> Option<(u32, u32)> {
    let long = width.max(height);
    if long <= max_edge || max_edge == 0 {
        return None;
    }
    let scale = max_edge as f64 / long as f64;
    let side = |v: u32| ((v as f64 * scale).round() as u32).clamp(1, max_edge);
    Some((side(width), side(height)))
}

/// Width and height of an encoded PNG, JPEG or WebP (or any image the crate reads), from its
/// header.
pub fn encoded_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .into_dimensions()
        .map_err(|e| e.to_string())
}

fn srgb_to_linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(v: f32) -> f32 {
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// An encoded PNG, JPEG or WebP texture with its longest side brought down to `max_edge`, in the
/// same format and channel layout; None when it already fits (the bytes are kept as they are).
/// A JPEG is re-encoded at `jpeg_quality`; a WebP losslessly (the pure-Rust encoder's only mode).
pub fn cap_texture(
    bytes: &[u8],
    max_edge: u32,
    usage: TextureUse,
    jpeg_quality: u8,
) -> Result<Option<Vec<u8>>, String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let format = reader.format();
    if !matches!(
        format,
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP)
    ) {
        return Err(format!(
            "cannot resize a {} image (PNG, JPEG and WebP only)",
            format.map_or("unrecognised", |f| f.extensions_str()[0])
        ));
    }
    let (width, height) = reader.into_dimensions().map_err(|e| e.to_string())?;
    let Some((new_w, new_h)) = capped_size(width, height, max_edge) else {
        return Ok(None);
    };
    let source = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let color = source.color();
    let mut pixels = source.to_rgba32f();
    if usage == TextureUse::Colour {
        for px in pixels.pixels_mut() {
            let alpha = px[3];
            for c in &mut px.0[..3] {
                *c = srgb_to_linear(*c) * alpha;
            }
        }
    }
    let mut resized: Rgba32FImage =
        image::imageops::resize(&pixels, new_w, new_h, image::imageops::FilterType::Lanczos3);
    for px in resized.pixels_mut() {
        // Lanczos rings past the source's range; every encoding here holds 0..1.
        for c in &mut px.0 {
            *c = c.clamp(0.0, 1.0);
        }
        match usage {
            TextureUse::Colour => {
                let alpha = px[3];
                for c in &mut px.0[..3] {
                    let straight = if alpha > 0.0 {
                        (*c / alpha).min(1.0)
                    } else {
                        0.0
                    };
                    *c = linear_to_srgb(straight);
                }
            }
            TextureUse::Normal => {
                let v = [px[0] * 2.0 - 1.0, px[1] * 2.0 - 1.0, px[2] * 2.0 - 1.0];
                let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                if len > 1e-6 {
                    for (c, v) in px.0[..3].iter_mut().zip(v) {
                        *c = (v / len + 1.0) * 0.5;
                    }
                }
            }
            TextureUse::Data => {}
        }
    }
    let resized = DynamicImage::ImageRgba32F(resized);
    // Back to the source's channels and depth.
    let out = match color {
        ColorType::L8 => DynamicImage::ImageLuma8(resized.to_luma8()),
        ColorType::La8 => DynamicImage::ImageLumaA8(resized.to_luma_alpha8()),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(resized.to_rgb8()),
        ColorType::L16 => DynamicImage::ImageLuma16(resized.to_luma16()),
        ColorType::La16 => DynamicImage::ImageLumaA16(resized.to_luma_alpha16()),
        ColorType::Rgb16 => DynamicImage::ImageRgb16(resized.to_rgb16()),
        ColorType::Rgba16 => DynamicImage::ImageRgba16(resized.to_rgba16()),
        _ => DynamicImage::ImageRgba8(resized.to_rgba8()),
    };
    let mut encoded = Vec::new();
    let result = match format {
        Some(ImageFormat::Jpeg) => {
            out.write_with_encoder(JpegEncoder::new_with_quality(&mut encoded, jpeg_quality))
        }
        Some(ImageFormat::WebP) => {
            let out = if out.color().has_alpha() {
                DynamicImage::ImageRgba8(out.to_rgba8())
            } else {
                DynamicImage::ImageRgb8(out.to_rgb8())
            };
            out.write_with_encoder(WebPEncoder::new_lossless(&mut encoded))
        }
        _ => out.write_with_encoder(PngEncoder::new(&mut encoded)),
    };
    result.map_err(|e| e.to_string())?;
    Ok(Some(encoded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn png(img: &RgbaImage) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(img.clone())
            .write_with_encoder(PngEncoder::new(&mut out))
            .unwrap();
        out
    }

    #[test]
    fn the_longest_side_comes_down_to_the_cap_and_the_aspect_stays() {
        assert_eq!(capped_size(64, 32, 16), Some((16, 8)));
        assert_eq!(capped_size(33, 100, 10), Some((3, 10)));
        assert_eq!(capped_size(1, 4096, 512), Some((1, 512)));
        assert_eq!(capped_size(16, 16, 16), None);
        assert_eq!(capped_size(8, 4, 16), None);
    }

    #[test]
    fn an_image_that_fits_is_left_alone() {
        let bytes = png(&RgbaImage::from_pixel(8, 8, Rgba([1, 2, 3, 4])));
        assert_eq!(
            cap_texture(&bytes, 8, TextureUse::Colour, 75).unwrap(),
            None
        );
    }

    #[test]
    fn colour_keeps_straight_alpha_without_fringes_and_normals_stay_unit() {
        // Opaque red beside fully transparent green: the transparent half's colour must not
        // bleed into the edge (premultiplied filtering), and its alpha stays 0.
        let mut img = RgbaImage::new(64, 32);
        for (x, _, px) in img.enumerate_pixels_mut() {
            *px = if x < 32 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 255, 0, 0])
            };
        }
        let out = cap_texture(&png(&img), 16, TextureUse::Colour, 75)
            .unwrap()
            .unwrap();
        let out = image::load_from_memory(&out).unwrap().to_rgba8();
        assert_eq!(out.dimensions(), (16, 8));
        assert_eq!(*out.get_pixel(0, 4), Rgba([255, 0, 0, 255]));
        assert_eq!(out.get_pixel(15, 4)[3], 0);
        for x in 0..16 {
            let px = out.get_pixel(x, 4);
            if px[3] > 0 {
                assert!(px[1] < 8, "green fringe at {x}: {px:?}");
            }
        }
        // A normal map of two directions: every resized texel is a unit vector.
        let mut normals = RgbaImage::new(32, 32);
        for (x, _, px) in normals.enumerate_pixels_mut() {
            *px = if x % 2 == 0 {
                Rgba([255, 128, 128, 255])
            } else {
                Rgba([128, 128, 255, 255])
            };
        }
        let out = cap_texture(&png(&normals), 8, TextureUse::Normal, 75)
            .unwrap()
            .unwrap();
        for px in image::load_from_memory(&out).unwrap().to_rgba8().pixels() {
            let v: Vec<f32> = px.0[..3]
                .iter()
                .map(|&c| c as f32 / 255.0 * 2.0 - 1.0)
                .collect();
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            assert!((len - 1.0).abs() < 0.02, "{px:?}: length {len}");
        }
    }

    #[test]
    fn the_encoding_and_channels_stay_the_sources() {
        let rgb = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            40,
            20,
            image::Rgb([9, 99, 199]),
        ));
        let mut jpeg = Vec::new();
        rgb.write_with_encoder(JpegEncoder::new_with_quality(&mut jpeg, 75))
            .unwrap();
        let out = cap_texture(&jpeg, 10, TextureUse::Data, 75)
            .unwrap()
            .unwrap();
        assert_eq!(image::guess_format(&out).unwrap(), ImageFormat::Jpeg);
        let mut webp = Vec::new();
        rgb.write_with_encoder(WebPEncoder::new_lossless(&mut webp))
            .unwrap();
        let out = cap_texture(&webp, 10, TextureUse::Data, 75)
            .unwrap()
            .unwrap();
        assert_eq!(image::guess_format(&out).unwrap(), ImageFormat::WebP);
        let decoded = image::load_from_memory(&out).unwrap();
        assert_eq!(
            (decoded.width(), decoded.height(), decoded.color()),
            (10, 5, ColorType::Rgb8)
        );
    }
}
