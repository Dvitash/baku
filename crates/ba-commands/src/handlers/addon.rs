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
//! `int32_t ba_addon_set_enabled(const char *module, int32_t enabled, int32_t save_userpref, char **out_json)`.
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
    if enabled_only {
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

/// `save_userpref` (default false) is the only switch that writes the user
/// preferences file: daemons share the user's Blender prefs, so without it
/// enable/disable only change the running session.
fn save_userpref(params: &Value) -> Result<bool, CommandError> {
    match params.get("save_userpref") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(save)) => Ok(*save),
        Some(other) => Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("save_userpref must be a boolean, got {other}"),
        )
        .with_hint("Pass save_userpref: true to write the user preferences file, or omit it.")),
    }
}

fn warnings(outcome: &Value) -> Vec<Value> {
    outcome
        .get("warnings")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_string())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Enable or disable `name` through the shim; maps failures and returns the
/// documented result (module, name, enabled, changed, userpref_saved, warnings).
fn set_enabled(
    ctx: &mut CommandContext<'_>,
    params: &Value,
    enable: bool,
) -> Result<Value, CommandError> {
    let name = addon_name(params)?;
    let save = save_userpref(params)?;
    let verb = if enable { "enable" } else { "disable" };
    let outcome = shim_value(
        ctx.engine,
        ADDON_SET_SHIM,
        json!({"name": name, "enable": enable, "save_userpref": save}),
        if enable {
            "<addon.enable>"
        } else {
            "<addon.disable>"
        },
        &format!("addon {verb}"),
        ADDON_TIMEOUT_MS,
    )?;
    if outcome.get("ok").and_then(Value::as_bool) != Some(true) {
        if outcome.get("error").and_then(Value::as_str) == Some("not_found") {
            return Err(not_found(
                name,
                &outcome
                    .get("available")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            ));
        }
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!("Could not {verb} add-on '{name}'"),
        )
        .with_hint("Check details.warnings; the module may be broken or incompatible with 5.3.")
        .with_details(json!({"module": name, "warnings": warnings(&outcome), "result": outcome})));
    }
    if outcome.get("enabled").and_then(Value::as_bool) != Some(enable) {
        let (code, message, hint) = if enable {
            (
                ErrorCode::BlenderError,
                format!("Add-on '{name}' is installed but did not become enabled"),
                "See details.warnings; a register() exception or missing dependency leaves it disabled.",
            )
        } else {
            (
                ErrorCode::InvalidState,
                format!("Add-on '{name}' is still enabled after disable"),
                "The module may auto-enable itself or be a core add-on that cannot be disabled.",
            )
        };
        return Err(CommandError::new(code, message)
            .with_hint(hint)
            .with_details(
                json!({"module": name, "warnings": warnings(&outcome), "result": outcome}),
            ));
    }
    let mut result = json!({
        "module": name,
        "name": outcome.get("label").and_then(Value::as_str),
        "enabled": enable,
        "changed": outcome.get("changed").and_then(Value::as_bool).unwrap_or(false),
        "userpref_saved": outcome.get("userpref_saved").and_then(Value::as_bool) == Some(true),
        "warnings": warnings(&outcome),
    });
    if enable {
        result["version"] = json!(outcome.get("version").and_then(Value::as_str));
    }
    Ok(result)
}

pub fn handle_enable(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    set_enabled(ctx, params, true)
}

pub fn handle_disable(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    set_enabled(ctx, params, false)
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
                "'{}' is a directory; addon.install takes a .py file or .zip archive",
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
        .with_hint("Use an absolute path to a local .py or .zip file."));
    }
    let lower = path.to_ascii_lowercase();
    if !lower.ends_with(".zip") && !lower.ends_with(".py") {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("'{}' is neither a .py add-on nor a .zip archive", path),
        )
        .with_hint(
            "Blender installs add-ons from a .py file and add-ons/extensions from .zip archives.",
        ));
    }
    let enable = params
        .get("enable")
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
    let Some(module) = outcome.get("module").and_then(Value::as_str) else {
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!("Installing '{}' added no add-on module", path),
        )
        .with_hint("Check that the zip contains a top-level add-on folder with __init__.py and valid bl_info, or pass overwrite=true to replace an existing installation.")
        .with_details(json!({"path": path, "reason": outcome})));
    };
    Ok(json!({
        "module": module,
        "name": outcome.get("label").cloned().unwrap_or(Value::Null),
        "version": outcome.get("version").cloned().unwrap_or(Value::Null),
        "installed": outcome.get("installed").and_then(Value::as_bool).unwrap_or(false),
        "enabled": outcome.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "source": "path",
        "path": outcome.get("file").cloned().unwrap_or(Value::Null),
        "warnings": warnings(&outcome),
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

// addon.enable/addon.disable: toggles the module in the running session and its
// in-memory preferences (so addon.list agrees) and writes the preferences file
// only when save_userpref is true.
const ADDON_SET_SHIM: &str = r#"import bpy, addon_utils, contextlib, io

_name = params['name']
_enable = bool(params['enable'])
_save = bool(params.get('save_userpref', False))

def _ba_set():
    _modules = {module.__name__: module for module in addon_utils.modules(refresh=True)}
    if _name not in _modules:
        return {'ok': False, 'error': 'not_found', 'available': sorted(_modules)[:80]}
    try:
        _info = addon_utils.module_bl_info(_modules[_name]) or {}
    except Exception:
        _info = {}
    _version = _info.get('version')
    if isinstance(_version, (list, tuple)):
        _version = '.'.join(str(part) for part in _version)
    _before = bool(addon_utils.check(_name)[0])
    _warnings = []
    _log = io.StringIO()

    def _ba_error(exc):
        _warnings.append(type(exc).__name__ + ': ' + str(exc))

    if _before != _enable:
        try:
            with contextlib.redirect_stdout(_log), contextlib.redirect_stderr(_log):
                if _enable:
                    addon_utils.enable(_name, default_set=True, persistent=True, handle_error=_ba_error)
                else:
                    addon_utils.disable(_name, default_set=True, handle_error=_ba_error)
        except Exception as exc:
            _ba_error(exc)
    _warnings.extend(line.strip() for line in _log.getvalue().splitlines() if line.strip())
    _after = bool(addon_utils.check(_name)[0])
    _saved = False
    if _save and _after == _enable:
        _saved = 'FINISHED' in bpy.ops.wm.save_userpref()
        if not _saved:
            _warnings.append('wm.save_userpref did not finish; the preferences file was not written')
    return {
        'ok': True,
        'enabled': _after,
        'changed': _after != _before,
        'label': _info.get('name') or None,
        'version': str(_version) if _version not in (None, '') else None,
        'userpref_saved': _saved,
        'warnings': _warnings,
    }

result = _ba_set()
"#;

const ADDON_INSTALL_SHIM: &str = r#"import bpy, addon_utils, os, zipfile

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
    _modules = {module.__name__: module for module in addon_utils.modules(refresh=True)}
    _new = sorted(set(_modules) - _before)
    if _name:
        _new = sorted(set(_new) | {_name})
    if not _new:
        # Reinstalled over an existing module (overwrite): name it from the file.
        if _path.lower().endswith('.py'):
            _candidates = {os.path.splitext(os.path.basename(_path))[0]}
        else:
            with zipfile.ZipFile(_path) as _zip:
                _candidates = {entry.split('/')[0] for entry in _zip.namelist()}
                _candidates |= {os.path.splitext(name)[0] for name in _candidates}
        _new = sorted(_candidates & set(_modules))
    if not _new:
        return {'ok': True, 'module': None, 'warnings': _errors}
    if _enable:
        for _module_name in _new:
            try:
                addon_utils.enable(_module_name, default_set=True, persistent=True)
            except Exception as exc:
                _errors.append(_module_name + ': ' + type(exc).__name__ + ': ' + str(exc))
    _module_name = _new[0]
    if len(_new) > 1:
        _errors.append('also installed: ' + ', '.join(_new[1:]))
    _module = _modules.get(_module_name)
    try:
        _info = (addon_utils.module_bl_info(_module) or {}) if _module else {}
    except Exception:
        _info = {}
    _version = _info.get('version')
    if isinstance(_version, (list, tuple)):
        _version = '.'.join(str(part) for part in _version)
    try:
        _enabled = bool(addon_utils.check(_module_name)[0])
    except Exception:
        _enabled = False
    return {
        'ok': True,
        'module': _module_name,
        'label': _info.get('name') or None,
        'version': str(_version) if _version not in (None, '') else None,
        'installed': _module is not None,
        'enabled': _enabled,
        'file': getattr(_module, '__file__', None),
        'warnings': _errors,
    }

result = _ba_install()
"#;
