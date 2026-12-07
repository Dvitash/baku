//! Agent-facing embedded-Python capability (`python.exec`, `python.run_file`).
//!
//! Blender's embedded CPython is exposed to agents on purpose; our orchestration,
//! validation, timeout accounting and result shaping stay in Rust. The C ABI has a
//! single-shot `ba_python_exec` / `ba_python_run_file` with no timeout argument, so
//! Rust supplies a small execution driver (stdout/stderr capture + wall-clock alarm)
//! and accounts for the timeout itself.
//!
//! SHIM_TODO(ba_python_exec_timeout): add
//! `int32_t ba_python_exec_timeout(const char *code, int32_t timeout_ms, char **out_json)`
//! (and `ba_python_run_file_timeout`) in ba_shim.cc so the main-thread SIGALRM driver
//! can be replaced by a C-level watchdog. The Rust handler API stays unchanged.
//! SHIM_TODO(ba_python_exec_interrupt): expose a cooperative interrupt flag so runaway
//! C-extension calls can be cancelled from another thread instead of only between
//! Python bytecodes.

use super::health;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

/// Deliberately no 60 s cap: agents can run long bakes/conversions. 24 h guards overflow.
pub(crate) const MAX_TIMEOUT_MS: i64 = 86_400_000;
const MAX_SCRIPT_BYTES: u64 = 8 * 1024 * 1024;

/// Result of one `ba_python_exec` round-trip.
pub(crate) struct ShimRun {
    pub ok: bool,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub result: Value,
    pub serializable: bool,
    pub traceback: String,
    pub exec_ms: f64,
}

impl ShimRun {
    /// Convert a failed shim run into the matching command error.
    pub(crate) fn ensure_ok(self, what: &str, timeout_ms: i64) -> Result<Self, CommandError> {
        if self.timed_out {
            return Err(CommandError::new(
                ErrorCode::Timeout,
                format!("{} timed out after {} ms", what, timeout_ms),
            )
            .with_hint(
                "Raise timeout_ms (no 60 s cap, maximum 86400000 ms) or split the work into smaller steps.",
            )
            .with_details(json!({
                "stdout": self.stdout,
                "stderr": self.stderr,
                "elapsed_ms": self.exec_ms,
                "timeout_ms": timeout_ms,
            })));
        }
        if !self.ok {
            let summary = traceback_summary(&self.traceback);
            return Err(CommandError::new(
                ErrorCode::BlenderError,
                format!("{} failed: {}", what, summary),
            )
            .with_hint("Blender's Python raised an exception; the session is still alive. Fix the traceback and retry.")
            .with_details(json!({
                "stdout": self.stdout,
                "stderr": self.stderr,
                "traceback": tail(&self.traceback, 2000),
                "elapsed_ms": self.exec_ms,
            })));
        }
        Ok(self)
    }
}

fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

fn traceback_summary(traceback: &str) -> String {
    let line = traceback
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("unknown Python error");
    tail(line, 300)
}

/// JSON string literal is also a valid Python string literal.
fn py_lit(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn json_py_literal(value: &Value) -> String {
    py_lit(&serde_json::to_string(value).unwrap_or_else(|_| "null".to_string()))
}

const DRIVER_TEMPLATE: &str = r#"import json as _ba_json, signal as _ba_signal, sys as _ba_sys, threading as _ba_threading, time as _ba_time
import bpy as _ba_bpy, bmesh as _ba_bmesh, mathutils as _ba_mu, math as _ba_math

class _BaScriptTimeout(BaseException):
    pass

def _ba_timeout_handler(_signum, _frame):
    raise _BaScriptTimeout('python execution timed out')

_ba_ns = {'__name__': @@NAME@@, '__file__': @@FILENAME@@, 'params': _ba_json.loads(@@PARAMS@@), 'argv': _ba_json.loads(@@ARGV@@), 'bpy': _ba_bpy, 'bmesh': _ba_bmesh, 'mathutils': _ba_mu, 'math': _ba_math, 'result': None}
_ba_script_mode = @@SCRIPT_MODE@@
if _ba_script_mode:
    # python.run_file behaves like `python script.py args`: sys.argv = [script] + argv and the
    # script's directory leads sys.path. Both are restored afterwards (sys.path in full, so
    # entries the script itself added do not leak into later calls).
    _ba_old_argv = list(_ba_sys.argv)
    _ba_old_path = list(_ba_sys.path)
    _ba_script_dir = __import__('os').path.dirname(@@FILENAME@@)
    _ba_sys.argv = [@@FILENAME@@] + list(_ba_ns['argv'])
    _ba_sys.path.insert(0, _ba_script_dir)
_ba_fresh_modules = _ba_script_mode and @@FRESH_MODULES@@
if _ba_fresh_modules:
    # No .pyc writes: an edit within the same second and size would otherwise load stale
    # bytecode on the next call (pyc validation uses whole-second mtime + size).
    _ba_old_dont_write_bytecode = _ba_sys.dont_write_bytecode
    _ba_sys.dont_write_bytecode = True
    __import__('importlib').invalidate_caches()
    _ba_modules_before = set(_ba_sys.modules)
_ba_timeout_s = @@TIMEOUT@@
_ba_use_alarm = hasattr(_ba_signal, 'SIGALRM') and _ba_threading.current_thread() is _ba_threading.main_thread()
_ba_old_handler = None
_ba_old_trace = None
_ba_timed_out = False
_ba_start = _ba_time.monotonic()
if _ba_use_alarm:
    _ba_old_handler = _ba_signal.getsignal(_ba_signal.SIGALRM)
    _ba_signal.signal(_ba_signal.SIGALRM, _ba_timeout_handler)
    _ba_signal.setitimer(_ba_signal.ITIMER_REAL, _ba_timeout_s)
else:
    _ba_deadline = _ba_start + _ba_timeout_s
    def _ba_trace(_ba_frame, _ba_event, _ba_arg):
        if _ba_time.monotonic() > _ba_deadline:
            raise _BaScriptTimeout('python execution timed out')
        return _ba_trace
    _ba_old_trace = _ba_sys.gettrace()
    _ba_sys.settrace(_ba_trace)
try:
    try:
        exec(compile(_ba_json.loads(@@CODE@@), @@FILENAME@@, 'exec'), _ba_ns, _ba_ns)
    except _BaScriptTimeout:
        _ba_timed_out = True
finally:
    if _ba_use_alarm:
        _ba_signal.setitimer(_ba_signal.ITIMER_REAL, 0.0)
        _ba_signal.signal(_ba_signal.SIGALRM, _ba_old_handler)
    else:
        _ba_sys.settrace(_ba_old_trace)
    if _ba_script_mode:
        _ba_sys.argv = _ba_old_argv
        _ba_sys.path[:] = _ba_old_path
    if _ba_fresh_modules:
        # Like a fresh `blender -P` process: forget modules this run imported from the script's
        # directory (or fresh_module_paths) so edits are picked up next time. Everything else
        # (stdlib, bpy, add-ons, site-packages, modules imported before the run) stays cached.
        try:
            _ba_os = __import__('os')
            _ba_roots = tuple(_ba_os.path.join(_ba_os.path.realpath(r), '') for r in [_ba_script_dir] + _ba_json.loads(@@FRESH_PATHS@@))
            def _ba_is_fresh_module(_ba_mod):
                _ba_file = getattr(_ba_mod, '__file__', None)
                if not _ba_file:
                    _ba_file = next(iter(getattr(_ba_mod, '__path__', None) or ()), None)
                if not isinstance(_ba_file, str) or not _ba_file:
                    return False
                return _ba_os.path.realpath(_ba_file).startswith(_ba_roots)
            for _ba_name in set(_ba_sys.modules) - _ba_modules_before:
                if _ba_is_fresh_module(_ba_sys.modules.get(_ba_name)):
                    _ba_sys.modules.pop(_ba_name, None)
        except Exception:
            pass
        _ba_sys.dont_write_bytecode = _ba_old_dont_write_bytecode
_ba_value = _ba_ns.get('result')
_ba_serializable = True
if not _ba_timed_out:
    try:
        _ba_json.dumps(_ba_value, allow_nan=False)
    except Exception:
        _ba_serializable = False
        _ba_value = repr(_ba_value)[:4000]
else:
    _ba_value = None
result = {'__ba_python_exec__': True, 'timed_out': _ba_timed_out, 'value': _ba_value, 'serializable': _ba_serializable, 'exec_ms': round((_ba_time.monotonic() - _ba_start) * 1000.0, 3)}
"#;

/// How `run_shim` executes code.
#[derive(Clone, Copy)]
pub(crate) enum RunMode<'a> {
    /// python.exec and internal shims.
    Inline,
    /// python.run_file: `blender -P` script semantics. With `fresh_modules`, modules newly
    /// imported during the run from the script dir or `fresh_module_paths` are dropped from
    /// `sys.modules` afterwards.
    Script {
        fresh_modules: bool,
        fresh_module_paths: &'a [String],
    },
}

/// Execute agent or shim Python through `ba_python_exec`, enforcing `timeout_ms` in Rust.
///
/// In `RunMode::Script` (python.run_file) the code runs as `__main__` with `sys.argv` set to
/// `[filename] + argv` and the file's directory prepended to `sys.path`, both restored after.
pub(crate) fn run_shim(
    engine: &BlenderEngine,
    code: &str,
    params: &Value,
    argv: &Value,
    filename: &str,
    timeout_ms: i64,
    mode: RunMode<'_>,
) -> Result<ShimRun, CommandError> {
    let timeout_ms = timeout_ms.clamp(1, MAX_TIMEOUT_MS);
    let (script_mode, fresh_modules, fresh_module_paths) = match mode {
        RunMode::Inline => (false, false, &[][..]),
        RunMode::Script {
            fresh_modules,
            fresh_module_paths,
        } => (true, fresh_modules, fresh_module_paths),
    };
    let name = if script_mode {
        "__main__"
    } else {
        "__ba_python_exec__"
    };
    let driver = DRIVER_TEMPLATE
        .replace("@@FILENAME@@", &py_lit(filename))
        .replace("@@NAME@@", &py_lit(name))
        .replace(
            "@@SCRIPT_MODE@@",
            if script_mode { "True" } else { "False" },
        )
        .replace(
            "@@FRESH_MODULES@@",
            if fresh_modules { "True" } else { "False" },
        )
        .replace(
            "@@FRESH_PATHS@@",
            &json_py_literal(&json!(fresh_module_paths)),
        )
        .replace("@@PARAMS@@", &json_py_literal(params))
        .replace("@@ARGV@@", &json_py_literal(argv))
        .replace(
            "@@CODE@@",
            &json_py_literal(&Value::String(code.to_string())),
        )
        .replace("@@TIMEOUT@@", &format!("{:.3}", timeout_ms as f64 / 1000.0));

    let started = Instant::now();
    let raw = engine.python_exec(&driver).map_err(|e| {
        CommandError::new(
            if e.code == blender_sys::BA_ERR_INVALID_STATE {
                ErrorCode::InvalidState
            } else {
                ErrorCode::BlenderError
            },
            format!("Embedded Python unavailable: {}", e.message),
        )
        .with_hint("Blender must be built WITH_PYTHON=ON; check session.info and the build recipe.")
    })?;
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;

    let outer: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("ba_python_exec returned invalid JSON: {}", e),
        )
        .with_details(json!({"raw": tail(&raw, 2000)}))
    })?;
    let ok = outer.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let stdout = outer
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stderr = outer
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let traceback = outer
        .get("traceback")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let envelope = outer
        .get("result")
        .and_then(Value::as_object)
        .filter(|o| o.get("__ba_python_exec__").and_then(Value::as_bool) == Some(true));
    let Some(envelope) = envelope else {
        // The C wrapper caught an exception before/while our driver produced its envelope.
        return Ok(ShimRun {
            ok: false,
            timed_out: !ok && traceback.contains("_BaScriptTimeout"),
            stdout,
            stderr,
            result: Value::Null,
            serializable: false,
            traceback,
            exec_ms: total_ms,
        });
    };
    let timed_out = envelope
        .get("timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(ShimRun {
        ok: ok && !timed_out,
        timed_out,
        stdout,
        stderr,
        result: envelope.get("value").cloned().unwrap_or(Value::Null),
        serializable: envelope
            .get("serializable")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        traceback,
        exec_ms: envelope
            .get("exec_ms")
            .and_then(Value::as_f64)
            .unwrap_or(total_ms),
    })
}

/// Run an internal shim; fail with a command error unless it completed successfully.
pub(crate) fn shim_value(
    engine: &BlenderEngine,
    code: &str,
    params: Value,
    filename: &str,
    what: &str,
    timeout_ms: i64,
) -> Result<Value, CommandError> {
    let run = run_shim(
        engine,
        code,
        &params,
        &json!([]),
        filename,
        timeout_ms,
        RunMode::Inline,
    )?;
    let run = run.ensure_ok(what, timeout_ms)?;
    Ok(run.result)
}

/// Without `timeout_ms` a call gets the session's effective `config.python_timeout_ms`
/// (built-in default, config file, env or `config.set`), as the spec documents.
pub(crate) fn default_timeout(config: &BaConfig) -> i64 {
    (config.python_timeout_ms.min(MAX_TIMEOUT_MS as u64) as i64).max(1)
}

pub(crate) fn param_timeout(params: &Value, default: i64) -> Result<i64, CommandError> {
    let Some(value) = params.get("timeout_ms") else {
        return Ok(default);
    };
    let Some(ms) = value.as_i64() else {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "timeout_ms must be an integer number of milliseconds",
        )
        .with_hint("Example: {\"timeout_ms\": 120000} for a two-minute bake."));
    };
    if !(1..=MAX_TIMEOUT_MS).contains(&ms) {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!(
                "timeout_ms must be between 1 and {} (24 hours)",
                MAX_TIMEOUT_MS
            ),
        )
        .with_hint("There is no 60 s cap: pass anything up to 86400000 ms."));
    }
    Ok(ms)
}

fn param_object(params: &Value, key: &str) -> Result<Value, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(json!({})),
        Some(v @ Value::Object(_)) => Ok(v.clone()),
        Some(_) => Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("{} must be a JSON object", key),
        )
        .with_hint(format!("Pass {} as an object, e.g. {{\"a\": 1}}.", key))),
    }
}

fn param_argv(params: &Value) -> Result<Value, CommandError> {
    match params.get("argv") {
        None | Some(Value::Null) => Ok(json!([])),
        Some(v @ Value::Array(_)) => {
            if let Some(arr) = v.as_array()
                && arr.iter().any(|item| !item.is_string())
            {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "argv entries must be strings",
                ));
            }
            Ok(v.clone())
        }
        Some(_) => Err(CommandError::new(
            ErrorCode::ValidationError,
            "argv must be an array of strings",
        )),
    }
}

fn finish(
    run: ShimRun,
    timeout_ms: i64,
    extra: Option<(&str, Value)>,
) -> Result<Value, CommandError> {
    let run = run.ensure_ok("python execution", timeout_ms)?;
    let mut out = json!({
        "stdout": run.stdout,
        "stderr": run.stderr,
        "result": run.result,
        "serializable": run.serializable,
        "elapsed_ms": run.exec_ms,
        // Documented in result_schema for both python commands; ensure_ok turns a timeout
        // into a TIMEOUT error, so a successful result always reports false.
        "timed_out": run.timed_out,
    });
    if let Some((key, value)) = extra {
        out[key] = value;
    }
    Ok(out)
}

pub fn handle_exec(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    // The code may render with Cycles itself (bpy.ops.render.render), which uses this process's
    // device override, so resolve it first.
    crate::handlers::render::ensure_cycles_device(ctx.engine, ctx.config);
    let code = params.get("code").and_then(Value::as_str).unwrap_or("");
    let fingerprint = crate::python_calls::fingerprint(code);
    ctx.state
        .python_calls
        .record(&ctx.state.session_id, "python.exec", &fingerprint, false);
    if code.trim().is_empty() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "code must be a non-empty Python source string",
        )
        .with_hint("Pass e.g. {\"code\": \"result = len(bpy.data.objects)\"}."));
    }
    let script_params = param_object(params, "params")?;
    let timeout_ms = param_timeout(params, default_timeout(ctx.config))?;
    let with_health = health::wanted(ctx, params)?;
    if with_health {
        health::prepare(ctx.engine, ctx.state);
    }
    let run = run_shim(
        ctx.engine,
        code,
        &script_params,
        &json!([]),
        "<python.exec>",
        timeout_ms,
        RunMode::Inline,
    )?;
    let mut out = finish(run, timeout_ms, None)?;
    if out["result"].is_null()
        && let Some(hint) = null_result_hint(code)
    {
        out["hint"] = json!(hint);
    }
    if with_health {
        out["health"] = health::summary(ctx.engine, ctx.state);
    }
    Ok(out)
}

/// For a null result: the snippet built values in top-level names but never assigned `result`.
fn null_result_hint(code: &str) -> Option<String> {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if code.match_indices("result").any(|(at, _)| {
        !code[..at].ends_with(is_ident) && !code[at + "result".len()..].starts_with(is_ident)
    }) {
        return None;
    }
    let mut names: Vec<&str> = Vec::new();
    for line in code.lines() {
        let end = line.find(|c: char| !is_ident(c)).unwrap_or(line.len());
        let (name, rest) = line.split_at(end);
        let rest = rest.trim_start();
        let assigns = rest.starts_with('=') && !rest.starts_with("==")
            || rest.starts_with(':') && rest.contains('=');
        if !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && assigns
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    let shown: Vec<String> = names
        .iter()
        .rev()
        .take(3)
        .map(|n| format!("'{n}'"))
        .collect();
    (!shown.is_empty()).then(|| {
        format!(
            "result is null: the code assigned {} but not result. Assign the value to return, e.g. \
             result = {}.",
            shown.join(", "),
            names.last().unwrap_or(&"value")
        )
    })
}

/// "file <name>: <fingerprint of its code>", or just the name when it cannot be read.
pub(crate) fn run_file_fingerprint(path: &str) -> String {
    let name = Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string());
    match std::fs::read_to_string(path) {
        Ok(code) => format!("file {name}: {}", crate::python_calls::fingerprint(&code)),
        Err(_) => format!("file {name}"),
    }
}

pub fn handle_run_file(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    crate::handlers::render::ensure_cycles_device(ctx.engine, ctx.config);
    let path = params.get("path").and_then(Value::as_str).unwrap_or("");
    let fingerprint = run_file_fingerprint(path);
    ctx.state.python_calls.record(
        &ctx.state.session_id,
        "python.run_file",
        &fingerprint,
        false,
    );
    if path.trim().is_empty() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "path must be a non-empty .py file path",
        )
        .with_hint("Pass an absolute or worktree-relative path, e.g. \"/tmp/recipe.py\"."));
    }
    let meta = std::fs::metadata(Path::new(path)).map_err(|e| {
        let code = if e.kind() == std::io::ErrorKind::NotFound {
            ErrorCode::NotFound
        } else {
            ErrorCode::InternalError
        };
        CommandError::new(code, format!("Cannot read Python file '{}': {}", path, e))
            .with_hint("Use an existing readable .py file; create it with your shell/editor first.")
    })?;
    if !meta.is_file() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("'{}' is not a regular file", path),
        ));
    }
    if meta.len() > MAX_SCRIPT_BYTES {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!(
                "Python file is {} bytes; the limit is {} bytes",
                meta.len(),
                MAX_SCRIPT_BYTES
            ),
        )
        .with_hint("Split large generated scripts into smaller files."));
    }
    let code = std::fs::read_to_string(path).map_err(|e| {
        CommandError::new(
            ErrorCode::ValidationError,
            format!("Cannot read Python file '{}' as UTF-8: {}", path, e),
        )
        .with_hint("Python source must be valid UTF-8.")
    })?;
    let script_params = param_object(params, "params")?;
    let argv = param_argv(params)?;
    let timeout_ms = param_timeout(params, default_timeout(ctx.config))?;
    let fresh_modules = match params.get("fresh_modules") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "fresh_modules must be a boolean",
            ));
        }
    };
    let fresh_module_paths: Vec<String> = match params.get("fresh_module_paths") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(|p| {
                        std::path::absolute(p)
                            .unwrap_or_else(|_| Path::new(p).to_path_buf())
                            .to_string_lossy()
                            .into_owned()
                    })
                    .ok_or_else(|| {
                        CommandError::new(
                            ErrorCode::ValidationError,
                            "fresh_module_paths entries must be strings",
                        )
                    })
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "fresh_module_paths must be an array of directory paths",
            ));
        }
    };
    // Relative paths resolve against the daemon's working directory; the script sees the
    // absolute path as __file__ / sys.argv[0], like `python script.py`.
    let abs = std::path::absolute(path).unwrap_or_else(|_| Path::new(path).to_path_buf());
    let with_health = health::wanted(ctx, params)?;
    if with_health {
        health::prepare(ctx.engine, ctx.state);
    }
    let run = run_shim(
        ctx.engine,
        &code,
        &script_params,
        &argv,
        &abs.to_string_lossy(),
        timeout_ms,
        RunMode::Script {
            fresh_modules,
            fresh_module_paths: &fresh_module_paths,
        },
    )?;
    let mut out = finish(run, timeout_ms, Some(("path", json!(path))))?;
    if with_health {
        out["health"] = health::summary(ctx.engine, ctx.state);
    }
    Ok(out)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("python.exec", handle_exec);
    reg.register("python.run_file", handle_run_file);
}

#[cfg(test)]
mod tests {
    use super::null_result_hint;

    #[test]
    fn a_null_result_names_the_top_level_names_the_code_assigned() {
        let code = "import bpy\nout = {}\nfor o in bpy.data.objects:\n    out[o.name] = 1\n\
                    n: int = len(out)\nif n == 0:\n    pass\nprint(n == 1)\n";
        assert_eq!(
            null_result_hint(code).as_deref(),
            Some(
                "result is null: the code assigned 'n', 'out' but not result. Assign the value to return, e.g. result = n."
            )
        );
        // Code that mentions result (even nested) or assigns nothing gets no hint.
        assert_eq!(null_result_hint("x = 1\nresult = None"), None);
        assert_eq!(
            null_result_hint("def f():\n    global result\n    result = 2\nf()"),
            None
        );
        assert_eq!(
            null_result_hint("print('hi')\nbpy.ops.mesh.primitive_cube_add()"),
            None
        );
        assert!(null_result_hint("my_result = 3").is_some());
    }
}
