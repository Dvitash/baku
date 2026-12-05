//! Compositor handlers: compositor.configure and compositor.apply.
//!
//! The Milestone-1 Python implementation had no dedicated compositor commands
//! (only nodegraph.apply target_type=compositor). These handlers give agents a
//! first-class scene-compositor switch plus a declarative graph builder.
//!
//! Cross-package note: RS-05 owns crates/ba-spec/src/specs/compositor.rs. The
//! parameter names below are the contract assumed by this package:
//!   configure: {enabled?, film_transparent?, device?, precision?, node_group?, create?}
//!   apply:     {target?|group_name?, mode?, nodes?, links?, interface?, enabled?, create?}
//!
//! SHIM_TODO(ba_compositor_configure_json):
//!   int32_t ba_compositor_configure_json(const char *payload_json, char **out_json);
//! SHIM_TODO(ba_compositor_apply_json):
//!   int32_t ba_compositor_apply_json(const char *payload_json, char **out_json);

use super::nodegraph::{call_node_op, param_bool, param_str, validate_graph_request, validation};
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::CommandError;
use serde_json::{Map, Value, json};

fn alias<'a>(params: &'a Value, primary: &str, secondary: &str) -> Option<&'a str> {
    params
        .get(primary)
        .and_then(Value::as_str)
        .or_else(|| params.get(secondary).and_then(Value::as_str))
}

fn alias_bool(
    params: &Value,
    primary: &str,
    secondary: &str,
) -> Result<Option<bool>, CommandError> {
    if params.get(primary).is_some() {
        Ok(Some(param_bool(params, primary, false)?))
    } else if params.get(secondary).is_some() {
        Ok(Some(param_bool(params, secondary, false)?))
    } else {
        Ok(None)
    }
}

pub fn handle_configure(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let enabled = alias_bool(params, "enabled", "use_compositing")?;
    let film_transparent = alias_bool(params, "film_transparent", "use_transparent_film")?;
    let device = alias(params, "device", "compositor_device");
    if let Some(device) = device {
        let upper = device.to_ascii_uppercase();
        if upper != "CPU" && upper != "GPU" {
            return Err(validation("device must be CPU or GPU")
                .with_hint("Use CPU for deterministic headless compositing or GPU for speed.")
                .with_details(json!({"value": device, "available": ["CPU", "GPU"]})));
        }
    }
    let precision = alias(params, "precision", "compositor_precision");
    if let Some(precision) = precision {
        let upper = precision.to_ascii_uppercase();
        if upper != "AUTO" && upper != "FULL" {
            return Err(validation("precision must be AUTO or FULL")
                .with_hint("AUTO follows the scene setting; FULL forces full precision.")
                .with_details(json!({"value": precision, "available": ["AUTO", "FULL"]})));
        }
    }
    let node_group = alias(params, "node_group", "group_name");
    if node_group.is_some_and(str::is_empty) {
        return Err(validation("params.node_group must not be empty")
            .with_hint("Pass the exact compositor node-group name."));
    }
    if let Some(name) = param_str(params, "group_name")?
        && name.is_empty()
    {
        return Err(validation("params.group_name must not be empty")
            .with_hint("Pass the exact compositor node-group name."));
    }
    let create = param_bool(params, "create", true)?;

    let mut payload = Map::new();
    if let Some(enabled) = enabled {
        payload.insert("enabled".into(), Value::Bool(enabled));
    }
    if let Some(film) = film_transparent {
        payload.insert("film_transparent".into(), Value::Bool(film));
    }
    if let Some(device) = device {
        payload.insert("device".into(), Value::String(device.to_ascii_uppercase()));
    }
    if let Some(precision) = precision {
        payload.insert(
            "precision".into(),
            Value::String(precision.to_ascii_uppercase()),
        );
    }
    if let Some(node_group) = node_group {
        payload.insert("node_group".into(), Value::String(node_group.to_string()));
    }
    payload.insert("create".into(), Value::Bool(create));
    call_node_op(ctx.engine, "compositor_configure", &Value::Object(payload))
}

pub fn handle_apply(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let target = alias(params, "target", "group_name");
    if let (Some(a), Some(b)) = (
        params.get("target").and_then(Value::as_str),
        params.get("group_name").and_then(Value::as_str),
    ) && a != b
    {
        return Err(validation(
            "params.target and params.group_name must agree when both are given",
        )
        .with_hint("Use target (preferred) or group_name, not conflicting values."));
    }
    if target.is_some_and(str::is_empty) {
        return Err(validation("params.target must not be empty").with_hint(
            "Pass a compositor node-group name or omit it for the active scene group.",
        ));
    }
    let mut payload = Map::new();
    payload.insert(
        "target_type".into(),
        Value::String("compositor".to_string()),
    );
    if let Some(target) = target {
        payload.insert("target".into(), Value::String(target.to_string()));
    }
    for key in ["mode", "nodes", "links", "interface"] {
        if let Some(value) = params.get(key) {
            payload.insert(key.to_string(), value.clone());
        }
    }
    if params.get("enabled").is_some() {
        payload.insert(
            "enabled".into(),
            Value::Bool(param_bool(params, "enabled", true)?),
        );
    }
    payload.insert("create".into(), Value::Bool(true));
    let payload = Value::Object(payload);
    validate_graph_request(&payload, true)?;
    call_node_op(ctx.engine, "apply", &payload)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("compositor.configure", handle_configure);
    reg.register("compositor.apply", handle_apply);
}
