//! script.run's fs: text files under the run's root (read and write) and its module paths
//! (read only). Paths are relative; absolute paths, '..' above the base and symlinks leading
//! out are refused, as for imports. Text only (UTF-8), each file at most
//! config.script_max_source_bytes; writes go to a temporary file renamed over the target.
//!
//! Names are names: [`Roots::list`] and [`Roots::exists`] see every file, a .blend included;
//! only reading and writing are text, and the read error says so and names session.open.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Where a run's fs may read and write.
#[derive(Clone, Debug, Default)]
pub struct Roots {
    /// The production root: read and write.
    pub root: Option<PathBuf>,
    /// Module paths: read only.
    pub modules: Vec<PathBuf>,
    pub max_bytes: u64,
}

impl Roots {
    /// The root from script.run's root param: an existing directory, canonicalised.
    pub fn root_param(path: &str) -> Result<PathBuf, String> {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err(format!(
                "root '{}' must be an absolute path",
                path.display()
            ));
        }
        let canonical =
            std::fs::canonicalize(path).map_err(|e| format!("root '{}': {e}", path.display()))?;
        if !canonical.is_dir() {
            return Err(format!("root '{}' is not a directory", path.display()));
        }
        Ok(canonical)
    }

    fn bases(&self, write: bool) -> Vec<&PathBuf> {
        let mut bases: Vec<&PathBuf> = self.root.iter().collect();
        if !write {
            bases.extend(self.modules.iter());
        }
        bases
    }

    /// The file a relative path names: under the root, else (reading) the first module path
    /// holding it. Checks it stays under that base, symlinks resolved.
    pub fn resolve(&self, op: &str, path: &str, write: bool) -> Result<PathBuf, String> {
        let rel = Path::new(path);
        if rel.is_absolute() || path.starts_with('/') || path.starts_with('\\') {
            return Err(format!(
                "fs.{op} '{path}': absolute paths are refused; use a path relative to the root"
            ));
        }
        let mut parts = PathBuf::new();
        for component in rel.components() {
            match component {
                Component::Normal(part) => parts.push(part),
                Component::CurDir => {}
                Component::ParentDir if parts.pop() => {}
                _ => return Err(format!("fs.{op} '{path}' leaves the root and is refused")),
            }
        }
        let bases = self.bases(write);
        if bases.is_empty() {
            return Err(if write {
                format!("fs.{op} '{path}': no root to write under; pass script.run root")
            } else {
                format!(
                    "fs.{op} '{path}': no root or module paths; pass script.run root or module_paths"
                )
            });
        }
        let mut first = None;
        for base in bases {
            let full = base.join(&parts);
            confined(op, path, base, &full)?;
            if full.exists() {
                return Ok(full);
            }
            first.get_or_insert(full);
        }
        Ok(first.expect("a base"))
    }

    pub fn read(&self, path: &str) -> Result<String, String> {
        let full = self.resolve("read", path, false)?;
        let meta = std::fs::metadata(&full).map_err(|e| format!("fs.read '{path}': {e}"))?;
        if !meta.is_file() {
            return Err(format!("fs.read '{path}' is not a file"));
        }
        if meta.len() > self.max_bytes {
            return Err(format!(
                "fs.read '{path}' is {} bytes, over config.script_max_source_bytes ({})",
                meta.len(),
                self.max_bytes
            ));
        }
        let bytes = std::fs::read(&full).map_err(|e| format!("fs.read '{path}': {e}"))?;
        String::from_utf8(bytes).map_err(|_| {
            format!(
                "fs.read '{path}' is not UTF-8 text: fs reads and writes text files only. Open a                  .blend with session.open; fs.list and fs.exists work for any file."
            )
        })
    }

    /// Write text atomically (a temporary file renamed over the target), creating parent
    /// directories. Returns the file's absolute path.
    pub fn write(&self, path: &str, text: &str) -> Result<PathBuf, String> {
        if text.len() as u64 > self.max_bytes {
            return Err(format!(
                "fs.write '{path}': {} bytes, over config.script_max_source_bytes ({})",
                text.len(),
                self.max_bytes
            ));
        }
        let full = self.resolve("write", path, true)?;
        if full.is_dir() {
            return Err(format!("fs.write '{path}' is a directory"));
        }
        let dir = full
            .parent()
            .ok_or_else(|| format!("fs.write '{path}': no file name"))?;
        std::fs::create_dir_all(dir).map_err(|e| format!("fs.write '{path}': {e}"))?;
        // A directory created through a symlink would have escaped: check again.
        let root = self.root.as_ref().expect("resolve checked the root");
        confined("write", path, root, &full)?;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let name = full.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let tmp = dir.join(format!(
            ".{name}.{}-{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let written = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &full));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("fs.write '{path}': {e}"));
        }
        Ok(full)
    }

    /// Entries of a directory, sorted, directories ending in '/'.
    pub fn list(&self, path: &str) -> Result<Vec<String>, String> {
        let full = self.resolve("list", path, false)?;
        let entries = std::fs::read_dir(&full).map_err(|e| format!("fs.list '{path}': {e}"))?;
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if entry.path().is_dir() {
                    format!("{name}/")
                } else {
                    name
                }
            })
            .collect();
        names.sort();
        Ok(names)
    }

    pub fn exists(&self, path: &str) -> Result<bool, String> {
        Ok(self.resolve("exists", path, false)?.exists())
    }
}

/// full (lexically under base) must also be under base once its existing part is resolved,
/// so a symlink inside base cannot lead out.
fn confined(op: &str, path: &str, base: &Path, full: &Path) -> Result<(), String> {
    let mut existing = full;
    while !existing.exists() {
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let resolved = std::fs::canonicalize(existing).map_err(|e| format!("fs.{op} '{path}': {e}"))?;
    if resolved.starts_with(base) {
        Ok(())
    } else {
        Err(format!(
            "fs.{op} '{path}' resolves outside the root and is refused"
        ))
    }
}
