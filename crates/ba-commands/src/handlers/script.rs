//! script.run: runs a confined JavaScript program (psychoscript) that calls ba commands.
//!
//! Blender may only be touched from the actor thread, and host functions must be
//! `'static`, so the program runs on a scoped thread of its own while this thread
//! serves its ba calls over a channel: each call goes through the same deprecated-name
//! canonicalisation, validation and dispatch as a socket request, without the socket.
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
    use psychoscript::{
        DiagnosticKind, HostError, HostFunction, HostValue, Limits, Outcome, ProgramOptions,
        Runtime, TypedArray, TypedKind,
    };
    use serde_json::{Map, json};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::{Duration, Instant};

    /// Stack for the program's thread: the VM recurses with the program's calls.
    const VM_STACK_BYTES: usize = 64 << 20;
    /// ba results nest deeper than the VM's default of 32 (scene graphs, node trees).
    const MAX_VALUE_DEPTH: usize = 128;
    /// How often a background script checks for job.cancel while it computes or waits.
    const CANCEL_POLL: Duration = Duration::from_millis(5);
    /// How long each side of a ba call spins for the other before sleeping: a script's calls
    /// follow each other within microseconds, and a sleep and wake-up costs about as much as a
    /// cheap command.
    const HANDOFF_SPIN: Duration = Duration::from_micros(50);

    /// Receive like `recv_timeout`, spinning for HANDOFF_SPIN first.
    fn recv_spinning<T>(rx: &mpsc::Receiver<T>, timeout: Duration) -> Result<T, RecvTimeoutError> {
        let started = Instant::now();
        loop {
            match rx.try_recv() {
                Ok(value) => return Ok(value),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(RecvTimeoutError::Disconnected);
                }
                Err(mpsc::TryRecvError::Empty) if started.elapsed() < HANDOFF_SPIN => {
                    std::hint::spin_loop()
                }
                Err(mpsc::TryRecvError::Empty) => return rx.recv_timeout(timeout),
            }
        }
    }
    /// Operators that run Python, refused inside a script like python.* itself.
    const PYTHON_OPERATORS: [&str; 3] = [
        "script.python_file_run",
        "script.execute_preset",
        "text.run_script",
    ];

    enum Msg {
        Call {
            cmd: String,
            params: Value,
            location: Option<(u32, u32)>,
            reply: Sender<Result<Value, CommandError>>,
        },
        /// A `bulk.*` call: work run on the actor thread with the session, typed arrays in and
        /// out without JSON.
        Host {
            name: &'static str,
            work: HostWork,
            location: Option<(u32, u32)>,
            reply: Sender<Result<Reply, CommandError>>,
        },
        Done(Outcome),
        Cancelled,
        Panicked,
    }

    type HostWork = Box<dyn FnOnce(&mut CommandContext<'_>) -> Result<Reply, CommandError> + Send>;

    /// What a `bulk.*` call gives back to the program.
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

    fn handlers() -> &'static HandlerRegistry {
        static HANDLERS: OnceLock<HandlerRegistry> = OnceLock::new();
        HANDLERS.get_or_init(HandlerRegistry::new)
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
            max_source_bytes: Some(max_source),
            ..Limits::default()
        };
        // Every command with a handler, except those that need the socket or would recurse.
        let commands: Arc<Vec<String>> = Arc::new(
            ctx.registry
                .names()
                .into_iter()
                .filter(|name| ctx.registered_commands.contains(name))
                .filter(|name| name != "script.run" && !name.starts_with("job."))
                .collect(),
        );

        let started = Instant::now();
        let mut stats = Stats::default();
        let (tx, rx) = mpsc::channel::<Msg>();
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = {
            let program_tx = tx.clone();
            let program_cancel = Arc::clone(&cancel);
            let spawned = start_program(Box::new(move || {
                // A panic must not reach the actor thread.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    execute(
                        &code,
                        data,
                        limits,
                        commands,
                        loader,
                        program_tx.clone(),
                        &program_cancel,
                    )
                }));
                let last = match outcome {
                    Ok(Some(outcome)) => Msg::Done(outcome),
                    Ok(None) => Msg::Cancelled,
                    Err(_) => Msg::Panicked,
                };
                (program_tx, last)
            }));
            drop(tx);
            if let Err(error) = spawned {
                return Err(CommandError::new(
                    ErrorCode::InternalError,
                    format!("could not start the script thread: {error}"),
                ));
            }
            // Every way out of this loop is the program's last message (or its thread gone),
            // so nothing of the program runs after run returns.
            loop {
                // job.cancel on a background script stops it at its next step or call.
                if crate::handlers::jobs::is_cancelled() {
                    cancel.store(true, Ordering::Relaxed);
                }
                match recv_spinning(&rx, CANCEL_POLL) {
                    Ok(Msg::Call {
                        cmd,
                        params,
                        location,
                        reply,
                    }) => {
                        let result = if cancel.load(Ordering::Relaxed) {
                            Err(cancelled())
                        } else {
                            call(ctx, &cmd, params, location, &mut stats)
                        };
                        let _ = reply.send(result);
                    }
                    Ok(Msg::Host {
                        name,
                        work,
                        location,
                        reply,
                    }) => {
                        let started = Instant::now();
                        let result = if cancel.load(Ordering::Relaxed) {
                            Err(cancelled())
                        } else {
                            ctx.state.dirty = true;
                            work(ctx)
                        };
                        record(&mut stats, name, &result, location, started);
                        let _ = reply.send(result);
                    }
                    Ok(Msg::Done(outcome)) => break Ok(outcome),
                    Ok(Msg::Cancelled) => break Err(cancelled()),
                    Err(RecvTimeoutError::Timeout) => {}
                    Ok(Msg::Panicked) => {
                        break Err(CommandError::new(
                            ErrorCode::InternalError,
                            "the script VM panicked; the session is unaffected",
                        ));
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        break Err(CommandError::new(
                            ErrorCode::InternalError,
                            "the script thread ended without an outcome",
                        ));
                    }
                }
            }
        }?;
        let modules = module_stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        finish(outcome, stats, modules, started)
    }

    /// A program for a script thread: runs it and returns the channel and the message that
    /// end it, sent once the thread is ready for the next program.
    type Program = Box<dyn FnOnce() -> (Sender<Msg>, Msg) + Send>;

    /// Script threads kept for the next program: a thread with VM_STACK_BYTES of stack takes
    /// longer to start than a small program runs. They only run the VM; Blender stays with
    /// the actor thread.
    const IDLE_THREADS: usize = 2;

    fn idle_threads() -> &'static Mutex<Vec<Sender<Program>>> {
        static IDLE: OnceLock<Mutex<Vec<Sender<Program>>>> = OnceLock::new();
        IDLE.get_or_init(Mutex::default)
    }

    /// Run `program` on an idle script thread, or on a new one when none is idle.
    fn start_program(program: Program) -> std::io::Result<()> {
        let idle = idle_threads()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop();
        let program = match idle {
            Some(thread) => match thread.send(program) {
                Ok(()) => return Ok(()),
                Err(mpsc::SendError(program)) => program,
            },
            None => program,
        };
        let (thread, programs) = mpsc::channel::<Program>();
        thread.send(program).expect("receiver is held here");
        std::thread::Builder::new()
            .name("ba-script".into())
            .stack_size(VM_STACK_BYTES)
            .spawn(move || {
                for program in &programs {
                    let (tx, last) = program();
                    // Idle before the last message, so the next run finds this thread.
                    let kept = {
                        let mut idle = idle_threads().lock().unwrap_or_else(|e| e.into_inner());
                        let keep = idle.len() < IDLE_THREADS;
                        if keep {
                            idle.push(thread.clone());
                        }
                        keep
                    };
                    let _ = tx.send(last);
                    if !kept {
                        break;
                    }
                }
            })
            .map(drop)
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
        commands: Arc<Vec<String>>,
        loader: Arc<crate::handlers::script_modules::Loader>,
        tx: Sender<Msg>,
        cancel: &AtomicBool,
    ) -> Option<Outcome> {
        let import = HostValue::Function(import_fn(loader));
        let bulk = bulk(tx.clone());
        let mut ba = namespace("", &commands, &tx);
        // Also ba.bulk: agents look for everything under ba.
        if let HostValue::Object(entries) = &mut ba {
            entries.push(("bulk".into(), bulk.clone()));
        }
        let data = HostValue::from_json(&data);
        let program = Runtime::make()
            .globals(move |_| {
                [
                    ("ba", ba.clone()),
                    ("bulk", bulk.clone()),
                    ("params", data.clone()),
                    (crate::handlers::script_modules::IMPORT_FN, import.clone()),
                    (
                        crate::handlers::script_modules::MODULES_GLOBAL,
                        HostValue::Object(Vec::new()),
                    ),
                ]
            })
            .limits(limits)
            .program(code, &ProgramOptions::default());
        // Compute past a millisecond moves to the run's worker, so this thread can watch for
        // a cancel; dropping the future interrupts the run.
        block_on(program.run_async(), cancel)?.ok()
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

    struct Unpark(std::thread::Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    /// Drive the future on this thread; None once cancel is set.
    fn block_on<F: Future>(future: F, cancel: &AtomicBool) -> Option<F::Output> {
        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return Some(output);
            }
            std::thread::park_timeout(CANCEL_POLL);
        }
    }

    /// The `ba` global: `ba.<category>.<command>(params)` for every callable command, as plain
    /// objects, so a name that is not a command reads as undefined.
    fn namespace(prefix: &str, commands: &[String], tx: &Sender<Msg>) -> HostValue {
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
                        HostValue::Function(command_fn(name, tx.clone()))
                    } else {
                        namespace(&format!("{name}."), commands, tx)
                    };
                    (key.into(), value)
                })
                .collect(),
        )
    }

    fn command_fn(cmd: String, tx: Sender<Msg>) -> HostFunction {
        HostFunction::new(move |args, call| {
            let params = match args.first() {
                None | Some(HostValue::Undefined) | Some(HostValue::Null) => json!({}),
                Some(value) => value.to_json().unwrap_or(Value::Null),
            };
            let (cmd, tx, location) = (cmd.clone(), tx.clone(), call.location());
            psychoscript::Returned::Pending(Box::pin(async move {
                let (reply, answer) = mpsc::channel();
                let sent = tx.send(Msg::Call {
                    cmd: cmd.clone(),
                    params,
                    location,
                    reply,
                });
                let received = sent
                    .ok()
                    .and_then(|()| recv_spinning(&answer, Duration::MAX).ok());
                match received {
                    Some(Ok(value)) => Ok(HostValue::from_json(&value)),
                    Some(Err(error)) if error.code == ErrorCode::JobCancelled => {
                        Err(HostValue::Interrupt)
                    }
                    Some(Err(error)) => Err(error_value(&cmd, &error)),
                    None => Err(HostValue::Error(Box::new(HostError::new(format!(
                        "{cmd}: the session is no longer serving this script"
                    ))))),
                }
            }))
        })
    }

    /// The `bulk` global: calls that take typed arrays, read in place by the program's thread.
    /// Send `work` to the actor thread and turn its reply into the program's value.
    fn host_call(
        tx: &Sender<Msg>,
        name: &'static str,
        location: Option<(u32, u32)>,
        work: HostWork,
    ) -> Result<HostValue, HostValue> {
        let (reply, answer) = mpsc::channel();
        let sent = tx.send(Msg::Host {
            name,
            work,
            location,
            reply,
        });
        match sent.ok().and_then(|()| answer.recv().ok()) {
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
            None => Err(HostValue::Error(Box::new(HostError::new(format!(
                "{name}: the session is no longer serving this script"
            ))))),
        }
    }

    /// The `bulk` global: calls that take or give typed arrays.
    fn bulk(tx: Sender<Msg>) -> HostValue {
        let upload_tx = tx.clone();
        let upload = HostFunction::new(move |args, call| {
            let mesh = mesh_arrays(args.first());
            host_call(
                &upload_tx,
                "bulk.mesh_upload",
                call.location(),
                Box::new(move |ctx| {
                    mesh.and_then(|mesh| mesh_upload(ctx, &mesh))
                        .map(Reply::Json)
                }),
            )
        });
        let groups_tx = tx.clone();
        let vertex_groups = HostFunction::new(move |args, call| {
            let parsed = vertex_group_arrays(args.first());
            host_call(
                &groups_tx,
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
                &tx,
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
                // An error in an imported module names its file (innermost stack frame, or the
                // module a failed import named).
                let file_at = module_location(&message);
                let at = match (&file_at, diagnostic.location) {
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
                } else if let Some((line, column)) = diagnostic.location {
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
