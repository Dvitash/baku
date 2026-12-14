//! Strict normalized relative package paths and confinement checks.

use crate::error::{ExtError, ExtErrorCode, ExtResult};
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;

/// Validate and verify that `path` is a strictly normalized relative POSIX package path.
///
/// Rejects:
/// - Empty paths
/// - Leading or trailing `/`
/// - Backslashes `\`
/// - NUL bytes or control characters
/// - Windows drive letters (`C:...`)
/// - `.` or `..` segments or empty `//` segments
/// - Non-NFKC strings (prevents Unicode normalization aliasing across OSes)
pub fn validate_rel_path(path: &str) -> ExtResult<()> {
    if path.is_empty() {
        return Err(ExtError::new(
            ExtErrorCode::PathEscape,
            "package path must not be empty",
        ));
    }
    if path.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(ExtError::new(
            ExtErrorCode::PathEscape,
            format!("package path '{path}' contains control or NUL byte"),
        ));
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains('\\') {
        return Err(ExtError::new(
            ExtErrorCode::PathEscape,
            format!("package path '{path}' must be a normalized relative POSIX path"),
        ));
    }
    // Reject Windows drive prefix like "C:foo" or "C:/foo".
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ExtError::new(
            ExtErrorCode::PathEscape,
            format!("package path '{path}' must not contain a drive prefix"),
        ));
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ExtError::new(
                ExtErrorCode::PathEscape,
                format!("package path '{path}' contains forbidden segment '{seg}'"),
            ));
        }
    }
    let nfkc: String = path.nfkc().collect();
    if nfkc != path {
        return Err(ExtError::new(
            ExtErrorCode::PathEscape,
            format!("package path '{path}' is not in Unicode NFKC form"),
        ));
    }
    Ok(())
}

/// Canonical case-folded + NFKC collision key for detecting case/normalization aliases
/// (e.g. `esm/Walk.js` vs `esm/walk.js`).
pub fn collision_key(path: &str) -> String {
    path.nfkc().collect::<String>().to_lowercase()
}

/// Ensure a collection of paths has no case-fold / NFKC collisions or duplicates.
pub fn check_no_collisions<'a>(paths: impl IntoIterator<Item = &'a str>) -> ExtResult<()> {
    let mut seen = HashSet::new();
    for p in paths {
        validate_rel_path(p)?;
        let key = collision_key(p);
        if !seen.insert(key) {
            return Err(ExtError::new(
                ExtErrorCode::PathEscape,
                format!("case-fold or Unicode normalization path collision on '{p}'"),
            ));
        }
    }
    Ok(())
}

/// Resolve a relative ESM specifier (`./foo.js` or `../bar.js`) from `from_rel`
/// (a normalized relative package file path), staying strictly inside the package root.
pub fn resolve_package_relative(from_rel: &str, specifier: &str) -> ExtResult<String> {
    validate_rel_path(from_rel)?;
    if specifier.is_empty()
        || specifier.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
        || specifier.contains('\\')
        || specifier.starts_with('/')
    {
        return Err(ExtError::new(
            ExtErrorCode::PathEscape,
            format!("import specifier '{specifier}' from '{from_rel}' escapes package root"),
        ));
    }
    let bytes = specifier.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ExtError::new(
            ExtErrorCode::PathEscape,
            format!("import specifier '{specifier}' uses a drive prefix"),
        ));
    }
    if !(specifier.starts_with("./") || specifier.starts_with("../")) {
        return Err(ExtError::new(
            ExtErrorCode::UndeclaredImport,
            format!("non-relative import '{specifier}' from '{from_rel}' is not allowed"),
        ));
    }
    let mut parts: Vec<&str> = from_rel.split('/').collect();
    parts.pop(); // drop filename to get parent dir
    for seg in specifier.split('/') {
        match seg {
            "" => {
                return Err(ExtError::new(
                    ExtErrorCode::PathEscape,
                    format!("import specifier '{specifier}' contains empty path segment"),
                ));
            }
            "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(ExtError::new(
                        ExtErrorCode::PathEscape,
                        format!(
                            "import specifier '{specifier}' from '{from_rel}' escapes package root"
                        ),
                    ));
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(ExtError::new(
            ExtErrorCode::PathEscape,
            format!("import specifier '{specifier}' resolves to empty path"),
        ));
    }
    let resolved = parts.join("/");
    validate_rel_path(&resolved)?;
    Ok(resolved)
}
