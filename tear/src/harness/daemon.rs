//! [`Daemon`]: one real `ba-daemon` per trial, isolated in the trial's data dir.
//!
//! Layout under `<data_dir>/<name>-<seed>/`: `rt/blender-agent/` (the supervisor's runtime root:
//! sessions, logs, locks), `config.json` (BLENDER_AGENT_CONFIG), `xdg/{config,data,state,run,cache}`
//! and `logs/<session>.log` (direct spawns). The socket path is the supervisor's own
//! `socket_path_for(runtime_root, session)`: data dirs are long, so it is normally the short
//! `/tmp/ba-<uid>/<fnv64>.sock` form, unique per trial dir and session.
//!
//! Two ways to start ([`Launch`]): `Direct` spawns ba-daemon with explicit flags (`--no-idle` or
//! `--idle-shutdown N`, `--gpu` only when asked and BA_TEAR_GPU=1) from a dedicated long-lived
//! thread with PR_SET_PDEATHSIG=SIGKILL, so the daemon dies with the host; `Supervisor` starts it
//! through `ba_supervisor::SessionManager` (runtime dir = the trial's, daemon program =
//! $BA_TEAR_BIN_DIR/ba-daemon) for lifecycle and recovery tests; the supervisor setsid()s its
//! daemons, so every PID it reports is recorded and killed on Drop.
//!
//! A non-GPU daemon gets the trial's own cache dir; a GPU daemon keeps the normal persistent
//! shader cache (a cold EEVEE compile is ~45 s).
//!
//! [`Daemon::finish`] stops the daemon the documented way (`session.shutdown` direct,
//! `SessionManager::stop` supervised) and checks **M-ALL-3**: no PID it ever had is alive, its
//! socket, session record and `/dev/shm/blender-agent/<session>-<pid>` dir (snapshots) and
//! `mesh-*-<pid>.bin` buffers are gone, and its lock file isn't held. A leak is a failure,
//! never a cleanup. Drop only cleans (SIGKILL by exact, argv-verified PID; files removed).

use super::client::Client;
use ba_protocol::{BaConfig, GpuMode};
use ba_supervisor::{
    DaemonLauncher, SessionManager, ShaderCache, pid_alive, process_is_our_daemon,
    resolve_runtime_root, socket_path_for, validate_session_id, wait_pid_exit,
};
use serde_json::json;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tear_host::{Failure, HostCtx};

pub const SESSION_PREFIX: &str = "teartest-";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Launch {
    Direct,
    Supervisor,
}

#[derive(Clone, Debug)]
pub struct DaemonOpts {
    /// Session id suffix: the session is `teartest-<name>`; also the trial subdir.
    pub name: String,
    pub launch: Launch,
    /// Initialise Blender's GPU (refused unless BA_TEAR_GPU=1).
    pub gpu: bool,
    /// None: idle shutdown disabled (`--no-idle`); Some(n): `--idle-shutdown n`.
    pub idle_shutdown_secs: Option<u64>,
    /// Direct spawns only: require this request token (`--token`). Supervised daemons always
    /// get the supervisor's random token, which [`Daemon::client`] sends.
    pub token: Option<String>,
    pub boot_timeout: Duration,
}

impl DaemonOpts {
    pub fn direct(name: &str) -> Self {
        Self {
            name: name.into(),
            launch: Launch::Direct,
            gpu: false,
            idle_shutdown_secs: None,
            token: None,
            boot_timeout: Duration::from_secs(120),
        }
    }

    pub fn supervised(name: &str) -> Self {
        Self {
            launch: Launch::Supervisor,
            ..Self::direct(name)
        }
    }

    #[must_use]
    pub fn gpu(mut self, on: bool) -> Self {
        self.gpu = on;
        self
    }

    #[must_use]
    pub fn idle_shutdown(mut self, secs: u64) -> Self {
        self.idle_shutdown_secs = Some(secs);
        self
    }

    #[must_use]
    pub fn token(mut self, token: &str) -> Self {
        self.token = Some(token.into());
        self
    }
}

/// $BA_TEAR_BIN_DIR (tear/run.sh sets it to the release folder with ba and ba-daemon).
pub fn bin_dir() -> Result<PathBuf, Failure> {
    std::env::var_os("BA_TEAR_BIN_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| {
            Failure::assert(
                "harness",
                "BA_TEAR_BIN_DIR is unset: run through tear/run.sh",
            )
        })
}

/// True when the run may start GPU daemons (tear/run.sh --gpu).
pub fn gpu_allowed() -> bool {
    std::env::var("BA_TEAR_GPU").as_deref() == Ok("1")
}

/// The trial's own folder for `name`, emptied: `<data_dir>/<name>-<seed>`.
pub fn trial_dir(ctx: &HostCtx, name: &str) -> Result<PathBuf, Failure> {
    let base = if ctx.data_dir.is_empty() {
        std::env::temp_dir().join(format!("ba-tear-{}", std::process::id()))
    } else {
        PathBuf::from(&ctx.data_dir)
    };
    let dir = base.join(format!("{name}-{:x}", ctx.seed));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)
        .map_err(|e| Failure::assert("harness", format!("trial dir {}: {e}", dir.display())))?;
    Ok(dir)
}

type Job = Box<dyn FnOnce() + Send>;

/// Runs `f` on one thread that lives as long as the host: PR_SET_PDEATHSIG fires when the
/// spawning *thread* exits, so spawning from a scoped round thread would kill the daemon early.
fn on_spawner<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    static TX: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("ba-tear-spawner".into())
            .spawn(move || {
                for job in rx {
                    job();
                }
            })
            .expect("spawn the spawner thread");
        Mutex::new(tx)
    });
    let (rtx, rrx) = mpsc::channel();
    tx.lock()
        .expect("spawner lock")
        .send(Box::new(move || {
            let _ = rtx.send(f());
        }))
        .expect("spawner alive");
    rrx.recv().expect("spawner answered")
}

pub struct Daemon {
    session: String,
    launch: Launch,
    dir: PathBuf,
    runtime_root: PathBuf,
    socket: PathBuf,
    token: Option<String>,
    log: PathBuf,
    pid: u32,
    pids: Vec<u32>,
    child: Option<Child>,
    manager: Option<SessionManager>,
    finished: bool,
}

fn fail(msg: impl Into<String>) -> Failure {
    Failure::assert("daemon-start", msg)
}

fn tail(path: &Path) -> String {
    let s = std::fs::read_to_string(path).unwrap_or_default();
    let n = s.len().saturating_sub(2000);
    s[s.char_indices()
        .map(|(i, _)| i)
        .find(|&i| i >= n)
        .unwrap_or(0)..]
        .to_string()
}

impl Daemon {
    /// Starts a daemon for this trial and waits until it answers session.ping.
    pub fn start(ctx: &HostCtx, opts: DaemonOpts) -> Result<Daemon, Failure> {
        let session = format!("{SESSION_PREFIX}{}", opts.name);
        validate_session_id(&session).map_err(|e| fail(e.to_string()))?;
        if opts.gpu && !gpu_allowed() {
            return Err(fail(
                "a GPU daemon was asked for without BA_TEAR_GPU=1 (tear/run.sh --gpu)",
            ));
        }
        let bin = bin_dir()?.join("ba-daemon");
        let dir = trial_dir(ctx, &opts.name)?;
        let runtime_root = resolve_runtime_root(Some(&dir.join("rt")));
        let socket = socket_path_for(&runtime_root, &session);
        let config = dir.join("config.json");
        let xdg = dir.join("xdg");
        for sub in ["config", "data", "state", "run", "cache"] {
            std::fs::create_dir_all(xdg.join(sub)).map_err(|e| fail(e.to_string()))?;
        }
        let _ = std::fs::set_permissions(
            xdg.join("run"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        );
        let cache = if opts.gpu {
            ShaderCache::resolve(&BaConfig::default()).root
        } else {
            xdg.join("cache")
        };
        let env: Vec<(&str, PathBuf)> = vec![
            ("BLENDER_AGENT_CONFIG", config.clone()),
            ("XDG_CONFIG_HOME", xdg.join("config")),
            ("XDG_DATA_HOME", xdg.join("data")),
            ("XDG_STATE_HOME", xdg.join("state")),
            ("XDG_RUNTIME_DIR", xdg.join("run")),
        ];
        let mut d = Daemon {
            session: session.clone(),
            launch: opts.launch,
            dir: dir.clone(),
            runtime_root: runtime_root.clone(),
            socket: socket.clone(),
            token: None,
            log: dir.join("logs").join(format!("{session}.log")),
            pid: 0,
            pids: Vec::new(),
            child: None,
            manager: None,
            finished: false,
        };
        match opts.launch {
            Launch::Direct => {
                std::fs::create_dir_all(dir.join("logs")).map_err(|e| fail(e.to_string()))?;
                let log = std::fs::File::create(&d.log).map_err(|e| fail(e.to_string()))?;
                let log2 = log.try_clone().map_err(|e| fail(e.to_string()))?;
                let mut cmd = Command::new(&bin);
                cmd.arg("--socket")
                    .arg(&socket)
                    .arg("--session")
                    .arg(&session)
                    .arg("--config")
                    .arg(&config);
                match opts.idle_shutdown_secs {
                    None => cmd.arg("--no-idle"),
                    Some(s) => cmd.arg("--idle-shutdown").arg(s.to_string()),
                };
                cmd.arg(if opts.gpu { "--gpu" } else { "--no-gpu" });
                if let Some(t) = &opts.token {
                    cmd.arg("--token").arg(t);
                }
                for (k, v) in &env {
                    cmd.env(k, v);
                }
                cmd.env("BLENDER_AGENT_GPU", if opts.gpu { "1" } else { "0" })
                    .env("BLENDER_AGENT_RUNTIME_DIR", &runtime_root)
                    .env("XDG_CACHE_HOME", &cache);
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::from(log))
                    .stderr(Stdio::from(log2));
                let parent = std::process::id();
                // SAFETY: only async-signal-safe libc calls between fork and exec.
                unsafe {
                    cmd.pre_exec(move || {
                        if libc::prctl(
                            libc::PR_SET_PDEATHSIG,
                            libc::SIGKILL as libc::c_ulong,
                            0,
                            0,
                            0,
                        ) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::getppid() as u32 != parent {
                            return Err(std::io::Error::other("the host died before exec"));
                        }
                        Ok(())
                    });
                }
                let child = on_spawner(move || cmd.spawn())
                    .map_err(|e| fail(format!("spawn {}: {e}", bin.display())))?;
                d.pid = child.id();
                d.pids.push(d.pid);
                d.child = Some(child);
                d.token = opts.token.clone();
                d.wait_ready(opts.boot_timeout)?;
            }
            Launch::Supervisor => {
                let mut cfg = BaConfig {
                    gpu: if opts.gpu { GpuMode::On } else { GpuMode::Off },
                    idle_shutdown_secs: opts.idle_shutdown_secs.unwrap_or(0),
                    ..BaConfig::default()
                };
                if !opts.gpu {
                    cfg.cache_dir = Some(cache.clone());
                }
                let mut m = SessionManager::try_new(Some(dir.join("rt")), cfg)
                    .map_err(|e| fail(e.to_string()))?;
                let mut launcher = DaemonLauncher::new(&bin);
                for (k, v) in &env {
                    launcher = launcher.env(*k, v);
                }
                m.set_daemon_launcher(launcher);
                m.set_init_gpu(opts.gpu);
                m.set_boot_timeout(opts.boot_timeout);
                d.log = m.log_path(&session).map_err(|e| fail(e.to_string()))?;
                let st = m.start(&session);
                d.manager = Some(m);
                let st = st.map_err(|e| fail(format!("supervisor start: {e}")))?;
                if let Some(pid) = st.pid {
                    d.pid = pid;
                    d.pids.push(pid);
                }
                d.refresh();
                if d.pid == 0 {
                    return Err(fail("the supervisor reported no daemon PID"));
                }
            }
        }
        Ok(d)
    }

    fn wait_ready(&mut self, timeout: Duration) -> Result<(), Failure> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(c) = self.child.as_mut()
                && let Ok(Some(status)) = c.try_wait()
            {
                return Err(fail(format!(
                    "ba-daemon exited during boot ({status}): {}",
                    tail(&self.log)
                )));
            }
            if self.socket.exists()
                && let Ok(mut c) = Client::connect(&self.socket, self.token.clone())
                && c.call("session.ping", json!({}))
                    .map(|r| r.is_ok())
                    .unwrap_or(false)
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(fail(format!(
                    "ba-daemon didn't answer within {timeout:?}: {}",
                    tail(&self.log)
                )));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Re-reads the supervisor's record (after a restart the PID, and with it the token, change).
    pub fn refresh(&mut self) {
        let Some(m) = &self.manager else { return };
        if let Some(rec) = m.read_record(&self.session) {
            if rec.pid != 0 && !self.pids.contains(&rec.pid) {
                self.pids.push(rec.pid);
            }
            if rec.pid != 0 {
                self.pid = rec.pid;
            }
            self.socket = rec.socket_path;
            self.token = Some(rec.token);
        }
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn launch(&self) -> Launch {
        self.launch
    }

    /// The current daemon PID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Every PID this daemon has had (supervisor restarts add one).
    pub fn pids(&self) -> &[u32] {
        &self.pids
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// The trial's folder for this daemon (scratch files such as .blend saves go here).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// The daemon's snapshot / shm dir: `/dev/shm/blender-agent/<session>-<pid>`.
    pub fn shm_dir(&self) -> PathBuf {
        ba_protocol::shm_base_dir().join(format!("{}-{}", self.session, self.pid))
    }

    /// The supervisor, for supervised daemons.
    pub fn manager(&self) -> Option<&SessionManager> {
        self.manager.as_ref()
    }

    pub fn alive(&self) -> bool {
        pid_alive(self.pid)
    }

    /// A new connection (with the token when there is one).
    pub fn client(&self) -> Result<Client, Failure> {
        Client::connect(&self.socket, self.token.clone())
    }

    /// M-ALL-1: a fresh connection gets a pong from this session.
    pub fn ping(&mut self) -> Result<(), Failure> {
        self.refresh();
        let mut c = self.client()?;
        let r = c.call("session.ping", json!({}))?;
        let v = r.expect_ok("M-ALL-1")?;
        if v.get("pong").and_then(serde_json::Value::as_bool) != Some(true)
            || v.get("session_id").and_then(serde_json::Value::as_str)
                != Some(self.session.as_str())
        {
            return Err(Failure::assert(
                "M-ALL-1@pong",
                format!("session.ping answered {v}"),
            ));
        }
        Ok(())
    }

    /// Sends `signal` to the current PID (exact PID, argv-verified). For crash tests.
    pub fn signal(&self, signal: i32) -> bool {
        if self.pid != 0 && pid_alive(self.pid) && process_is_our_daemon(self.pid, &self.socket) {
            // SAFETY: plain kill(2) on a PID verified to be our daemon.
            unsafe { libc::kill(self.pid as libc::pid_t, signal) == 0 }
        } else {
            false
        }
    }

    /// Stops the daemon the documented way (unless it's already gone) and checks M-ALL-3.
    pub fn finish(&mut self) -> Result<(), Failure> {
        self.finished = true;
        self.refresh();
        if let Some(m) = &self.manager {
            m.stop(&self.session).map_err(|e| {
                Failure::assert("M-ALL-3@stop", format!("SessionManager::stop: {e}"))
            })?;
        } else if pid_alive(self.pid) {
            let mut c = self.client()?;
            c.call("session.shutdown", json!({}))?
                .expect_ok("M-ALL-3@stop")?;
        }
        for &pid in &self.pids {
            wait_pid_exit(pid, Duration::from_secs(20));
        }
        if let Some(c) = self.child.as_mut() {
            let _ = c.try_wait();
        }
        self.check_leaks()
    }

    /// M-ALL-3 now: what of this daemon survives (empty when nothing).
    pub fn leaks(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for &pid in &self.pids {
            if pid_alive(pid) {
                out.push(("process", format!("pid {pid} is still running")));
            }
        }
        if self.socket.exists() {
            out.push(("socket", format!("{} still exists", self.socket.display())));
        }
        if let Some(m) = &self.manager {
            if let Ok(p) = m.record_path(&self.session)
                && p.exists()
            {
                out.push(("record", format!("{} still exists", p.display())));
            }
            if let Ok(p) = m.lock_path(&self.session)
                && lock_held(&p)
            {
                out.push(("lock", format!("{} is still locked", p.display())));
            }
        }
        let base = ba_protocol::shm_base_dir();
        for &pid in &self.pids {
            let dir = base.join(format!("{}-{pid}", self.session));
            if dir.exists() {
                out.push(("shm", format!("{} still exists", dir.display())));
            }
            let suffix = format!("-{pid}.bin");
            for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("mesh-") && name.ends_with(&suffix) {
                    out.push(("shm", format!("{} still exists", e.path().display())));
                }
            }
        }
        out
    }

    /// [`Daemon::leaks`] as a failure `M-ALL-3@<what>`.
    pub fn check_leaks(&self) -> Result<(), Failure> {
        let leaks = self.leaks();
        match leaks.first() {
            None => Ok(()),
            Some((what, _)) => Err(Failure::assert(
                format!("M-ALL-3@{what}"),
                leaks
                    .iter()
                    .map(|(w, m)| format!("{w}: {m}"))
                    .collect::<Vec<_>>()
                    .join("; "),
            )),
        }
    }
}

fn lock_held(path: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    else {
        return false;
    };
    // SAFETY: flock on a file we own; the lock (if taken) is released when f drops.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    rc != 0
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.refresh();
        let mut cleaned = Vec::new();
        for &pid in &self.pids {
            if pid_alive(pid) && process_is_our_daemon(pid, &self.socket) {
                // SAFETY: kill(2) on a PID verified (argv names our socket) to be our daemon.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                wait_pid_exit(pid, Duration::from_secs(5));
                cleaned.push(format!("killed pid {pid}"));
            }
        }
        if let Some(c) = self.child.as_mut() {
            let _ = c.try_wait();
        }
        if self.socket.exists() {
            let _ = std::fs::remove_file(&self.socket);
            cleaned.push("socket".into());
        }
        let base = ba_protocol::shm_base_dir();
        for &pid in &self.pids {
            let dir = base.join(format!("{}-{pid}", self.session));
            if dir.exists() && !pid_alive(pid) {
                let _ = std::fs::remove_dir_all(&dir);
                cleaned.push(dir.display().to_string());
            }
        }
        if !self.finished && !cleaned.is_empty() {
            eprintln!(
                "ba-tear: cleaned up after {} at trial end: {}",
                self.session,
                cleaned.join(", ")
            );
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(seed: u64) -> HostCtx {
        let dir = std::env::temp_dir().join(format!("ba-tear-harness-test-{}", std::process::id()));
        HostCtx {
            seed,
            data_dir: dir.display().to_string(),
            ..Default::default()
        }
    }

    fn have_bins() -> bool {
        if std::env::var_os("BA_TEAR_BIN_DIR").is_none() {
            let release = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release");
            if !release.join("ba-daemon").exists() {
                eprintln!(
                    "skipping: no ba-daemon (build it with cargo build --release -p ba-daemon)"
                );
                return false;
            }
            // SAFETY: set before any daemon starts; the value is the same for every test.
            unsafe { std::env::set_var("BA_TEAR_BIN_DIR", release) };
        }
        true
    }

    #[test]
    fn direct_and_supervised_finish_clean() {
        if !have_bins() {
            return;
        }
        for opts in [
            DaemonOpts::direct("harness-direct"),
            DaemonOpts::supervised("harness-sup"),
        ] {
            let mut d = Daemon::start(&ctx(1), opts).unwrap();
            d.ping().unwrap();
            assert!(d.shm_dir().exists());
            d.finish().unwrap();
        }
    }

    #[test]
    fn a_killed_daemon_leaks_and_finish_says_so() {
        if !have_bins() {
            return;
        }
        let mut d = Daemon::start(&ctx(2), DaemonOpts::direct("harness-kill")).unwrap();
        assert!(d.signal(libc::SIGKILL));
        wait_pid_exit(d.pid(), Duration::from_secs(5));
        let e = d.finish().unwrap_err();
        assert!(e.name.as_deref().unwrap().starts_with("M-ALL-3@"), "{e:?}");
        let c = Client::connect(Path::new("/nonexistent.sock"), None)
            .err()
            .unwrap();
        assert_eq!(c.name.as_deref(), Some("M-ALL-1@connect"));
    }
}
