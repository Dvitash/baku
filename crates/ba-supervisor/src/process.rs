//! The supervisors' per-session serialization lock.

use std::cell::RefCell;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

/// Bound the number of synchronous requests waiting for boot or another
/// process's lock. Leave the other workers available for live documents.
#[derive(Clone)]
pub struct WaitBudget(Arc<AtomicUsize>);

struct Request {
    available: Arc<AtomicUsize>,
    cancelled: Arc<AtomicBool>,
}
thread_local! {
    // A synchronous supervisor call can take locks in several layers.
    // Scope cancellation to this call only; CLI and daemon have no budget.
    static REQUEST: RefCell<Option<Arc<Request>>> = const { RefCell::new(None) };
}

struct Restore(Option<Arc<Request>>);
impl Drop for Restore {
    fn drop(&mut self) {
        REQUEST.replace(self.0.take());
    }
}

impl WaitBudget {
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(AtomicUsize::new(limit)))
    }
    pub fn run<T>(&self, cancelled: Arc<AtomicBool>, run: impl FnOnce() -> T) -> T {
        let _restore = Restore(REQUEST.replace(Some(Arc::new(Request {
            available: self.0.clone(),
            cancelled,
        }))));
        run()
    }
}

pub(crate) struct Wait(Option<Arc<Request>>);
impl Wait {
    pub(crate) fn begin() -> io::Result<Self> {
        let context = REQUEST.with_borrow(Clone::clone);
        if let Some(req) = &context {
            req.check()?;
            req.available
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "SERVER_BUSY: pooled startup wait limit reached",
                    )
                })?;
        }
        Ok(Self(context))
    }
    pub(crate) fn check(&self) -> io::Result<()> {
        self.0.as_ref().map_or(Ok(()), |req| req.check())
    }
}
impl Request {
    fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "JOB_CANCELLED: cancelled before dispatch",
            ));
        }
        Ok(())
    }
}
impl Drop for Wait {
    fn drop(&mut self) {
        if let Some(req) = &self.0 {
            req.available.fetch_add(1, Ordering::Release);
        }
    }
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
        if REQUEST.with_borrow(Option::is_some) {
            if let Some(lock) = Self::try_acquire(path)? {
                return Ok(lock);
            }
            let wait = Wait::begin()?;
            // Most handoffs are short; back off only for long boots.
            let mut backoff = Duration::from_micros(250);
            loop {
                // No portable flock unlock notification. Never enter a
                // blocking syscall that would outlive the client.
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(10));
                wait.check()?;
                if let Some(lock) = Self::try_acquire(path)? {
                    return Ok(lock);
                }
            }
        }
        Self::open(path, false)?.ok_or_else(|| io::ErrorKind::WouldBlock.into())
    }

    /// GC skips a busy owner rather than waiting in reverse lock order.
    pub(crate) fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        Self::open(path, true)
    }

    fn open(path: &Path, nonblocking: bool) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let fd = file.as_raw_fd();
        loop {
            let rc = unsafe {
                libc::flock(
                    fd,
                    libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 },
                )
            };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if nonblocking && err.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(err);
        }
        Ok(Some(Self { file }))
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_interrupts_a_contended_lock_and_releases_the_wait_budget() {
        let path = std::env::temp_dir().join(format!("ba-wait-{}.lock", std::process::id()));
        let owner = FileLock::acquire(&path).unwrap();
        let budget = WaitBudget::new(1);
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = std::thread::spawn({
            let (budget, stop, path) = (budget.clone(), stop.clone(), path.clone());
            move || budget.run(stop, || FileLock::acquire(&path))
        });
        let start = std::time::Instant::now();
        while budget.0.load(Ordering::Acquire) != 0 {
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::yield_now();
        }
        let full = budget.run(Default::default(), || FileLock::acquire(&path));
        assert_eq!(full.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        stop.store(true, Ordering::Release);
        while !waiting.is_finished() && start.elapsed() < Duration::from_secs(5) {
            std::thread::yield_now();
        }
        drop(owner);
        assert_eq!(
            waiting.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(budget.0.load(Ordering::Acquire), 1);
        std::fs::remove_file(path).unwrap();
    }
}
