//! Process liveness, verified termination and cross-process file locks.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// True when pid exists and is not an already-reaped zombie.
///
/// Zombie children are reaped opportunistically so a detached daemon that
/// exited does not make the registry look alive forever.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return false;
        }
    }
    if proc_state(pid).as_deref() == Some("Z") {
        return !reap_pid(pid);
    }
    true
}

fn proc_state(pid: u32) -> Option<String> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = raw.rsplit_once(')')?;
    rest.split_whitespace().next().map(ToString::to_string)
}

/// True until every thread of pid has exited. Unlike pid_alive, a leader that already
/// exited (zombie) while other threads still tear down counts as running: the process
/// still holds its memory, GPU and files until the last thread is gone.
pub fn process_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    match proc_state(pid).as_deref() {
        None => false,
        Some("Z" | "X" | "x") => {
            let threads = std::fs::read_dir(format!("/proc/{pid}/task"))
                .map(|tasks| tasks.count())
                .unwrap_or(0);
            if threads > 1 {
                return true;
            }
            reap_pid(pid);
            false
        }
        Some(_) => true,
    }
}

/// Wall-clock start time of pid in unix seconds (field 22 of /proc/<pid>/stat plus the
/// boot time).
pub fn process_started_unix(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let ticks: f64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let btime: f64 = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (hz > 0).then(|| btime + ticks / hz as f64)
}

/// SIGTERM pid's whole thread group, escalating to SIGKILL after grace; works on a
/// process whose leader already exited. Returns true when every thread is gone.
pub fn terminate_process(pid: u32, grace: Duration) -> bool {
    let wait = |timeout: Duration| {
        let deadline = Instant::now() + timeout;
        while process_running(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        !process_running(pid)
    };
    if !process_running(pid) {
        return true;
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    if wait(grace) {
        return true;
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    wait(Duration::from_secs(2))
}

/// Best-effort non-blocking reap. Returns true when the child was reaped or is
/// not our direct child (ECHILD); false while the process is still exiting.
fn reap_pid(pid: u32) -> bool {
    let mut status = 0;
    let rc = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
    if rc == pid as libc::pid_t {
        return true;
    }
    if rc == -1 {
        return io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
    }
    false
}

/// Poll until the process is gone, returning true when it exited in time.
pub fn wait_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !pid_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long a client waits after a session.shutdown reply for the daemon to exit.
pub const SHUTDOWN_EXIT_WAIT: Duration = Duration::from_secs(10);

/// After a session.shutdown reply: wait (bounded) until the daemon process named by its
/// `pid` has exited, so a status or list right afterwards no longer shows it running, and
/// record the outcome as `exited`.
pub fn await_shutdown_exit(result: &mut serde_json::Value) {
    let Some(pid) = result.get("pid").and_then(serde_json::Value::as_u64) else {
        return;
    };
    if pid as u32 == std::process::id() {
        return;
    }
    let exited = wait_pid_exit(pid as u32, SHUTDOWN_EXIT_WAIT);
    if let Some(map) = result.as_object_mut() {
        map.insert("exited".into(), exited.into());
    }
}

/// Terminate a process with SIGTERM, escalating to SIGKILL after grace.
/// Returns true when the process is gone.
pub fn terminate_pid(pid: u32, grace: Duration) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    if wait_pid_exit(pid, grace) {
        reap_pid(pid);
        return true;
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    wait_pid_exit(pid, Duration::from_secs(2));
    reap_pid(pid);
    !pid_alive(pid)
}

/// True when `/proc/<pid>/cmdline` is non-empty (a live process that has not yet dropped
/// its argv on exit).
pub fn process_has_cmdline(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|raw| !raw.is_empty())
}

/// Guard against PID reuse: only treat a process as our daemon when its argv
/// still names our socket path. Never kill a foreign process after a reboot.
pub fn process_is_our_daemon(pid: u32, socket_path: &Path) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let wanted = socket_path.as_os_str().as_bytes();
    raw.split(|byte| *byte == 0)
        .any(|arg| !arg.is_empty() && arg == wanted)
}

/// An exclusive, advisory flock on a lock file. Dropping releases the lock.
#[derive(Debug)]
pub struct FileLock {
    file: std::fs::File,
}

impl FileLock {
    /// Acquire an exclusive lock, blocking until any competing supervisor
    /// process (another CLI invocation) finishes starting/stopping the session.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        let fd = file.as_raw_fd();
        loop {
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        unsafe {
            libc::flock(fd, libc::LOCK_UN);
        }
    }
}
