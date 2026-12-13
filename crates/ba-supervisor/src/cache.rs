//! Shared on-disk GPU shader and kernel caches.
//!
//! Daemons in one runtime share `<runtime folder>/shader-cache` by default. A trusted, private
//! config.cache_dir can span runtimes. With a zero budget the daemon uses session scratch instead.
//! The driver owns `optix/` and `cuda/`; Cycles' own kernel archives (including eligible Metal
//! pipelines) use `cycles/kernels/` under XDG_CACHE_HOME on Linux and macOS.
//!
//! NVIDIA's GL/Vulkan cache gets half the budget. [`ShaderCache::trim`] counts everything but
//! evicts only Blender SPIR-V entries; driver databases and kernel archives manage themselves.

use crate::error::{Result, SupervisorError};
use crate::paths::ensure_private_dir;
use crate::process::FileLock;
use ba_protocol::BaConfig;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Buckets of the root, by path below it.
const KNOWN_BUCKETS: [&str; 6] = [
    "nvidia",
    "blender/vk-spirv-cache",
    "blender/vk-pipeline-cache",
    "optix",
    "cuda",
    "cycles/kernels",
];

/// Blender's SPIR-V cache: `<hash>.spv` plus `<hash>.sidecar.bin` per shader stage. Blender
/// touches both files of an entry each time it reads it, so their mtime is the entry's last use.
const SPIRV_DIR: &str = "blender/vk-spirv-cache";
const SPIRV_EXTENSIONS: [&str; 2] = [".spv", ".sidecar.bin"];

/// Taken (without waiting) while trimming, so daemons starting together trim once.
const TRIM_LOCK: &str = ".trim.lock";

/// Resolved shared cache root.
#[derive(Debug, Clone)]
pub struct ShaderCache {
    pub root: PathBuf,
}

/// Serializable cache usage summary.
#[derive(Debug, Clone, Serialize)]
pub struct CacheStats {
    pub root: PathBuf,
    pub files: u64,
    pub bytes: u64,
    pub buckets: Vec<CacheBucket>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheBucket {
    pub name: String,
    pub exists: bool,
    pub files: u64,
    pub bytes: u64,
}

/// What one [`ShaderCache::trim`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrimReport {
    /// Bytes under the root before trimming.
    pub bytes_before: u64,
    /// SPIR-V entries removed, and their bytes.
    pub removed_entries: u64,
    pub removed_bytes: u64,
    /// Another process was trimming the same root: nothing was done.
    pub skipped: bool,
}

impl ShaderCache {
    /// config.cache_dir (BAKU_CACHE_DIR), else `<runtime_root>/shader-cache`.
    pub fn resolve(config: &BaConfig, runtime_root: &Path) -> Self {
        // The supervisor exports an absolute BAKU_CACHE_DIR to its children. Expand the home
        // prefix first, as a directly launched daemon does when loading its config.
        let root = match config.cache_dir.as_deref() {
            Some(dir) if !dir.as_os_str().as_encoded_bytes().trim_ascii().is_empty() => {
                let dir = dir
                    .to_str()
                    .map(ba_protocol::platform::expand_home)
                    .unwrap_or_else(|| dir.to_owned());
                absolutize(dir)
            }
            _ => runtime_root.join("shader-cache"),
        };
        Self { root }
    }

    /// The share of `budget` NVIDIA's driver may use (__GL_SHADER_DISK_CACHE_SIZE): half.
    pub fn driver_budget(budget: u64) -> u64 {
        budget / 2
    }

    /// Create the cache root with 0700 so shader blobs are private to the user.
    pub(crate) fn ensure_root(&self) -> Result<()> {
        ensure_private_dir(&self.root).map_err(|e| {
            SupervisorError::io(format!("create shader cache {}", self.root.display()), e)
        })
    }

    /// Verify the persistent buckets before allowing a driver or trimmer to use them.
    pub fn ensure(&self) -> Result<()> {
        self.ensure_root()?;
        // Check parents before children: neither the driver nor the SPIR-V trimmer should
        // follow a pre-existing redirect out of the selected mount. Contents are driver-owned.
        for name in ["blender", "cycles"].into_iter().chain(KNOWN_BUCKETS) {
            let dir = self.root.join(name);
            match dir.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(SupervisorError::InvalidArgument(format!(
                        "shader cache {} is not a directory",
                        dir.display()
                    )));
                }
                Err(e) => return Err(SupervisorError::io(format!("inspect {}", dir.display()), e)),
            }
        }
        Ok(())
    }

    /// Drop Blender's least recently used SPIR-V entries until everything under the root fits in
    /// `budget` bytes. Safe while other daemons use the cache: Blender takes an entry only when
    /// both of its files are there and the binary has the size its sidecar records, so an entry
    /// removed under a reader is a cache miss, compiled and written again.
    pub fn trim(&self, budget: u64) -> Result<TrimReport> {
        self.ensure()?;
        let lock_path = self.root.join(TRIM_LOCK);
        let Some(_lock) = FileLock::try_acquire(&lock_path)
            .map_err(|e| SupervisorError::io(format!("lock {}", lock_path.display()), e))?
        else {
            return Ok(TrimReport {
                skipped: true,
                ..TrimReport::default()
            });
        };
        let (mut files, mut bytes) = (0, 0);
        walk(&self.root, 0, &mut files, &mut bytes);
        let mut report = TrimReport {
            bytes_before: bytes,
            ..TrimReport::default()
        };
        if bytes <= budget {
            return Ok(report);
        }
        let mut entries = spirv_entries(&self.root.join(SPIRV_DIR));
        entries.sort_by_key(|entry| entry.used);
        let mut total = bytes;
        for entry in entries {
            if total <= budget {
                break;
            }
            let mut freed = 0;
            for path in &entry.files {
                let len = std::fs::symlink_metadata(path)
                    .map(|m| m.len())
                    .unwrap_or(0);
                if std::fs::remove_file(path).is_ok() {
                    freed += len;
                }
            }
            total = total.saturating_sub(freed);
            report.removed_entries += 1;
            report.removed_bytes += freed;
        }
        Ok(report)
    }

    /// Recursively summarise cache usage.
    pub fn stats(&self) -> Result<CacheStats> {
        let mut files = 0;
        let mut bytes = 0;
        walk(&self.root, 0, &mut files, &mut bytes);
        let mut buckets = Vec::with_capacity(KNOWN_BUCKETS.len());
        for name in KNOWN_BUCKETS {
            let dir = self.root.join(name);
            let mut bucket_files = 0;
            let mut bucket_bytes = 0;
            walk(&dir, 0, &mut bucket_files, &mut bucket_bytes);
            buckets.push(CacheBucket {
                name: name.to_string(),
                exists: dir.is_dir(),
                files: bucket_files,
                bytes: bucket_bytes,
            });
        }
        Ok(CacheStats {
            root: self.root.clone(),
            files,
            bytes,
            buckets,
        })
    }

    /// Delete every cached shader blob (next render pays the cold compile).
    pub fn clear(&self) -> Result<()> {
        match std::fs::remove_dir_all(&self.root) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(SupervisorError::io(
                    format!("clear shader cache {}", self.root.display()),
                    e,
                ));
            }
        }
        self.ensure()
    }
}

/// One SPIR-V cache entry: its files and when it was last used (the newest mtime among them).
struct SpirvEntry {
    files: Vec<PathBuf>,
    used: SystemTime,
}

fn spirv_entries(dir: &Path) -> Vec<SpirvEntry> {
    let mut entries: std::collections::HashMap<String, SpirvEntry> =
        std::collections::HashMap::new();
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        let Some(stem) = SPIRV_EXTENSIONS
            .iter()
            .find_map(|ext| name.strip_suffix(ext))
        else {
            continue;
        };
        let Ok(meta) = item.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let used = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let entry = entries.entry(stem.to_string()).or_insert(SpirvEntry {
            files: Vec::new(),
            used,
        });
        entry.files.push(item.path());
        entry.used = entry.used.max(used);
    }
    entries.into_values().collect()
}

fn walk(dir: &Path, depth: u32, files: &mut u64, bytes: &mut u64) {
    if depth > 16 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            walk(&entry.path(), depth + 1, files, bytes);
        } else if meta.is_file() {
            *files += 1;
            *bytes += meta.len();
        }
    }
}

fn absolutize(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}
