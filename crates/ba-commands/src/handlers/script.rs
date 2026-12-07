//! script.run: runs a confined JavaScript program (psychoscript) that calls ba commands.
//!
//! The actor thread, the only one that touches Blender, runs the program for its whole duration
//! (psychoscript's offload off), so its host functions are direct calls: ba calls go through the
//! same deprecated-name canonicalisation, validation and dispatch as a socket request, without
//! the socket, and the RNA binding (D, C: bpy's layer) reaches Blender data in place.
//! A ba-daemon built with --no-default-features leaves the VM out; the command then says so.

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use serde_json::Value;

/// The program's wall-clock budget: timeout_ms, else config.default_timeout_ms.
pub fn timeout_ms(params: &Value, config: &BaConfig) -> u64 {
    params
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(config.default_timeout_ms)
        .max(1)
}

/// The cap on the program's reachable memory in MiB.
pub fn max_heap_mb(params: &Value) -> u64 {
    params
        .get("max_heap_mb")
        .and_then(Value::as_u64)
        .unwrap_or(1024)
        .max(1)
}

/// The cap on the bytes of logs and result kept.
pub fn max_output_bytes(params: &Value) -> u64 {
    params
        .get("max_output_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(4 << 20)
        .max(1)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("script.run", run);
}

#[cfg(not(feature = "script"))]
fn run(_ctx: &mut CommandContext<'_>, _params: &Value) -> Result<Value, CommandError> {
    Err(CommandError::new(
        ErrorCode::InvalidState,
        "script.run is not built into this ba-daemon (built with --no-default-features)",
    )
    .with_hint("Rebuild ba-daemon with its default features, or chain commands with ba batch."))
}

#[cfg(feature = "script")]
fn run(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    vm::run(ctx, params)
}

#[cfg(feature = "script")]
mod vm {
    use super::*;
    use crate::eval::Pending;
    use blender_sys::rna;
    use psychoscript::{
        Args, DiagnosticKind, HostCtx, HostError, HostFunction, HostValue, Limits, Outcome,
        ProgramOptions, RunOutcome, Runtime, Suspender, TypedArray, TypedKind, Val,
    };
    use serde_json::{Map, json};
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::{Duration, Instant};

    /// ba results nest deeper than the VM's default of 32 (scene graphs, node trees).
    const MAX_VALUE_DEPTH: usize = 128;
    /// How long to wait for the program when it is not ready (a timeout or slice wakes it).
    const CANCEL_POLL: Duration = Duration::from_millis(5);
    /// Operators that run Python, refused inside a script like python.* itself.
    const PYTHON_OPERATORS: [&str; 3] = [
        "script.python_file_run",
        "script.execute_preset",
        "text.run_script",
    ];

    /// The JavaScript side of the RNA binding (D, C): one accessor prototype per RNA type,
    /// built from the type's description on first use, over the __rna host functions. Kept
    /// on its own first line (Runtime::program_lines), so the program's lines keep their
    /// numbers less one, and errors raised in it are located in the program. D and C are
    /// globals, so imported modules see them too.
    const PRELUDE: &str = r#"
const __T = [];
const __VP = new Map();
const __CK = [];
const __CG = function (k) { const n = +k; const e = String(n) === k ? __rna.at(this.__h, n) : __rna.key(this.__h, k); return e < 0 ? undefined : __wrap(e); };
const __CS = function (k) { throw new TypeError(this.__type + "['" + k + "'] = ...: collections are changed through their functions (new, link, remove, ...)"); };
const __SG = function () { return undefined; };
const __SS = function (k) { const e = new TypeError("'" + this.__type + "' object has no attribute '" + k + "'"); e.code = "RNA_TYPE"; throw e; };
function __wrap(e) { if (e === null || e === undefined || e < 0) return null; const t = e % 65536; const p = __proto(t); const c = __CK[t]; const o = __rna.hi(p, c ? __CG : __SG, c ? __CS : __SS); Object.defineProperty(o, "__h", { value: e }); return o; }
function __un(v) { if (v !== null && typeof v === "object" && v.__o !== undefined) return v.toArray(); return v; }
function __kind(a) { const n = a && a.constructor ? a.constructor.name : ""; const k = { Int32Array: 0, Int16Array: 1, Float64Array: 4, Float32Array: 5, Uint8Array: 6, Uint16Array: 7, BigInt64Array: 8, BigUint64Array: 9, Int8Array: 10 }[n]; if (k === undefined) { throw new TypeError("foreach_get/foreach_set take a typed array, got " + (n || typeof a)); } return k; }
const __SB = {
  keyframe_insert(data_path, index, frame) { if (index !== null && typeof index === "object") { frame = index.frame; index = index.index; } __rna.kf(this.__h, data_path, index === undefined ? -1 : index, frame === undefined ? null : frame); return true; },
  toString() { return "<" + this.__type + ">"; },
};
const __VB = {
  toArray() { return __rna.get(this.__o, this.__i); },
  [Symbol.iterator]() { return this.toArray()[Symbol.iterator](); },
  toJSON() { return this.toArray(); },
  toString() { return "[" + this.toArray().join(", ") + "]"; },
};
["x", "y", "z", "w"].forEach((k, n) => { Object.defineProperty(__VB, k, { get() { return __rna.geti(this.__o, this.__i, n); }, set(v) { __rna.seti(this.__o, this.__i, n, v); } }); });
function __vec(o, i, len, key) { let p = __VP.get(key); if (p === undefined) { p = Object.create(__VB); for (let n = 0; n < len; n++) { Object.defineProperty(p, n, { get() { return __rna.geti(this.__o, this.__i, n); }, set(v) { __rna.seti(this.__o, this.__i, n, v); } }); } Object.defineProperty(p, "length", { value: len }); __VP.set(key, p); } const v = Object.create(p); v.__o = o; v.__i = i; return v; }
const __CB = {
  get length() { return __rna.len(this.__h); },
  get(k, d) { const e = typeof k === "number" ? __rna.at(this.__h, k) : __rna.key(this.__h, String(k)); return e < 0 ? (d === undefined ? null : d) : __wrap(e); },
  at(i) { return this.get(i); },
  values() { return __rna.items(this.__h).map(__wrap); },
  keys() { return this.values().map((o) => o.name); },
  entries() { return this.values().map((o) => [o.name, o]); },
  [Symbol.iterator]() { return this.values()[Symbol.iterator](); },
  forEach(f) { this.values().forEach(f); },
  map(f) { return this.values().map(f); },
  filter(f) { return this.values().filter(f); },
  find(f) { if (typeof f === "function") { return this.values().find(f); } return this.keys().indexOf(f); },
  foreach_get(attr, arr) { __rna.foreach(this.__h, attr, arr, false, __kind(arr)); },
  foreach_set(attr, arr) { __rna.foreach(this.__h, attr, arr, true, __kind(arr)); },
  toString() { return "<" + this.__type + ">"; },
};
function __args(name, names, args) {
  let n = args.length; let kw = null;
  if (n > 0) { const last = args[n - 1]; if (last !== null && typeof last === "object" && !Array.isArray(last) && last.__h === undefined && last.__o === undefined && !ArrayBuffer.isView(last)) { kw = last; n--; } }
  if (n > names.length) { throw new TypeError(name + "() takes " + names.length + " arguments (" + names.join(", ") + "), got " + n); }
  const out = [];
  for (let i = 0; i < names.length; i++) { out.push(i < n ? __un(args[i]) : (kw !== null && kw[names[i]] !== undefined ? __un(kw[names[i]]) : undefined)); }
  if (kw !== null) { for (const k of Object.keys(kw)) { if (!names.includes(k)) { throw new TypeError(name + "(): unexpected argument '" + k + "'; parameters: " + names.join(", ")); } } }
  return out;
}
function __proto(t) {
  const known = __T[t]; if (known !== undefined) { return known; }
  const info = JSON.parse(__rna.type(t));
  const p = Object.create(info.coll ? __CB : __SB);
  __CK[t] = info.coll;
  p.__type = info.coll ? (info.name || info.item + " collection") : info.name;
  info.props.forEach((d, i) => {
    const kind = d[1]; const len = d[2]; let get;
    if (kind === "p" || kind === "c") { get = function () { return __wrap(__rna.get(this.__h, i)); }; }
    else if (len > 0) { const key = t * 65536 + i; get = function () { return __vec(this.__h, i, len, key); }; }
    else { get = function () { return __rna.get(this.__h, i); }; }
    Object.defineProperty(p, d[0], { get, set(v) { __rna.set(this.__h, i, __un(v)); } });
  });
  info.funcs.forEach((d, fi) => {
    const name = d[0]; const names = d[1].map((x) => x[0]); const ret = d[2];
    p[name] = function (...args) { const r = __rna.call(this.__h, fi, __args(name, names, args)); return ret === "p" ? __wrap(r) : r; };
  });
  __T[t] = p; return p;
}
__rna.global("D", __wrap(__rna.root(0)));
__rna.global("C", __wrap(__rna.root(1)));
__rna.global("globalThis", __rna.hi(Object.prototype, __rna.gget, __rna.gset));
const __OM = new Map();
function __nm(v) { return v !== null && typeof v === "object" && v.__h !== undefined ? v.name : Array.isArray(v) ? v.map(__nm) : v; }
function __names(o) { if (o === undefined || o === null) return null; const r = {}; for (const k of Object.keys(o)) { r[k] = __nm(o[k]); } return JSON.stringify(r); }
function __opfn(id) { const f = function (kw, override) { return __rna.op(id, __names(kw === undefined ? {} : kw), __names(override)); }; f.poll = function () { return __rna.op(id, null, null); }; return f; }
function __opmod(m) { let o = __OM.get(m); if (o === undefined) { const fns = new Map(); o = __rna.hi(Object.prototype, function (n) { let f = fns.get(n); if (f === undefined) { f = __opfn(m + "." + n); fns.set(n, f); } return f; }, undefined); __OM.set(m, o); } return o; }
__rna.global("bpy", Object.freeze({ data: D, context: C, ops: __rna.hi(Object.prototype, __opmod, undefined) }));
"#;

    fn prelude() -> &'static str {
        static LINE: OnceLock<String> = OnceLock::new();
        LINE.get_or_init(|| {
            PRELUDE
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
    }

    /// A program location without the prelude's line.
    fn program_location(location: Option<(u32, u32)>) -> Option<(u32, u32)> {
        location.map(|(line, column)| (line.saturating_sub(1).max(1), column))
    }

    type HostWork = Box<dyn FnOnce(&mut CommandContext<'_>) -> Result<Reply, CommandError>>;

    /// What a bulk.* call gives back to the program.
    enum Reply {
        Json(Value),
        /// Dense per-vertex weights of named vertex groups.
        Weights {
            vertices: usize,
            groups: Vec<(String, Vec<f32>)>,
        },
    }

    struct MeshArrays {
        object: String,
        positions: Vec<f32>,
        face_vertices: Vec<i32>,
        face_sizes: Vec<i32>,
        smooth: bool,
    }

    #[derive(Default)]
    struct Stats {
        count: u64,
        ms: f64,
        commands: BTreeMap<String, (u64, u64, f64)>,
        first_error: Option<Value>,
        last_error: Option<CommandError>,
    }

    /// The run in progress on this thread, the actor's: the program's host functions reach the
    /// session through it. Set only while run drives the program here, so a host function that
    /// ran anywhere else would find it unset.
    struct Active {
        ctx: *mut CommandContext<'static>,
        stats: Stats,
    }

    thread_local! {
        static ACTIVE: Cell<*mut Active> = const { Cell::new(std::ptr::null_mut()) };
    }

    /// Clears ACTIVE when run ends, a panic included.
    struct ActiveGuard;

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            ACTIVE.with(|active| active.set(std::ptr::null_mut()));
        }
    }

    /// Whether this thread is running a script: Blender (and the RNA binding) is reachable.
    fn on_session_thread() -> bool {
        !ACTIVE.with(Cell::get).is_null()
    }

    /// f with the session and stats of the script running on this thread.
    fn with_session<R>(f: impl FnOnce(&mut CommandContext<'_>, &mut Stats) -> R) -> Option<R> {
        let active = ACTIVE.with(Cell::get);
        if active.is_null() {
            return None;
        }
        // SAFETY: ACTIVE points at run's Active, alive while run drives the program on this
        // thread; host functions run one at a time and none runs another, so this is the only
        // reference meanwhile.
        let active = unsafe { &mut *active };
        let ctx = unsafe { &mut *active.ctx };
        Some(f(ctx, &mut active.stats))
    }

    fn handlers() -> &'static HandlerRegistry {
        static HANDLERS: OnceLock<HandlerRegistry> = OnceLock::new();
        HANDLERS.get_or_init(HandlerRegistry::new)
    }

    /// RNA writes are pending evaluation for the commands that read evaluated state.
    fn note_rna_writes(ctx: &mut CommandContext<'_>) {
        if rna::sync(false) {
            ctx.state.dirty = true;
            crate::eval::mark(ctx.state, Pending::Tagged);
        }
    }

    pub(super) fn run(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
        let code = params
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let data = params.get("params").cloned().unwrap_or_else(|| json!({}));
        let max_source = ctx.config.script_max_source_bytes as usize;
        if code.len() > max_source {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "script.run: the program is {} bytes, over config.script_max_source_bytes {max_source}",
                    code.len()
                ),
            )
            .with_hint("Raise config.script_max_source_bytes, or split the program into modules (module_paths).")
            .with_details(json!({"bytes": code.len(), "script_max_source_bytes": max_source})));
        }
        let roots = module_roots(params, ctx.config)?;
        let code = crate::handlers::script_modules::rewrite(&code, None, &roots, false)
            .map_err(|message| {
                CommandError::new(ErrorCode::ValidationError, format!("script.run: {message}"))
                    .with_hint("Imports load files under module_paths (or config.script_module_paths): import './x.js' or 'dir/x.js', never an absolute path or one leaving them.")
            })?;
        let loader = Arc::new(crate::handlers::script_modules::Loader {
            roots,
            max_source_bytes: max_source,
            stats: Default::default(),
        });
        let module_stats = Arc::clone(&loader.stats);
        let limits = Limits {
            timeout_ms: Some(super::timeout_ms(params, ctx.config)),
            max_heap_bytes: Some(super::max_heap_mb(params) << 20),
            max_output_bytes: Some(super::max_output_bytes(params) as usize),
            max_value_depth: Some(MAX_VALUE_DEPTH),
            max_source_bytes: Some(max_source + prelude().len() + 1),
            ..Limits::default()
        };
        // Every command with a handler, except those that need the socket or would recurse.
        let commands: Vec<String> = ctx
            .registry
            .names()
            .into_iter()
            .filter(|name| ctx.registered_commands.contains(name))
            .filter(|name| name != "script.run" && !name.starts_with("job."))
            .collect();

        let started = Instant::now();
        // An older library has no RNA binding: the program runs without D and C.
        let with_rna = rna::available();
        if with_rna {
            rna::begin().map_err(crate::handlers::scene::shim_err)?;
        }
        // The program runs on this thread, Blender's, so every RNA access is a direct call; its
        // host functions reach ctx through ACTIVE while it runs.
        let mut active = Active {
            ctx: (ctx as *mut CommandContext<'_>).cast(),
            stats: Stats::default(),
        };
        let outcome = {
            let _guard = ActiveGuard;
            ACTIVE.with(|slot| slot.set(&mut active));
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute(&code, data, limits, &commands, loader, with_rna)
            }))
        };
        if rna::end() {
            ctx.state.dirty = true;
            crate::eval::mark(ctx.state, Pending::Tagged);
        }
        let modules = module_stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match outcome {
            Ok(Some(outcome)) => finish(outcome, active.stats, modules, started),
            Ok(None) => Err(cancelled()),
            Err(_) => Err(CommandError::new(
                ErrorCode::InternalError,
                "the script VM panicked; the session is unaffected",
            )),
        }
    }

    /// One ba call from the program, run here on the actor thread.
    fn call(
        ctx: &mut CommandContext<'_>,
        cmd: &str,
        mut params: Value,
        location: Option<(u32, u32)>,
        stats: &mut Stats,
    ) -> Result<Value, CommandError> {
        let started = Instant::now();
        if let Some(fingerprint) = python_fingerprint(cmd, &params) {
            let state = &mut *ctx.state;
            state
                .python_calls
                .record(&state.session_id, cmd, &fingerprint, true);
            let result = Err(no_python(cmd));
            record(stats, cmd, &result, location, started);
            return result;
        }
        let result = ba_spec::deprecated::canonicalize(cmd, &mut params)
            .map_err(|message| {
                CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Invalid parameters for '{cmd}': {message}"),
                )
                .with_hint(format!(
                    "Run `ba describe {cmd}` to see the parameter names."
                ))
            })
            .and_then(|warnings| {
                let mut value = handlers().dispatch(
                    cmd,
                    &params,
                    ctx.engine,
                    ctx.state,
                    ctx.config,
                    ctx.registry,
                )?;
                ba_spec::deprecated::attach_warnings(&mut value, &warnings);
                Ok(value)
            });
        record(stats, cmd, &result, location, started);
        result
    }

    /// The fingerprint of a call that would run Python: python.*, or ops.call of an operator
    /// that runs a Python file or text block.
    fn python_fingerprint(cmd: &str, params: &Value) -> Option<String> {
        let text = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or("");
        match cmd {
            "python.exec" => Some(crate::python_calls::fingerprint(text("code"))),
            "python.run_file" => Some(crate::handlers::python::run_file_fingerprint(text("path"))),
            "ops.call" if PYTHON_OPERATORS.contains(&text("op")) => {
                Some(format!("ops.call {}", text("op")))
            }
            _ => None,
        }
    }

    fn no_python(cmd: &str) -> CommandError {
        CommandError::new(
            ErrorCode::InvalidState,
            format!("{cmd} cannot run inside script.run: scripts replace Python, so needing it here means a command is missing"),
        )
        .with_hint("Use existing commands (ba search <words>), or call python.exec outside the script. The attempt is counted in session.info python.script_attempts.")
    }

    fn cancelled() -> CommandError {
        CommandError::new(ErrorCode::JobCancelled, "script.run cancelled")
    }

    fn record<T>(
        stats: &mut Stats,
        cmd: &str,
        result: &Result<T, CommandError>,
        location: Option<(u32, u32)>,
        started: Instant,
    ) {
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        stats.count += 1;
        stats.ms += ms;
        let entry = stats.commands.entry(cmd.to_string()).or_default();
        entry.0 += 1;
        entry.2 += ms;
        if let Err(error) = result {
            entry.1 += 1;
            if stats.first_error.is_none() {
                let mut first =
                    json!({"command": cmd, "code": error.code.as_str(), "message": error.message});
                if let Some(hint) = &error.fix_hint {
                    first["fix_hint"] = json!(hint);
                }
                if let Some((line, column)) = location {
                    first["line"] = json!(line);
                    first["column"] = json!(column);
                }
                stats.first_error = Some(first);
            }
            stats.last_error = Some(error.clone());
        }
    }

    /// Replace a mesh object's geometry from flat arrays (xyz per vertex; face vertex
    /// indices and per-face sizes), as mesh.from_data does without JSON.
    fn mesh_upload(ctx: &mut CommandContext<'_>, mesh: &MeshArrays) -> Result<Value, CommandError> {
        let invalid = |message: &str| {
            CommandError::new(ErrorCode::ValidationError, format!("bulk.mesh_upload: {message}"))
                .with_hint("Pass {object, positions: Float32Array (x, y, z per vertex), face_vertices: Int32Array, face_sizes: Int32Array}.")
        };
        if !mesh.positions.len().is_multiple_of(3) {
            return Err(invalid("positions length must be a multiple of 3"));
        }
        let corners: i64 = mesh.face_sizes.iter().map(|size| i64::from(*size)).sum();
        if mesh.face_sizes.iter().any(|size| *size < 3)
            || corners != mesh.face_vertices.len() as i64
        {
            return Err(invalid(
                "face_sizes must be at least 3 each and sum to face_vertices' length",
            ));
        }
        let vertices = (mesh.positions.len() / 3) as i64;
        if mesh
            .face_vertices
            .iter()
            .any(|index| i64::from(*index) >= vertices || *index < 0)
        {
            return Err(invalid("face_vertices holds an index outside positions"));
        }
        ctx.state.dirty = true;
        ctx.engine
            .mesh_upload(
                &mesh.object,
                &mesh.positions,
                &mesh.face_vertices,
                &mesh.face_sizes,
                mesh.smooth,
            )
            .map_err(crate::handlers::scene::shim_err)?;
        if !mesh.smooth {
            crate::handlers::mesh::set_smooth(ctx.engine, &mesh.object, false)?;
        }
        Ok(json!({"object": mesh.object, "vertices": vertices, "polygons": mesh.face_sizes.len()}))
    }

    fn execute(
        code: &str,
        data: Value,
        limits: Limits,
        commands: &[String],
        loader: Arc<crate::handlers::script_modules::Loader>,
        with_rna: bool,
    ) -> Option<Outcome> {
        let import = HostValue::Function(import_fn(loader));
        let bulk = bulk();
        let mut ba = namespace("", commands);
        // Also ba.bulk: agents look for everything under ba.
        if let HostValue::Object(entries) = &mut ba {
            entries.push(("bulk".into(), bulk.clone()));
        }
        let data = HostValue::from_json(&data);
        let (rna, prelude) = if with_rna {
            (rna_functions(), prelude())
        } else {
            let unavailable =
                HostValue::Object(vec![("unavailable".into(), rna::UNAVAILABLE.into())]);
            (
                HostValue::Object(vec![
                    ("D".into(), unavailable.clone()),
                    ("C".into(), unavailable),
                ]),
                "const D = __rna.D; const C = __rna.C;",
            )
        };
        let source = format!("{prelude}\n{code}");
        let program = Runtime::make()
            .globals(move |_| {
                [
                    ("ba", ba.clone()),
                    ("bulk", bulk.clone()),
                    ("params", data.clone()),
                    ("__rna", rna.clone()),
                    (crate::handlers::script_modules::IMPORT_FN, import.clone()),
                    (
                        crate::handlers::script_modules::MODULES_GLOBAL,
                        HostValue::Object(Vec::new()),
                    ),
                ]
            })
            .limits(limits)
            .offload(false)
            .program_lines(2, u32::MAX)
            .program(source.as_str(), &ProgramOptions::default());
        // job.cancel of a background script: the program computes on this thread, so a watcher
        // stops it at its next step; host calls check the flag themselves.
        let _watch = crate::handlers::jobs::current_scope()
            .map(|scope| CancelWatch::start(Arc::clone(&scope.cancel), program.suspender()));
        match block_on(program.run_resumable_async())? {
            Ok(RunOutcome::Done(outcome)) => Some(outcome),
            Ok(RunOutcome::Suspended(_)) | Err(_) => None,
        }
    }

    /// Marks a module whose top level is running, to report an import cycle instead of looping.
    const LOADING: &str = "\u{0}loading";

    /// The module paths: module_paths, else config.script_module_paths.
    fn module_roots(
        params: &Value,
        config: &ba_protocol::BaConfig,
    ) -> Result<crate::handlers::script_modules::Roots, CommandError> {
        let paths: Vec<std::path::PathBuf> =
            match params.get("module_paths").and_then(Value::as_array) {
                Some(list) => list
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ba_protocol::platform::expand_home)
                    .collect(),
                None => config.script_module_paths.clone(),
            };
        crate::handlers::script_modules::Roots::new(&paths).map_err(|message| {
            CommandError::new(ErrorCode::ValidationError, format!("script.run: {message}"))
                .with_hint(
                    "module_paths (or config.script_module_paths) must name existing directories.",
                )
        })
    }

    /// `__ba_import`: run a module file once per run and give its exports.
    fn import_fn(loader: Arc<crate::handlers::script_modules::Loader>) -> HostFunction {
        use crate::handlers::script_modules::{MODULES_GLOBAL, load};
        HostFunction::direct(move |ctx, args| {
            let key = ctx
                .text(args.get(0))
                .map(|t| t.into_owned())
                .unwrap_or_default();
            let memo = ctx.get_global(MODULES_GLOBAL)?;
            let have = ctx.get(memo, &key)?;
            if !have.is_undefined() {
                if ctx.text(have).as_deref() == Some(LOADING) {
                    let name = loader.roots.display(std::path::Path::new(&key));
                    return Err(ctx.error(&format!("import cycle through {name}")));
                }
                return Ok(have);
            }
            let module = match load(
                std::path::Path::new(&key),
                &loader.roots,
                loader.max_source_bytes,
                &loader.stats,
            ) {
                Ok(module) => module,
                Err(message) => return Err(ctx.error(&format!("import failed: {message}"))),
            };
            let loading = ctx.string(LOADING);
            ctx.set(memo, &key, loading)?;
            let exports = ctx.eval_compiled(&module)?;
            ctx.set(memo, &key, exports)?;
            Ok(exports)
        })
    }

    /// A thread that suspends the run once its job is cancelled; it ends with the run.
    struct CancelWatch {
        done: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl CancelWatch {
        fn start(cancel: Arc<AtomicBool>, suspender: Suspender) -> Self {
            let done = Arc::new(AtomicBool::new(false));
            let watching = Arc::clone(&done);
            let thread = std::thread::Builder::new()
                .name("ba-script-cancel".into())
                .spawn(move || {
                    while !watching.load(Ordering::Relaxed) {
                        // A suspend is refused while a host call runs; the call checks the flag.
                        if cancel.load(Ordering::Relaxed) && suspender.suspend(None).is_ok() {
                            return;
                        }
                        std::thread::sleep(CANCEL_POLL);
                    }
                })
                .ok();
            Self { done, thread }
        }
    }

    impl Drop for CancelWatch {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct Unpark(std::thread::Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    /// Drive the future on this thread; None once the job is cancelled.
    fn block_on<F: Future>(future: F) -> Option<F::Output> {
        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if crate::handlers::jobs::is_cancelled() {
                return None;
            }
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return Some(output);
            }
            std::thread::park_timeout(CANCEL_POLL);
        }
    }

    /// The `ba` global: `ba.<category>.<command>(params)` for every callable command, as
    /// plain objects, so a name that is not a command reads as undefined.
    fn namespace(prefix: &str, commands: &[String]) -> HostValue {
        let mut keys: Vec<&str> = commands
            .iter()
            .filter_map(|name| name.strip_prefix(prefix)?.split('.').next())
            .collect();
        keys.dedup();
        HostValue::Object(
            keys.into_iter()
                .map(|key| {
                    let name = format!("{prefix}{key}");
                    let value = if commands.contains(&name) {
                        HostValue::Function(command_fn(name))
                    } else {
                        namespace(&format!("{name}."), commands)
                    };
                    (key.into(), value)
                })
                .collect(),
        )
    }

    /// A command as a function of the program: it runs at the call, in order, and the program
    /// gets a promise of its result.
    fn command_fn(cmd: String) -> HostFunction {
        HostFunction::new(move |args, call| {
            let params = match args.first() {
                None | Some(HostValue::Undefined) | Some(HostValue::Null) => json!({}),
                Some(value) => value.to_json().unwrap_or(Value::Null),
            };
            let location = program_location(call.location());
            let result = with_session(|ctx, stats| {
                if crate::handlers::jobs::is_cancelled() {
                    return Err(cancelled());
                }
                // The command sees the script's RNA writes; a mutating one may change or free
                // anything the script holds handles to.
                note_rna_writes(ctx);
                let result = self::call(ctx, &cmd, params, location, stats);
                if ctx.registry.get(&cmd).is_none_or(|spec| spec.mutating) {
                    rna::sync(true);
                }
                result
            });
            let value = match result {
                Some(Ok(value)) => Ok(HostValue::from_json(&value)),
                Some(Err(error)) if error.code == ErrorCode::JobCancelled => {
                    Err(HostValue::Interrupt)
                }
                Some(Err(error)) => Err(error_value(&cmd, &error)),
                None => Err(not_serving(&cmd)),
            };
            psychoscript::Returned::Pending(Box::pin(std::future::ready(value)))
        })
    }

    fn not_serving(name: &str) -> HostValue {
        HostValue::Error(Box::new(HostError::new(format!(
            "{name}: the session is no longer serving this script"
        ))))
    }

    /// Run a bulk.* call's work with the session and turn its reply into the program's value.
    fn host_call(
        name: &'static str,
        location: Option<(u32, u32)>,
        work: HostWork,
    ) -> Result<HostValue, HostValue> {
        let location = program_location(location);
        let result = with_session(|ctx, stats| {
            let started = Instant::now();
            let result = if crate::handlers::jobs::is_cancelled() {
                Err(cancelled())
            } else {
                note_rna_writes(ctx);
                ctx.state.dirty = true;
                let result = work(ctx);
                rna::sync(true);
                result
            };
            record(stats, name, &result, location, started);
            result
        });
        match result {
            Some(Ok(Reply::Json(value))) => Ok(HostValue::from_json(&value)),
            Some(Ok(Reply::Weights { vertices, groups })) => Ok(HostValue::Object(vec![
                ("vertices".into(), HostValue::from(vertices as f64)),
                (
                    "groups".into(),
                    HostValue::Array(
                        groups
                            .into_iter()
                            .map(|(group, weights)| {
                                Some(HostValue::Object(vec![
                                    ("name".into(), HostValue::from(group.as_str())),
                                    (
                                        "weights".into(),
                                        HostValue::TypedArray(TypedArray::from_f32(&weights)),
                                    ),
                                ]))
                            })
                            .collect(),
                    ),
                ),
            ])),
            Some(Err(error)) if error.code == ErrorCode::JobCancelled => Err(HostValue::Interrupt),
            Some(Err(error)) => Err(error_value(name, &error)),
            None => Err(not_serving(name)),
        }
    }

    /// The `bulk` global: calls that take or give typed arrays.
    fn bulk() -> HostValue {
        let upload = HostFunction::new(move |args, call| {
            let mesh = mesh_arrays(args.first());
            host_call(
                "bulk.mesh_upload",
                call.location(),
                Box::new(move |ctx| {
                    mesh.and_then(|mesh| mesh_upload(ctx, &mesh))
                        .map(Reply::Json)
                }),
            )
        });
        let vertex_groups = HostFunction::new(move |args, call| {
            let parsed = vertex_group_arrays(args.first());
            host_call(
                "bulk.vertex_groups",
                call.location(),
                Box::new(move |ctx| {
                    let (object, groups, remove, clear) = parsed?;
                    crate::handlers::armature::apply_vertex_groups(
                        ctx.engine, &object, &groups, &remove, clear,
                    )
                    .map(Reply::Json)
                }),
            )
        });
        let weights = HostFunction::new(move |args, call| {
            let arg = args.first();
            let object = string_field(arg, "object");
            let only: Option<Vec<String>> = match arg.and_then(|a| a.get("groups")) {
                Some(HostValue::Array(items)) => Some(
                    items
                        .iter()
                        .flatten()
                        .filter_map(|v| match v {
                            HostValue::String(s) => Some(s.to_string_lossy().into_owned()),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            };
            host_call(
                "bulk.vertex_group_weights",
                call.location(),
                Box::new(move |ctx| {
                    let object = object.ok_or_else(|| {
                        bulk_invalid(
                            "bulk.vertex_group_weights",
                            "'object' must be a mesh object name",
                        )
                    })?;
                    let listed = crate::handlers::armature::apply_vertex_groups(
                        ctx.engine,
                        &object,
                        &[],
                        &[],
                        false,
                    )?;
                    let vertices = listed["vertices"].as_u64().unwrap_or(0) as usize;
                    let names: Vec<String> = match only {
                        Some(names) => names,
                        None => listed["groups"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|g| g["name"].as_str().map(str::to_string))
                            .collect(),
                    };
                    let mut groups = Vec::with_capacity(names.len());
                    for name in names {
                        let weights = ctx
                            .engine
                            .vertex_group_weights(&object, &name, vertices)
                            .map_err(crate::handlers::scene::shim_err)?;
                        groups.push((name, weights));
                    }
                    Ok(Reply::Weights { vertices, groups })
                }),
            )
        });
        HostValue::Object(vec![
            ("mesh_upload".into(), HostValue::Function(upload)),
            ("vertex_groups".into(), HostValue::Function(vertex_groups)),
            ("vertex_group_weights".into(), HostValue::Function(weights)),
        ])
    }

    fn bulk_invalid(name: &str, message: &str) -> CommandError {
        CommandError::new(ErrorCode::ValidationError, format!("{name}: {message}")).with_hint(
            format!("Run ba describe script.run for {name}'s arguments."),
        )
    }

    fn string_field(arg: Option<&HostValue>, key: &str) -> Option<String> {
        match arg.and_then(|a| a.get(key)) {
            Some(HostValue::String(s)) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        }
    }

    type VertexGroupArgs = (
        String,
        Vec<crate::handlers::armature::GroupWeights>,
        Vec<String>,
        bool,
    );

    /// The arguments of `bulk.vertex_groups`: weights a Float32Array (or one number with
    /// indices), indices an Int32Array (omit for one weight per vertex).
    fn vertex_group_arrays(arg: Option<&HostValue>) -> Result<VertexGroupArgs, CommandError> {
        const NAME: &str = "bulk.vertex_groups";
        let object = string_field(arg, "object")
            .ok_or_else(|| bulk_invalid(NAME, "'object' must be a mesh object name"))?;
        let mode_of = |value: Option<&HostValue>| match value {
            None => Ok(0),
            Some(HostValue::String(s)) => match s.to_string_lossy().as_ref() {
                "REPLACE" => Ok(0),
                "ADD" => Ok(1),
                "SUBTRACT" => Ok(2),
                _ => Err(bulk_invalid(NAME, "mode must be REPLACE, ADD or SUBTRACT")),
            },
            Some(_) => Err(bulk_invalid(NAME, "mode must be a string")),
        };
        let default_mode = mode_of(arg.and_then(|a| a.get("mode")))?;
        let mut groups = Vec::new();
        if let Some(HostValue::Array(items)) = arg.and_then(|a| a.get("groups")) {
            for item in items.iter().flatten() {
                let name = string_field(Some(item), "name")
                    .ok_or_else(|| bulk_invalid(NAME, "every group needs a name"))?;
                let indices = match item.get("indices") {
                    None | Some(HostValue::Undefined) => Vec::new(),
                    value => typed(value, TypedKind::I32, i32::from_le_bytes).ok_or_else(|| {
                        bulk_invalid(
                            NAME,
                            &format!("group '{name}': indices must be an Int32Array"),
                        )
                    })?,
                };
                let weights = match item.get("weights") {
                    Some(HostValue::Number(n)) if !indices.is_empty() => vec![*n as f32],
                    value => typed(value, TypedKind::F32, f32::from_le_bytes).ok_or_else(|| {
                        bulk_invalid(NAME, &format!("group '{name}': weights must be a Float32Array (or one number with indices)"))
                    })?,
                };
                let mode = match item.get("mode") {
                    None => default_mode,
                    value => mode_of(value)?,
                };
                groups.push(crate::handlers::armature::GroupWeights {
                    name,
                    indices,
                    weights,
                    mode,
                });
            }
        }
        let remove = match arg.and_then(|a| a.get("remove")) {
            Some(HostValue::Array(items)) => items
                .iter()
                .flatten()
                .filter_map(|v| match v {
                    HostValue::String(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let clear = matches!(
            arg.and_then(|a| a.get("clear")),
            Some(HostValue::Bool(true))
        );
        Ok((object, groups, remove, clear))
    }

    fn mesh_arrays(arg: Option<&HostValue>) -> Result<MeshArrays, CommandError> {
        let field = |key: &str| arg.and_then(|a| a.get(key));
        let invalid = |message: &str| {
            CommandError::new(ErrorCode::ValidationError, format!("bulk.mesh_upload: {message}"))
                .with_hint("Pass {object, positions: Float32Array (x, y, z per vertex), face_vertices: Int32Array, face_sizes: Int32Array}.")
        };
        let Some(HostValue::String(object)) = field("object") else {
            return Err(invalid("'object' must be a mesh object name"));
        };
        let positions = typed(field("positions"), TypedKind::F32, f32::from_le_bytes);
        let face_vertices = typed(field("face_vertices"), TypedKind::I32, i32::from_le_bytes);
        let face_sizes = typed(field("face_sizes"), TypedKind::I32, i32::from_le_bytes);
        let (Some(positions), Some(face_vertices), Some(face_sizes)) =
            (positions, face_vertices, face_sizes)
        else {
            return Err(invalid(
                "positions must be a Float32Array, face_vertices and face_sizes Int32Arrays",
            ));
        };
        Ok(MeshArrays {
            object: object.to_string_lossy().into_owned(),
            positions,
            face_vertices,
            face_sizes,
            smooth: matches!(field("smooth"), Some(HostValue::Bool(true))),
        })
    }

    /// A typed array of `kind`, copied out of the program's buffer once.
    fn typed<T>(
        value: Option<&HostValue>,
        kind: TypedKind,
        read: fn([u8; 4]) -> T,
    ) -> Option<Vec<T>> {
        match value {
            Some(HostValue::TypedArray(array)) if array.kind() == kind => {
                Some(array.with_bytes(|bytes| {
                    bytes.as_chunks::<4>().0.iter().map(|b| read(*b)).collect()
                }))
            }
            _ => None,
        }
    }

    /// A failed command as a catchable Error carrying the wire error's fields.
    fn error_value(cmd: &str, error: &CommandError) -> HostValue {
        let mut thrown = HostError::new(format!("{cmd}: {}", error.message))
            .with_field("code", error.code.as_str())
            .with_field("retryable", error.code.is_retryable())
            .with_field("command", cmd);
        if let Some(hint) = &error.fix_hint {
            thrown = thrown.with_field("fix_hint", hint.as_str());
        }
        if let Some(details) = &error.details {
            thrown = thrown.with_field("details", HostValue::from_json(details));
        }
        HostValue::Error(Box::new(thrown))
    }

    // --- RNA binding: host functions over blender_sys::rna, working on the program's values in
    // place (HostFunction::direct). They run on this thread, Blender's: offload is off, so the
    // program never computes elsewhere.

    type Direct = for<'a> fn(&mut HostCtx<'a>, Args<'a>) -> Result<Val<'a>, Val<'a>>;

    fn rna_functions() -> HostValue {
        let functions: [(&str, Direct); 18] = [
            ("global", rna_global),
            ("hi", rna_host_items),
            ("gget", rna_global_get),
            ("gset", rna_global_set),
            ("op", rna_operator),
            ("type", rna_type),
            ("root", rna_root),
            ("get", rna_get),
            ("geti", rna_get_index),
            ("set", rna_set),
            ("seti", rna_set_index),
            ("len", rna_len),
            ("at", rna_at),
            ("key", rna_key),
            ("items", rna_items),
            ("call", rna_call),
            ("foreach", rna_foreach),
            ("kf", rna_keyframe_insert),
        ];
        HostValue::Object(
            functions
                .into_iter()
                .map(|(name, f)| {
                    (
                        name.into(),
                        HostValue::Function(HostFunction::direct(move |cx, args| {
                            if !on_session_thread() {
                                return Err(cx.string("RNA access outside the script's run"));
                            }
                            f(cx, args)
                        })),
                    )
                })
                .collect(),
        )
    }

    fn rna_error<'a>(cx: &mut HostCtx<'a>, message: &str) -> Val<'a> {
        cx.error(message)
    }

    /// A failed shim call as an Error with the failure's code.
    fn shim<'a, T>(cx: &mut HostCtx<'a>, result: blender_sys::Result<T>) -> Result<T, Val<'a>> {
        result.map_err(|e| {
            let error = cx.error(&e.message);
            let code = cx.string(&rna::error_code());
            let _ = cx.set(error, "code", code);
            error
        })
    }

    fn number<'a>(cx: &mut HostCtx<'a>, args: &Args<'a>, index: usize) -> Result<f64, Val<'a>> {
        args.get(index)
            .as_f64()
            .ok_or_else(|| rna_error(cx, "RNA binding: expected a number argument"))
    }

    fn text_arg<'a>(
        cx: &mut HostCtx<'a>,
        args: &Args<'a>,
        index: usize,
    ) -> Result<String, Val<'a>> {
        match cx.text(args.get(index)) {
            Some(text) => Ok(text.into_owned()),
            None => Err(rna_error(cx, "RNA binding: expected a string argument")),
        }
    }

    /// The program's value of an RNA value; handles stay encoded numbers (the prelude wraps them).
    fn out_value<'a>(cx: &mut HostCtx<'a>, value: &rna::Value) -> Val<'a> {
        match value.tag {
            rna::BOOL => Val::bool(value.num != 0.0),
            rna::NUMBER | rna::HANDLE => Val::num(value.num),
            rna::STRING => {
                let text = value.text();
                cx.string(&text)
            }
            rna::FLAGS => {
                let text = value.text().into_owned();
                let items: Vec<Val<'a>> = text
                    .split(',')
                    .filter(|flag| !flag.is_empty())
                    .map(|flag| cx.string(flag))
                    .collect();
                cx.array(&items)
            }
            rna::ARRAY => {
                let items: Vec<Val<'a>> = value.numbers().iter().map(|n| Val::num(*n)).collect();
                cx.array(&items)
            }
            rna::BOOL_ARRAY => {
                let items: Vec<Val<'a>> = value
                    .numbers()
                    .iter()
                    .map(|n| Val::bool(*n != 0.0))
                    .collect();
                cx.array(&items)
            }
            _ => Val::null(),
        }
    }

    /// Strings and arrays the RNA values of one call point into.
    #[derive(Default)]
    struct Owned {
        strings: Vec<CString>,
        arrays: Vec<Vec<f64>>,
    }

    /// An RNA value of the program's value: undefined is UNSET, an object with __h a handle.
    fn in_value<'a>(
        cx: &mut HostCtx<'a>,
        value: Val<'a>,
        owned: &mut Owned,
    ) -> Result<rna::Value, String> {
        if value.is_undefined() {
            return Ok(rna::Value::number(rna::UNSET, 0.0));
        }
        if value.is_null() {
            return Ok(rna::Value::default());
        }
        if let Some(b) = value.as_bool() {
            return Ok(rna::Value::number(rna::BOOL, f64::from(u8::from(b))));
        }
        if let Some(n) = value.as_f64() {
            return Ok(rna::Value::number(rna::NUMBER, n));
        }
        if let Some(text) = cx.text(value) {
            let text = CString::new(text.as_ref()).map_err(|_| "a string with a NUL character")?;
            owned.strings.push(text);
            let text = owned.strings.last().expect("pushed");
            return Ok(rna::Value::text_of(rna::STRING, text));
        }
        if cx.is_array(value) || cx.bytes(value).is_some() {
            let len = cx
                .get(value, "length")
                .ok()
                .and_then(Val::as_f64)
                .unwrap_or(0.0) as u32;
            let mut numbers = Vec::with_capacity(len as usize);
            let mut names: Vec<String> = Vec::new();
            for i in 0..len {
                let item = cx
                    .get_index(value, i)
                    .map_err(|_| "an unreadable element")?;
                if let Some(n) = item.as_f64() {
                    numbers.push(n);
                } else if let Some(b) = item.as_bool() {
                    numbers.push(f64::from(u8::from(b)));
                } else if let Some(text) = cx.text(item) {
                    names.push(text.into_owned());
                } else if cx.is_array(item) {
                    // Matrix rows.
                    let row = cx
                        .get(item, "length")
                        .ok()
                        .and_then(Val::as_f64)
                        .unwrap_or(0.0);
                    for j in 0..row as u32 {
                        let n = cx.get_index(item, j).ok().and_then(Val::as_f64);
                        numbers.push(n.ok_or("rows of numbers")?);
                    }
                } else {
                    return Err("an array of numbers or of enum identifiers".into());
                }
            }
            if !names.is_empty() {
                let joined = CString::new(names.join(",")).map_err(|_| "a NUL character")?;
                owned.strings.push(joined);
                let joined = owned.strings.last().expect("pushed");
                return Ok(rna::Value::text_of(rna::FLAGS, joined));
            }
            owned.arrays.push(numbers);
            return Ok(rna::Value::array_of(owned.arrays.last().expect("pushed")));
        }
        if let Ok(handle) = cx.get(value, "__h")
            && let Some(n) = handle.as_f64()
        {
            return Ok(rna::Value::number(rna::HANDLE, n));
        }
        Err("a number, string, boolean, array, RNA struct or null".into())
    }

    fn rna_global<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let name = text_arg(cx, &args, 0)?;
        cx.set_global(&name, args.get(1))?;
        Ok(Val::undefined())
    }

    fn rna_host_items<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        cx.host_items(args.get(0), args.get(1), args.get(2))
    }

    /// globalThis: its keys are the globals.
    fn rna_global_get<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let name = text_arg(cx, &args, 0)?;
        cx.get_global(&name)
    }

    fn rna_global_set<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let name = text_arg(cx, &args, 0)?;
        cx.set_global(&name, args.get(1))?;
        Ok(Val::undefined())
    }

    /// bpy.ops.<module>.<op>(kwargs, override): ops.call, run now. Its status as an array of strings (bpy gives a
    /// set); a failed poll throws, as bpy does. kwargs null: only the poll (op.poll()), whether it can run.
    fn rna_operator<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let op = text_arg(cx, &args, 0)?;
        let parse = |cx: &mut HostCtx<'a>, index: usize| -> Option<Value> {
            cx.text(args.get(index))
                .and_then(|t| serde_json::from_str(&t).ok())
        };
        if args.get(1).is_null() {
            let polled = with_session(|ctx, _| ctx.engine.op_poll(&op));
            return match polled {
                Some(Ok(can_run)) => Ok(Val::bool(can_run)),
                Some(Err(e)) => Err(cx.error(&format!("bpy.ops.{op}: {}", e.message))),
                None => Err(cx.error("bpy.ops: the session is no longer serving this script")),
            };
        }
        let mut params = json!({"op": op, "args": parse(cx, 1).unwrap_or_else(|| json!({}))});
        if let Some(override_) = parse(cx, 2) {
            params["context_override"] = override_;
        }
        let result = with_session(|ctx, stats| {
            note_rna_writes(ctx);
            let result = self::call(ctx, "ops.call", params, None, stats);
            rna::sync(true);
            result
        });
        let value = match result {
            Some(Ok(value)) => value,
            Some(Err(error)) => {
                let thrown = cx.error(&format!("bpy.ops.{op}: {}", error.message));
                let code = cx.string(error.code.as_str());
                let _ = cx.set(thrown, "code", code);
                return Err(thrown);
            }
            None => return Err(cx.error("bpy.ops: the session is no longer serving this script")),
        };
        if value.get("polled").and_then(Value::as_bool) == Some(false) {
            let thrown = cx.error(&format!(
                "Operator bpy.ops.{op}.poll() failed, context is incorrect"
            ));
            let code = cx.string("RNA_CALL");
            let _ = cx.set(thrown, "code", code);
            return Err(thrown);
        }
        let status: Vec<Val<'a>> = value
            .get("status")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|s| cx.string(s))
            .collect();
        Ok(cx.array(&status))
    }

    fn rna_type<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let ty = number(cx, &args, 0)? as u32;
        let json = shim(cx, rna::type_json(ty))?;
        Ok(cx.string(&json))
    }

    fn rna_root<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let root = number(cx, &args, 0)? as i32;
        Ok(Val::num(shim(cx, rna::root(root))?))
    }

    fn rna_get<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, prop) = (number(cx, &args, 0)?, number(cx, &args, 1)? as u32);
        let value = shim(cx, rna::get(h, prop))?;
        Ok(out_value(cx, &value))
    }

    fn rna_get_index<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, prop) = (number(cx, &args, 0)?, number(cx, &args, 1)? as u32);
        let index = number(cx, &args, 2)? as i32;
        Ok(Val::num(shim(cx, rna::get_index(h, prop, index))?))
    }

    fn set_value<'a>(
        cx: &mut HostCtx<'a>,
        args: &Args<'a>,
        index: i32,
        value: Val<'a>,
    ) -> Result<Val<'a>, Val<'a>> {
        let (h, prop) = (number(cx, args, 0)?, number(cx, args, 1)? as u32);
        let mut owned = Owned::default();
        let value = match in_value(cx, value, &mut owned) {
            Ok(value) if value.tag != rna::UNSET => value,
            Ok(_) => return Err(rna_error(cx, "cannot assign undefined to an RNA property")),
            Err(want) => return Err(rna_error(cx, &format!("expected {want}"))),
        };
        shim(cx, rna::set(h, prop, index, &value))?;
        Ok(Val::undefined())
    }

    fn rna_set<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        set_value(cx, &args, -1, args.get(2))
    }

    fn rna_set_index<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let index = number(cx, &args, 2)? as i32;
        set_value(cx, &args, index, args.get(3))
    }

    fn rna_len<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        Ok(Val::num(f64::from(shim(cx, rna::coll_len(h))?)))
    }

    fn rna_at<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, index) = (number(cx, &args, 0)?, number(cx, &args, 1)? as i32);
        Ok(Val::num(
            shim(cx, rna::coll_get(h, index, None))?.unwrap_or(-1.0),
        ))
    }

    fn rna_key<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let name = text_arg(cx, &args, 1)?;
        Ok(Val::num(
            shim(cx, rna::coll_get(h, 0, Some(&name)))?.unwrap_or(-1.0),
        ))
    }

    fn rna_items<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let items = shim(
            cx,
            rna::coll_items(h, |items| {
                items.iter().map(|h| Val::num(*h)).collect::<Vec<_>>()
            }),
        )?;
        Ok(cx.array(&items))
    }

    fn rna_call<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let (h, func) = (number(cx, &args, 0)?, number(cx, &args, 1)? as u32);
        let list = args.get(2);
        let len = cx
            .get(list, "length")
            .ok()
            .and_then(Val::as_f64)
            .unwrap_or(0.0) as u32;
        let mut owned = Owned::default();
        let mut values = Vec::with_capacity(len as usize);
        for i in 0..len {
            let item = cx.get_index(list, i).unwrap_or(Val::undefined());
            match in_value(cx, item, &mut owned) {
                Ok(value) => values.push(value),
                Err(want) => {
                    return Err(rna_error(
                        cx,
                        &format!("argument {}: expected {want}", i + 1),
                    ));
                }
            }
        }
        let value = shim(cx, rna::call(h, func, &values))?;
        Ok(out_value(cx, &value))
    }

    /// Bytes per element of RNA's RawPropertyType.
    fn raw_size(raw_type: i32) -> Option<usize> {
        match raw_type {
            0 | 5 => Some(4),
            1 | 7 => Some(2),
            2 | 3 | 6 | 10 => Some(1),
            4 | 8 | 9 => Some(8),
            _ => None,
        }
    }

    fn rna_foreach<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let attr = text_arg(cx, &args, 1)?;
        let set = args.get(3).as_bool().unwrap_or(false);
        let raw_type = number(cx, &args, 4)? as i32;
        let Some(size) = raw_size(raw_type) else {
            return Err(rna_error(cx, "foreach: unsupported typed array"));
        };
        let result = match cx.bytes_mut(args.get(2)) {
            Some(bytes) => {
                let count = (bytes.len() / size) as u32;
                rna::foreach(h, &attr, set, bytes, raw_type, count)
            }
            None => return Err(rna_error(cx, "foreach: expected a typed array")),
        };
        shim(cx, result)?;
        Ok(Val::undefined())
    }

    fn rna_keyframe_insert<'a>(cx: &mut HostCtx<'a>, args: Args<'a>) -> Result<Val<'a>, Val<'a>> {
        let h = number(cx, &args, 0)?;
        let path = text_arg(cx, &args, 1)?;
        let index = args.get(2).as_f64().unwrap_or(-1.0) as i32;
        let frame = args.get(3).as_f64();
        shim(cx, rna::keyframe_insert(h, &path, index, frame))?;
        Ok(Val::bool(true))
    }

    fn finish(
        outcome: Outcome,
        stats: Stats,
        modules: crate::handlers::script_modules::Stats,
        started: Instant,
    ) -> Result<Value, CommandError> {
        let modules_json = (modules.loaded > 0).then(|| {
            json!({"loaded": modules.loaded, "cache_hits": modules.cache_hits, "compile_ms": round3(modules.compile_ms)})
        });
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let logs: Vec<String> = outcome.log_lines();
        let mut commands = Map::new();
        for (name, (count, errors, ms)) in &stats.commands {
            commands.insert(
                name.clone(),
                json!({"count": count, "errors": errors, "elapsed_ms": round3(*ms)}),
            );
        }
        let calls =
            json!({"count": stats.count, "elapsed_ms": round3(stats.ms), "commands": commands});
        match outcome.json() {
            Ok(result) => {
                let mut value = json!({
                    "result": result,
                    "logs": logs,
                    "truncated": outcome.truncated,
                    "calls": calls,
                    "elapsed_ms": round3(elapsed_ms),
                });
                if let Some(first) = stats.first_error {
                    value["first_error"] = first;
                }
                if let Some(modules) = modules_json {
                    value["modules"] = modules;
                }
                Ok(value)
            }
            Err(diagnostic) => {
                let message = diagnostic.message_lossy();
                // An uncaught failure of a ba call keeps that command's code and hint.
                let from_command = stats
                    .last_error
                    .as_ref()
                    .filter(|error| message.contains(&error.message));
                let (code, hint) = match (&diagnostic.kind, from_command) {
                    (_, Some(error)) => (error.code, error.fix_hint.clone()),
                    (DiagnosticKind::TimeoutExceeded, _) => (ErrorCode::Timeout, None),
                    (DiagnosticKind::ParseError | DiagnosticKind::UnsupportedSyntax, _) => (
                        ErrorCode::ValidationError,
                        diagnostic.suggestions_lossy().into_iter().next(),
                    ),
                    _ => (ErrorCode::ScriptError, None),
                };
                let location = program_location(diagnostic.location);
                // An error in an imported module names its file (innermost stack frame, or the
                // module a failed import named).
                let file_at = module_location(&message);
                let at = match (&file_at, location) {
                    (Some((file, line, column)), _) => {
                        format!(" ({file}, line {line}, column {column})")
                    }
                    (None, Some((line, column))) => format!(" (line {line}, column {column})"),
                    (None, None) => String::new(),
                };
                let mut details = json!({
                    "kind": diagnostic.kind.name(),
                    "logs": logs,
                    "calls": calls,
                    "elapsed_ms": round3(elapsed_ms),
                });
                if let Some((file, line, column)) = &file_at {
                    details["file"] = json!(file);
                    details["line"] = json!(line);
                    details["column"] = json!(column);
                } else if let Some((line, column)) = location {
                    details["line"] = json!(line);
                    details["column"] = json!(column);
                }
                if let Some(modules) = modules_json {
                    details["modules"] = modules;
                }
                if let Some(first) = stats.first_error {
                    details["first_error"] = first;
                }
                let mut error = CommandError::new(code, format!("script.run{at}: {message}"))
                    .with_details(details);
                if let Some(hint) = hint {
                    error = error.with_hint(hint);
                }
                Err(error)
            }
        }
    }

    /// (file, line, column) of an error raised in a module file: the innermost stack frame that
    /// is not the program, or the location a failed import reported.
    fn module_location(message: &str) -> Option<(String, u32, u32)> {
        let parse = |text: &str| -> Option<(String, u32, u32)> {
            let mut parts = text.trim().rsplitn(3, ':');
            let column = parts.next()?.trim_end_matches(')').parse().ok()?;
            let line = parts.next()?.parse().ok()?;
            let file = parts.next()?.trim_start_matches('(').to_string();
            (!file.is_empty() && file != "<program>").then_some((file, line, column))
        };
        if let Some(rest) = message.split("import failed: ").nth(1) {
            let head: String = rest.splitn(4, ':').take(3).collect::<Vec<_>>().join(":");
            if let Some(found) = parse(&head) {
                return Some(found);
            }
        }
        let frame = message
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("at "))?;
        let location = frame.trim_start_matches("at ").rsplit(' ').next()?;
        parse(location)
    }

    fn round3(value: f64) -> f64 {
        (value * 1000.0).round() / 1000.0
    }
}
