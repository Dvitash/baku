//! Object constraint handlers: `constraint.{add,set,remove}`.
//!
//! Constraint properties use the existing `ba_rna_*` C primitives (including
//! element-wise writes for boolean/int arrays and `ba_rna_get_json` pointer
//! serialization for `target`). Blender has no C primitive for creating,
//! listing or removing constraints yet, so those three steps are isolated in
//! `handlers::modifier::shim` behind `// SHIM_TODO` signatures, currently marked
//! `// TEMP_PY_ADAPTER` for the lead to swap.

use crate::handlers::modifier::shim::{self, Objects, missing_param, number_f64, round5};
use crate::handlers::modifier::{apply_props, props_of};
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

fn require_constraint(
    object: &str,
    constraints: &[String],
    name: &str,
) -> Result<usize, CommandError> {
    constraints.iter().position(|c| c == name).ok_or_else(|| {
        CommandError::new(
            ErrorCode::NotFound,
            format!("Constraint '{name}' not found on '{object}'"),
        )
        .with_hint("Use constraint.add to create it, or inspect the object's constraint stack.")
        .with_details(json!({"object": object, "constraint": name, "available": constraints}))
    })
}

/// Reject keys the chosen constraint type does not expose.
fn require_property(
    eng: &BlenderEngine,
    owner: &shim::Ref,
    key: &str,
    label: &str,
) -> Result<(), CommandError> {
    let metas = shim::prop_info(eng, &owner.py, &[key])?;
    if metas.get(key).and_then(|m| m.as_ref()).is_some() {
        return Ok(());
    }
    Err(CommandError::new(
        ErrorCode::ValidationError,
        format!("This constraint type has no '{key}' property"),
    )
    .with_hint(format!(
        "{label} is not available on every constraint type; check the constraint type's RNA properties."
    ))
    .with_details(json!({"property": key})))
}

fn target_value(view: &dyn shim::Objects, value: &Value) -> Result<Option<String>, CommandError> {
    let name = match value {
        Value::Null => None,
        Value::String(name) => Some(name.as_str()),
        Value::Object(map) => map
            .get("object")
            .or_else(|| map.get("name"))
            .and_then(Value::as_str),
        _ => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "'target' must be an object name, {\"object\": name}, or null",
            )
            .with_hint("Pass null or \"\" to clear the target.")
            .with_details(json!({"target": value})));
        }
    };
    match name {
        None | Some("") => Ok(None),
        Some(name) => {
            view.require_type(name)?;
            Ok(Some(name.to_string()))
        }
    }
}

/// Apply `target / subtarget / influence / mute / props` to an existing constraint.
fn apply_common(
    eng: &BlenderEngine,
    view: &dyn shim::Objects,
    owner: &shim::Ref,
    params: &Value,
) -> Result<(), CommandError> {
    if let Some(value) = params.get("target") {
        require_property(eng, owner, "target", "A target")?;
        let target = target_value(view, value)?;
        shim::set_pointer(eng, &owner.py, "target", "object", target.as_deref())?;
    }
    if let Some(value) = params.get("subtarget") {
        require_property(eng, owner, "subtarget", "A subtarget")?;
        let subtarget = value.as_str().unwrap_or("").to_string();
        shim::set_str(eng, &owner.prop("subtarget"), &subtarget)?;
    }
    if let Some(value) = params.get("pole_target") {
        require_property(eng, owner, "pole_target", "A pole target (IK only)")?;
        let target = target_value(view, value)?;
        shim::set_pointer(eng, &owner.py, "pole_target", "object", target.as_deref())?;
    }
    if let Some(value) = params.get("pole_subtarget") {
        require_property(eng, owner, "pole_subtarget", "A pole subtarget (IK only)")?;
        let subtarget = value.as_str().unwrap_or("").to_string();
        shim::set_str(eng, &owner.prop("pole_subtarget"), &subtarget)?;
    }
    if let Some(value) = params.get("influence") {
        let influence = number_f64(value).ok_or_else(|| {
            CommandError::new(ErrorCode::ValidationError, "'influence' must be a number")
                .with_hint("Influence is a 0..1 blend factor (1 = full effect).")
                .with_details(json!({"influence": value}))
        })?;
        if !(0.0..=1.0).contains(&influence) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("'influence' must be between 0 and 1, got {influence}"),
            )
            .with_hint("Use 0 to disable the effect and 1 for full strength.")
            .with_details(json!({"influence": influence})));
        }
        shim::set_f64(eng, &owner.prop("influence"), influence)?;
    }
    if let Some(value) = params.get("mute") {
        let mute = value.as_bool().ok_or_else(|| {
            CommandError::new(ErrorCode::ValidationError, "'mute' must be a boolean")
                .with_hint("Mute temporarily disables the constraint without removing it.")
                .with_details(json!({"mute": value}))
        })?;
        shim::set_bool(eng, &owner.prop("mute"), mute)?;
    }
    let props = props_of(params)?;
    apply_props(eng, view, owner, &props, "constraint")?;
    Ok(())
}

fn vec3_json(values: &[f64]) -> Value {
    let mut out = [0.0; 3];
    for (slot, value) in out.iter_mut().zip(values) {
        *slot = round5(*value);
    }
    json!(out)
}

fn evaluated_json(eng: &BlenderEngine, object: &str) -> Result<Value, CommandError> {
    let chain = super::scene::object_and_ancestors(eng, object);
    let raw = super::scene::with_viewport_enabled(eng, &chain, || {
        shim::evaluated_transform(eng, object)
    })?;
    let location = raw
        .get("location")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>())
        .unwrap_or_default();
    let rotation = raw
        .get("rotation_euler")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>())
        .unwrap_or_default();
    let mut matrix = Vec::with_capacity(4);
    if let Some(rows) = raw.get("matrix_world").and_then(Value::as_array) {
        for row in rows.iter().take(4) {
            let mut values = [0.0; 4];
            if let Some(cols) = row.as_array() {
                for (slot, value) in values.iter_mut().zip(cols) {
                    *slot = value.as_f64().map(round5).unwrap_or(0.0);
                }
            }
            matrix.push(json!(values));
        }
    }
    Ok(json!({
        "location": vec3_json(&location),
        "rotation_euler": vec3_json(&rotation),
        "matrix_world": matrix,
    }))
}

fn constraint_result(
    eng: &BlenderEngine,
    object: &str,
    bone: Option<&str>,
    name: &str,
) -> Result<Value, CommandError> {
    let owner = shim::constraint_ref(object, bone, name);
    let names = shim::constraint_names(eng, object, bone)?;
    let index = names.iter().position(|c| c == name).unwrap_or(0);
    Ok(json!({
        "object": object,
        "bone": bone,
        "pole_target": shim::opt_text(eng, &owner.prop("pole_target"))?,
        "pole_subtarget": shim::opt_text(eng, &owner.prop("pole_subtarget"))?.unwrap_or_default(),
        "name": name,
        "type": shim::text(eng, &owner.prop("type"))?,
        "target": shim::opt_text(eng, &owner.prop("target"))?,
        // Target-less types (LIMIT_LOCATION, ...) have no subtarget property.
        "subtarget": shim::opt_text(eng, &owner.prop("subtarget"))?.unwrap_or_default(),
        "influence": round5(shim::num(eng, &owner.prop("influence"))?),
        "mute": shim::flag(eng, &owner.prop("mute"))?,
        "index": index,
        "count": names.len(),
        "evaluated": evaluated_json(eng, object)?,
    }))
}

/// `constraint.add`: create a constraint and optionally point it at a target.
pub fn handle_add(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::LiveObjects(eng);
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("object", "Object that receives the constraint."))?;
    view.require_type(object)?;
    let ctype = params.get("type").and_then(Value::as_str).ok_or_else(|| {
        missing_param(
            "type",
            "Constraint type identifier such as TRACK_TO, COPY_LOCATION or LIMIT_ROTATION.",
        )
    })?;
    let types = shim::constraint_types(eng)?;
    if !types.iter().any(|t| t == ctype) {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("Unknown constraint type '{ctype}'"),
        )
        .with_hint("Pick a constraint type from the available list in the error details.")
        .with_details(json!({"type": ctype, "available": types})));
    }

    let bone = bone_of(eng, object, params)?;
    let existing = shim::constraint_names(eng, object, bone)?;
    let requested_name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(name) = requested_name
        && existing.iter().any(|c| c == name)
    {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!(
                "Constraint '{name}' already exists on '{}'",
                owner_label(object, bone)
            ),
        )
        .with_hint("Use constraint.set to update it instead of adding a duplicate.")
        .with_details(json!({"object": object, "constraint": name})));
    }

    let actual =
        shim::constraint_add(eng, object, bone, ctype, requested_name)?.ok_or_else(|| {
            CommandError::new(
                ErrorCode::ValidationError,
                format!("Cannot add constraint type '{ctype}'"),
            )
            .with_hint("Pick a constraint type from the available list for this Blender build.")
            .with_details(json!({"type": ctype, "available": types}))
        })?;

    let outcome = (|| -> Result<(), CommandError> {
        // An explicit name is kept exactly (drivers address constraints by name).
        let owner = shim::constraint_ref(object, bone, &actual);
        if let Some(name) = requested_name
            && name != actual
        {
            shim::set_str(eng, &owner.prop("name"), name)?;
        }
        let owner = shim::constraint_ref(object, bone, requested_name.unwrap_or(&actual));
        apply_common(eng, &view, &owner, params)
    })();
    if let Err(err) = outcome {
        // Never leave a half-configured constraint behind.
        let _ = shim::constraint_remove(eng, object, bone, requested_name.unwrap_or(&actual));
        let _ = shim::constraint_remove(eng, object, bone, &actual);
        return Err(err);
    }

    constraint_result(eng, object, bone, requested_name.unwrap_or(&actual))
}

/// `constraint.set`: update target, subtarget, influence, mute or RNA properties.
pub fn handle_set(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::LiveObjects(eng);
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("object", "Object that owns the constraint."))?;
    view.require_type(object)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("name", "Name of the existing constraint to update."))?;

    let bone = bone_of(eng, object, params)?;
    require_constraint(
        &owner_label(object, bone),
        &shim::constraint_names(eng, object, bone)?,
        name,
    )?;
    let owner = shim::constraint_ref(object, bone, name);
    apply_common(eng, &view, &owner, params)?;
    constraint_result(eng, object, bone, name)
}

/// `constraint.remove`: delete one constraint from the object's stack.
pub fn handle_remove(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::LiveObjects(eng);
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("object", "Object that owns the constraint."))?;
    view.require_type(object)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("name", "Name of the constraint to remove."))?;

    let bone = bone_of(eng, object, params)?;
    require_constraint(
        &owner_label(object, bone),
        &shim::constraint_names(eng, object, bone)?,
        name,
    )?;
    if !shim::constraint_remove(eng, object, bone, name)? {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Constraint '{name}' not found on object '{object}'"),
        )
        .with_hint("Use constraint.add before removing, or check the constraint name."));
    }
    let remaining = shim::constraint_names(eng, object, bone)?;
    Ok(json!({
        "object": object,
        "bone": bone,
        "name": name,
        "removed": true,
        "remaining": remaining.len(),
    }))
}

/// The `bone` param: a pose bone of the armature `object` whose stack is meant.
fn bone_of<'p>(
    eng: &BlenderEngine,
    object: &str,
    params: &'p Value,
) -> Result<Option<&'p str>, CommandError> {
    let Some(bone) = params.get("bone").and_then(Value::as_str) else {
        return Ok(None);
    };
    let kind = super::scene::object_type(eng, object).unwrap_or_default();
    if kind != "ARMATURE" {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("'bone' needs an armature object, '{object}' is {kind}"),
        )
        .with_hint(
            "Pose-bone constraints live on armature objects; omit bone for the object's own stack.",
        ));
    }
    let path = format!(
        "{}.pose.bones{}.name",
        shim::object_ref(object).rna,
        shim::rna_name(bone)
    );
    if eng.rna_get_json(&path).is_err() {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Bone '{bone}' not found in armature '{object}'"),
        )
        .with_hint("List the bones with armature.inspect.")
        .with_details(json!({"object": object, "bone": bone})));
    }
    Ok(Some(bone))
}

fn owner_label(object: &str, bone: Option<&str>) -> String {
    match bone {
        Some(bone) => format!("{object}:{bone}"),
        None => object.to_string(),
    }
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("constraint.add", handle_add);
    reg.register("constraint.set", handle_set);
    reg.register("constraint.remove", handle_remove);
}
