use serde_json::Value;

/// Lightweight JSON Schema validator (expanded by RS-03).
pub fn validate_params(params: &Value, schema: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    let Some(obj) = params.as_object() else {
        errs.push("params must be a JSON object".to_string());
        return errs;
    };
    if let Some(req) = schema.get("required").and_then(|v| v.as_array()) {
        for r in req {
            if let Some(k) = r.as_str() {
                if !obj.contains_key(k) {
                    errs.push(format!("params.{}: missing required parameter", k));
                }
            }
        }
    }
    if schema.get("additionalProperties").and_then(|v| v.as_bool()) == Some(false) {
        if let Some(props) = schema.get("properties").and_then(|v| v.as_object()) {
            for k in obj.keys() {
                if !props.contains_key(k) {
                    errs.push(format!("params.{}: unexpected parameter", k));
                }
            }
        }
    }
    errs
}
