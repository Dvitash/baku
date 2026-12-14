//! Home-only file publication. Staging, statistics and encoding finish before
//! any destination is replaced. A checksummed intent covers the unavoidable
//! interval between the first and last rename, including process death.
use crate::{durable, process::FileLock};
use ba_protocol::platform::replace_file;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
struct File {
    target: PathBuf,
    staged: PathBuf,
    backup: Option<PathBuf>,
    digest: [u8; 32],
}

#[derive(Default, Serialize, Deserialize)]
struct Intent {
    committed: bool,
    files: Vec<File>,
}

fn sync_parent(path: &Path) -> io::Result<()> {
    durable::sync_dir(path.parent().ok_or(io::ErrorKind::InvalidInput)?)
}

fn digest(path: &Path) -> io::Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(fs::File::open(path)?)?;
    Ok(*hasher.finalize().as_bytes())
}

fn temporary(parent: &Path, source: &Path) -> io::Result<tempfile::TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix(".baku-publish-")
        .tempfile_in(parent)?;
    io::copy(&mut fs::File::open(source)?, file.as_file_mut())?;
    file.as_file().sync_all()?;
    Ok(file.into_temp_path())
}

impl Intent {
    fn persist(&self, path: &Path) -> io::Result<()> {
        let mut data = serde_json::to_vec(self)?;
        data.extend_from_slice(blake3::hash(&data).as_bytes());
        durable::write_atomic(path, &data)
    }

    fn recover(path: &Path) -> io::Result<()> {
        let data = match fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let Some((payload, checksum)) = data.split_at_checked(data.len().saturating_sub(32)) else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if blake3::hash(payload).as_bytes() != checksum {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid farm publication journal",
            ));
        }
        let intent: Self = serde_json::from_slice(payload)?;
        for file in intent.files.iter().rev() {
            // An untouched staging name means the rename didn't happen.
            // Never undo a subsequent user edit at a former destination.
            if !intent.committed
                && !file.staged.try_exists()?
                && file.target.try_exists()?
                && !file.target.is_symlink()
                && digest(&file.target)? == file.digest
            {
                if let Some(backup) = &file.backup {
                    if backup.try_exists()? {
                        replace_file(backup, &file.target)?;
                    }
                } else {
                    fs::remove_file(&file.target)?;
                }
            }
            for private in [Some(&file.staged), file.backup.as_ref()]
                .into_iter()
                .flatten()
            {
                match fs::remove_file(private) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            sync_parent(&file.target)?;
        }
        durable::remove_file(path)
    }
}

/// Names come exclusively from the local actor. One short publication lock
/// also serializes overlapping sets across different logical session actors.
/// The optional movie must be the last entry.
pub fn publish(
    root: &Path,
    files: &[(PathBuf, PathBuf)],
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    let dir = super::private_dir(root)?;
    let _guard = FileLock::acquire(&dir.join("finish.lock"))?;
    let path = dir.join("finish.journal");
    Intent::recover(&path)?;
    let mut intent = Intent::default();
    let mut destinations = BTreeSet::new();
    let mut private = Vec::new();
    for (source, target) in files {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let parent = target
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .canonicalize()?;
        let target = parent.join(target.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        if !destinations.insert(target.clone()) || target.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe or conflicting render target",
            ));
        }
        let backup = if target.try_exists()? {
            if !target.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let saved = temporary(&parent, &target)?;
            let name = saved.to_path_buf();
            private.push(saved);
            Some(name)
        } else {
            None
        };
        let staged = temporary(&parent, source)?;
        let digest = digest(&staged)?;
        sync_parent(&target)?;
        intent.files.push(File {
            target,
            staged: staged.to_path_buf(),
            backup,
            digest,
        });
        private.push(staged);
    }
    intent.persist(&path)?;
    // From here recovery, rather than a destructor, owns every temporary.
    for p in private {
        p.keep().map_err(|e| e.error)?;
    }
    let publish = (|| {
        for file in &intent.files {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            replace_file(&file.staged, &file.target)?;
            sync_parent(&file.target)?;
        }
        intent.committed = true;
        intent.persist(&path)
    })();
    Intent::recover(&path)?;
    publish
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_cancel_restores_previous_outputs_and_removes_only_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("frame_0001.png");
        let new = dir.path().join("frame_0002.png");
        let video = dir.path().join("final.mp4");
        let src = dir.path().join("verified");
        fs::write(&old, b"old").unwrap();
        fs::write(&src, b"verified").unwrap();
        let files = [
            (src.clone(), old.clone()),
            (src.clone(), new.clone()),
            (src, video.clone()),
        ];
        let result = publish(dir.path(), &files, || new.exists());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::read(&old).unwrap(), b"old");
        assert!(!new.exists() && !video.exists());
        publish(dir.path(), &files, || false).unwrap();
        assert_eq!(fs::read(&video).unwrap(), b"verified");
    }
}
