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
