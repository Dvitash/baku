//! Add-on / extension discovery and lifecycle (`addon.list`, `addon.enable`,
//! `addon.disable`, `addon.install`).
//!
//! Blender 5.3 keeps both legacy add-ons and the newer extension packages behind
//! `addon_utils`; this module drives that API through the embedded-Python shim and
//! keeps filtering, sorting, naming, validation and error mapping in Rust.
//!
//! SHIM_TODO(ba_addon_list_json): add `int32_t ba_addon_list_json(int32_t refresh, char **out_json)`
//! walking the C add-on/extension registry directly.
//! SHIM_TODO(ba_addon_set_enabled): add
//! `int32_t ba_addon_set_enabled(const char *module, int32_t enabled, int32_t persist, char **out_json)`.
//! SHIM_TODO(ba_addon_install): add
//! `int32_t ba_addon_install(const char *zip_path, int32_t enable, int32_t overwrite, char **out_json)`.

use crate::handlers::python::shim_value;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use serde_json::{Value, json};
use std::path::Path;

const ADDON_TIMEOUT_MS: i64 = 120_000;
const INSTALL_TIMEOUT_MS: i64 = 300_000;

fn addon_name(params: &Value) -> Result<&str, CommandError> {
    let name = params
        .get("name")
        .or_else(|| params.get("module"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "addon name must be a non-empty module name",
        )
        .with_hint("Use addon.list first; the name is a module such as io_scene_gltf2."));
    }
    Ok(name)
}

fn not_found(name: &str, available: &Value) -> CommandError {
    CommandError::new(
        ErrorCode::NotFound,
        format!("Add-on '{}' was not found", name),
    )
    .with_hint("Call addon.list (refresh=true) to see installed module names.")
    .with_details(json!({"name": name, "available": available}))
}

pub fn handle_list(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let refresh = params
        .get("refresh")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enabled_only = params
        .get("enabled_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_disabled = params
        .get("include_disabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let query = params
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();

    let outcome = shim_value(
        ctx.engine,
        ADDON_LIST_SHIM,
        json!({"refresh": refresh}),
        "<addon.list>",
        "addon listing",
        ADDON_TIMEOUT_MS,
    )?;
    let mut addons: Vec<Value> = outcome
        .get("addons")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !include_disabled || enabled_only {
        addons.retain(|addon| addon.get("enabled").and_then(Value::as_bool) == Some(true));
    }
    if !query.is_empty() {
        addons.retain(|addon| {
            ["module", "name", "description", "author", "category"]
                .iter()
                .filter_map(|key| addon.get(*key).and_then(Value::as_str))
                .any(|text| text.to_lowercase().contains(&query))
        });
    }
    addons.sort_by(|a, b| {
        a.get("module")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("module").and_then(Value::as_str).unwrap_or(""))
    });
    let enabled_count = addons
        .iter()
        .filter(|addon| addon.get("enabled").and_then(Value::as_bool) == Some(true))
        .count();
    let count = addons.len();
    let paths = outcome.get("paths").cloned().unwrap_or_else(|| json!([]));
    Ok(json!({
        "addons": addons,
        "count": count,
        "enabled_count": enabled_count,
        "disabled_count": count - enabled_count,
        "addon_paths": paths,
        "refresh": refresh,
    }))
}

pub fn handle_enable(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let name = addon_name(params)?;
    let persist = params
        .get("persist")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let outcome = shim_value(
        ctx.engine,
        ADDON_ENABLE_SHIM,
        json!({"name": name, "persist": persist}),
        "<addon.enable>",
        "addon enable",
        ADDON_TIMEOUT_MS,
    )?;
    if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(
            if outcome.get("error").and_then(Value::as_str) == Some("not_found") {
                not_found(
                    name,
                    &outcome
                        .get("available")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                )
            } else {
                CommandError::new(ErrorCode::InvalidState, format!("Could not enable add-on '{}'", name))
                .with_hint("Check Blender's console output; the module may be broken or incompatible with 5.3.")
                .with_details(json!({"name": name, "reason": outcome}))
            },
        );
    }
    if outcome.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Add-on '{}' is installed but did not become enabled", name),
        )
        .with_hint(
            "Run addon.list and inspect the module; a register() exception leaves it disabled.",
        )
        .with_details(json!({"name": name, "result": outcome})));
    }
    Ok(json!({
        "name": name,
        "enabled": true,
        "loaded": outcome.get("loaded").and_then(Value::as_bool).unwrap_or(true),
        "changed": outcome.get("changed").and_then(Value::as_bool).unwrap_or(false),
        "persist": persist,
    }))
}

pub fn handle_disable(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let name = addon_name(params)?;
    let persist = params
        .get("persist")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let outcome = shim_value(
        ctx.engine,
        ADDON_DISABLE_SHIM,
        json!({"name": name, "persist": persist}),
        "<addon.disable>",
        "addon disable",
        ADDON_TIMEOUT_MS,
    )?;
    if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(
            if outcome.get("error").and_then(Value::as_str) == Some("not_found") {
                not_found(
                    name,
                    &outcome
                        .get("available")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                )
            } else {
                CommandError::new(
                    ErrorCode::InvalidState,
                    format!("Could not disable add-on '{}'", name),
                )
                .with_hint(
                    "Some core add-ons cannot be disabled; check the module name with addon.list.",
                )
                .with_details(json!({"name": name, "reason": outcome}))
            },
        );
    }
    if outcome.get("enabled").and_then(Value::as_bool) == Some(true) {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Add-on '{}' is still enabled after disable", name),
        )
        .with_hint("The module may auto-enable itself or be a core add-on that cannot be disabled.")
        .with_details(json!({"name": name, "result": outcome})));
    }
    Ok(json!({
        "name": name,
        "enabled": false,
        "loaded": outcome.get("loaded").and_then(Value::as_bool).unwrap_or(false),
        "changed": outcome.get("changed").and_then(Value::as_bool).unwrap_or(false),
        "persist": persist,
    }))
}

pub fn handle_install(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let path = params
        .get("path")
        .or_else(|| params.get("filepath"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if path.is_empty() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "addon.install requires a zip path",
        )
        .with_hint(
            "Pass the .zip produced by an add-on/extension package, e.g. /tmp/my_addon.zip.",
        ));
    }
    let file = Path::new(path);
    if file.is_dir() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!(
                "'{}' is a directory; addon.install takes a .zip archive",
                path
            ),
        )
        .with_hint(
            "Zip the add-on directory (with __init__.py at its top-level folder) and retry.",
        ));
    }
    if !file.is_file() {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Add-on archive '{}' does not exist", path),
        )
        .with_hint("Use an absolute path to a local .zip file."));
    }
    if !path.to_ascii_lowercase().ends_with(".zip") {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("'{}' is not a .zip archive", path),
        )
        .with_hint("Blender installs add-ons/extensions from .zip archives."));
    }
    let enable = params
        .get("enable")
        .or_else(|| params.get("enable_on_install"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let overwrite = params
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let outcome = shim_value(
        ctx.engine,
        ADDON_INSTALL_SHIM,
        json!({"path": path, "enable": enable, "overwrite": overwrite, "name": name}),
        "<addon.install>",
        "addon install",
        INSTALL_TIMEOUT_MS,
    )?;
    if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!(
                "Could not install add-on '{}': {}",
                path,
                outcome
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown Blender error")
            ),
        )
        .with_hint("Check that the zip contains a top-level add-on folder with __init__.py and valid bl_info.")
        .with_details(json!({"path": path, "reason": outcome})));
    }
    let installed = outcome
        .get("installed")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(json!({
        "path": path,
        "installed": installed,
        "addons": outcome.get("addons").cloned().unwrap_or_else(|| json!([])),
        "enable": enable,
        "overwrite": overwrite,
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("addon.list", handle_list);
    reg.register("addon.enable", handle_enable);
    reg.register("addon.disable", handle_disable);
    reg.register("addon.install", handle_install);
}

const ADDON_LIST_SHIM: &str = r#"import bpy, addon_utils, os

_refresh = bool(params.get('refresh', True))

def _ba_under(_path, _root):
    if not _path or not _root:
        return False
    _path = os.path.realpath(_path)
    _root = os.path.realpath(_root)
    return _path == _root or _path.startswith(_root + os.sep)

_system_scripts = bpy.utils.system_resource('SCRIPTS')
_user_scripts = bpy.utils.user_resource('SCRIPTS', create=False)
_items = []
for _module in list(addon_utils.modules(refresh=_refresh)):
    _name = _module.__name__
    try:
        _enabled, _loaded = addon_utils.check(_name)
    except Exception:
        _enabled, _loaded = False, False
    try:
        _info = addon_utils.module_bl_info(_module) or {}
    except Exception:
        _info = {}
    _version = _info.get('version')
    if isinstance(_version, (list, tuple)):
        _version = '.'.join(str(part) for part in _version)
    try:
        _is_extension = bool(addon_utils.check_extension(_name))
    except Exception:
        _is_extension = _name.startswith('bl_ext.')
    _file = getattr(_module, '__file__', None)
    if _is_extension:
        _source = 'EXTENSION'
    elif _ba_under(_file, _system_scripts):
        _source = 'BUILTIN'
    elif _ba_under(_file, _user_scripts):
        _source = 'USER'
    else:
        _source = 'SYSTEM'
    _items.append({
        'module': _name,
        'name': _info.get('name') or _name,
        'enabled': bool(_enabled),
        'loaded': bool(_loaded),
        'source': _source,
        'version': _version,
        'description': _info.get('description', ''),
        'author': _info.get('author', ''),
        'category': _info.get('category', ''),
        'location': _info.get('location', ''),
        'support': _info.get('support', ''),
        'filepath': _file,
    })
result = {'ok': True, 'addons': _items, 'paths': addon_utils.paths()}
"#;

const ADDON_ENABLE_SHIM: &str = r#"import addon_utils

_name = params['name']
_persist = bool(params.get('persist', True))
_names = {module.__name__ for module in addon_utils.modules(refresh=True)}
if _name not in _names:
    result = {'ok': False, 'error': 'not_found', 'available': sorted(_names)[:80]}
else:
    _before_enabled, _before_loaded = addon_utils.check(_name)
    _changed = False
    if not _before_enabled:
        addon_utils.enable(_name, default_set=_persist, persistent=_persist)
        _changed = True
    _enabled, _loaded = addon_utils.check(_name)
    result = {'ok': True, 'name': _name, 'enabled': bool(_enabled), 'loaded': bool(_loaded), 'changed': _changed}
"#;

const ADDON_DISABLE_SHIM: &str = r#"import addon_utils

_name = params['name']
_persist = bool(params.get('persist', True))
_names = {module.__name__ for module in addon_utils.modules(refresh=True)}
if _name not in _names:
    result = {'ok': False, 'error': 'not_found', 'available': sorted(_names)[:80]}
else:
    _before_enabled, _before_loaded = addon_utils.check(_name)
    _changed = False
    if _before_enabled:
        addon_utils.disable(_name, default_set=_persist)
        _changed = True
    _enabled, _loaded = addon_utils.check(_name)
    result = {'ok': True, 'name': _name, 'enabled': bool(_enabled), 'loaded': bool(_loaded), 'changed': _changed}
"#;

const ADDON_INSTALL_SHIM: &str = r#"import bpy, addon_utils

_path = params['path']
_enable = bool(params.get('enable', True))
_overwrite = bool(params.get('overwrite', False))
_name = params.get('name')

def _ba_install():
    _before = {module.__name__ for module in addon_utils.modules(refresh=True)}
    _errors = []
    try:
        bpy.ops.preferences.addon_install(filepath=_path, overwrite=_overwrite, enable_on_install=_enable)
    except Exception as exc:
        _errors.append('addon_install: ' + type(exc).__name__ + ': ' + str(exc))
        try:
            bpy.ops.extensions.package_install_files(filepath=_path, repo='user_default', enable_on_install=_enable, overwrite=_overwrite)
        except Exception as exc2:
            _errors.append('package_install_files: ' + type(exc2).__name__ + ': ' + str(exc2))
            return {'ok': False, 'error': 'install_failed', 'message': '; '.join(_errors)}
    _modules = list(addon_utils.modules(refresh=True))
    _new = sorted({module.__name__ for module in _modules} - _before)
    if _name:
        _new = sorted(set(_new) | {_name})
    if _enable:
        for _module_name in _new:
            try:
                addon_utils.enable(_module_name, default_set=True, persistent=True)
            except Exception:
                pass
    _status = []
    for _module_name in _new:
        try:
            _enabled, _loaded = addon_utils.check(_module_name)
        except Exception:
            _enabled, _loaded = False, False
        _status.append({'name': _module_name, 'enabled': bool(_enabled), 'loaded': bool(_loaded)})
    return {'ok': True, 'installed': _new, 'addons': _status}

result = _ba_install()
"#;
