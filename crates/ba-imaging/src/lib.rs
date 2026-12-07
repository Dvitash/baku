//! Pure-Rust image luminance stats, thumbnails, and contact-sheet compositor
//! (owned by RS-02).
//!
//! The crate deliberately has no Blender dependency: render handlers hand it
//! plain image files on disk and it returns plain Rust structs/bytes. This
//! keeps the hot imaging path in-process, fast, and free of embedded Python.
//!
//! Public surface used by the render/MCP packages:
//!
//! - compute_image_stats(path) -> ImageStats
//! - make_thumbnail_base64(path, max_dim) -> base64 PNG (raw, no data: prefix)
//! - compose_contact_sheet(tiles, cols, border, label_scale, out_path)
//! - diff_rgba8(a, b, width, alpha) -> PixelDiff, judged by a PixelTolerance (tests)

mod compare;
mod contact_sheet;
mod font;
mod stats;
mod thumbnail;

pub use compare::{PixelDiff, PixelTolerance, diff_rgba8};
pub use contact_sheet::{
    CellInfo, ContactSheetInfo, ContactSheetOptions, ContactSheetTile, DEFAULT_BACKGROUND,
    DEFAULT_LABEL_COLOR, DEFAULT_LABEL_PLATE, DEFAULT_MAX_PIXELS, LabelPosition, RgbTile,
    auto_cols, auto_label_scale, compose_contact_sheet, compose_contact_sheet_rgb8,
    compose_contact_sheet_with, frame_label, label_band_height, title_strip_height,
};
pub use stats::{
    ImageStats, TileLuma, compute_image_stats, compute_image_stats_from_rgb8, tile_luma,
};
pub use thumbnail::{
    THUMBNAIL_FILTER, decode_rgba8, decode_tga, downscale_rgba8, encode_base64, encode_png_rgb8,
    encode_png_rgba8, fit_image_rgb8, image_dimensions, make_thumbnail_base64, make_thumbnail_png,
    make_thumbnail_rgb8, thumbnail_dimensions,
};
