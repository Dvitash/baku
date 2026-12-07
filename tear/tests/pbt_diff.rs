//! P-DIFF: native properties of the rich scene-state diff
//! (ba_commands::diff::compute_digest_diff).
//!
//! The documents here are shaped exactly like the ones the C producer
//! ba_scene_state_digest_json writes: scene_name, frame_range, objects and
//! materials; every object carries type, object data, location/rotation_euler/scale,
//! parent, modifiers, constraints, material slots, the render-visibility properties that are
//! away from their default, custom props, drivers and fcurves; every material carries nodes,
//! links and digest. A generator covers
//! all of it, and a second generator edits exactly one field of one object,
//! material or scene field at a time.
//!
//! Covered ids: P-DIFF-1, P-DIFF-2, P-DIFF-3, P-DIFF-4.

use ba_commands::diff::compute_digest_diff;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use tear_pbt::prelude::*;

// ---------------------------------------------------------------------------
// Realistic digest generator
// ---------------------------------------------------------------------------

/// Object type names from the shim's object_type_name.
const OBJECT_TYPES: [&str; 7] = [
    "MESH", "EMPTY", "ARMATURE", "CAMERA", "LIGHT", "CURVE", "FONT",
];
const OBJECT_NAMES: [&str; 9] = [
    "Cube",
    "Camera",
    "Chin",
    "Rig",
    "Controls",
    "BoilEmpty",
    "Alpha",
    "Beta",
    "Gamma",
];
const MATERIAL_NAMES: [&str; 5] = ["ash", "steel", "matte", "skin", "glossy"];
/// The render-visibility properties the producer lists in `visibility`, with the value it
/// writes (a property only appears there when it is away from its default).
const VISIBILITY_PROPS: [(&str, bool); 11] = [
    ("visible_camera", false),
    ("visible_diffuse", false),
    ("visible_glossy", false),
    ("visible_transmission", false),
    ("visible_volume_scatter", false),
    ("visible_shadow", false),
    ("is_holdout", true),
    ("is_shadow_catcher", true),
    ("hide_probe_volume", true),
    ("hide_probe_sphere", true),
    ("hide_probe_plane", true),
];
/// Few object data names, so independent documents share data and renames occur.
const DATA_NAMES: [&str; 3] = ["Cube", "Mesh", "Light"];
const MODIFIER_NAMES: [&str; 5] = ["Subdivision", "Bevel", "Armature", "Displace", "Solidify"];
const CONSTRAINT_NAMES: [&str; 4] = ["Copy Location", "Track To", "Limit Rotation", "Child Of"];
const PROP_NAMES: [&str; 6] = ["jaw_open", "blink", "count", "tag", "twist", "glow"];
const DRIVER_PATHS: [&str; 3] = ["location", "rotation_euler", "scale"];
const EXPRESSIONS: [&str; 4] = ["frame*1.37", "floor((frame-1)/2)*2.0", "0.0", "var+1"];

fn object_name_gen() -> Gen<String> {
    r#gen::frequency([
        (8, r#gen::constant_from(OBJECT_NAMES).map(str::to_string)),
        (1, r#gen::alphanumeric().min_len(1).max_len(6)),
    ])
}

fn material_name_gen() -> Gen<String> {
    r#gen::frequency([
        (8, r#gen::constant_from(MATERIAL_NAMES).map(str::to_string)),
        (1, r#gen::alphanumeric().min_len(1).max_len(6)),
    ])
}

fn object_type_gen() -> Gen<String> {
    r#gen::constant_from(OBJECT_TYPES).map(str::to_string)
}

fn prop_name_gen() -> Gen<String> {
    r#gen::constant_from(PROP_NAMES).map(str::to_string)
}

fn modifier_name_gen() -> Gen<String> {
    r#gen::constant_from(MODIFIER_NAMES).map(str::to_string)
}

fn constraint_name_gen() -> Gen<String> {
    r#gen::constant_from(CONSTRAINT_NAMES).map(str::to_string)
}

fn driver_path_gen() -> Gen<String> {
    r#gen::constant_from(DRIVER_PATHS).map(str::to_string)
}

fn expression_gen() -> Gen<String> {
    r#gen::constant_from(EXPRESSIONS).map(str::to_string)
}

fn scene_name_gen() -> Gen<String> {
    r#gen::constant_from(["Scene", "Scene.001", "main"]).map(str::to_string)
}

/// A coordinate as the digest formatter writes it: a finite JSON number.
fn coord_gen() -> Gen<f64> {
    r#gen::f64_range(-8.0..=8.0).map(|v| (v * 1000.0).round() / 1000.0)
}

fn vec3_gen() -> Gen<Value> {
    r#gen::tuple((coord_gen(), coord_gen(), coord_gen())).map(|(x, y, z)| json!([x, y, z]))
}

fn parent_gen() -> Gen<Value> {
    r#gen::option(object_name_gen()).map(|parent| parent.map_or(Value::Null, Value::String))
}

fn slot_gen() -> Gen<Option<String>> {
    r#gen::option(material_name_gen())
}

fn slot_list_gen() -> Gen<Value> {
    r#gen::vec(slot_gen(), 0..=3).map(|slots| {
        Value::Array(
            slots
                .into_iter()
                .map(|slot| slot.map_or(Value::Null, Value::String))
                .collect(),
        )
    })
}

fn name_list_gen(names: &'static [&'static str], max: usize) -> Gen<Value> {
    r#gen::vec(
        r#gen::constant_from(names).map(|name| (*name).to_string()),
        0..=max,
    )
    .map(|items| {
        let mut seen = BTreeSet::new();
        Value::Array(
            items
                .into_iter()
                .filter(|name| seen.insert(name.clone()))
                .map(Value::String)
                .collect(),
        )
    })
}

/// A custom property value: the C producer only emits int, float, bool and
/// string ID properties.
fn prop_value_gen() -> Gen<Value> {
    r#gen::one_of([
        r#gen::i64_range(-100..=100).map(|n| json!(n)),
        coord_gen().map(|f| json!(f)),
        r#gen::bool().map(Value::Bool),
        r#gen::constant_from(["hero", "idle", "left", "right"])
            .map(|s| Value::String(s.to_string())),
    ])
}

fn custom_props_gen() -> Gen<Value> {
    r#gen::btree_map(prop_name_gen(), prop_value_gen(), 0..=4).map(|props| {
        let mut object = Map::new();
        for (name, value) in props {
            object.insert(name, value);
        }
        Value::Object(object)
    })
}

/// `visibility`: the properties switched away from their default, usually none.
fn visibility_gen() -> Gen<Value> {
    r#gen::vec(r#gen::usize_range(0..=VISIBILITY_PROPS.len() - 1), 0..=3).map(|picks| {
        let mut object = Map::new();
        for pick in picks {
            let (name, away) = VISIBILITY_PROPS[pick];
            object.insert(name.to_string(), Value::Bool(away));
        }
        Value::Object(object)
    })
}

fn driver_gen() -> Gen<Value> {
    r#gen::tuple((
        driver_path_gen(),
        r#gen::i64_range(0..=2),
        expression_gen(),
        r#gen::bool(),
        r#gen::bool(),
    ))
    .map(|(data_path, index, expression, is_simple, is_valid)| {
        json!({
            "data_path": data_path,
            "index": index,
            "expression": expression,
            "is_simple": is_simple,
            "is_valid": is_valid,
        })
    })
}

fn fcurve_gen() -> Gen<Value> {
    r#gen::tuple((
        driver_path_gen(),
        r#gen::i64_range(0..=2),
        r#gen::u32_range(0..=240),
        r#gen::u64_range(0..=u64::MAX),
    ))
    .map(|(data_path, index, keys, digest)| {
        json!({"data_path": data_path, "index": index, "keys": keys, "digest": digest})
    })
}

/// The diff keys curves by data_path + index, and Blender never holds two
/// curves for the same channel, so generated lists hold distinct channels.
fn dedupe_curves(items: Vec<Value>) -> Value {
    let mut seen = BTreeSet::new();
    Value::Array(
        items
            .into_iter()
            .filter(|item| seen.insert(curve_key(item)))
            .collect(),
    )
}

fn drivers_gen() -> Gen<Value> {
    r#gen::vec(driver_gen(), 0..=3).map(dedupe_curves)
}

fn fcurves_gen() -> Gen<Value> {
    r#gen::vec(fcurve_gen(), 0..=3).map(dedupe_curves)
}

fn data_gen() -> Gen<Value> {
    r#gen::frequency([
        (3, r#gen::constant_from(DATA_NAMES).map(|name| json!(name))),
        (1, r#gen::constant(Value::Null)),
    ])
}

fn object_gen() -> Gen<Value> {
    r#gen::tuple((
        r#gen::tuple((
            object_type_gen(),
            data_gen(),
            vec3_gen(),
            vec3_gen(),
            vec3_gen(),
        )),
        r#gen::tuple((
            parent_gen(),
            name_list_gen(&MODIFIER_NAMES, 3),
            name_list_gen(&CONSTRAINT_NAMES, 2),
            slot_list_gen(),
        )),
        r#gen::tuple((
            custom_props_gen(),
            drivers_gen(),
            fcurves_gen(),
            visibility_gen(),
        )),
    ))
    .map(
        |(
            (ty, data, location, rotation_euler, scale),
            (parent, modifiers, constraints, materials),
            (custom_props, drivers, fcurves, visibility),
        )| {
            let mut object = Map::new();
            object.insert("type".to_string(), Value::String(ty));
            object.insert("data".to_string(), data);
            object.insert("location".to_string(), location);
            object.insert("rotation_euler".to_string(), rotation_euler);
            object.insert("scale".to_string(), scale);
            object.insert("parent".to_string(), parent);
            object.insert("modifiers".to_string(), modifiers);
            object.insert("constraints".to_string(), constraints);
            object.insert("materials".to_string(), materials);
            object.insert("visibility".to_string(), visibility);
            object.insert("custom_props".to_string(), custom_props);
            object.insert("drivers".to_string(), drivers);
            object.insert("fcurves".to_string(), fcurves);
            Value::Object(object)
        },
    )
}

fn material_gen() -> Gen<Value> {
    r#gen::tuple((
        r#gen::u32_range(0..=8),
        r#gen::u32_range(0..=12),
        r#gen::u64_range(0..=u64::MAX),
    ))
    .map(|(nodes, links, digest)| json!({"nodes": nodes, "links": links, "digest": digest}))
}

fn frame_range_gen() -> Gen<Value> {
    r#gen::tuple((r#gen::i64_range(-5..=10), r#gen::i64_range(1..=500)))
        .map(|(start, end)| json!([start, end]))
}

fn digest_gen() -> Gen<Value> {
    r#gen::tuple((
        scene_name_gen(),
        frame_range_gen(),
        r#gen::btree_map(object_name_gen(), object_gen(), 0..=5),
        r#gen::btree_map(material_name_gen(), material_gen(), 0..=4),
    ))
    .map(|(scene_name, frame_range, objects, materials)| {
        let mut doc = Map::new();
        doc.insert("scene_name".to_string(), Value::String(scene_name));
        doc.insert("frame_range".to_string(), frame_range);
        doc.insert(
            "objects".to_string(),
            Value::Object(objects.into_iter().collect()),
        );
        doc.insert(
            "materials".to_string(),
            Value::Object(materials.into_iter().collect()),
        );
        Value::Object(doc)
    })
}

// ---------------------------------------------------------------------------
// One-field edits
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Edit {
    SetType {
        object: String,
        ty: String,
    },
    SetVec3 {
        object: String,
        field: &'static str,
        axis: usize,
        value: f64,
    },
    SetParent {
        object: String,
        parent: Option<String>,
    },
    ListSet {
        object: String,
        field: &'static str,
        index: usize,
        name: String,
    },
    ListPush {
        object: String,
        field: &'static str,
        name: String,
    },
    ListRemove {
        object: String,
        field: &'static str,
        index: usize,
    },
    SlotSet {
        object: String,
        index: usize,
        slot: Option<String>,
    },
    SlotPush {
        object: String,
        slot: Option<String>,
    },
    SlotRemove {
        object: String,
        index: usize,
    },
    /// One render-visibility property set to or cleared from the `visibility` map.
    VisSet {
        object: String,
        prop: usize,
        away: bool,
    },
    PropSet {
        object: String,
        prop: String,
        value: Value,
    },
    PropRemove {
        object: String,
        prop: String,
    },
    DriverSet {
        object: String,
        index: usize,
        field: &'static str,
        value: Value,
    },
    DriverPush {
        object: String,
        driver: Value,
    },
    DriverRemove {
        object: String,
        index: usize,
    },
    FcurveSet {
        object: String,
        index: usize,
        field: &'static str,
        value: Value,
    },
    FcurvePush {
        object: String,
        fcurve: Value,
    },
    FcurveRemove {
        object: String,
        index: usize,
    },
    SceneName {
        name: String,
    },
    FrameRange {
        index: usize,
        value: i64,
    },
    MatCount {
        material: String,
        field: &'static str,
        value: i64,
    },
    MatDigest {
        material: String,
        value: u64,
    },
    ObjectPush {
        name: String,
        object: Value,
    },
    ObjectRemove {
        name: String,
    },
    MaterialPush {
        name: String,
        material: Value,
    },
    MaterialRemove {
        name: String,
    },
}

/// Where a single-field edit must show up in the diff.
#[derive(Clone, Debug)]
enum Target {
    ObjectField {
        object: String,
        field: String,
        before: Value,
        after: Value,
    },
    SceneField {
        field: String,
        before: Value,
        after: Value,
    },
    MaterialField {
        material: String,
        field: String,
        before: Value,
        after: Value,
    },
    ObjectAdded {
        name: String,
    },
    ObjectRemoved {
        name: String,
    },
    MaterialAdded {
        name: String,
    },
    MaterialRemoved {
        name: String,
    },
}

impl Target {
    fn label(&self) -> String {
        match self {
            // Count by field kind: custom_props.<name>, drivers.<channel> and
            // fcurves.<channel> fold into their kind.
            Target::ObjectField { field, .. } => {
                let kind = field.split('.').next().unwrap_or(field);
                format!("object.{kind}")
            }
            Target::SceneField { field, .. } => format!("scene.{field}"),
            Target::MaterialField { field, .. } => format!("material.{field}"),
            Target::ObjectAdded { .. } => "object.added".to_string(),
            Target::ObjectRemoved { .. } => "object.removed".to_string(),
            Target::MaterialAdded { .. } => "material.added".to_string(),
            Target::MaterialRemoved { .. } => "material.removed".to_string(),
        }
    }
}

#[derive(Clone, Debug)]
struct Scenario {
    before: Value,
    after: Value,
    target: Target,
}

// ---------------------------------------------------------------------------
// Digest accessors and small value helpers
// ---------------------------------------------------------------------------

fn objects(doc: &Value) -> &Map<String, Value> {
    doc.get("objects")
        .and_then(Value::as_object)
        .expect("digest has an objects map")
}

fn materials(doc: &Value) -> &Map<String, Value> {
    doc.get("materials")
        .and_then(Value::as_object)
        .expect("digest has a materials map")
}

fn objects_mut(doc: &mut Value) -> &mut Map<String, Value> {
    doc.get_mut("objects")
        .and_then(Value::as_object_mut)
        .expect("digest has an objects map")
}

fn materials_mut(doc: &mut Value) -> &mut Map<String, Value> {
    doc.get_mut("materials")
        .and_then(Value::as_object_mut)
        .expect("digest has a materials map")
}

fn object_mut<'a>(doc: &'a mut Value, name: &str) -> &'a mut Map<String, Value> {
    objects_mut(doc)
        .get_mut(name)
        .and_then(Value::as_object_mut)
        .expect("edited object exists")
}

fn object_count(doc: &Value) -> usize {
    objects(doc).len()
}

fn material_count(doc: &Value) -> usize {
    materials(doc).len()
}

fn curve_key(item: &Value) -> String {
    let data_path = item
        .get("data_path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let index = item.get("index").and_then(Value::as_i64).unwrap_or(-1);
    if index >= 0 {
        format!("{data_path}[{index}]")
    } else {
        data_path.to_string()
    }
}

fn next_number(value: &Value) -> Value {
    match value {
        Value::Number(number) => {
            if let Some(unsigned) = number.as_u64() {
                json!(unsigned.wrapping_add(1))
            } else if let Some(signed) = number.as_i64() {
                json!(signed.wrapping_add(1))
            } else if let Some(float) = number.as_f64() {
                json!(float + 1.0)
            } else {
                json!(0)
            }
        }
        Value::Bool(flag) => Value::Bool(!flag),
        Value::String(text) => Value::String(format!("({text}) + 1.0")),
        _ => json!(0),
    }
}

/// Equal as the digest can tell them apart: the producer writes a float with a
/// whole value like an integer (3.0 as 3), so numbers compare by value.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) if x.is_f64() || y.is_f64() => {
            x.as_f64() == y.as_f64()
        }
        _ => a == b,
    }
}

fn changed_value(old: &Value, wanted: Value) -> Value {
    if same_value(old, &wanted) {
        next_number(old)
    } else {
        wanted
    }
}

fn unique_list_name(items: &[Value], base: &str) -> String {
    if !items.iter().any(|item| item.as_str() == Some(base)) {
        return base.to_string();
    }
    let mut suffix = 1;
    loop {
        let candidate = format!("{base}.{suffix:03}");
        if !items
            .iter()
            .any(|item| item.as_str() == Some(candidate.as_str()))
        {
            return candidate;
        }
        suffix += 1;
    }
}

fn unique_list_name_excluding(items: &[Value], skip: usize, base: &str) -> String {
    let taken = |name: &str| {
        items
            .iter()
            .enumerate()
            .any(|(index, item)| index != skip && item.as_str() == Some(name))
    };
    if !taken(base) {
        return base.to_string();
    }
    let mut suffix = 1;
    loop {
        let candidate = format!("{base}.{suffix:03}");
        if !taken(candidate.as_str()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn unique_curve(items: &[Value], base: &Value) -> Value {
    let mut candidate = base.clone();
    let mut suffix = 0usize;
    loop {
        let key = curve_key(&candidate);
        if !items.iter().any(|item| curve_key(item) == key) {
            return candidate;
        }
        suffix += 1;
        let object = candidate.as_object_mut().expect("curve is an object");
        if suffix > 8 {
            object.insert(
                "data_path".to_string(),
                Value::String(format!("delta_{suffix}")),
            );
        } else {
            object.insert("index".to_string(), json!(suffix as i64));
        }
    }
}

fn unique_object_name(keys: &Map<String, Value>, base: &str) -> String {
    if !keys.contains_key(base) {
        return base.to_string();
    }
    let mut suffix = 1;
    loop {
        let candidate = format!("{base}.{suffix:03}");
        if !keys.contains_key(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}
/// Applies one edit to a digest and returns the edited digest plus where the
/// change must be reported. Every edit is guaranteed to change the digest.
fn apply_edit(before: &Value, edit: &Edit) -> (Value, Target) {
    let mut after = before.clone();
    let target = match edit {
        Edit::SetType { object, ty } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get("type").cloned().unwrap_or(Value::Null);
            let mut new = Value::String(ty.clone());
            if old == new {
                let alternative = OBJECT_TYPES.iter().find(|name| **name != ty.as_str());
                new = Value::String(alternative.expect("another object type").to_string());
            }
            fields.insert("type".to_string(), new.clone());
            Target::ObjectField {
                object: object.clone(),
                field: "type".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::SetVec3 {
            object,
            field,
            axis,
            value,
        } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get(*field).cloned().unwrap_or(Value::Null);
            let array = fields
                .get_mut(*field)
                .and_then(Value::as_array_mut)
                .expect("transform is an array");
            let index = (*axis).min(array.len() - 1);
            let mut new = json!(*value);
            if same_value(&array[index], &new) {
                new = next_number(&array[index]);
            }
            array[index] = new;
            let new = Value::Array(array.clone());
            Target::ObjectField {
                object: object.clone(),
                field: (*field).to_string(),
                before: old,
                after: new,
            }
        }
        Edit::SetParent { object, parent } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get("parent").cloned().unwrap_or(Value::Null);
            let mut new = parent
                .as_ref()
                .map_or(Value::Null, |name| Value::String(name.clone()));
            if old == new {
                new = if old.is_null() {
                    Value::String(if object == "Rig" { "Cube" } else { "Rig" }.to_string())
                } else {
                    Value::Null
                };
            }
            fields.insert("parent".to_string(), new.clone());
            Target::ObjectField {
                object: object.clone(),
                field: "parent".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::ListSet {
            object,
            field,
            index,
            name,
        } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get(*field).cloned().unwrap_or(Value::Null);
            let array = fields
                .get_mut(*field)
                .and_then(Value::as_array_mut)
                .expect("list field is an array");
            if !array.is_empty() {
                let position = (*index) % array.len();
                let base = if array[position].as_str() == Some(name.as_str()) {
                    format!("{name}.001")
                } else {
                    name.clone()
                };
                let unique = unique_list_name_excluding(array, position, &base);
                array[position] = Value::String(unique);
            }
            let new = Value::Array(array.clone());
            Target::ObjectField {
                object: object.clone(),
                field: (*field).to_string(),
                before: old,
                after: new,
            }
        }
        Edit::ListPush {
            object,
            field,
            name,
        } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get(*field).cloned().unwrap_or(Value::Null);
            let array = fields
                .get_mut(*field)
                .and_then(Value::as_array_mut)
                .expect("list field is an array");
            let unique = unique_list_name(array, name);
            array.push(Value::String(unique));
            let new = Value::Array(array.clone());
            Target::ObjectField {
                object: object.clone(),
                field: (*field).to_string(),
                before: old,
                after: new,
            }
        }
        Edit::ListRemove {
            object,
            field,
            index,
        } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get(*field).cloned().unwrap_or(Value::Null);
            let array = fields
                .get_mut(*field)
                .and_then(Value::as_array_mut)
                .expect("list field is an array");
            if !array.is_empty() {
                let position = (*index) % array.len();
                array.remove(position);
            }
            let new = Value::Array(array.clone());
            Target::ObjectField {
                object: object.clone(),
                field: (*field).to_string(),
                before: old,
                after: new,
            }
        }
        Edit::SlotSet {
            object,
            index,
            slot,
        } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get("materials").cloned().unwrap_or(Value::Null);
            let array = fields
                .get_mut("materials")
                .and_then(Value::as_array_mut)
                .expect("material slots are an array");
            if !array.is_empty() {
                let position = (*index) % array.len();
                let mut new = slot
                    .as_ref()
                    .map_or(Value::Null, |name| Value::String(name.clone()));
                if array[position] == new {
                    new = if array[position].is_null() {
                        Value::String("matte".to_string())
                    } else {
                        Value::Null
                    };
                }
                array[position] = new;
            }
            let new = Value::Array(array.clone());
            Target::ObjectField {
                object: object.clone(),
                field: "materials".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::SlotPush { object, slot } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get("materials").cloned().unwrap_or(Value::Null);
            let array = fields
                .get_mut("materials")
                .and_then(Value::as_array_mut)
                .expect("material slots are an array");
            array.push(
                slot.as_ref()
                    .map_or(Value::Null, |name| Value::String(name.clone())),
            );
            let new = Value::Array(array.clone());
            Target::ObjectField {
                object: object.clone(),
                field: "materials".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::SlotRemove { object, index } => {
            let fields = object_mut(&mut after, object);
            let old = fields.get("materials").cloned().unwrap_or(Value::Null);
            let array = fields
                .get_mut("materials")
                .and_then(Value::as_array_mut)
                .expect("material slots are an array");
            if !array.is_empty() {
                let position = (*index) % array.len();
                array.remove(position);
            }
            let new = Value::Array(array.clone());
            Target::ObjectField {
                object: object.clone(),
                field: "materials".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::VisSet { object, prop, away } => {
            let (name, default_away) = VISIBILITY_PROPS[(*prop) % VISIBILITY_PROPS.len()];
            let fields = object_mut(&mut after, object);
            let old = fields.get("visibility").cloned().unwrap_or(Value::Null);
            let map = fields
                .get_mut("visibility")
                .and_then(Value::as_object_mut)
                .expect("visibility is an object");
            // Setting it writes the away-from-default value; clearing it drops the key.
            let present = map.contains_key(name);
            if *away && !present {
                map.insert(name.to_string(), Value::Bool(default_away));
            } else {
                map.remove(name);
                if !*away && !present {
                    // Already at its default: set it instead, so this is always an edit.
                    map.insert(name.to_string(), Value::Bool(default_away));
                }
            }
            let new = fields.get("visibility").cloned().unwrap_or(Value::Null);
            Target::ObjectField {
                object: object.clone(),
                field: "visibility".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::PropSet {
            object,
            prop,
            value,
        } => {
            let fields = object_mut(&mut after, object);
            let props = fields
                .get_mut("custom_props")
                .and_then(Value::as_object_mut)
                .expect("custom_props is an object");
            let old = props.get(prop).cloned().unwrap_or(Value::Null);
            let new = changed_value(&old, value.clone());
            props.insert(prop.clone(), new.clone());
            Target::ObjectField {
                object: object.clone(),
                field: format!("custom_props.{prop}"),
                before: old,
                after: new,
            }
        }
        Edit::PropRemove { object, prop } => {
            let fields = object_mut(&mut after, object);
            let props = fields
                .get_mut("custom_props")
                .and_then(Value::as_object_mut)
                .expect("custom_props is an object");
            let old = props.remove(prop).unwrap_or(Value::Null);
            Target::ObjectField {
                object: object.clone(),
                field: format!("custom_props.{prop}"),
                before: old,
                after: Value::Null,
            }
        }
        Edit::DriverSet {
            object,
            index,
            field,
            value,
        } => {
            let fields = object_mut(&mut after, object);
            let curves = fields
                .get_mut("drivers")
                .and_then(Value::as_array_mut)
                .expect("drivers is an array");
            let position = (*index) % curves.len();
            let old_curve = curves[position].clone();
            {
                let curve = curves[position]
                    .as_object_mut()
                    .expect("driver is an object");
                let old = curve.get(*field).cloned().unwrap_or(Value::Null);
                let new = if *field == "expression" {
                    let wanted = value.as_str().unwrap_or("0.0");
                    if old.as_str() == Some(wanted) {
                        Value::String(format!("({}) + 1.0", old.as_str().unwrap_or("0.0")))
                    } else {
                        Value::String(wanted.to_string())
                    }
                } else {
                    let wanted = value.as_bool().unwrap_or(true);
                    if old == Value::Bool(wanted) {
                        Value::Bool(!wanted)
                    } else {
                        Value::Bool(wanted)
                    }
                };
                curve.insert((*field).to_string(), new);
            }
            let new_curve = curves[position].clone();
            Target::ObjectField {
                object: object.clone(),
                field: format!("drivers.{}", curve_key(&new_curve)),
                before: old_curve,
                after: new_curve,
            }
        }
        Edit::DriverPush { object, driver } => {
            let fields = object_mut(&mut after, object);
            let curves = fields
                .get_mut("drivers")
                .and_then(Value::as_array_mut)
                .expect("drivers is an array");
            let new_curve = unique_curve(curves, driver);
            curves.push(new_curve.clone());
            Target::ObjectField {
                object: object.clone(),
                field: format!("drivers.{}", curve_key(&new_curve)),
                before: Value::Null,
                after: new_curve,
            }
        }
        Edit::DriverRemove { object, index } => {
            let fields = object_mut(&mut after, object);
            let curves = fields
                .get_mut("drivers")
                .and_then(Value::as_array_mut)
                .expect("drivers is an array");
            let position = (*index) % curves.len();
            let old_curve = curves.remove(position);
            Target::ObjectField {
                object: object.clone(),
                field: format!("drivers.{}", curve_key(&old_curve)),
                before: old_curve,
                after: Value::Null,
            }
        }
        Edit::FcurveSet {
            object,
            index,
            field,
            value,
        } => {
            let fields = object_mut(&mut after, object);
            let curves = fields
                .get_mut("fcurves")
                .and_then(Value::as_array_mut)
                .expect("fcurves is an array");
            let position = (*index) % curves.len();
            let old_curve = curves[position].clone();
            {
                let curve = curves[position]
                    .as_object_mut()
                    .expect("fcurve is an object");
                let old = curve.get(*field).cloned().unwrap_or(Value::Null);
                let new = if same_value(&old, value) {
                    next_number(&old)
                } else {
                    value.clone()
                };
                curve.insert((*field).to_string(), new);
            }
            let new_curve = curves[position].clone();
            Target::ObjectField {
                object: object.clone(),
                field: format!("fcurves.{}", curve_key(&new_curve)),
                before: old_curve,
                after: new_curve,
            }
        }
        Edit::FcurvePush { object, fcurve } => {
            let fields = object_mut(&mut after, object);
            let curves = fields
                .get_mut("fcurves")
                .and_then(Value::as_array_mut)
                .expect("fcurves is an array");
            let new_curve = unique_curve(curves, fcurve);
            curves.push(new_curve.clone());
            Target::ObjectField {
                object: object.clone(),
                field: format!("fcurves.{}", curve_key(&new_curve)),
                before: Value::Null,
                after: new_curve,
            }
        }
        Edit::FcurveRemove { object, index } => {
            let fields = object_mut(&mut after, object);
            let curves = fields
                .get_mut("fcurves")
                .and_then(Value::as_array_mut)
                .expect("fcurves is an array");
            let position = (*index) % curves.len();
            let old_curve = curves.remove(position);
            Target::ObjectField {
                object: object.clone(),
                field: format!("fcurves.{}", curve_key(&old_curve)),
                before: old_curve,
                after: Value::Null,
            }
        }
        Edit::SceneName { name } => {
            let old = after.get("scene_name").cloned().unwrap_or(Value::Null);
            let mut new = Value::String(name.clone());
            if old == new {
                new = Value::String(format!("{name}.001"));
            }
            after["scene_name"] = new.clone();
            Target::SceneField {
                field: "scene_name".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::FrameRange { index, value } => {
            let old = after.get("frame_range").cloned().unwrap_or(Value::Null);
            if let Some(array) = after.get_mut("frame_range").and_then(Value::as_array_mut)
                && !array.is_empty()
            {
                let position = (*index).min(array.len() - 1);
                let mut new = json!(*value);
                if array[position] == new {
                    new = next_number(&array[position]);
                }
                array[position] = new;
            }
            let new = after.get("frame_range").cloned().unwrap_or(Value::Null);
            Target::SceneField {
                field: "frame_range".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::MatCount {
            material,
            field,
            value,
        } => {
            let all = materials_mut(&mut after);
            let fields = all
                .get_mut(material)
                .and_then(Value::as_object_mut)
                .expect("material exists");
            let old = fields.get(*field).cloned().unwrap_or(Value::Null);
            let new = changed_value(&old, json!(*value));
            fields.insert((*field).to_string(), new.clone());
            Target::MaterialField {
                material: material.clone(),
                field: (*field).to_string(),
                before: old,
                after: new,
            }
        }
        Edit::MatDigest { material, value } => {
            let all = materials_mut(&mut after);
            let fields = all
                .get_mut(material)
                .and_then(Value::as_object_mut)
                .expect("material exists");
            let old = fields.get("digest").cloned().unwrap_or(Value::Null);
            let new = changed_value(&old, json!(*value));
            fields.insert("digest".to_string(), new.clone());
            Target::MaterialField {
                material: material.clone(),
                field: "digest".to_string(),
                before: old,
                after: new,
            }
        }
        Edit::ObjectPush { name, object } => {
            let all = objects_mut(&mut after);
            let name = unique_object_name(all, name);
            all.insert(name.clone(), object.clone());
            Target::ObjectAdded { name }
        }
        Edit::ObjectRemove { name } => {
            let all = objects_mut(&mut after);
            all.remove(name).expect("removed object exists");
            Target::ObjectRemoved { name: name.clone() }
        }
        Edit::MaterialPush { name, material } => {
            let all = materials_mut(&mut after);
            let name = unique_object_name(all, name);
            all.insert(name.clone(), material.clone());
            Target::MaterialAdded { name }
        }
        Edit::MaterialRemove { name } => {
            let all = materials_mut(&mut after);
            all.remove(name).expect("removed material exists");
            Target::MaterialRemoved { name: name.clone() }
        }
    };

    (after, target)
}

// ---------------------------------------------------------------------------
// Edit generator
// ---------------------------------------------------------------------------

fn list_field_objects(doc: &Value, field: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (name, object) in objects(doc) {
        let non_empty = object
            .get(field)
            .and_then(Value::as_array)
            .is_some_and(|array| !array.is_empty());
        if non_empty {
            out.push(name.clone());
        }
    }
    out
}

fn prop_candidates(doc: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, object) in objects(doc) {
        if let Some(props) = object.get("custom_props").and_then(Value::as_object) {
            for prop in props.keys() {
                out.push((name.clone(), prop.clone()));
            }
        }
    }
    out
}

fn edit_gen(before: &Value) -> Gen<Edit> {
    let mut branches: Vec<(u32, Gen<Edit>)> = Vec::new();
    let object_names: Vec<String> = objects(before).keys().cloned().collect();
    let material_names: Vec<String> = materials(before).keys().cloned().collect();

    if !object_names.is_empty() {
        let names = r#gen::constant_from(object_names.clone());

        branches.push((
            3,
            r#gen::tuple((names.clone(), object_type_gen()))
                .map(|(object, ty)| Edit::SetType { object, ty }),
        ));
        for field in ["location", "rotation_euler", "scale"] {
            branches.push((
                2,
                r#gen::tuple((names.clone(), r#gen::usize_range(0..=2), coord_gen())).map(
                    move |(object, axis, value)| Edit::SetVec3 {
                        object,
                        field,
                        axis,
                        value,
                    },
                ),
            ));
        }
        branches.push((
            2,
            r#gen::tuple((names.clone(), r#gen::option(object_name_gen())))
                .map(|(object, parent)| Edit::SetParent { object, parent }),
        ));

        branches.push((
            2,
            r#gen::tuple((names.clone(), modifier_name_gen())).map(|(object, name)| {
                Edit::ListPush {
                    object,
                    field: "modifiers",
                    name,
                }
            }),
        ));
        branches.push((
            2,
            r#gen::tuple((names.clone(), constraint_name_gen())).map(|(object, name)| {
                Edit::ListPush {
                    object,
                    field: "constraints",
                    name,
                }
            }),
        ));

        let modifier_objects = list_field_objects(before, "modifiers");
        if !modifier_objects.is_empty() {
            let with_modifiers = r#gen::constant_from(modifier_objects);
            branches.push((
                2,
                r#gen::tuple((
                    with_modifiers.clone(),
                    modifier_name_gen(),
                    r#gen::usize_range(0..=4),
                ))
                .map(|(object, name, index)| Edit::ListSet {
                    object,
                    field: "modifiers",
                    index,
                    name,
                }),
            ));
            branches.push((
                2,
                r#gen::tuple((with_modifiers, r#gen::usize_range(0..=4))).map(|(object, index)| {
                    Edit::ListRemove {
                        object,
                        field: "modifiers",
                        index,
                    }
                }),
            ));
        }

        let constraint_objects = list_field_objects(before, "constraints");
        if !constraint_objects.is_empty() {
            let with_constraints = r#gen::constant_from(constraint_objects);
            branches.push((
                2,
                r#gen::tuple((
                    with_constraints.clone(),
                    constraint_name_gen(),
                    r#gen::usize_range(0..=4),
                ))
                .map(|(object, name, index)| Edit::ListSet {
                    object,
                    field: "constraints",
                    index,
                    name,
                }),
            ));
            branches.push((
                2,
                r#gen::tuple((with_constraints, r#gen::usize_range(0..=4))).map(
                    |(object, index)| Edit::ListRemove {
                        object,
                        field: "constraints",
                        index,
                    },
                ),
            ));
        }

        branches.push((
            2,
            r#gen::tuple((names.clone(), slot_gen()))
                .map(|(object, slot)| Edit::SlotPush { object, slot }),
        ));
        let slot_objects = list_field_objects(before, "materials");
        if !slot_objects.is_empty() {
            let with_slots = r#gen::constant_from(slot_objects);
            branches.push((
                2,
                r#gen::tuple((with_slots.clone(), slot_gen(), r#gen::usize_range(0..=4))).map(
                    |(object, slot, index)| Edit::SlotSet {
                        object,
                        index,
                        slot,
                    },
                ),
            ));
            branches.push((
                2,
                r#gen::tuple((with_slots, r#gen::usize_range(0..=4)))
                    .map(|(object, index)| Edit::SlotRemove { object, index }),
            ));
        }

        branches.push((
            2,
            r#gen::tuple((
                names.clone(),
                r#gen::usize_range(0..=VISIBILITY_PROPS.len() - 1),
                r#gen::bool(),
            ))
            .map(|(object, prop, away)| Edit::VisSet { object, prop, away }),
        ));

        branches.push((
            2,
            r#gen::tuple((names.clone(), prop_name_gen(), prop_value_gen())).map(
                |(object, prop, value)| Edit::PropSet {
                    object,
                    prop,
                    value,
                },
            ),
        ));
        let prop_candidates = prop_candidates(before);
        if !prop_candidates.is_empty() {
            branches.push((
                2,
                r#gen::constant_from(prop_candidates)
                    .map(|(object, prop)| Edit::PropRemove { object, prop }),
            ));
        }

        let driver_objects = list_field_objects(before, "drivers");
        if !driver_objects.is_empty() {
            let with_drivers = r#gen::constant_from(driver_objects);
            branches.push((
                2,
                r#gen::tuple((
                    with_drivers.clone(),
                    r#gen::usize_range(0..=6),
                    expression_gen(),
                ))
                .map(|(object, index, expression)| Edit::DriverSet {
                    object,
                    index,
                    field: "expression",
                    value: Value::String(expression),
                }),
            ));
            branches.push((
                2,
                r#gen::tuple((
                    with_drivers.clone(),
                    r#gen::usize_range(0..=6),
                    r#gen::bool(),
                ))
                .map(|(object, index, value)| Edit::DriverSet {
                    object,
                    index,
                    field: "is_simple",
                    value: Value::Bool(value),
                }),
            ));
            branches.push((
                2,
                r#gen::tuple((
                    with_drivers.clone(),
                    r#gen::usize_range(0..=6),
                    r#gen::bool(),
                ))
                .map(|(object, index, value)| Edit::DriverSet {
                    object,
                    index,
                    field: "is_valid",
                    value: Value::Bool(value),
                }),
            ));
            branches.push((
                2,
                r#gen::tuple((with_drivers, r#gen::usize_range(0..=6)))
                    .map(|(object, index)| Edit::DriverRemove { object, index }),
            ));
        }
        branches.push((
            1,
            r#gen::tuple((names.clone(), driver_gen()))
                .map(|(object, driver)| Edit::DriverPush { object, driver }),
        ));

        let fcurve_objects = list_field_objects(before, "fcurves");
        if !fcurve_objects.is_empty() {
            let with_fcurves = r#gen::constant_from(fcurve_objects);
            branches.push((
                2,
                r#gen::tuple((
                    with_fcurves.clone(),
                    r#gen::usize_range(0..=6),
                    r#gen::u32_range(0..=400),
                ))
                .map(|(object, index, keys)| Edit::FcurveSet {
                    object,
                    index,
                    field: "keys",
                    value: json!(keys),
                }),
            ));
            branches.push((
                2,
                r#gen::tuple((
                    with_fcurves.clone(),
                    r#gen::usize_range(0..=6),
                    r#gen::u64_range(0..=u64::MAX),
                ))
                .map(|(object, index, digest)| Edit::FcurveSet {
                    object,
                    index,
                    field: "digest",
                    value: json!(digest),
                }),
            ));
            branches.push((
                2,
                r#gen::tuple((with_fcurves, r#gen::usize_range(0..=6)))
                    .map(|(object, index)| Edit::FcurveRemove { object, index }),
            ));
        }
        branches.push((
            1,
            r#gen::tuple((names.clone(), fcurve_gen()))
                .map(|(object, fcurve)| Edit::FcurvePush { object, fcurve }),
        ));

        branches.push((
            1,
            r#gen::tuple((object_name_gen(), object_gen()))
                .map(|(name, object)| Edit::ObjectPush { name, object }),
        ));
        branches.push((
            1,
            r#gen::constant_from(object_names.clone()).map(|name| Edit::ObjectRemove { name }),
        ));
    }

    branches.push((2, scene_name_gen().map(|name| Edit::SceneName { name })));
    branches.push((
        2,
        r#gen::tuple((r#gen::usize_range(0..=1), r#gen::i64_range(1..=400)))
            .map(|(index, value)| Edit::FrameRange { index, value }),
    ));

    if !material_names.is_empty() {
        let mats = r#gen::constant_from(material_names.clone());
        branches.push((
            2,
            r#gen::tuple((mats.clone(), r#gen::i64_range(0..=12))).map(|(material, value)| {
                Edit::MatCount {
                    material,
                    field: "nodes",
                    value,
                }
            }),
        ));
        branches.push((
            2,
            r#gen::tuple((mats.clone(), r#gen::i64_range(0..=12))).map(|(material, value)| {
                Edit::MatCount {
                    material,
                    field: "links",
                    value,
                }
            }),
        ));
        // materials.<name>.digest is emitted by the producer but not diffed
        // today; the dedicated property below covers that gap.
        branches.push((
            1,
            r#gen::constant_from(material_names.clone()).map(|name| Edit::MaterialRemove { name }),
        ));
    }
    branches.push((
        1,
        r#gen::tuple((material_name_gen(), material_gen()))
            .map(|(name, material)| Edit::MaterialPush { name, material }),
    ));

    r#gen::frequency(branches)
}

// ---------------------------------------------------------------------------
// Assertions
// ---------------------------------------------------------------------------

/// Renames the diff must report: a before-only and an after-only name pair up
/// when each is the other's single candidate under `same`.
fn expected_renames(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
    same: fn(&Value, &Value) -> bool,
) -> BTreeSet<(String, String)> {
    let gone: Vec<&String> = before.keys().filter(|n| !after.contains_key(*n)).collect();
    let new: Vec<&String> = after.keys().filter(|n| !before.contains_key(*n)).collect();
    let mut pairs = BTreeSet::new();
    for old in &gone {
        let matches: Vec<&&String> = new
            .iter()
            .filter(|n| same(&before[*old], &after[**n]))
            .collect();
        if let [only] = matches[..] {
            let claims = gone
                .iter()
                .filter(|o| same(&before[**o], &after[*only]))
                .count();
            if claims == 1 {
                pairs.insert(((*old).clone(), (*only).clone()));
            }
        }
    }
    pairs
}

/// Objects are the same datablock when they share non-null data, type, parent
/// and material slots.
fn same_object(old: &Value, new: &Value) -> bool {
    old["data"].is_string()
        && old["data"] == new["data"]
        && old["type"] == new["type"]
        && old["parent"] == new["parent"]
        && old["materials"] == new["materials"]
}

/// Materials are the same datablock only when identical.
fn same_material(old: &Value, new: &Value) -> bool {
    old == new
}

fn rename_set(value: &Value) -> BTreeSet<(String, String)> {
    value
        .as_array()
        .expect("renamed is an array")
        .iter()
        .map(|pair| {
            (
                pair["before"].as_str().expect("before name").to_string(),
                pair["after"].as_str().expect("after name").to_string(),
            )
        })
        .collect()
}

fn check_summary(diff: &Value, before: &Value, after: &Value) {
    let before_objects = objects(before);
    let after_objects = objects(after);
    let before_materials = materials(before);
    let after_materials = materials(after);

    let renamed = rename_set(&diff["renamed"]);
    assert_eq!(
        renamed,
        expected_renames(before_objects, after_objects, same_object),
        "renamed objects disagree with the documents; diff={diff}"
    );
    let materials_renamed = rename_set(&diff["materials"]["renamed"]);
    assert_eq!(
        materials_renamed,
        expected_renames(before_materials, after_materials, same_material),
        "renamed materials disagree with the documents; diff={diff}"
    );

    let added: BTreeSet<&str> = diff["added"]
        .as_array()
        .expect("added is an array")
        .iter()
        .map(|name| name.as_str().expect("object name"))
        .collect();
    let removed: BTreeSet<&str> = diff["removed"]
        .as_array()
        .expect("removed is an array")
        .iter()
        .map(|name| name.as_str().expect("object name"))
        .collect();
    let expected_added: BTreeSet<&str> = after_objects
        .keys()
        .filter(|name| !before_objects.contains_key(*name))
        .filter(|name| !renamed.iter().any(|(_, new)| new == *name))
        .map(String::as_str)
        .collect();
    let expected_removed: BTreeSet<&str> = before_objects
        .keys()
        .filter(|name| !after_objects.contains_key(*name))
        .filter(|name| !renamed.iter().any(|(old, _)| old == *name))
        .map(String::as_str)
        .collect();
    assert_eq!(
        added, expected_added,
        "added objects disagree with the documents; diff={diff}"
    );
    assert_eq!(
        removed, expected_removed,
        "removed objects disagree with the documents; diff={diff}"
    );

    let modified = diff["modified"].as_object().expect("modified is an object");
    for name in modified.keys() {
        assert!(
            (before_objects.contains_key(name) && after_objects.contains_key(name))
                || renamed.iter().any(|(_, new)| new == name),
            "modified object {name} is neither present in both documents nor renamed; diff={diff}"
        );
    }
    let renamed_modified = renamed
        .iter()
        .filter(|(_, new)| modified.contains_key(new))
        .count();
    let unchanged = before_objects
        .keys()
        .filter(|name| after_objects.contains_key(*name) && !modified.contains_key(*name))
        .count();
    assert!(renamed_modified <= modified.len());
    assert_eq!(
        diff["unchanged"].as_u64().expect("unchanged count") as usize,
        unchanged,
        "unchanged object count disagrees with the documents; diff={diff}"
    );

    let field_changes: usize = modified
        .values()
        .map(|fields| fields.as_object().map_or(0, |fields| fields.len()))
        .sum();

    let material_diff = diff["materials"]
        .as_object()
        .expect("materials diff is an object");
    let materials_added: BTreeSet<&str> = material_diff["added"]
        .as_array()
        .expect("material added is an array")
        .iter()
        .map(|name| name.as_str().expect("material name"))
        .collect();
    let materials_removed: BTreeSet<&str> = material_diff["removed"]
        .as_array()
        .expect("material removed is an array")
        .iter()
        .map(|name| name.as_str().expect("material name"))
        .collect();
    let expected_materials_added: BTreeSet<&str> = after_materials
        .keys()
        .filter(|name| !before_materials.contains_key(*name))
        .filter(|name| !materials_renamed.iter().any(|(_, new)| new == *name))
        .map(String::as_str)
        .collect();
    let expected_materials_removed: BTreeSet<&str> = before_materials
        .keys()
        .filter(|name| !after_materials.contains_key(*name))
        .filter(|name| !materials_renamed.iter().any(|(old, _)| old == *name))
        .map(String::as_str)
        .collect();
    assert_eq!(
        materials_added, expected_materials_added,
        "added materials disagree with the documents; diff={diff}"
    );
    assert_eq!(
        materials_removed, expected_materials_removed,
        "removed materials disagree with the documents; diff={diff}"
    );

    let materials_modified = material_diff["modified"]
        .as_object()
        .expect("material modified is an object");
    for name in materials_modified.keys() {
        assert!(
            before_materials.contains_key(name) && after_materials.contains_key(name),
            "modified material {name} is not present in both documents; diff={diff}"
        );
    }
    let materials_unchanged = before_materials
        .keys()
        .filter(|name| {
            after_materials.contains_key(*name) && !materials_modified.contains_key(*name)
        })
        .count();
    assert_eq!(
        material_diff["unchanged"]
            .as_u64()
            .expect("material unchanged count") as usize,
        materials_unchanged,
        "unchanged material count disagrees with the documents; diff={diff}"
    );
    let material_field_changes: usize = materials_modified
        .values()
        .map(|fields| fields.as_object().map_or(0, |fields| fields.len()))
        .sum();

    let scene_field_changes = diff
        .get("scene")
        .and_then(Value::as_object)
        .map_or(0, |scene| scene.len());

    let expected = json!({
        "objects_before": before_objects.len(),
        "objects_after": after_objects.len(),
        "objects_added": added.len(),
        "objects_removed": removed.len(),
        "objects_renamed": renamed.len(),
        "objects_modified": modified.len(),
        "materials_added": materials_added.len(),
        "materials_removed": materials_removed.len(),
        "materials_renamed": materials_renamed.len(),
        "materials_modified": materials_modified.len(),
        "field_changes": field_changes,
        "material_field_changes": material_field_changes,
        "total_changes": added.len()
            + removed.len()
            + renamed.len()
            + field_changes
            + materials_added.len()
            + materials_removed.len()
            + materials_renamed.len()
            + material_field_changes
            + scene_field_changes,
    });
    assert_eq!(
        diff["summary"], expected,
        "summary disagrees with the lists; diff={diff}"
    );
}

fn check_scenario(scenario: &Scenario) {
    let before = &scenario.before;
    let after = &scenario.after;
    let diff = compute_digest_diff(before, after);
    check_summary(&diff, before, after);

    let objects_before = object_count(before);
    let objects_after = object_count(after);
    let materials_before = material_count(before);
    let materials_after = material_count(after);

    match &scenario.target {
        Target::ObjectField {
            object,
            field,
            before: old,
            after: new,
        } => {
            assert_eq!(objects_after, objects_before);
            assert_eq!(materials_after, materials_before);
            assert_eq!(
                diff["added"],
                json!([]),
                "unexpected added objects; diff={diff}"
            );
            assert_eq!(
                diff["removed"],
                json!([]),
                "unexpected removed objects; diff={diff}"
            );
            assert_eq!(
                diff["unchanged"],
                json!(objects_before - 1),
                "a one-field edit must leave the other objects unchanged; diff={diff}"
            );
            assert_eq!(
                diff["materials"]["unchanged"],
                json!(materials_before),
                "an object edit must not touch materials; diff={diff}"
            );
            assert_eq!(
                diff["materials"]["added"],
                json!([]),
                "unexpected added materials; diff={diff}"
            );
            assert_eq!(
                diff["materials"]["removed"],
                json!([]),
                "unexpected removed materials; diff={diff}"
            );
            assert!(
                diff.get("scene").is_none(),
                "unexpected scene changes; diff={diff}"
            );

            let modified = diff["modified"].as_object().expect("modified is an object");
            let names: Vec<&str> = modified.keys().map(String::as_str).collect();
            assert_eq!(
                names,
                vec![object.as_str()],
                "edit {object}.{field} must be reported at exactly that object; diff={diff}"
            );
            let fields = modified[object.as_str()]
                .as_object()
                .expect("modified fields is an object");
            let field_names: Vec<&str> = fields.keys().map(String::as_str).collect();
            assert_eq!(
                field_names,
                vec![field.as_str()],
                "edit {object}.{field} must be reported at exactly that field; diff={diff}"
            );
            let expected = json!({"before": old, "after": new});
            assert_eq!(
                fields.get(field.as_str()),
                Some(&expected),
                "edit {object}.{field} reported the wrong before/after; diff={diff}"
            );
        }
        Target::SceneField {
            field,
            before: old,
            after: new,
        } => {
            assert_eq!(objects_after, objects_before);
            assert_eq!(materials_after, materials_before);
            assert_eq!(
                diff["added"],
                json!([]),
                "unexpected added objects; diff={diff}"
            );
            assert_eq!(
                diff["removed"],
                json!([]),
                "unexpected removed objects; diff={diff}"
            );
            assert_eq!(
                diff["modified"],
                json!({}),
                "unexpected object changes; diff={diff}"
            );
            assert_eq!(diff["unchanged"], json!(objects_before));
            assert_eq!(diff["materials"]["modified"], json!({}));
            assert_eq!(diff["materials"]["unchanged"], json!(materials_before));

            let scene = diff
                .get("scene")
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("scene field {field} was not reported; diff={diff}"));
            let fields: Vec<&str> = scene.keys().map(String::as_str).collect();
            assert_eq!(
                fields,
                vec![field.as_str()],
                "edit {field} must be reported at exactly that scene field; diff={diff}"
            );
            let expected = json!({"before": old, "after": new});
            assert_eq!(
                scene.get(field.as_str()),
                Some(&expected),
                "scene field {field} reported the wrong before/after; diff={diff}"
            );
        }
        Target::MaterialField {
            material,
            field,
            before: old,
            after: new,
        } => {
            assert_eq!(objects_after, objects_before);
            assert_eq!(materials_after, materials_before);
            assert_eq!(
                diff["added"],
                json!([]),
                "unexpected added objects; diff={diff}"
            );
            assert_eq!(
                diff["removed"],
                json!([]),
                "unexpected removed objects; diff={diff}"
            );
            assert_eq!(
                diff["modified"],
                json!({}),
                "a material edit must not modify objects; diff={diff}"
            );
            assert_eq!(diff["unchanged"], json!(objects_before));
            assert!(
                diff.get("scene").is_none(),
                "unexpected scene changes; diff={diff}"
            );
            assert_eq!(
                diff["materials"]["added"],
                json!([]),
                "unexpected added materials; diff={diff}"
            );
            assert_eq!(
                diff["materials"]["removed"],
                json!([]),
                "unexpected removed materials; diff={diff}"
            );
            let modified = diff["materials"]["modified"]
                .as_object()
                .expect("material modified is an object");
            let names: Vec<&str> = modified.keys().map(String::as_str).collect();
            assert_eq!(
                names,
                vec![material.as_str()],
                "edit {material}.{field} must be reported at exactly that material; diff={diff}"
            );
            let fields = modified[material.as_str()]
                .as_object()
                .expect("material fields is an object");
            let field_names: Vec<&str> = fields.keys().map(String::as_str).collect();
            assert_eq!(
                field_names,
                vec![field.as_str()],
                "edit {material}.{field} must be reported at exactly that field; diff={diff}"
            );
            let expected = json!({"before": old, "after": new});
            assert_eq!(
                fields.get(field.as_str()),
                Some(&expected),
                "edit {material}.{field} reported the wrong before/after; diff={diff}"
            );
            assert_eq!(
                diff["materials"]["unchanged"],
                json!(materials_before - 1),
                "a one-field material edit must leave the other materials unchanged; diff={diff}"
            );
        }
        Target::ObjectAdded { name } => {
            assert_eq!(objects_after, objects_before + 1);
            assert_eq!(materials_after, materials_before);
            assert_eq!(
                diff["added"],
                json!([name.as_str()]),
                "added object missing; diff={diff}"
            );
            assert_eq!(
                diff["removed"],
                json!([]),
                "unexpected removed objects; diff={diff}"
            );
            assert_eq!(
                diff["modified"],
                json!({}),
                "unexpected object changes; diff={diff}"
            );
            assert_eq!(diff["unchanged"], json!(objects_before));
            assert_eq!(diff["materials"]["unchanged"], json!(materials_before));
            assert_eq!(diff["materials"]["added"], json!([]));
            assert_eq!(diff["materials"]["removed"], json!([]));
            assert!(
                diff.get("scene").is_none(),
                "unexpected scene changes; diff={diff}"
            );
        }
        Target::ObjectRemoved { name } => {
            assert_eq!(objects_after, objects_before - 1);
            assert_eq!(materials_after, materials_before);
            assert_eq!(
                diff["added"],
                json!([]),
                "unexpected added objects; diff={diff}"
            );
            assert_eq!(
                diff["removed"],
                json!([name.as_str()]),
                "removed object missing; diff={diff}"
            );
            assert_eq!(
                diff["modified"],
                json!({}),
                "unexpected object changes; diff={diff}"
            );
            assert_eq!(diff["unchanged"], json!(objects_before - 1));
            assert_eq!(diff["materials"]["unchanged"], json!(materials_before));
            assert_eq!(diff["materials"]["added"], json!([]));
            assert_eq!(diff["materials"]["removed"], json!([]));
            assert!(
                diff.get("scene").is_none(),
                "unexpected scene changes; diff={diff}"
            );
        }
        Target::MaterialAdded { name } => {
            assert_eq!(objects_after, objects_before);
            assert_eq!(materials_after, materials_before + 1);
            assert_eq!(diff["added"], json!([]));
            assert_eq!(diff["removed"], json!([]));
            assert_eq!(diff["modified"], json!({}));
            assert_eq!(diff["unchanged"], json!(objects_before));
            assert_eq!(
                diff["materials"]["added"],
                json!([name.as_str()]),
                "added material missing; diff={diff}"
            );
            assert_eq!(
                diff["materials"]["removed"],
                json!([]),
                "unexpected removed materials; diff={diff}"
            );
            assert_eq!(diff["materials"]["modified"], json!({}));
            assert_eq!(diff["materials"]["unchanged"], json!(materials_before));
            assert!(
                diff.get("scene").is_none(),
                "unexpected scene changes; diff={diff}"
            );
        }
        Target::MaterialRemoved { name } => {
            assert_eq!(objects_after, objects_before);
            assert_eq!(materials_after, materials_before - 1);
            assert_eq!(diff["added"], json!([]));
            assert_eq!(diff["removed"], json!([]));
            assert_eq!(diff["modified"], json!({}));
            assert_eq!(diff["unchanged"], json!(objects_before));
            assert_eq!(
                diff["materials"]["added"],
                json!([]),
                "unexpected added materials; diff={diff}"
            );
            assert_eq!(
                diff["materials"]["removed"],
                json!([name.as_str()]),
                "removed material missing; diff={diff}"
            );
            assert_eq!(diff["materials"]["modified"], json!({}));
            assert_eq!(diff["materials"]["unchanged"], json!(materials_before - 1));
            assert!(
                diff.get("scene").is_none(),
                "unexpected scene changes; diff={diff}"
            );
        }
    }
}

/// diff(a, b) and diff(b, a) must be exact inverses: added <-> removed,
/// before <-> after, and the summary symmetric.
fn check_inverse(before: &Value, after: &Value) {
    let forward = compute_digest_diff(before, after);
    let backward = compute_digest_diff(after, before);
    check_summary(&forward, before, after);
    check_summary(&backward, after, before);

    assert_eq!(
        name_set(&forward["added"]),
        name_set(&backward["removed"]),
        "added must be the inverse removed; forward={forward} backward={backward}"
    );
    assert_eq!(
        name_set(&forward["removed"]),
        name_set(&backward["added"]),
        "removed must be the inverse added; forward={forward} backward={backward}"
    );
    assert_eq!(forward["unchanged"], backward["unchanged"]);
    let forward_renamed = rename_set(&forward["renamed"]);
    let swapped: BTreeSet<(String, String)> = rename_set(&backward["renamed"])
        .into_iter()
        .map(|(old, new)| (new, old))
        .collect();
    assert_eq!(
        forward_renamed, swapped,
        "renamed must be the inverse renamed; forward={forward} backward={backward}"
    );
    assert_eq!(
        rename_set(&forward["materials"]["renamed"]),
        rename_set(&backward["materials"]["renamed"])
            .into_iter()
            .map(|(old, new)| (new, old))
            .collect(),
        "material renamed must be the inverse renamed; forward={forward} backward={backward}"
    );

    let forward_modified = forward["modified"].as_object().expect("modified");
    let backward_modified = backward["modified"].as_object().expect("modified");
    assert_eq!(forward_modified.len(), backward_modified.len());
    for (object, fields) in forward_modified {
        // A renamed object is listed under its live name in each direction.
        let reverse_name = forward_renamed
            .iter()
            .find(|(_, new)| new == object)
            .map_or(object, |(old, _)| old);
        let reverse_fields = backward_modified
            .get(reverse_name)
            .and_then(Value::as_object)
            .unwrap_or_else(|| {
                panic!(
                    "object {object} is modified in one direction only; forward={forward} backward={backward}"
                )
            });
        let fields = fields.as_object().expect("field map");
        assert_eq!(
            fields.len(),
            reverse_fields.len(),
            "object {object} has different fields in each direction"
        );
        for (field, change) in fields {
            let reverse = reverse_fields.get(field.as_str()).unwrap_or_else(|| {
                panic!(
                    "{object}.{field} is reported in one direction only; forward={forward} backward={backward}"
                )
            });
            let expected = json!({
                "before": reverse["after"].clone(),
                "after": reverse["before"].clone(),
            });
            assert_eq!(
                change, &expected,
                "{object}.{field} is not the inverse change; forward={forward} backward={backward}"
            );
        }
    }

    let forward_materials = forward["materials"].as_object().expect("materials");
    let backward_materials = backward["materials"].as_object().expect("materials");
    assert_eq!(
        name_set(&forward_materials["added"]),
        name_set(&backward_materials["removed"]),
        "material added must be the inverse removed; forward={forward} backward={backward}"
    );
    assert_eq!(
        name_set(&forward_materials["removed"]),
        name_set(&backward_materials["added"]),
        "material removed must be the inverse added; forward={forward} backward={backward}"
    );
    assert_eq!(
        forward_materials["unchanged"],
        backward_materials["unchanged"]
    );
    let forward_modified = forward_materials["modified"]
        .as_object()
        .expect("material modified");
    let backward_modified = backward_materials["modified"]
        .as_object()
        .expect("material modified");
    assert_eq!(forward_modified.len(), backward_modified.len());
    for (material, fields) in forward_modified {
        let reverse_fields = backward_modified
            .get(material)
            .and_then(Value::as_object)
            .unwrap_or_else(|| {
                panic!(
                    "material {material} is modified in one direction only; forward={forward} backward={backward}"
                )
            });
        let fields = fields.as_object().expect("field map");
        assert_eq!(fields.len(), reverse_fields.len());
        for (field, change) in fields {
            let reverse = reverse_fields.get(field.as_str()).unwrap_or_else(|| {
                panic!("material {material}.{field} is reported in one direction only")
            });
            let expected = json!({
                "before": reverse["after"].clone(),
                "after": reverse["before"].clone(),
            });
            assert_eq!(
                change, &expected,
                "material {material}.{field} is not the inverse change; forward={forward} backward={backward}"
            );
        }
    }

    let forward_scene = forward.get("scene").and_then(Value::as_object);
    let backward_scene = backward.get("scene").and_then(Value::as_object);
    assert_eq!(forward_scene.is_some(), backward_scene.is_some());
    if let (Some(forward_scene), Some(backward_scene)) = (forward_scene, backward_scene) {
        assert_eq!(forward_scene.len(), backward_scene.len());
        for (field, change) in forward_scene {
            let reverse = backward_scene
                .get(field.as_str())
                .unwrap_or_else(|| panic!("scene field {field} is reported in one direction only"));
            let expected = json!({
                "before": reverse["after"].clone(),
                "after": reverse["before"].clone(),
            });
            assert_eq!(
                change, &expected,
                "scene.{field} is not the inverse change; forward={forward} backward={backward}"
            );
        }
    }

    let forward_summary = forward["summary"].as_object().expect("summary");
    let backward_summary = backward["summary"].as_object().expect("summary");
    assert_eq!(
        forward_summary["objects_before"],
        backward_summary["objects_after"]
    );
    assert_eq!(
        forward_summary["objects_after"],
        backward_summary["objects_before"]
    );
    assert_eq!(
        forward_summary["objects_added"],
        backward_summary["objects_removed"]
    );
    assert_eq!(
        forward_summary["objects_removed"],
        backward_summary["objects_added"]
    );
    assert_eq!(
        forward_summary["materials_added"],
        backward_summary["materials_removed"]
    );
    assert_eq!(
        forward_summary["materials_removed"],
        backward_summary["materials_added"]
    );
    for key in [
        "objects_renamed",
        "materials_renamed",
        "objects_modified",
        "materials_modified",
        "field_changes",
        "material_field_changes",
        "total_changes",
    ] {
        assert_eq!(
            forward_summary[key], backward_summary[key],
            "summary.{key} must be symmetric"
        );
    }
}

// ---------------------------------------------------------------------------
// Order independence helpers
// ---------------------------------------------------------------------------

/// How to reorder the keys of every JSON object in a digest: optionally
/// reverse, then stable-sort the entries by sort keys drawn cyclically from
/// `keys`. Shrinks toward the original order (no reverse, all keys equal).
#[derive(Clone, Debug)]
struct KeyOrder {
    reverse: bool,
    keys: Vec<u32>,
}

fn key_order_gen() -> Gen<KeyOrder> {
    r#gen::tuple((
        r#gen::bool(),
        r#gen::vec(r#gen::u32_range(0..=1000), 0..=16),
    ))
    .map(|(reverse, keys)| KeyOrder { reverse, keys })
}

/// Rebuilds every JSON object with its keys permuted by `order` (arrays keep
/// their order: list order is meaningful in the digest). Object order and key
/// order are not part of the diff contract.
fn permute_key_order(value: &Value, order: &KeyOrder) -> Value {
    fn walk(value: &Value, order: &KeyOrder, next: &mut usize) -> Value {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                if order.reverse {
                    entries.reverse();
                }
                let mut keyed: Vec<(u32, usize, &String, &Value)> = entries
                    .into_iter()
                    .enumerate()
                    .map(|(position, (key, value))| {
                        let sort_key = if order.keys.is_empty() {
                            0
                        } else {
                            order.keys[(*next + position) % order.keys.len()]
                        };
                        (sort_key, position, key, value)
                    })
                    .collect();
                *next += keyed.len();
                keyed.sort_by_key(|(sort_key, position, _, _)| (*sort_key, *position));
                let mut out = Map::new();
                for (_, _, key, value) in keyed {
                    out.insert(key.clone(), walk(value, order, next));
                }
                Value::Object(out)
            }
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| walk(item, order, next)).collect())
            }
            other => other.clone(),
        }
    }
    walk(value, order, &mut 0)
}

/// The diff's added/removed name lists are sets: sort them so a comparison
/// does not depend on the order the diff happens to list them in.
fn normalize_name_lists(diff: &Value) -> Value {
    let mut out = diff.clone();
    let sort = |list: &mut Value| {
        if let Some(items) = list.as_array_mut() {
            items.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        }
    };
    for key in ["added", "removed"] {
        if let Some(list) = out.get_mut(key) {
            sort(list);
        }
        if let Some(list) = out.get_mut("materials").and_then(|m| m.get_mut(key)) {
            sort(list);
        }
    }
    out
}

fn name_set(list: &Value) -> BTreeSet<String> {
    list.as_array()
        .expect("name list is an array")
        .iter()
        .map(|name| name.as_str().expect("name").to_string())
        .collect()
}

/// Structural JSON equality that ignores object key order.
fn json_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, left)| right.get(key).is_some_and(|right| json_equal(left, right)))
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| json_equal(left, right))
        }
        _ => left == right,
    }
}

// ---------------------------------------------------------------------------
// A hand-written rich scene for pinned examples
// ---------------------------------------------------------------------------

fn rich_digest() -> Value {
    json!({
        "scene_name": "Scene",
        "frame_range": [1, 250],
        "objects": {
            "Cube": {
                "type": "MESH",
                "location": [0.0, 0.0, 0.0],
                "rotation_euler": [0.0, 0.0, 0.0],
                "scale": [1.0, 1.0, 1.0],
                "parent": null,
                "modifiers": ["Subdivision", "Bevel"],
                "constraints": ["Copy Location"],
                "materials": ["ash", null],
                "visibility": {},
                "custom_props": {"jaw_open": 0.25, "blink": false, "count": 3, "tag": "hero"},
                "drivers": [{"data_path": "location", "index": 0, "expression": "frame*1.37", "is_simple": true, "is_valid": true}],
                "fcurves": [{"data_path": "location", "index": 0, "keys": 27, "digest": 123456789}]
            },
            "Rig": {
                "type": "ARMATURE",
                "location": [0.0, 0.0, 0.0],
                "rotation_euler": [0.0, 0.0, 0.0],
                "scale": [1.0, 1.0, 1.0],
                "parent": null,
                "modifiers": [],
                "constraints": [],
                "materials": [],
                "visibility": {"visible_camera": false},
                "custom_props": {},
                "drivers": [],
                "fcurves": []
            },
            "Chin": {
                "type": "EMPTY",
                "location": [0.0, 1.0, 0.0],
                "rotation_euler": [0.0, 0.0, 0.0],
                "scale": [1.0, 1.0, 1.0],
                "parent": "Rig",
                "modifiers": [],
                "constraints": [],
                "materials": [],
                "visibility": {},
                "custom_props": {},
                "drivers": [],
                "fcurves": []
            }
        },
        "materials": {
            "ash": {"nodes": 2, "links": 1, "digest": 111},
            "steel": {"nodes": 1, "links": 0, "digest": 222}
        }
    })
}

fn inserted_object() -> Value {
    json!({
        "type": "EMPTY",
        "location": [1.0, 2.0, 3.0],
        "rotation_euler": [0.0, 0.0, 0.0],
        "scale": [1.0, 1.0, 1.0],
        "parent": null,
        "modifiers": [],
        "constraints": [],
        "materials": [],
        "visibility": {},
        "custom_props": {},
        "drivers": [],
        "fcurves": []
    })
}

/// One pinned scenario for every field kind, so a run checks all of them even
/// when the random branch weight would skip one.
fn rich_examples() -> Vec<Scenario> {
    let edits = vec![
        Edit::SetType {
            object: "Cube".to_string(),
            ty: "CAMERA".to_string(),
        },
        Edit::SetVec3 {
            object: "Cube".to_string(),
            field: "location",
            axis: 1,
            value: 2.5,
        },
        Edit::SetVec3 {
            object: "Cube".to_string(),
            field: "rotation_euler",
            axis: 2,
            value: 0.75,
        },
        Edit::SetVec3 {
            object: "Cube".to_string(),
            field: "scale",
            axis: 0,
            value: 2.0,
        },
        Edit::SetParent {
            object: "Chin".to_string(),
            parent: None,
        },
        Edit::SetParent {
            object: "Cube".to_string(),
            parent: Some("Rig".to_string()),
        },
        Edit::ListPush {
            object: "Cube".to_string(),
            field: "modifiers",
            name: "Armature".to_string(),
        },
        Edit::ListSet {
            object: "Cube".to_string(),
            field: "modifiers",
            index: 0,
            name: "Displace".to_string(),
        },
        Edit::ListRemove {
            object: "Cube".to_string(),
            field: "modifiers",
            index: 1,
        },
        Edit::ListPush {
            object: "Cube".to_string(),
            field: "constraints",
            name: "Track To".to_string(),
        },
        Edit::ListSet {
            object: "Cube".to_string(),
            field: "constraints",
            index: 0,
            name: "Limit Rotation".to_string(),
        },
        Edit::ListRemove {
            object: "Cube".to_string(),
            field: "constraints",
            index: 0,
        },
        Edit::SlotPush {
            object: "Cube".to_string(),
            slot: Some("steel".to_string()),
        },
        Edit::SlotSet {
            object: "Cube".to_string(),
            index: 0,
            slot: Some("matte".to_string()),
        },
        Edit::SlotSet {
            object: "Cube".to_string(),
            index: 0,
            slot: None,
        },
        Edit::SlotRemove {
            object: "Cube".to_string(),
            index: 1,
        },
        // visible_shadow switched off and on again: the field the digest used to omit.
        Edit::VisSet {
            object: "Cube".to_string(),
            prop: 5,
            away: true,
        },
        Edit::VisSet {
            object: "Cube".to_string(),
            prop: 5,
            away: false,
        },
        Edit::PropSet {
            object: "Cube".to_string(),
            prop: "jaw_open".to_string(),
            value: json!(0.75),
        },
        Edit::PropSet {
            object: "Cube".to_string(),
            prop: "fresh".to_string(),
            value: json!(1),
        },
        Edit::PropRemove {
            object: "Cube".to_string(),
            prop: "blink".to_string(),
        },
        Edit::DriverSet {
            object: "Cube".to_string(),
            index: 0,
            field: "expression",
            value: Value::String("floor(frame/2)*2.0".to_string()),
        },
        Edit::DriverSet {
            object: "Cube".to_string(),
            index: 0,
            field: "is_simple",
            value: Value::Bool(false),
        },
        Edit::DriverSet {
            object: "Cube".to_string(),
            index: 0,
            field: "is_valid",
            value: Value::Bool(false),
        },
        Edit::DriverPush {
            object: "Cube".to_string(),
            driver: json!({"data_path": "rotation_euler", "index": 2, "expression": "0.0", "is_simple": true, "is_valid": true}),
        },
        Edit::DriverRemove {
            object: "Cube".to_string(),
            index: 0,
        },
        Edit::FcurveSet {
            object: "Cube".to_string(),
            index: 0,
            field: "keys",
            value: json!(40),
        },
        Edit::FcurveSet {
            object: "Cube".to_string(),
            index: 0,
            field: "digest",
            value: json!(999),
        },
        Edit::FcurvePush {
            object: "Cube".to_string(),
            fcurve: json!({"data_path": "scale", "index": 0, "keys": 4, "digest": 555}),
        },
        Edit::FcurveRemove {
            object: "Cube".to_string(),
            index: 0,
        },
        Edit::SceneName {
            name: "Scene.001".to_string(),
        },
        Edit::FrameRange {
            index: 1,
            value: 300,
        },
        Edit::MatCount {
            material: "ash".to_string(),
            field: "nodes",
            value: 3,
        },
        Edit::MatCount {
            material: "ash".to_string(),
            field: "links",
            value: 2,
        },
        Edit::ObjectPush {
            name: "NewEmpty".to_string(),
            object: inserted_object(),
        },
        Edit::ObjectRemove {
            name: "Rig".to_string(),
        },
        Edit::MaterialPush {
            name: "matte".to_string(),
            material: json!({"nodes": 0, "links": 0, "digest": 0}),
        },
        Edit::MaterialRemove {
            name: "steel".to_string(),
        },
    ];

    let base = rich_digest();
    edits
        .into_iter()
        .map(|edit| {
            let (after, target) = apply_edit(&base, &edit);
            Scenario {
                before: base.clone(),
                after,
                target,
            }
        })
        .collect()
}

/// A random digest with at least one material plus a one-field edit of one
/// material's digest (what renaming a node does in the producer).
fn material_digest_scenario_gen() -> Gen<Scenario> {
    digest_gen()
        .filter(|doc| !materials(doc).is_empty())
        .flat_map(|before| {
            let names: Vec<String> = materials(&before).keys().cloned().collect();
            r#gen::tuple((r#gen::constant_from(names), r#gen::u64_range(0..=u64::MAX))).map(
                move |(material, value)| {
                    let (after, target) = apply_edit(&before, &Edit::MatDigest { material, value });
                    Scenario {
                        before: before.clone(),
                        after,
                        target,
                    }
                },
            )
        })
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

/// P-DIFF-1: diff(a, a) reports nothing added, removed or modified.
#[tear_pbt::test]
fn p_diff_1_self_diff_is_empty() {
    property(digest_gen(), |_cx, digest| {
        let diff = compute_digest_diff(&digest, &digest);
        assert_eq!(
            diff["added"],
            json!([]),
            "diff(a, a) added objects; diff={diff}"
        );
        assert_eq!(
            diff["removed"],
            json!([]),
            "diff(a, a) removed objects; diff={diff}"
        );
        assert_eq!(
            diff["modified"],
            json!({}),
            "diff(a, a) modified objects; diff={diff}"
        );
        assert_eq!(
            diff["unchanged"],
            json!(object_count(&digest)),
            "diff(a, a) unchanged count; diff={diff}"
        );
        assert_eq!(
            diff["materials"]["added"],
            json!([]),
            "diff(a, a) added materials; diff={diff}"
        );
        assert_eq!(
            diff["materials"]["removed"],
            json!([]),
            "diff(a, a) removed materials; diff={diff}"
        );
        assert_eq!(
            diff["materials"]["modified"],
            json!({}),
            "diff(a, a) modified materials; diff={diff}"
        );
        assert_eq!(
            diff["materials"]["unchanged"],
            json!(material_count(&digest)),
            "diff(a, a) unchanged material count; diff={diff}"
        );
        assert!(
            diff.get("scene").is_none(),
            "diff(a, a) reported scene changes; diff={diff}"
        );
        check_summary(&diff, &digest, &digest);
    })
    .runs(500)
    .check();
}

/// A random digest plus one random single-field edit of it.
fn scenario_gen() -> Gen<Scenario> {
    digest_gen().flat_map(|before| {
        edit_gen(&before).map(move |edit| {
            let (after, target) = apply_edit(&before, &edit);
            Scenario {
                before: before.clone(),
                after,
                target,
            }
        })
    })
}

/// Pairs of digests: unrelated ones (many changes at once, shared names from
/// small pools) and near ones (one edit apart, including material digests).
fn digest_pair_gen() -> Gen<(Value, Value)> {
    r#gen::one_of([
        r#gen::tuple((digest_gen(), digest_gen())),
        scenario_gen().map(|scenario| (scenario.before, scenario.after)),
        material_digest_scenario_gen().map(|scenario| (scenario.before, scenario.after)),
    ])
}

/// P-DIFF-2: diff(a, b) is the inverse of diff(b, a).
#[tear_pbt::test]
fn p_diff_2_inverse() {
    property(digest_pair_gen(), |_cx, (before, after)| {
        check_inverse(&before, &after);
    })
    .runs(1000)
    .check();
}

/// P-DIFF-3: a change to any single field kind (transform, type, parent,
/// modifiers, constraints, custom props, drivers, fcurves/keys, material
/// slots, scene fields, materials, object and material membership) is reported
/// at exactly that object and field and nowhere else.
#[tear_pbt::test]
fn p_diff_3_single_field_edits() {
    let mut prop = property(scenario_gen(), |cx, scenario| {
        cx.collect(&scenario.target.label());
        check_scenario(&scenario);
    });
    for example in rich_examples() {
        prop = prop.example(example);
    }
    prop.runs(2000).check();
}

/// P-DIFF-3: setting an integer custom prop to the float of the same value is
/// no edit (the producer writes 3.0 as 3), so the generator must change it.
#[test]
fn p_diff_3_whole_float_is_no_edit() {
    let (after, target) = apply_edit(
        &rich_digest(),
        &Edit::PropSet {
            object: "Cube".to_string(),
            prop: "count".to_string(),
            value: json!(3.0),
        },
    );
    check_scenario(&Scenario {
        before: rich_digest(),
        after,
        target,
    });
}

/// P-DIFF-3: the producer emits materials.<name>.digest, an FNV hash over a
/// material's node names, so renaming a node changes only that field. The diff
/// documents material node changes, so this must be reported at
/// materials.<name>.digest and nowhere else.
///
/// KNOWN FINDING: diff_materials compares only nodes and links and ignores
/// digest, so this property fails today. See ~/work/ba-tear-bugs/pbt-diff.md.
#[tear_pbt::test]
fn p_diff_3_material_digest_is_reported() {
    let base = rich_digest();
    let (after, target) = apply_edit(
        &base,
        &Edit::MatDigest {
            material: "ash".to_string(),
            value: 999,
        },
    );
    property(material_digest_scenario_gen(), |_cx, scenario| {
        check_scenario(&scenario);
    })
    .example(Scenario {
        before: base,
        after,
        target,
    })
    .runs(300)
    .check();
}

/// P-DIFF-4: the diff does not depend on object or key order (results compared
/// order-insensitively), and its summary counts agree with the lists.
#[tear_pbt::test]
fn p_diff_4_order_independence_and_summary() {
    property(
        r#gen::tuple((digest_pair_gen(), key_order_gen(), key_order_gen())),
        |_cx, ((before, after), before_order, after_order)| {
            let diff = compute_digest_diff(&before, &after);
            check_summary(&diff, &before, &after);

            let permuted_before = permute_key_order(&before, &before_order);
            let permuted_after = permute_key_order(&after, &after_order);
            let permuted = compute_digest_diff(&permuted_before, &permuted_after);
            check_summary(&permuted, &permuted_before, &permuted_after);
            assert!(
                json_equal(&normalize_name_lists(&permuted), &normalize_name_lists(&diff)),
                "diff changed when object/key order was permuted; original={diff} permuted={permuted}"
            );
        },
    )
    .runs(1000)
    .check();
}
