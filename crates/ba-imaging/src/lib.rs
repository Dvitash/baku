//! Pure-Rust image luminance stats, thumbnail encoder, and contact-sheet compositor (owned by RS-02).

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageStats {
    pub width: u32,
    pub height: u32,
    pub mean_luma: f32,
    pub min_luma: f32,
    pub max_luma: f32,
    pub std_luma: f32,
    pub clipped_pct: f32,
    pub is_blank: bool,
}

pub fn compute_image_stats(path: &Path) -> Result<ImageStats, String> {
    let img = image::open(path).map_err(|e| e.to_string())?.to_rgb8();
    let (w, h) = img.dimensions();
    let n = (w as f64) * (h as f64);
    if n == 0.0 {
        return Ok(ImageStats {
            width: w,
            height: h,
            mean_luma: 0.0,
            min_luma: 0.0,
            max_luma: 0.0,
            std_luma: 0.0,
            clipped_pct: 0.0,
            is_blank: true,
        });
    }
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut min_l = 1.0f32;
    let mut max_l = 0.0f32;
    let mut clipped = 0u64;
    for px in img.pixels() {
        let l = (0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32) / 255.0;
        sum += l as f64;
        sum_sq += (l as f64) * (l as f64);
        if l < min_l { min_l = l; }
        if l > max_l { max_l = l; }
        if l >= 0.995 { clipped += 1; }
    }
    let mean = (sum / n) as f32;
    let var = (sum_sq / n - (mean as f64).powi(2)).max(0.0);
    let std = var.sqrt() as f32;
    Ok(ImageStats {
        width: w,
        height: h,
        mean_luma: (mean * 10000.0).round() / 10000.0,
        min_luma: (min_l * 10000.0).round() / 10000.0,
        max_luma: (max_l * 10000.0).round() / 10000.0,
        std_luma: (std * 10000.0).round() / 10000.0,
        clipped_pct: ((clipped as f64 / n * 100.0) * 100.0).round() as f32 / 100.0,
        is_blank: max_l < 0.002 || std < 1e-5,
    })
}
