//! Luminance statistics for rendered images (RS-02).
//!
//! Statistics are computed over 8-bit sRGB values normalised to 0..1, matching
//! the pure-Rust skeleton contract. Alpha is ignored; grayscale images are
//! expanded to RGB first.

use image::RgbImage;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Luminance statistics for one image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageStats {
    pub width: u32,
    pub height: u32,
    /// Mean relative luminance in 0..1 (rounded to 4 decimals).
    pub mean_luma: f32,
    pub min_luma: f32,
    pub max_luma: f32,
    pub std_luma: f32,
    /// Percentage of pixels with luminance >= 0.995 (rounded to 2 decimals).
    pub clipped_pct: f32,
    /// True when the image is essentially uniform black or has no variance.
    pub is_blank: bool,
}

fn round4(value: f64) -> f32 {
    (value * 10_000.0).round() as f32 / 10_000.0
}

/// Compute luminance statistics for an image file (PNG/JPEG supported by the
/// workspace's image features).
pub fn compute_image_stats(path: &Path) -> Result<ImageStats, String> {
    let img = image::open(path)
        .map_err(|e| format!("failed to open image {}: {e}", path.display()))?
        .to_rgb8();
    Ok(compute_image_stats_from_rgb8(&img))
}

/// Compute luminance statistics from an already decoded RGB image. Useful for
/// render handlers that keep pixels in memory.
pub fn compute_image_stats_from_rgb8(img: &RgbImage) -> ImageStats {
    let (width, height) = img.dimensions();
    let n = width as f64 * height as f64;
    if n == 0.0 {
        return ImageStats {
            width,
            height,
            mean_luma: 0.0,
            min_luma: 0.0,
            max_luma: 0.0,
            std_luma: 0.0,
            clipped_pct: 0.0,
            is_blank: true,
        };
    }

    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut min_l = 1.0f64;
    let mut max_l = 0.0f64;
    let mut clipped: u64 = 0;

    for px in img.pixels() {
        let l = (0.2126 * px[0] as f64 + 0.7152 * px[1] as f64 + 0.0722 * px[2] as f64) / 255.0;
        sum += l;
        sum_sq += l * l;
        if l < min_l {
            min_l = l;
        }
        if l > max_l {
            max_l = l;
        }
        if l >= 0.995 {
            clipped += 1;
        }
    }

    let mean = sum / n;
    let variance = (sum_sq / n - mean * mean).max(0.0);
    let std = variance.sqrt();

    ImageStats {
        width,
        height,
        mean_luma: round4(mean),
        min_luma: round4(min_l),
        max_luma: round4(max_l),
        std_luma: round4(std),
        clipped_pct: ((clipped as f64 / n * 100.0) * 100.0).round() as f32 / 100.0,
        is_blank: max_l < 0.002 || std < 1e-5,
    }
}
