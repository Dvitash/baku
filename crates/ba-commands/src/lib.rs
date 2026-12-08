//! In-process Rust command handlers for blender-agent.
//! Every handler executes on Blender main thread with direct FFI access to BlenderEngine.

pub mod blend_digest;
pub mod compact;
pub mod eval;
pub mod handlers;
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
        let (_, mut clean_params) = handlers::jobs::extract_job_options(&clean_params);
        // A leading `~` is resolved here, once, for every command that takes a path.
        expand_path_params(cmd, &mut clean_params);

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

/// A mutating command called in its report-only mode leaves the session clean.
fn is_dry_run(cmd: &str, params: &Value) -> bool {
    match cmd {
        "camera.fit" => params.get("apply").and_then(Value::as_bool) != Some(true),
        _ => false,
    }
}

/// Every command parameter that names a filesystem path: the one list `~` expansion walks,
/// so no handler expands a path of its own.
///
/// `config.set` entries use a dot for its `values` map (its flat form uses the bare name).
/// `render.contact_sheet`'s `images` is a string, an array of strings or an array of
/// `{path, frame}` rows; `script.run`'s `module_paths` and `config.set`'s
/// `script_module_paths` are arrays of directories. All are expanded item by item.
///
/// Script `fs` paths are deliberately absent: `script_fs` keeps them confined to the run's
/// root and module paths, where `~` is just a file name.
pub const PATH_PARAMS: &[(&str, &str)] = &[
    ("asset.catalog", "path"),
    ("asset.export", "path"),
    ("asset.library", "path"),
    ("asset.load", "path"),
    ("config.set", "cache_dir"),
    ("config.set", "gpu_slot_prefix"),
    ("config.set", "script_module_paths"),
    ("config.set", "values.cache_dir"),
    ("config.set", "values.gpu_slot_prefix"),
    ("config.set", "values.script_module_paths"),
    ("render.contact_sheet", "images"),
    ("render.contact_sheet", "path"),
    ("render.frame", "path"),
    ("render.sequence", "audio"),
    ("render.sequence", "encode_mp4"),
    ("render.sequence", "out_dir"),
    ("script.run", "module_paths"),
    ("script.run", "path"),
    ("script.run", "root"),
    ("session.open", "path"),
    ("session.save", "path"),
];

/// `config.set` keys whose value is a filesystem path (its `key`/`value` form).
const CONFIG_PATH_KEYS: &[&str] = &["cache_dir", "gpu_slot_prefix", "script_module_paths"];

/// Expand a leading `~` or `~/` in a string value against the home directory. `~user/...`, a
/// `~` anywhere else and non-string values are left as written.
fn expand_string_in_place(value: &mut Value) {
    let Some(raw) = value.as_str() else {
        return;
    };
    let expands = raw == "~" || raw.starts_with("~/") || (cfg!(windows) && raw.starts_with("~\\"));
    if !expands {
        return;
    }
    let expanded = ba_protocol::platform::expand_home(raw);
    if expanded != std::path::Path::new(raw)
        && let Some(text) = expanded.to_str()
    {
        *value = Value::String(text.to_string());
    }
}

/// Expand a path parameter: a string, an array of strings and (for images) an array of
/// `{path, frame}` rows, each item on its own.
fn expand_value_in_place(value: &mut Value) {
    match value {
        Value::String(_) => expand_string_in_place(value),
        Value::Array(items) => {
            for item in items.iter_mut() {
                match item {
                    Value::String(_) => expand_string_in_place(item),
                    Value::Object(_) => {
                        if let Some(path) = item.get_mut("path") {
                            expand_string_in_place(path);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Expand the `~` of every path parameter of `cmd` (see [`PATH_PARAMS`]). Called by
/// [`HandlerRegistry::dispatch`] before the handler, and by the daemon's control-plane
/// `config.set`, which the actor runs without going through dispatch.
pub fn expand_path_params(cmd: &str, params: &mut Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    for (name, key) in PATH_PARAMS {
        if *name != cmd {
            continue;
        }
        match key.split_once('.') {
            Some(("values", key)) => {
                if let Some(Value::Object(values)) = map.get_mut("values")
                    && let Some(value) = values.get_mut(key)
                {
                    expand_value_in_place(value);
                }
            }
            _ => {
                if let Some(value) = map.get_mut(*key) {
                    expand_value_in_place(value);
                }
            }
        }
    }
    // config.set's key/value form names its key in a parameter of its own.
    if cmd == "config.set"
        && map
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|key| CONFIG_PATH_KEYS.contains(&key))
        && let Some(value) = map.get_mut("value")
    {
        expand_value_in_place(value);
    }
}
