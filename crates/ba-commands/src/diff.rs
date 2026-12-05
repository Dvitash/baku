//! Rich scene-state diff engine (owned by RS-10).
//!
//! Compares two `ba_scene_state_digest_json` documents (before/after) and reports:
//! added/removed objects, transform changes, modifier/constraint list changes,
//! per-property custom-property changes, driver expression/validity/simplicity
//! changes, 5.x layered-action fcurve/keyframe changes (key count + curve digest),
//! plus material node/link graph changes.
//!
//! Everything here is pure Rust over the compact JSON digest: no .blend is
//! loaded, no Python is evaluated, and no Blender datablock is mutated.

use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Object fields that are plain scalars or string arrays and are compared as a
/// whole. `custom_props`, `drivers` and `fcurves` are diffed structurally.
const WHOLE_FIELDS: [&str; 7] = [
    "type",
    "location",
    "rotation_euler",
    "scale",
    "parent",
    "modifiers",
    "constraints",
];

/// Compute a rich diff between two scene-state digests.
///
/// The returned object is shaped for agents (and mirrors the long-standing
/// `snapshot.diff` contract):
/// `{ added, removed, modified, unchanged, materials, scene?, summary }`
/// where `modified[obj][field] = { before, after }`.
pub fn compute_digest_diff(before: &Value, after: &Value) -> Value {
    let empty = Map::new();
    let before_objects = before
        .get("objects")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let after_objects = after
        .get("objects")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let before_names: BTreeSet<&String> = before_objects.keys().collect();
    let after_names: BTreeSet<&String> = after_objects.keys().collect();

    let added: Vec<String> = after_names
        .difference(&before_names)
        .map(|name| (*name).clone())
        .collect();
    let removed: Vec<String> = before_names
        .difference(&after_names)
        .map(|name| (*name).clone())
        .collect();

    let mut modified = Map::new();
    let mut unchanged: u64 = 0;
    for name in before_names.intersection(&after_names) {
        let old = &before_objects[*name];
        let new = &after_objects[*name];
        let fields = diff_object(old, new);
        if fields.is_empty() {
            unchanged += 1;
        } else {
            modified.insert((*name).clone(), Value::Object(fields));
        }
    }

    let material_diff = diff_materials(before, after);
    let scene_changes = diff_scene(before, after);

    let field_changes: usize = modified
        .values()
        .map(|fields| fields.as_object().map(|m| m.len()).unwrap_or(0))
        .sum();
    let materials_modified = material_diff
        .get("modified")
        .and_then(Value::as_object)
        .map(|m| m.len())
        .unwrap_or(0);
    let material_field_changes: usize = material_diff
        .get("modified")
        .and_then(Value::as_object)
        .map(|m| {
            m.values()
                .map(|fields| fields.as_object().map(|f| f.len()).unwrap_or(0))
                .sum()
        })
        .unwrap_or(0);
    let materials_added = material_diff
        .get("added")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let materials_removed = material_diff
        .get("removed")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let scene_field_changes = scene_changes.len();
    let total_changes = added.len()
        + removed.len()
        + field_changes
        + materials_added
        + materials_removed
        + material_field_changes
        + scene_field_changes;
    let objects_modified = modified.len();

    let mut out = Map::new();
    out.insert("added".to_string(), json!(added));
    out.insert("removed".to_string(), json!(removed));
    out.insert("modified".to_string(), Value::Object(modified));
    out.insert("unchanged".to_string(), json!(unchanged));
    out.insert("materials".to_string(), material_diff);
    if !scene_changes.is_empty() {
        out.insert("scene".to_string(), Value::Object(scene_changes));
    }
    out.insert(
        "summary".to_string(),
        json!({
            "objects_before": before_objects.len(),
            "objects_after": after_objects.len(),
            "objects_added": added.len(),
            "objects_removed": removed.len(),
            "objects_modified": objects_modified,
            "materials_added": materials_added,
            "materials_removed": materials_removed,
            "materials_modified": materials_modified,
            "field_changes": field_changes,
            "material_field_changes": material_field_changes,
            "total_changes": total_changes,
        }),
    );
    Value::Object(out)
}

fn diff_object(old: &Value, new: &Value) -> Map<String, Value> {
    let mut fields = Map::new();

    for field in WHOLE_FIELDS {
        let a = old.get(field);
        let b = new.get(field);
        if !json_equal(a, b) {
            fields.insert(
                field.to_string(),
                json!({"before": a.cloned().unwrap_or(Value::Null), "after": b.cloned().unwrap_or(Value::Null)}),
            );
        }
    }

    diff_custom_props(old, new, &mut fields);
    diff_curve_array(
        "drivers",
        old.get("drivers"),
        new.get("drivers"),
        &mut fields,
    );
    diff_curve_array(
        "fcurves",
        old.get("fcurves"),
        new.get("fcurves"),
        &mut fields,
    );

    // Future-proofing: report any digest field this version does not know about
    // (for example new visibility/material-slot fields added to the C digest).
    let known: BTreeSet<&str> = WHOLE_FIELDS
        .iter()
        .copied()
        .chain(["custom_props", "drivers", "fcurves"])
        .collect();
    let mut extra_fields: BTreeSet<&String> = old
        .as_object()
        .map(|m| m.keys().collect())
        .unwrap_or_default();
    if let Some(m) = new.as_object() {
        extra_fields.extend(m.keys());
    }
    for field in extra_fields {
        if known.contains(field.as_str()) {
            continue;
        }
        let a = old.get(field);
        let b = new.get(field);
        if !json_equal(a, b) {
            fields.insert(
                field.clone(),
                json!({"before": a.cloned().unwrap_or(Value::Null), "after": b.cloned().unwrap_or(Value::Null)}),
            );
        }
    }

    fields
}

fn diff_custom_props(old: &Value, new: &Value, fields: &mut Map<String, Value>) {
    let empty = Map::new();
    let before = old
        .get("custom_props")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let after = new
        .get("custom_props")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let mut names: BTreeSet<&String> = before.keys().collect();
    names.extend(after.keys());
    for prop in names {
        let a = before.get(prop);
        let b = after.get(prop);
        if !json_equal(a, b) {
            fields.insert(
                format!("custom_props.{}", prop),
                json!({"before": a.cloned().unwrap_or(Value::Null), "after": b.cloned().unwrap_or(Value::Null)}),
            );
        }
    }
}

/// Diff a digest array of curves (drivers or fcurves), keyed by
/// `data_path` + `index`, reporting added / removed / changed curves.
fn diff_curve_array(
    prefix: &str,
    old: Option<&Value>,
    new: Option<&Value>,
    fields: &mut Map<String, Value>,
) {
    let before = curve_map(old);
    let after = curve_map(new);
    let mut keys: BTreeSet<&String> = before.keys().collect();
    keys.extend(after.keys());
    for key in keys {
        let a = before.get(key);
        let b = after.get(key);
        if !json_equal(a.copied(), b.copied()) {
            fields.insert(
                format!("{}.{}", prefix, key),
                json!({"before": a.copied().cloned().unwrap_or(Value::Null), "after": b.copied().cloned().unwrap_or(Value::Null)}),
            );
        }
    }
}

fn curve_map(array: Option<&Value>) -> BTreeMap<String, &Value> {
    let mut map = BTreeMap::new();
    if let Some(items) = array.and_then(Value::as_array) {
        for item in items {
            let data_path = item.get("data_path").and_then(Value::as_str).unwrap_or("");
            let index = item.get("index").and_then(Value::as_i64).unwrap_or(-1);
            let key = if index >= 0 {
                format!("{}[{}]", data_path, index)
            } else {
                data_path.to_string()
            };
            map.insert(key, item);
        }
    }
    map
}

fn diff_materials(before: &Value, after: &Value) -> Value {
    let empty = Map::new();
    let before_mats = before
        .get("materials")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let after_mats = after
        .get("materials")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let before_names: BTreeSet<&String> = before_mats.keys().collect();
    let after_names: BTreeSet<&String> = after_mats.keys().collect();
    let added: Vec<String> = after_names
        .difference(&before_names)
        .map(|name| (*name).clone())
        .collect();
    let removed: Vec<String> = before_names
        .difference(&after_names)
        .map(|name| (*name).clone())
        .collect();

    let mut modified = Map::new();
    let mut unchanged: u64 = 0;
    for name in before_names.intersection(&after_names) {
        let old = &before_mats[*name];
        let new = &after_mats[*name];
        let mut fields = Map::new();
        for field in ["nodes", "links"] {
            let a = old.get(field);
            let b = new.get(field);
            if !json_equal(a, b) {
                fields.insert(
                    field.to_string(),
                    json!({"before": a.cloned().unwrap_or(Value::Null), "after": b.cloned().unwrap_or(Value::Null)}),
                );
            }
        }
        if fields.is_empty() {
            unchanged += 1;
        } else {
            modified.insert((*name).clone(), Value::Object(fields));
        }
    }

    json!({
        "added": added,
        "removed": removed,
        "modified": modified,
        "unchanged": unchanged,
    })
}

fn diff_scene(before: &Value, after: &Value) -> Map<String, Value> {
    let mut changes = Map::new();
    for field in ["scene_name", "frame_range"] {
        let a = before.get(field);
        let b = after.get(field);
        if !json_equal(a, b) {
            changes.insert(
                field.to_string(),
                json!({"before": a.cloned().unwrap_or(Value::Null), "after": b.cloned().unwrap_or(Value::Null)}),
            );
        }
    }
    changes
}

/// Structural JSON equality with exact numeric comparison. Digest values are
/// produced by one deterministic formatter, so identical floats serialize
/// identically; no epsilon is needed (and none could recover sub-precision
/// detail that the digest already dropped).
fn json_equal(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Null), None) | (None, Some(Value::Null)) => true,
        (Some(x), Some(y)) => values_equal(x, y),
        _ => false,
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(xa, ya)| values_equal(xa, ya))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, xv)| y.get(key).is_some_and(|yv| values_equal(xv, yv)))
        }
        _ => false,
    }
}
