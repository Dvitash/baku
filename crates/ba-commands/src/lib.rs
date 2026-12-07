//! In-process Rust command handlers for blender-agent.
//! Every handler executes on Blender main thread with direct FFI access to BlenderEngine.

pub mod blend_digest;
pub mod compact;
pub mod diff;
pub mod eval;
pub mod handlers;
pub mod python_calls;
pub mod shots;
pub mod state;

use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::{SpecRegistry, check, coerce_params};
use blender_sys::BlenderEngine;
use serde_json::Value;
use std::collections::BTreeMap;

pub use state::SessionState;

/// The daemon binary's build identity (git commit, build date), set once at startup;
/// session.info reports it ("unknown" when unset, e.g. in-process tests).
pub static BUILD: std::sync::OnceLock<(&'static str, &'static str)> = std::sync::OnceLock::new();

pub struct CommandContext<'a> {
    pub engine: &'a BlenderEngine,
    pub state: &'a mut SessionState,
    pub config: &'a mut BaConfig,
    pub registry: &'a SpecRegistry,
    pub registered_commands: &'a [String],
}

pub type HandlerFn = fn(&mut CommandContext<'_>, &Value) -> Result<Value, CommandError>;

pub struct HandlerRegistry {
    handlers: BTreeMap<String, HandlerFn>,
    names: Vec<String>,
}

impl HandlerRegistry {
    pub fn new() -> Self {
        let mut reg = Self {
            handlers: BTreeMap::new(),
            names: Vec::new(),
        };
        handlers::register_all(&mut reg);
        reg
    }

    pub fn register(&mut self, name: &str, f: HandlerFn) {
        self.handlers.insert(name.to_string(), f);
        self.names = self.handlers.keys().cloned().collect();
    }

    pub fn names(&self) -> Vec<String> {
        self.names.clone()
    }

    pub fn dispatch(
        &self,
        cmd: &str,
        params: &Value,
        engine: &BlenderEngine,
        state: &mut SessionState,
        config: &mut BaConfig,
        specs: &SpecRegistry,
    ) -> Result<Value, CommandError> {
        let spec = specs.get(cmd).ok_or_else(|| {
            CommandError::new(
                ErrorCode::UnknownCommand,
                format!("Unknown command '{}'", cmd),
            )
            .with_hint("Run `ba commands` or `ba search <term>` to list available commands.")
        })?;
        let handler = self.handlers.get(cmd).ok_or_else(|| {
            CommandError::new(
                ErrorCode::UnknownCommand,
                format!("Handler not registered for '{}'", cmd),
            )
        })?;

        let mut clean_params = if params.is_null() {
            serde_json::json!({})
        } else {
            params.clone()
        };
        coerce_params(&mut clean_params, &spec.params_schema);
        if let Err(invalid) = check(cmd, &clean_params, &spec.params_schema) {
            return Err(
                CommandError::new(ErrorCode::ValidationError, invalid.message)
                    .with_hint(invalid.hint)
                    .with_details(invalid.details),
            );
        }
        // Job-submission keys are the daemon's; the handler sees only its own params.
        let (_, clean_params) = handlers::jobs::extract_job_options(&clean_params);

        if !eval::passes(cmd) {
            eval::flush(engine, state)?;
        }
        let gpu = handlers::gpu::settings(config, engine.gpu_enabled());
        let prev_dirty = state.dirty;
        if spec.mutating && !is_dry_run(cmd, &clean_params) {
            state.dirty = true;
        }
        let mut ctx = CommandContext {
            engine,
            state,
            config,
            registry: specs,
            registered_commands: &self.names,
        };
        match handlers::gpu::run_command(gpu, || handler(&mut ctx, &clean_params)) {
            Ok(mut val) => {
                ctx.state.command_count += 1;
                if ba_spec::accepts_detail(spec) && !compact::wants_detail(&clean_params) {
                    compact::compact(cmd, &clean_params, &mut val);
                }
                Ok(val)
            }
            Err(e) => {
                ctx.state.dirty = prev_dirty;
                Err(e)
            }
        }
    }
}

impl Default for HandlerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// A deprecated command name (ba_spec::deprecated::DEPRECATED_COMMANDS) as the daemon runs it:
/// `params` mapped to the replacement's, the use counted for session.info, and
/// (replacement, warning) returned. None for every other command.
pub fn resolve_deprecated(
    session: &str,
    cmd: &str,
    params: &mut Value,
    config: &BaConfig,
) -> Option<(&'static str, String)> {
    // render.preview without a mode rendered config.preview_mode.
    if cmd == "render.preview"
        && let Some(object) = params.as_object_mut()
        && !object.contains_key("preset")
        && !object.contains_key("preview_mode")
    {
        object.insert("preset".into(), Value::String(config.preview_mode.clone()));
    }
    let alias = ba_spec::deprecated::resolve_command(cmd, params)?;
    python_calls::record_deprecated(session, cmd, alias.0);
    Some(alias)
}

/// A mutating command called in its report-only mode leaves the session clean.
fn is_dry_run(cmd: &str, params: &Value) -> bool {
    match cmd {
        "camera.fit" => params.get("apply").and_then(Value::as_bool) != Some(true),
        // render.configure without params only reports the current settings.
        "render.configure" => params.as_object().is_some_and(|p| p.is_empty()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_preview_alias_renders_a_preview_preset() {
        let config = BaConfig {
            preview_mode: "workbench".into(),
            ..BaConfig::default()
        };
        let mut params = json!({"width": 64});
        let (replacement, _) =
            resolve_deprecated("s", "render.preview", &mut params, &config).unwrap();
        assert_eq!(replacement, "render.frame");
        assert_eq!(params, json!({"width": 64, "preset": "workbench"}));
        // An explicit mode wins and becomes the preset.
        let mut params = json!({"preview_mode": "eevee_full"});
        resolve_deprecated("s", "render.preview", &mut params, &config).unwrap();
        ba_spec::deprecated::canonicalize(replacement, &mut params).unwrap();
        assert_eq!(params, json!({"preset": "eevee_full"}));
        assert!(resolve_deprecated("s", "render.frame", &mut params, &config).is_none());
    }
}
