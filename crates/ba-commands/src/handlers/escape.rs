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

use crate::handlers::python::shim_value;
use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::{BA_ERR_NOT_FOUND, BlenderEngine};
use serde_json::{Value, json};
use std::time::Instant;

const MAX_PATH: usize = 2048;
const RNA_TIMEOUT_MS: i64 = 60_000;
const OPS_TIMEOUT_MS: i64 = 3_600_000;

#[derive(Debug, Clone)]
enum RnaSeg {
    Attr(String),
    Index(i64),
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

fn fetch_info(
    ctx: &CommandContext<'_>,
    path: &str,
    segments: &[RnaSeg],
) -> Result<Value, CommandError> {
    adapter_missing_primitive(
        ctx.engine,
        json!({"op": "rna_info", "tokens": tokens_json(segments)}),
        RNA_TIMEOUT_MS,
    )
    .map_err(|e| e.with_details(json!({"path": path})))
}

fn info_error(path: &str, info: &Value) -> CommandError {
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
    let mut error =
        CommandError::new(code, format!("{} (path '{}')", message, path)).with_details(json!({
            "path": path,
            "segment": info.get("segment").cloned().unwrap_or(Value::Null),
            "available": info.get("available").cloned().unwrap_or_else(|| json!([])),
        }));
    error = if matches!(code, ErrorCode::NotFound) {
        error.with_hint("Run schema.search to find the exact identifier, or rna.get the parent path to list available properties.")
    } else {
        error.with_hint(
            "Read the property first with rna.get to inspect its type and readonly flag.",
        )
    };
    error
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
        for key in ["enum", "min", "max"] {
            if let Some(field) = info.get(key) {
                if !field.is_null() {
                    out[key] = field.clone();
                }
            }
        }
    }
    out
}

pub fn handle_get(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let path = params.get("path").and_then(Value::as_str).unwrap_or("");
    let segments = parse_rna_path(path)?;
    match ctx.engine.rna_get_json(path) {
        Ok(raw) => {
            let value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
            let info = fetch_info(ctx, path, &segments).ok();
            Ok(shaped_result(path, value, info.as_ref()))
        }
        Err(error) if error.code == BA_ERR_NOT_FOUND => {
            let info = fetch_info(ctx, path, &segments)?;
            if info.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(shaped_result(
                    path,
                    info.get("value").cloned().unwrap_or(Value::Null),
                    Some(&info),
                ))
            } else {
                Err(info_error(path, &info))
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
            Some(other) => Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("'{}' is {} and does not accept a boolean", path, other),
            )
            .with_hint("Call rna.get to inspect the current value and RNA type.")),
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
            Some(other) => Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("'{}' is {} and does not accept a number", path, other),
            )),
        };
    }
    if value.is_string() {
        return match rna_type {
            Some("STRING") | Some("ENUM") => Ok(SetMode::Str),
            Some("POINTER") | None => Ok(SetMode::Shim),
            Some(other) => Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("'{}' is {} and does not accept a string", path, other),
            )
            .with_hint("For pointer properties pass the target data-block name; use rna.get to check fixed_type.")),
        };
    }
    Err(CommandError::new(
        ErrorCode::ValidationError,
        format!("Unsupported value type for '{}'", path),
    ))
}

fn shim_set(
    ctx: &mut CommandContext<'_>,
    path: &str,
    segments: &[RnaSeg],
    value: &Value,
) -> Result<(Value, Value, Option<String>, String, bool), CommandError> {
    let result = adapter_missing_primitive(
        ctx.engine,
        json!({"op": "rna_set", "tokens": tokens_json(segments), "value": value}),
        RNA_TIMEOUT_MS,
    )?;
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(info_error(path, &result));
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
    let segments = parse_rna_path(path)?;
    if params.get("value").is_none() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("rna.set '{}' requires a value", path),
        )
        .with_hint("Pass value explicitly, including null for pointer clearing."));
    }
    let value = params.get("value").cloned().unwrap_or(Value::Null);

    let info = fetch_info(ctx, path, &segments)?;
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
        return Err(info_error(path, &info));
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
        .rna_get_json(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| info.get("value").cloned().unwrap_or(Value::Null));

    let mode = choose_mode(path, rna_type.as_deref(), array_length, &value)?;
    match mode {
        SetMode::F64 => {
            let number = value.as_f64().unwrap_or(0.0);
            ctx.engine
                .rna_set_f64(path, number)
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
                .rna_set_i32(path, number as i32)
                .map_err(|e| rna_set_error(path, e))?;
        }
        SetMode::Bool => {
            ctx.engine
                .rna_set_bool(path, value.as_bool().unwrap_or(false))
                .map_err(|e| rna_set_error(path, e))?;
        }
        SetMode::Str => {
            ctx.engine
                .rna_set_str(path, value.as_str().unwrap_or(""))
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
                .rna_set_f32_array(path, &floats)
                .map_err(|e| rna_set_error(path, e))?;
        }
        SetMode::Shim => {
            let (_, new_value, shim_type, type_name, changed) =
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
    }

    let new_value = ctx
        .engine
        .rna_get_json(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| value.clone());
    let type_name = rna_type
        .clone()
        .unwrap_or_else(|| infer_type(&new_value).to_string());
    let changed = previous != new_value;
    Ok(json!({
        "path": path,
        "previous": previous,
        "value": new_value,
        "type": type_name,
        "rna_type": rna_type,
        "changed": changed,
    }))
}

fn rna_set_error(path: &str, error: blender_sys::ShimError) -> CommandError {
    let mut mapped = map_shim_err(error);
    mapped.message = format!("rna.set '{}': {}", path, mapped.message);
    mapped.with_hint(
        "Call rna.get to inspect the property's RNA type, enum values and readonly flag.",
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
            .with_hint("Create/select the object first, or use bpy.data APIs via python.exec.")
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
                "ms": (elapsed_ms * 1000.0).round() / 1000.0,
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
        "ms": (elapsed_ms * 1000.0).round() / 1000.0,
        "active_object": outcome.get("active_object").cloned().unwrap_or(Value::Null),
    }))
}

// SHIM_TODO(ba_rna_info_json: int32_t ba_rna_info_json(const char *path, char **out_json))
// SHIM_TODO(ba_rna_set_any_json: int32_t ba_rna_set_any_json(const char *path, const char *value_json, char **out_json))
// SHIM_TODO(ba_ops_call: int32_t ba_ops_call(const char *idname, const char *args_json, const char *override_json, char **out_json))
// TEMP_PY_ADAPTER
fn adapter_missing_primitive(
    engine: &BlenderEngine,
    request: Value,
    timeout_ms: i64,
) -> Result<Value, CommandError> {
    let op = request.get("op").and_then(Value::as_str).unwrap_or("");
    let code = match op {
        "rna_info" => RNA_INFO_SHIM,
        "rna_set" => RNA_SET_SHIM,
        "ops_call" => OPS_SHIM,
        _ => {
            return Err(CommandError::new(
                ErrorCode::InternalError,
                format!("unknown escape adapter request '{}'", op),
            ));
        }
    };
    shim_value(
        engine,
        code,
        request,
        "<escape.adapter>",
        "escape-hatch adapter",
        timeout_ms,
    )
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("rna.get", handle_get);
    reg.register("rna.set", handle_set);
    reg.register("ops.call", handle_ops_call);
}

const RNA_INFO_SHIM: &str = r#"import bpy

_tokens = params['tokens']

def _ba_names(obj):
    try:
        rna = getattr(obj, 'bl_rna', None)
        if rna is not None:
            return sorted(prop.identifier for prop in rna.properties)[:40]
        keys = getattr(obj, 'keys', None)
        if callable(keys):
            return sorted(str(key) for key in keys())[:40]
    except Exception:
        pass
    return []

def _ba_json_value(value):
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value
    if isinstance(value, (list, tuple)):
        return [_ba_json_value(item) for item in value]
    if hasattr(value, '__iter__') and not isinstance(value, (bytes, bytearray)):
        try:
            return [_ba_json_value(item) for item in value]
        except Exception:
            pass
    name = getattr(value, 'name', None)
    if isinstance(name, str):
        return name
    return str(value)

def _ba_resolve(tokens):
    scene = bpy.context.scene
    first = tokens[0][1]
    if first == 'scene':
        current = scene
        rest = tokens[1:]
    elif first == 'data':
        current = bpy.data
        rest = tokens[1:]
    elif hasattr(bpy.data, first):
        current = bpy.data
        rest = tokens
    elif scene is not None and hasattr(scene, first):
        current = scene
        rest = tokens
    else:
        return None, None, {'ok': False, 'error': 'not_found', 'message': "RNA path root '%s' not found on bpy.data or bpy.context.scene" % first, 'segment': first, 'available': _ba_names(bpy.data)}
    prop = None
    for seg in rest:
        try:
            if seg[0] == 'a':
                rna = getattr(current, 'bl_rna', None)
                prop = rna.properties.get(seg[1]) if rna is not None else None
                current = getattr(current, seg[1])
            else:
                prop = None
                current = current[seg[1]]
        except Exception as exc:
            return None, None, {'ok': False, 'error': 'not_found', 'message': "Cannot resolve segment '%s': %s: %s" % (str(seg[1]), type(exc).__name__, str(exc)), 'segment': seg[1], 'available': _ba_names(current)}
    return current, prop, None

_value, _prop, _error = _ba_resolve(_tokens)
if _error is not None:
    result = _error
else:
    _info = {
        'ok': True,
        'value': _ba_json_value(_value),
        'type': type(_value).__name__,
        'rna_type': _prop.type if _prop is not None else None,
        'readonly': bool(getattr(_prop, 'is_readonly', False)) if _prop is not None else None,
        'array_length': int(getattr(_prop, 'array_length', 0) or 0) if _prop is not None else 0,
    }
    if _prop is not None and _prop.type == 'ENUM':
        try:
            _info['enum'] = [item.identifier for item in _prop.enum_items]
        except Exception:
            _info['enum'] = []
    if _prop is not None and _prop.type in ('INT', 'FLOAT'):
        for _bound, _key in (('hard_min', 'min'), ('hard_max', 'max')):
            try:
                _number = float(getattr(_prop, _bound))
                if _number == _number and _number not in (float('inf'), float('-inf')):
                    _info[_key] = _number
            except Exception:
                pass
    if _prop is not None and _prop.type in ('POINTER', 'COLLECTION') and getattr(_prop, 'fixed_type', None) is not None:
        _info['fixed_type'] = _prop.fixed_type.identifier
    result = _info
"#;

const RNA_SET_SHIM: &str = r#"import bpy

_tokens = params['tokens']
_value = params['value']

def _ba_names(obj):
    try:
        rna = getattr(obj, 'bl_rna', None)
        if rna is not None:
            return sorted(prop.identifier for prop in rna.properties)[:40]
        keys = getattr(obj, 'keys', None)
        if callable(keys):
            return sorted(str(key) for key in keys())[:40]
    except Exception:
        pass
    return []

def _ba_json_value(value):
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value
    if isinstance(value, (list, tuple)):
        return [_ba_json_value(item) for item in value]
    if hasattr(value, '__iter__') and not isinstance(value, (bytes, bytearray)):
        try:
            return [_ba_json_value(item) for item in value]
        except Exception:
            pass
    name = getattr(value, 'name', None)
    if isinstance(name, str):
        return name
    return str(value)

_BA_COLLECTIONS = {'Action': 'actions', 'Armature': 'armatures', 'Camera': 'cameras', 'Collection': 'collections', 'Curve': 'curves', 'Image': 'images', 'Lattice': 'lattices', 'Light': 'lights', 'LightProbe': 'lightprobes', 'Material': 'materials', 'Mesh': 'meshes', 'NodeTree': 'node_groups', 'Object': 'objects', 'Scene': 'scenes', 'Sound': 'sounds', 'Speaker': 'speakers', 'Text': 'texts', 'Texture': 'textures', 'World': 'worlds'}

def _ba_find_datablock(name, type_name):
    collection = getattr(bpy.data, _BA_COLLECTIONS.get(type_name or ''), None)
    if collection is not None:
        item = collection.get(name)
        if item is not None:
            return item
    fallback = None
    rna = getattr(bpy.data, 'bl_rna', None)
    if rna is None:
        return fallback
    for prop in rna.properties:
        if prop.type != 'COLLECTION':
            continue
        try:
            collection = getattr(bpy.data, prop.identifier)
            item = collection.get(name)
        except Exception:
            continue
        if item is None:
            continue
        if type_name is None or type(item).__name__ == type_name:
            return item
        if fallback is None:
            fallback = item
    return fallback

def _ba_resolve(tokens):
    scene = bpy.context.scene
    first = tokens[0][1]
    if first == 'scene':
        current = scene
        rest = tokens[1:]
    elif first == 'data':
        current = bpy.data
        rest = tokens[1:]
    elif hasattr(bpy.data, first):
        current = bpy.data
        rest = tokens
    elif scene is not None and hasattr(scene, first):
        current = scene
        rest = tokens
    else:
        return None, None, {'ok': False, 'error': 'not_found', 'message': "RNA path root '%s' not found" % first, 'segment': first, 'available': _ba_names(bpy.data)}
    for seg in rest[:-1]:
        try:
            if seg[0] == 'a':
                current = getattr(current, seg[1])
            else:
                current = current[seg[1]]
        except Exception as exc:
            return None, None, {'ok': False, 'error': 'not_found', 'message': "Cannot resolve segment '%s': %s: %s" % (str(seg[1]), type(exc).__name__, str(exc)), 'segment': seg[1], 'available': _ba_names(current)}
    return current, rest[-1], None

_parent, _leaf, _error = _ba_resolve(_tokens)
if _error is not None:
    result = _error
elif _leaf[0] == 'a':
    _name = _leaf[1]
    _rna = getattr(_parent, 'bl_rna', None)
    _prop = _rna.properties.get(_name) if _rna is not None else None
    if _prop is not None and bool(getattr(_prop, 'is_readonly', False)):
        result = {'ok': False, 'error': 'readonly', 'message': "Property '%s' is read-only" % _name}
    else:
        try:
            _previous = getattr(_parent, _name)
        except Exception:
            _previous = None
        _value_to_set = _value
        _pointer_error = None
        if _prop is not None and _prop.type == 'POINTER' and isinstance(_value, str):
            _fixed = getattr(_prop, 'fixed_type', None)
            _target = _ba_find_datablock(_value, _fixed.identifier if _fixed is not None else None)
            if _target is None:
                _pointer_error = "Target data-block '%s' not found for pointer '%s'" % (_value, _name)
            else:
                _value_to_set = _target
        if _pointer_error is not None:
            result = {'ok': False, 'error': 'not_found', 'message': _pointer_error}
        else:
            try:
                setattr(_parent, _name, _value_to_set)
                _new = getattr(_parent, _name)
                result = {'ok': True, 'previous': _ba_json_value(_previous), 'value': _ba_json_value(_new), 'type': type(_new).__name__, 'rna_type': _prop.type if _prop is not None else None, 'changed': _ba_json_value(_previous) != _ba_json_value(_new)}
            except Exception as exc:
                result = {'ok': False, 'error': 'invalid', 'message': "Could not set '%s': %s: %s" % (_name, type(exc).__name__, str(exc))}
else:
    _key = _leaf[1]
    try:
        _previous = _parent[_key]
        _existed = True
    except Exception:
        _previous = None
        _existed = False
    try:
        _parent[_key] = _value
        _new = _parent[_key]
        result = {'ok': True, 'previous': _ba_json_value(_previous), 'value': _ba_json_value(_new), 'type': type(_new).__name__, 'rna_type': None, 'changed': (not _existed) or _ba_json_value(_previous) != _ba_json_value(_new)}
    except Exception as exc:
        result = {'ok': False, 'error': 'invalid', 'message': "Could not set key '%s': %s: %s" % (str(_key), type(exc).__name__, str(exc))}
"#;

const OPS_SHIM: &str = r#"import bpy, contextlib, traceback

_op = params['idname']
_args = params.get('args') or {}
_override = params.get('context_override') or {}

def _ba_resolve_override(override):
    kwargs = {}
    active_name = override.get('active_object')
    if active_name is not None:
        active = bpy.data.objects.get(active_name)
        if active is None:
            return None, ('object_not_found', "active_object '%s' not found" % active_name, active_name)
        kwargs['active_object'] = active
        kwargs['object'] = active
    selected = []
    for name in (override.get('selected_objects') or []):
        obj = bpy.data.objects.get(name)
        if obj is None:
            return None, ('object_not_found', "selected object '%s' not found" % name, name)
        selected.append(obj)
    if selected:
        kwargs['selected_objects'] = selected
        kwargs['selected_editable_objects'] = selected
    if override.get('mode') is not None:
        kwargs['mode'] = str(override['mode'])
    return kwargs, None

if '.' not in _op:
    result = {'ok': False, 'error': 'invalid_op', 'message': "Operator must be 'category.name'"}
else:
    category_name, operator_name = _op.rsplit('.', 1)
    category = getattr(bpy.ops, category_name, None)
    operator = getattr(category, operator_name, None) if category is not None else None
    if operator is None:
        result = {'ok': False, 'error': 'operator_not_found', 'message': "Operator '%s' not found" % _op}
    else:
        kwargs, error = _ba_resolve_override(_override)
        if error is not None:
            result = {'ok': False, 'error': error[0], 'message': error[1], 'object': error[2]}
        else:
            manager = bpy.context.temp_override(**kwargs) if kwargs else contextlib.nullcontext()
            with manager:
                poll_error = None
                try:
                    polled = bool(operator.poll())
                except Exception as exc:
                    polled = False
                    poll_error = (type(exc).__name__ + ': ' + str(exc))[:500]
                active = bpy.context.active_object
                active_name = active.name if active is not None else None
                if not polled:
                    result = {'ok': True, 'polled': False, 'poll_error': poll_error, 'status': [], 'active_object': active_name}
                else:
                    try:
                        status = operator(**_args)
                        result = {'ok': True, 'polled': True, 'poll_error': None, 'status': sorted(str(item) for item in (status or [])), 'active_object': active_name}
                    except Exception as exc:
                        result = {'ok': False, 'error': 'operator_failed', 'message': (type(exc).__name__ + ': ' + str(exc))[:500], 'traceback': traceback.format_exc()[-2000:]}
"#;
