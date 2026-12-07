//! Armature and vertex-group handlers: armature.bones / armature.inspect (one edit pass in the
//! shim's rig op, no operators or selection) and mesh.vertex_groups (weights from flat arrays,
//! shared with script.run's bulk.vertex_groups).

use crate::handlers::modifier::{apply_props, shim};
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};

use super::scene::shim_err;

/// Bone fields the command names that are EditBone properties of the same RNA name.
const EDIT_BONE_FIELDS: [(&str, &str); 6] = [
    ("connect", "use_connect"),
    ("deform", "use_deform"),
    ("inherit_scale", "inherit_scale"),
    ("bbone_segments", "bbone_segments"),
    ("bbone_handle_type_start", "bbone_handle_type_start"),
    ("bbone_handle_type_end", "bbone_handle_type_end"),
];

fn validation(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message)
}

fn require_kind(eng: &BlenderEngine, object: &str, kind: &str) -> Result<(), CommandError> {
    match super::scene::object_type(eng, object) {
        None => Err(
            CommandError::new(ErrorCode::NotFound, format!("Object '{object}' not found"))
                .with_hint("Run scene.inspect to list object names."),
        ),
        Some(found) if found != kind => Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("'{object}' is {found}, not {kind}"),
        )
        .with_hint(if kind == "ARMATURE" {
            "Create one with object.create type armature."
        } else {
            "Vertex groups belong to mesh objects."
        })),
        Some(_) => Ok(()),
    }
}

fn pose_bone_ref(object: &str, bone: &str) -> shim::Ref {
    shim::object_ref(object).field("pose").coll("bones", bone)
}

pub fn handle_bones(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .unwrap_or_default();
    require_kind(eng, object, "ARMATURE")?;
    let empty = Vec::new();
    let bones = params
        .get("bones")
        .and_then(Value::as_array)
        .unwrap_or(&empty);

    let mut seen = std::collections::BTreeSet::new();
    let mut payload_bones = Vec::with_capacity(bones.len());
    let mut pose = Vec::new();
    for bone in bones {
        let name = bone.get("name").and_then(Value::as_str).unwrap_or_default();
        if !seen.insert(name) {
            return Err(validation(format!("Bone '{name}' is listed twice")));
        }
        let mut props: Map<String, Value> = bone
            .get("props")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (field, rna) in EDIT_BONE_FIELDS {
            if let Some(value) = bone.get(field) {
                if props.contains_key(rna) {
                    return Err(validation(format!(
                        "Bone '{name}': '{field}' and props.{rna} set the same property"
                    )));
                }
                props.insert(rna.to_string(), value.clone());
            }
        }
        let mut row = json!({"name": name});
        for key in ["head", "tail", "roll", "parent"] {
            if let Some(value) = bone.get(key) {
                row[key] = value.clone();
            }
        }
        if !props.is_empty() {
            row["props"] = Value::Object(props);
        }
        payload_bones.push(row);
        let mut pose_props: Map<String, Value> = bone
            .get("pose_props")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(mode) = bone.get("rotation_mode") {
            pose_props.insert("rotation_mode".into(), mode.clone());
        }
        if !pose_props.is_empty() {
            pose.push((name.to_string(), pose_props));
        }
    }
    // New bones need a head and a tail (an existing one keeps what it has).
    let existing: Vec<String> = bone_rows(eng, object, &[])?
        .iter()
        .filter_map(|b| b["name"].as_str().map(str::to_string))
        .collect();
    for bone in bones {
        let name = bone["name"].as_str().unwrap_or_default();
        if !existing.iter().any(|b| b == name)
            && (bone.get("head").is_none() || bone.get("tail").is_none())
        {
            return Err(
                validation(format!("New bone '{name}' needs head and tail")).with_hint(
                    "Give head and tail in armature space, e.g. head [0, 0, 1], tail [0, 0, 1.4].",
                ),
            );
        }
    }

    let payload = json!({
        "object": object,
        "bones": payload_bones,
        "remove": params.get("remove").cloned().unwrap_or(json!([])),
    });
    let raw = eng
        .rig_op_json("bones", &payload.to_string())
        .map_err(|e| {
            shim_err(e).with_hint("Nothing was changed; fix the bone named in the message.")
        })?;
    let mut out: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    // Pose-bone properties exist once the edit pass has rebuilt the pose.
    let view = shim::LiveObjects(eng);
    for (bone, props) in &pose {
        let owner = pose_bone_ref(object, bone);
        apply_props(eng, &view, &owner, props, &format!("pose bone '{bone}'"))?;
    }
    out["object"] = json!(object);
    Ok(out)
}

fn bone_rows(
    eng: &BlenderEngine,
    object: &str,
    only: &[String],
) -> Result<Vec<Value>, CommandError> {
    let raw = eng
        .rig_op_json(
            "bones_inspect",
            &json!({"object": object, "bones": only}).to_string(),
        )
        .map_err(shim_err)?;
    Ok(serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default())
}

pub fn handle_inspect(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .unwrap_or_default();
    require_kind(eng, object, "ARMATURE")?;
    let only: Vec<String> = params
        .get("bones")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut rows = bone_rows(eng, object, &only)?;
    let missing: Vec<&String> = only
        .iter()
        .filter(|name| {
            !rows
                .iter()
                .any(|r| r["name"].as_str() == Some(name.as_str()))
        })
        .collect();
    if !missing.is_empty() {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Bone(s) not found in '{object}': {missing:?}"),
        )
        .with_hint("Omit bones to list every bone."));
    }
    for row in &mut rows {
        let name = row["name"].as_str().unwrap_or_default().to_string();
        row["rotation_mode"] =
            shim::opt_text(eng, &pose_bone_ref(object, &name).prop("rotation_mode"))?
                .map(Value::from)
                .unwrap_or(json!("QUATERNION"));
        for key in ["head", "tail"] {
            if let Some(values) = row[key].as_array() {
                row[key] = json!(
                    values
                        .iter()
                        .map(|v| shim::round5(v.as_f64().unwrap_or(0.0)))
                        .collect::<Vec<_>>()
                );
            }
        }
        row["roll"] = json!(shim::round5(row["roll"].as_f64().unwrap_or(0.0)));
    }
    Ok(json!({"object": object, "bones": rows}))
}

/// One group's weights for [`assign_group`].
pub struct GroupWeights {
    pub name: String,
    pub indices: Vec<i32>,
    pub weights: Vec<f32>,
    pub mode: i32,
}

fn mode_of(value: Option<&Value>) -> Result<i32, CommandError> {
    match value.and_then(Value::as_str).unwrap_or("REPLACE") {
        "REPLACE" => Ok(0),
        "ADD" => Ok(1),
        "SUBTRACT" => Ok(2),
        other => Err(validation(format!(
            "mode must be REPLACE, ADD or SUBTRACT, got '{other}'"
        ))),
    }
}

/// Apply groups, removals and clear to a mesh object and return mesh.vertex_groups' result.
pub fn apply_vertex_groups(
    eng: &BlenderEngine,
    object: &str,
    groups: &[GroupWeights],
    remove: &[String],
    clear: bool,
) -> Result<Value, CommandError> {
    require_kind(eng, object, "MESH")?;
    let fail = |e: blender_sys::ShimError, group: &str| {
        shim_err(e).with_details(json!({"object": object, "group": group}))
    };
    if clear {
        eng.rig_op_json("vgroup_clear", &json!({"object": object}).to_string())
            .map_err(shim_err)?;
    }
    for name in remove {
        eng.rig_op_json(
            "vgroup_remove",
            &json!({"object": object, "group": name}).to_string(),
        )
        .map_err(|e| fail(e, name))?;
    }
    for group in groups {
        if group.name.is_empty() {
            return Err(validation("Every vertex group needs a name"));
        }
        eng.vertex_group_assign(
            object,
            &group.name,
            &group.indices,
            &group.weights,
            group.mode,
        )
        .map_err(|e| fail(e, &group.name))?;
    }
    let raw = eng
        .rig_op_json("vgroup_list", &json!({"object": object}).to_string())
        .map_err(shim_err)?;
    let mut out: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    out["object"] = json!(object);
    out["removed"] = json!(remove);
    Ok(out)
}

pub fn handle_vertex_groups(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut groups = Vec::new();
    for group in params
        .get("groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = group["name"].as_str().unwrap_or_default().to_string();
        let indices: Vec<i32> = match group.get("indices").and_then(Value::as_array) {
            Some(list) => list
                .iter()
                .map(|v| v.as_i64().and_then(|i| i32::try_from(i).ok()))
                .collect::<Option<_>>()
                .ok_or_else(|| validation(format!("Group '{name}': indices must be integers")))?,
            None => Vec::new(),
        };
        let weights: Vec<f32> = match &group["weights"] {
            Value::Number(n) => vec![n.as_f64().unwrap_or(0.0) as f32],
            Value::Array(list) => list
                .iter()
                .map(|v| v.as_f64().unwrap_or(0.0) as f32)
                .collect(),
            _ => {
                return Err(validation(format!(
                    "Group '{name}': weights must be numbers"
                )));
            }
        };
        if indices.is_empty() && weights.len() == 1 && group.get("indices").is_none() {
            return Err(validation(format!(
                "Group '{name}': one weight needs indices; without indices give one weight per vertex"
            )));
        }
        groups.push(GroupWeights {
            name,
            indices,
            weights,
            mode: mode_of(group.get("mode"))?,
        });
    }
    let remove: Vec<String> = params
        .get("remove")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let clear = params
        .get("clear")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    apply_vertex_groups(ctx.engine, object, &groups, &remove, clear)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("armature.bones", handle_bones);
    reg.register("armature.inspect", handle_inspect);
    reg.register("mesh.vertex_groups", handle_vertex_groups);
}
