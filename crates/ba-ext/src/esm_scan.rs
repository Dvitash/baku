//! Pure-Rust ESM import specifier scanner for validating closed package import graphs.
//!
//! Recognizes:
//! - `import ... from "spec"` / `import "spec"`
//! - `export ... from "spec"`
//! - `import("spec")` (enumerated literal dynamic import leaf)
//!
//! Rejects non-literal dynamic `import(expr)` so every reachable module is statically known
//! and verified against `integrity.json` and the selected operation's closure.

use crate::error::{ExtError, ExtErrorCode, ExtResult};

/// Builtin Psychoscript modules that extensions may import.
pub const ALLOWED_BUILTINS: &[&str] = &["bpy", "mathutils", "bpy_extras.object_utils"];

/// Scan an ESM source file and return all imported specifiers in source order.
pub fn scan_imports(source: &str, file_path: &str) -> ExtResult<Vec<String>> {
    let tokens = tokenize(source, file_path)?;
    let mut specs = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Tok::Ident(word) if word == "import" => {
                // Skip `import.meta`
                if matches!(tokens.get(i + 1), Some(Tok::Punct('.'))) {
                    i += 2;
                    continue;
                }
                // Dynamic `import(...)`
                if matches!(tokens.get(i + 1), Some(Tok::Punct('('))) {
                    match (tokens.get(i + 2), tokens.get(i + 3)) {
                        (Some(Tok::Str(spec)), Some(Tok::Punct(')'))) => {
                            specs.push(spec.clone());
                            i += 4;
                            continue;
                        }
                        (Some(Tok::Str(spec)), Some(Tok::Punct(','))) => {
                            // `import("spec", { with: ... })`
                            specs.push(spec.clone());
                            i += 3;
                            continue;
                        }
                        _ => {
                            return Err(ExtError::new(
                                ExtErrorCode::UndeclaredImport,
                                format!(
                                    "non-literal dynamic import() in '{file_path}' is refused; extension imports must be static or string-literal leaves"
                                ),
                            ));
                        }
                    }
                }
                // Side-effect import: `import "spec"`
                if let Some(Tok::Str(spec)) = tokens.get(i + 1) {
                    specs.push(spec.clone());
                    i += 2;
                    continue;
                }
                // Static `import ... from "spec"`
                let mut j = i + 1;
                while j < tokens.len() {
                    if matches!(&tokens[j], Tok::Punct(';')) {
                        break;
                    }
                    if matches!(&tokens[j], Tok::Ident(w) if w == "from")
                        && let Some(Tok::Str(spec)) = tokens.get(j + 1)
                    {
                        specs.push(spec.clone());
                        j += 2;
                        break;
                    }
                    j += 1;
                }
                i = j;
            }
            Tok::Ident(word) if word == "export" => {
                // Re-export: `export { ... } from "spec"` or `export * from "spec"`
                let mut j = i + 1;
                let mut depth = 0usize;
                while j < tokens.len() {
                    match &tokens[j] {
                        Tok::Punct('{') => depth += 1,
                        Tok::Punct('}') => depth = depth.saturating_sub(1),
                        Tok::Punct(';') if depth == 0 => break,
                        Tok::Ident(w) if w == "from" && depth == 0 => {
                            if let Some(Tok::Str(spec)) = tokens.get(j + 1) {
                                specs.push(spec.clone());
                                j += 2;
                                break;
                            }
                        }
                        // Stop at declaration keywords so we don't scan into function bodies
                        Tok::Ident(w)
                            if depth == 0
                                && matches!(
                                    w.as_str(),
                                    "function"
                                        | "async"
                                        | "const"
                                        | "let"
                                        | "var"
                                        | "class"
                                        | "default"
                                ) =>
                        {
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                i = j.max(i + 1);
            }
            _ => {
                i += 1;
            }
        }
    }
    Ok(specs)
}

#[derive(Debug, Clone)]
enum Tok {
    Ident(String),
    Str(String),
    Punct(char),
    Other,
}

fn tokenize(src: &str, file_path: &str) -> ExtResult<Vec<Tok>> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("unterminated block comment in '{file_path}'"),
                ));
            }
            continue;
        }
        // String literal ('...' or "...")
        if b == b'\'' || b == b'"' {
            let quote = b;
            i += 1;
            let mut val = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let c = bytes[i];
                if c == b'\\' {
                    i += 1;
                    if i < bytes.len() {
                        match bytes[i] {
                            b'n' => val.push('\n'),
                            b'r' => val.push('\r'),
                            b't' => val.push('\t'),
                            b'\\' => val.push('\\'),
                            b'\'' => val.push('\''),
                            b'"' => val.push('"'),
                            other => val.push(other as char),
                        }
                        i += 1;
                    }
                    continue;
                }
                if c == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = src[i..].chars().next().unwrap_or('\0');
                val.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("unterminated string literal in '{file_path}'"),
                ));
            }
            out.push(Tok::Str(val));
            continue;
        }
        // Template literal (`...`) — skip safely, preserving `${ ... }` expressions as tokens
        if b == b'`' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'`' {
                    i += 1;
                    break;
                }
                if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
                    // Scan nested expression until matching '}'
                    i += 2;
                    let mut depth = 1usize;
                    let start = i;
                    while i < bytes.len() && depth > 0 {
                        match bytes[i] {
                            b'{' => depth += 1,
                            b'}' => depth -= 1,
                            b'\'' | b'"' => {
                                let q = bytes[i];
                                i += 1;
                                while i < bytes.len() && bytes[i] != q {
                                    if bytes[i] == b'\\' {
                                        i += 1;
                                    }
                                    i += 1;
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                    let expr = &src[start..i.saturating_sub(1)];
                    out.extend(tokenize(expr, file_path)?);
                    continue;
                }
                i += 1;
            }
            out.push(Tok::Other);
            continue;
        }
        // Identifier
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            out.push(Tok::Ident(src[start..i].to_string()));
            continue;
        }
        // Punctuation we care about
        if matches!(b, b'(' | b')' | b'{' | b'}' | b';' | b',' | b'.') {
            out.push(Tok::Punct(b as char));
            i += 1;
            continue;
        }
        out.push(Tok::Other);
        i += 1;
    }
    Ok(out)
}
