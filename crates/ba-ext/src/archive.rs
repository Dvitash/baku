//! Pure-Rust hardened reader for `.tar` and `.tar.gz`/`.tgz` extension archives.
//!
//! Security properties:
//! - Rejects symlinks, hardlinks, device nodes, FIFOs, and unknown special entries
//! - Validates EVERY entry path (including `b'5'` directory entries and optional wrapper
//!   directory prefixes) against absolute paths, drive prefixes (`C:/`), `..` traversal,
//!   backslashes, NUL bytes, duplicate paths, and case-fold / NFKC path collisions
//! - Parses PAX extended headers strictly on raw bytes with checked arithmetic (no panics)
//! - Enforces entry count and total uncompressed byte caps to prevent archive bombs

use crate::error::{ExtError, ExtErrorCode, ExtResult};
use crate::path_hygiene::{check_no_collisions, validate_rel_path};
use flate2::read::GzDecoder;
use std::collections::BTreeMap;
use std::io::Read;

/// Maximum total uncompressed bytes allowed in a package archive (64 MiB).
pub const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of file entries allowed in a package archive.
pub const MAX_ARCHIVE_ENTRIES: usize = 4096;

/// Read a `.tar` or `.tar.gz` archive byte slice into a verified map of
/// normalized relative paths -> exact bytes.
pub fn read_archive_bytes(raw: &[u8]) -> ExtResult<BTreeMap<String, Vec<u8>>> {
    let tar_bytes = if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let decoder = GzDecoder::new(raw);
        let mut out = Vec::new();
        decoder
            .take(MAX_ARCHIVE_BYTES + 1)
            .read_to_end(&mut out)
            .map_err(|e| {
                ExtError::new(
                    ExtErrorCode::ArchiveError,
                    format!("gzip decompression failed: {e}"),
                )
            })?;
        if out.len() as u64 > MAX_ARCHIVE_BYTES {
            return Err(ExtError::new(
                ExtErrorCode::ArchiveError,
                format!("decompressed archive exceeds {MAX_ARCHIVE_BYTES} bytes"),
            ));
        }
        out
    } else {
        if raw.len() as u64 > MAX_ARCHIVE_BYTES {
            return Err(ExtError::new(
                ExtErrorCode::ArchiveError,
                format!("archive exceeds {MAX_ARCHIVE_BYTES} bytes"),
            ));
        }
        raw.to_vec()
    };

    parse_tar(&tar_bytes)
}

fn parse_tar(buf: &[u8]) -> ExtResult<BTreeMap<String, Vec<u8>>> {
    let mut offset = 0usize;
    let mut raw_entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total_bytes = 0u64;
    let mut next_long_name: Option<String> = None;

    while offset + 512 <= buf.len() {
        let header = &buf[offset..offset + 512];
        offset += 512;

        // End of archive: two consecutive zero blocks (or one zero block at EOF).
        if header.iter().all(|&b| b == 0) {
            break;
        }

        verify_tar_checksum(header)?;
        let size = parse_octal(&header[124..136])?;
        let typeflag = header[156];

        let padded = ((size as usize)
            .checked_add(511)
            .ok_or_else(|| ExtError::new(ExtErrorCode::ArchiveError, "tar entry size overflow"))?)
            & !511;
        if offset.checked_add(padded).is_none_or(|end| end > buf.len()) {
            return Err(ExtError::new(
                ExtErrorCode::ArchiveError,
                "truncated tar entry data",
            ));
        }
        let data = &buf[offset..offset + size as usize];
        offset += padded;

        match typeflag {
            // GNU LongLink name ('L')
            b'L' => {
                let s = std::str::from_utf8(data)
                    .map_err(|_| {
                        ExtError::new(ExtErrorCode::ArchiveError, "non-UTF-8 GNU longname")
                    })?
                    .trim_end_matches('\0')
                    .to_string();
                next_long_name = Some(s);
                continue;
            }
            // PAX extended header ('x')
            b'x' => {
                if let Some(pax_path) = parse_pax_path(data)? {
                    next_long_name = Some(pax_path);
                }
                continue;
            }
            // PAX global header ('g') — ignore safely
            b'g' => continue,
            // Directory ('5') — MUST still validate against PATH_ESCAPE!
            b'5' => {
                let dir_name = match next_long_name.take() {
                    Some(long) => long,
                    None => extract_header_name(header)?,
                };
                validate_tar_dir_path(&dir_name)?;
                continue;
            }
            // Regular file ('0' or '\0')
            b'0' | 0 => {
                let name = match next_long_name.take() {
                    Some(long) => long,
                    None => extract_header_name(header)?,
                };
                if raw_entries.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(ExtError::new(
                        ExtErrorCode::ArchiveError,
                        format!("archive exceeds maximum {MAX_ARCHIVE_ENTRIES} entries"),
                    ));
                }
                total_bytes = total_bytes.saturating_add(size);
                if total_bytes > MAX_ARCHIVE_BYTES {
                    return Err(ExtError::new(
                        ExtErrorCode::ArchiveError,
                        format!("archive total bytes exceed {MAX_ARCHIVE_BYTES}"),
                    ));
                }
                raw_entries.push((name, data.to_vec()));
            }
            // Symlink ('2'), hardlink ('1'), char/block device ('3','4'), FIFO ('6'), etc.
            other => {
                let kind = match other {
                    b'1' => "hardlink",
                    b'2' => "symlink",
                    b'3' => "character device",
                    b'4' => "block device",
                    b'6' => "FIFO",
                    _ => "unsupported entry type",
                };
                return Err(ExtError::new(
                    ExtErrorCode::PathEscape,
                    format!("refused {kind} (typeflag 0x{other:02x}) inside extension archive"),
                ));
            }
        }
    }

    if raw_entries.is_empty() {
        return Err(ExtError::new(
            ExtErrorCode::ArchiveError,
            "extension archive contains no files",
        ));
    }

    // Validate EVERY raw entry BEFORE optional top-level wrapper stripping so drive prefixes
    // (`C:/...`), `../...`, backslashes, and absolute paths can NEVER be stripped away.
    let mut cleaned: Vec<(String, Vec<u8>)> = Vec::with_capacity(raw_entries.len());
    for (name, bytes) in raw_entries {
        let trimmed = name.strip_prefix("./").unwrap_or(&name);
        validate_rel_path(trimmed)?;
        cleaned.push((trimmed.to_string(), bytes));
    }

    let has_root_manifest = cleaned.iter().any(|(n, _)| n == "extension.json");
    let strip_prefix: Option<String> = if !has_root_manifest {
        let first_dir = cleaned[0].0.split('/').next().unwrap_or("");
        if !first_dir.is_empty()
            && validate_rel_path(first_dir).is_ok()
            && cleaned
                .iter()
                .all(|(n, _)| n.starts_with(&format!("{first_dir}/")))
        {
            Some(format!("{first_dir}/"))
        } else {
            None
        }
    } else {
        None
    };

    let mut files = BTreeMap::new();
    for (raw_name, bytes) in cleaned {
        let rel = match &strip_prefix {
            Some(pfx) => raw_name.strip_prefix(pfx).unwrap_or(&raw_name),
            None => raw_name.as_str(),
        };
        validate_rel_path(rel)?;
        if files.contains_key(rel) {
            return Err(ExtError::new(
                ExtErrorCode::ArchiveError,
                format!("duplicate entry '{rel}' in extension archive"),
            ));
        }
        files.insert(rel.to_string(), bytes);
    }

    check_no_collisions(files.keys().map(String::as_str))?;
    Ok(files)
}

/// Validate a tar directory (`b'5'`) entry path against traversal, absolute paths,
/// backslashes, NUL bytes, and Windows drive prefixes.
fn validate_tar_dir_path(raw: &str) -> ExtResult<()> {
    let stripped = raw.strip_prefix("./").unwrap_or(raw);
    let stripped = stripped.strip_suffix('/').unwrap_or(stripped);
    if stripped.is_empty() || stripped == "." {
        // Root "." / "./" directory entry is harmless if raw had no escapes/backslashes/NUL.
        if raw.contains('\\') || raw.contains('\0') || raw.starts_with('/') {
            return Err(ExtError::new(
                ExtErrorCode::PathEscape,
                format!("directory entry '{raw}' escapes archive root"),
            ));
        }
        return Ok(());
    }
    validate_rel_path(stripped)
}

fn verify_tar_checksum(header: &[u8]) -> ExtResult<()> {
    let expected = parse_octal(&header[148..156])?;
    let mut unsigned_sum: u64 = 0;
    let mut signed_sum: i64 = 0;
    for (idx, &b) in header.iter().enumerate() {
        let v = if (148..156).contains(&idx) { b' ' } else { b };
        unsigned_sum += v as u64;
        signed_sum += (v as i8) as i64;
    }
    if unsigned_sum != expected && (signed_sum as u64) != expected {
        return Err(ExtError::new(
            ExtErrorCode::ArchiveError,
            "invalid tar header checksum",
        ));
    }
    Ok(())
}

fn parse_octal(field: &[u8]) -> ExtResult<u64> {
    let s = std::str::from_utf8(field)
        .map_err(|_| ExtError::new(ExtErrorCode::ArchiveError, "non-ASCII tar numeric field"))?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| {
        ExtError::new(
            ExtErrorCode::ArchiveError,
            format!("invalid octal number '{s}' in tar header"),
        )
    })
}

fn extract_header_name(header: &[u8]) -> ExtResult<String> {
    fn read_cstr(slice: &[u8]) -> ExtResult<&str> {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        std::str::from_utf8(&slice[..end])
            .map_err(|_| ExtError::new(ExtErrorCode::ArchiveError, "non-UTF-8 tar filename"))
    }
    let name = read_cstr(&header[0..100])?;
    let prefix = read_cstr(&header[345..500])?;
    if prefix.is_empty() {
        Ok(name.to_string())
    } else {
        Ok(format!("{prefix}/{name}"))
    }
}

/// Parse PAX extended header (`typeflag == b'x'`) strictly on raw byte slices using checked
/// arithmetic so crafted/truncated/multi-byte-UTF-8 lengths can NEVER underflow or panic.
fn parse_pax_path(data: &[u8]) -> ExtResult<Option<String>> {
    let mut rest = data;
    while !rest.is_empty() {
        let Some(sp_pos) = rest.iter().position(|&b| b == b' ') else {
            return Err(ExtError::new(
                ExtErrorCode::ArchiveError,
                "malformed PAX header: missing length delimiter",
            ));
        };
        let len_str = std::str::from_utf8(&rest[..sp_pos]).map_err(|_| {
            ExtError::new(ExtErrorCode::ArchiveError, "non-UTF-8 PAX record length")
        })?;
        let len: usize = len_str
            .parse()
            .map_err(|_| ExtError::new(ExtErrorCode::ArchiveError, "invalid PAX record length"))?;
        let header_prefix_len = sp_pos.checked_add(1).ok_or_else(|| {
            ExtError::new(ExtErrorCode::ArchiveError, "PAX record length overflow")
        })?;
        if len <= header_prefix_len || len > rest.len() {
            return Err(ExtError::new(
                ExtErrorCode::ArchiveError,
                format!("PAX record length {len} out of bounds"),
            ));
        }
        let body = &rest[header_prefix_len..len];
        let record = body.strip_suffix(b"\n").unwrap_or(body);
        if let Some(val_bytes) = record.strip_prefix(b"path=") {
            let path = std::str::from_utf8(val_bytes).map_err(|_| {
                ExtError::new(ExtErrorCode::ArchiveError, "non-UTF-8 PAX path value")
            })?;
            return Ok(Some(path.to_string()));
        }
        rest = &rest[len..];
    }
    Ok(None)
}

/// Build a canonical POSIX ustar `.tar` byte buffer from `(rel_path, bytes)` pairs.
/// Useful for packaging and testing archive installs without external tools.
pub fn write_tar_bytes(files: &BTreeMap<String, Vec<u8>>) -> ExtResult<Vec<u8>> {
    let mut out = Vec::new();
    for (name, data) in files {
        validate_rel_path(name)?;
        if name.len() > 100 {
            return Err(ExtError::new(
                ExtErrorCode::ArchiveError,
                format!("tar writer path '{name}' exceeds 100 bytes"),
            ));
        }
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..107].copy_from_slice(b"0000644");
        header[108..115].copy_from_slice(b"0000000");
        header[116..123].copy_from_slice(b"0000000");
        let size_oct = format!("{:011o}", data.len());
        header[124..135].copy_from_slice(size_oct.as_bytes());
        header[136..147].copy_from_slice(b"00000000000");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let cksum: u64 = header.iter().map(|&b| b as u64).sum();
        let cksum_oct = format!("{cksum:06o}\0 ");
        header[148..156].copy_from_slice(cksum_oct.as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
    }
    // Two 512-byte zero blocks terminate a tar archive.
    out.resize(out.len() + 1024, 0);
    Ok(out)
}
