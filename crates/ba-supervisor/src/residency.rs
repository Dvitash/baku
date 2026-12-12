//! Bounded GPU residency: at most K live GPU-capable workers, shared by every Baku daemon of
//! the user, whatever runtime root it uses.
//!
//! A permit is a stable, locked file `<prefix>-residency/slot-<n>.lock` for n in 1..=K. The
//! kernel owns the lock, so a crashed or killed daemon releases its permit without anyone
//! cleaning up, and the lock file itself is never unlinked while in use. This is a lifetime
//! lock, distinct from the render admission in [`crate::gpu_slot`]: it is taken before the
//! engine boots and held through shutdown, and its files never coincide with the render locks.
//!
//! Each holder publishes an owner-private `slot-<n>.state` signal (0600 in a 0700 directory)
//! with a unique epoch, its pid, an LRU idle stamp and whether it is eligible to park. A daemon
//! that finds every permit taken does not wait blindly: it asks the oldest idle eligible holder
//! to self-park by writing a single `slot-<n>.request` naming that holder's epoch. Only that
//! holder acts on it (see [`Permit::requested`]), and a stale request can never hit a later
//! holder because the epoch differs. Requests are serialized under `alloc.lock`, so one
//! eviction is outstanding at a time; a failed park is reported with [`Permit::decline`] and a
//! requester gives up with a capacity error after a bounded wait.
//!
//! The whole domain is local-storage only: inaccessible directories, foreign ownership and
//! network filesystems fail closed. Legacy processes that do not participate cannot be capped;
//! this module never kills them, and an occupied slot without a state file is treated as
//! non-parkable rather than guessed at.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths::{
    default_gpu_slot_prefix, effective_uid, ensure_private_dir, runtime_fs_network,
};

/// Default cap on resident GPU-capable workers (config default; a larger configured value wins).
pub const DEFAULT_LIMIT: usize = 3;

/// How long [`Permit::acquire`] waits for a requested park or a free permit before failing.
pub const PARK_WAIT: Duration = Duration::from_secs(120);

/// Poll interval while waiting for a permit.
const POLL: Duration = Duration::from_millis(50);

const FORMAT: u32 = 1;
const MAX_LIMIT: usize = 256;
const ALLOC_FILE: &str = "alloc.lock";
const CAPACITY: &str = "SESSION_CAPACITY";

/// One held residency permit. Dropping it releases the slot and removes its signal.
#[derive(Debug)]
pub struct Permit {
    file: File,
    /// 1-based slot number.
    pub index: usize,
    /// The locked permit file.
    pub path: PathBuf,
    dir: PathBuf,
    epoch: String,
}

impl Permit {
    /// Take one of at most `limit` machine-wide residency permits, before engine init.
    ///
    /// The permit directory comes from `BAKU_GPU_SLOT_PREFIX` (the same override as
    /// `config.gpu_slot_prefix`) and is shared across runtime roots; without it,
    /// `~/.baku/gpu-slot-residency`.
    pub fn acquire(limit: usize) -> Result<Self, String> {
        let prefix = resolve_prefix(std::env::var_os("BAKU_GPU_SLOT_PREFIX"));
        Self::acquire_with_prefix(limit, &prefix)
    }

    /// Like Permit::acquire with the prefix the caller resolved from config.gpu_slot_prefix
    /// (for example gpu_slot_prefix(&config)), so a configured prefix is honoured without
    /// relying on the environment.
    pub fn acquire_with_prefix(limit: usize, prefix: &Path) -> Result<Self, String> {
        acquire_in(limit, &residency_dir(prefix), PARK_WAIT)
    }

    /// Record that this worker is idle (`eligible`) or busy. The idle stamp is the LRU clock
    /// another daemon uses to choose who parks first. Ineligible holders are never asked.
    ///
    /// Best effort: a write that fails leaves the previous, more conservative, signal.
    pub fn idle(&self, eligible: bool) {
        let _ = self.publish(eligible);
    }

    /// Break ties consistently across runtime roots. Cache release gets a
    /// full sampling interval before this fallback can retire a context.
    pub fn oldest_idle(&self, limit: usize) -> bool {
        (1..=limit)
            .filter_map(|slot| read_state(&state_path(&self.dir, slot)))
            .filter(|state| state.eligible)
            .min_by_key(|state| (state.idle_ms, state.slot))
            .is_some_and(|state| state.epoch == self.epoch)
    }

    /// Whether another daemon has asked this holder to park. Poll this between commands and on
    /// an idle timer; only a request naming this permit's epoch counts.
    pub fn requested(&self) -> bool {
        read_request(&self.dir, self.index)
            .is_some_and(|request| request.target_epoch == self.epoch)
    }

    /// Report that a requested park failed and this worker stays resident. Clears the request
    /// and marks the holder ineligible (pinned) until it calls [`Permit::idle`] again.
    pub fn decline(&self) {
        let _ = self.publish(false);
        self.remove_request();
    }

    /// Publish the holder's epoch, pid, idle stamp and eligibility.
    fn publish(&self, eligible: bool) -> io::Result<()> {
        let state = SlotState {
            format: FORMAT,
            slot: self.index,
            epoch: self.epoch.clone(),
            pid: std::process::id(),
            idle_ms: now_ms(),
            eligible,
        };
        write_state(&self.dir, &state)
    }

    fn remove_request(&self) {
        remove_request_for_target(&self.dir, self.index, &self.epoch);
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let path = state_path(&self.dir, self.index);
        if read_state(&path).is_some_and(|state| state.epoch == self.epoch) {
            let _ = std::fs::remove_file(path);
        }
        self.remove_request();
        crate::liveness::forget_in_forked_children(self.file.as_raw_fd());
        unlock(&self.file);
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SlotState {
    format: u32,
    slot: usize,
    epoch: String,
    pid: u32,
    idle_ms: u64,
    eligible: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct ParkRequest {
    format: u32,
    slot: usize,
    target_epoch: String,
    requester_epoch: String,
    requester_pid: u32,
    at_ms: u64,
}

struct Occupant {
    slot: usize,
    state: SlotState,
    requested: bool,
}

/// What one attempt under the allocator lock found.
struct Attempt {
    permit: Option<Permit>,
    /// The live request (this daemon's or another's) the next wait is behind.
    request: Option<(usize, String)>,
    /// Whether that request was written by this acquire call.
    own: bool,
}

/// The permit directory for a GPU slot prefix: a sibling of the render locks, never one of
/// them. Cross-root daemons with the same prefix share this one directory.
pub fn residency_dir(prefix: &Path) -> PathBuf {
    let mut name = prefix.as_os_str().to_owned();
    name.push("-residency");
    PathBuf::from(name)
}

fn resolve_prefix(value: Option<OsString>) -> PathBuf {
    match value.filter(|value| !value.is_empty()) {
        Some(path) => ba_protocol::platform::expand_home(&path.to_string_lossy()),
        None => default_gpu_slot_prefix(),
    }
}

fn acquire_in(limit: usize, dir: &Path, wait: Duration) -> Result<Permit, String> {
    if limit == 0 || limit > MAX_LIMIT {
        return Err(format!(
            "{CAPACITY}: GPU residency limit {limit} is outside 1..={MAX_LIMIT}"
        ));
    }
    prepare_dir(dir)?;
    let epoch = next_epoch();
    let deadline = Instant::now() + wait;
    let mut own: Option<(usize, String)> = None;
    loop {
        let found = match with_alloc(dir, || attempt(dir, limit, &epoch, own.as_ref())) {
            Ok(found) => found,
            Err(error) => {
                if let Some((slot, _)) = &own {
                    remove_own_request(dir, *slot, &epoch);
                }
                return Err(error);
            }
        };
        if let Some(permit) = found.permit {
            if let Some((slot, _)) = &own {
                remove_own_request(dir, *slot, &epoch);
            }
            return Ok(permit);
        }
        let (slot, target) = found
            .request
            .as_ref()
            .map(|(slot, target)| (*slot, target.clone()))
            .expect("a full attempt always has a request or an error");
        own = found.own.then_some((slot, target));
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            remove_own_request(dir, slot, &epoch);
            return Err(format!(
                "{CAPACITY}: all {limit} GPU residency slots are held and no park completed within {wait:?}"
            ));
        }
        std::thread::sleep(POLL.min(left));
    }
}

/// Claim a free permit, else return the live request to wait behind (writing one if allowed).
fn attempt(
    dir: &Path,
    limit: usize,
    epoch: &str,
    own: Option<&(usize, String)>,
) -> Result<Attempt, String> {
    let mut occupants = Vec::new();
    for slot in 1..=limit {
        match try_lock_path(&slot_lock_path(dir, slot))? {
            Some(file) => {
                let _ = std::fs::remove_file(state_path(dir, slot));
                let _ = std::fs::remove_file(request_path(dir, slot));
                let state = SlotState {
                    format: FORMAT,
                    slot,
                    epoch: epoch.to_string(),
                    pid: std::process::id(),
                    idle_ms: now_ms(),
                    eligible: false,
                };
                if let Err(error) = write_state(dir, &state) {
                    unlock(&file);
                    return Err(format!(
                        "{CAPACITY}: cannot publish residency state in {}: {error}",
                        dir.display()
                    ));
                }
                crate::liveness::close_in_forked_children(file.as_raw_fd());
                return Ok(Attempt {
                    permit: Some(Permit {
                        file,
                        index: slot,
                        path: slot_lock_path(dir, slot),
                        dir: dir.to_path_buf(),
                        epoch: epoch.to_string(),
                    }),
                    request: None,
                    own: false,
                });
            }
            None => {
                let Some(state) = read_state(&state_path(dir, slot)) else {
                    continue; // an unmanaged holder: counted, never guessed at
                };
                let requested = match read_request(dir, slot) {
                    Some(request) if request.target_epoch == state.epoch && state.eligible => true,
                    Some(_) => {
                        let _ = std::fs::remove_file(request_path(dir, slot));
                        false
                    }
                    None => false,
                };
                occupants.push(Occupant {
                    slot,
                    state,
                    requested,
                });
            }
        }
    }

    if let Some((slot, target)) = own {
        let held = occupants
            .iter()
            .any(|o| o.slot == *slot && o.state.epoch == *target);
        let asked = read_request(dir, *slot).is_some_and(|request| request.target_epoch == *target);
        if held && !asked && !occupants.iter().any(|o| o.state.eligible) {
            return Err(format!(
                "{CAPACITY}: park request for residency slot {slot} was declined"
            ));
        }
    }

    if let Some(existing) = occupants.iter().find(|o| o.requested) {
        return Ok(Attempt {
            permit: None,
            request: Some((existing.slot, existing.state.epoch.clone())),
            own: own.is_some_and(|(slot, target)| {
                existing.slot == *slot && &existing.state.epoch == target
            }),
        });
    }

    let victim = occupants
        .iter()
        .filter(|o| o.state.eligible && !o.requested)
        .min_by_key(|o| (o.state.idle_ms, o.slot));
    let Some(victim) = victim else {
        let reasons = occupants
            .iter()
            .map(|o| {
                format!(
                    "slot {} pid {} {}",
                    o.slot,
                    o.state.pid,
                    if o.state.eligible {
                        "requested"
                    } else {
                        "pinned"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "{CAPACITY}: all {limit} GPU residency slots are held by non-parkable workers ({reasons})"
        ));
    };

    let request = ParkRequest {
        format: FORMAT,
        slot: victim.slot,
        target_epoch: victim.state.epoch.clone(),
        requester_epoch: epoch.to_string(),
        requester_pid: std::process::id(),
        at_ms: now_ms(),
    };
    write_request(dir, &request)?;
    Ok(Attempt {
        permit: None,
        request: Some((victim.slot, victim.state.epoch.clone())),
        own: true,
    })
}

fn with_alloc<T>(dir: &Path, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let file = open_lock(&dir.join(ALLOC_FILE))?;
    lock(&file)?;
    let result = f();
    unlock(&file);
    result
}

fn prepare_dir(dir: &Path) -> Result<(), String> {
    ensure_private_dir(dir).map_err(|error| {
        format!(
            "{CAPACITY}: cannot create GPU residency directory {}: {error}",
            dir.display()
        )
    })?;
    let meta = std::fs::symlink_metadata(dir).map_err(|error| {
        format!(
            "{CAPACITY}: cannot inspect GPU residency directory {}: {error}",
            dir.display()
        )
    })?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "{CAPACITY}: GPU residency path {} is not a directory",
            dir.display()
        ));
    }
    if meta.uid() != effective_uid() {
        return Err(format!(
            "{CAPACITY}: GPU residency directory {} belongs to another user",
            dir.display()
        ));
    }
    if let Some(fs) = runtime_fs_network(dir) {
        return Err(format!(
            "{CAPACITY}: GPU residency directory {} is on {fs}; flock needs local storage",
            dir.display()
        ));
    }
    Ok(())
}

fn slot_lock_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("slot-{slot}.lock"))
}

fn state_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("slot-{slot}.state"))
}

fn request_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("slot-{slot}.request"))
}

fn write_state(dir: &Path, state: &SlotState) -> io::Result<()> {
    let bytes = serde_json::to_vec(state)
        .map_err(|error| io::Error::other(format!("could not encode residency state: {error}")))?;
    write_atomic(dir, &state_path(dir, state.slot), &bytes, &state.epoch)
}

fn read_state(path: &Path) -> Option<SlotState> {
    let bytes = std::fs::read(path).ok()?;
    let state: SlotState = serde_json::from_slice(&bytes).ok()?;
    (state.format == FORMAT).then_some(state)
}

fn write_request(dir: &Path, request: &ParkRequest) -> Result<(), String> {
    let bytes = serde_json::to_vec(request)
        .map_err(|error| format!("{CAPACITY}: could not encode park request: {error}"))?;
    write_atomic(
        dir,
        &request_path(dir, request.slot),
        &bytes,
        &request.requester_epoch,
    )
    .map_err(|error| {
        format!(
            "{CAPACITY}: cannot write park request in {}: {error}",
            dir.display()
        )
    })
}

fn read_request(dir: &Path, slot: usize) -> Option<ParkRequest> {
    let bytes = std::fs::read(request_path(dir, slot)).ok()?;
    let request: ParkRequest = serde_json::from_slice(&bytes).ok()?;
    // A request is not a durable instruction to discard a worker.
    // Retire it if the blocked launcher has already gone away.
    let alive = request.requester_pid > 0
        && unsafe { libc::kill(request.requester_pid as libc::pid_t, 0) } == 0;
    (request.format == FORMAT
        && request.slot == slot
        && alive
        && now_ms().saturating_sub(request.at_ms) <= PARK_WAIT.as_millis() as u64)
        .then_some(request)
}

fn remove_own_request(dir: &Path, slot: usize, requester_epoch: &str) {
    if read_request(dir, slot).is_some_and(|request| request.requester_epoch == requester_epoch) {
        let _ = std::fs::remove_file(request_path(dir, slot));
    }
}

/// Remove a request naming this holder's epoch, whoever wrote it.
fn remove_request_for_target(dir: &Path, slot: usize, target_epoch: &str) {
    if read_request(dir, slot).is_some_and(|request| request.target_epoch == target_epoch) {
        let _ = std::fs::remove_file(request_path(dir, slot));
    }
}

/// Write a complete file at a unique temporary name, then rename it into place, so a reader
/// never sees a partial signal.
fn write_atomic(dir: &Path, path: &Path, bytes: &[u8], epoch: &str) -> io::Result<()> {
    static TMP: AtomicU64 = AtomicU64::new(0);
    let slot = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("signal");
    let unique = TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{slot}.{epoch}.{unique}.tmp"));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn open_lock(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|error| {
            format!(
                "{CAPACITY}: cannot open GPU residency lock {}: {error}",
                path.display()
            )
        })
}

/// Lock `path` if it is free, on the file at the path (a replaced file is retried).
fn try_lock_path(path: &Path) -> Result<Option<File>, String> {
    loop {
        let file = open_lock(path)?;
        match try_lock(&file) {
            Ok(true) => {
                if crate::liveness::locked_at(&file, path) {
                    return Ok(Some(file));
                }
                unlock(&file);
            }
            Ok(false) => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "{CAPACITY}: flock failed on {}: {error}",
                    path.display()
                ));
            }
        }
    }
}

fn lock(file: &File) -> Result<(), String> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(format!(
                "{CAPACITY}: residency allocator lock failed: {error}"
            ));
        }
    }
}

fn try_lock(file: &File) -> io::Result<bool> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(code) if code == libc::EWOULDBLOCK => return Ok(false),
            _ => return Err(error),
        }
    }
}

fn unlock(file: &File) {
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// A per-acquisition epoch: pid, wall clock, process-local sequence and urandom stay distinct
/// across a slot's successive owners, so a stale request or signal names no live holder.
fn next_epoch() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut random = [0u8; 8];
    let _ = File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut random));
    format!(
        "{}-{:x}-{:x}-{:x}",
        std::process::id(),
        now_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        u64::from_ne_bytes(random)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ba-residency-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn wait_until(mut check: impl FnMut() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn request_count(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".request"))
                    .count()
            })
            .unwrap_or(0)
    }

    fn dead_state(dir: &Path, slot: usize) {
        write_state(
            dir,
            &SlotState {
                format: FORMAT,
                slot,
                epoch: "dead-owner-epoch".to_string(),
                pid: 999_999,
                idle_ms: now_ms().saturating_sub(60_000),
                eligible: true,
            },
        )
        .unwrap();
    }

    #[test]
    fn default_limit_is_three_and_zero_is_rejected() {
        assert_eq!(DEFAULT_LIMIT, 3);
        let dir = temp("limit");
        assert!(acquire_in(0, &dir, Duration::ZERO).is_err());
        assert!(acquire_in(MAX_LIMIT + 1, &dir, Duration::ZERO).is_err());
    }

    #[test]
    fn three_residents_admit_and_release_by_number() {
        let dir = temp("admit");
        let a = acquire_in(3, &dir, PARK_WAIT).unwrap();
        let b = acquire_in(3, &dir, PARK_WAIT).unwrap();
        let c = acquire_in(3, &dir, PARK_WAIT).unwrap();
        assert_eq!((a.index, b.index, c.index), (1, 2, 3));
        let error = acquire_in(3, &dir, Duration::from_millis(100)).unwrap_err();
        assert!(error.contains(CAPACITY), "{error}");
        drop(b);
        let again = acquire_in(3, &dir, PARK_WAIT).unwrap();
        assert_eq!(again.index, 2);
        drop((a, c, again));
        assert_eq!(request_count(&dir), 0);
    }

    /// Five logical sessions, K=3: the fourth asks the oldest eligible idle resident to park,
    /// the fifth asks the next oldest, skipping a victim that declines.
    #[test]
    fn five_logical_sessions_park_the_oldest_idle_eligible_one() {
        let dir = temp("five");
        let a = acquire_in(3, &dir, PARK_WAIT).unwrap();
        a.idle(true);
        std::thread::sleep(Duration::from_millis(5));
        let b = acquire_in(3, &dir, PARK_WAIT).unwrap();
        b.idle(true);
        std::thread::sleep(Duration::from_millis(5));
        let c = acquire_in(3, &dir, PARK_WAIT).unwrap();
        c.idle(true);

        let (fourth_dir, fourth_wait) = (dir.clone(), Duration::from_secs(2));
        let fourth = std::thread::spawn(move || acquire_in(3, &fourth_dir, fourth_wait));
        wait_until(|| a.requested(), "slot 1 to be asked to park");
        assert!(
            !b.requested() && !c.requested(),
            "only one request at a time"
        );
        assert_eq!(request_count(&dir), 1);
        drop(a);
        let d = fourth.join().unwrap().unwrap();
        assert_eq!(d.index, 1);
        assert!(!d.requested(), "a fresh holder is not already asked");

        let (fifth_dir, fifth_wait) = (dir.clone(), Duration::from_secs(2));
        let fifth = std::thread::spawn(move || acquire_in(3, &fifth_dir, fifth_wait));
        wait_until(|| b.requested(), "slot 2 to be asked to park");
        assert!(!c.requested() && !d.requested());
        b.decline();
        assert!(!b.requested(), "decline clears the request");
        wait_until(
            || c.requested(),
            "a pinned worker yields to the next idle worker",
        );
        drop(c);
        let e = fifth.join().unwrap().unwrap();
        assert_eq!(e.index, 3);
        drop((b, d, e));
    }

    /// Two requesters behind K=1 share one outstanding request; a decline wakes both with a
    /// capacity error instead of a second request or an endless wait.
    #[test]
    fn dual_requests_are_avoided_and_decline_ends_the_wait() {
        let dir = temp("dual");
        let a = acquire_in(1, &dir, PARK_WAIT).unwrap();
        a.idle(true);
        let (d1, d2) = (dir.clone(), dir.clone());
        let first = std::thread::spawn(move || acquire_in(1, &d1, Duration::from_secs(2)));
        wait_until(|| a.requested(), "the first request");
        let second = std::thread::spawn(move || acquire_in(1, &d2, Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(request_count(&dir), 1, "one eviction at a time");
        a.decline();
        assert!(first.join().unwrap().is_err());
        assert!(second.join().unwrap().is_err());
        assert!(!a.requested());
        drop(a);
    }

    /// The kernel releases a killed owner's permit; the next caller cleans the stale signal and
    /// request and takes the stable lock file.
    #[test]
    fn a_dead_permit_owner_releases_its_slot_and_stale_signals() {
        let flock = std::process::Command::new("flock")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success());
        if !flock {
            return; // util-linux flock(1) is not installed
        }
        let dir = temp("death");
        prepare_dir(&dir).unwrap();
        dead_state(&dir, 1);
        let lock = slot_lock_path(&dir, 1);
        let mut child = std::process::Command::new("flock")
            .args(["-F", lock.to_str().unwrap(), "sleep", "60"])
            .spawn()
            .expect("util-linux flock(1) is needed for this test");
        wait_until(
            || try_lock_path(&lock).unwrap().is_none(),
            "the child to hold the permit",
        );
        write_request(
            &dir,
            &ParkRequest {
                format: FORMAT,
                slot: 1,
                target_epoch: "dead-owner-epoch".to_string(),
                requester_epoch: "stale-requester".to_string(),
                requester_pid: 1,
                at_ms: now_ms(),
            },
        )
        .unwrap();
        let error = acquire_in(1, &dir, Duration::from_millis(150)).unwrap_err();
        assert!(error.contains(CAPACITY), "{error}");
        child.kill().unwrap();
        child.wait().unwrap();
        let permit = acquire_in(1, &dir, Duration::from_secs(2)).unwrap();
        let state = read_state(&state_path(&dir, 1)).unwrap();
        assert_ne!(state.epoch, "dead-owner-epoch");
        assert_eq!(state.epoch, permit.epoch);
        assert_eq!(request_count(&dir), 0, "stale park request was removed");
        drop(permit);
    }

    /// Residency is its own domain, never a render admission lock; the prefix override names it
    /// and is shared by every runtime root.
    #[test]
    fn prefix_override_names_a_separate_cross_root_domain() {
        let prefix = PathBuf::from("/tmp/ba-residency-prefix-test");
        let dir = residency_dir(&prefix);
        assert_eq!(
            dir,
            PathBuf::from("/tmp/ba-residency-prefix-test-residency")
        );
        assert_ne!(
            dir.join("slot-1.lock"),
            crate::gpu_slot::lock_path(&prefix, 1)
        );
        assert_eq!(
            resolve_prefix(Some(OsString::from("/tmp/ba-residency-prefix-test"))),
            prefix
        );
        assert_eq!(
            resolve_prefix(Some(OsString::new())),
            default_gpu_slot_prefix()
        );
        assert_eq!(resolve_prefix(None), default_gpu_slot_prefix());

        let dynamic = temp("prefix");
        let permit = Permit::acquire_with_prefix(1, &dynamic).unwrap();
        assert_eq!(permit.path, residency_dir(&dynamic).join("slot-1.lock"));
        drop(permit);
        let _ = std::fs::remove_dir_all(residency_dir(&dynamic));
    }
}
