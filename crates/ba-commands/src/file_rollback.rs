//! Rollback of the files Baku itself writes, as a failed atomic script.run and snapshot.restore roll
//! back the scene.
//!
//! Tracked writes: image.save (also the way a bake reaches disk: Blender 5.3's object.bake writes
//! into image buffers only, even with save_mode 'EXTERNAL', object_bake_api.cc bake_init_api_data)
//! and script.run's fs.write. Rendered images, asset.export, session.save, bake.physics caches and
//! the config file are outputs that persist; files changed by anything other than Baku are not
//! tracked.
//!
//! A restore point is a snapshot or a running atomic script.run: the journal's next sequence number
//! when it was made. A tracked write keeps the file's previous state (its bytes, or that it was
//! absent) only when no write to that path was journaled since the latest restore point: that entry
//! already holds the path's state there. So without a restore point, or in a run that writes no
//! file, nothing here does any work and the store's directory is never made. A path's state at a
//! restore point is what the first journaled write after it replaced; a restore is journaled like
//! any write, so later restore points stay restorable.
//!
//! Each kept state is stored once by its BLAKE3 hash in `scratch_dir/file-preimages`, copied with
//! std::fs::copy (a clone where the filesystem has one: clonefile on APFS, copy_file_range on
//! Linux, which reflinks on Btrfs and XFS; a streamed copy elsewhere, Windows included) and hashed
//! in a stream: no file is read into memory whole.
//!
//! A restore writes back only a file that still holds what Baku last wrote there (same size and
//! hash): anything else was changed outside this session (by hand, another program, another
//! session) and is left as it is and reported.

use ba_protocol::{CommandError, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The store's directory in the session's scratch dir.
pub const STORE_DIR: &str = "file-preimages";

/// What a path held before a write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Before {
    /// No file: the write created it, in these directories it made (outermost first).
    Absent { dirs: Vec<PathBuf> },
    /// A file of these bytes, stored under their hash.
    Blob { hash: String, size: u64 },
}

/// A file's content as Baku left it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stamp {
    Absent,
    File {
        size: u64,
        mtime_ns: u128,
        hash: String,
    },
}

impl Stamp {
    /// The same content: size and hash (the time a tool may keep or change).
    fn same(&self, other: &Stamp) -> bool {
        match (self, other) {
            (Stamp::Absent, Stamp::Absent) => true,
            (
                Stamp::File {
                    size: a, hash: x, ..
                },
                Stamp::File {
                    size: b, hash: y, ..
                },
            ) => a == b && x == y,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Event {
    seq: u64,
    path: PathBuf,
    before: Before,
}

/// A write whose previous state could not be kept (over the cap, or an I/O error) while no
/// atomic run needed it: a restore to an earlier point says it cannot restore the path.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Unkept {
    seq: u64,
    path: PathBuf,
    reason: String,
}

/// What a restore did, for the reply.
#[derive(Debug, Default)]
pub struct Restored {
    pub restored: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    /// Changed outside this session since Baku wrote it: left as it is.
    pub changed_outside: Vec<PathBuf>,
    /// Paths it could not restore, and why.
    pub not_restored: Vec<(PathBuf, String)>,
}

impl Restored {
    pub fn is_empty(&self) -> bool {
        self.restored.is_empty()
            && self.removed.is_empty()
            && self.changed_outside.is_empty()
            && self.not_restored.is_empty()
    }

    /// The files whose content changed on disk (images showing them must reload).
    pub fn changed_paths(&self) -> Vec<PathBuf> {
        self.restored.iter().chain(&self.removed).cloned().collect()
    }

    /// The reply's `files` value: only the lists that have entries.
    pub fn to_json(&self) -> Value {
        let list = |paths: &[PathBuf]| -> Value {
            json!(
                paths
                    .iter()
                    .map(|p| p.to_string_lossy())
                    .collect::<Vec<_>>()
            )
        };
        let mut out = serde_json::Map::new();
        if !self.restored.is_empty() {
            out.insert("restored".into(), list(&self.restored));
        }
        if !self.removed.is_empty() {
            out.insert("removed".into(), list(&self.removed));
        }
        if !self.changed_outside.is_empty() {
            out.insert("changed_outside".into(), list(&self.changed_outside));
        }
        if !self.not_restored.is_empty() {
            out.insert(
                "not_restored".into(),
                json!(
                    self.not_restored
                        .iter()
                        .map(|(p, why)| json!({"path": p.to_string_lossy(), "reason": why}))
                        .collect::<Vec<_>>()
                ),
            );
        }
        Value::Object(out)
    }
}

/// The session's journal of tracked writes and the store of the states they replaced.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct FileJournal {
    next_seq: u64,
    events: Vec<Event>,
    /// What Baku last wrote at each journaled path.
    written: BTreeMap<PathBuf, Stamp>,
    unkept: Vec<Unkept>,
    /// Bytes of the stored blobs.
    stored_bytes: u64,
}

fn io(context: &str, path: &Path, e: std::io::Error) -> String {
    format!("{context} {}: {e}", path.display())
}

/// BLAKE3 of a file, read in a stream.
fn hash_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| io("open", path, e))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(|e| io("read", path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// What is at `path` now.
pub fn stamp(path: &Path) -> Result<Stamp, String> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Stamp::Absent),
        Err(e) => Err(io("stat", path, e)),
        Ok(meta) => Ok(Stamp::File {
            size: meta.len(),
            mtime_ns: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
            hash: hash_file(path)?,
        }),
    }
}

/// The directories `create_dir_all(dir)` would make, outermost first.
fn missing_dirs(dir: Option<&Path>) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut at = dir;
    while let Some(d) = at {
        if d.as_os_str().is_empty() || d.exists() {
            break;
        }
        missing.push(d.to_path_buf());
        at = d.parent();
    }
    missing.reverse();
    missing
}

/// A free temporary name beside `path`.
fn temp_beside(path: &Path, what: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    path.with_file_name(format!(
        ".{name}.{what}-{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

impl FileJournal {
    /// The sequence number a restore point made now records.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Whether anything was journaled at or after `point`.
    pub fn touched_since(&self, point: u64) -> bool {
        self.next_seq > point
    }

    /// Before Baku writes `path`: keep what it holds when the latest restore point needs it.
    /// Returns whether the write is tracked (then call [`Self::after_write`]). `atomic`: an atomic
    /// run is a restore point, and a state it cannot keep refuses the write (Err) before anything is
    /// touched; otherwise the write goes ahead and a restore reports the path.
    pub fn before_write(
        &mut self,
        store: &Path,
        path: &Path,
        latest_point: Option<u64>,
        atomic: bool,
        cap: u64,
    ) -> Result<bool, CommandError> {
        let Some(point) = latest_point else {
            return Ok(false);
        };
        let covered = self.events.iter().any(|e| e.seq >= point && e.path == path)
            || self.unkept.iter().any(|u| u.seq >= point && u.path == path);
        if covered {
            return Ok(true);
        }
        let seq = self.next_seq;
        match self.keep(store, path, cap) {
            Ok(before) => {
                self.events.push(Event {
                    seq,
                    path: path.to_path_buf(),
                    before,
                });
            }
            Err(reason) if atomic => {
                return Err(CommandError::new(
                    ErrorCode::InvalidState,
                    format!(
                        "Did not write '{}': the atomic run could not keep its current bytes to put back if the run fails ({reason})",
                        path.display()
                    ),
                )
                .with_hint(format!(
                    "Free space in {}, raise config file_rollback_max_bytes, or pass script.run atomic: false to write without that guarantee.",
                    store.display()
                ))
                .with_details(json!({"path": path.to_string_lossy(), "reason": reason})));
            }
            Err(reason) => self.unkept.push(Unkept {
                seq,
                path: path.to_path_buf(),
                reason,
            }),
        }
        self.next_seq += 1;
        Ok(true)
    }

    /// After a tracked write (or a failed attempt): what is there now is Baku's.
    pub fn after_write(&mut self, path: &Path) {
        match stamp(path) {
            Ok(stamp) => {
                self.written.insert(path.to_path_buf(), stamp);
            }
            // Unknown content: a restore will not take it for Baku's.
            Err(_) => {
                self.written.remove(path);
            }
        }
    }

    /// The path's current state, stored.
    fn keep(&mut self, store: &Path, path: &Path, cap: u64) -> Result<Before, String> {
        let size = match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Before::Absent {
                    dirs: missing_dirs(path.parent()),
                });
            }
            Err(e) => return Err(io("stat", path, e)),
            Ok(meta) if !meta.is_file() => return Err(format!("{} is not a file", path.display())),
            Ok(meta) => meta.len(),
        };
        if self.stored_bytes.saturating_add(size) > cap {
            return Err(format!(
                "{size} bytes would take the session's kept files past config file_rollback_max_bytes ({cap}); {} are kept",
                self.stored_bytes
            ));
        }
        std::fs::create_dir_all(store).map_err(|e| io("create", store, e))?;
        let tmp = temp_beside(&store.join("blob"), "keep");
        let copied = std::fs::copy(path, &tmp)
            .map_err(|e| io("copy", path, e))
            .and_then(|_| hash_file(&tmp));
        let hash = match copied {
            Ok(hash) => hash,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let blob = store.join(&hash);
        if blob.is_file() {
            let _ = std::fs::remove_file(&tmp);
        } else {
            ba_protocol::platform::replace_file(&tmp, &blob).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                io("store", &blob, e)
            })?;
            self.stored_bytes += size;
        }
        Ok(Before::Blob { hash, size })
    }

    /// Put every path journaled at or after `point` back as it was at `point`, journaling the
    /// restore itself against `latest_point` (so later restore points can still be restored).
    pub fn restore_to(
        &mut self,
        store: &Path,
        point: u64,
        latest_point: Option<u64>,
        cap: u64,
    ) -> Restored {
        let mut report = Restored::default();
        // Each path once, by its first entry at or after the point.
        let mut firsts: Vec<(u64, PathBuf, Result<Before, String>)> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut entries: Vec<(u64, PathBuf, Result<Before, String>)> = self
            .events
            .iter()
            .filter(|e| e.seq >= point)
            .map(|e| (e.seq, e.path.clone(), Ok(e.before.clone())))
            .chain(
                self.unkept
                    .iter()
                    .filter(|u| u.seq >= point)
                    .map(|u| (u.seq, u.path.clone(), Err(u.reason.clone()))),
            )
            .collect();
        entries.sort_by_key(|(seq, _, _)| *seq);
        for entry in entries {
            if seen.insert(entry.1.clone()) {
                firsts.push(entry);
            }
        }
        for (_, path, before) in firsts {
            let before = match before {
                Ok(before) => before,
                Err(reason) => {
                    report
                        .not_restored
                        .push((path, format!("its previous bytes were not kept: {reason}")));
                    continue;
                }
            };
            let now = stamp(&path);
            let ours =
                matches!((&now, self.written.get(&path)), (Ok(now), Some(last)) if now.same(last));
            if !ours {
                report.changed_outside.push(path);
                continue;
            }
            let wanted = match &before {
                Before::Absent { .. } => Stamp::Absent,
                Before::Blob { hash, size } => Stamp::File {
                    size: *size,
                    mtime_ns: 0,
                    hash: hash.clone(),
                },
            };
            if now.as_ref().is_ok_and(|n| n.same(&wanted)) {
                continue;
            }
            // The restore is a write of Baku's: later restore points may need what is there now.
            let _ = self.before_write(store, &path, latest_point, false, cap);
            let result = match &before {
                Before::Absent { dirs } => std::fs::remove_file(&path)
                    .map_err(|e| io("remove", &path, e))
                    .map(|()| {
                        for dir in dirs.iter().rev() {
                            // Only empty ones: something else may have been put there.
                            let _ = std::fs::remove_dir(dir);
                        }
                    }),
                Before::Blob { hash, .. } => {
                    let tmp = temp_beside(&path, "restore");
                    let put = path
                        .parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .and_then(|()| std::fs::copy(store.join(hash), &tmp).map(drop))
                        .and_then(|()| ba_protocol::platform::replace_file(&tmp, &path));
                    if put.is_err() {
                        let _ = std::fs::remove_file(&tmp);
                    }
                    put.map_err(|e| io("restore", &path, e))
                }
            };
            self.after_write(&path);
            match (result, before) {
                (Ok(()), Before::Absent { .. }) => report.removed.push(path),
                (Ok(()), Before::Blob { .. }) => report.restored.push(path),
                (Err(e), _) => report.not_restored.push((path, e)),
            }
        }
        report
    }

    /// Drop what no restore point at or before `oldest_point` can need: every entry before it,
    /// and the blobs no entry still names; with no restore point, everything and the store.
    pub fn forget_before(&mut self, store: &Path, oldest_point: Option<u64>) {
        let Some(point) = oldest_point else {
            if !self.events.is_empty() || !self.unkept.is_empty() || self.stored_bytes > 0 {
                let _ = std::fs::remove_dir_all(store);
            }
            let next_seq = self.next_seq;
            *self = FileJournal {
                next_seq,
                ..FileJournal::default()
            };
            return;
        };
        let before = self.events.len() + self.unkept.len();
        self.events.retain(|e| e.seq >= point);
        self.unkept.retain(|u| u.seq >= point);
        if self.events.len() + self.unkept.len() == before {
            return;
        }
        let paths: BTreeSet<&PathBuf> = self
            .events
            .iter()
            .map(|e| &e.path)
            .chain(self.unkept.iter().map(|u| &u.path))
            .collect();
        self.written.retain(|path, _| paths.contains(path));
        let named: BTreeSet<&str> = self
            .events
            .iter()
            .filter_map(|e| match &e.before {
                Before::Blob { hash, .. } => Some(hash.as_str()),
                Before::Absent { .. } => None,
            })
            .collect();
        let Ok(entries) = std::fs::read_dir(store) else {
            return;
        };
        let mut kept = 0;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if named.contains(name.as_ref()) {
                kept += entry.metadata().map(|m| m.len()).unwrap_or(0);
            } else {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        self.stored_bytes = kept;
        if named.is_empty() {
            let _ = std::fs::remove_dir(store);
        }
    }

    /// The hashes of the stored blobs (to carry them across a park).
    pub fn blobs(&self) -> BTreeSet<String> {
        self.events
            .iter()
            .filter_map(|e| match &e.before {
                Before::Blob { hash, .. } => Some(hash.clone()),
                Before::Absent { .. } => None,
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.unkept.is_empty()
    }
}

/// The same file: both canonical when both exist, else the same absolute path.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => std::path::absolute(a).ok() == std::path::absolute(b).ok(),
    }
}

/// Reload the images in bpy.data.images that show one of `paths` (Image.reload), so their pixels
/// are the restored file's (or the missing file's, for one that was removed). A dirty image keeps
/// its pixels: they are edits of the session's, not the file's. Returns the reloaded names.
pub fn reload_images(paths: &[PathBuf]) -> Vec<String> {
    use blender_sys::rna;
    if paths.is_empty() {
        return Vec::new();
    }
    let reload = || -> Option<Vec<String>> {
        let data = rna::root(0).ok()?;
        let coll = rna::get(data, crate::mirror::prop(data, "images")?).ok()?;
        if coll.tag != rna::HANDLE {
            return None;
        }
        let images = rna::coll_items(coll.num, |items| items.to_vec()).ok()?;
        let mut reloaded = Vec::new();
        for image in images {
            let ty = crate::mirror::descriptor(image)?;
            let (Some(dirty), Some(name), Some(file), Some(reload)) = (
                crate::mirror::index(&ty, "props", "is_dirty"),
                crate::mirror::index(&ty, "props", "name_full"),
                crate::mirror::index(&ty, "funcs", "filepath_from_user"),
                crate::mirror::index(&ty, "funcs", "reload"),
            ) else {
                continue;
            };
            if rna::get(image, dirty).is_ok_and(|v| v.num != 0.0) {
                continue;
            }
            let Ok(shown) = rna::call(image, file, &[]) else {
                continue;
            };
            let shown = PathBuf::from(shown.text().into_owned());
            if shown.as_os_str().is_empty() || !paths.iter().any(|p| same_file(p, &shown)) {
                continue;
            }
            if rna::call(image, reload, &[]).is_ok()
                && let Ok(name) = rna::get(image, name)
            {
                reloaded.push(name.text().into_owned());
            }
        }
        Some(reloaded)
    };
    crate::mirror::with_scope(|| Ok(reload().unwrap_or_default())).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ba-file-rollback-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(j: &mut FileJournal, store: &Path, path: &Path, text: &str, point: Option<u64>) {
        if j.before_write(store, path, point, true, u64::MAX).unwrap() {
            std::fs::write(path, text).unwrap();
            j.after_write(path);
        } else {
            std::fs::write(path, text).unwrap();
        }
    }

    #[test]
    fn without_a_restore_point_nothing_is_kept() {
        let d = dir("none");
        let store = d.join(STORE_DIR);
        let file = d.join("a.txt");
        let mut j = FileJournal::default();
        write(&mut j, &store, &file, "one", None);
        assert!(j.is_empty() && !store.exists());
    }

    #[test]
    fn a_restore_puts_each_path_back_as_it_was_at_the_point() {
        let d = dir("points");
        let store = d.join(STORE_DIR);
        let (a, b) = (d.join("a.txt"), d.join("sub/b.txt"));
        std::fs::write(&a, "a0").unwrap();
        let mut j = FileJournal::default();
        let s1 = j.next_seq();
        write(&mut j, &store, &a, "a1", Some(s1));
        let s2 = j.next_seq();
        write(&mut j, &store, &a, "a2", Some(s2));
        write(&mut j, &store, &a, "a3", Some(s2));
        j.before_write(&store, &b, Some(s2), true, u64::MAX)
            .unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&b, "b").unwrap();
        j.after_write(&b);
        let back = j.restore_to(&store, s2, Some(s2), u64::MAX);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a1");
        assert!(!b.exists() && !b.parent().unwrap().exists());
        assert_eq!((back.restored.len(), back.removed.len()), (1, 1));
        // The earlier point is still there, after the later restore.
        j.restore_to(&store, s1, Some(s2), u64::MAX);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a0");
    }

    #[test]
    fn a_file_changed_outside_is_left_and_reported() {
        let d = dir("outside");
        let store = d.join(STORE_DIR);
        let a = d.join("a.txt");
        std::fs::write(&a, "a0").unwrap();
        let mut j = FileJournal::default();
        let s = j.next_seq();
        write(&mut j, &store, &a, "a1", Some(s));
        std::fs::write(&a, "edited by hand").unwrap();
        let back = j.restore_to(&store, s, Some(s), u64::MAX);
        assert_eq!(back.changed_outside, vec![a.clone()]);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "edited by hand");
    }

    #[test]
    fn over_the_cap_an_atomic_write_is_refused_and_otherwise_reported() {
        let d = dir("cap");
        let store = d.join(STORE_DIR);
        let a = d.join("a.txt");
        std::fs::write(&a, "0123456789").unwrap();
        let mut j = FileJournal::default();
        let s = j.next_seq();
        let err = j.before_write(&store, &a, Some(s), true, 4).unwrap_err();
        assert!(err.message.contains("file_rollback_max_bytes"), "{err:?}");
        assert!(!store.exists());
        assert!(j.before_write(&store, &a, Some(s), false, 4).unwrap());
        std::fs::write(&a, "x").unwrap();
        j.after_write(&a);
        let back = j.restore_to(&store, s, Some(s), 4);
        assert_eq!(back.not_restored.len(), 1, "{back:?}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "x");
    }

    #[test]
    fn forgetting_drops_entries_and_blobs_no_point_needs() {
        let d = dir("forget");
        let store = d.join(STORE_DIR);
        let a = d.join("a.txt");
        std::fs::write(&a, "a0").unwrap();
        let mut j = FileJournal::default();
        let s = j.next_seq();
        write(&mut j, &store, &a, "a1", Some(s));
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
        j.forget_before(&store, None);
        assert!(j.is_empty() && !store.exists());
    }
}
