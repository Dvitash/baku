//! Compact results: what reaches the model by default. A command with a compact form declares
//! `detail` (ba_spec::detail_param, whose text says what it leaves out); without `detail: true`
//! dispatch passes its result through `compact`, which drops what carries no information there:
//! unset values (null, false, empty lists and maps), values equal to their documented default,
//! echoes of the request and listings a dedicated read command gives. Inside script.run calls
//! default to `detail: true`, since their results go to the program, not to the model.

use serde_json::{Map, Value, json};

/// Rows a compact scene.inspect lists when no limit is given.
pub const COMPACT_ROWS: usize = 100;

/// The compact form of `cmd`'s result (unchanged for commands without one).
pub fn compact(cmd: &str, params: &Value, out: &mut Value) {
    let Some(obj) = out.as_object_mut() else {
        return;
    };
    match cmd {
        // compact: true only skips the string walk in the handler; the result is shaped like
        // the default one, so a summary call never costs more bytes than no flag at all.
        "scene.inspect" => scene_inspect(obj, params),
        "object.create" | "object.set" => object_summary(obj),
        "object.duplicate" => {
            obj.remove("source");
            drop_unset(obj, &["linked", "data", "vertices", "polygons"]);
            drop_default(obj, "location", &json!([0, 0, 0]));
        }
        "nodegraph.apply" | "compositor.apply" => graph_apply(obj, params),
        "material.create" => material_create(obj),
        "camera.configure" => camera_configure(obj),
        "light.configure" => light_configure(obj),
        "rig.define_controls" => define_controls(obj),
        "render.contact_sheet" => contact_sheet(obj, params),
        "render.sequence" => sequence(obj, params),
        _ => {}
    }
}

/// No collection and material lists, no unset camera or world, rows without unset or default
/// fields, and at most COMPACT_ROWS rows unless a limit was given (objects_omitted counts the
/// rest).
fn scene_inspect(obj: &mut Map<String, Value>, params: &Value) {
    let lists = ["collections", "materials"]
        .into_iter()
        .filter(|key| obj.remove(*key).is_some_and(|v| !is_unset(&v)))
        .count();
    // The flag is an echo of the request, not a result.
    obj.remove("compact");
    drop_unset(obj, &["camera", "world"]);
    let mut omitted = 0;
    if let Some(Value::Array(rows)) = obj.get_mut("objects") {
        if params.get("limit").is_none() && rows.len() > COMPACT_ROWS {
            omitted = rows.len() - COMPACT_ROWS;
            rows.truncate(COMPACT_ROWS);
        }
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            drop_unset(
                row,
                &[
                    "parent",
                    "hide_render",
                    "hide_viewport",
                    "modifiers",
                    "constraints",
                    "materials",
                    "custom_props",
                ],
            );
            drop_default(row, "modifiers_count", &json!(0));
            drop_default(row, "drivers_count", &json!(0));
            transform_defaults(row);
        }
    }
    let mut left_out = Vec::new();
    if lists > 0 {
        left_out.push("the collection and material lists".to_string());
    }
    if omitted > 0 {
        obj.insert("objects_omitted".into(), json!(omitted));
        left_out.push(format!(
            "{omitted} object rows past the first {COMPACT_ROWS}"
        ));
    }
    if !left_out.is_empty() {
        more(
            obj,
            &left_out.join(" and "),
            "scene.inspect",
            with_detail(params),
        );
    }
}

/// Say what a compact result left out and the exact call that returns it.
fn more(obj: &mut Map<String, Value>, omitted: &str, command: &str, params: Value) {
    obj.insert(
        "more".into(),
        json!({"omitted": omitted, "command": command, "params": params}),
    );
}

/// The request's own params with detail: true. `compact` only picks the handler's fast
/// path, never the result shape, so it is not carried into the call that returns the full
/// result and does not make it differ from the default one.
fn with_detail(params: &Value) -> Value {
    let mut full = params.clone();
    if let Some(map) = full.as_object_mut() {
        map.remove("compact");
        map.insert("detail".into(), json!(true));
    }
    full
}

fn transform_defaults(obj: &mut Map<String, Value>) {
    for key in ["location", "rotation_euler", "rotation_degrees"] {
        drop_default(obj, key, &json!([0, 0, 0]));
    }
    drop_default(obj, "scale", &json!([1, 1, 1]));
}

/// object.create / object.set: no echoed primitive, unset fields, default transform, rotation
/// mode or collection, nor a collections list that only repeats collection.
fn object_summary(obj: &mut Map<String, Value>) {
    obj.remove("primitive");
    if obj.get("collections") == obj.get("collection").map(|c| json!([c])).as_ref() {
        obj.remove("collections");
    }
    drop_unset(
        obj,
        &[
            "parent",
            "parent_bone",
            "hide_render",
            "hide_viewport",
            "data",
            "smooth",
            "materials",
            "custom_props",
        ],
    );
    transform_defaults(obj);
    drop_default(obj, "rotation_mode", &json!("XYZ"));
    drop_default(obj, "collection", &json!("Scene Collection"));
}

/// The tree's name, node and link counts and what the call created, updated or removed; no
/// node, link or interface listing (nodegraph.inspect reads them), nothing that repeats the
/// request.
fn graph_apply(obj: &mut Map<String, Value>, params: &Value) {
    for key in [
        "nodes",
        "links",
        "interface",
        "node_tree_type",
        "mode",
        "target_type",
    ] {
        obj.remove(key);
    }
    if obj.get("target") == params.get("target") || obj.get("target") == obj.get("node_tree") {
        obj.remove("target");
    }
    drop_unset(obj, &["created_nodes", "updated_nodes"]);
    for key in ["object", "modifier"] {
        drop_default(obj, key, &json!(""));
    }
    drop_default(obj, "removed_nodes", &json!(0));
    if let Some(tree) = obj.get("node_tree").and_then(Value::as_str) {
        let target_type = params
            .get("target_type")
            .and_then(Value::as_str)
            .unwrap_or("compositor");
        let target = params.get("target").and_then(Value::as_str).unwrap_or(tree);
        let mut call = json!({"target_type": target_type, "target": target});
        if target_type == "geometry_nodes"
            && let Some(modifier) = obj
                .get("modifier")
                .or_else(|| params.get("modifier"))
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
        {
            call["modifier"] = json!(modifier);
        }
        more(
            obj,
            "the node, link and interface listing",
            "nodegraph.inspect",
            call,
        );
    }
}

/// Principled values that differ from the BSDF's defaults, bump settings only when enabled.
fn material_create(obj: &mut Map<String, Value>) {
    if obj.get("bump").is_some_and(|b| b["enabled"] != json!(true)) {
        obj.remove("bump");
    }
    drop_unset(obj, &["objects"]);
    if let Some(Value::Object(principled)) = obj.get_mut("principled") {
        for (key, default) in [
            ("alpha", json!(1)),
            ("coat_weight", json!(0)),
            ("emission_color", json!([1, 1, 1, 1])),
            ("emission_strength", json!(0)),
            ("ior", json!(1.5)),
            ("metallic", json!(0)),
            ("roughness", json!(0.5)),
            ("subsurface_weight", json!(0)),
        ] {
            drop_default(principled, key, &default);
        }
        // Blender's default 0.005 comes back as its f32 value.
        if principled
            .get("subsurface_scale")
            .and_then(Value::as_f64)
            .is_some_and(|v| (v - 0.005).abs() < 1e-6)
        {
            principled.remove("subsurface_scale");
        }
    }
}

/// Camera settings that differ from a new camera's, depth of field only when enabled.
fn camera_configure(obj: &mut Map<String, Value>) {
    if obj.get("camera") == obj.get("name") {
        obj.remove("camera");
    }
    if obj.get("dof").is_some_and(|d| d["enabled"] != json!(true)) {
        obj.remove("dof");
    }
    drop_unset(obj, &["created"]);
    for (key, default) in [
        ("type", json!("PERSP")),
        ("clip_start", json!(0.1)),
        ("clip_end", json!(1000)),
        ("sensor_width", json!(36)),
        ("ortho_scale", json!(6)),
        ("shift_x", json!(0)),
        ("shift_y", json!(0)),
    ] {
        drop_default(obj, key, &default);
    }
    transform_defaults(obj);
}

/// Light settings without unset ones or defaults.
fn light_configure(obj: &mut Map<String, Value>) {
    if obj.get("light") == obj.get("name") {
        obj.remove("light");
    }
    drop_unset(
        obj,
        &[
            "created",
            "angle_degrees",
            "shape",
            "size",
            "size_y",
            "spot_blend",
            "spot_size_degrees",
        ],
    );
    drop_default(obj, "color", &json!([1, 1, 1]));
    drop_default(obj, "use_shadow", &json!(true));
    transform_defaults(obj);
}

/// The sheet, its cells.json sidecar (labels, shots, cameras, per-cell luminance), what it shows
/// and how long it took; render timings, layout settings, sheet statistics and the shot and
/// cache reports only with detail.
fn contact_sheet(obj: &mut Map<String, Value>, params: &Value) {
    const KEEP: [&str; 11] = [
        "path",
        "cells",
        "source",
        "width",
        "height",
        "cols",
        "rows",
        "frames",
        "elapsed_ms",
        "gpu_wait_ms",
        "warnings",
    ];
    let before = obj.len();
    // What the shot tile cache saved: tiles rendered and reused.
    let cache = obj
        .get("cache")
        .map(|c| json!({"tiles_rendered": c["tiles_rendered"], "tiles_reused": c["tiles_reused"]}));
    obj.retain(|key, value| {
        KEEP.contains(&key.as_str()) || key == "inline_thumbnail" && !value.is_null()
    });
    if let Some(cache) = cache {
        obj.insert("cache".into(), cache);
    }
    drop_unset(obj, &["warnings"]);
    if obj
        .get("gpu_wait_ms")
        .and_then(Value::as_f64)
        .is_some_and(|ms| ms < 1.0)
    {
        obj.remove("gpu_wait_ms");
    }
    if obj.len() < before {
        more(
            obj,
            "render timings, tile layout, sheet statistics, the shot report and the rest of the cache report (labels and per-cell luminance are in cells)",
            "render.contact_sheet",
            with_detail(params),
        );
    }
}

/// render.sequence: no per-frame row (a range of them says the same thing as its count and
/// its directory, and grows with the range) and no per-chunk timing; the frames ba found
/// blank stay, because they are the ones worth looking at.
fn sequence(obj: &mut Map<String, Value>, params: &Value) {
    let before = obj.len();
    let blank: Vec<Value> = obj
        .get("frames")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| row["is_blank"] == json!(true))
                .map(|row| row["frame"].clone())
                .collect()
        })
        .unwrap_or_default();
    obj.remove("frames");
    obj.remove("chunks");
    if !blank.is_empty() {
        obj.insert("blank_frames".into(), json!(blank));
    }
    drop_unset(obj, &["warnings", "pool_warnings", "video_path"]);
    if obj
        .get("gpu_wait_ms")
        .and_then(Value::as_f64)
        .is_some_and(|ms| ms < 1.0)
    {
        obj.remove("gpu_wait_ms");
    }
    if obj.len() < before {
        more(
            obj,
            "the per-frame rows (frame, path, luminance) and the per-chunk timings",
            "render.sequence",
            with_detail(params),
        );
    }
}

/// Each control without default UI metadata (step 1, subtype NONE, precision 3, soft limits
/// equal to the hard ones, a value equal to the default); no empty lists or echoed object.
fn define_controls(obj: &mut Map<String, Value>) {
    obj.remove("object");
    drop_unset(obj, &["updated", "created", "created_object"]);
    if let Some(Value::Array(controls)) = obj.get_mut("controls") {
        for control in controls.iter_mut().filter_map(Value::as_object_mut) {
            drop_default(control, "step", &json!(1));
            drop_default(control, "subtype", &json!("NONE"));
            drop_default(control, "precision", &json!(3));
            for (soft, hard) in [("soft_min", "min"), ("soft_max", "max")] {
                if control
                    .get(soft)
                    .zip(control.get(hard))
                    .is_some_and(|(a, b)| same(a, b))
                {
                    control.remove(soft);
                }
            }
            if control
                .get("value")
                .zip(control.get("default"))
                .is_some_and(|(a, b)| same(a, b))
            {
                control.remove("value");
            }
        }
    }
}

/// Whether the caller asked for the full result.
pub fn wants_detail(params: &Value) -> bool {
    params.get("detail").and_then(Value::as_bool) == Some(true)
}

/// Remove each of `keys` whose value is null, false, an empty array or an empty object.
pub fn drop_unset(obj: &mut Map<String, Value>, keys: &[&str]) {
    for key in keys {
        if obj.get(*key).is_some_and(is_unset) {
            obj.remove(*key);
        }
    }
}

/// Remove `key` when its value equals `default` (numbers compared by value).
pub fn drop_default(obj: &mut Map<String, Value>, key: &str, default: &Value) {
    if obj.get(key).is_some_and(|value| same(value, default)) {
        obj.remove(key);
    }
}

fn is_unset(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drops_unset_values_and_defaults_only() {
        let mut obj = json!({"a": null, "b": false, "c": [], "d": {}, "e": 0, "f": "", "g": [0.0, 0.0], "h": [1, 0]})
            .as_object()
            .cloned()
            .unwrap();
        drop_unset(&mut obj, &["a", "b", "c", "d", "e", "f"]);
        drop_default(&mut obj, "g", &json!([0, 0]));
        drop_default(&mut obj, "h", &json!([0, 0]));
        assert_eq!(Value::Object(obj), json!({"e": 0, "f": "", "h": [1, 0]}));
        assert!(wants_detail(&json!({"detail": true})));
        assert!(!wants_detail(&json!({})));
    }

    #[test]
    fn nodegraph_apply_more_preserves_geometry_nodes_modifier() {
        let mut out = json!({
            "node_tree": "Cube_GeoB",
            "object": "Cube",
            "modifier": "GeoB",
            "node_count": 4,
            "link_count": 0,
            "nodes": [],
            "links": [],
        });
        compact(
            "nodegraph.apply",
            &json!({"target_type": "geometry_nodes", "target": "Cube", "modifier": "GeoB"}),
            &mut out,
        );
        assert_eq!(
            out["more"]["params"],
            json!({"target_type": "geometry_nodes", "target": "Cube", "modifier": "GeoB"})
        );
    }
}
