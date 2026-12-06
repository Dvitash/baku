//! Warm worker pool for parallel chunked rendering (RS-14).
//!
//! Workers are ordinary named sessions (prefix-N) so they appear in
//! SessionManager::list_sessions and can be inspected/stopped by the CLI.
//! A pool never owns a private render path: callers submit plain commands via
//! run_parallel/run_chunks, which lets render.sequence split frame chunks across
//! prewarmed workers with zero cold-start shader compiles.

use crate::error::{Result, SupervisorError};
use crate::session::{SessionClient, SessionManager, SessionStatus};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// Pool configuration. GPU usage is OFF by default so the workstation GPU can
/// stay free for training; callers must opt in before shader prewarm or any
/// render command that would initialise Vulkan/Cycles.
#[derive(Debug, Clone, Default)]
pub struct PoolConfig {
    /// Size 0 until a caller explicitly asks for workers.
    pub size: usize,
    /// Allow workers to use the GPU (prewarm, EEVEE/Cycles renders).
    pub gpu: bool,
    /// Advisory VRAM budget for the pool, surfaced in status. Workers are not
    /// allowed to exceed it by policy; enforcement belongs to the render caller.
    pub max_vram_mb: Option<u64>,
    /// Run the tiny prewarm render on every worker when ensure() starts them.
    pub prewarm_shaders: bool,
}

/// Status for every worker slot in the pool.
#[derive(Debug, Clone, Serialize)]
pub struct PoolStatus {
    pub prefix: String,
    pub size: usize,
    pub ready: usize,
    pub gpu: bool,
    pub max_vram_mb: Option<u64>,
    pub workers: Vec<PoolWorkerStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolWorkerStatus {
    pub index: usize,
    pub session_id: String,
    pub boot_ms: Option<f64>,
    pub status: SessionStatus,
}

/// One command dispatched to one pool worker.
#[derive(Debug, Clone)]
pub struct PoolJob {
    pub worker: Option<usize>,
    pub cmd: String,
    pub params: Value,
}

impl PoolJob {
    pub fn new(cmd: impl Into<String>, params: Value) -> Self {
        Self {
            worker: None,
            cmd: cmd.into(),
            params,
        }
    }

    pub fn on_worker(mut self, worker: usize) -> Self {
        self.worker = Some(worker);
        self
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolJobResult {
    pub worker: usize,
    pub session_id: String,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub elapsed_ms: f64,
}

impl PoolJobResult {
    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.result.is_some()
    }
}

/// The command sent by prewarm. Defaults to a tiny EEVEE render so Vulkan
/// pipeline caches are compiled before the first production frame.
#[derive(Debug, Clone)]
pub struct PrewarmRequest {
    pub cmd: String,
    pub params: Value,
}

impl Default for PrewarmRequest {
    fn default() -> Self {
        Self {
            cmd: "render.preview".to_string(),
            params: json!({
                "frame": 1,
                "width": 160,
                "height": 90,
                "samples": 2,
                "preview_mode": "eevee_fast",
                "simplify_subdiv": 0,
                "inline_thumbnail": false,
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PrewarmWorkerResult {
    pub worker: usize,
    pub session_id: String,
    pub ok: bool,
    pub elapsed_ms: f64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrewarmReport {
    pub cmd: String,
    pub total_ms: f64,
    pub workers: Vec<PrewarmWorkerResult>,
}

/// A pool of N warm ba-daemon workers backed by a SessionManager.
#[derive(Debug)]
pub struct WorkerPool {
    manager: SessionManager,
    prefix: String,
    size: usize,
    gpu: bool,
    max_vram_mb: Option<u64>,
    prewarm_shaders: bool,
    boot_ms: Mutex<HashMap<String, f64>>,
}

impl WorkerPool {
    /// Explicitly sized pool. GPU use stays disabled until set_gpu_enabled(true).
    pub fn new(mut manager: SessionManager, size: usize) -> Self {
        apply_gpu_env(&mut manager, false, None);
        Self {
            manager,
            prefix: "pool".to_string(),
            size,
            gpu: false,
            max_vram_mb: None,
            prewarm_shaders: false,
            boot_ms: Mutex::new(HashMap::new()),
        }
    }

    /// Build with the safe default: size 0, GPU off, no prewarm.
    ///
    /// ba-protocol's pool_size is deliberately NOT used here: after the GPU
    /// rule change a pool must never allocate VRAM just because a config file
    /// was created. Call scale()/set_gpu_enabled() explicitly.
    pub fn from_config(manager: SessionManager) -> Self {
        Self::with_pool_config(manager, PoolConfig::default())
    }

    pub fn with_pool_config(mut manager: SessionManager, config: PoolConfig) -> Self {
        apply_gpu_env(&mut manager, config.gpu, config.max_vram_mb);
        Self {
            manager,
            prefix: "pool".to_string(),
            size: config.size,
            gpu: config.gpu,
            max_vram_mb: config.max_vram_mb,
            prewarm_shaders: config.prewarm_shaders,
            boot_ms: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> PoolConfig {
        PoolConfig {
            size: self.size,
            gpu: self.gpu,
            max_vram_mb: self.max_vram_mb,
            prewarm_shaders: self.prewarm_shaders,
        }
    }

    pub fn gpu_enabled(&self) -> bool {
        self.gpu
    }

    pub fn set_gpu_enabled(&mut self, gpu: bool) {
        self.gpu = gpu;
        apply_gpu_env(&mut self.manager, self.gpu, self.max_vram_mb);
    }

    pub fn max_vram_mb(&self) -> Option<u64> {
        self.max_vram_mb
    }

    pub fn set_max_vram_mb(&mut self, max_vram_mb: Option<u64>) {
        self.max_vram_mb = max_vram_mb;
        apply_gpu_env(&mut self.manager, self.gpu, self.max_vram_mb);
    }

    /// Override the session-name prefix (sanitised to a valid session id).
    pub fn with_prefix(mut self, prefix: impl AsRef<str>) -> Self {
        self.prefix = sanitize_prefix(prefix.as_ref());
        self
    }

    pub fn manager(&self) -> &SessionManager {
        &self.manager
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn session_id(&self, index: usize) -> String {
        format!("{}-{}", self.prefix, index)
    }

    /// The manager that starts worker `index`: it adds `--pool-index index` so the
    /// worker reports its slot (pool.status worker_index / role).
    fn manager_for(&self, index: usize) -> SessionManager {
        let mut manager = self.manager.clone();
        manager.daemon.args.push("--pool-index".into());
        manager.daemon.args.push(index.to_string().into());
        manager
    }

    /// Spawn every missing worker concurrently and return the resulting status.
    /// Already-warm workers are reused, so this is cheap after the first call.
    pub fn ensure(&mut self) -> Result<PoolStatus> {
        let workers: Vec<(String, SessionManager)> = (0..self.size)
            .map(|index| (self.session_id(index), self.manager_for(index)))
            .collect();
        let results: Vec<Result<(String, bool, f64)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = workers
                .into_iter()
                .map(|(session_id, manager)| {
                    scope.spawn(move || {
                        let started = Instant::now();
                        let outcome = manager.ensure_running_outcome(&session_id)?;
                        Ok::<_, SupervisorError>((
                            session_id,
                            outcome.started,
                            started.elapsed().as_secs_f64() * 1000.0,
                        ))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(SupervisorError::Internal(
                            "pool worker ensure thread panicked".into(),
                        ))
                    })
                })
                .collect()
        });
        let mut boot = self
            .boot_ms
            .lock()
            .map_err(|_| SupervisorError::Internal("pool boot-time lock poisoned".into()))?;
        for result in results {
            let (session_id, started, elapsed_ms) = result?;
            if started {
                boot.insert(session_id, elapsed_ms);
            }
        }
        drop(boot);
        Ok(self.status())
    }

    /// ensure() plus configured shader prewarm. Prewarm requires gpu=true.
    pub fn start(&mut self) -> Result<PoolStatus> {
        let status = self.ensure()?;
        if self.prewarm_shaders && self.gpu {
            self.prewarm()?;
        }
        Ok(status)
    }

    /// Grow or shrink the pool. Shrinking gracefully stops the highest workers.
    pub fn scale(&mut self, size: usize) -> Result<PoolStatus> {
        let previous = self.size;
        if size < previous {
            self.stop_range(size..previous)?;
        }
        self.size = size;
        self.ensure()
    }

    /// Stop the workers in `range` concurrently (each one tears down its own Blender).
    /// Returns how many were running.
    fn stop_range(&self, range: std::ops::Range<usize>) -> Result<usize> {
        let ids: Vec<String> = range.map(|index| self.session_id(index)).collect();
        let manager = &self.manager;
        let results: Vec<Result<bool>> = std::thread::scope(|scope| {
            let handles: Vec<_> = ids
                .iter()
                .map(|session_id| scope.spawn(move || manager.stop(session_id)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(SupervisorError::Internal(
                            "pool worker stop thread panicked".into(),
                        ))
                    })
                })
                .collect()
        });
        if let Ok(mut boot) = self.boot_ms.lock() {
            for session_id in &ids {
                boot.remove(session_id);
            }
        }
        let mut stopped = 0;
        for result in results {
            if result? {
                stopped += 1;
            }
        }
        Ok(stopped)
    }

    pub fn status(&self) -> PoolStatus {
        let boot = self
            .boot_ms
            .lock()
            .map(|map| map.clone())
            .unwrap_or_default();
        let workers: Vec<PoolWorkerStatus> = (0..self.size)
            .map(|index| {
                let session_id = self.session_id(index);
                let status = self
                    .manager
                    .status(&session_id)
                    .unwrap_or_else(|_| self.manager.not_found_status(&session_id));
                PoolWorkerStatus {
                    index,
                    session_id: session_id.clone(),
                    boot_ms: boot.get(&session_id).copied(),
                    status,
                }
            })
            .collect();
        let ready = workers
            .iter()
            .filter(|worker| worker.status.healthy)
            .count();
        PoolStatus {
            prefix: self.prefix.clone(),
            size: self.size,
            ready,
            gpu: self.gpu,
            max_vram_mb: self.max_vram_mb,
            workers,
        }
    }

    pub fn worker(&self, index: usize) -> Result<SessionClient> {
        if index >= self.size {
            return Err(SupervisorError::InvalidArgument(format!(
                "worker index {index} is outside pool size {}",
                self.size
            )));
        }
        self.manager_for(index)
            .ensure_running(&self.session_id(index))
    }

    /// Ensure the pool then render the configured tiny prewarm frame on every
    /// worker. Shader compilation happens here, not on the first real frame.
    ///
    /// Refused unless GPU use was explicitly enabled; Blender would otherwise
    /// allocate Vulkan/Cycles VRAM that the training job needs.
    pub fn prewarm(&mut self) -> Result<PrewarmReport> {
        self.prewarm_with(PrewarmRequest::default())
    }

    pub fn prewarm_with(&mut self, request: PrewarmRequest) -> Result<PrewarmReport> {
        if !self.gpu {
            return Err(SupervisorError::InvalidArgument(
                "shader prewarm is disabled: the GPU is reserved for training.                  Enable it explicitly with WorkerPool::set_gpu_enabled(true) when the GPU is free."
                    .into(),
            ));
        }
        self.ensure()?;
        if self.size == 0 {
            return Ok(PrewarmReport {
                cmd: request.cmd,
                total_ms: 0.0,
                workers: Vec::new(),
            });
        }
        let clients: Vec<SessionClient> = (0..self.size)
            .map(|index| self.worker(index))
            .collect::<Result<_>>()?;
        let started = Instant::now();
        let results: Vec<PrewarmWorkerResult> = std::thread::scope(|scope| {
            let handles: Vec<_> = clients
                .iter()
                .enumerate()
                .map(|(index, client)| {
                    let client = client.clone();
                    let session_id = self.session_id(index);
                    let cmd = request.cmd.clone();
                    let params = request.params.clone();
                    scope.spawn(move || {
                        let t0 = Instant::now();
                        match client.call(&cmd, params) {
                            Ok(_) => PrewarmWorkerResult {
                                worker: index,
                                session_id,
                                ok: true,
                                elapsed_ms: round_ms(t0.elapsed().as_secs_f64() * 1000.0),
                                error: None,
                            },
                            Err(e) => PrewarmWorkerResult {
                                worker: index,
                                session_id,
                                ok: false,
                                elapsed_ms: round_ms(t0.elapsed().as_secs_f64() * 1000.0),
                                error: Some(e.to_string()),
                            },
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| PrewarmWorkerResult {
                        worker: usize::MAX,
                        session_id: String::new(),
                        ok: false,
                        elapsed_ms: 0.0,
                        error: Some("prewarm thread panicked".to_string()),
                    })
                })
                .collect()
        });
        Ok(PrewarmReport {
            cmd: request.cmd,
            total_ms: round_ms(started.elapsed().as_secs_f64() * 1000.0),
            workers: results,
        })
    }

    /// Dispatch independent commands in parallel. Jobs without an explicit
    /// worker are assigned round-robin; every job reports its own error so one
    /// failed chunk does not hide the successful frames.
    pub fn run_parallel(&mut self, jobs: Vec<PoolJob>) -> Result<Vec<PoolJobResult>> {
        if self.size == 0 {
            return Err(SupervisorError::InvalidArgument(
                "cannot dispatch jobs to a zero-size worker pool; call pool.scale first".into(),
            ));
        }
        self.ensure()?;
        let clients: Vec<SessionClient> = (0..self.size)
            .map(|index| self.worker(index))
            .collect::<Result<_>>()?;
        let results: Vec<PoolJobResult> = std::thread::scope(|scope| {
            let handles: Vec<_> = jobs
                .into_iter()
                .enumerate()
                .map(|(position, job)| {
                    let index = job.worker.unwrap_or(position) % clients.len();
                    let client = clients[index].clone();
                    let session_id = self.session_id(index);
                    scope.spawn(move || {
                        let started = Instant::now();
                        let outcome = client.call(&job.cmd, job.params);
                        let (result, error) = match outcome {
                            Ok(value) => (Some(value), None),
                            Err(e) => (None, Some(e.to_string())),
                        };
                        PoolJobResult {
                            worker: index,
                            session_id,
                            result,
                            error,
                            elapsed_ms: round_ms(started.elapsed().as_secs_f64() * 1000.0),
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| PoolJobResult {
                        worker: usize::MAX,
                        session_id: String::new(),
                        result: None,
                        error: Some("pool job thread panicked".to_string()),
                        elapsed_ms: 0.0,
                    })
                })
                .collect()
        });
        Ok(results)
    }

    /// Convenience for render chunks: each chunk object is merged over the base
    /// parameters and dispatched across the pool.
    pub fn run_chunks(
        &mut self,
        cmd: &str,
        base: &Value,
        chunks: Vec<Value>,
    ) -> Result<Vec<PoolJobResult>> {
        let base = base.as_object().cloned().unwrap_or_else(Map::new);
        let jobs = chunks
            .into_iter()
            .map(|chunk| {
                let mut params = base.clone();
                if let Some(object) = chunk.as_object() {
                    for (key, value) in object {
                        params.insert(key.clone(), value.clone());
                    }
                }
                PoolJob::new(cmd, Value::Object(params))
            })
            .collect();
        self.run_parallel(jobs)
    }

    /// Stop every worker and clear boot timings. Returns how many were running.
    pub fn shutdown(&self) -> Result<usize> {
        let stopped = self.stop_range(0..self.size)?;
        if let Ok(mut boot) = self.boot_ms.lock() {
            boot.clear();
        }
        Ok(stopped)
    }
}

/// Tell each spawned worker whether it may touch the GPU and what VRAM budget
/// the caller allows.
fn apply_gpu_env(manager: &mut SessionManager, gpu: bool, max_vram_mb: Option<u64>) {
    // init_gpu decides --gpu, which the daemon applies after BLENDER_AGENT_GPU.
    manager.set_init_gpu(gpu);
    manager
        .daemon
        .env
        .retain(|(key, _)| key != "BLENDER_AGENT_GPU" && key != "BLENDER_AGENT_MAX_VRAM_MB");
    manager.daemon.env.push((
        "BLENDER_AGENT_GPU".into(),
        if gpu { "1".into() } else { "0".into() },
    ));
    if let Some(max) = max_vram_mb {
        manager
            .daemon
            .env
            .push(("BLENDER_AGENT_MAX_VRAM_MB".into(), max.to_string().into()));
    }
}

fn sanitize_prefix(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(48));
    for (index, ch) in input.chars().take(48).enumerate() {
        let valid = ch.is_ascii_alphanumeric() || (index > 0 && matches!(ch, '.' | '_' | '-'));
        out.push(if valid { ch } else { '-' });
    }
    if out.is_empty() {
        return "pool".to_string();
    }
    if !out
        .chars()
        .next()
        .map(|c| c.is_ascii_alphanumeric())
        .unwrap_or(false)
    {
        out.insert(0, 'p');
    }
    out
}

fn round_ms(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}
