//! Escape-hatch handlers: safe RNA paths (`rna.get` / `rna.set`), `ops.call`.
//!
//! Path parsing, type checking, readonly protection and result shaping are pure Rust.
//! Values flow through the direct `ba_rna_*` C ABI whenever the C resolver supports the
//! path; exotic cases (custom properties, pointer assignment, integer/bool arrays,
//! numeric enum indices) use a temporary resolution shim until dedicated C functions
//! exist.
//!
//! TEMP_PY_ADAPTER: adapter_missing_primitive is the only place this module reaches
//! Blender's embedded Python (for rna_info, rna_set and ops_call raw execution).
//!
//! SHIM_TODO(ba_rna_info_json: int32_t ba_rna_info_json(const char *path, char **out_json))
//! returns @BT@{value,type,rna_type,readonly,array_length,enum,min,max,fixed_type}@BT@ so
//! @BT@rna.get@BT@ needs no Python at all.
//! SHIM_TODO(ba_rna_set_any_json: int32_t ba_rna_set_any_json(const char *path, const char *value_json, char **out_json))
//! covers IDProperty/custom-property creation and pointer assignment (subsumes
//! @BT@ba_rna_set_id@BT@, @BT@ba_rna_set_i32_array@BT@ and @BT@ba_rna_set_enum_index@BT@).
//! SHIM_TODO(ba_ops_call: int32_t ba_ops_call(const char *idname, const char *args_json, const char *override_json, char **out_json))
//! so @BT@ops.call@BT@ can execute without touching Python.

use crate::handlers::health::health_facts;
use crate::handlers::scene::push_health_issues;
use crate::handlers::session::map_shim_err;
use crate::shots;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::{BA_ERR_NOT_FOUND, BlenderEngine};
use serde_json::{Value, json};
use std::time::Instant;

const MAX_PATH: usize = 2048;
const OPS_TIMEOUT_MS: i64 = 3_600_000;

#[derive(Debug, Clone)]
enum RnaSeg {
    Attr(String),
    Index(#[allow(dead_code)] i64),
    Key(String),
}

fn path_error(path: &str, message: impl Into<String>, offset: usize) -> CommandError {
    CommandError::new(
        ErrorCode::ValidationError,
        format!("Invalid RNA path '{}': {}", path, message.into()),
    )
    .with_hint(
        "Use dot attributes with ['Name'] or [index] keys, e.g. objects[\"Cube\"].location[2].",
    )
    .with_details(json!({"path": path, "offset": offset}))
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn parse_ident(path: &str, bytes: &[u8], pos: &mut usize) -> Result<String, CommandError> {
    let start = *pos;
    if start >= bytes.len() || !is_ident_start(bytes[start]) {
        return Err(path_error(
            path,
            format!("expected an attribute name at offset {}", start),
            start,
        ));
    }
    let mut end = start + 1;
    while end < bytes.len() && is_ident_continue(bytes[end]) {
        end += 1;
    }
    *pos = end;
    Ok(path[start..end].to_string())
}

fn parse_rna_path(path: &str) -> Result<Vec<RnaSeg>, CommandError> {
    let source = path.trim();
    if source.is_empty() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "RNA path must be a non-empty string",
        )
        .with_hint("Example: scene.render.fps or objects[\"Cube\"].location."));
    }
    if source.chars().count() > MAX_PATH {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("RNA path exceeds {} characters", MAX_PATH),
        )
        .with_details(json!({"path_length": source.chars().count()})));
    }
    let bytes = source.as_bytes();
    let mut pos = 0usize;
    let mut segments = Vec::new();
    segments.push(RnaSeg::Attr(parse_ident(source, bytes, &mut pos)?));
    while pos < bytes.len() {
        match bytes[pos] {
            b'.' => {
                pos += 1;
                segments.push(RnaSeg::Attr(parse_ident(source, bytes, &mut pos)?));
            }
            b'[' => {
                let bracket = pos;
                pos += 1;
                while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                    pos += 1;
                }
                if pos >= bytes.len() {
                    return Err(path_error(
                        source,
                        "unterminated '[' at end of path",
                        bracket,
                    ));
                }
                if bytes[pos] == b'\'' || bytes[pos] == b'"' {
                    let quote = bytes[pos];
                    let start = pos;
                    pos += 1;
                    let mut key = String::new();
                    let mut closed = false;
                    while pos < bytes.len() {
                        let byte = bytes[pos];
                        if byte == b'\\' {
                            pos += 1;
                            if pos >= bytes.len() {
                                return Err(path_error(
                                    source,
                                    "unterminated escape in string key",
                                    start,
                                ));
                            }
                            match bytes[pos] {
                                b'n' => key.push('\n'),
                                b't' => key.push('\t'),
                                b'r' => key.push('\r'),
                                b'\\' => key.push('\\'),
                                b'\'' => key.push('\''),
                                b'"' => key.push('"'),
                                other => {
                                    key.push('\\');
                                    key.push(other as char);
                                }
                            }
                            pos += 1;
                            continue;
                        }
                        if byte == quote {
                            closed = true;
                            pos += 1;
                            break;
                        }
                        let ch = source[pos..].chars().next().unwrap_or('\u{fffd}');
                        key.push(ch);
                        pos += ch.len_utf8();
                    }
                    if !closed {
                        return Err(path_error(source, "unterminated string key", start));
                    }
                    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                        pos += 1;
                    }
                    if pos >= bytes.len() || bytes[pos] != b']' {
                        return Err(path_error(source, "missing closing ']'", pos));
                    }
                    pos += 1;
                    segments.push(RnaSeg::Key(key));
                } else {
                    let start = pos;
                    if pos < bytes.len() && bytes[pos] == b'-' {
                        pos += 1;
                    }
                    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                        pos += 1;
                    }
                    if start == pos {
                        return Err(path_error(
                            source,
                            "expected an integer index or a quoted string key",
                            start,
                        ));
                    }
                    let raw = &source[start..pos];
                    let index = raw.parse::<i64>().map_err(|_| {
                        path_error(source, format!("invalid array index '{}'", raw), start)
                    })?;
                    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                        pos += 1;
                    }
                    if pos >= bytes.len() || bytes[pos] != b']' {
                        return Err(path_error(source, "missing closing ']'", pos));
                    }
                    pos += 1;
                    segments.push(RnaSeg::Index(index));
                }
            }
            other => {
                return Err(path_error(
                    source,
                    format!(
                        "expected '.' or '[' at offset {}, found '{}'",
                        pos, other as char
                    ),
                    pos,
                ));
            }
        }
    }
    Ok(segments)
}

/// Blender's RNA path parser only accepts double-quoted keys, so paths go to the shim in this
/// canonical form (`objects['Cube']` -> `objects["Cube"]`).
fn canonical_path(segments: &[RnaSeg]) -> String {
    let mut out = String::new();
    for segment in segments {
        match segment {
            RnaSeg::Attr(name) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(name);
            }
            RnaSeg::Index(index) => out.push_str(&format!("[{index}]")),
            RnaSeg::Key(key) => {
                out.push_str("[\"");
                for ch in key.chars() {
                    match ch {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\t' => out.push_str("\\t"),
                        '\r' => out.push_str("\\r"),
                        other => out.push(other),
                    }
                }
                out.push_str("\"]");
            }
        }
    }
    out
}

/// Where an unresolvable path stops: the first segment that fails, the longest prefix that
/// resolves and what is available there (property identifiers of a struct, keys of a collection).
fn not_found_details(ctx: &CommandContext<'_>, segments: &[RnaSeg]) -> Value {
    // `scene.` / `data.` are roots, not properties.
    let root = matches!(segments.first(), Some(RnaSeg::Attr(a)) if a == "scene" || a == "data");
    let start = if root && segments.len() > 1 { 2 } else { 1 };
    let mut resolved = if root && segments.len() > 1 {
        Some(canonical_path(&segments[..1]))
    } else {
        None
    };
    let mut failing = 0;
    for end in start..=segments.len() {
        failing = end - 1;
        if ctx
            .engine
            .rna_prop_info_json(&canonical_path(&segments[..end]))
            .is_err()
        {
            break;
        }
        resolved = Some(canonical_path(&segments[..end]));
        failing = end;
    }
    let segment = segments.get(failing).map(|segment| match segment {
        RnaSeg::Attr(name) => name.clone(),
        RnaSeg::Index(_) | RnaSeg::Key(_) => canonical_path(&segments[failing..=failing]),
    });
    let children = ctx
        .engine
        .inspect_op_json(
            "rna_children",
            &json!({"path": resolved.clone().unwrap_or_default()}).to_string(),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}));
    json!({
        "segment": segment,
        "resolved": resolved,
        "resolved_kind": children.get("kind").cloned().unwrap_or(Value::Null),
        "rna_type": children.get("rna_type").cloned().unwrap_or(Value::Null),
        "available": children.get("available").cloned().unwrap_or_else(|| json!([])),
        "available_total": children.get("total").cloned().unwrap_or(json!(0)),
    })
}

#[allow(dead_code)]
fn tokens_json(segments: &[RnaSeg]) -> Value {
    Value::Array(
        segments
            .iter()
            .map(|segment| match segment {
                RnaSeg::Attr(name) => json!(["a", name]),
                RnaSeg::Index(index) => json!(["i", index]),
                RnaSeg::Key(key) => json!(["k", key]),
            })
            .collect(),
    )
}

fn fetch_info(ctx: &CommandContext<'_>, segments: &[RnaSeg]) -> Result<Value, CommandError> {
    match ctx.engine.rna_prop_info_json(&canonical_path(segments)) {
        Ok(raw) => {
            let mut val: Value = serde_json::from_str(&raw).map_err(|e| {
                CommandError::new(
                    ErrorCode::InternalError,
                    format!("Invalid RNA info JSON: {e}"),
                )
            })?;
            if let Some(obj) = val.as_object_mut() {
                let py_type = match obj.get("value") {
                    Some(Value::Bool(_)) => "bool",
                    Some(Value::Number(n)) if n.is_i64() || n.is_u64() => "int",
                    Some(Value::Number(_)) => "float",
                    Some(Value::String(_)) => "str",
                    Some(Value::Array(_)) => "list",
                    Some(Value::Object(_)) => "dict",
                    _ => "NoneType",
                };
                obj.insert("type".to_string(), json!(py_type));
            }
            Ok(val)
        }
        Err(e) => Ok(json!({
            "ok": false,
            "error": if e.code == blender_sys::BA_ERR_NOT_FOUND { "not_found" } else { "invalid" },
            "message": e.message
        })),
    }
}

fn info_error(
    ctx: &CommandContext<'_>,
    path: &str,
    segments: &[RnaSeg],
    info: &Value,
) -> CommandError {
    let kind = info
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("invalid");
    let code = match kind {
        "not_found" => ErrorCode::NotFound,
        "readonly" => ErrorCode::InvalidState,
        _ => ErrorCode::ValidationError,
    };
    let message = info
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("RNA path could not be resolved");
    if matches!(code, ErrorCode::NotFound) {
        let mut details = not_found_details(ctx, segments);
        let segment = details["segment"].as_str().unwrap_or("").to_string();
        let at = match (details["resolved"].as_str(), details["rna_type"].as_str()) {
            (Some(resolved), Some(rna_type)) => format!("{resolved} ({rna_type})"),
            (Some(resolved), None) => resolved.to_string(),
            (None, _) => "the root (bpy.data or the active scene)".to_string(),
        };
        let reason = match details["resolved_kind"].as_str() {
            Some("null") => format!("{at} is None"),
            _ => format!("'{segment}' does not resolve at {at}"),
        };
        details["path"] = json!(path);
        return CommandError::new(code, format!("RNA path '{path}' not found: {reason}"))
            .with_details(details)
            .with_hint(
                "Use one of details.available at details.resolved (keys as [\"Name\"] or [index]); \
                 schema.describe <rna_type> lists a struct's properties.",
            );
    }
    CommandError::new(code, format!("{} (path '{}')", message, path))
        .with_details(json!({
            "path": path,
            "segment": info.get("segment").cloned().unwrap_or(Value::Null),
            "available": info.get("available").cloned().unwrap_or_else(|| json!([])),
        }))
        .with_hint("Read the property first with rna.get to inspect its type and readonly flag.")
}

fn infer_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_i64() || number.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn shaped_result(path: &str, value: Value, info: Option<&Value>) -> Value {
    let mut out = json!({
        "path": path,
        "value": value,
        "type": infer_type(&value),
        "rna_type": Value::Null,
        "readonly": Value::Null,
        "array_length": 0,
    });
    if let Some(info) = info {
        if let Some(type_name) = info.get("type").and_then(Value::as_str) {
            out["type"] = json!(type_name);
        }
        if let Some(rna_type) = info.get("rna_type") {
            out["rna_type"] = rna_type.clone();
        }
        if let Some(readonly) = info.get("readonly") {
            out["readonly"] = readonly.clone();
        }
        if let Some(length) = info.get("array_length").and_then(Value::as_u64) {
            out["array_length"] = json!(length);
        }
        for key in ["enum", "min", "max", "fixed_type", "length"] {
            if let Some(field) = info.get(key)
                && !field.is_null()
            {
                out[key] = field.clone();
            }
        }
    }
    out
}

pub fn handle_get(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let path = params.get("path").and_then(Value::as_str).unwrap_or("");
    let segments = parse_rna_path(path)?;
    match ctx.engine.rna_get_json(&canonical_path(&segments)) {
        Ok(raw) => {
            let value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
            let info = fetch_info(ctx, &segments).ok();
            Ok(shaped_result(path, value, info.as_ref()))
        }
        Err(error) if error.code == BA_ERR_NOT_FOUND => {
            let info = fetch_info(ctx, &segments)?;
            if info.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(shaped_result(
                    path,
                    info.get("value").cloned().unwrap_or(Value::Null),
                    Some(&info),
                ))
            } else {
                Err(info_error(ctx, path, &segments, &info))
            }
        }
        Err(error) => {
            let mut mapped = map_shim_err(error);
            mapped.message = format!("RNA path '{}': {}", path, mapped.message);
            Err(mapped
                .with_hint("Call rna.get on the parent path to inspect its type and children."))
        }
    }
}

enum SetMode {
    F64,
    I32,
    Bool,
    Str,
    F32Array,
    Shim,
}

fn is_integral(number: &serde_json::Number) -> bool {
    number.is_i64() || number.is_u64() || number.as_f64().is_some_and(|f| f.fract() == 0.0)
}

fn choose_mode(
    path: &str,
    rna_type: Option<&str>,
    array_length: u64,
    value: &Value,
) -> Result<SetMode, CommandError> {
    if value.is_object() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!(
                "rna.set on '{}' expects a scalar, vector, string, boolean or null",
                path
            ),
        )
        .with_hint(
            "Inspect the property with rna.get; nested structs must be set one leaf at a time.",
        ));
    }
    if let Some(array) = value.as_array() {
        if array_length == 0
            && let Some(scalar @ ("STRING" | "ENUM" | "INT" | "FLOAT" | "BOOLEAN")) = rna_type
        {
            return Err(type_mismatch(path, scalar, value));
        }
        if array_length > 0 && array.len() as u64 != array_length {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "'{}' expects an array of {} values, got {}",
                    path,
                    array_length,
                    array.len()
                ),
            )
            .with_details(json!({"path": path, "expected": array_length, "got": array.len()})));
        }
        if array.iter().any(|item| item.is_object() || item.is_array()) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("'{}' expects an array of scalars", path),
            ));
        }
        return Ok(match rna_type {
            Some("FLOAT") => SetMode::F32Array,
            _ => SetMode::Shim,
        });
    }
    if value.is_null() {
        return Ok(SetMode::Shim);
    }
    if value.as_bool().is_some() {
        return match rna_type {
            Some("BOOLEAN") => Ok(SetMode::Bool),
            None => Ok(SetMode::Shim),
            Some(other) => Err(type_mismatch(path, other, value)),
        };
    }
    if let Some(number) = value.as_number() {
        return match rna_type {
            Some("INT") => {
                if !is_integral(number) {
                    Err(CommandError::new(
                        ErrorCode::ValidationError,
                        format!("'{}' is an INT property and needs a whole number", path),
                    ))
                } else {
                    Ok(SetMode::I32)
                }
            }
            Some("FLOAT") => Ok(SetMode::F64),
            Some("ENUM") => Ok(SetMode::Shim),
            None => Ok(SetMode::Shim),
            Some(other) => Err(type_mismatch(path, other, value)),
        };
    }
    if value.is_string() {
        return match rna_type {
            Some("STRING") | Some("ENUM") => Ok(SetMode::Str),
            Some("POINTER") | None => Ok(SetMode::Shim),
            Some(other) => Err(type_mismatch(path, other, value)),
        };
    }
    Err(CommandError::new(
        ErrorCode::ValidationError,
        format!("Unsupported value type for '{}'", path),
    ))
}

/// The VALIDATION_ERROR for a value of the wrong JSON type: names what arrived and the params to
/// send instead, for --json / MCP and for the CLI's --value flag (which reads its text as JSON).
fn type_mismatch(path: &str, rna_type: &str, value: &Value) -> CommandError {
    type_mismatch_suggesting(path, rna_type, value, None)
}

/// [`type_mismatch`] with the value to suggest when the caller knows a better one.
fn type_mismatch_suggesting(
    path: &str,
    rna_type: &str,
    value: &Value,
    suggested: Option<Value>,
) -> CommandError {
    let got = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let text = value.as_str().map(str::trim);
    let (wanted, example) = match rna_type {
        "STRING" | "ENUM" => (
            "a JSON string",
            json!(text.map_or_else(|| value.to_string(), str::to_string)),
        ),
        "INT" => (
            "a JSON number (a whole number)",
            json!(text.and_then(|t| t.parse::<i64>().ok()).unwrap_or(1)),
        ),
        "FLOAT" => (
            "a JSON number",
            json!(text.and_then(|t| t.parse::<f64>().ok()).unwrap_or(1.0)),
        ),
        "BOOLEAN" => (
            "a JSON boolean",
            json!(text.map_or(value.as_f64() != Some(0.0), |t| !matches!(
                t.to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            ))),
        ),
        _ => (
            "a datablock name string, {\"id_kind\", \"name\"} or null",
            json!("<datablock name>"),
        ),
    };
    let example = suggested.unwrap_or(example);
    let params = json!({"path": path, "value": example});
    CommandError::new(
        ErrorCode::ValidationError,
        format!(
            "'{path}' is {} {rna_type} property and needs {wanted}; got a JSON {got}: {value}",
            if matches!(rna_type, "ENUM" | "INT") {
                "an"
            } else {
                "a"
            }
        ),
    )
    .with_hint(match (rna_type, value) {
        // A data_path such as ["prop"] is text: it arrives as a JSON array when a hint is decoded
        // once too often.
        ("STRING", Value::Array(_) | Value::Object(_)) => format!(
            "{} The value is the text {} as one JSON string, not a JSON {got}.",
            command_hint("rna.set", &params),
            example.as_str().unwrap_or_default()
        ),
        _ => command_hint("rna.set", &params),
    })
    .with_details(json!({
        "path": path,
        "rna_type": rna_type,
        "received_type": got,
        "received": value,
        "suggested_value": example,
        "cli": format!(
            "{} (the --value flag reads JSON: --value {})",
            cli_line("rna.set", &params),
            shell_quote(&example.to_string())
        ),
    }))
}

/// The params object to send, with no front-door quoting: it is the MCP tool's arguments as they
/// are and the CLI's --json object. The CLI line goes in a separate `cli` field ([`cli_line`]),
/// which ba-mcp drops.
pub(crate) fn command_hint(command: &str, params: &Value) -> String {
    format!("Send {command} params {params}.")
}

/// A complete, shell-quoted `ba <command> --json '...'` line for a `cli` field.
pub(crate) fn cli_line(command: &str, params: &Value) -> String {
    format!("ba {command} --json {}", shell_quote(&params.to_string()))
}

/// POSIX shell word for `text`: bare when it is plainly safe, else single-quoted.
fn shell_quote(text: &str) -> String {
    let bare = !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b));
    match bare {
        true => text.to_string(),
        false => format!("'{}'", text.replace('\'', "'\\''")),
    }
}

/// The driver struct whose `expression` a path writes: `...drivers[N].driver.expression`.
fn driver_expression_path(segments: &[RnaSeg]) -> Option<String> {
    let canonical = canonical_path(segments);
    let driver = canonical.strip_suffix(".expression")?;
    driver.ends_with(".driver").then(|| driver.to_string())
}

/// Checks a driver-expression write before it lands, so a dead driver is never stored silently:
/// only a SCRIPTED driver reads its expression, and the text must fit Blender's limit and compile.
/// Returns the driver's path, for the simple-expression check after the write.
fn driver_expression_write(
    ctx: &mut CommandContext<'_>,
    path: &str,
    params: &Value,
) -> Result<Option<String>, CommandError> {
    let Ok(segments) = parse_rna_path(path) else {
        return Ok(None);
    };
    let Some(driver) = driver_expression_path(&segments) else {
        return Ok(None);
    };
    let Some(expression) = params.get("value").and_then(Value::as_str) else {
        return Ok(None);
    };
    let kind = shots::rna_value(ctx.engine, &format!("{driver}.type"))
        .and_then(|value| value.as_str().map(str::to_string));
    if let Some(kind) = kind.filter(|kind| kind != "SCRIPTED") {
        let fix = json!({"cmd": "rna.set", "params": {"path": format!("{driver}.type"), "value": "SCRIPTED"}});
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("Driver {driver} is a {kind} driver, which ignores its expression"),
        )
        .with_hint(format!(
            "Set {driver}.type to SCRIPTED first (animation_data.drivers.new makes an AVERAGE              driver), or create the driver with rig.drive, which sets the type."
        ))
        .with_details(json!({"driver": driver, "type": kind, "fix": fix})));
    }
    crate::handlers::rig::check_driver_expression(ctx.engine, &driver, expression)?;
    Ok(Some(driver))
}

/// A non-simple expression never evaluates while Python auto-execution is off, which it is in this
/// daemon: restore the previous expression and fail instead of leaving a driver that does nothing.
fn reject_unevaluable_expression(
    ctx: &mut CommandContext<'_>,
    driver: &str,
    out: &Value,
) -> Result<(), CommandError> {
    let simple = shots::rna_value(ctx.engine, &format!("{driver}.is_simple_expression"));
    if simple != Some(Value::Bool(false)) {
        return Ok(());
    }
    let expression = out["value"].as_str().unwrap_or_default().to_string();
    let previous = out.get("previous").cloned().unwrap_or(Value::Null);
    let restored = ctx
        .engine
        .rna_set_any_json(&format!("{driver}.expression"), &previous.to_string())
        .is_ok();
    Err(CommandError::new(
        ErrorCode::DriverUnsafe,
        format!(
            "Driver expression for {driver} is not a Blender simple expression, so it never              evaluates with Python auto-execution off: {expression}"
        ),
    )
    .with_hint(
        "Write a simple expression (arithmetic, comparisons, if/else, math functions and the          driver's variables), or install a Python driver deliberately with rig.drive          allow_python_expr=true.",
    )
    .with_details(json!({
        "driver": driver,
        "expression": expression,
        "restored": restored,
        "previous": previous,
    })))
}

fn shim_set(
    ctx: &mut CommandContext<'_>,
    path: &str,
    segments: &[RnaSeg],
    value: &Value,
) -> Result<(Value, Value, Option<String>, String, bool), CommandError> {
    // Handle creating/updating custom properties on objects["Name"]["prop"] directly via C ABI
    if segments.len() >= 3 {
        let offset = if matches!(&segments[0], RnaSeg::Attr(a) if a == "data") {
            1
        } else {
            0
        };
        if segments.len() == offset + 3
            && let (RnaSeg::Attr(col), RnaSeg::Key(obj_name), RnaSeg::Key(prop_name)) = (
                &segments[offset],
                &segments[offset + 1],
                &segments[offset + 2],
            )
            && col == "objects"
        {
            let prev = ctx
                .engine
                .custom_props_op_json("inspect", obj_name, "{}")
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get(prop_name).and_then(|p| p.get("value")).cloned())
                .unwrap_or(Value::Null);
            let payload = json!({ prop_name: value });
            ctx.engine
                .custom_props_op_json("apply", obj_name, &payload.to_string())
                .map_err(crate::handlers::session::map_shim_err)?;
            let ty = match value {
                Value::Bool(_) => "bool",
                Value::Number(n) if n.is_i64() || n.is_u64() => "int",
                Value::Number(_) => "float",
                Value::String(_) => "str",
                _ => "object",
            };
            let changed = prev != *value;
            return Ok((prev, value.clone(), None, ty.to_string(), changed));
        }
    }
    let result = match ctx
        .engine
        .rna_set_any_json(&canonical_path(segments), &value.to_string())
    {
        Ok(raw) => serde_json::from_str::<Value>(&raw).map_err(|e| {
            CommandError::new(
                ErrorCode::InternalError,
                format!("Invalid rna_set JSON: {e}"),
            )
        })?,
        Err(e) => {
            let err_kind = match e.code {
                blender_sys::BA_ERR_NOT_FOUND => "not_found",
                blender_sys::BA_ERR_INVALID_STATE => "readonly",
                _ => "invalid",
            };
            json!({"ok": false, "error": err_kind, "message": e.message})
        }
    };
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(info_error(ctx, path, segments, &result));
    }
    let previous = result.get("previous").cloned().unwrap_or(Value::Null);
    let new_value = result.get("value").cloned().unwrap_or(Value::Null);
    let rna_type = result
        .get("rna_type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let type_name = result
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("NoneType")
        .to_string();
    let changed = result
        .get("changed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Ok((previous, new_value, rna_type, type_name, changed))
}

pub fn handle_set(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let path = params.get("path").and_then(Value::as_str).unwrap_or("");
    crate::eval::flush_if_path_animated(ctx.engine, ctx.state, path)?;
    let driver = driver_expression_write(ctx, path, params)?;
    let mut out = set_value(ctx, params)?;
    if let Some(driver) = driver {
        reject_unevaluable_expression(ctx, &driver, &out)?;
    }
    // A write into an action changes keyed values the last evaluation wrote, as new keys do.
    if path.starts_with("actions[") || path.starts_with("data.actions[") {
        crate::eval::mark(ctx.state, crate::eval::Pending::NewFrame);
    }
    if parse_rna_path(path).is_ok_and(|segments| canonical_path(&segments) == "scene.frame_current")
    {
        out["camera"] = frame_change(ctx.engine)?;
    }
    let mut warnings: Vec<Value> = match out.get_mut("warnings").map(Value::take) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    // A string value that is itself a JSON string literal ("\"[\\\"lift\\\"]\"") was encoded
    // once too often: the property now holds the quotes too.
    if matches!(out["type"].as_str(), Some("STRING" | "str"))
        && let Some(text) = params["value"].as_str()
        && let Ok(decoded) = serde_json::from_str::<String>(text)
    {
        warnings.push(json!(format!(
            "The value is a JSON-encoded string, so the property now holds its quotes: {text}. To \
             write the text {decoded}, send params {}.",
            json!({"path": path, "value": decoded})
        )));
    }
    if let Some(driver) = parse_rna_path(path)
        .ok()
        .and_then(|segments| driver_check(ctx.engine, &segments))
    {
        if driver["is_valid"] == false {
            let issues = driver["issues"].as_array().into_iter().flatten();
            let problems: Vec<&str> = issues
                .clone()
                .filter_map(|issue| issue["message"].as_str())
                .collect();
            let fix = issues
                .filter_map(|issue| issue["fix"]["params"].as_object())
                .next()
                .map(|params| {
                    format!(
                        " To repair it, send rna.set params {}.",
                        Value::Object(params.clone())
                    )
                })
                .unwrap_or_default();
            warnings.push(json!(format!(
                "The driver is still invalid after this write: {}.{fix}",
                problems.join("; ")
            )));
        }
        out["driver"] = driver;
    }
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    Ok(out)
}

/// After a write to scene.frame_current: update the scene for the new frame and switch the
/// scene camera to the one camera-bound markers select there (BKE_scene_camera_switch_update,
/// which scene.frame_set, playback and renders apply). Returns the scene camera.
fn frame_change(engine: &BlenderEngine) -> Result<Value, CommandError> {
    let frame = shots::rna_value(engine, "scene.frame_current")
        .and_then(|v| v.as_i64())
        .unwrap_or(1) as i32;
    engine.scene_set_frame(frame).map_err(map_shim_err)?;
    let camera = shots::rna_value(engine, "scene.camera").unwrap_or(Value::Null);
    let (frame_shots, _) = shots::scene_shots(engine, frame, frame);
    match frame_shots.first() {
        Some(shot) if camera.as_str() != Some(shot.camera.as_str()) => {
            let name = Value::String(shot.camera.clone());
            engine
                .rna_set_any_json("scene.camera", &name.to_string())
                .map_err(map_shim_err)?;
            Ok(name)
        }
        _ => Ok(camera),
    }
}

/// After a write under `animation_data.drivers[N]`: re-evaluate and report whether that driver is
/// valid now, with scene.validate's invalid_driver issues (message, fix_hint, fix) when it is not.
fn driver_check(engine: &BlenderEngine, segments: &[RnaSeg]) -> Option<Value> {
    let at = segments.windows(3).position(|w| {
        matches!(w, [RnaSeg::Attr(a), RnaSeg::Attr(d), RnaSeg::Index(_)]
            if a == "animation_data" && d == "drivers")
    })?;
    let prefix = canonical_path(&segments[..at + 3]);
    let health = health_facts(engine, 0).ok()?;
    let mine: Vec<Value> = health["invalid_drivers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            item["rna_path"].as_str().is_some_and(|p| {
                p.strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            })
        })
        .cloned()
        .collect();
    let mut issues = Vec::new();
    push_health_issues(engine, &mut issues, &json!({"invalid_drivers": mine}));
    Some(json!({"rna_path": prefix, "is_valid": issues.is_empty(), "issues": issues}))
}

/// A data path on a driver target's datablock (`<target_rna>.id`) that resolves and is closest to
/// the unresolved `data_path`: a JSON-quoted path decoded once, else the failing segment replaced
/// by the nearest name available there (property identifier, collection key, or an object's
/// custom property). None when nothing is close.
/// Whether `rel` (a driver target data_path) resolves on the datablock of the target at
/// `target_rna`.
fn target_path_resolves(engine: &BlenderEngine, target_rna: &str, rel: &str) -> bool {
    let id_path = format!("{target_rna}.id");
    let full = match rel.starts_with('[') {
        true => format!("{id_path}{rel}"),
        false => format!("{id_path}.{rel}"),
    };
    parse_rna_path(&full).is_ok_and(|segments| {
        engine
            .rna_prop_info_json(&canonical_path(&segments))
            .is_ok()
    })
}

pub(crate) fn suggest_target_path(
    engine: &BlenderEngine,
    target_rna: &str,
    data_path: &str,
) -> Option<String> {
    let id_path = format!("{target_rna}.id");
    let join = |rel: &str| match rel.starts_with('[') {
        true => format!("{id_path}{rel}"),
        false => format!("{id_path}.{rel}"),
    };
    let resolves =
        |segments: &[RnaSeg]| engine.rna_prop_info_json(&canonical_path(segments)).is_ok();
    let base = parse_rna_path(&id_path).ok()?.len();
    if let Ok(decoded) = serde_json::from_str::<String>(data_path)
        && parse_rna_path(&join(&decoded)).is_ok_and(|segments| resolves(&segments))
    {
        return Some(decoded);
    }
    let mut segments = parse_rna_path(&join(data_path)).ok()?;
    let failing = (base..segments.len()).find(|&end| !resolves(&segments[..=end]))?;
    let resolved = canonical_path(&segments[..failing]);
    let children: Value = engine
        .inspect_op_json("rna_children", &json!({"path": resolved}).to_string())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())?;
    let available = children["available"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let (typed, mut candidates): (String, Vec<String>) = match &segments[failing] {
        RnaSeg::Attr(name) => (
            name.clone(),
            available
                .filter(|item| !item.starts_with('['))
                .map(str::to_string)
                .collect(),
        ),
        RnaSeg::Key(key) => (
            key.clone(),
            available
                .filter_map(
                    |item| match parse_rna_path(&format!("x{item}")).ok()?.pop() {
                        Some(RnaSeg::Key(k)) => Some(k),
                        _ => None,
                    },
                )
                .collect(),
        ),
        RnaSeg::Index(_) => return None,
    };
    // Custom properties are IDProperties, not RNA: listed for objects only.
    if matches!(segments[failing], RnaSeg::Key(_))
        && children["rna_type"] == "Object"
        && let Some(name) = engine
            .rna_get_json(&resolved)
            .ok()
            .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
        && let Some(Value::Object(props)) = engine
            .custom_props_op_json("inspect", &name, "{}")
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
    {
        candidates.extend(props.keys().cloned());
    }
    let lowered = typed.to_lowercase();
    let limit = (typed.chars().count() / 3).max(1);
    let best = candidates
        .into_iter()
        .map(|candidate| {
            (
                ba_spec::edit_distance(&lowered, &candidate.to_lowercase()),
                candidate,
            )
        })
        .filter(|(distance, _)| *distance <= limit)
        .min_by_key(|(distance, _)| *distance)?
        .1;
    segments[failing] = match &segments[failing] {
        RnaSeg::Attr(_) => RnaSeg::Attr(best),
        _ => RnaSeg::Key(best),
    };
    resolves(&segments).then(|| canonical_path(&segments[base..]))
}

fn set_value(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let path = params.get("path").and_then(Value::as_str).unwrap_or("");
    let segments = parse_rna_path(path)?;
    if params.get("value").is_none() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("rna.set '{}' requires a value", path),
        )
        .with_hint("Pass value explicitly, including null for pointer clearing."));
    }
    let rna = canonical_path(&segments);
    let value = params.get("value").cloned().unwrap_or(Value::Null);

    let info = fetch_info(ctx, &segments)?;
    if info.get("ok").and_then(Value::as_bool) != Some(true) {
        // Custom properties are created on first assignment; the shim resolves every
        // segment except the final key, so a missing object still fails cleanly.
        if matches!(segments.last(), Some(RnaSeg::Key(_))) {
            let (previous, new_value, shim_type, type_name, changed) =
                shim_set(ctx, path, &segments, &value)?;
            let type_out = shim_type.clone().unwrap_or(type_name);
            return Ok(json!({
                "path": path,
                "previous": previous,
                "value": new_value,
                "type": type_out,
                "rna_type": shim_type,
                "changed": changed,
            }));
        }
        return Err(info_error(ctx, path, &segments, &info));
    }
    if info.get("readonly").and_then(Value::as_bool) == Some(true) {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Property '{}' is read-only", path),
        )
        .with_hint("Pick a writable property; rna.get reports readonly=true for protected fields.")
        .with_details(
            json!({"path": path, "rna_type": info.get("rna_type").cloned().unwrap_or(Value::Null)}),
        ));
    }
    let rna_type = info
        .get("rna_type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let array_length = info
        .get("array_length")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let previous = ctx
        .engine
        .rna_get_json(&rna)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| info.get("value").cloned().unwrap_or(Value::Null));

    if rna_type.as_deref() == Some("STRING")
        && array_length == 0
        && (value.is_array() || value.is_object())
    {
        let suggested = string_suggestion(ctx.engine, &segments, &value);
        return Err(type_mismatch_suggesting(
            path,
            "STRING",
            &value,
            Some(json!(suggested)),
        ));
    }
    let coerced = coerce_value(path, rna_type.as_deref(), &value);
    let finish = |mut out: Value| {
        if let Some((_, warning)) = &coerced {
            out["warnings"] = json!([warning]);
        }
        out
    };
    let value = coerced.as_ref().map_or(value.clone(), |(v, _)| v.clone());

    let mode = choose_mode(path, rna_type.as_deref(), array_length, &value)?;
    match mode {
        SetMode::F64 => {
            let number = value.as_f64().unwrap_or(0.0);
            ctx.engine
                .rna_set_f64(&rna, number)
                .map_err(|e| rna_set_error(path, e))?;
        }
        SetMode::I32 => {
            let number = value
                .as_i64()
                .or_else(|| value.as_f64().map(|f| f as i64))
                .unwrap_or(0);
            if number < i32::MIN as i64 || number > i32::MAX as i64 {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!(
                        "Value {} is outside the 32-bit integer range for '{}'",
                        number, path
                    ),
                ));
            }
            ctx.engine
                .rna_set_i32(&rna, number as i32)
                .map_err(|e| rna_set_error(path, e))?;
        }
        SetMode::Bool => {
            ctx.engine
                .rna_set_bool(&rna, value.as_bool().unwrap_or(false))
                .map_err(|e| rna_set_error(path, e))?;
        }
        SetMode::Str => {
            ctx.engine
                .rna_set_str(&rna, value.as_str().unwrap_or(""))
                .map_err(|e| rna_set_error(path, e))?;
        }
        SetMode::F32Array => {
            let floats: Vec<f32> = value
                .as_array()
                .map(|array| {
                    array
                        .iter()
                        .map(|item| item.as_f64().unwrap_or(0.0) as f32)
                        .collect()
                })
                .unwrap_or_default();
            ctx.engine
                .rna_set_f32_array(&rna, &floats)
                .map_err(|e| rna_set_error(path, e))?;
        }
        SetMode::Shim => {
            let (_, new_value, shim_type, type_name, changed) =
                shim_set(ctx, path, &segments, &value)?;
            // The shim's set reply carries no type for pointers: report the property's as
            // rna.get does (POINTER, plus the struct it points to).
            let shim_type = shim_type.or(rna_type);
            let type_out = shim_type.clone().unwrap_or(type_name);
            let mut out = json!({
                "path": path,
                "previous": previous,
                "value": new_value,
                "type": type_out,
                "rna_type": shim_type,
                "changed": changed,
            });
            if let Some(fixed_type) = info.get("fixed_type").filter(|t| !t.is_null()) {
                out["fixed_type"] = fixed_type.clone();
            }
            return Ok(finish(out));
        }
    }

    let new_value = ctx
        .engine
        .rna_get_json(&rna)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| value.clone());
    let type_name = rna_type
        .clone()
        .unwrap_or_else(|| infer_type(&new_value).to_string());
    let changed = previous != new_value;
    Ok(finish(json!({
        "path": path,
        "previous": previous,
        "value": new_value,
        "type": type_name,
        "rna_type": rna_type,
        "changed": changed,
    })))
}

/// The text to suggest for a JSON array or object sent to a STRING property. On a driver
/// target's data_path the candidate that resolves on the target wins (the text ["lift"] for a
/// custom property, or the nearest resolving path); otherwise a one-element string array's
/// string, else the value's JSON text.
fn string_suggestion(engine: &BlenderEngine, segments: &[RnaSeg], value: &Value) -> String {
    let text = value.to_string();
    let single = value
        .as_array()
        .filter(|items| items.len() == 1)
        .and_then(|items| items[0].as_str())
        .map(str::to_string);
    let n = segments.len();
    if n >= 3
        && matches!(&segments[n - 1], RnaSeg::Attr(a) if a == "data_path")
        && matches!(&segments[n - 3], RnaSeg::Attr(a) if a == "targets")
    {
        let target_rna = canonical_path(&segments[..n - 1]);
        let candidates: Vec<&String> = std::iter::once(&text).chain(single.as_ref()).collect();
        if let Some(found) = candidates
            .iter()
            .find(|c| target_path_resolves(engine, &target_rna, c))
        {
            return found.to_string();
        }
        if let Some(found) = candidates
            .iter()
            .find_map(|c| suggest_target_path(engine, &target_rna, c))
        {
            return found;
        }
    }
    single.unwrap_or(text)
}

/// Numeric strings for INT/FLOAT properties and "true"/"false" for BOOLEAN ones (vector items
/// too) read as the JSON number or boolean they spell, with the warning to return. None when
/// the value is not such a string.
fn coerce_value(path: &str, rna_type: Option<&str>, value: &Value) -> Option<(Value, String)> {
    let rna_type = rna_type?;
    let scalar = |item: &Value| -> Option<Value> {
        let text = item.as_str()?.trim();
        let float = || text.parse::<f64>().ok().filter(|f| f.is_finite());
        match rna_type {
            "INT" => text.parse::<i64>().ok().map(Value::from).or_else(|| {
                float()
                    .filter(|f| f.fract() == 0.0)
                    .map(|f| Value::from(f as i64))
            }),
            "FLOAT" => text
                .parse::<i64>()
                .ok()
                .map(Value::from)
                .or_else(|| float().map(Value::from)),
            "BOOLEAN" => match text.to_ascii_lowercase().as_str() {
                "true" => Some(Value::Bool(true)),
                "false" => Some(Value::Bool(false)),
                _ => None,
            },
            _ => None,
        }
    };
    let coerced = match value {
        Value::String(_) => scalar(value)?,
        Value::Array(items) if items.iter().any(Value::is_string) => Value::Array(
            items
                .iter()
                .map(|item| match item.is_string() {
                    true => scalar(item),
                    false => Some(item.clone()),
                })
                .collect::<Option<_>>()?,
        ),
        _ => return None,
    };
    let wanted = match rna_type {
        "BOOLEAN" => "booleans",
        _ => "numbers",
    };
    let warning = format!(
        "'{path}' is {} {rna_type} property: the string value {value} was read as {coerced}. Send \
         JSON {wanted} unquoted.",
        if rna_type == "INT" { "an" } else { "a" }
    );
    Some((coerced, warning))
}

fn rna_set_error(path: &str, error: blender_sys::ShimError) -> CommandError {
    let mut mapped = map_shim_err(error);
    mapped.message = format!("rna.set '{}': {}", path, mapped.message);
    mapped.with_hint(
        "Call rna.get to inspect the property's RNA type, enum values and readonly flag.",
    )
}

/// Operators that render or bake through a render engine; ops.call takes a GPU slot for them.
fn renders_on_gpu(op: &str) -> bool {
    matches!(
        op,
        "render.render" | "render.opengl" | "object.bake" | "object.bake_image"
    )
}

pub fn handle_ops_call(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let op = params
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let (category, name) = op.split_once('.').unwrap_or(("", ""));
    let valid_ident = |text: &str| {
        !text.is_empty()
            && text.bytes().next().is_some_and(is_ident_start)
            && text.bytes().all(is_ident_continue)
    };
    if !valid_ident(category) || !valid_ident(name) {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!(
                "Operator must be a 'category.name' identifier, got '{}'",
                op
            ),
        )
        .with_hint(
            "Example: mesh.primitive_cube_add. Use schema.search category=operator to find ids.",
        ));
    }
    let args = match params.get("args") {
        None | Some(Value::Null) => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "args must be a JSON object",
            )
            .with_hint("Operator kwargs go in args, e.g. {\"size\": 2.0}."));
        }
    };
    let override_value = match params.get("context_override") {
        None | Some(Value::Null) => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "context_override must be a JSON object",
            )
            .with_hint("Supported keys: active_object, selected_objects, mode."));
        }
    };
    let has_override = override_value
        .as_object()
        .is_some_and(|object| !object.is_empty());

    let preflight = ctx.engine.op_poll(op).map_err(|e| {
        let mut mapped = map_shim_err(e);
        mapped.message = format!("Operator '{}': {}", op, mapped.message);
        mapped.with_hint("Use schema.search category=operator to find a valid operator id.")
    })?;
    if !preflight && !has_override {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Operator '{}' poll() is false in this headless context", op),
        )
        .with_hint("Prefer a curated command or bpy.data; alternatively supply context_override with active_object/selected_objects/mode.")
        .with_details(json!({"op": op, "context_override": override_value})));
    }

    if renders_on_gpu(op) {
        super::gpu::acquire()?;
    }
    let started = Instant::now();
    let outcome = adapter_missing_primitive(
        ctx.engine,
        json!({"op": "ops_call", "idname": op, "args": args, "context_override": override_value}),
        OPS_TIMEOUT_MS,
    )?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
        let kind = outcome
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("operator_failed");
        let message = outcome
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("operator failed");
        return match kind {
            "object_not_found" => Err(CommandError::new(
                ErrorCode::NotFound,
                format!("Operator '{}': {}", op, message),
            )
            .with_hint("Create/select the object first, or edit through D and C in script.run.")
            .with_details(json!({"op": op, "context_override": params.get("context_override").cloned().unwrap_or(Value::Null)}))),
            "operator_not_found" => Err(CommandError::new(
                ErrorCode::NotFound,
                format!("Operator '{}' not found", op),
            )
            .with_hint("Use schema.search category=operator to find a headless-safe operator.")),
            _ => Err(CommandError::new(
                ErrorCode::BlenderError,
                format!("Operator '{}' failed: {}", op, message),
            )
            .with_hint("Prefer bpy.data APIs or a curated command; operators can depend on UI context.")
            .with_details(json!({
                "op": op,
                "elapsed_ms": (elapsed_ms * 1000.0).round() / 1000.0,
                "traceback": outcome.get("traceback").cloned().unwrap_or(Value::Null),
            }))),
        };
    }
    if outcome.get("polled").and_then(Value::as_bool) != Some(true) {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Operator '{}' poll() is false in this context", op),
        )
        .with_hint("Supply context_override with active_object/selected_objects/mode, or use a curated command.")
        .with_details(json!({
            "op": op,
            "context_override": params.get("context_override").cloned().unwrap_or(Value::Null),
            "poll_error": outcome.get("poll_error").cloned().unwrap_or(Value::Null),
        })));
    }
    Ok(json!({
        "op": op,
        "polled": true,
        "status": outcome.get("status").cloned().unwrap_or_else(|| json!([])),
        "elapsed_ms": (elapsed_ms * 1000.0).round() / 1000.0,
        "active_object": outcome.get("active_object").cloned().unwrap_or(Value::Null),
    }))
}

fn adapter_missing_primitive(
    engine: &BlenderEngine,
    request: Value,
    _timeout_ms: i64,
) -> Result<Value, CommandError> {
    let op = request.get("op").and_then(Value::as_str).unwrap_or("");
    if op == "ops_call" {
        let idname = request.get("idname").and_then(Value::as_str).unwrap_or("");
        let args = request.get("args").cloned().unwrap_or_else(|| json!({}));
        let ov = request
            .get("context_override")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let ov_str = ov.to_string();
        match engine.op_call_json(idname, &args.to_string(), Some(&ov_str)) {
            Ok(raw) => serde_json::from_str(&raw).map_err(|e| {
                CommandError::new(
                    ErrorCode::InternalError,
                    format!("Invalid op_call JSON: {e}"),
                )
            }),
            Err(e) => {
                let kind = if e.code == blender_sys::BA_ERR_NOT_FOUND {
                    if e.message.contains("object") {
                        "object_not_found"
                    } else {
                        "operator_not_found"
                    }
                } else {
                    "operator_failed"
                };
                Ok(json!({"ok": false, "error": kind, "message": e.message}))
            }
        }
    } else {
        Err(CommandError::new(
            ErrorCode::InternalError,
            format!("unknown escape op '{}'", op),
        ))
    }
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("rna.get", handle_get);
    reg.register("rna.set", handle_set);
    reg.register("ops.call", handle_ops_call);
}
