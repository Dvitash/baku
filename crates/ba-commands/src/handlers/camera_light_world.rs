//! Camera, light and World handlers: `camera.configure`, `light.configure`,
//! `world.configure`.
//!
//! Camera/light objects are created with the direct C ABI (`ba_object_create`),
//! transformed with `ba_object_transform`, and configured through `ba_rna_*`
//! property paths (including `ba_rna_set_f32_array` for vectors and colors).
//! The `look_at` rotation is computed entirely in Rust: build Blender's
//! `-Z`-track / `Y`-up basis, extract the XYZ Euler, then apply it as a plain
//! object rotation.
//!
//! Blender has no C primitive for creating a World node tree, enumerating its
//! HDRI nodes, or loading images, so those steps are isolated in
//! `handlers::modifier::shim` behind `// SHIM_TODO` signatures (currently
//! `// TEMP_PY_ADAPTER`).

use crate::handlers::modifier::shim::{self, number_f64, round5};
use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};

const CAMERA_TYPES: [&str; 2] = ["PERSP", "ORTHO"];
const LIGHT_TYPES: [&str; 4] = ["POINT", "SUN", "SPOT", "AREA"];
const LIGHT_SHAPES: [&str; 4] = ["SQUARE", "RECTANGLE", "DISK", "ELLIPSE"];
const DOF_KEYS: [&str; 4] = [
    "enabled",
    "focus_distance",
    "focus_object",
    "aperture_fstop",
];

const AREA_KEYS: [&str; 3] = ["size", "size_y", "shape"];
const SPOT_KEYS: [&str; 2] = ["spot_size_degrees", "spot_blend"];
const SUN_KEYS: [&str; 1] = ["angle_degrees"];

fn vec3_param(params: &Value, key: &str) -> Result<Option<[f64; 3]>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            if items.len() != 3 {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("'{key}' must contain exactly three numbers"),
                )
                .with_hint("Pass world-space [x, y, z] in metres.")
                .with_details(json!({key: items.len()})));
            }
            let mut out = [0.0; 3];
            for (slot, item) in out.iter_mut().zip(items) {
                *slot = number_f64(item).ok_or_else(|| {
                    CommandError::new(
                        ErrorCode::ValidationError,
                        format!("'{key}' must be an array of three numbers"),
                    )
                    .with_hint("Pass world-space [x, y, z] in metres.")
                    .with_details(json!({key: item}))
                })?;
            }
            Ok(Some(out))
        }
        Some(other) => Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("'{key}' must be an array of three numbers"),
        )
        .with_hint("Pass world-space [x, y, z] in metres.")
        .with_details(json!({key: other}))),
    }
}

fn vec3_json(values: &[f64]) -> Value {
    let mut out = [0.0; 3];
    for (slot, value) in out.iter_mut().zip(values) {
        *slot = round5(*value);
    }
    json!(out)
}

fn degrees3_json(values: &[f64]) -> Value {
    let mut out = [0.0; 3];
    for (slot, value) in out.iter_mut().zip(values) {
        *slot = round5(value.to_degrees());
    }
    json!(out)
}

fn number_param(params: &Value, key: &str) -> Result<Option<f64>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(other) => Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("'{key}' must be a number"),
        )
        .with_hint("Pass a plain JSON number.")
        .with_details(json!({key: other}))),
    }
}

fn positive_param(params: &Value, key: &str) -> Result<Option<f64>, CommandError> {
    match number_param(params, key)? {
        None => Ok(None),
        Some(value) if value > 0.0 => Ok(Some(value)),
        Some(value) => Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("'{key}' must be greater than 0, got {value}"),
        )
        .with_hint("Values are in scene units (metres) or millimetres for lens/sensor.")
        .with_details(json!({key: value}))),
    }
}

fn non_negative_param(params: &Value, key: &str) -> Result<Option<f64>, CommandError> {
    match number_param(params, key)? {
        None => Ok(None),
        Some(value) if value >= 0.0 => Ok(Some(value)),
        Some(value) => Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("'{key}' must not be negative, got {value}"),
        )
        .with_hint("Use 0 or a positive value.")
        .with_details(json!({key: value}))),
    }
}

fn color_param(params: &Value) -> Result<Option<[f64; 3]>, CommandError> {
    match params.get("color") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) if (3..=4).contains(&items.len()) => {
            let mut out = [0.0; 3];
            for (slot, item) in out.iter_mut().zip(items.iter().take(3)) {
                let value = number_f64(item).ok_or_else(|| {
                    CommandError::new(
                        ErrorCode::ValidationError,
                        "'color' must be an array of numbers",
                    )
                    .with_hint(
                        "Pass RGB (or RGBA) values >= 0; values above 1 are allowed for HDR.",
                    )
                    .with_details(json!({"color": items}))
                })?;
                if value < 0.0 {
                    return Err(CommandError::new(
                        ErrorCode::ValidationError,
                        "'color' components must not be negative",
                    )
                    .with_hint("Use RGB (or RGBA) values >= 0.")
                    .with_details(json!({"color": items})));
                }
                *slot = value;
            }
            Ok(Some(out))
        }
        Some(other) => Err(CommandError::new(
            ErrorCode::ValidationError,
            "'color' must be an array of three or four numbers",
        )
        .with_hint("Pass RGB (or RGBA) values >= 0.")
        .with_details(json!({"color": other}))),
    }
}

fn look_at_euler(location: [f64; 3], target: [f64; 3]) -> Result<[f32; 3], CommandError> {
    let d = [
        target[0] - location[0],
        target[1] - location[1],
        target[2] - location[2],
    ];
    let length = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if length < 1e-9 {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "look_at must differ from the object location",
        )
        .with_hint("Move the look_at point away from the object's location.")
        .with_details(json!({"location": location, "look_at": target})));
    }
    // Blender aims the local -Z axis at the target with local +Y as up.
    let forward = [d[0] / length, d[1] / length, d[2] / length];
    let back = [-forward[0], -forward[1], -forward[2]];
    let world_up = [0.0, 0.0, 1.0];
    let mut right = [
        world_up[1] * back[2] - world_up[2] * back[1],
        world_up[2] * back[0] - world_up[0] * back[2],
        world_up[0] * back[1] - world_up[1] * back[0],
    ];
    let right_len = (right[0] * right[0] + right[1] * right[1] + right[2] * right[2]).sqrt();
    let (right, up) = if right_len < 1e-6 {
        // Looking (almost) straight up or down: use Blender's parallel-transport
        // fallback basis so the result is deterministic instead of degenerate.
        if back[2] > 0.0 {
            ([-1.0, 0.0, 0.0], [0.0, 1.0, 0.0])
        } else {
            ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0])
        }
    } else {
        for value in right.iter_mut() {
            *value /= right_len;
        }
        let up = [
            back[1] * right[2] - back[2] * right[1],
            back[2] * right[0] - back[0] * right[2],
            back[0] * right[1] - back[1] * right[0],
        ];
        (right, up)
    };
    // The rotation matrix columns are (right, up, back); extract Blender's XYZ Euler.
    let cos_y = (right[0] * right[0] + right[1] * right[1]).sqrt();
    let (ex, ey, ez) = if cos_y > 16.0 * f64::EPSILON {
        (
            up[2].atan2(back[2]),
            (-right[2]).atan2(cos_y),
            right[1].atan2(right[0]),
        )
    } else {
        ((-back[1]).atan2(up[1]), (-right[2]).atan2(cos_y), 0.0)
    };
    Ok([ex as f32, ey as f32, ez as f32])
}

fn to_f32(values: [f64; 3]) -> [f32; 3] {
    [values[0] as f32, values[1] as f32, values[2] as f32]
}

fn resolve_camera(
    view: &shim::SceneView,
    params: &Value,
) -> Result<(Option<shim::SceneObject>, String), CommandError> {
    if let Some(name) = params.get("name").and_then(Value::as_str) {
        return match view.get(name) {
            Some(obj) if obj.ty == "CAMERA" => Ok((Some(obj.clone()), name.to_string())),
            Some(obj) => Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("Object '{name}' is a {} object, not a camera", obj.ty),
            )
            .with_hint("Use a camera object name, or omit 'name' to use the active scene camera.")
            .with_details(json!({"object": name, "type": obj.ty}))),
            None => Ok((None, name.to_string())),
        };
    }
    if let Some(camera) = &view.camera {
        if let Some(obj) = view.get(camera) {
            return Ok((Some(obj.clone()), camera.clone()));
        }
    }
    let cameras = view.of_type("CAMERA");
    if cameras.len() == 1 {
        return Ok((Some(cameras[0].clone()), cameras[0].name.clone()));
    }
    Ok((None, "Camera".to_string()))
}

fn resolve_light(
    view: &shim::SceneView,
    params: &Value,
) -> Result<(Option<shim::SceneObject>, String), CommandError> {
    if let Some(name) = params.get("name").and_then(Value::as_str) {
        return match view.get(name) {
            Some(obj) if obj.ty == "LIGHT" => Ok((Some(obj.clone()), name.to_string())),
            Some(obj) => Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("Object '{name}' is a {} object, not a light", obj.ty),
            )
            .with_hint("Use a light object name, or omit 'name' to auto-pick the scene's light.")
            .with_details(json!({"object": name, "type": obj.ty}))),
            None => Ok((None, name.to_string())),
        };
    }
    let lights = view.of_type("LIGHT");
    if lights.len() == 1 {
        return Ok((Some(lights[0].clone()), lights[0].name.clone()));
    }
    match view.get("Light") {
        Some(obj) if obj.ty == "LIGHT" => Ok((Some(obj.clone()), obj.name.clone())),
        _ => Ok((None, "Light".to_string())),
    }
}

fn not_found_camera(name: &str, view: &shim::SceneView) -> CommandError {
    let available: Vec<String> = view
        .of_type("CAMERA")
        .iter()
        .map(|o| o.name.clone())
        .collect();
    CommandError::new(ErrorCode::NotFound, format!("Camera '{name}' not found"))
        .with_hint("Pass create_if_missing: true (the default) or use an existing camera name.")
        .with_details(json!({"name": name, "available": available}))
}

fn not_found_light(name: &str, view: &shim::SceneView) -> CommandError {
    let available: Vec<String> = view
        .of_type("LIGHT")
        .iter()
        .map(|o| o.name.clone())
        .collect();
    CommandError::new(ErrorCode::NotFound, format!("Light '{name}' not found"))
        .with_hint("Pass create_if_missing: true (the default) or use an existing light name.")
        .with_details(json!({"name": name, "available": available}))
}

fn position_object(
    eng: &BlenderEngine,
    name: &str,
    location: Option<[f64; 3]>,
    target: Option<[f64; 3]>,
    final_location: [f64; 3],
    kind: &str,
) -> Result<(), CommandError> {
    if location.is_some() {
        eng.object_transform(name, Some(to_f32(final_location)), None, None, false)
            .map_err(map_shim_err)?;
    }
    if let Some(target) = target {
        let rotation = look_at_euler(final_location, target)?;
        shim::set_str(eng, &shim::object_ref(name).prop("rotation_mode"), "XYZ")
            .map_err(|e| e.with_hint(format!("Could not set the {kind} rotation mode to XYZ.")))?;
        eng.object_transform(name, None, Some(rotation), None, false)
            .map_err(map_shim_err)?;
    }
    Ok(())
}

/// `camera.configure`: create or update a camera, lens, clipping, shift and DOF.
pub fn handle_camera_configure(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::scene_view(eng)?;
    let (existing, requested) = resolve_camera(&view, params)?;
    let create_if_missing = params
        .get("create_if_missing")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if existing.is_none() && !create_if_missing {
        return Err(not_found_camera(&requested, &view));
    }

    let (existing_clip_start, existing_clip_end) = match &existing {
        Some(obj) => {
            let data = shim::object_ref(&obj.name).field("data");
            (
                shim::num(eng, &data.prop("clip_start"))?,
                shim::num(eng, &data.prop("clip_end"))?,
            )
        }
        None => (0.1, 100.0),
    };
    let clip_start = positive_param(params, "clip_start")?.unwrap_or(existing_clip_start);
    let clip_end = positive_param(params, "clip_end")?.unwrap_or(existing_clip_end);
    if clip_start >= clip_end {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "clip_start must be > 0 and less than clip_end",
        )
        .with_hint("For example clip_start: 0.1, clip_end: 250.")
        .with_details(json!({"clip_start": clip_start, "clip_end": clip_end})));
    }

    if let Some(value) = params.get("type") {
        let text = value.as_str().unwrap_or("");
        if !CAMERA_TYPES.contains(&text) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("Unknown camera type '{text}'"),
            )
            .with_hint("Use PERSP for perspective or ORTHO for orthographic projection.")
            .with_details(json!({"type": value, "allowed": CAMERA_TYPES})));
        }
    }
    let lens = positive_param(params, "lens")?;
    let ortho_scale = positive_param(params, "ortho_scale")?;
    let sensor_width = positive_param(params, "sensor_width")?;
    let shift_x = number_param(params, "shift_x")?;
    let shift_y = number_param(params, "shift_y")?;

    let location = match vec3_param(params, "location")? {
        Some(location) => location,
        None => existing
            .as_ref()
            .map(|obj| obj.location)
            .unwrap_or([0.0, 0.0, 0.0]),
    };
    let target = vec3_param(params, "look_at")?;
    if let Some(target) = target {
        let dx = target[0] - location[0];
        let dy = target[1] - location[1];
        let dz = target[2] - location[2];
        if (dx * dx + dy * dy + dz * dz).sqrt() < 1e-9 {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "look_at must differ from the camera location",
            )
            .with_hint("Move the look_at point away from the camera position.")
            .with_details(json!({"location": location, "look_at": target})));
        }
    }

    let dof = params.get("dof").filter(|v| !v.is_null());
    let mut dof_focus: Option<Option<String>> = None;
    if let Some(dof) = dof {
        let map = dof.as_object().ok_or_else(|| {
            CommandError::new(ErrorCode::ValidationError, "'dof' must be a JSON object")
                .with_hint("Example: {\"enabled\": true, \"focus_distance\": 5.0, \"aperture_fstop\": 2.8}.")
                .with_details(json!({"dof": dof}))
        })?;
        for key in map.keys() {
            if !DOF_KEYS.contains(&key.as_str()) {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Unknown DOF property '{key}'"),
                )
                .with_hint("Supported DOF keys are enabled, focus_distance, focus_object and aperture_fstop.")
                .with_details(json!({"property": key, "allowed": DOF_KEYS})));
            }
        }
        if let Some(value) = map.get("focus_object") {
            let focus = match value {
                Value::Null => None,
                Value::String(name) if name.is_empty() => None,
                Value::String(name) => {
                    view.require(name)?;
                    Some(name.clone())
                }
                other => {
                    return Err(CommandError::new(
                        ErrorCode::ValidationError,
                        "'focus_object' must be an object name or null",
                    )
                    .with_hint("Pass null to clear the focus object.")
                    .with_details(json!({"focus_object": other})));
                }
            };
            dof_focus = Some(focus);
        }
        if let Some(value) = map.get("focus_distance") {
            let distance = number_f64(value).unwrap_or(0.0);
            if distance <= 0.0 {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "'focus_distance' must be greater than 0",
                )
                .with_hint("Distance is in scene units (metres).")
                .with_details(json!({"focus_distance": value})));
            }
        }
        if let Some(value) = map.get("aperture_fstop") {
            let fstop = number_f64(value).unwrap_or(0.0);
            if fstop <= 0.0 {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "'aperture_fstop' must be greater than 0",
                )
                .with_hint("Lower f-stops create stronger blur.")
                .with_details(json!({"aperture_fstop": value})));
            }
        }
    }

    let created = existing.is_none();
    let name = if created {
        eng.object_create("CAMERA", &requested)
            .map_err(map_shim_err)?
    } else {
        existing
            .as_ref()
            .map(|obj| obj.name.clone())
            .unwrap_or_else(|| requested.clone())
    };

    let object_ref = shim::object_ref(&name);
    let data_ref = object_ref.field("data");
    if let Some(value) = params.get("type").and_then(Value::as_str) {
        shim::set_str(eng, &data_ref.prop("type"), value)?;
    }
    if let Some(value) = lens {
        shim::set_f64(eng, &data_ref.prop("lens"), value)?;
    }
    if let Some(value) = ortho_scale {
        shim::set_f64(eng, &data_ref.prop("ortho_scale"), value)?;
    }
    if let Some(value) = sensor_width {
        shim::set_f64(eng, &data_ref.prop("sensor_width"), value)?;
    }
    if params.get("clip_start").is_some() {
        shim::set_f64(eng, &data_ref.prop("clip_start"), clip_start)?;
    }
    if params.get("clip_end").is_some() {
        shim::set_f64(eng, &data_ref.prop("clip_end"), clip_end)?;
    }
    if let Some(value) = shift_x {
        shim::set_f64(eng, &data_ref.prop("shift_x"), value)?;
    }
    if let Some(value) = shift_y {
        shim::set_f64(eng, &data_ref.prop("shift_y"), value)?;
    }

    position_object(
        eng,
        &name,
        params.get("location").map(|_| location),
        target,
        location,
        "camera",
    )?;

    if let Some(dof) = dof {
        let map = dof.as_object().expect("dof object validated");
        let dof_ref = data_ref.field("dof");
        if let Some(value) = map.get("enabled") {
            let enabled = value.as_bool().unwrap_or(false);
            shim::set_bool(eng, &dof_ref.prop("use_dof"), enabled)?;
        }
        if let Some(value) = map.get("focus_distance") {
            shim::set_f64(
                eng,
                &dof_ref.prop("focus_distance"),
                number_f64(value).unwrap_or(10.0),
            )?;
        }
        if let Some(focus) = &dof_focus {
            shim::set_pointer(eng, &dof_ref.py, "focus_object", "object", focus.as_deref())?;
        }
        if let Some(value) = map.get("aperture_fstop") {
            shim::set_f64(
                eng,
                &dof_ref.prop("aperture_fstop"),
                number_f64(value).unwrap_or(2.8),
            )?;
        }
    }

    let set_active = params.get("set_active").and_then(Value::as_bool);
    if set_active == Some(true) || (set_active.is_none() && view.camera.is_none()) {
        shim::set_pointer(eng, "bpy.context.scene", "camera", "object", Some(&name))?;
    }

    camera_result(eng, &name, created)
}

fn camera_result(eng: &BlenderEngine, name: &str, created: bool) -> Result<Value, CommandError> {
    let object_ref = shim::object_ref(name);
    let data_ref = object_ref.field("data");
    let dof_ref = data_ref.field("dof");
    let active = shim::opt_text(eng, "scene.camera")?.as_deref() == Some(name);
    Ok(json!({
        "name": name,
        "camera": shim::text(eng, &data_ref.prop("name"))?,
        "created": created,
        "active": active,
        "type": shim::text(eng, &data_ref.prop("type"))?,
        "location": vec3_json(&shim::vec(eng, &object_ref.prop("location"))?),
        "rotation_euler": vec3_json(&shim::vec(eng, &object_ref.prop("rotation_euler"))?),
        "lens": round5(shim::num(eng, &data_ref.prop("lens"))?),
        "ortho_scale": round5(shim::num(eng, &data_ref.prop("ortho_scale"))?),
        "sensor_width": round5(shim::num(eng, &data_ref.prop("sensor_width"))?),
        "clip_start": round5(shim::num(eng, &data_ref.prop("clip_start"))?),
        "clip_end": round5(shim::num(eng, &data_ref.prop("clip_end"))?),
        "shift_x": round5(shim::num(eng, &data_ref.prop("shift_x"))?),
        "shift_y": round5(shim::num(eng, &data_ref.prop("shift_y"))?),
        "dof": {
            "enabled": shim::flag(eng, &dof_ref.prop("use_dof"))?,
            "focus_distance": round5(shim::num(eng, &dof_ref.prop("focus_distance"))?),
            "focus_object": shim::opt_text(eng, &dof_ref.prop("focus_object"))?,
            "aperture_fstop": round5(shim::num(eng, &dof_ref.prop("aperture_fstop"))?),
        },
    }))
}

fn invalid_light_params(provided: &Map<String, Value>, final_type: &str) -> Vec<&'static str> {
    let mut invalid = Vec::new();
    if final_type != "AREA" {
        for key in AREA_KEYS {
            if provided.contains_key(key) {
                invalid.push(key);
            }
        }
    }
    if final_type != "SPOT" {
        for key in SPOT_KEYS {
            if provided.contains_key(key) {
                invalid.push(key);
            }
        }
    }
    if final_type != "SUN" {
        for key in SUN_KEYS {
            if provided.contains_key(key) {
                invalid.push(key);
            }
        }
    }
    if final_type == "AREA" && provided.contains_key("shadow_soft_size") {
        invalid.push("shadow_soft_size");
    }
    invalid
}

/// `light.configure`: create or update a point / sun / spot / area light.
pub fn handle_light_configure(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::scene_view(eng)?;
    let (existing, requested) = resolve_light(&view, params)?;
    let create_if_missing = params
        .get("create_if_missing")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if existing.is_none() && !create_if_missing {
        return Err(not_found_light(&requested, &view));
    }

    let existing_type = match &existing {
        Some(obj) => Some(shim::text(
            eng,
            &shim::object_ref(&obj.name).field("data").prop("type"),
        )?),
        None => None,
    };
    let final_type = params
        .get("light_type")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| existing_type.clone())
        .unwrap_or_else(|| "POINT".to_string());
    if !LIGHT_TYPES.contains(&final_type.as_str()) {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("Unknown light type '{final_type}'"),
        )
        .with_hint("Use POINT, SUN, SPOT or AREA.")
        .with_details(json!({"light_type": final_type, "allowed": LIGHT_TYPES})));
    }

    if let Some(provided) = params.as_object() {
        let invalid = invalid_light_params(provided, &final_type);
        if !invalid.is_empty() {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "Parameter(s) {} do not apply to {final_type} lights",
                    invalid.join(", ")
                ),
            )
            .with_hint("Type-specific parameters are validated against the resulting light type.")
            .with_details(json!({
                "light_type": final_type,
                "invalid_params": invalid,
                "area_params": AREA_KEYS,
                "spot_params": SPOT_KEYS,
                "sun_params": SUN_KEYS,
            })));
        }
    }

    let energy = non_negative_param(params, "energy")?;
    let shadow_soft_size = non_negative_param(params, "shadow_soft_size")?;
    let color = color_param(params)?;
    let use_shadow = match params.get("use_shadow") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_bool().ok_or_else(|| {
            CommandError::new(ErrorCode::ValidationError, "'use_shadow' must be a boolean")
                .with_hint("Pass true or false.")
                .with_details(json!({"use_shadow": value}))
        })?),
    };
    let size = non_negative_param(params, "size")?;
    let size_y = non_negative_param(params, "size_y")?;
    let shape = match params.get("shape") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let text = value.as_str().unwrap_or("");
            if !LIGHT_SHAPES.contains(&text) {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Unknown area light shape '{text}'"),
                )
                .with_hint("Use SQUARE, RECTANGLE, DISK or ELLIPSE.")
                .with_details(json!({"shape": value, "allowed": LIGHT_SHAPES})));
            }
            Some(text.to_string())
        }
    };
    let spot_size_degrees = positive_param(params, "spot_size_degrees")?;
    if let Some(value) = spot_size_degrees {
        if value > 180.0 {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "'spot_size_degrees' must be at most 180",
            )
            .with_hint("Spot cone angles are in degrees, up to 180.")
            .with_details(json!({"spot_size_degrees": value})));
        }
    }
    let spot_blend = number_param(params, "spot_blend")?;
    if let Some(value) = spot_blend {
        if !(0.0..=1.0).contains(&value) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "'spot_blend' must be between 0 and 1",
            )
            .with_hint("0 is a hard cone edge, 1 is fully blended.")
            .with_details(json!({"spot_blend": value})));
        }
    }
    let angle_degrees = positive_param(params, "angle_degrees")?;
    if let Some(value) = angle_degrees {
        if value > 180.0 {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "'angle_degrees' must be at most 180",
            )
            .with_hint("Sun angular diameters are in degrees, up to 180.")
            .with_details(json!({"angle_degrees": value})));
        }
    }

    let location = match vec3_param(params, "location")? {
        Some(location) => location,
        None => existing
            .as_ref()
            .map(|obj| obj.location)
            .unwrap_or([0.0, 0.0, 0.0]),
    };
    let target = vec3_param(params, "look_at")?;
    if let Some(target) = target {
        let dx = target[0] - location[0];
        let dy = target[1] - location[1];
        let dz = target[2] - location[2];
        if (dx * dx + dy * dy + dz * dz).sqrt() < 1e-9 {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "look_at must differ from the light location",
            )
            .with_hint("Move the look_at point away from the light position.")
            .with_details(json!({"location": location, "look_at": target})));
        }
    }

    let created = existing.is_none();
    let name = if created {
        eng.object_create("LIGHT", &requested)
            .map_err(map_shim_err)?
    } else {
        existing
            .as_ref()
            .map(|obj| obj.name.clone())
            .unwrap_or_else(|| requested.clone())
    };

    let object_ref = shim::object_ref(&name);
    let data_ref = object_ref.field("data");
    if existing_type.as_deref() != Some(final_type.as_str()) {
        shim::set_str(eng, &data_ref.prop("type"), &final_type)?;
    }
    if let Some(value) = energy {
        shim::set_f64(eng, &data_ref.prop("energy"), value)?;
    }
    if let Some(value) = color {
        shim::set_f32_array(
            eng,
            &data_ref.prop("color"),
            &[value[0] as f32, value[1] as f32, value[2] as f32],
        )?;
    }
    if let Some(value) = use_shadow {
        shim::set_bool(eng, &data_ref.prop("use_shadow"), value)?;
    }
    if let Some(value) = shadow_soft_size {
        shim::set_f64(eng, &data_ref.prop("shadow_soft_size"), value)?;
    }
    match final_type.as_str() {
        "AREA" => {
            let shape = shape.or_else(|| size_y.map(|_| "RECTANGLE".to_string()));
            if let Some(value) = shape {
                shim::set_str(eng, &data_ref.prop("shape"), &value)?;
            }
            if let Some(value) = size {
                shim::set_f64(eng, &data_ref.prop("size"), value)?;
            }
            if let Some(value) = size_y {
                shim::set_f64(eng, &data_ref.prop("size_y"), value)?;
            }
        }
        "SPOT" => {
            if let Some(value) = spot_size_degrees {
                shim::set_f64(eng, &data_ref.prop("spot_size"), value.to_radians())?;
            }
            if let Some(value) = spot_blend {
                shim::set_f64(eng, &data_ref.prop("spot_blend"), value)?;
            }
        }
        "SUN" => {
            if let Some(value) = angle_degrees {
                shim::set_f64(eng, &data_ref.prop("angle"), value.to_radians())?;
            }
        }
        _ => {}
    }

    position_object(
        eng,
        &name,
        params.get("location").map(|_| location),
        target,
        location,
        "light",
    )?;

    light_result(eng, &name, created, &final_type)
}

fn light_result(
    eng: &BlenderEngine,
    name: &str,
    created: bool,
    light_type: &str,
) -> Result<Value, CommandError> {
    let object_ref = shim::object_ref(name);
    let data_ref = object_ref.field("data");
    let shadow_type = matches!(light_type, "POINT" | "SPOT" | "SUN");
    let shadow_soft_size = if shadow_type {
        shim::opt_num(eng, &data_ref.prop("shadow_soft_size"))?
    } else {
        None
    };
    let (size, size_y, shape) = if light_type == "AREA" {
        (
            shim::opt_num(eng, &data_ref.prop("size"))?,
            shim::opt_num(eng, &data_ref.prop("size_y"))?,
            shim::opt_text(eng, &data_ref.prop("shape"))?,
        )
    } else {
        (None, None, None)
    };
    let (spot_size, spot_blend) = if light_type == "SPOT" {
        (
            shim::opt_num(eng, &data_ref.prop("spot_size"))?.map(|v| round5(v.to_degrees())),
            shim::opt_num(eng, &data_ref.prop("spot_blend"))?,
        )
    } else {
        (None, None)
    };
    let angle = if light_type == "SUN" {
        shim::opt_num(eng, &data_ref.prop("angle"))?.map(|v| round5(v.to_degrees()))
    } else {
        None
    };
    Ok(json!({
        "name": name,
        "light": shim::text(eng, &data_ref.prop("name"))?,
        "created": created,
        "light_type": shim::text(eng, &data_ref.prop("type"))?,
        "location": vec3_json(&shim::vec(eng, &object_ref.prop("location"))?),
        "rotation_euler": vec3_json(&shim::vec(eng, &object_ref.prop("rotation_euler"))?),
        "energy": round5(shim::num(eng, &data_ref.prop("energy"))?),
        "color": vec3_json(&shim::vec(eng, &data_ref.prop("color"))?),
        "use_shadow": shim::flag(eng, &data_ref.prop("use_shadow"))?,
        "shadow_soft_size": shadow_soft_size.map(round5),
        "size": size.map(round5),
        "size_y": size_y.map(round5),
        "shape": shape,
        "spot_size_degrees": spot_size,
        "spot_blend": spot_blend.map(round5),
        "angle_degrees": angle,
    }))
}

fn expand_home(path: &str) -> String {
    if path == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| path.to_string());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    path.to_string()
}

fn rotation_param(params: &Value) -> Result<Option<[f64; 3]>, CommandError> {
    match params.get("hdri_rotation_degrees") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let degrees = number.as_f64().unwrap_or(0.0);
            Ok(Some([0.0, 0.0, degrees.to_radians()]))
        }
        Some(Value::Array(items)) if items.len() == 3 => {
            let mut out = [0.0; 3];
            for (slot, item) in out.iter_mut().zip(items) {
                *slot = number_f64(item)
                    .ok_or_else(|| {
                        CommandError::new(
                            ErrorCode::ValidationError,
                            "'hdri_rotation_degrees' must be a number or [x, y, z] numbers",
                        )
                        .with_hint("Pass either a yaw angle or a three-element Euler in degrees.")
                        .with_details(json!({"hdri_rotation_degrees": items}))
                    })?
                    .to_radians();
            }
            Ok(Some(out))
        }
        Some(other) => Err(CommandError::new(
            ErrorCode::ValidationError,
            "'hdri_rotation_degrees' must be a number or [x, y, z] numbers",
        )
        .with_hint("Pass either a yaw angle or a three-element Euler in degrees.")
        .with_details(json!({"hdri_rotation_degrees": other}))),
    }
}

fn socket_prop(node: &shim::Ref, socket: &str, prop: &str) -> String {
    format!("{}.inputs[\"{socket}\"].{prop}", node.rna)
}

/// `world.configure`: background colour/strength, HDRI environment and EEVEE AO.
pub fn handle_world_configure(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let hdri_path = match params.get("hdri_path") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let text = value.as_str().ok_or_else(|| {
                CommandError::new(ErrorCode::ValidationError, "'hdri_path' must be a string")
                    .with_hint("Pass an absolute path to a .hdr / .exr environment image.")
                    .with_details(json!({"hdri_path": value}))
            })?;
            if text.is_empty() {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "'hdri_path' must not be empty",
                )
                .with_hint("Pass an absolute path to a .hdr / .exr environment image.")
                .with_details(json!({"hdri_path": text})));
            }
            Some(expand_home(text))
        }
    };
    if let Some(path) = &hdri_path {
        if !std::fs::metadata(path)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Err(CommandError::new(
                ErrorCode::NotFound,
                format!("HDRI file not found: {path}"),
            )
            .with_hint("Check the path, or omit hdri_path to keep the current environment.")
            .with_details(json!({"path": path})));
        }
    }

    let ambient_occlusion = match params.get("use_ambient_occlusion") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_bool().ok_or_else(|| {
            CommandError::new(
                ErrorCode::ValidationError,
                "'use_ambient_occlusion' must be a boolean",
            )
            .with_hint("Pass true or false.")
            .with_details(json!({"use_ambient_occlusion": value}))
        })?),
    };
    if ambient_occlusion.is_some() && shim::get_opt(eng, "scene.eevee.use_fast_gi")?.is_none() {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            "This Blender build has no EEVEE fast-GI setting for ambient occlusion",
        )
        .with_hint("Omit use_ambient_occlusion on this Blender build.")
        .with_details(json!({"blender_version": eng.version()})));
    }

    let color = color_param(params)?;
    let strength = non_negative_param(params, "strength")?;
    let hdri_strength = non_negative_param(params, "hdri_strength")?;
    let rotation = rotation_param(params)?;

    let world = shim::world_ensure(eng)?;
    let world_name = shim::str_of(&world, "world")
        .ok_or_else(|| shim::internal("world.configure could not create a World"))?;
    let background = shim::str_of(&world, "background")
        .ok_or_else(|| shim::internal("world.configure found no Background node"))?;
    let created = world
        .get("created")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let world_ref = shim::world_ref(&world_name);
    let background_ref = shim::node_ref(&world_name, &background);

    if let Some(color) = color {
        shim::set_f32_array(
            eng,
            &socket_prop(&background_ref, "Color", "default_value"),
            &[color[0] as f32, color[1] as f32, color[2] as f32, 1.0],
        )?;
        shim::set_f32_array(
            eng,
            &world_ref.prop("color"),
            &[color[0] as f32, color[1] as f32, color[2] as f32],
        )?;
    }
    if let Some(value) = strength {
        shim::set_f64(
            eng,
            &socket_prop(&background_ref, "Strength", "default_value"),
            value,
        )?;
    }
    if let Some(value) = hdri_strength {
        shim::set_f64(
            eng,
            &socket_prop(&background_ref, "Strength", "default_value"),
            value,
        )?;
    }

    if let Some(path) = &hdri_path {
        let image = shim::image_load(eng, path)?;
        let envs = shim::world_ensure_env(eng, &world_name)?;
        let environment = shim::str_of(&envs, "environment")
            .ok_or_else(|| shim::internal("HDRI environment node missing"))?;
        let environment_ref = shim::node_ref(&world_name, &environment);
        shim::set_pointer(eng, &environment_ref.py, "image", "image", Some(&image))?;
    } else if rotation.is_some() {
        let (environment, _mapping) = shim::world_env_state(eng, &world_name)?;
        if environment.is_none() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "No HDRI environment texture is configured on this world",
            )
            .with_hint("Pass hdri_path to install an HDRI before rotating it.")
            .with_details(json!({"world": world_name})));
        }
        shim::world_ensure_env(eng, &world_name)?;
    }

    if let Some(rotation) = rotation {
        let (environment, mapping) = shim::world_env_state(eng, &world_name)?;
        if environment.is_none() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "No HDRI environment texture is configured on this world",
            )
            .with_hint("Pass hdri_path to install an HDRI before rotating it.")
            .with_details(json!({"world": world_name})));
        }
        let mapping = mapping
            .ok_or_else(|| shim::internal("HDRI mapping node missing after world_ensure_env"))?;
        let mapping_ref = shim::node_ref(&world_name, &mapping);
        shim::set_f32_array(
            eng,
            &socket_prop(&mapping_ref, "Rotation", "default_value"),
            &[rotation[0] as f32, rotation[1] as f32, rotation[2] as f32],
        )?;
    }

    if let Some(enabled) = ambient_occlusion {
        shim::set_bool(eng, "scene.eevee.use_fast_gi", enabled)?;
        if enabled && shim::get_opt(eng, "scene.eevee.fast_gi_method")?.is_some() {
            shim::set_str(eng, "scene.eevee.fast_gi_method", "AMBIENT_OCCLUSION_ONLY")?;
        }
    }

    let hdri = match shim::world_env_state(eng, &world_name)? {
        (Some(environment), mapping) => {
            let environment_ref = shim::node_ref(&world_name, &environment);
            match shim::opt_text(eng, &environment_ref.prop("image"))? {
                Some(image) => {
                    let path = shim::opt_text(eng, &environment_ref.prop("image.filepath"))?
                        .unwrap_or_default();
                    let rotation = match mapping {
                        Some(mapping) => {
                            let mapping_ref = shim::node_ref(&world_name, &mapping);
                            degrees3_json(&shim::vec(
                                eng,
                                &socket_prop(&mapping_ref, "Rotation", "default_value"),
                            )?)
                        }
                        None => json!([0.0, 0.0, 0.0]),
                    };
                    json!({
                        "path": path,
                        "image": image,
                        "rotation_degrees": rotation,
                    })
                }
                None => Value::Null,
            }
        }
        (None, _) => Value::Null,
    };

    Ok(json!({
        "world": world_name,
        "created": created,
        "color": vec3_json(&shim::vec(eng, &socket_prop(&background_ref, "Color", "default_value"))?),
        "strength": round5(shim::num(eng, &socket_prop(&background_ref, "Strength", "default_value"))?),
        "hdri": hdri,
        "use_ambient_occlusion": shim::get_opt(eng, "scene.eevee.use_fast_gi")?
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        "fast_gi_method": shim::opt_text(eng, "scene.eevee.fast_gi_method")?.unwrap_or_default(),
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("camera.configure", handle_camera_configure);
    reg.register("light.configure", handle_light_configure);
    reg.register("world.configure", handle_world_configure);
}
