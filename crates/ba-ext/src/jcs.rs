//! RFC 8785 JSON Canonicalization Scheme (JCS), strict JSON parser, and BLAKE3 identity helpers.
//!
//! Strict parsing rejects:
//! - Duplicate object keys
//! - Non-finite numbers (NaN / ±Inf)
//! - Unsafe integer literals outside IEEE-754 safe range [-(2^53 - 1), 2^53 - 1]
//!   (store large counters as decimal strings per spec)

use crate::error::{ExtError, ExtErrorCode, ExtResult};
use serde_json::{Map, Number, Value};

/// Maximum exact IEEE-754 double integer (2^53 - 1).
pub const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
/// Minimum exact IEEE-754 double integer (-(2^53 - 1)).
pub const MIN_SAFE_INTEGER: i64 = -9_007_199_254_740_991;

/// Domain separation prefix for canonical package root digests (`baku.extension/1\0`).
pub const PACKAGE_ROOT_DOMAIN: &[u8] = b"baku.extension/1\0";

/// Compute 32-byte raw BLAKE3 digest.
pub fn blake3_raw(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// Compute 64 lowercase hex BLAKE3 digest.
pub fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Decode a 64-character lowercase hex digest into 32 raw bytes.
pub fn decode_hex32(hex: &str) -> ExtResult<[u8; 32]> {
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ExtError::new(
            ExtErrorCode::InvalidManifest,
            format!("expected 64 lowercase hex characters for BLAKE3 digest, got '{hex}'"),
        ));
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[2 * i]);
        let lo = hex_nibble(bytes[2 * i + 1]);
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        _ => unreachable!("validated lowercase hex"),
    }
}

/// Canonical package root digest:
/// `BLAKE3("baku.extension/1\0" || raw32(manifest_b3) || raw32(integrity_b3))`.
pub fn compute_package_root(manifest_b3: &[u8; 32], integrity_b3: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(PACKAGE_ROOT_DOMAIN);
    hasher.update(manifest_b3);
    hasher.update(integrity_b3);
    *hasher.finalize().as_bytes()
}

/// Hex-encoded canonical package root digest.
pub fn compute_package_root_hex(
    manifest_b3_hex: &str,
    integrity_b3_hex: &str,
) -> ExtResult<String> {
    let m = decode_hex32(manifest_b3_hex)?;
    let i = decode_hex32(integrity_b3_hex)?;
    let root = compute_package_root(&m, &i);
    Ok(encode_hex(&root))
}

/// Encode bytes as lowercase hex.
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Parse UTF-8 JSON strictly, rejecting duplicate object keys, non-finite numbers,
/// trailing tokens, and unsafe integer literals outside `-(2^53-1)..=(2^53-1)`.
pub fn parse_json_strict(input: &str) -> ExtResult<Value> {
    let mut parser = StrictParser::new(input);
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err(ExtError::new(
            ExtErrorCode::InvalidManifest,
            format!("trailing characters at byte offset {}", parser.pos),
        ));
    }
    Ok(value)
}

const MAX_JSON_DEPTH: usize = 64;

struct StrictParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> StrictParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn err(&self, msg: impl Into<String>) -> ExtError {
        ExtError::new(
            ExtErrorCode::InvalidManifest,
            format!("invalid JSON at byte {}: {}", self.pos, msg.into()),
        )
    }

    fn parse_value(&mut self, depth: usize) -> ExtResult<Value> {
        if depth > MAX_JSON_DEPTH {
            return Err(self.err("JSON nesting exceeds maximum depth (64)"));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal(b"null", Value::Null),
            Some(b't') => self.parse_literal(b"true", Value::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", Value::Bool(false)),
            Some(b'"') => self.parse_string().map(Value::String),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(other) => Err(self.err(format!("unexpected byte 0x{other:02x}"))),
            None => Err(self.err("unexpected end of input")),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: Value) -> ExtResult<Value> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(self.err(format!(
                "expected '{}'",
                std::str::from_utf8(lit).unwrap_or("?")
            )))
        }
    }

    fn parse_array(&mut self, depth: usize) -> ExtResult<Value> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']' in array")),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> ExtResult<Value> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = Map::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected object key string"));
            }
            let key = self.parse_string()?;
            if map.contains_key(&key) {
                return Err(ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("duplicate JSON object key '{key}'"),
                ));
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected ':' after object key"));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.err("expected ',' or '}' in object")),
            }
        }
    }

    fn parse_string(&mut self) -> ExtResult<String> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        while !self.is_eof() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(self.err("unescaped control character in string"));
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = self.peek().ok_or_else(|| self.err("unterminated escape"))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if !self.bytes[self.pos..].starts_with(b"\\u") {
                                return Err(self.err("lone high surrogate in string"));
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(self.err("invalid low surrogate in string"));
                            }
                            let cp =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| self.err("invalid surrogate pair"))?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(self.err("lone low surrogate in string"));
                        } else {
                            let ch = char::from_u32(code as u32)
                                .ok_or_else(|| self.err("invalid unicode scalar"))?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(self.err("invalid string escape")),
                }
            } else {
                // Advance one full UTF-8 char.
                let ch = self.src[self.pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| self.err("invalid UTF-8"))?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err(self.err("unterminated string"))
    }

    fn parse_hex4(&mut self) -> ExtResult<u16> {
        if self.pos + 4 > self.bytes.len() {
            return Err(self.err("incomplete \\uXXXX escape"));
        }
        let slice = &self.src[self.pos..self.pos + 4];
        let val = u16::from_str_radix(slice, 16)
            .map_err(|_| self.err(format!("invalid hex escape '\\u{slice}'")))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> ExtResult<Value> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(self.err("leading zero in number"));
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("invalid number")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err(self.err("missing digits after decimal point"));
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err(self.err("missing exponent digits"));
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let raw = &self.src[start..self.pos];
        if !is_float {
            let n: i64 = raw.parse().map_err(|_| {
                ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("unsafe integer literal '{raw}' (outside IEEE-754 safe range; encode large counters as decimal strings)"),
                )
            })?;
            if !(MIN_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n) {
                return Err(ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!(
                        "unsafe integer literal '{raw}' (outside IEEE-754 safe range; encode large counters as decimal strings)"
                    ),
                ));
            }
            if raw == "-0" {
                return Ok(Value::Number(Number::from(0)));
            }
            Ok(Value::Number(Number::from(n)))
        } else {
            let f: f64 = raw.parse().map_err(|_| self.err("invalid float literal"))?;
            if !f.is_finite() {
                return Err(ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("non-finite numeric literal '{raw}'"),
                ));
            }
            let normalized = if f == 0.0 { 0.0 } else { f };
            let num = Number::from_f64(normalized).ok_or_else(|| {
                ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("non-finite numeric value '{raw}'"),
                )
            })?;
            Ok(Value::Number(num))
        }
    }
}

/// Validate that a `serde_json::Value` contains no non-finite floats or unsafe integers.
pub fn validate_jcs_value(value: &Value) -> ExtResult<()> {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(()),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if !(MIN_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&i) {
                    return Err(ExtError::new(
                        ExtErrorCode::InvalidManifest,
                        format!("unsafe integer value {i} outside IEEE-754 safe range"),
                    ));
                }
                Ok(())
            } else if let Some(u) = n.as_u64() {
                if u > MAX_SAFE_INTEGER as u64 {
                    return Err(ExtError::new(
                        ExtErrorCode::InvalidManifest,
                        format!("unsafe integer value {u} outside IEEE-754 safe range"),
                    ));
                }
                Ok(())
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(ExtError::new(
                        ExtErrorCode::InvalidManifest,
                        "non-finite float value in canonical JSON",
                    ));
                }
                Ok(())
            } else {
                Err(ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("unsupported JSON number {n}"),
                ))
            }
        }
        Value::Array(items) => {
            for item in items {
                validate_jcs_value(item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for v in map.values() {
                validate_jcs_value(v)?;
            }
            Ok(())
        }
    }
}

/// Serialize a `Value` into RFC 8785 canonical UTF-8 JSON bytes.
pub fn to_jcs_string(value: &Value) -> ExtResult<String> {
    validate_jcs_value(value)?;
    let mut out = String::new();
    write_jcs(value, &mut out)?;
    Ok(out)
}

/// Compute `BLAKE3(JCS(value))` as 32 raw bytes.
pub fn jcs_blake3_raw(value: &Value) -> ExtResult<[u8; 32]> {
    let canonical = to_jcs_string(value)?;
    Ok(blake3_raw(canonical.as_bytes()))
}

/// Compute `BLAKE3(JCS(value))` as 64 lowercase hex characters.
pub fn jcs_blake3_hex(value: &Value) -> ExtResult<String> {
    let canonical = to_jcs_string(value)?;
    Ok(blake3_hex(canonical.as_bytes()))
}

fn write_jcs(value: &Value, out: &mut String) -> ExtResult<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => write_jcs_number(n, out)?,
        Value::String(s) => write_jcs_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_jcs(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            // RFC 8785 §3.2.3: sort property names by UTF-16 code units.
            entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_jcs_string(k, out);
                out.push(':');
                write_jcs(v, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_jcs_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_jcs_number(n: &Number, out: &mut String) -> ExtResult<()> {
    if let Some(i) = n.as_i64() {
        out.push_str(&i.to_string());
        return Ok(());
    }
    if let Some(u) = n.as_u64() {
        out.push_str(&u.to_string());
        return Ok(());
    }
    let f = n.as_f64().ok_or_else(|| {
        ExtError::new(
            ExtErrorCode::InvalidManifest,
            "non-representable JSON number",
        )
    })?;
    if !f.is_finite() {
        return Err(ExtError::new(
            ExtErrorCode::InvalidManifest,
            "non-finite JSON float",
        ));
    }
    if f == 0.0 {
        out.push('0');
        return Ok(());
    }
    // Check if float is an exact safe integer (e.g. 1.0 -> 1 per RFC 8785).
    if f.fract() == 0.0 && f >= MIN_SAFE_INTEGER as f64 && f <= MAX_SAFE_INTEGER as f64 {
        out.push_str(&(f as i64).to_string());
        return Ok(());
    }
    // ECMAScript / RFC 8785 number formatting via Rust's shortest round-trip representation.
    let abs = f.abs();
    if !(1e-6..1e21).contains(&abs) {
        let s = format!("{f:e}");
        if let Some((mantissa, exp)) = s.split_once('e') {
            let exp_val: i32 = exp.parse().unwrap_or(0);
            let sign = if exp_val >= 0 { "+" } else { "" };
            out.push_str(mantissa);
            out.push('e');
            out.push_str(sign);
            out.push_str(&exp_val.to_string());
        } else {
            out.push_str(&s);
        }
    } else {
        out.push_str(&f.to_string());
    }
    Ok(())
}
