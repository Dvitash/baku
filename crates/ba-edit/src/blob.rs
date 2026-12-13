//! Immutable, content-addressed media. Bytes are imported once under
//! `media/blobs/<blake3>` and never aliased to mutable originals.
use crate::*;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const DIR: &str = "media/blobs";

/// Verified location and digests of one imported media file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blob {
    /// POSIX path relative to the project root: `media/blobs/<blake3>`.
    pub path: String,
    pub blake3: String,
    pub sha256: String,
    pub bytes: u64,
}

fn hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn digest(path: &Path) -> Result<(String, String, u64)> {
    stream(
        File::open(path).with_context(|| format!("cannot open {}", path.display()))?,
        io::sink(),
    )
}

fn stream(mut file: impl Read, mut output: impl Write) -> Result<(String, String, u64)> {
    let mut b3 = blake3::Hasher::new();
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; 1 << 17];
    let mut bytes = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        b3.update(&buf[..n]);
        sha.update(&buf[..n]);
        output.write_all(&buf[..n])?;
        bytes += n as u64;
    }
    Ok((
        b3.finalize().to_hex().to_string(),
        format!("{:x}", sha.finalize()),
        bytes,
    ))
}

/// Canonical metadata key for generated ids; callers pass sorted maps.
pub(crate) fn content_id(value: &impl Serialize) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    serde_json::to_writer(&mut hash, value)?;
    Ok(hash.finalize().to_hex().to_string())
}

impl Project {
    /// Stream one confined media file into the immutable store, deduplicating
    /// by content. The source is copied, never linked, so later edits are safe.
    pub(crate) fn ingest(&self, hint: &str) -> Result<Blob> {
        let source = self.media(hint)?;
        ensure!(
            fs::symlink_metadata(&source)?.file_type().is_file(),
            "media must be a regular file"
        );
        ensure!(!self.state.is_symlink(), "project state must be local");
        let stage = self.state.join("blobs.tmp");
        fs::create_dir_all(&stage)?;
        let mut temp = NamedTempFile::new_in(&stage)?;
        let input = File::open(&source)?;
        let before = input.metadata()?;
        let (blake3, sha256, bytes) = stream(&input, temp.as_file_mut())?;
        let after = input.metadata()?;
        ensure!(
            bytes == before.len()
                && bytes == after.len()
                && before.modified()? == after.modified()?,
            "media changed during import"
        );
        ensure!(bytes > 0, "refusing empty media");
        let blob = Blob {
            path: format!("{DIR}/{blake3}"),
            blake3,
            sha256,
            bytes,
        };
        let media = self.root.join("media");
        ensure!(!media.is_symlink(), "media directory must be local");
        let store = self.root.join(DIR);
        fs::create_dir_all(&store)?;
        ensure!(store.is_dir() && !store.is_symlink(), "invalid blob store");
        let target = store.join(&blob.blake3);
        if fs::symlink_metadata(&target).is_ok() {
            self.check_blob(&blob).context("blob store conflict")?;
            return Ok(blob);
        }
        temp.as_file_mut().sync_all()?;
        if let Err(err) = temp.persist_noclobber(&target) {
            if fs::symlink_metadata(&target).is_ok() {
                self.check_blob(&blob).context("blob store conflict")?;
                return Ok(blob);
            }
            return Err(err.error.into());
        }
        ba_frames::sync_dir(&store)?;
        Ok(blob)
    }

    /// Verify a locator against the stored bytes and return its canonical
    /// absolute path. Rejects empty, aliased, escaped or mismatched blobs.
    pub fn check_blob(&self, blob: &Blob) -> Result<PathBuf> {
        ensure!(
            hex64(&blob.blake3) && hex64(&blob.sha256),
            "invalid blob digest"
        );
        ensure!(blob.bytes > 0, "empty blob");
        ensure!(
            blob.path == format!("{DIR}/{}", blob.blake3),
            "mismatched blob locator"
        );
        ensure!(
            !self.root.join("media").is_symlink(),
            "media directory must be local"
        );
        let store = self.root.join(DIR);
        ensure!(!store.is_symlink(), "blob store must be local");
        let path = store.join(&blob.blake3);
        fs::symlink_metadata(&path)
            .with_context(|| format!("missing blob {}", blob.path))?
            .file_type()
            .is_file()
            .then_some(())
            .context("blob is not a regular file")?;
        let path = path.canonicalize()?;
        ensure!(
            path.starts_with(&self.root) && path.parent() == Some(store.as_path()),
            "blob outside store"
        );
        let (b3, sha, bytes) = digest(&path)?;
        ensure!(
            bytes == blob.bytes && b3 == blob.blake3 && sha == blob.sha256,
            "blob content mismatch"
        );
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_once_and_survive_mutation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        fs::create_dir(root.join("media"))?;
        let source = root.join("media/take.mov");
        fs::write(&source, b"first take")?;
        let project = Project::open(&root)?;
        let first = project.ingest("media/take.mov")?;
        assert_eq!(first, project.ingest("media/take.mov")?);
        let stored = project.check_blob(&first)?;
        assert_eq!(stored, root.join(&first.path));
        fs::write(&source, b"mutated take")?;
        assert_eq!(fs::read(&stored)?.as_slice(), b"first take");
        assert_eq!(project.check_blob(&first)?, stored);
        assert_ne!(first, project.ingest("media/take.mov")?);
        assert_eq!(fs::read_dir(root.join(DIR))?.count(), 2);
        assert!(project.ingest("media").is_err());
        let mut wrong = first.clone();
        wrong.blake3 = "0".repeat(64);
        wrong.path = format!("{DIR}/{}", wrong.blake3);
        assert!(project.check_blob(&wrong).is_err());
        Ok(())
    }
}
