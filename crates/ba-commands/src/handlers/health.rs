//! Shared scene health facts behind `scene.validate` and `script.run`'s problems block.
//!
//! One shim call (`ba_inspect_op_json("health_facts")`) gathers invalid drivers on any
//! datablock, depsgraph dependency cycles, zero-scale objects, missing image files,
//! render-visible geometry without a material and datablock counts. Shaping and capping is
//! Rust.

use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

use super::scene::shim_err;

/// Items listed per health category; `total` always counts all of them.
#[allow(dead_code)]
pub(crate) const HEALTH_LIST_CAP: u64 = 10;

/// Raw health facts from the shim. `limit` caps each list (0 = everything); totals are exact.
/// Evaluates the depsgraph first so driver validity flags and cycle detection are current.
pub(crate) fn health_facts(engine: &BlenderEngine, limit: u64) -> Result<Value, CommandError> {
    engine.depsgraph_update().map_err(shim_err)?;
    let raw = engine
        .inspect_op_json("health_facts", &json!({"limit": limit}).to_string())
        .map_err(shim_err)?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid health_facts JSON: {e}"),
        )
    })
}
