//! Geometry Nodes handlers: geonodes.apply and geonodes.inspect.
//!
//! These reuse the node-graph bridge helpers from nodegraph.rs. Rust validates the
//! declarative request (modes, socket declarations, ranges, node/link/input shapes)
//! and Blender 5.3's interface-socket + modifier.properties.inputs API is driven by
//! a thin generated adapter.
//!
//! SHIM_TODO(ba_geonodes_apply_json):
//!   int32_t ba_geonodes_apply_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_geonodes_inspect_json):
//!   int32_t ba_geonodes_inspect_json(const char *payload_json, char **out_json);

use super::nodegraph::{
    call_node_op, param_array, param_bool, param_object, param_str, required_param_str,
    validate_link, validate_node_spec, validation,
};
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::CommandError;
use serde_json::Value;

fn socket_spec_default_ok(socket_type: &str, value: &Value) -> bool {
    match socket_type {
        "NodeSocketFloat" => value.is_number(),
        "NodeSocketInt" => value.as_i64().is_some(),
        "NodeSocketBool" => value.is_boolean(),
        "NodeSocketString" | "NodeSocketMenu" => value.is_string(),
        "NodeSocketVector" => value
            .as_array()
            .is_some_and(|a| a.len() == 3 && a.iter().all(Value::is_number)),
        "NodeSocketColor" => value
            .as_array()
            .is_some_and(|a| a.len() == 4 && a.iter().all(Value::is_number)),
        "NodeSocketRotation" => value
            .as_array()
            .is_some_and(|a| a.len() == 4 && a.iter().all(Value::is_number)),
        "NodeSocketMatrix" => value
            .as_array()
            .is_some_and(|a| a.len() == 16 && a.iter().all(Value::is_number)),
        _ => true,
    }
}

fn validate_socket_specs(params: &Value, key: &str) -> Result<(), CommandError> {
    let Some(items) = param_array(params, key)? else {
        return Ok(());
    };
    for (index, spec) in items.iter().enumerate() {
        let map = spec.as_object().ok_or_else(|| {
            validation(format!("{key}[{index}] must be an object"))
                .with_hint("Each socket is {name, socket_type, default?, min?, max?}.")
        })?;
        let name = map.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            return Err(
                validation(format!("{key}[{index}].name must be a non-empty string"))
                    .with_hint("Name every interface socket so it can be addressed by name."),
            );
        }
        if let Some(st) = map.get("socket_type")
            && st.as_str().is_none_or(str::is_empty)
        {
            return Err(validation(format!(
                "{key}[{index}].socket_type must be a non-empty string"
            ))
            .with_hint("Use a Blender socket type such as NodeSocketFloat."));
        }
        let socket_type = map
            .get("socket_type")
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                if name.trim().eq_ignore_ascii_case("geometry") {
                    "NodeSocketGeometry"
                } else {
                    "NodeSocketFloat"
                }
            });
        if let Some(default) = map.get("default") {
            if socket_type == "NodeSocketGeometry" {
                return Err(validation(format!(
                    "{key}[{index}].default is not allowed on a geometry socket"
                ))
                .with_hint("Geometry values only flow through links, not defaults."));
            }
            if !default.is_null() && !socket_spec_default_ok(socket_type, default) {
                return Err(validation(format!(
                    "{key}[{index}].default does not match socket type {socket_type}"
                ))
                .with_hint("Match the declared socket type (floats, ints, bools, strings, or fixed arrays)."));
            }
        }
        for limit in ["min", "max"] {
            if let Some(value) = map.get(limit)
                && !value.is_null()
                && !value.is_number()
            {
                return Err(
                    validation(format!("{key}[{index}].{limit} must be a number"))
                        .with_hint("Socket limits are numeric."),
                );
            }
        }
    }
    Ok(())
}

fn validate_common(params: &Value) -> Result<(), CommandError> {
    if let Some(mode) = params.get("mode") {
        let mode = mode.as_str().unwrap_or("");
        if mode != "replace" && mode != "patch" {
            return Err(validation("mode must be 'replace' or 'patch'")
                .with_hint("replace rebuilds supplied nodes; patch updates them in place."));
        }
    }
    if let Some(nodes) = params.get("nodes") {
        let items = nodes.as_array().ok_or_else(|| {
            validation("params.nodes must be an array")
                .with_hint("Pass an ordered array of node specs.")
        })?;
        let mut seen = std::collections::BTreeSet::new();
        for (index, spec) in items.iter().enumerate() {
            let name = validate_node_spec(spec, index)?;
            if !seen.insert(name.clone()) {
                return Err(
                    validation(format!("Duplicate node name '{name}' in nodes[]"))
                        .with_hint("Every node name in one apply call must be unique."),
                );
            }
            if spec
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(validation(format!("nodes[{index}].type is required"))
                    .with_hint("Geometry nodes always need an explicit node type."));
            }
        }
    }
    if let Some(links) = params.get("links") {
        let items = links.as_array().ok_or_else(|| {
            validation("params.links must be an array")
                .with_hint("Pass an ordered array of link specs.")
        })?;
        for (index, link) in items.iter().enumerate() {
            validate_link(link, index)?;
        }
    }
    if let Some(inputs) = param_object(params, "input_values")? {
        for key in inputs.as_object().map(|m| m.keys()).into_iter().flatten() {
            if key.is_empty() {
                return Err(
                    validation("input_values keys must be non-empty socket names")
                        .with_hint("Use the interface socket names or identifiers."),
                );
            }
        }
    }
    Ok(())
}

pub fn handle_apply(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    required_param_str(params, "object")?;
    param_str(params, "node_group")?;
    param_str(params, "modifier")?;
    param_bool(params, "show_viewport", true)?;
    param_bool(params, "show_render", true)?;
    validate_common(params)?;
    validate_socket_specs(params, "interface_inputs")?;
    validate_socket_specs(params, "interface_outputs")?;
    // The shim op names the group 'group_name'.
    let mut payload = params.clone();
    if let Some(payload) = payload.as_object_mut()
        && let Some(group) = payload.remove("node_group")
    {
        payload.insert("group_name".into(), group);
    }
    call_node_op(ctx.engine, "geonodes_apply", &payload)
}

pub fn handle_inspect(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    required_param_str(params, "object")?;
    param_str(params, "modifier")?;
    param_bool(params, "evaluate", true)?;
    let mut result = call_node_op(ctx.engine, "geonodes_inspect", params)?;
    if let Some(evaluated) = result.get_mut("evaluated") {
        super::canonical_mesh_counts(evaluated);
    }
    Ok(result)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("geonodes.apply", handle_apply);
    reg.register("geonodes.inspect", handle_inspect);
}
