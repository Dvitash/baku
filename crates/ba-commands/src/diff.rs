//! Rich scene-state diff engine (owned by RS-10).

use serde_json::{Value, json};

pub fn compute_digest_diff(_before: &Value, _after: &Value) -> Value {
    json!({"added": [], "removed": [], "modified": {}, "unchanged": 0})
}
