//! Post-run health summary for `python.exec` / `python.run_file` and the shared scene
//! facts behind `scene.validate`.
//!
//! One shim call (`ba_inspect_op_json("health_facts")`) gathers invalid drivers on any
//! datablock, depsgraph dependency cycles, zero-scale objects, missing image files, render-visible
//! geometry without a material and datablock counts. The diff against the previous run reuses the
//! scene-state digest and `diff::compute_digest_diff`. Shaping and capping is Rust.

use crate::diff::compute_digest_diff;
use crate::state::HealthBaseline;
use crate::{CommandContext, SessionState};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::time::Instant;

use super::scene::shim_err;

/// Items listed per health category; `total` always counts all of them.
pub(crate) const HEALTH_LIST_CAP: u64 = 10;

/// Raw health facts from the shim. `limit` caps each list (0 = everything); totals are exact.
/// Evaluates the depsgraph first so driver validity flags and cycle detection are current.
pub(crate) fn health_facts(engine: &BlenderEngine, limit: u64) -> Result<Value, CommandError> {
    engine.depsgraph_update().map_err(shim_err)?;
    shim_json(engine, &json!({"limit": limit}))
}

fn shim_json(engine: &BlenderEngine, payload: &Value) -> Result<Value, CommandError> {
    let raw = engine
        .inspect_op_json("health_facts", &payload.to_string())
        .map_err(shim_err)?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid health_facts JSON: {e}"),
        )
    })
}

pub(crate) fn digest(engine: &BlenderEngine) -> Result<Value, CommandError> {
    serde_json::from_str(&engine.scene_state_digest_json().map_err(shim_err)?)
        .map_err(|e| CommandError::new(ErrorCode::InternalError, format!("scene digest JSON: {e}")))
}

/// Whether a python command reports health: the `health` param, else config.python_health.
pub(crate) fn wanted(ctx: &CommandContext<'_>, params: &Value) -> Result<bool, CommandError> {
    match params.get("health") {
        None | Some(Value::Null) => Ok(ctx.config.python_health),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(CommandError::new(
            ErrorCode::ValidationError,
            "health must be a boolean",
        )),
    }
}

/// Capture a baseline before the first health-enabled run, so its diff covers what it built.
pub(crate) fn prepare(engine: &BlenderEngine, state: &mut SessionState) {
    if state.health_baseline.is_some() {
        return;
    }
    let counts = shim_json(engine, &json!({"counts_only": true}))
        .ok()
        .and_then(|v| v.get("counts").cloned());
    if let (Ok(digest), Some(counts)) = (digest(engine), counts) {
        state.health_baseline = Some(HealthBaseline {
            digest,
            counts,
            before_run: true,
        });
    }
}

/// The compact health block for a successful python run. Never fails the command: a gather error
/// is reported as `{"error": ...}`.
pub(crate) fn summary(engine: &BlenderEngine, state: &mut SessionState) -> Value {
    let started = Instant::now();
    let gathered =
        health_facts(engine, HEALTH_LIST_CAP).and_then(|facts| Ok((facts, digest(engine)?)));
    let (facts, digest) = match gathered {
        Ok(v) => v,
        Err(e) => {
            return json!({"gpu": super::gpu::state(engine.gpu_enabled(), true), "error": e.message});
        }
    };
    let counts = facts.get("counts").cloned().unwrap_or_else(|| json!({}));
    let mut out = Map::new();
    out.insert("gpu".into(), super::gpu::state(engine.gpu_enabled(), true));
    out.insert("counts".into(), counts.clone());
    for (key, total_key, out_key) in [
        (
            "invalid_drivers",
            "invalid_drivers_total",
            "invalid_drivers",
        ),
        ("cycles", "cycles_total", "dependency_cycles"),
        ("missing_images", "missing_images_total", "missing_images"),
        ("no_material", "no_material_total", "no_material"),
        ("zero_scale", "zero_scale_total", "zero_scale"),
        ("compositor", "compositor_total", "compositor"),
    ] {
        let total = facts.get(total_key).and_then(Value::as_u64).unwrap_or(0);
        if total == 0 {
            continue;
        }
        let mut items = facts.get(key).cloned().unwrap_or_else(|| json!([]));
        if key == "zero_scale"
            && let Some(arr) = items.as_array_mut()
        {
            for item in arr.iter_mut() {
                *item = item.get("object").cloned().unwrap_or(Value::Null);
            }
        }
        out.insert(out_key.into(), json!({"total": total, "items": items}));
    }
    if let Some(prev) = state.health_baseline.take() {
        let mut diff = compact_diff(&compute_digest_diff(&prev.digest, &digest));
        let since = if prev.before_run {
            "before_run"
        } else {
            "previous_run"
        };
        diff.insert("since".into(), json!(since));
        let deltas = count_deltas(&prev.counts, &counts);
        if !deltas.is_empty() {
            diff.insert("counts".into(), Value::Object(deltas));
        }
        out.insert("diff".into(), Value::Object(diff));
    }
    state.health_baseline = Some(HealthBaseline {
        digest,
        counts,
        before_run: false,
    });
    out.insert(
        "elapsed_ms".into(),
        json!((started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0),
    );
    Value::Object(out)
}

fn cap_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    names.into_iter().take(HEALTH_LIST_CAP as usize).collect()
}

fn compact_section(
    added: &[Value],
    removed: &[Value],
    renamed: &[Value],
    changed: Vec<String>,
) -> Value {
    let names = |v: &[Value]| cap_names(v.iter().filter_map(|x| x.as_str().map(String::from)));
    let mut out = Map::new();
    out.insert("added".into(), json!(added.len()));
    out.insert("removed".into(), json!(removed.len()));
    out.insert("renamed".into(), json!(renamed.len()));
    out.insert("changed".into(), json!(changed.len()));
    if !added.is_empty() {
        out.insert("added_names".into(), json!(names(added)));
    }
    if !removed.is_empty() {
        out.insert("removed_names".into(), json!(names(removed)));
    }
    if !renamed.is_empty() {
        let pairs: Vec<Value> = renamed
            .iter()
            .take(HEALTH_LIST_CAP as usize)
            .cloned()
            .collect();
        out.insert("renamed_names".into(), json!(pairs));
    }
    if !changed.is_empty() {
        out.insert("changed_names".into(), json!(cap_names(changed)));
    }
    Value::Object(out)
}

/// Shrink a `compute_digest_diff` result to counts plus capped name lists.
pub(crate) fn compact_diff(full: &Value) -> Map<String, Value> {
    let arr = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
    let keys = |v: Option<&Value>| {
        v.and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let materials = full.get("materials");
    let mut out = Map::new();
    out.insert(
        "objects".into(),
        compact_section(
            &arr(full.get("added")),
            &arr(full.get("removed")),
            &arr(full.get("renamed")),
            keys(full.get("modified")),
        ),
    );
    out.insert(
        "materials".into(),
        compact_section(
            &arr(materials.and_then(|m| m.get("added"))),
            &arr(materials.and_then(|m| m.get("removed"))),
            &arr(materials.and_then(|m| m.get("renamed"))),
            keys(materials.and_then(|m| m.get("modified"))),
        ),
    );
    out
}

/// Non-zero datablock count changes per bpy.data collection.
fn count_deltas(before: &Value, after: &Value) -> Map<String, Value> {
    let empty = Map::new();
    let before = before.as_object().unwrap_or(&empty);
    let after = after.as_object().unwrap_or(&empty);
    let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut out = Map::new();
    for key in keys {
        let b = before.get(key).and_then(Value::as_i64).unwrap_or(0);
        let a = after.get(key).and_then(Value::as_i64).unwrap_or(0);
        if a != b {
            out.insert(key.clone(), json!(a - b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_deltas_reports_only_changes() {
        let d = count_deltas(
            &json!({"objects": 3, "meshes": 2, "lights": 1}),
            &json!({"objects": 5, "meshes": 2, "cameras": 1}),
        );
        assert_eq!(
            Value::Object(d),
            json!({"objects": 2, "lights": -1, "cameras": 1})
        );
    }

    #[test]
    fn compact_diff_caps_names_and_counts_all() {
        let added: Vec<String> = (0..25).map(|i| format!("Obj{i:02}")).collect();
        let full = json!({
            "added": added,
            "removed": [],
            "modified": {"Cube": {"location": {}}},
            "materials": {"added": ["Mat"], "removed": [], "modified": {}}
        });
        let d = Value::Object(compact_diff(&full));
        assert_eq!(d["objects"]["added"], 25);
        assert_eq!(d["objects"]["added_names"].as_array().unwrap().len(), 10);
        assert_eq!(d["objects"]["changed"], 1);
        assert_eq!(d["objects"]["changed_names"], json!(["Cube"]));
        assert!(d["objects"].get("removed_names").is_none());
        assert_eq!(d["materials"]["added"], 1);
        assert_eq!(d["objects"]["renamed"], 0);
        assert!(d["objects"].get("renamed_names").is_none());
    }

    #[test]
    fn compact_diff_reports_renames_like_snapshot_diff() {
        let obj = json!({"type": "MESH", "data": "Cube", "location": [0, 0, 0], "materials": []});
        let full = compute_digest_diff(
            &json!({"objects": {"Box": obj}, "materials": {"ash": {"nodes": 1}}}),
            &json!({"objects": {"Crate": obj}, "materials": {"soot": {"nodes": 1}}}),
        );
        let d = Value::Object(compact_diff(&full));
        let pair = json!({"before": "Box", "after": "Crate"});
        assert_eq!(full["renamed"], json!([pair]));
        assert_eq!(d["objects"]["renamed"], 1);
        assert_eq!(d["objects"]["renamed_names"], json!([pair]));
        assert_eq!(d["objects"]["added"], 0);
        assert_eq!(d["objects"]["removed"], 0);
        assert_eq!(
            d["materials"]["renamed_names"],
            json!([{"before": "ash", "after": "soot"}])
        );
    }
}
