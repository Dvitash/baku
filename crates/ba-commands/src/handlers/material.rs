//! Material shorthand handlers: material.create, material.assign, material.list.
//!
//! The clay-preset values, colour parsing (linear RGBA or sRGB hex), numeric
//! range checks, target pre-validation and all error hints are pure Rust. The
//! generated bpy adapter only performs the Principled-BSDF node edits that need
//! Blender's node API.
//!
//! SHIM_TODO(ba_material_create_json):
//!   int32_t ba_material_create_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_material_probe_json):
//!   int32_t ba_material_probe_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_material_assign_json):
//!   int32_t ba_material_assign_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_material_list_json):
//!   int32_t ba_material_list_json(const char *payload_json, char **out_json);
//! Promoting these into ba_shim.cc removes the Python bridge from this module.

use super::nodegraph::{
    call_node_op, param_array, param_f64, param_i64, required_param_str, validation,
};
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use serde_json::{Map, Value, json};

// Warm, matte clay defaults (linear scene-referred RGBA) from Milestone-1.
const CLAY_BASE_COLOR: [f64; 4] = [0.72, 0.58, 0.48, 1.0];
const CLAY_ROUGHNESS: f64 = 0.65;
const CLAY_SUBSURFACE_WEIGHT: f64 = 0.06;
const CLAY_SUBSURFACE_SCALE: f64 = 0.05;
const CLAY_BUMP_STRENGTH: f64 = 0.18;
const BUMP_STRENGTH_DEFAULT: f64 = 0.2;

fn numbered(params: &Value, key: &str) -> Result<Option<f64>, CommandError> {
    param_f64(params, key)?
        .map(|v| {
            if v.is_finite() {
                Ok(v)
            } else {
                Err(validation(format!("params.{key} must be finite")))
            }
        })
        .transpose()
}

fn ranged(params: &Value, key: &str, min: f64, max: f64) -> Result<Option<f64>, CommandError> {
    let value = numbered(params, key)?;
    if let Some(v) = value
        && (v < min || v > max)
    {
        return Err(validation(format!(
            "params.{key} must be between {min} and {max}, got {v}"
        ))
        .with_hint("Use scene-referred units documented on material.create."));
    }
    Ok(value)
}

fn at_least(params: &Value, key: &str, min: f64) -> Result<Option<f64>, CommandError> {
    let value = numbered(params, key)?;
    if let Some(v) = value
        && v < min
    {
        return Err(
            validation(format!("params.{key} must be >= {min}, got {v}"))
                .with_hint("Negative values are not meaningful for this property."),
        );
    }
    Ok(value)
}

fn srgb_to_linear(channel: f64) -> f64 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

/// Parse a linear RGBA array or an sRGB hex string into linear RGBA (pure Rust).
fn parse_color(value: &Value, field: &str) -> Result<[f64; 4], CommandError> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            let digits = trimmed.strip_prefix('#').unwrap_or("");
            if digits.len() != 6 && digits.len() != 8 {
                return Err(validation(format!(
                    "{field} must be an sRGB hex color like '#ff8800' or '#ff8800ff'"
                ))
                .with_hint("Pass 6 or 8 hex digits, or a numeric RGB/RGBA array.")
                .with_details(json!({"field": field, "value": value})));
            }
            let mut channels = [0.0f64; 4];
            for index in 0..digits.len() / 2 {
                let byte =
                    u8::from_str_radix(&digits[index * 2..index * 2 + 2], 16).map_err(|_| {
                        validation(format!("{field} is not valid hexadecimal: {text:?}"))
                            .with_hint("Use 0-9 and a-f only.")
                            .with_details(json!({"field": field, "value": value}))
                    })?;
                channels[index] = byte as f64 / 255.0;
            }
            let alpha = if digits.len() == 8 { channels[3] } else { 1.0 };
            Ok([
                srgb_to_linear(channels[0]),
                srgb_to_linear(channels[1]),
                srgb_to_linear(channels[2]),
                alpha,
            ])
        }
        Value::Array(items) => {
            if items.len() != 3 && items.len() != 4 {
                return Err(validation(format!(
                    "{field} must have 3 (RGB) or 4 (RGBA) numeric channels"
                ))
                .with_hint("Pass an array such as [0.8, 0.4, 0.2] or [0.8, 0.4, 0.2, 1.0].")
                .with_details(json!({"field": field, "value": value})));
            }
            let mut rgba = [0.0f64; 4];
            for (index, item) in items.iter().enumerate() {
                rgba[index] = item.as_f64().ok_or_else(|| {
                    validation(format!("{field} channels must be numbers"))
                        .with_hint("Pass linear scene-referred floats.")
                        .with_details(json!({"field": field, "value": value}))
                })?;
            }
            if items.len() == 3 {
                rgba[3] = 1.0;
            }
            Ok(rgba)
        }
        _ => Err(validation(format!(
            "{field} must be a numeric RGBA array or an sRGB hex string"
        ))
        .with_hint("Pass [r, g, b] / [r, g, b, a] or '#rrggbb'.")
        .with_details(json!({"field": field, "value": value}))),
    }
}

fn parse_name_array(params: &Value, key: &str) -> Result<Vec<String>, CommandError> {
    let Some(items) = param_array(params, key)? else {
        return Ok(Vec::new());
    };
    let mut names = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let name = item.as_str().unwrap_or("");
        if name.is_empty() {
            return Err(
                validation(format!("params.{key}[{index}] must be a non-empty string"))
                    .with_hint("Use exact object names from scene.inspect."),
            );
        }
        names.push(name.to_string());
    }
    Ok(names)
}

fn insert_opt(map: &mut Map<String, Value>, key: &str, value: Option<f64>) {
    if let Some(v) = value {
        map.insert(key.to_string(), Value::from(v));
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub fn handle_create(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let name = required_param_str(params, "name")?;
    if name.len() > 255 {
        return Err(validation("params.name must be at most 255 bytes")
            .with_hint("Use a shorter material name."));
    }
    let preset = super::nodegraph::param_bool(params, "clay_preset", false)?;

    let base_color = match params.get("base_color") {
        None => None,
        Some(value) => Some(parse_color(value, "base_color")?),
    };
    let emission_color = match params.get("emission_color") {
        None => None,
        Some(value) => Some(parse_color(value, "emission_color")?),
    };

    let roughness = ranged(params, "roughness", 0.0, 1.0)?;
    let metallic = ranged(params, "metallic", 0.0, 1.0)?;
    let ior = ranged(params, "ior", 0.0, 5.0)?;
    let alpha = ranged(params, "alpha", 0.0, 1.0)?;
    let subsurface_weight = ranged(params, "subsurface_weight", 0.0, 1.0)?;
    let subsurface_scale = at_least(params, "subsurface_scale", 0.0)?;
    let coat_weight = ranged(params, "coat_weight", 0.0, 1.0)?;
    let emission_strength = at_least(params, "emission_strength", 0.0)?;
    let bump_strength = ranged(params, "bump_strength", 0.0, 10.0)?;
    let noise_scale = at_least(params, "noise_scale", 0.0)?;
    let noise_detail = ranged(params, "noise_detail", 0.0, 16.0)?;
    let voronoi_scale = at_least(params, "voronoi_scale", 0.0)?;
    if noise_scale == Some(0.0) {
        return Err(validation("params.noise_scale must be greater than 0")
            .with_hint("Noise scale is a frequency; use a positive number."));
    }
    if voronoi_scale == Some(0.0) {
        return Err(validation("params.voronoi_scale must be greater than 0")
            .with_hint("Voronoi scale is a frequency; use a positive number."));
    }
    let assign_to = parse_name_array(params, "assign_to")?;

    let mut ops = Map::new();
    if let Some(color) = base_color {
        ops.insert("base_color".into(), json!(color));
    } else if preset {
        ops.insert("base_color".into(), json!(CLAY_BASE_COLOR));
    }
    let roughness = if preset {
        roughness.or(Some(CLAY_ROUGHNESS))
    } else {
        roughness
    };
    let metallic = if preset {
        metallic.or(Some(0.0))
    } else {
        metallic
    };
    let subsurface_weight = if preset {
        subsurface_weight.or(Some(CLAY_SUBSURFACE_WEIGHT))
    } else {
        subsurface_weight
    };
    let subsurface_scale = if preset {
        subsurface_scale.or(Some(CLAY_SUBSURFACE_SCALE))
    } else {
        subsurface_scale
    };
    let emission_strength = if preset {
        emission_strength.or(Some(0.0))
    } else {
        emission_strength
    };
    insert_opt(&mut ops, "roughness", roughness);
    insert_opt(&mut ops, "metallic", metallic);
    insert_opt(&mut ops, "ior", ior);
    insert_opt(&mut ops, "alpha", alpha);
    insert_opt(&mut ops, "subsurface_weight", subsurface_weight);
    insert_opt(&mut ops, "subsurface_scale", subsurface_scale);
    insert_opt(&mut ops, "coat_weight", coat_weight);
    if let Some(color) = emission_color {
        ops.insert("emission_color".into(), json!(color));
    }
    insert_opt(&mut ops, "emission_strength", emission_strength);

    let texture_requested = params.get("noise_scale").is_some()
        || params.get("noise_detail").is_some()
        || params.get("voronoi_scale").is_some();
    let strength = if let Some(v) = bump_strength {
        Some(v)
    } else if preset {
        Some(CLAY_BUMP_STRENGTH)
    } else if texture_requested {
        Some(BUMP_STRENGTH_DEFAULT)
    } else {
        None
    };
    let bump = match strength {
        None => Value::Null,
        Some(v) if v <= 0.0 => json!({"enabled": false}),
        Some(v) => {
            let source = if voronoi_scale.is_some() {
                "voronoi"
            } else if noise_scale.is_some() || noise_detail.is_some() {
                "noise"
            } else {
                "auto"
            };
            json!({
                "enabled": true,
                "source": source,
                "strength": v,
                "scale": voronoi_scale.or(noise_scale),
                "detail": noise_detail,
                "preset": preset,
            })
        }
    };

    let payload = json!({
        "name": name,
        "clay_preset": preset,
        "ops": ops,
        "bump": bump,
        "assign_to": assign_to,
    });
    call_node_op(ctx.engine, "material_create", &payload)
}

pub fn handle_assign(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let material = required_param_str(params, "material")?;
    let object = required_param_str(params, "object")?;
    let slot_index = param_i64(params, "slot_index")?.unwrap_or(0);
    if !(0..=127).contains(&slot_index) {
        return Err(validation("params.slot_index must be between 0 and 127")
            .with_hint("Material slots are indexed from 0."));
    }
    let face_indices: Option<Vec<i64>> = match param_array(params, "face_indices")? {
        None => None,
        Some(items) => {
            if items.is_empty() {
                return Err(
                    validation("params.face_indices must not be empty").with_hint(
                        "Omit face_indices to assign the whole object, or list polygon indices.",
                    ),
                );
            }
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let value = item.as_i64().ok_or_else(|| {
                    validation(format!("params.face_indices[{index}] must be an integer"))
                        .with_hint("Polygon indices are non-negative integers.")
                })?;
                if value < 0 {
                    return Err(
                        validation(format!("params.face_indices[{index}] must be >= 0"))
                            .with_hint("Polygon indices are non-negative integers."),
                    );
                }
                out.push(value);
            }
            Some(out)
        }
    };

    let payload = json!({
        "material": material,
        "object": object,
        "slot_index": slot_index,
        "face_indices": face_indices,
    });
    call_node_op(ctx.engine, "material_assign", &payload).map_err(|err| {
        // Wrong object type: the generic node-graph hint does not apply here.
        if err.code == ErrorCode::InvalidState
            && err.details.as_ref().is_some_and(|d| d.get("type").is_some())
        {
            let hint = if face_indices.is_some() {
                "face_indices only works on MESH objects; omit it to assign the whole object."
            } else {
                "Material slots exist only on MESH, CURVE, SURFACE, FONT (text), META, CURVES,                  POINTCLOUD, VOLUME and grease pencil objects; pick one of those (scene.inspect                  lists object types)."
            };
            err.with_hint(hint)
        } else {
            err
        }
    })
}

pub fn handle_list(ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    call_node_op(ctx.engine, "material_list", &json!({}))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("material.create", handle_create);
    reg.register("material.assign", handle_assign);
    reg.register("material.list", handle_list);
}
