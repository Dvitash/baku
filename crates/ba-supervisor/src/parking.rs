//! Durable parking of logical sessions (design sections 6-7: bounded residency).
//!
//! A parked session is an owner-only, write-once payload directory plus one manifest:
//!
//! ```text
//! <root>/sessions/logical/<id>/
//!   manifest.json        committed metadata; its atomic rename is the commit point
//!   checkpoints/<gen>/   immutable payload written by the parker
//!   .generation          last generation handed out (monotonic across close)
//!   restore.json         restore claim (live, or interrupted and fail-closed)
//!   .staging-*           unpublished staging dirs, only while a commit holds the lock
//! ```
//!
//! Every mutation takes an exclusive flock under `<root>/locks/parking/`. The budget decision
//! additionally takes `.budget.lock`, so two processes cannot both pass the cap. A checkpoint
//! becomes visible only after its files are fsynced, renamed into `checkpoints/<gen>` and the
//! manifest is atomically renamed into place. Readers verify the manifest against the payload
//! (exact file set, sizes, checksums) and fail closed: an interrupted or live restore, a corrupt
//! file, or a missing checkpoint never surfaces an older revision as the current scene.
//!
//! Garbage collection evicts oldest parked first, but only unprotected entries: `protected`
//! (or metadata that reports dirty / unsaved / pinned state) is never deleted by TTL or budget
//! pressure. If no unprotected entry can make room, a commit is rejected with `SESSION_CAPACITY`.

use crate::paths::{ensure_private_dir, validate_session_id};
use crate::process::FileLock;
use ba_protocol::BaConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MANIFEST_FORMAT: u32 = 1;
const MANIFEST_FILE: &str = "manifest.json";
const GENERATION_FILE: &str = ".generation";
const RESTORE_CLAIM: &str = "restore.json";
const STATE_PARKED: &str = "parked";
const STATE_FALLBACK: &str = "fallback";
/// A manifest is metadata, never a payload: cap what we are willing to parse.
const MANIFEST_MAX_BYTES: u64 = 1 << 20;
const MAX_CHECKPOINT_FILES: usize = 4096;
const MAX_REL_DEPTH: usize = 8;
const IO_CHUNK: usize = 64 * 1024;

type Res<T> = std::result::Result<T, String>;

static NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileEntry {
    path: String,
    size: u64,
    checksum: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    format: u32,
    id: String,
    generation: u64,
    created_at: u64,
    updated_at: u64,
    state: String,
    /// Sole unsaved/dirty copy: never collected by TTL or the byte budget.
    protected: bool,
    /// Always `checkpoints/<generation>`; anything else fails verification.
    checkpoint: String,
    files: Vec<FileEntry>,
    total_bytes: u64,
    /// Exactly the value the parker returned, including its job rows.
    metadata: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RestoreClaim {
    pid: u32,
    generation: u64,
    started_at: u64,
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    max_bytes: u64,
    ttl_secs: u64,
}

#[derive(Debug, Clone)]
struct Entry {
    id: String,
    manifest: Manifest,
}

/// Visible disk use of parked storage, as [`usage`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub max_bytes: u64,
    pub parked: usize,
}

/// Park `id` durably. `write` receives an empty staging directory owned by the caller and must
/// fill it with the checkpoint payload (normally `scene.blend` plus sidecars), returning the
/// metadata to persist verbatim. The directory is scanned for regular files only; symlinks,
/// special files and an empty payload are rejected. `protected` marks a sole unsaved/dirty copy,
/// which garbage collection will never delete; metadata reporting `dirty`, `unsaved`, `pinned`,
/// a non-empty `pins` list, an empty/absent file path or `state: unsaved` also forces protection.
///
/// The payload is fsynced and renamed to `checkpoints/<generation>`; the manifest rename that
/// points at it is the only commit point, so a crash before it leaves the previous checkpoint
/// (or no checkpoint) current. A commit that would exceed `max_parked_bytes` first collects
/// expired unprotected checkpoints, then oldest unprotected ones; if that cannot make room it
/// fails with `SESSION_CAPACITY` and writes nothing. `max_parked_bytes = 0` disables parking
/// and rejects every commit.
pub fn commit(
    root: &Path,
    id: &str,
    config: &BaConfig,
    protected: bool,
    write: impl FnOnce(&Path) -> Result<Value, String>,
) -> Result<(), String> {
    commit_with(root, id, limits(config), protected, write)
}

fn commit_with(
    root: &Path,
    id: &str,
    limits: Limits,
    protected: bool,
    write: impl FnOnce(&Path) -> Result<Value, String>,
) -> Result<(), String> {
    let root = root_path(root);
    if crate::runtime_fs_network(&root).is_some() {
        return Err("SESSION_CAPACITY: checkpoints require local storage".into());
    }
    validate_session_id(id).map_err(|e| e.to_string())?;
    let logical = ensure_layout(&root)?;
    let dir = logical.join(id);
    private_dir(&dir)?;
    let _lock = session_lock(&root, id)?;
    cleanup_staging(&dir, None);

    if claim_path(&dir).exists() {
        return Err(format!(
            "SESSION_BUSY: '{id}' has a restore claim; finish or abandon the restore before parking again"
        ));
    }
    if limits.max_bytes == 0 {
        return Err(format!(
            "SESSION_CAPACITY: parking is disabled (max_parked_bytes = 0); nothing was written for '{id}'"
        ));
    }

    // The generation advances on every commit and survives close/discard.
    let current = read_manifest_opt(&dir)?;
    let counter = read_generation(&dir)?;
    let generation = current
        .as_ref()
        .map(|m| m.generation)
        .unwrap_or(0)
        .max(counter)
        .saturating_add(1);

    let staging = dir.join(format!(".staging-{}-{}", std::process::id(), nonce()));
    private_dir(&staging)?;
    let metadata = match write(&staging) {
        Ok(metadata) => metadata,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    };

    let files = match scan_tree(&staging, true) {
        Ok(files) if !files.is_empty() => files,
        Ok(_) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!(
                "INVALID_STATE: park of '{id}' produced no checkpoint files in the staging directory"
            ));
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    let total_bytes: u64 = files.iter().map(|f| f.size).sum();
    if let Err(e) = fsync_dir(&staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    let protected = protected || metadata_protected(&metadata);
    let now = now_secs();
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        id: id.to_string(),
        generation,
        created_at: current.as_ref().map(|m| m.created_at).unwrap_or(now),
        updated_at: now,
        state: STATE_PARKED.to_string(),
        protected,
        checkpoint: format!("checkpoints/{generation}"),
        files,
        total_bytes,
        metadata,
    };

    // Budget and collection are serialized across processes; the checkpoint becomes visible
    // only under this lock, so two commits cannot both pass the cap.
    let _budget = budget_lock(&root)?;
    if let Err(e) = gc_locked(&root, &limits, Some((id, total_bytes))) {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    let checkpoints = dir.join("checkpoints");
    private_dir(&checkpoints)?;
    let target = checkpoints.join(generation.to_string());
    if target.exists() {
        // A checkpoint no manifest references is an interrupted publish (the counter says this
        // generation was never handed out). It is safe to replace.
        let _ = fs::remove_dir_all(&target);
    }
    fs::rename(&staging, &target).map_err(|e| {
        let _ = fs::remove_dir_all(&staging);
        format!("cannot publish parked checkpoint {}: {e}", target.display())
    })?;
    fsync_dir(&checkpoints)?;

    let bytes = serde_json::to_vec(&manifest)
        .map_err(|e| format!("cannot serialize parked manifest for '{id}': {e}"))?;
    if bytes.len() as u64 > MANIFEST_MAX_BYTES {
        let _ = fs::remove_dir_all(&target);
        return Err("SESSION_CAPACITY: parked manifest is too large".into());
    }
    if let Err(e) = write_atomic(&dir, GENERATION_FILE, generation.to_string().as_bytes()) {
        let _ = fs::remove_dir_all(&target);
        return Err(e);
    }
    if let Err(e) = write_atomic(&dir, MANIFEST_FILE, &bytes) {
        // No false success: without a durable manifest the commit is not visible, and a
        // half-published target is removed. A later commit supersedes any residue.
        let _ = fs::remove_dir_all(&target);
        return Err(e);
    }

    cleanup_other_checkpoints(&dir, generation);
    Ok(())
}

/// Fast routing predicate. The daemon verifies the entire payload under its
/// exclusive life lock before accepting a command.
pub fn is_parked(root: &Path, id: &str) -> Result<bool, String> {
    let dir = session_dir(root, id)?;
    let Some(manifest) = read_manifest_opt(&dir)? else {
        return Ok(false);
    };
    check_manifest(&dir, id, &manifest)?;
    Ok(manifest.state == STATE_PARKED)
}

/// A fallback is deliberately not a recovery image of this generation:
/// after the last restore, newer unsaved edits may have been made.
pub fn fallback(root: &Path, id: &str) -> Result<bool, String> {
    Ok(read_manifest_opt(&session_dir(root, id)?)?.is_some_and(|m| m.state == STATE_FALLBACK))
}

/// The large result and snapshot indexes live in the checksummed payload,
/// so they count against the storage budget, not the manifest size limit.
pub fn document(root: &Path, id: &str) -> Result<Option<(PathBuf, Value)>, String> {
    let Some((dir, _)) = parked(root, id)? else {
        return Ok(None);
    };
    let path = dir.join("state.json");
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("SESSION_RESTORE_FAILED: {e}"))?;
    let meta = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|e| format!("SESSION_RESTORE_FAILED: {e}"))?;
    Ok(Some((dir, meta)))
}

/// Read precomputed terminal job views without starting a Blender process.
pub fn job(root: &Path, id: &str, command: &str, args: &Value) -> Result<Value, String> {
    let (_, mut meta) = document(root, id)?.ok_or("NOT_FOUND: session is no longer parked")?;
    let rows = meta["job_history"]["views"]
        .as_array_mut()
        .ok_or("SESSION_RESTORE_FAILED: missing job views")?;
    if command == "job.list" {
        let mut jobs = Vec::new();
        let mut matched = 0;
        let limit = args["limit"].as_u64().unwrap_or(50);
        let wanted = |state: &Value| state == "all" || state == "any" || state.is_null();
        for row in rows.iter().rev() {
            if args["cmd"].is_string() && args["cmd"] != row["cmd"] {
                continue;
            }
            let filter = &args["state"];
            if !wanted(filter)
                && *filter != row["state"]
                && !filter
                    .as_array()
                    .is_some_and(|states| states.is_empty() || states.contains(&row["state"]))
            {
                continue;
            }
            matched += 1;
            if jobs.len() as u64 >= limit {
                continue;
            }
            let mut job = row.clone();
            if let Some(obj) = job.as_object_mut() {
                for key in ["params", "result", "error"] {
                    obj.remove(key);
                }
            }
            jobs.push(job)
        }
        return Ok(
            serde_json::json!({"jobs":jobs,"count":jobs.len(),"matched":matched,"total":rows.len(),"queued":0,"running":0,"backend":"ba-daemon"}),
        );
    }
    let Some(row) = rows.iter_mut().find(|row| row["job_id"] == args["job_id"]) else {
        return Err(format!(
            "NOT_FOUND: job not retained in session '{id}'. Use job_list."
        ));
    };
    if command == "job.wait" {
        row["timed_out"] = Value::Bool(false)
    }
    Ok(row.take())
}

/// The committed checkpoint directory and the metadata exactly as the parker returned it, or
/// `None` when `id` is absent, has no current checkpoint (already resumed into a fallback), or
/// was closed. Every file is re-hashed: a crash, truncation or tampering is reported as
/// `SESSION_RESTORE_FAILED` instead of handing back an unverified scene.
pub fn parked(root: &Path, id: &str) -> Result<Option<(PathBuf, Value)>, String> {
    let dir = session_dir(root, id)?;
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot inspect {}: {e}", dir.display())),
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(format!(
                "INVALID_STATE: {} is not a parked session directory",
                dir.display()
            ));
        }
        Ok(_) => {}
    }
    let root = root_path(root);
    let _lock = session_lock(&root, id)?;
    let Some(manifest) = read_manifest_opt(&dir)? else {
        return Ok(None);
    };
    check_manifest(&dir, id, &manifest)?;
    if manifest.state == STATE_FALLBACK {
        return Ok(None);
    }
    if manifest.state != STATE_PARKED {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' is in state '{}'",
            manifest.state
        ));
    }
    if let Some(claim) = restore_claim(&dir)? {
        return Err(if claim_alive(claim.pid) {
            format!(
                "SESSION_BUSY: '{id}' is being restored by process {}",
                claim.pid
            )
        } else {
            format!(
                "SESSION_RESTORE_FAILED: restore of '{id}' was interrupted (pid {} is gone); the checkpoint is retained, call restore_failed to retry it",
                claim.pid
            )
        });
    }
    let checkpoint = verify_checkpoint(&dir, id, &manifest)?;
    Ok(Some((checkpoint, manifest.metadata)))
}

/// Claim `id` for a restore before loading Blender state, so a second process cannot restore the
/// same checkpoint concurrently. The claim records this pid; if the process dies the next caller
/// fails closed until [`restore_failed`] abandons the claim (the checkpoint stays parked).
pub fn begin_restore(root: &Path, id: &str) -> Result<(), String> {
    let dir = session_dir(root, id)?;
    let root = root_path(root);
    let _lock = session_lock(&root, id)?;
    let Some(manifest) = read_manifest_opt(&dir)? else {
        return Err(format!("NOT_FOUND: session '{id}' is not parked"));
    };
    check_manifest(&dir, id, &manifest)?;
    if manifest.state != STATE_PARKED {
        return Err(format!(
            "INVALID_STATE: session '{id}' is not parked (state '{}')",
            manifest.state
        ));
    }
    if let Some(claim) = restore_claim(&dir)? {
        return Err(if claim_alive(claim.pid) {
            format!(
                "SESSION_BUSY: '{id}' is already being restored by process {}",
                claim.pid
            )
        } else {
            format!(
                "SESSION_RESTORE_FAILED: restore of '{id}' was interrupted (pid {} is gone); call restore_failed before retrying",
                claim.pid
            )
        });
    }
    verify_checkpoint(&dir, id, &manifest)?;
    let claim = RestoreClaim {
        pid: std::process::id(),
        generation: manifest.generation,
        started_at: now_secs(),
    };
    let bytes = serde_json::to_vec(&claim)
        .map_err(|e| format!("cannot serialize restore claim for '{id}': {e}"))?;
    write_atomic(&dir, RESTORE_CLAIM, &bytes)
}

/// Finish a successful restore: re-verify the checkpoint, then mark it a fallback rather than
/// the current scene and clear the claim. After this, [`parked`] returns `None`; the bytes stay
/// until a new commit supersedes them or [`close`] deletes them. Idempotent.
pub fn resumed(root: &Path, id: &str) -> Result<(), String> {
    let dir = session_dir(root, id)?;
    let root = root_path(root);
    let _lock = session_lock(&root, id)?;
    let Some(mut manifest) = read_manifest_opt(&dir)? else {
        return Err(format!("NOT_FOUND: session '{id}' is not parked"));
    };
    check_manifest(&dir, id, &manifest)?;
    if manifest.state == STATE_FALLBACK {
        remove_claim(&dir);
        return Ok(());
    }
    if manifest.state != STATE_PARKED {
        return Err(format!(
            "INVALID_STATE: session '{id}' is not parked (state '{}')",
            manifest.state
        ));
    }
    verify_checkpoint(&dir, id, &manifest)?;
    manifest.state = STATE_FALLBACK.to_string();
    manifest.updated_at = now_secs();
    let bytes = serde_json::to_vec(&manifest)
        .map_err(|e| format!("cannot serialize parked manifest for '{id}': {e}"))?;
    write_atomic(&dir, MANIFEST_FILE, &bytes)?;
    remove_claim(&dir);
    Ok(())
}

/// Abandon a restore attempt: clear the claim and leave the checkpoint parked and current, so
/// the next restore can retry it. Meant for a restore that failed before scene state was
/// published; a crash needs this before a retry (fail closed).
pub fn restore_failed(root: &Path, id: &str) -> Result<(), String> {
    let dir = session_dir(root, id)?;
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot inspect {}: {e}", dir.display())),
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(format!(
                "INVALID_STATE: {} is not a session directory",
                dir.display()
            ));
        }
        Ok(_) => {}
    }
    let root = root_path(root);
    let _lock = session_lock(&root, id)?;
    remove_claim(&dir);
    fsync_dir(&dir)?;
    Ok(())
}

/// Forget the committed checkpoint of `id` (the parked copy or a resumed fallback): delete the
/// payload, manifest and claim, keeping `.generation` so a later park gets a fresh generation.
/// User saves and external artifacts are untouched. Idempotent.
pub fn close(root: &Path, id: &str) -> Result<(), String> {
    let dir = session_dir(root, id)?;
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot inspect {}: {e}", dir.display())),
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(format!(
                "INVALID_STATE: {} is not a session directory",
                dir.display()
            ));
        }
        Ok(_) => {}
    }
    let root = root_path(root);
    let _lock = session_lock(&root, id)?;
    let owner = crate::probe(&crate::life_lock_path(&root, id));
    if owner.is_alive() && owner.pid() != Some(std::process::id()) {
        return Err(format!(
            "SESSION_BUSY: '{id}' is changing workers; retry close after the transition"
        ));
    }
    // The manifest goes first: once it is gone the checkpoint is not current, and any payload
    // left by a crash is an orphan that the next collection removes.
    if let Err(e) = fs::remove_file(dir.join(MANIFEST_FILE))
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(format!("cannot close parked session '{id}': {e}"));
    }
    remove_claim(&dir);
    cleanup_staging(&dir, None);
    if let Err(e) = fs::remove_dir_all(dir.join("checkpoints"))
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(format!("cannot remove parked payload for '{id}': {e}"));
    }
    fsync_dir(&dir)?;
    Ok(())
}

/// Session ids with a current parked checkpoint, sorted. Fallbacks, closed and interrupted
/// entries are not listed; bytes are not verified here (see [`parked`]).
pub fn list(root: &Path) -> Result<Vec<String>, String> {
    let mut ids: Vec<String> = scan_entries(root)?
        .into_iter()
        .filter(|e| e.manifest.state == STATE_PARKED)
        .map(|e| e.id)
        .collect();
    ids.sort();
    Ok(ids)
}

/// Disk use of parked storage against the configured budget.
pub fn usage(root: &Path, config: &BaConfig) -> Result<Usage, String> {
    let limits = limits(config);
    let entries = scan_entries(root)?;
    Ok(Usage {
        bytes: entries.iter().map(|e| e.manifest.total_bytes).sum(),
        max_bytes: limits.max_bytes,
        parked: entries
            .iter()
            .filter(|e| e.manifest.state == STATE_PARKED)
            .count(),
    })
}

/// Collect expired unprotected checkpoints and bring storage under `max_parked_bytes` (again
/// oldest unprotected first). Returns the ids whose committed checkpoint was removed. Runs
/// automatically on every commit; callers may also run it on a timer.
pub fn gc(root: &Path, config: &BaConfig) -> Result<Vec<String>, String> {
    let root = root_path(root);
    if !root.join("sessions").join("logical").is_dir() {
        return Ok(Vec::new());
    }
    let _budget = budget_lock(&root)?;
    gc_locked(&root, &limits(config), None)
}

// -- limits ------------------------------------------------------------------

/// Host policy from the config: `max_parked_bytes` 0 disables parking (a commit is rejected),
/// `parked_ttl_secs` 0 never expires (the byte budget still applies).
fn limits(config: &BaConfig) -> Limits {
    Limits {
        max_bytes: config.max_parked_bytes,
        ttl_secs: config.parked_ttl_secs,
    }
}

fn metadata_protected(metadata: &Value) -> bool {
    let flag = |name: &str| metadata.get(name).and_then(Value::as_bool) == Some(true);
    let pinned = metadata
        .get("pins")
        .map(|pins| match pins {
            Value::Array(items) => !items.is_empty(),
            Value::String(items) => !items.is_empty(),
            _ => false,
        })
        .unwrap_or(false);
    let unsaved_file = metadata
        .get("file")
        .map(|file| match file {
            Value::Null => true,
            Value::String(path) => path.is_empty(),
            _ => false,
        })
        .unwrap_or(false);
    let unsaved_state = matches!(
        metadata.get("state").and_then(Value::as_str),
        Some("unsaved" | "recovery_required")
    );
    flag("dirty") || flag("unsaved") || flag("pinned") || pinned || unsaved_file || unsaved_state
}

// -- storage layout ----------------------------------------------------------

fn root_path(root: &Path) -> PathBuf {
    std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf())
}

fn logical_root(root: &Path) -> PathBuf {
    root_path(root).join("sessions").join("logical")
}

fn session_dir(root: &Path, id: &str) -> Res<PathBuf> {
    validate_session_id(id).map_err(|e| e.to_string())?;
    Ok(logical_root(root).join(id))
}

fn ensure_layout(root: &Path) -> Res<PathBuf> {
    private_dir(&root.join("sessions"))?;
    let logical = root.join("sessions").join("logical");
    private_dir(&logical)?;
    Ok(logical)
}

fn private_dir(path: &Path) -> Res<()> {
    ensure_private_dir(path)
        .map_err(|e| format!("cannot create private directory {}: {e}", path.display()))?;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "INVALID_STATE: {} exists but is not a directory",
            path.display()
        ));
    }
    if meta.uid() != euid() {
        return Err(format!(
            "INVALID_STATE: {} is not owned by this user",
            path.display()
        ));
    }
    Ok(())
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

// -- locks -------------------------------------------------------------------

fn locks_dir(root: &Path) -> Res<PathBuf> {
    let dir = root.join("locks").join("parking");
    private_dir(&dir)?;
    Ok(dir)
}

fn session_lock(root: &Path, id: &str) -> Res<FileLock> {
    let path = locks_dir(root)?.join(format!("{id}.lock"));
    FileLock::acquire(&path)
        .map_err(|e| format!("cannot acquire parking lock {}: {e}", path.display()))
}

/// Commits take session then budget. Collection under the budget lock only tries
/// session locks without blocking, so no cycle exists.
fn budget_lock(root: &Path) -> Res<FileLock> {
    let path = locks_dir(root)?.join(".budget.lock");
    FileLock::acquire(&path)
        .map_err(|e| format!("cannot acquire parking budget lock {}: {e}", path.display()))
}

/// Non-blocking exclusive flock: `None` means another process (or commit) is working on the id,
/// which collection must leave alone.
fn try_session_lock(root: &Path, id: &str) -> Option<Held> {
    let path = locks_dir(root).ok()?.join(format!("{id}.lock"));
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    // SAFETY: flock on a valid fd we own.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Some(Held(file))
    } else {
        None
    }
}

struct Held(fs::File);

impl Drop for Held {
    fn drop(&mut self) {
        // SAFETY: flock on a valid fd we still own.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

// -- manifest and generation -------------------------------------------------

fn read_manifest_opt(dir: &Path) -> Res<Option<Manifest>> {
    let path = dir.join(MANIFEST_FILE);
    let Some(bytes) = read_bounded(&path)? else {
        return Ok(None);
    };
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "INVALID_STATE: parked manifest {} is corrupt: {e}",
            path.display()
        )
    })?;
    Ok(Some(manifest))
}

fn check_manifest(dir: &Path, id: &str, manifest: &Manifest) -> Res<()> {
    if manifest.format != MANIFEST_FORMAT {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' uses manifest format {} (supported: {MANIFEST_FORMAT})",
            manifest.format
        ));
    }
    if manifest.id != id {
        return Err(format!(
            "INVALID_STATE: parked manifest of '{id}' names '{}'",
            manifest.id
        ));
    }
    if manifest.checkpoint != format!("checkpoints/{}", manifest.generation) {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' has an unexpected checkpoint reference"
        ));
    }
    if manifest.state != STATE_PARKED && manifest.state != STATE_FALLBACK {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' is in state '{}'",
            manifest.state
        ));
    }
    if !dir.join(&manifest.checkpoint).starts_with(dir) {
        return Err(format!(
            "INVALID_STATE: parked session '{id}' checkpoint escapes its directory"
        ));
    }
    Ok(())
}

fn read_generation(dir: &Path) -> Res<u64> {
    let path = dir.join(GENERATION_FILE);
    let Some(bytes) = read_bounded(&path)? else {
        return Ok(0);
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| format!("INVALID_STATE: {} is not UTF-8: {e}", path.display()))?;
    text.trim()
        .parse::<u64>()
        .map_err(|e| format!("INVALID_STATE: {} is corrupt: {e}", path.display()))
}

fn read_bounded(path: &Path) -> Res<Option<Vec<u8>>> {
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "INVALID_STATE: {} is not a regular file",
            path.display()
        ));
    }
    if meta.uid() != euid() || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "INVALID_STATE: {} is not owner-private",
            path.display()
        ));
    }
    if meta.len() > MANIFEST_MAX_BYTES {
        return Err(format!(
            "INVALID_STATE: {} is larger than the metadata limit",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    Read::by_ref(&mut file)
        .take(MANIFEST_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if bytes.len() as u64 > MANIFEST_MAX_BYTES {
        return Err(format!(
            "INVALID_STATE: {} grew past the metadata limit while reading",
            path.display()
        ));
    }
    Ok(Some(bytes))
}

fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Res<()> {
    let tmp = dir.join(format!(".tmp-{}-{}-{name}", std::process::id(), nonce()));
    let result = (|| -> Res<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, dir.join(name))
            .map_err(|e| format!("cannot publish {}: {e}", dir.join(name).display()))?;
        fsync_dir(dir)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn fsync_dir(dir: &Path) -> Res<()> {
    let file = fs::File::open(dir).map_err(|e| format!("cannot open {}: {e}", dir.display()))?;
    file.sync_all()
        .map_err(|e| format!("cannot fsync {}: {e}", dir.display()))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn nonce() -> u64 {
    NONCE.fetch_add(1, Ordering::Relaxed)
}

// -- checkpoint payload ------------------------------------------------------

fn scan_tree(dir: &Path, fix: bool) -> Res<Vec<FileEntry>> {
    let mut files = Vec::new();
    walk_tree(dir, "", 0, fix, &mut files)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn walk_tree(
    dir: &Path,
    prefix: &str,
    depth: usize,
    fix: bool,
    out: &mut Vec<FileEntry>,
) -> Res<()> {
    if depth > MAX_REL_DEPTH {
        return Err(format!(
            "INVALID_STATE: checkpoint {} nests deeper than {MAX_REL_DEPTH} directories",
            dir.display()
        ));
    }
    let mut entries = fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .collect::<io::Result<Vec<_>>>()
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry
            .file_name()
            .to_str()
            .ok_or_else(|| {
                format!(
                    "INVALID_STATE: checkpoint {} has a non-UTF-8 file name",
                    dir.display()
                )
            })?
            .to_string();
        check_component(&name)?;
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
        let kind = meta.file_type();
        if kind.is_symlink() {
            return Err(format!(
                "INVALID_STATE: checkpoint {} contains the symlink {rel}",
                dir.display()
            ));
        } else if kind.is_dir() {
            if fix {
                set_mode(&path, 0o700)?;
            }
            walk_tree(&path, &rel, depth + 1, fix, out)?;
        } else if kind.is_file() {
            if meta.uid() != euid() {
                return Err(format!(
                    "INVALID_STATE: checkpoint file {} is not owned by this user",
                    path.display()
                ));
            }
            if fix {
                set_mode(&path, 0o600)?;
            }
            let (size, checksum) = hash_file(&path, fix)?;
            out.push(FileEntry {
                path: rel,
                size,
                checksum,
            });
            if out.len() > MAX_CHECKPOINT_FILES {
                return Err(format!(
                    "INVALID_STATE: checkpoint has more than {MAX_CHECKPOINT_FILES} files"
                ));
            }
        } else {
            return Err(format!(
                "INVALID_STATE: checkpoint {} contains the special file {rel}",
                dir.display()
            ));
        }
    }
    Ok(())
}

fn check_component(name: &str) -> Res<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(format!(
            "INVALID_STATE: checkpoint has an unsafe file name {name:?}"
        ));
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Res<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("cannot make {} owner-private: {e}", path.display()))
}

fn hash_file(path: &Path, sync: bool) -> Res<(u64, String)> {
    let mut options = fs::OpenOptions::new();
    options.read(true).custom_flags(libc::O_NOFOLLOW);
    if sync {
        options.write(true);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut size: u64 = 0;
    let mut buffer = [0u8; IO_CHUNK];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        for byte in &buffer[..read] {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        size += read as u64;
    }
    if sync {
        file.sync_all()
            .map_err(|e| format!("cannot fsync {}: {e}", path.display()))?;
    }
    Ok((size, format!("{hash:016x}")))
}

fn verify_checkpoint(dir: &Path, id: &str, manifest: &Manifest) -> Res<PathBuf> {
    let checkpoint = dir.join(format!("checkpoints/{}", manifest.generation));
    let meta = fs::symlink_metadata(&checkpoint).map_err(|e| {
        integrity(
            id,
            format!("checkpoint {} is unavailable: {e}", checkpoint.display()),
        )
    })?;
    if !meta.file_type().is_dir() {
        return Err(integrity(
            id,
            format!("checkpoint {} is not a directory", checkpoint.display()),
        ));
    }
    let files = scan_tree(&checkpoint, false).map_err(|e| {
        integrity(
            id,
            format!("checkpoint {} cannot be read: {e}", checkpoint.display()),
        )
    })?;
    if files.len() != manifest.files.len() {
        return Err(integrity(
            id,
            format!(
                "checkpoint has {} files, manifest lists {}",
                files.len(),
                manifest.files.len()
            ),
        ));
    }
    let mut total = 0u64;
    for (got, want) in files.iter().zip(manifest.files.iter()) {
        total = total.saturating_add(got.size);
        if got.path != want.path || got.size != want.size || got.checksum != want.checksum {
            return Err(integrity(
                id,
                format!(
                    "checkpoint file '{}' does not match its manifest",
                    want.path
                ),
            ));
        }
    }
    if total != manifest.total_bytes {
        return Err(integrity(
            id,
            format!(
                "checkpoint holds {total} bytes, manifest records {}",
                manifest.total_bytes
            ),
        ));
    }
    Ok(checkpoint)
}

fn integrity(id: &str, detail: impl std::fmt::Display) -> String {
    format!("SESSION_RESTORE_FAILED: parked session '{id}' failed integrity check: {detail}")
}

// -- restore claim -----------------------------------------------------------

fn claim_path(dir: &Path) -> PathBuf {
    dir.join(RESTORE_CLAIM)
}

fn restore_claim(dir: &Path) -> Res<Option<RestoreClaim>> {
    let path = claim_path(dir);
    let Some(bytes) = read_bounded(&path)? else {
        return Ok(None);
    };
    let claim: RestoreClaim = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "SESSION_RESTORE_FAILED: restore claim {} is corrupt: {e}",
            path.display()
        )
    })?;
    Ok(Some(claim))
}

fn claim_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only performs the existence and permission check.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn remove_claim(dir: &Path) {
    let _ = fs::remove_file(claim_path(dir));
}

// -- collection --------------------------------------------------------------

fn scan_entries(root: &Path) -> Res<Vec<Entry>> {
    let logical = logical_root(root);
    let entries = match fs::read_dir(&logical) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot scan {}: {e}", logical.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot scan {}: {e}", logical.display()))?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if validate_session_id(id).is_err() {
            continue;
        }
        let dir = entry.path();
        let meta = match fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        // An unreadable/corrupt manifest is skipped, never collected: its protection and
        // contents are unknown.
        if let Ok(Some(manifest)) = read_manifest_opt(&dir)
            && manifest.id == id
            && manifest.format == MANIFEST_FORMAT
        {
            out.push(Entry {
                id: id.to_string(),
                manifest,
            });
        }
    }
    Ok(out)
}

fn gc_locked(root: &Path, limits: &Limits, incoming: Option<(&str, u64)>) -> Res<Vec<String>> {
    cleanup_orphans(root)?;
    let now = now_secs();
    let mut evicted = Vec::new();

    if limits.ttl_secs > 0 {
        let expired: Vec<Entry> = scan_entries(root)?
            .into_iter()
            .filter(|entry| {
                entry.manifest.state == STATE_PARKED
                    && !entry.manifest.protected
                    && incoming.map(|(id, _)| id) != Some(entry.id.as_str())
                    && now >= entry.manifest.updated_at.saturating_add(limits.ttl_secs)
            })
            .collect();
        for entry in expired {
            if evict(root, &entry) {
                evicted.push(entry.id);
            }
        }
    }

    if limits.max_bytes > 0 {
        let incoming_id = incoming.map(|(id, _)| id);
        let need = incoming.map(|(_, bytes)| bytes).unwrap_or(0);
        let entries = scan_entries(root)?;
        let mut used: u64 = entries
            .iter()
            .filter(|entry| Some(entry.id.as_str()) != incoming_id)
            .map(|entry| entry.manifest.total_bytes)
            .sum();
        if used.saturating_add(need) > limits.max_bytes {
            let mut candidates: Vec<Entry> = entries
                .iter()
                .filter(|entry| {
                    entry.manifest.state == STATE_PARKED
                        && !entry.manifest.protected
                        && Some(entry.id.as_str()) != incoming_id
                })
                .cloned()
                .collect();
            candidates.sort_by(|a, b| {
                a.manifest
                    .updated_at
                    .cmp(&b.manifest.updated_at)
                    .then_with(|| a.id.cmp(&b.id))
            });
            for candidate in candidates {
                if used.saturating_add(need) <= limits.max_bytes {
                    break;
                }
                if evict(root, &candidate) {
                    used = used.saturating_sub(candidate.manifest.total_bytes);
                    evicted.push(candidate.id);
                }
            }
            if used.saturating_add(need) > limits.max_bytes {
                return Err(format!(
                    "SESSION_CAPACITY: parking budget of {} bytes is full ({} used, {} needed); no unprotected parked session can be collected",
                    limits.max_bytes, used, need
                ));
            }
        }
    }
    Ok(evicted)
}

/// Remove only what a commit could not have reached yet: no manifest means nothing was
/// published, and holding the id's lock means no commit is staging right now. Corrupt
/// manifests are left alone (unknown protection).
fn cleanup_orphans(root: &Path) -> Res<()> {
    let logical = logical_root(root);
    let entries = match fs::read_dir(&logical) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot scan {}: {e}", logical.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot scan {}: {e}", logical.display()))?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if validate_session_id(id).is_err() {
            continue;
        }
        let dir = entry.path();
        if !fs::symlink_metadata(&dir)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        if claim_path(&dir).exists() {
            continue;
        }
        let Some(_lock) = try_session_lock(root, id) else {
            continue;
        };
        if claim_path(&dir).exists() {
            continue;
        }
        cleanup_staging(&dir, None);
        if !dir.join(MANIFEST_FILE).exists() {
            // Unpublished payload (crash between rename and manifest publish), or leftovers
            // from a close. Safe: no manifest references it.
            let _ = fs::remove_dir_all(dir.join("checkpoints"));
            let _ = fsync_dir(&dir);
        }
    }
    Ok(())
}

fn evict(root: &Path, entry: &Entry) -> bool {
    let Ok(dir) = session_dir(root, &entry.id) else {
        return false;
    };
    let Some(_lock) = try_session_lock(root, &entry.id) else {
        return false;
    };
    // Re-read under the lock: another process may have committed or resumed meanwhile.
    let Ok(Some(manifest)) = read_manifest_opt(&dir) else {
        return false;
    };
    if crate::probe(&crate::life_lock_path(root, &entry.id)).is_alive()
        || manifest.generation != entry.manifest.generation
        || manifest.state != STATE_PARKED
        || manifest.protected
        || claim_path(&dir).exists()
    {
        return false;
    }
    // Manifest first: once it is gone the payload is no longer current; a crash then leaves
    // an orphan that cleanup_orphans removes.
    if fs::remove_file(dir.join(MANIFEST_FILE)).is_err() {
        return false;
    }
    if fs::remove_dir_all(dir.join("checkpoints")).is_err() {
        return false;
    }
    let _ = crate::receipt::close(root, &entry.id);
    cleanup_staging(&dir, None);
    let _ = fsync_dir(&dir);
    true
}

fn cleanup_staging(dir: &Path, keep: Option<&Path>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_staging = name.starts_with(".staging-");
        let is_temp = name.starts_with(".tmp-");
        if !is_staging && !is_temp {
            continue;
        }
        let path = entry.path();
        if keep == Some(path.as_path()) {
            continue;
        }
        if is_staging {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

fn cleanup_other_checkpoints(dir: &Path, keep_generation: u64) {
    let Ok(entries) = fs::read_dir(dir.join("checkpoints")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str() == Some(keep_generation.to_string().as_str()) {
            continue;
        }
        let path = entry.path();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if is_dir {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::thread;

    fn temp_root() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ba-parking-{}-{}", std::process::id(), nonce()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn limits(max_bytes: u64, ttl_secs: u64) -> Limits {
        Limits {
            max_bytes,
            ttl_secs,
        }
    }

    fn scene(dir: &Path, bytes: &[u8]) -> Result<Value, String> {
        fs::write(dir.join("scene.blend"), bytes).unwrap();
        Ok(
            json!({"file": "/tmp/shot.blend", "dirty": false, "jobs": [{"id": "j1", "state": "completed"}]}),
        )
    }

    fn commit_scene(root: &Path, id: &str, limits: Limits, protected: bool, bytes: &[u8]) {
        commit_with(root, id, limits, protected, |dir| scene(dir, bytes)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn session(root: &Path, id: &str) -> PathBuf {
        root.join("sessions/logical").join(id)
    }

    fn age_manifest(root: &Path, id: &str, age_secs: u64) {
        let path = session(root, id).join("manifest.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["updated_at"] = json!(now_secs().saturating_sub(age_secs));
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn manifest(root: &Path, id: &str) -> Value {
        let path = session(root, id).join("manifest.json");
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap()
    }

    #[test]
    fn commit_round_trips_payload_and_metadata() {
        let root = temp_root();
        commit(&root, "shot04", &BaConfig::default(), false, |dir| {
            fs::write(dir.join("scene.blend"), b"scene").unwrap();
            fs::write(dir.join("sidecar.bin"), b"px").unwrap();
            Ok(json!({
                "file": "",
                "pins": ["dirty-pixels"],
                "jobs": [{"id": "j9", "state": "completed", "result": {"path": "/tmp/o.png"}}]
            }))
        })
        .unwrap();

        let (checkpoint, metadata) = parked(&root, "shot04").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/1"), "{checkpoint:?}");
        assert_eq!(metadata["jobs"][0]["id"], "j9");
        assert_eq!(metadata["jobs"][0]["result"]["path"], "/tmp/o.png");
        assert_eq!(fs::read(checkpoint.join("scene.blend")).unwrap(), b"scene");
        assert_eq!(fs::read(checkpoint.join("sidecar.bin")).unwrap(), b"px");
        assert_eq!(list(&root).unwrap(), vec!["shot04".to_string()]);

        let dir = session(&root, "shot04");
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("manifest.json")), 0o600);
        assert_eq!(mode(&checkpoint.join("scene.blend")), 0o600);
        assert!(manifest(&root, "shot04")["protected"].as_bool().unwrap());
        assert_eq!(usage(&root, &BaConfig::default()).unwrap().bytes, 7);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn commit_replaces_generation_and_drops_old_payload() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"one");
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"two");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/2"), "{checkpoint:?}");
        assert!(!session(&root, "a").join("checkpoints/1").exists());
        assert_eq!(fs::read(checkpoint.join("scene.blend")).unwrap(), b"two");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resumed_keeps_fallback_but_is_not_current() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"one");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        resumed(&root, "a").unwrap();
        assert!(parked(&root, "a").unwrap().is_none());
        assert!(list(&root).unwrap().is_empty());
        assert!(checkpoint.join("scene.blend").exists());
        assert_eq!(manifest(&root, "a")["state"], "fallback");

        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"two");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/2"), "{checkpoint:?}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn close_forgets_checkpoint_and_generation_advances() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"one");
        close(&root, "a").unwrap();
        assert!(parked(&root, "a").unwrap().is_none());
        assert!(list(&root).unwrap().is_empty());
        assert!(!session(&root, "a").join("manifest.json").exists());
        assert!(!session(&root, "a").join("checkpoints").exists());

        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"two");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/2"), "{checkpoint:?}");
        close(&root, "a").unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn budget_collects_oldest_unprotected_first() {
        let root = temp_root();
        commit_scene(&root, "old", limits(7, 0), false, b"aaaa");
        commit_scene(&root, "new", limits(7, 0), false, b"bbbb");
        assert!(parked(&root, "old").unwrap().is_none());
        assert!(parked(&root, "new").unwrap().is_some());
        assert_eq!(list(&root).unwrap(), vec!["new".to_string()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn zero_budget_disables_parking() {
        let root = temp_root();
        let err = commit_with(&root, "a", limits(0, 0), false, |dir| scene(dir, b"x")).unwrap_err();
        assert!(err.contains("disabled"), "{err}");
        assert!(parked(&root, "a").unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn protected_commit_is_never_collected() {
        let root = temp_root();
        commit_scene(&root, "dirty", limits(7, 0), true, b"aaaa");
        let err =
            commit_with(&root, "new", limits(7, 0), false, |dir| scene(dir, b"bbbb")).unwrap_err();
        assert!(err.contains("SESSION_CAPACITY"), "{err}");
        assert!(parked(&root, "dirty").unwrap().is_some());
        assert_eq!(list(&root).unwrap(), vec!["dirty".to_string()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn metadata_dirty_forces_protection() {
        let root = temp_root();
        commit_with(&root, "a", limits(u64::MAX, 0), false, |dir| {
            fs::write(dir.join("scene.blend"), b"x").unwrap();
            Ok(json!({"file": "/tmp/a.blend", "dirty": true}))
        })
        .unwrap();
        assert!(manifest(&root, "a")["protected"].as_bool().unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ttl_collects_expired_unprotected_only() {
        let root = temp_root();
        commit_scene(&root, "expired", limits(u64::MAX, 10), false, b"aaaa");
        age_manifest(&root, "expired", 100);
        commit_scene(&root, "keep", limits(u64::MAX, 10), true, b"bbbb");
        age_manifest(&root, "keep", 100);
        commit_scene(&root, "fresh", limits(u64::MAX, 10), false, b"cccc");
        assert!(parked(&root, "expired").unwrap().is_none());
        assert!(parked(&root, "keep").unwrap().is_some());
        assert!(parked(&root, "fresh").unwrap().is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_checkpoint_fails_closed() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"abcd");
        let (checkpoint, _) = parked(&root, "a").unwrap().unwrap();
        fs::write(checkpoint.join("scene.blend"), b"abce").unwrap();
        let err = parked(&root, "a").unwrap_err();
        assert!(err.contains("SESSION_RESTORE_FAILED"), "{err}");
        assert_eq!(list(&root).unwrap(), vec!["a".to_string()]);
        close(&root, "a").unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_checkpoint_fails_closed() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"abcd");
        fs::remove_dir_all(session(&root, "a").join("checkpoints")).unwrap();
        let err = parked(&root, "a").unwrap_err();
        assert!(err.contains("SESSION_RESTORE_FAILED"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_restore_requires_explicit_abandon() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"abcd");
        begin_restore(&root, "a").unwrap();
        let err = parked(&root, "a").unwrap_err();
        assert!(err.contains("SESSION_BUSY"), "{err}");

        let claim = json!({"pid": i32::MAX, "generation": 1, "started_at": 0});
        fs::write(
            session(&root, "a").join("restore.json"),
            serde_json::to_vec(&claim).unwrap(),
        )
        .unwrap();
        let err = parked(&root, "a").unwrap_err();
        assert!(err.contains("interrupted"), "{err}");

        restore_failed(&root, "a").unwrap();
        assert!(parked(&root, "a").unwrap().is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restore_claim_is_single_flight_and_resumed_finishes_it() {
        let root = temp_root();
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"abcd");
        begin_restore(&root, "a").unwrap();
        let err = begin_restore(&root, "a").unwrap_err();
        assert!(err.contains("SESSION_BUSY"), "{err}");
        resumed(&root, "a").unwrap();
        assert!(!session(&root, "a").join("restore.json").exists());
        assert!(parked(&root, "a").unwrap().is_none());
        assert!(list(&root).unwrap().is_empty());
        resumed(&root, "a").unwrap();
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn empty_and_symlinked_payloads_are_rejected() {
        let root = temp_root();
        let err = commit_with(&root, "empty", limits(u64::MAX, 0), false, |_dir| {
            Ok(json!({}))
        })
        .unwrap_err();
        assert!(err.contains("no checkpoint files"), "{err}");
        assert!(parked(&root, "empty").unwrap().is_none());

        let err = commit_with(&root, "linked", limits(u64::MAX, 0), false, |dir| {
            std::os::unix::fs::symlink("/etc/hostname", dir.join("scene.blend")).unwrap();
            Ok(json!({"file": "/tmp/x.blend"}))
        })
        .unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(parked(&root, "linked").unwrap().is_none());
        let leftovers = fs::read_dir(session(&root, "linked"))
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .map(|name| name.starts_with(".staging-"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(leftovers, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_commits_get_distinct_generations() {
        let root = temp_root();
        let mut workers = Vec::new();
        for _ in 0..6 {
            let root = root.clone();
            workers.push(thread::spawn(move || {
                commit_with(&root, "race", limits(u64::MAX, 0), false, |dir| {
                    fs::write(dir.join("scene.blend"), vec![b'x'; 32]).unwrap();
                    Ok(json!({"file": "/tmp/race.blend", "dirty": false}))
                })
            }));
        }
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
        let (checkpoint, _) = parked(&root, "race").unwrap().unwrap();
        assert!(checkpoint.ends_with("checkpoints/6"), "{checkpoint:?}");
        assert_eq!(manifest(&root, "race")["generation"], 6);
        assert_eq!(
            fs::read_dir(session(&root, "race").join("checkpoints"))
                .unwrap()
                .count(),
            1
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn list_is_sorted() {
        let root = temp_root();
        commit_scene(&root, "b", limits(u64::MAX, 0), false, b"b");
        commit_scene(&root, "a", limits(u64::MAX, 0), false, b"a");
        assert_eq!(list(&root).unwrap(), vec!["a".to_string(), "b".to_string()]);
        fs::remove_dir_all(root).unwrap();
    }
}
