//! Declarative node-graph handlers: nodegraph.inspect and nodegraph.apply.
//!
//! Ports the Milestone-1 behaviour to Rust on top of blender-sys. All parameter
//! validation, target policy, error classification and hints live in Rust; only the
//! mechanical Blender bpy calls (instantiating nodes, setting sockets, wiring
//! links, reading RNA) are executed through the in-process Python bridge.
//!
//! SHIM_TODO(ba_nodegraph_apply_json):
//!   int32_t ba_nodegraph_apply_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_nodegraph_inspect_json):
//!   int32_t ba_nodegraph_inspect_json(const char *payload_json, char **out_json);
//! These two C entry points would replace run_bpy for this module and let the
//! daemon drive node graphs with zero Python-compile overhead.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

/// Node trees a declarative graph can target.
pub(crate) const TARGET_TYPES: [&str; 5] = [
    "material",
    "world",
    "node_group",
    "compositor",
    "geometry_nodes",
];

pub(crate) fn validation(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message)
}

fn shim_error(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::BlenderError, message)
        .with_hint("Check that the session is initialized and retry; run session.ping if unsure.")
}

fn node_op_error(error: &Value) -> CommandError {
    let kind = error
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("blender");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Node graph operation failed");
    let details = error.get("details").cloned().unwrap_or_else(|| json!({}));
    let code = match kind {
        "not_found" => ErrorCode::NotFound,
        "invalid_state" => ErrorCode::InvalidState,
        "validation" => ErrorCode::ValidationError,
        _ => ErrorCode::BlenderError,
    };
    let hint = if let Some(kind) = details.get("kind").and_then(Value::as_str) {
        format!(
            "Use nodegraph.inspect with target_type and a valid {kind} name (see details.available)."
        )
    } else if let Some(available) = details.get("available").and_then(Value::as_array) {
        let direction = details
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("value");
        let names: Vec<String> = available
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        format!(
            "Re-run nodegraph.inspect to list the live {direction}s. Supported here: {}",
            names.join(", ")
        )
    } else if let Some(suggestions) = details.get("suggestions").and_then(Value::as_array) {
        let names: Vec<String> = suggestions
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        format!("Did you mean one of: {}?", names.join(", "))
    } else {
        "Re-run nodegraph.inspect and use the reported node/socket names.".to_string()
    };
    CommandError::new(code, message)
        .with_hint(hint)
        .with_details(details)
}

pub(crate) fn call_node_op(
    engine: &BlenderEngine,
    op: &str,
    payload: &Value,
) -> Result<Value, CommandError> {
    let raw = engine
        .node_tree_op_json(op, &payload.to_string())
        .map_err(|e| shim_error(format!("ba_node_tree_op_json({op}) failed: {}", e.message)))?;
    let result: Value = serde_json::from_str(&raw).map_err(|e| {
        shim_error(format!(
            "ba_node_tree_op_json({op}) returned invalid JSON: {e}"
        ))
    })?;
    if let Some(error) = result.get("__ba_error__") {
        return Err(node_op_error(error));
    }
    Ok(result)
}

/// Keep one name per socket field: the shim also reports default_value, min_value and
/// max_value, which repeat default, min and max.
pub(crate) fn canonical_sockets(mut result: Value) -> Value {
    fn canonical(socket: &mut Value) {
        let Some(socket) = socket.as_object_mut() else {
            return;
        };
        for (old, key) in [
            ("default_value", "default"),
            ("min_value", "min"),
            ("max_value", "max"),
        ] {
            if let Some(value) = socket.remove(old)
                && !value.is_null()
                && !socket.contains_key(key)
            {
                socket.insert(key.to_string(), value);
            }
        }
    }
    let nodes = result.get_mut("nodes").and_then(Value::as_array_mut);
    for node in nodes.into_iter().flatten() {
        for side in ["inputs", "outputs"] {
            let sockets = node.get_mut(side).and_then(Value::as_array_mut);
            sockets.into_iter().flatten().for_each(canonical);
        }
    }
    let interface = result.get_mut("interface").and_then(Value::as_array_mut);
    interface.into_iter().flatten().for_each(canonical);
    result
}

pub(crate) fn param_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(validation(format!("params.{key} must be a string"))
            .with_hint(format!("Provide {key} as a JSON string."))),
    }
}

pub(crate) fn required_param_str<'a>(
    params: &'a Value,
    key: &str,
) -> Result<&'a str, CommandError> {
    let value = param_str(params, key)?.unwrap_or("");
    if value.is_empty() {
        return Err(validation(format!("params.{key} is required"))
            .with_hint(format!("Pass a non-empty '{key}' string.")));
    }
    Ok(value)
}

pub(crate) fn param_bool(params: &Value, key: &str, default: bool) -> Result<bool, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(validation(format!("params.{key} must be a boolean"))
            .with_hint(format!("Use true or false for {key}."))),
    }
}

pub(crate) fn param_f64(params: &Value, key: &str) -> Result<Option<f64>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(_) => Err(validation(format!("params.{key} must be a number"))
            .with_hint(format!("Provide {key} as a JSON number."))),
    }
}

pub(crate) fn param_i64(params: &Value, key: &str) -> Result<Option<i64>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_i64().map(Some).ok_or_else(|| {
            validation(format!("params.{key} must be an integer"))
                .with_hint(format!("Provide whole-number {key}."))
        }),
        Some(_) => Err(validation(format!("params.{key} must be an integer"))
            .with_hint(format!("Provide whole-number {key}."))),
    }
}

pub(crate) fn param_object<'a>(
    params: &'a Value,
    key: &str,
) -> Result<Option<&'a Value>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v)),
        Some(_) => Err(validation(format!("params.{key} must be an object"))
            .with_hint(format!("Pass {key} as a JSON object keyed by socket name."))),
    }
}

pub(crate) fn param_array<'a>(
    params: &'a Value,
    key: &str,
) -> Result<Option<&'a Vec<Value>>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items)),
        Some(_) => Err(validation(format!("params.{key} must be an array"))
            .with_hint(format!("Pass {key} as a JSON array."))),
    }
}

fn validate_endpoint(value: &Value, field: &str, index: usize) -> Result<(), CommandError> {
    let ok = match value {
        Value::String(s) => !s.is_empty() && s.contains('.'),
        Value::Array(items) => items.len() == 2,
        Value::Object(map) => map.get("node").is_some() && map.get("socket").is_some(),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(validation(format!(
            "links[{index}].{field} must be 'Node.Socket', [node, socket], or {{node, socket}}"
        ))
        .with_hint("Run nodegraph.inspect first to see node and socket names."))
    }
}

pub(crate) fn validate_link(link: &Value, index: usize) -> Result<(), CommandError> {
    let map = link.as_object().ok_or_else(|| {
        validation(format!("links[{index}] must be an object"))
            .with_hint("Each link is {from, to} or {from_node, from_socket, to_node, to_socket}.")
    })?;
    for side in ["from", "to"] {
        if let Some(endpoint) = map.get(side) {
            validate_endpoint(endpoint, side, index)?;
        } else {
            let node = map.get(format!("{side}_node").as_str());
            let socket = map.get(format!("{side}_socket").as_str());
            if node.and_then(Value::as_str).is_none_or(str::is_empty) || socket.is_none() {
                return Err(validation(format!(
                    "links[{index}] needs '{side}' or '{side}_node' + '{side}_socket'"
                ))
                .with_hint("Provide both endpoint node and socket names."));
            }
        }
    }
    Ok(())
}

fn validate_interface_spec(spec: &Value, index: usize) -> Result<(), CommandError> {
    let map = spec.as_object().ok_or_else(|| {
        validation(format!("interface[{index}] must be an object"))
            .with_hint("Each interface item is {name, in_out, socket_type, ...}.")
    })?;
    let name = map.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return Err(validation(format!(
            "interface[{index}].name must be a non-empty string"
        ))
        .with_hint("Name every group input/output socket so agents can address it."));
    }
    let in_out = map.get("in_out").and_then(Value::as_str).unwrap_or("");
    if in_out != "INPUT" && in_out != "OUTPUT" {
        return Err(
            validation(format!("interface[{index}].in_out must be INPUT or OUTPUT"))
                .with_hint("Use in_out='INPUT' for group inputs and 'OUTPUT' for group outputs."),
        );
    }
    let socket_type = map.get("socket_type").and_then(Value::as_str).unwrap_or("");
    if socket_type.is_empty() {
        return Err(validation(format!(
            "interface[{index}].socket_type must be a non-empty string"
        ))
        .with_hint("Use a Blender socket type such as NodeSocketFloat or NodeSocketGeometry."));
    }
    Ok(())
}

pub(crate) fn validate_node_spec(spec: &Value, index: usize) -> Result<String, CommandError> {
    let map = spec.as_object().ok_or_else(|| {
        validation(format!("nodes[{index}] must be an object"))
            .with_hint("Each node is {name, type, label?, location?, props?, inputs?}.")
    })?;
    let name = map.get("name").and_then(Value::as_str);
    let alt = map.get("id").and_then(Value::as_str);
    if let (Some(a), Some(b)) = (name, alt)
        && a != b
    {
        return Err(validation(format!(
            "nodes[{index}] has conflicting 'name' and 'id' values"
        ))
        .with_hint("Use one identifier per node."));
    }
    let resolved = name.or(alt).unwrap_or("");
    if resolved.is_empty() {
        return Err(validation(format!(
            "nodes[{index}] requires a non-empty 'name' (or 'id')"
        ))
        .with_hint("Name every node so links can address it."));
    }
    if let Some(t) = map.get("type")
        && t.as_str().is_none_or(str::is_empty)
    {
        return Err(
            validation(format!("nodes[{index}].type must be a non-empty string"))
                .with_hint("Use a Blender node bl_idname such as ShaderNodeBsdfPrincipled."),
        );
    }
    if let Some(loc) = map.get("location") {
        let ok = loc
            .as_array()
            .is_some_and(|a| a.len() == 2 && a.iter().all(Value::is_number));
        if !ok {
            return Err(
                validation(format!("nodes[{index}].location must be [x, y]"))
                    .with_hint("Node locations are two numbers."),
            );
        }
    }
    if let Some(props) = map.get("props")
        && !props.is_object()
    {
        return Err(
            validation(format!("nodes[{index}].props must be an object"))
                .with_hint("Pass RNA properties keyed by identifier."),
        );
    }
    if let Some(inputs) = map.get("inputs")
        && !inputs.is_object()
    {
        return Err(
            validation(format!("nodes[{index}].inputs must be an object"))
                .with_hint("Pass socket defaults keyed by socket name or index."),
        );
    }
    Ok(resolved.to_string())
}

/// Validate every declarative graph field before touching Blender.
pub(crate) fn validate_graph_request(params: &Value, _create: bool) -> Result<(), CommandError> {
    let map = params.as_object().ok_or_else(|| {
        validation("Parameters must be a JSON object")
            .with_hint("Pass an object with target_type and optional nodes/links.")
    })?;
    let target_type = map.get("target_type").and_then(Value::as_str).unwrap_or("");
    if !TARGET_TYPES.contains(&target_type) {
        return Err(validation(format!(
            "target_type must be one of {}",
            TARGET_TYPES.join(", ")
        ))
        .with_hint("Choose material, world, node_group, compositor, or geometry_nodes."));
    }
    let target_required = matches!(target_type, "material" | "node_group" | "geometry_nodes");
    match map.get("target") {
        Some(Value::String(s)) if !s.is_empty() => {}
        Some(Value::String(_)) => {
            return Err(validation("params.target must not be empty")
                .with_hint("Pass the exact data-block or object name."));
        }
        Some(Value::Null) | None => {
            if target_required {
                return Err(validation(format!(
                    "target is required for target_type='{target_type}'"
                ))
                .with_hint("Pass the exact data-block or object name."));
            }
        }
        Some(_) => {
            return Err(validation("params.target must be a string")
                .with_hint("Pass the exact data-block or object name."));
        }
    }
    let modifier = map.get("modifier").and_then(Value::as_str);
    if target_type != "geometry_nodes" && modifier.is_some() {
        return Err(
            validation("params.modifier is only valid with target_type='geometry_nodes'")
                .with_hint(
                    "Drop modifier or target the object's NODES modifier via geometry_nodes.",
                ),
        );
    }
    let node_group_type = map.get("node_group_type").and_then(Value::as_str);
    if target_type != "node_group" && node_group_type.is_some() {
        return Err(validation(
            "params.node_group_type is only valid with target_type='node_group'",
        )
        .with_hint("Drop node_group_type for other targets."));
    }
    if let Some(mode) = map.get("mode") {
        let mode = mode.as_str().unwrap_or("");
        if mode != "replace" && mode != "patch" {
            return Err(validation("mode must be 'replace' or 'patch'")
                .with_hint("replace rebuilds the graph; patch updates named nodes in place."));
        }
    }
    if map.contains_key("interface") && matches!(target_type, "material" | "world") {
        return Err(validation(
            "params.interface is only supported for node_group, geometry_nodes, and compositor targets",
        )
        .with_hint("Material/world node trees have no group interface; drop interface."));
    }
    if let Some(nodes) = map.get("nodes") {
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
        }
    }
    if let Some(links) = map.get("links") {
        let items = links.as_array().ok_or_else(|| {
            validation("params.links must be an array")
                .with_hint("Pass an ordered array of link specs.")
        })?;
        for (index, link) in items.iter().enumerate() {
            validate_link(link, index)?;
        }
    }
    if let Some(interface) = map.get("interface") {
        let items = interface.as_array().ok_or_else(|| {
            validation("params.interface must be an array")
                .with_hint("Pass interface socket specs.")
        })?;
        let mut seen = std::collections::BTreeSet::new();
        for (index, spec) in items.iter().enumerate() {
            validate_interface_spec(spec, index)?;
            let key = format!(
                "{}:{}",
                spec.get("in_out").and_then(Value::as_str).unwrap_or(""),
                spec.get("name").and_then(Value::as_str).unwrap_or("")
            );
            if !seen.insert(key) {
                return Err(validation(format!(
                    "interface contains duplicate socket '{}'",
                    spec.get("name").and_then(Value::as_str).unwrap_or("")
                ))
                .with_hint("Each (in_out, name) pair must be unique."));
            }
        }
    }
    Ok(())
}

pub fn handle_inspect(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    validate_graph_request(params, false)?;
    let mut payload = params.clone();
    if let Some(map) = payload.as_object_mut() {
        map.insert("create".to_string(), Value::Bool(false));
        map.remove("nodes");
        map.remove("links");
        map.remove("interface");
    }
    call_node_op(ctx.engine, "inspect", &payload).map(canonical_sockets)
}

pub fn handle_apply(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    validate_graph_request(params, true)?;
    let mut payload = params.clone();
    if let Some(map) = payload.as_object_mut() {
        map.insert("create".to_string(), Value::Bool(true));
    }
    call_node_op(ctx.engine, "apply", &payload).map(canonical_sockets)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("nodegraph.inspect", handle_inspect);
    reg.register("nodegraph.apply", handle_apply);
}
