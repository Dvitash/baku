//! GPU admission for commands: a command that renders on the GPU takes one machine-wide GPU
//! slot (`ba_supervisor::gpu_slot`) at its first render and releases it when the command ends.
//!
//! `HandlerRegistry::dispatch` and the daemon's control path wrap every command in
//! [`run_command`]. Render entry points (the raw render calls in render.rs, the GPU shader
//! prewarm, ops.call render/bake operators) call [`acquire`]. It does nothing outside a
//! command, in a GPU-free daemon (unless config.gpu_slots_for_cpu_renders), with
//! config.gpu_slots = 0, or when the command already holds its slot.
//!
//! A session's worker pool counts as one GPU job: the session holds its slot while its workers
//! render (render.sequence slices, pool.prewarm, the pool's VRAM probe frame), and workers take
//! no slot of their own. How many workers start is limited by the pool's VRAM guard.
//!
//! External schedulers: a call made while an outside scheduler already holds GPU admission for
//! it (`Request::gpu_admitted`, which clients copy from BLENDER_AGENT_GPU_ADMITTED, or that
//! variable in the daemon's own environment) takes no slot; its result reports
//! `gpu_slot.mode = "external"`. Admission is per call: a daemon auto-started by such a client
//! does not inherit the variable, so its later unwrapped calls queue for slots as usual.
//!
//! Waiting honours job.cancel (background jobs), daemon shutdown ([`interrupt_waits`]) and, for
//! synchronous requests, config.gpu_wait_timeout_ms (capped by default_timeout_ms): they fail
//! with TIMEOUT, details.reason GPU_BUSY, instead of holding the session's actor (config.set
//! and scene commands queue behind it; session.ping and config.get still answer). Results of
//! commands that took a slot get `gpu_wait_ms` and a `gpu_slot` object.

use super::jobs as cmd_jobs;
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_supervisor::gpu_slot::{self, AcquireError, Admission, SlotRequest, VramCheck};
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// GPU module info (backend, vendor, renderer) once session.ping init_gpu has read it.
static GPU_INFO: OnceLock<Value> = OnceLock::new();

/// Keep the GPU module info session.ping init_gpu read, for later [`state`] reports.
pub fn remember_info(info: &Value) {
    let _ = GPU_INFO.set(info.clone());
}

/// Why this daemon has the GPU or not (config, environment, device probe), set once at start.
static REASON: OnceLock<String> = OnceLock::new();

/// Why GPU initialisation failed, once it did.
static INIT_ERROR: OnceLock<String> = OnceLock::new();

/// Record why this daemon has the GPU or not; the first call wins (ba-daemon's decision over
/// an embedder's default).
pub fn set_reason(reason: impl Into<String>) {
    let _ = REASON.set(reason.into());
}

/// Record a failed GPU initialisation for later [`state`] reports.
pub fn remember_init_error(message: impl Into<String>) {
    let _ = INIT_ERROR.set(message.into());
}

/// The session's GPU state: enabled (the daemon initialised the GPU, --gpu / config.gpu),
/// backend (NONE when GPU-free, "lazy" until session.ping init_gpu, "failed" when that failed,
/// then as Blender reports it with vendor and renderer) and cycles_device, the Cycles compute
/// device this session renders with ("lazy" until something could render and so resolved it,
/// CPU when it has none, which only takes CPU time and no GPU slot). reason says why (always
/// when there is no usable GPU or no compute device). `compact` keeps only enabled, backend,
/// renderer, cycles_device and a GPU-free reason.
pub fn state(enabled: bool, compact: bool) -> Value {
    let cycles_device = super::render::last_cycles_device()
        .unwrap_or_else(|| if enabled { "lazy".into() } else { "CPU".into() });
    let mut reason = REASON.get().cloned();
    if enabled && let Some(why) = super::render::cycles_device_reason() {
        reason = Some(match reason {
            Some(before) => format!("{before}; {why}"),
            None => why,
        });
    }
    if !enabled {
        let mut out = json!({"enabled": false, "backend": "NONE", "cycles_device": "CPU"});
        if let Some(reason) = reason {
            out["reason"] = json!(reason);
        }
        return out;
    }
    if let Some(error) = INIT_ERROR.get() {
        return json!({
            "enabled": true,
            "backend": "failed",
            "cycles_device": cycles_device,
            "reason": format!("init failed: {error}"),
        });
    }
    let mut out = Map::new();
    out.insert("enabled".into(), json!(true));
    out.insert("cycles_device".into(), json!(cycles_device));
    if !compact && let Some(reason) = reason {
        out.insert("reason".into(), json!(reason));
    }
    let Some(Value::Object(info)) = GPU_INFO.get() else {
        out.insert("backend".into(), json!("lazy"));
        return Value::Object(out);
    };
    for (key, value) in info {
        if !compact || key == "backend" || key == "renderer" {
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

/// GPU admission settings of one command (None from [`settings`] = no admission).
#[derive(Debug, Clone)]
pub struct Settings {
    slots: usize,
    min_free_mib: u64,
    prefix: PathBuf,
    /// Longest wait of a synchronous request (None = no limit) and the config key that set it.
    timeout: Option<(Duration, &'static str)>,
    /// An external scheduler admitted this call: take no slot.
    external: bool,
    /// config.gpu_slots_for_cpu_renders: a render that stays on the CPU takes a slot too.
    cpu_renders: bool,
    /// Free VRAM probe (MiB).
    probe: fn() -> Option<u64>,
}

/// Admission settings for a command in this daemon, or None when its renders take no slot.
pub fn settings(config: &BaConfig, gpu_engine: bool) -> Option<Settings> {
    settings_for(config, gpu_engine, super::pool::worker_index().is_some()).map(|mut s| {
        s.external = externally_admitted();
        s
    })
}

thread_local! {
    static CALL_ADMITTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the current call was admitted by an external scheduler: the request said so
/// ([`with_admitted`]) or this daemon's own environment sets BLENDER_AGENT_GPU_ADMITTED.
fn externally_admitted() -> bool {
    static DAEMON_ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    CALL_ADMITTED.with(|c| c.get()) || *DAEMON_ENV.get_or_init(ba_protocol::env_gpu_admitted)
}

/// Run `f` (one request or job) with its `Request::gpu_admitted` flag.
pub fn with_admitted<T>(admitted: bool, f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CALL_ADMITTED.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(CALL_ADMITTED.with(|c| c.replace(admitted)));
    f()
}

/// [`settings`] for a daemon that is (`pool_worker`) or is not a pool worker: workers render
/// under their session's slot.
pub fn settings_for(config: &BaConfig, gpu_engine: bool, pool_worker: bool) -> Option<Settings> {
    if pool_worker || config.gpu_slots == 0 || !(gpu_engine || config.gpu_slots_for_cpu_renders) {
        return None;
    }
    let prefix = match &config.gpu_slot_prefix {
        Some(path) => ba_protocol::platform::expand_home(&path.to_string_lossy()),
        None => ba_supervisor::default_gpu_slot_prefix(),
    };
    Some(Settings {
        slots: config.gpu_slots,
        min_free_mib: config.gpu_min_free_mib,
        prefix,
        timeout: sync_wait_bound(config),
        external: false,
        cpu_renders: config.gpu_slots_for_cpu_renders,
        probe: gpu_slot::system_free_mib,
    })
}

/// The shorter of config.gpu_wait_timeout_ms and config.default_timeout_ms (0 = unset).
fn sync_wait_bound(config: &BaConfig) -> Option<(Duration, &'static str)> {
    [
        (config.gpu_wait_timeout_ms, "gpu_wait_timeout_ms"),
        (config.default_timeout_ms, "default_timeout_ms"),
    ]
    .into_iter()
    .filter(|(ms, _)| *ms > 0)
    .min_by_key(|(ms, _)| *ms)
    .map(|(ms, key)| (Duration::from_millis(ms), key))
}

struct Scope {
    settings: Option<Settings>,
    held: Option<Admission>,
    waited: Duration,
    report: Option<Map<String, Value>>,
}

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static VRAM_UNKNOWN_WARNED: AtomicBool = AtomicBool::new(false);

/// Stop every GPU slot wait in this process (daemon shutdown); waiting commands fail with
/// JOB_CANCELLED.
pub fn interrupt_waits() {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Clears the scope even if the handler panics.
struct ScopeGuard;

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        SCOPE.with(|s| s.borrow_mut().take());
    }
}

/// Run one command with GPU admission. The slot the command took (if any) is released when
/// `f` returns, and an object result gets `gpu_wait_ms` and `gpu_slot`. Nested calls run
/// inside the outer command's scope.
pub fn run_command(
    settings: Option<Settings>,
    f: impl FnOnce() -> Result<Value, CommandError>,
) -> Result<Value, CommandError> {
    if SCOPE.with(|s| s.borrow().is_some()) {
        return f();
    }
    SCOPE.with(|s| {
        *s.borrow_mut() = Some(Scope {
            settings,
            held: None,
            waited: Duration::ZERO,
            report: None,
        })
    });
    let guard = ScopeGuard;
    let result = f();
    let scope = SCOPE.with(|s| s.borrow_mut().take());
    drop(guard);
    let Some(mut scope) = scope else {
        return result;
    };
    drop(scope.held.take());
    match (result, scope.report) {
        (Ok(Value::Object(mut map)), Some(report)) => {
            let wait_ms = (scope.waited.as_secs_f64() * 1e6).round() / 1000.0;
            map.insert("gpu_wait_ms".into(), json!(wait_ms));
            map.insert("gpu_slot".into(), Value::Object(report));
            Ok(Value::Object(map))
        }
        (result, _) => result,
    }
}

/// [`acquire`] for one render, skipping admission when the render does not use the card
/// (Cycles with no usable compute device, or pinned to the CPU) unless
/// config.gpu_slots_for_cpu_renders asks for a slot anyway: such a render must neither take
/// the card nor wait for it.
pub fn acquire_for_render(uses_gpu: bool) -> Result<(), CommandError> {
    let cpu_renders = SCOPE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|scope| scope.settings.as_ref())
            .is_some_and(|settings| settings.cpu_renders)
    });
    if !uses_gpu && !cpu_renders {
        return Ok(());
    }
    acquire()
}

/// Take a GPU slot for the rest of the current command, queueing until one is free.
pub fn acquire() -> Result<(), CommandError> {
    let pending = SCOPE.with(|s| match s.borrow().as_ref() {
        Some(scope) if scope.held.is_none() && scope.report.is_none() => scope.settings.clone(),
        _ => None,
    });
    let Some(settings) = pending else {
        return Ok(());
    };
    if settings.external {
        let report = json!({
            "mode": "external",
            "slot": null,
            "slots": settings.slots,
            "lock": null,
            "waited_for": null,
            "min_free_mib": settings.min_free_mib,
            "free_vram_mib": null,
            "vram_check": "off",
            "warnings": [],
        });
        SCOPE.with(|s| {
            if let (Some(scope), Value::Object(report)) = (s.borrow_mut().as_mut(), report) {
                scope.report = Some(report);
            }
        });
        return Ok(());
    }
    let mut request = SlotRequest::new(settings.slots, settings.min_free_mib, &settings.prefix);
    // Background jobs wait until cancelled; a synchronous request gives up at its timeout.
    if cmd_jobs::current_scope().is_none() {
        request.deadline = settings.timeout.map(|(t, _)| Instant::now() + t);
    }
    let mut probe = settings.probe;
    let result = gpu_slot::acquire(
        &request,
        &mut probe,
        || cmd_jobs::is_cancelled() || INTERRUPTED.load(Ordering::SeqCst),
        |_| cmd_jobs::stage("gpu_wait"),
    );
    let admission = match result {
        Ok(admission) => admission,
        Err(error) => return Err(acquire_error(error, &settings)),
    };
    let mut warnings = Vec::new();
    if admission.vram_check == VramCheck::Unknown
        && !VRAM_UNKNOWN_WARNED.swap(true, Ordering::SeqCst)
    {
        let message = format!(
            "Free VRAM could not be measured (GPU memory probe: {}; only NVIDIA via nvidia-smi is supported), so gpu_min_free_mib ({} MiB) is not checked before renders; GPU slots still apply.",
            ba_supervisor::vram::backend().name(),
            settings.min_free_mib
        );
        eprintln!("[blender-agent] warning: {message}");
        warnings.push(json!({"code": "VRAM_UNKNOWN", "message": message}));
    }
    let report = json!({
        "mode": "slot",
        "slot": admission.slot.index,
        "slots": admission.slots,
        "lock": admission.slot.path,
        "waited_for": admission.waited_for.map(|r| r.as_str()),
        "min_free_mib": settings.min_free_mib,
        "free_vram_mib": admission.free_mib,
        "vram_check": admission.vram_check.as_str(),
        "warnings": warnings,
    });
    SCOPE.with(|s| {
        if let Some(scope) = s.borrow_mut().as_mut() {
            scope.waited += admission.waited;
            if let Value::Object(report) = report {
                scope.report = Some(report);
            }
            scope.held = Some(admission);
        }
    });
    Ok(())
}

fn acquire_error(error: AcquireError, settings: &Settings) -> CommandError {
    let prefix = settings.prefix.display();
    match error {
        AcquireError::Cancelled {
            waited,
            waiting_for,
        } => CommandError::new(
            ErrorCode::JobCancelled,
            format!(
                "Cancelled while waiting {} ms for a GPU {}",
                waited.as_millis(),
                waiting_for.as_str()
            ),
        )
        .with_details(json!({
            "gpu_wait_ms": waited.as_millis() as u64,
            "waiting_for": waiting_for.as_str(),
        })),
        AcquireError::TimedOut {
            waited,
            waiting_for,
            free_mib,
        } => {
            let vram = waiting_for == gpu_slot::WaitReason::Vram;
            let why = match free_mib {
                Some(free) if vram => format!(
                    "free VRAM stayed at {free} MiB, below the required {} MiB (config.gpu_min_free_mib)",
                    settings.min_free_mib
                ),
                _ => format!(
                    "all {} GPU slots ({prefix}-<n>.lock) stayed taken by other renders",
                    settings.slots
                ),
            };
            let key = settings
                .timeout
                .map_or("default_timeout_ms", |(_, key)| key);
            let lower = if vram {
                " Lower config.gpu_min_free_mib (persist: false) if this render needs less VRAM."
            } else {
                ""
            };
            CommandError::new(
                ErrorCode::Timeout,
                format!(
                    "GPU busy: no GPU admission within {} ms (config.{key}): {why}",
                    waited.as_millis()
                ),
            )
            .with_hint(format!("Other processes hold the GPU. Retry later, or resend with background: true and job.wait (a job waits in stage gpu_wait until admitted or job.cancel) and keep working in another session.{lower} A GPU-free session (gpu false) renders Cycles on the CPU without admission. Do not kill daemons to free the GPU."))
            .with_details(json!({
                "reason": "GPU_BUSY",
                "gpu_wait_ms": waited.as_millis() as u64,
                "waiting_for": waiting_for.as_str(),
                "slots": settings.slots,
                "slots_taken": if vram { Value::Null } else { json!(settings.slots) },
                "lock_prefix": settings.prefix,
                "min_free_mib": settings.min_free_mib,
                "free_vram_mib": free_mib,
                "timeout_key": key,
            }))
        }
        AcquireError::Io(error) => CommandError::new(
            ErrorCode::InternalError,
            format!("Cannot lock a GPU slot file {prefix}-<n>.lock: {error}"),
        )
        .with_hint("Check that config.gpu_slot_prefix points into a writable directory."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_state_says_whether_the_session_has_the_gpu() {
        // A GPU-free session renders Cycles on the CPU, full stop; a GPU session has not
        // resolved its device until something could render, and says so rather than guessing.
        assert_eq!(
            state(false, true),
            json!({"enabled": false, "backend": "NONE", "cycles_device": "CPU"})
        );
        assert_eq!(
            state(true, false),
            json!({"enabled": true, "backend": "lazy", "cycles_device": "lazy"})
        );
        set_reason("config gpu=false");
        assert_eq!(
            state(false, true),
            json!({"enabled": false, "backend": "NONE", "cycles_device": "CPU", "reason": "config gpu=false"})
        );
        remember_info(
            &json!({"backend": "VULKAN", "vendor": "V", "renderer": "R", "version": "1"}),
        );
        assert_eq!(
            state(true, true),
            json!({"enabled": true, "backend": "VULKAN", "renderer": "R", "cycles_device": "lazy"})
        );
        assert_eq!(state(true, false)["vendor"], "V");
        assert_eq!(state(false, false)["backend"], "NONE");

        // A resolved compute device is reported under one name, in compact form too.
        super::super::render::record_cycles_device("OPTIX", None);
        assert_eq!(state(true, true)["cycles_device"], "OPTIX");
        assert_eq!(state(true, false)["cycles_device"], "OPTIX");
        assert_eq!(state(true, false)["reason"], "config gpu=false");

        // A GPU session without a usable compute device says so in reason, next to the
        // reason it has the GPU at all; a GPU-free session keeps its own reason only.
        super::super::render::record_cycles_device(
            "CPU",
            Some("no usable Cycles compute device (OPTIX: none; CUDA: none)".into()),
        );
        let reason = state(true, false)["reason"].as_str().unwrap().to_string();
        assert!(reason.starts_with("config gpu=false; "), "{reason}");
        assert!(
            reason.contains("no usable Cycles compute device"),
            "{reason}"
        );
        assert_eq!(state(true, false)["cycles_device"], "CPU");
        assert_eq!(state(false, false)["reason"], "config gpu=false");
    }

    fn test_settings(tag: &str, slots: usize, timeout_ms: u64) -> Settings {
        let dir = std::env::temp_dir().join(format!(
            "ba-gpu-admission-unit-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Settings {
            slots,
            min_free_mib: 0,
            prefix: dir.join("slot"),
            timeout: Some((Duration::from_millis(timeout_ms), "gpu_wait_timeout_ms")),
            external: false,
            cpu_renders: false,
            probe: || None,
        }
    }

    #[test]
    fn externally_admitted_calls_take_no_slot() {
        let s = Settings {
            external: true,
            ..test_settings("external", 1, 100)
        };
        let prefix = s.prefix.clone();
        let _other = gpu_slot::try_acquire(&prefix, 1).unwrap().unwrap();
        let result = run_command(Some(s), || {
            acquire()?;
            acquire()?;
            Ok(json!({}))
        })
        .unwrap();
        assert_eq!(result["gpu_slot"]["mode"], "external", "{result}");
        assert_eq!(result["gpu_slot"]["slot"], Value::Null);
        assert_eq!(result["gpu_wait_ms"], 0.0);
    }

    #[test]
    fn with_admitted_scopes_the_request_flag() {
        assert!(!CALL_ADMITTED.with(|c| c.get()));
        with_admitted(true, || {
            assert!(externally_admitted());
            with_admitted(false, || assert!(!CALL_ADMITTED.with(|c| c.get())));
            assert!(CALL_ADMITTED.with(|c| c.get()));
        });
        assert!(!CALL_ADMITTED.with(|c| c.get()));
    }

    #[test]
    fn settings_follow_config_and_gpu_mode() {
        let config = BaConfig::default();
        assert_eq!(config.gpu_slots, 2);
        assert!(
            settings_for(&config, false, false).is_none(),
            "GPU-free renders take no slot"
        );
        let gpu = settings_for(&config, true, false).expect("GPU session takes slots");
        assert_eq!(gpu.slots, 2);
        assert_eq!(gpu.prefix, ba_supervisor::default_gpu_slot_prefix());
        assert!(
            settings_for(&config, true, true).is_none(),
            "pool workers render under their session's slot"
        );
        let cpu = BaConfig {
            gpu_slots_for_cpu_renders: true,
            gpu_slot_prefix: Some(PathBuf::from("/x/slot")),
            ..BaConfig::default()
        };
        assert_eq!(
            settings_for(&cpu, false, false).unwrap().prefix,
            PathBuf::from("/x/slot")
        );
        let off = BaConfig {
            gpu_slots: 0,
            ..BaConfig::default()
        };
        assert!(settings_for(&off, true, false).is_none());
    }

    #[test]
    fn acquire_outside_a_command_is_a_no_op() {
        acquire().unwrap();
    }

    #[test]
    fn command_holds_one_slot_until_it_ends_and_reports_it() {
        let s = test_settings("holds", 1, 1000);
        let prefix = s.prefix.clone();
        let result = run_command(Some(s), || {
            acquire()?;
            acquire()?; // already held: no second slot, no wait
            assert!(
                gpu_slot::try_acquire(&prefix, 1).unwrap().is_none(),
                "the slot is held during the command"
            );
            Ok(json!({"path": "/x.png"}))
        })
        .unwrap();
        assert_eq!(result["path"], "/x.png");
        assert_eq!(result["gpu_slot"]["mode"], "slot");
        assert_eq!(result["gpu_slot"]["slot"], 1);
        assert_eq!(result["gpu_slot"]["slots"], 1);
        assert_eq!(result["gpu_slot"]["vram_check"], "off");
        assert_eq!(result["gpu_slot"]["waited_for"], Value::Null);
        assert!(result["gpu_wait_ms"].is_number());
        assert!(
            gpu_slot::try_acquire(&prefix, 1).unwrap().is_some(),
            "released when the command ended"
        );
    }

    #[test]
    fn commands_without_renders_get_no_gpu_fields() {
        let s = test_settings("no-render", 1, 1000);
        let result = run_command(Some(s), || Ok(json!({"ok": 1}))).unwrap();
        assert_eq!(result, json!({"ok": 1}));
    }

    #[test]
    fn synchronous_wait_times_out_with_a_clear_error() {
        let s = test_settings("timeout", 1, 150);
        let _other = gpu_slot::try_acquire(&s.prefix, 1).unwrap().unwrap();
        let started = Instant::now();
        let error = run_command(Some(s), || {
            acquire()?;
            Ok(json!({}))
        })
        .unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(140));
        assert_eq!(error.code, ErrorCode::Timeout, "{}", error.message);
        assert!(error.message.starts_with("GPU busy"), "{}", error.message);
        assert!(
            error.message.contains("gpu_wait_timeout_ms"),
            "{}",
            error.message
        );
        let details = error.details.expect("details");
        assert_eq!(details["reason"], "GPU_BUSY");
        assert_eq!(details["waiting_for"], "slot");
        assert_eq!(
            (details["slots"].clone(), details["slots_taken"].clone()),
            (json!(1), json!(1))
        );
    }

    #[test]
    fn vram_wait_is_bounded_and_names_free_vs_required() {
        let s = Settings {
            min_free_mib: 4000,
            probe: || Some(1500),
            ..test_settings("vram", 2, 300)
        };
        let started = Instant::now();
        let error = run_command(Some(s), || {
            acquire()?;
            Ok(json!({}))
        })
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "bounded by the 300 ms wait"
        );
        assert_eq!(error.code, ErrorCode::Timeout);
        assert!(error.message.contains("1500 MiB"), "{}", error.message);
        assert!(error.message.contains("4000 MiB"), "{}", error.message);
        let hint = error.fix_hint.clone().unwrap_or_default();
        assert!(hint.contains("background: true"), "{hint}");
        assert!(hint.contains("gpu_min_free_mib"), "{hint}");
        let details = error.details.unwrap();
        assert_eq!(details["reason"], "GPU_BUSY");
        assert_eq!(details["waiting_for"], "vram");
        assert_eq!(details["free_vram_mib"], 1500);
        assert_eq!(details["min_free_mib"], 4000);
    }

    #[test]
    fn sync_wait_bound_is_the_shorter_configured_timeout() {
        let bound = |gpu_wait_timeout_ms, default_timeout_ms| {
            sync_wait_bound(&BaConfig {
                gpu_wait_timeout_ms,
                default_timeout_ms,
                ..BaConfig::default()
            })
        };
        assert_eq!(
            sync_wait_bound(&BaConfig::default()),
            Some((Duration::from_millis(60_000), "gpu_wait_timeout_ms"))
        );
        assert_eq!(
            bound(60_000, 5_000),
            Some((Duration::from_millis(5_000), "default_timeout_ms"))
        );
        assert_eq!(
            bound(0, 600_000),
            Some((Duration::from_millis(600_000), "default_timeout_ms"))
        );
        assert_eq!(bound(0, 0), None);
    }

    #[test]
    fn queued_job_is_cancelled_by_its_scope() {
        let s = test_settings("cancel", 1, 1);
        let _other = gpu_slot::try_acquire(&s.prefix, 1).unwrap().unwrap();
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let scope = std::sync::Arc::new(cmd_jobs::JobScope::new(
            "job-1",
            std::sync::Arc::clone(&flag),
            |_| {},
        ));
        let f = std::sync::Arc::clone(&flag);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            f.store(true, Ordering::SeqCst);
        });
        // A job ignores the 1 ms synchronous timeout and waits until cancelled.
        let error = cmd_jobs::with_job_scope(scope, || {
            run_command(Some(s), || {
                acquire()?;
                Ok(json!({}))
            })
        })
        .unwrap_err();
        canceller.join().unwrap();
        assert_eq!(error.code, ErrorCode::JobCancelled, "{}", error.message);
        assert!(error.details.unwrap()["gpu_wait_ms"].as_u64().unwrap() >= 200);
    }
}
