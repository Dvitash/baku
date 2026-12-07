//! Rich scene-state diff engine (owned by RS-10).
//!
//! Compares two `ba_scene_state_digest_json` documents (before/after) and reports:
//! added/removed/renamed objects, transform, visibility, material slot and mesh
//! vertex/polygon count changes, modifier/constraint list changes,
//! per-property custom-property changes, driver expression/validity/simplicity
//! changes, 5.x layered-action fcurve/keyframe changes (key count + curve digest),
//! plus material node/link counts and node-graph digest changes.
//!
//! Everything here is pure Rust over the compact JSON digest: no .blend is
//! loaded, no Python is evaluated, and no Blender datablock is mutated.

use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Object fields that are plain scalars or string arrays and are compared as a
/// whole. `custom_props`, `drivers` and `fcurves` are diffed structurally.
/// `vertex_count`/`polygon_count` are present for mesh objects only.
/// `visibility` holds the render-visibility properties (`visible_shadow`,
/// `is_holdout`, …) that are away from their default, so it is `{}` for an
/// ordinary object and compares as a whole like the string-array fields.
const WHOLE_FIELDS: [&str; 13] = [
    "type",
    "location",
    "rotation_euler",
    "scale",
    "parent",
    "hide_viewport",
    "hide_render",
    "visibility",
    "vertex_count",
    "polygon_count",
    "materials",
    "modifiers",
    "constraints",
];

/// Compared only when both digests carry it: snapshots saved before the digest
/// listed object data would otherwise report every object as modified.
const DATA_FIELD: &str = "data";

/// Material fields compared as a whole. `digest` is an FNV-1a hash over the
/// material's own saved render settings and the authored content of its node tree
/// (node types, names, mute, mode values, socket `default_value`s and links,
/// node groups included): it changes when a node is renamed, swapped, muted,
/// re-wired or given another socket value while `nodes`/`links` counts stay equal.
const MATERIAL_WHOLE_FIELDS: [&str; 3] = ["nodes", "links", "digest"];

/// Compute a rich diff between two scene-state digests.
///
/// The returned object is shaped for agents (and mirrors the long-standing
/// `snapshot.diff` contract):
/// `{ added, removed, renamed, modified, unchanged, materials, scene?, summary }`
/// where `modified[obj][field] = { before, after }` and `renamed` lists
/// `{ before, after }` names (see `match_renames`); a renamed object that also
/// changed appears in `modified` under its new name.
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

    let mut added: Vec<String> = after_names
        .difference(&before_names)
        .map(|name| (*name).clone())
        .collect();
    let mut removed: Vec<String> = before_names
        .difference(&after_names)
        .map(|name| (*name).clone())
        .collect();
    let renames = match_renames(
        &mut removed,
        &mut added,
        before_objects,
        after_objects,
        same_object,
    );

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
    for (old_name, new_name) in &renames {
        let fields = diff_object(&before_objects[old_name], &after_objects[new_name]);
        if !fields.is_empty() {
            modified.insert(new_name.clone(), Value::Object(fields));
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
    let materials_renamed = material_diff
        .get("renamed")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let scene_field_changes = scene_changes.len();
    let total_changes = added.len()
        + removed.len()
        + renames.len()
        + field_changes
        + materials_added
        + materials_removed
        + materials_renamed
        + material_field_changes
        + scene_field_changes;
    let objects_modified = modified.len();

    let mut out = Map::new();
    out.insert("added".to_string(), json!(added));
    out.insert("removed".to_string(), json!(removed));
    out.insert("renamed".to_string(), renames_json(&renames));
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
            "objects_renamed": renames.len(),
            "objects_modified": objects_modified,
            "materials_added": materials_added,
            "materials_removed": materials_removed,
            "materials_renamed": materials_renamed,
            "materials_modified": materials_modified,
            "field_changes": field_changes,
            "material_field_changes": material_field_changes,
            "total_changes": total_changes,
        }),
    );
    Value::Object(out)
}

/// Pair removed and added names that are one datablock under a new name and
/// take them out of `removed`/`added`. Digests carry no identity that
/// survives snapshot.restore's file reload, so a pair is accepted only when
/// `same` holds for exactly one added candidate of the removed name and for
/// exactly one removed candidate of the added name; anything ambiguous stays
/// removed + added.
fn match_renames(
    removed: &mut Vec<String>,
    added: &mut Vec<String>,
    before: &Map<String, Value>,
    after: &Map<String, Value>,
    same: fn(&Value, &Value) -> bool,
) -> Vec<(String, String)> {
    let candidates: Vec<Vec<usize>> = removed
        .iter()
        .map(|old| {
            (0..added.len())
                .filter(|&j| same(&before[old], &after[&added[j]]))
                .collect()
        })
        .collect();
    let mut pairs = Vec::new();
    for (i, cands) in candidates.iter().enumerate() {
        if let [j] = cands[..]
            && candidates.iter().filter(|c| c.contains(&j)).count() == 1
        {
            pairs.push((i, j));
        }
    }
    let renames: Vec<(String, String)> = pairs
        .iter()
        .map(|&(i, j)| (removed[i].clone(), added[j].clone()))
        .collect();
    removed.retain(|name| !renames.iter().any(|(old, _)| old == name));
    added.retain(|name| !renames.iter().any(|(_, new)| new == name));
    renames
}

fn renames_json(renames: &[(String, String)]) -> Value {
    Value::Array(
        renames
            .iter()
            .map(|(old, new)| json!({"before": old, "after": new}))
            .collect(),
    )
}

/// Same object under another name: the same type and object data (mesh,
/// light, ...) with the same parent and material slots, so a rename may come
/// with a transform or other edit. Objects without data (empties) or digests
/// without `data` never match: a deleted empty and a freshly created one have
/// identical digests.
fn same_object(old: &Value, new: &Value) -> bool {
    let data = |v: &Value| {
        v.get(DATA_FIELD)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    matches!((data(old), data(new)), (Some(a), Some(b)) if a == b)
        && json_equal(old.get("type"), new.get("type"))
        && json_equal(old.get("parent"), new.get("parent"))
        && json_equal(old.get("materials"), new.get("materials"))
}

/// Same material under another name: materials carry no data link, so every
/// digest field must match.
fn same_material(old: &Value, new: &Value) -> bool {
    values_equal(old, new)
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

    if let (Some(a), Some(b)) = (old.get(DATA_FIELD), new.get(DATA_FIELD))
        && !values_equal(a, b)
    {
        fields.insert(DATA_FIELD.to_string(), json!({"before": a, "after": b}));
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

    // Future-proofing: report any digest field this version does not know about.
    let known: BTreeSet<&str> = WHOLE_FIELDS
        .iter()
        .copied()
        .chain([DATA_FIELD, "custom_props", "drivers", "fcurves"])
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
    let mut added: Vec<String> = after_names
        .difference(&before_names)
        .map(|name| (*name).clone())
        .collect();
    let mut removed: Vec<String> = before_names
        .difference(&after_names)
        .map(|name| (*name).clone())
        .collect();
    let renames = match_renames(
        &mut removed,
        &mut added,
        before_mats,
        after_mats,
        same_material,
    );

    let mut modified = Map::new();
    let mut unchanged: u64 = 0;
    for name in before_names.intersection(&after_names) {
        let old = &before_mats[*name];
        let new = &after_mats[*name];
        let mut fields = Map::new();
        for field in MATERIAL_WHOLE_FIELDS {
            let a = old.get(field);
            let b = new.get(field);
            if !json_equal(a, b) {
                fields.insert(
                    field.to_string(),
                    json!({"before": a.cloned().unwrap_or(Value::Null), "after": b.cloned().unwrap_or(Value::Null)}),
                );
            }
        }

        // Future-proofing (mirrors the object diff): report any material digest
        // field this version does not know about, so producer additions are not
        // silently ignored.
        let known: BTreeSet<&str> = MATERIAL_WHOLE_FIELDS.iter().copied().collect();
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

        if fields.is_empty() {
            unchanged += 1;
        } else {
            modified.insert((*name).clone(), Value::Object(fields));
        }
    }

    json!({
        "added": added,
        "removed": removed,
        "renamed": renames_json(&renames),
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

/// Structural JSON equality. Integers (counts, hashes) compare exactly; floats
/// compare within FLOAT_TOLERANCE relative to their magnitude, so -0.0 equals 0
/// and float32 round-trip noise from a transform is not reported as a change.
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
        (Value::Number(x), Value::Number(y)) => numbers_equal(x, y),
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

/// Relative tolerance for float digest values (float32 carries about 7 digits).
const FLOAT_TOLERANCE: f64 = 1e-6;

fn numbers_equal(x: &serde_json::Number, y: &serde_json::Number) -> bool {
    if !x.is_f64() && !y.is_f64() {
        return x == y;
    }
    match (x.as_f64(), y.as_f64()) {
        (Some(a), Some(b)) => (a - b).abs() <= FLOAT_TOLERANCE * a.abs().max(b.abs()).max(1.0),
        _ => false,
    }
}

/// Values a run set that an existing F-curve or driver overrides: the datablock holds them now,
/// but the next evaluation (a render, a frame change, a reopened save) replaces them with the
/// animated value, so a run that reported success would leave the scene in another state.
///
/// Reported for objects that existed before the run (an object the run created cannot have had
/// a curve before it) and only for a channel whose curve the run did not touch, so the
/// write-then-key idiom (set a value, then key it) is not flagged. The caller skips the check
/// when the run left the scene on another frame: animation then writes every animated channel
/// of its own accord and the diff cannot tell those values from the run's.
pub fn overridden_writes(diff: &Value, after: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(modified) = diff.get("modified").and_then(Value::as_object) else {
        return out;
    };
    for (name, fields) in modified {
        let Some(fields) = fields.as_object() else {
            continue;
        };
        let object = after
            .get("objects")
            .and_then(|objects| objects.get(name))
            .unwrap_or(&Value::Null);
        for (field, change) in fields {
            let Some((data_path, indices)) = written_channel(field, change) else {
                continue;
            };
            // The run keyed or drove this channel itself: its value is the one it asked for.
            if fields.keys().any(|touched| {
                touched
                    .strip_prefix("fcurves.")
                    .or_else(|| touched.strip_prefix("drivers."))
                    .is_some_and(|key| curve_key_path(key) == data_path)
            }) {
                continue;
            }
            for kind in ["fcurves", "drivers"] {
                if let Some(index) = overriding_curve(object.get(kind), &data_path, &indices) {
                    out.push(json!({
                        "object": name,
                        "field": field,
                        "data_path": data_path,
                        "index": index,
                        "overridden_by": if kind == "drivers" { "driver" } else { "fcurve" },
                        "after": change.get("after").cloned().unwrap_or(Value::Null),
                    }));
                    break;
                }
            }
        }
    }
    out
}

/// A changed digest field as an RNA data path and the array indices whose value changed
/// (empty for a scalar). None for fields that are not a written value (the curve lists, the
/// object's type, its parent, its mesh counts, ...).
fn written_channel(field: &str, change: &Value) -> Option<(String, Vec<i64>)> {
    let data_path = match field {
        "location" | "rotation_euler" | "scale" => field.to_string(),
        _ => format!("[\"{}\"]", field.strip_prefix("custom_props.")?),
    };
    let mut indices = Vec::new();
    if let (Some(before), Some(after)) = (
        change.get("before").and_then(Value::as_array),
        change.get("after").and_then(Value::as_array),
    ) {
        for (index, (a, b)) in before.iter().zip(after).enumerate() {
            if !values_equal(a, b) {
                indices.push(index as i64);
            }
        }
        if indices.is_empty() {
            return None;
        }
    }
    Some((data_path, indices))
}

/// The array index of a curve on `data_path` that covers one of `indices` (-1 when the curve
/// covers every index, or the changed value is a scalar), else None.
fn overriding_curve(curves: Option<&Value>, data_path: &str, indices: &[i64]) -> Option<i64> {
    curves
        .and_then(Value::as_array)?
        .iter()
        .filter(|curve| curve.get("data_path").and_then(Value::as_str) == Some(data_path))
        .map(|curve| curve.get("index").and_then(Value::as_i64).unwrap_or(-1))
        .find(|index| *index < 0 || indices.is_empty() || indices.contains(index))
}

/// The data path of a `curve_map` key ('location[2]' -> 'location').
fn curve_key_path(key: &str) -> &str {
    key.split_once('[')
        .filter(|(path, _)| !path.is_empty())
        .map_or(key, |(path, _)| path)
}

#[cfg(test)]
mod tests {
    use super::compute_digest_diff;
    use serde_json::{Value, json};

    fn scene_with_ash(nodes: u64, links: u64, digest: u64) -> Value {
        json!({
            "scene_name": "Scene",
            "frame_range": [0, 1],
            "objects": {},
            "materials": {"ash": {"nodes": nodes, "links": links, "digest": digest}},
        })
    }

    #[test]
    fn material_digest_change_is_reported() {
        // Node rename/swap: counts stay equal, only the digest differs.
        let before = scene_with_ash(0, 0, 0);
        let after = scene_with_ash(0, 0, 1);
        let diff = compute_digest_diff(&before, &after);

        assert_eq!(
            diff["materials"]["modified"]["ash"]["digest"],
            json!({"before": 0, "after": 1}),
            "material digest change must be reported: {diff}"
        );
        assert_eq!(
            diff["materials"]["modified"]["ash"]
                .as_object()
                .unwrap()
                .len(),
            1,
            "unchanged nodes/links must not be reported: {diff}"
        );
        assert_eq!(diff["materials"]["unchanged"], 0);
        assert_eq!(diff["materials"]["added"], json!([]));
        assert_eq!(diff["materials"]["removed"], json!([]));
        assert_eq!(diff["summary"]["materials_modified"], 1);
        assert_eq!(diff["summary"]["material_field_changes"], 1);
        assert_eq!(diff["summary"]["total_changes"], 1);
    }

    #[test]
    fn float_sign_and_noise_are_not_changes() {
        let obj = |rot: &str| {
            let rot: Value = serde_json::from_str(rot).unwrap();
            json!({"objects": {"Orb": {"type": "MESH", "rotation_euler": rot, "location": [1, 2, 3]}}})
        };
        let before = obj("[0, 0, 0]");
        for same in ["[-0.0, 0.0, -0]", "[0.0, 1e-9, -3e-8]"] {
            let diff = compute_digest_diff(&before, &obj(same));
            assert_eq!(diff["summary"]["total_changes"], 0, "{same}: {diff}");
        }
        let diff = compute_digest_diff(&before, &obj("[0.0, 0.0, 0.001]"));
        assert!(
            diff["modified"]["Orb"]["rotation_euler"].is_object(),
            "{diff}"
        );
        // Integer hashes still compare exactly, even where f64 cannot tell them apart.
        let diff = compute_digest_diff(
            &scene_with_ash(1, 0, u64::MAX),
            &scene_with_ash(1, 0, u64::MAX - 1),
        );
        assert_eq!(diff["summary"]["material_field_changes"], 1, "{diff}");
    }

    #[test]
    fn equal_material_digest_is_unchanged() {
        let before = scene_with_ash(2, 1, 42);
        let after = scene_with_ash(2, 1, 42);
        let diff = compute_digest_diff(&before, &after);

        assert_eq!(diff["materials"]["modified"], json!({}));
        assert_eq!(diff["materials"]["unchanged"], 1);
        assert_eq!(diff["summary"]["total_changes"], 0);
    }

    #[test]
    fn visibility_mesh_counts_and_array_props_are_reported() {
        let obj = |hide: bool, verts: u64, v: Value| {
            json!({"objects": {"A": {
                "type": "MESH", "hide_viewport": false, "hide_render": hide,
                "vertex_count": verts, "polygon_count": verts - 2,
                "custom_props": {"v": v}
            }}})
        };
        let before = obj(false, 8, json!([1, 2, 3]));
        let after = obj(true, 3, json!([1, 2, 4]));
        let diff = compute_digest_diff(&before, &after);
        let a = &diff["modified"]["A"];
        assert_eq!(a["hide_render"], json!({"before": false, "after": true}));
        assert_eq!(a["vertex_count"], json!({"before": 8, "after": 3}));
        assert_eq!(a["polygon_count"], json!({"before": 6, "after": 1}));
        assert_eq!(
            a["custom_props.v"],
            json!({"before": [1, 2, 3], "after": [1, 2, 4]})
        );
        assert_eq!(diff["summary"]["field_changes"], 4);
        assert_eq!(diff["summary"]["total_changes"], 4);
        assert_eq!(compute_digest_diff(&before, &before)["unchanged"], 1);
    }

    fn mesh(data: &str, x: f64) -> Value {
        json!({"type": "MESH", "data": data, "location": [x, 0, 0], "parent": null,
               "materials": ["Wood"], "modifiers": [], "custom_props": {}})
    }

    #[test]
    fn rename_is_reported_once() {
        let before = json!({"objects": {"Box": mesh("Cube", 0.0)}});
        let after = json!({"objects": {"Crate": mesh("Cube", 0.0)}});
        let diff = compute_digest_diff(&before, &after);
        assert_eq!(
            diff["renamed"],
            json!([{"before": "Box", "after": "Crate"}])
        );
        assert_eq!(diff["added"], json!([]));
        assert_eq!(diff["removed"], json!([]));
        assert_eq!(diff["modified"], json!({}));
        assert_eq!(diff["summary"]["objects_renamed"], 1);
        assert_eq!(diff["summary"]["total_changes"], 1);
    }

    #[test]
    fn rename_with_move_reports_fields_under_new_name() {
        let before = json!({"objects": {"Box": mesh("Cube", 0.0)}});
        let after = json!({"objects": {"Crate": mesh("Cube", 2.0)}});
        let diff = compute_digest_diff(&before, &after);
        assert_eq!(
            diff["renamed"],
            json!([{"before": "Box", "after": "Crate"}])
        );
        assert_eq!(
            diff["modified"]["Crate"]["location"],
            json!({"before": [0.0, 0, 0], "after": [2.0, 0, 0]})
        );
        assert_eq!(diff["summary"]["total_changes"], 2);
    }

    #[test]
    fn ambiguous_renames_stay_removed_and_added() {
        // Two linked duplicates, both renamed: no way to pair them.
        let before = json!({"objects": {"A": mesh("Cube", 0.0), "B": mesh("Cube", 0.0)}});
        let after = json!({"objects": {"C": mesh("Cube", 0.0), "D": mesh("Cube", 0.0)}});
        let diff = compute_digest_diff(&before, &after);
        assert_eq!(diff["renamed"], json!([]));
        assert_eq!(diff["removed"], json!(["A", "B"]));
        assert_eq!(diff["added"], json!(["C", "D"]));

        // Empties carry no data: a deleted and a fresh one look the same.
        let empty = json!({"type": "EMPTY", "data": null, "location": [0, 0, 0]});
        let diff = compute_digest_diff(
            &json!({"objects": {"Beta": empty}}),
            &json!({"objects": {"Gamma": empty}}),
        );
        assert_eq!(diff["renamed"], json!([]));
        assert_eq!(diff["removed"], json!(["Beta"]));

        // Two linked duplicates (one mesh), one renamed: the twin keeps its name,
        // so the remaining pair is unambiguous.
        let before = json!({"objects": {"A": mesh("Cube", 0.0), "B": mesh("Cube", 0.0)}});
        let after = json!({"objects": {"A": mesh("Cube", 0.0), "C": mesh("Cube", 0.0)}});
        let diff = compute_digest_diff(&before, &after);
        assert_eq!(diff["renamed"], json!([{"before": "B", "after": "C"}]));
        assert_eq!(diff["unchanged"], 1);
    }

    #[test]
    fn delete_and_create_is_not_a_rename() {
        // A new primitive gets its own mesh datablock.
        let before = json!({"objects": {"Box": mesh("Cube", 0.0)}});
        let after = json!({"objects": {"Crate": mesh("Cube.001", 0.0)}});
        let diff = compute_digest_diff(&before, &after);
        assert_eq!(diff["renamed"], json!([]));
        assert_eq!(diff["removed"], json!(["Box"]));
        assert_eq!(diff["added"], json!(["Crate"]));

        // Without data in the digest (older snapshots) nothing pairs.
        let mut old = mesh("Cube", 0.0);
        old.as_object_mut().unwrap().remove("data");
        let diff = compute_digest_diff(
            &json!({"objects": {"Box": old}}),
            &json!({"objects": {"Crate": mesh("Cube", 0.0)}}),
        );
        assert_eq!(diff["renamed"], json!([]));
        assert_eq!(diff["added"], json!(["Crate"]));
    }

    #[test]
    fn data_only_compared_when_both_digests_have_it() {
        let mut old = mesh("Cube", 0.0);
        old.as_object_mut().unwrap().remove("data");
        let diff = compute_digest_diff(
            &json!({"objects": {"Box": old}}),
            &json!({"objects": {"Box": mesh("Cube", 0.0)}}),
        );
        assert_eq!(diff["unchanged"], 1);
        let diff = compute_digest_diff(
            &json!({"objects": {"Box": mesh("Cube", 0.0)}}),
            &json!({"objects": {"Box": mesh("Sphere", 0.0)}}),
        );
        assert_eq!(
            diff["modified"]["Box"]["data"],
            json!({"before": "Cube", "after": "Sphere"})
        );
    }

    #[test]
    fn material_rename_is_reported_once() {
        let before = scene_with_ash(3, 2, 9);
        let mut after = scene_with_ash(3, 2, 9);
        let mat = after["materials"]
            .as_object_mut()
            .unwrap()
            .remove("ash")
            .unwrap();
        after["materials"]["soot"] = mat;
        let diff = compute_digest_diff(&before, &after);
        assert_eq!(
            diff["materials"]["renamed"],
            json!([{"before": "ash", "after": "soot"}])
        );
        assert_eq!(diff["materials"]["added"], json!([]));
        assert_eq!(diff["materials"]["removed"], json!([]));
        assert_eq!(diff["summary"]["materials_renamed"], 1);

        // A different node graph under the new name is a new material.
        let mut after = scene_with_ash(3, 2, 9);
        after["materials"] = json!({"soot": {"nodes": 3, "links": 2, "digest": 10}});
        let diff = compute_digest_diff(&before, &after);
        assert_eq!(diff["materials"]["renamed"], json!([]));
        assert_eq!(diff["materials"]["added"], json!(["soot"]));
    }

    #[test]
    fn unknown_material_field_is_reported() {
        // Catch-all: a future producer field must not be silently ignored.
        let before = json!({"materials": {"ash": {"nodes": 1, "links": 0, "digest": 7}}});
        let after =
            json!({"materials": {"ash": {"nodes": 1, "links": 0, "digest": 7, "groups": 3}}});
        let diff = compute_digest_diff(&before, &after);

        assert_eq!(
            diff["materials"]["modified"]["ash"]["groups"],
            json!({"before": null, "after": 3})
        );
        assert_eq!(diff["summary"]["material_field_changes"], 1);
        assert_eq!(diff["summary"]["total_changes"], 1);
    }

    /// A value an existing F-curve overrides is reported; the write-then-key idiom is not.
    #[test]
    fn overridden_writes_reports_what_animation_replaces() {
        let before = json!({"objects": {"a": {"location": [0.0, 0.0, 0.0], "fcurves": [{"data_path": "location", "index": 2, "keys": 3, "digest": 1}]}}});
        let after = json!({"objects": {"a": {"location": [0.0, 0.0, 9.0], "fcurves": [{"data_path": "location", "index": 2, "keys": 3, "digest": 1}]}}});
        let diff = compute_digest_diff(&before, &after);
        let overridden = super::overridden_writes(&diff, &after);
        assert_eq!(overridden.len(), 1, "{overridden:?}");
        assert_eq!(overridden[0]["object"], json!("a"));
        assert_eq!(overridden[0]["data_path"], json!("location"));
        assert_eq!(overridden[0]["overridden_by"], json!("fcurve"));
        assert_eq!(overridden[0]["index"], json!(2));
    }

    /// Another index of the same channel is not covered by the curve.
    #[test]
    fn overridden_writes_ignores_an_unanimated_index() {
        let before = json!({"objects": {"a": {"location": [0.0, 0.0, 0.0], "fcurves": [{"data_path": "location", "index": 2, "keys": 3, "digest": 1}]}}});
        let after = json!({"objects": {"a": {"location": [5.0, 0.0, 0.0], "fcurves": [{"data_path": "location", "index": 2, "keys": 3, "digest": 1}]}}});
        let diff = compute_digest_diff(&before, &after);
        assert!(super::overridden_writes(&diff, &after).is_empty());
    }

    /// Keying the channel in the same run is the fix, not the bug: not reported.
    #[test]
    fn overridden_writes_allows_write_then_key() {
        let before = json!({"objects": {"a": {"location": [0.0, 0.0, 0.0], "fcurves": []}}});
        let after = json!({"objects": {"a": {"location": [0.0, 0.0, 9.0], "fcurves": [{"data_path": "location", "index": 2, "keys": 1, "digest": 7}]}}});
        let diff = compute_digest_diff(&before, &after);
        assert!(super::overridden_writes(&diff, &after).is_empty());
    }

    /// A driven custom property reports the driver.
    #[test]
    fn overridden_writes_reports_a_driven_custom_property() {
        let curve = json!([{"data_path": "[\"rot\"]", "index": 0, "expression": "v", "is_simple": true, "is_valid": true}]);
        let before = json!({"objects": {"c": {"custom_props": {"rot": 180.0}, "drivers": curve}}});
        let after = json!({"objects": {"c": {"custom_props": {"rot": 42.0}, "drivers": curve}}});
        let diff = compute_digest_diff(&before, &after);
        let overridden = super::overridden_writes(&diff, &after);
        assert_eq!(overridden.len(), 1, "{overridden:?}");
        assert_eq!(overridden[0]["field"], json!("custom_props.rot"));
        assert_eq!(overridden[0]["overridden_by"], json!("driver"));
    }

    /// An object the run created cannot have had a curve before it: nothing to report.
    #[test]
    fn overridden_writes_ignores_new_objects() {
        let before = json!({"objects": {}});
        let after = json!({"objects": {"n": {"location": [1.0, 2.0, 3.0], "fcurves": [{"data_path": "location", "index": 2, "keys": 2, "digest": 3}]}}});
        let diff = compute_digest_diff(&before, &after);
        assert!(super::overridden_writes(&diff, &after).is_empty());
    }
}
