//! Contact-sheet compositor: tile rendered frames onto a dark plate and stamp
//! crisp 5x7 bitmap labels in pure Rust (RS-02).

use crate::font;
use crate::thumbnail::encode_png_rgb8;
use image::{Rgb, RgbImage};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Default background/border colour (dark neutral plate).
pub const DEFAULT_BACKGROUND: [u8; 3] = [12, 12, 14];
/// Default label glyph colour (warm off-white).
pub const DEFAULT_LABEL_COLOR: [u8; 3] = [255, 237, 140];
/// Default label plate colour (near black).
pub const DEFAULT_LABEL_PLATE: [u8; 3] = [5, 5, 6];
/// Safety cap matching the daemon's contact-sheet limit.
pub const DEFAULT_MAX_PIXELS: u64 = 64_000_000;

/// One rendered frame to place on a contact sheet.
#[derive(Debug, Clone)]
pub struct ContactSheetTile {
    /// Path to the rendered PNG/JPEG tile.
    pub path: PathBuf,
    /// Frame number used for the default F001-style label.
    pub frame: i64,
    /// Optional explicit label overriding the frame-derived one.
    pub label: Option<String>,
}

impl ContactSheetTile {
    pub fn new(path: impl Into<PathBuf>, frame: i64) -> Self {
        Self {
            path: path.into(),
            frame,
            label: None,
        }
    }

    /// Create a tile with a custom label (rendered with the built-in 5x7 font).
    pub fn with_label(path: impl Into<PathBuf>, label: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            frame: 0,
            label: Some(label.into()),
        }
    }

    fn text(&self) -> String {
        self.label
            .clone()
            .unwrap_or_else(|| frame_label(self.frame))
    }
}

/// Result of compositing a contact sheet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactSheetInfo {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
    pub tiles: usize,
    pub bytes: u64,
}

/// Layout and styling options for compose_contact_sheet_with.
#[derive(Debug, Clone)]
pub struct ContactSheetOptions {
    /// Number of columns; 0 selects ceil(sqrt(tiles)).
    pub cols: usize,
    /// Border between tiles and around the sheet, in pixels.
    pub border: u32,
    /// Integer scale for the 5x7 font; 0 selects an automatic scale.
    pub label_scale: u32,
    /// Fixed cell size. None uses the largest decoded tile.
    pub cell: Option<(u32, u32)>,
    pub background: [u8; 3],
    pub label_color: [u8; 3],
    pub label_plate: [u8; 3],
    pub draw_labels: bool,
    pub max_pixels: u64,
}

impl Default for ContactSheetOptions {
    fn default() -> Self {
        Self {
            cols: 0,
            border: 2,
            label_scale: 0,
            cell: None,
            background: DEFAULT_BACKGROUND,
            label_color: DEFAULT_LABEL_COLOR,
            label_plate: DEFAULT_LABEL_PLATE,
            draw_labels: true,
            max_pixels: DEFAULT_MAX_PIXELS,
        }
    }
}

/// Automatic column count for n tiles.
pub fn auto_cols(n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    let mut cols = 1usize;
    while cols * cols < n {
        cols += 1;
    }
    cols
}

/// Frame label used when a tile has no explicit label: F001, F012, F1234.
pub fn frame_label(frame: i64) -> String {
    if frame > 999 {
        format!("F{frame:04}")
    } else {
        format!("F{frame:03}")
    }
}

/// Composite tiles into a contact sheet.
///
/// cols == 0 auto-selects a near-square grid, border is the gutter in pixels,
/// label_scale == 0 auto-selects a readable scale, and out_path is written as
/// an RGB PNG (parent directories are created).
pub fn compose_contact_sheet(
    tiles: &[ContactSheetTile],
    cols: usize,
    border: u32,
    label_scale: u32,
    out_path: &Path,
) -> Result<ContactSheetInfo, String> {
    let options = ContactSheetOptions {
        cols,
        border,
        label_scale,
        ..ContactSheetOptions::default()
    };
    compose_contact_sheet_with(tiles, &options, out_path)
}

/// Composite tiles with full layout/styling control.
pub fn compose_contact_sheet_with(
    tiles: &[ContactSheetTile],
    options: &ContactSheetOptions,
    out_path: &Path,
) -> Result<ContactSheetInfo, String> {
    if tiles.is_empty() {
        return Err("contact sheet requires at least one tile".to_string());
    }

    // Decode all tiles up-front: we need their dimensions for the layout and
    // keeping them in memory avoids a second decode pass.
    let mut frames: Vec<RgbImage> = Vec::with_capacity(tiles.len());
    for tile in tiles {
        let img = image::open(&tile.path)
            .map_err(|e| format!("failed to open tile {}: {e}", tile.path.display()))?
            .to_rgb8();
        if img.width() == 0 || img.height() == 0 {
            return Err(format!("tile {} has an empty size", tile.path.display()));
        }
        frames.push(img);
    }

    let cell_w = options
        .cell
        .map(|c| c.0)
        .unwrap_or_else(|| frames.iter().map(|f| f.width()).max().unwrap_or(1));
    let cell_h = options
        .cell
        .map(|c| c.1)
        .unwrap_or_else(|| frames.iter().map(|f| f.height()).max().unwrap_or(1));
    if cell_w == 0 || cell_h == 0 {
        return Err("contact sheet cell size must be greater than 0".to_string());
    }
    for (tile, frame) in tiles.iter().zip(&frames) {
        if frame.width() > cell_w || frame.height() > cell_h {
            return Err(format!(
                "tile {} is {}x{} but the contact sheet cell is {}x{}",
                tile.path.display(),
                frame.width(),
                frame.height(),
                cell_w,
                cell_h
            ));
        }
    }

    let cols = if options.cols == 0 {
        auto_cols(tiles.len())
    } else {
        options.cols.min(tiles.len()).max(1)
    };
    let rows = tiles.len().div_ceil(cols);

    let border = options.border as u64;
    let width = cols as u64 * cell_w as u64 + (cols as u64 + 1) * border;
    let height = rows as u64 * cell_h as u64 + (rows as u64 + 1) * border;
    if width == 0 || height == 0 {
        return Err("contact sheet has an empty size".to_string());
    }
    if width * height > options.max_pixels {
        return Err(format!(
            "contact sheet would be {width}x{height} ({} pixels), above the {} pixel safety limit",
            width * height,
            options.max_pixels
        ));
    }
    let (width, height) = (width as u32, height as u32);

    let mut canvas = RgbImage::from_pixel(width, height, Rgb(options.background));

    let label_scale = if options.label_scale == 0 {
        (cell_w / 80).min(cell_h / 45).max(1)
    } else {
        options.label_scale
    };

    for (index, (tile, frame)) in tiles.iter().zip(&frames).enumerate() {
        let row = index / cols;
        let col = index % cols;
        let cell_x = border as u32 + col as u32 * (cell_w + border as u32);
        let cell_y = border as u32 + row as u32 * (cell_h + border as u32);

        // Centre tiles inside their cells; uniform tiles land exactly.
        let px = cell_x + (cell_w - frame.width()) / 2;
        let py = cell_y + (cell_h - frame.height()) / 2;
        image::imageops::replace(&mut canvas, frame, px as i64, py as i64);

        if options.draw_labels {
            draw_label(
                &mut canvas,
                (cell_x, cell_y, cell_w, cell_h),
                &tile.text(),
                label_scale,
                options.label_color,
                options.label_plate,
            );
        }
    }

    let png = encode_png_rgb8(&canvas)?;
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create contact-sheet directory {}: {e}",
                parent.display()
            )
        })?;
    }
    std::fs::write(out_path, &png)
        .map_err(|e| format!("failed to write contact sheet {}: {e}", out_path.display()))?;

    Ok(ContactSheetInfo {
        path: out_path.to_path_buf(),
        width,
        height,
        cols: cols as u32,
        rows: rows as u32,
        tiles: tiles.len(),
        bytes: png.len() as u64,
    })
}

/// Fill an axis-aligned rectangle, clipped to the canvas and to an optional
/// cell rectangle so labels can never bleed into a neighbouring tile.
fn fill_rect(
    canvas: &mut RgbImage,
    rect: (i64, i64, i64, i64),
    clip: (i64, i64, i64, i64),
    color: [u8; 3],
) {
    let w = canvas.width() as i64;
    let h = canvas.height() as i64;
    let x0 = rect.0.max(clip.0).clamp(0, w);
    let x1 = rect.2.min(clip.2).clamp(0, w);
    let y0 = rect.1.max(clip.1).clamp(0, h);
    let y1 = rect.3.min(clip.3).clamp(0, h);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let raw = canvas.as_mut();
    for y in y0..y1 {
        let start = (y * w + x0) as usize * 3;
        let end = (y * w + x1) as usize * 3;
        for px in raw[start..end].as_chunks_mut::<3>().0 {
            *px = color;
        }
    }
}

/// Stamp a label at the top-left of a cell with a dark plate behind it.
fn draw_label(
    canvas: &mut RgbImage,
    cell: (u32, u32, u32, u32),
    text: &str,
    scale: u32,
    color: [u8; 3],
    plate: [u8; 3],
) {
    if text.is_empty() || scale == 0 {
        return;
    }
    let (cell_x, cell_y, cell_w, cell_h) = cell;
    let clip = (
        cell_x as i64,
        cell_y as i64,
        cell_x as i64 + cell_w as i64,
        cell_y as i64 + cell_h as i64,
    );
    let scale = scale as i64;
    let pad = (2 * scale).max(2);
    let glyph_h = 7 * scale;
    let advance = 6 * scale;
    let text_w = (text.chars().count() as i64 * advance - scale).max(0);

    let left = cell_x as i64 + pad;
    let top = cell_y as i64 + pad;
    fill_rect(
        canvas,
        (
            left - scale,
            top - scale,
            left + text_w + scale,
            top + glyph_h + scale,
        ),
        clip,
        plate,
    );

    for (ci, ch) in text.chars().enumerate() {
        let Some(glyph) = font::glyph(ch) else {
            continue;
        };
        let gx = left + ci as i64 * advance;
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5i64 {
                if *bits & (1 << (4 - col) as u8) == 0 {
                    continue;
                }
                let px = gx + col * scale;
                let py = top + row as i64 * scale;
                fill_rect(canvas, (px, py, px + scale, py + scale), clip, color);
            }
        }
    }
}
