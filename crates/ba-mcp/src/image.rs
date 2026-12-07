//! Inline MCP ImageContent extraction for commands that return images.
//!
//! Rendered files are never re-encoded here (no image decode in the MCP hot
//! path): PNG/JPEG/GIF/WebP bytes are base64-encoded as-is. Base64 payloads
//! already present in a daemon result are validated and re-emitted canonically.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Raw image bytes above this size are skipped rather than blowing up the
/// stdio frame. Full-resolution renders still live on disk; previews and
/// thumbnails are far below this.
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

const BASE64_FIELDS: &[&str] = &["image_base64", "thumbnail_base64", "png_base64"];
const PATH_FIELDS: &[&str] = &["image_path", "thumbnail_path", "path"];
const STRING_FIELDS: &[&str] = &["thumbnail", "image"];

/// Every image a result carries: the rows of an `images` array (script.run returns the images
/// of a whole run), else the one image [`image_content`] finds.
pub fn image_contents(result: &Value) -> Vec<Value> {
    if let Some(rows) = result.get("images").and_then(Value::as_array)
        && !rows.is_empty()
    {
        let images: Vec<Value> = rows
            .iter()
            .filter_map(|row| row.get("base64").and_then(Value::as_str))
            .filter_map(from_base64)
            .collect();
        if !images.is_empty() {
            return images;
        }
    }
    image_content(result).into_iter().collect()
}

pub fn image_content(result: &Value) -> Option<Value> {
    let object = result.as_object()?;

    for field in BASE64_FIELDS {
        if let Some(text) = object.get(*field).and_then(Value::as_str)
            && let Some(content) = from_base64(text)
        {
            return Some(content);
        }
    }

    if let Some(text) = object
        .get("inline_thumbnail")
        .and_then(|v| v.get("base64"))
        .and_then(Value::as_str)
        && let Some(content) = from_base64(text)
    {
        return Some(content);
    }

    for field in PATH_FIELDS {
        if let Some(path) = object.get(*field).and_then(Value::as_str)
            && let Some(content) = from_path(path)
        {
            return Some(content);
        }
    }

    for field in STRING_FIELDS {
        if let Some(text) = object.get(*field).and_then(Value::as_str)
            && let Some(content) = from_path(text).or_else(|| from_base64(text))
        {
            return Some(content);
        }
    }

    None
}

pub fn from_base64(data: &str) -> Option<Value> {
    let data = data.trim();
    // Accept both raw base64 and a data: URL (some render handlers inline the
    // thumbnail as data:image/png;base64,...).
    let data = data
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(',').map(|(_, payload)| payload))
        .unwrap_or(data);
    let bytes = STANDARD.decode(data).ok()?;
    from_bytes(&bytes)
}

pub fn from_path(path: &str) -> Option<Value> {
    let path = path.strip_prefix("file://").unwrap_or(path);
    let path = expand_home(path);
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() as usize > MAX_IMAGE_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    from_bytes(&bytes)
}

fn from_bytes(bytes: &[u8]) -> Option<Value> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let mime = sniff_mime(bytes)?;
    Some(json!({
        "type": "image",
        "data": STANDARD.encode(bytes),
        "mimeType": mime,
    }))
}

pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return Path::new(&home).join(rest);
    }
    PathBuf::from(path)
}
