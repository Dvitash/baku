//! Disposable render output, on the destination filesystem. A renderer may
//! be killed without running destructors. An OS lock distinguishes that
//! case from another live renderer (also across processes and PID reuse).
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};
use tempfile::{NamedTempFile, TempDir};

const PREFIX: &str = ".ba-render-";
const OWNER: &str = ".ba-stage-v1";
const RANDOM: usize = 16;

pub(crate) struct Stage {
    // Remove the directory while its lock is still held.
    _dir: TempDir,
    _lease: File,
    pub frames: PathBuf,
}

impl Stage {
    pub fn new(root: &Path) -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix(PREFIX)
            .rand_bytes(RANDOM)
            .tempdir_in(root)?;
        // Publish the empty marker only after locking it. No interval in
        // which a concurrent sweep can mistake a new stage for an orphan.
        let lock = NamedTempFile::new_in(dir.path())?;
        lock.as_file().lock()?;
        let lease = lock.persist(dir.path().join(OWNER))?;
        let frames = dir.path().join("frames");
        fs::create_dir(&frames)?;
        Ok(Self {
            _dir: dir,
            _lease: lease,
            frames,
        })
    }
}

/// Called by the parent after a killed lane and on the next render if
/// the parent died too. Ignore user directories, links and active leases.
pub fn sweep(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix(PREFIX))
            .is_some_and(|s| s.len() == RANDOM && s.bytes().all(|c| c.is_ascii_alphanumeric()))
            || !entry.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        let path = entry.path();
        let marker = path.join(OWNER);
        if !marker
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == 0)
        {
            continue;
        }
        if let Ok(file) = File::options().read(true).write(true).open(&marker)
            && file.try_lock().is_ok()
        {
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_only_reclaims_abandoned_stages() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let other = root.path().join(format!("{PREFIX}{}", "X".repeat(RANDOM)));
        fs::create_dir(&other)?;
        let active = Stage::new(root.path())?;
        let stale = Stage::new(root.path())?;
        fs::write(stale.frames.join("partial.png"), b"partial")?;
        let orphan = stale._dir.keep();
        drop(stale._lease);
        sweep(root.path());
        assert!(!orphan.exists());
        assert!(other.is_dir() && active.frames.is_dir());
        Ok(())
    }
}
