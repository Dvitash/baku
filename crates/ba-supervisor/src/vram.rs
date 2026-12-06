//! VRAM checks for GPU worker pools.
//!
//! Before a session spawns more GPU workers it compares the card's free VRAM with a
//! per-worker estimate and starts only as many as fit, so a shared card never runs out
//! of memory because of the pool.
//!
//! Readings go through a [`GpuMemoryBackend`]. The only backend today is `nvidia-smi`
//! (selected when an NVIDIA driver is installed; NVML is not linked, so there is no hard
//! dependency). On every other machine (AMD, Intel, Apple) the backend is `None`: readings are
//! unknown and the pool says so instead of guessing. A new backend needs card memory
//! (total/used/free) and, for the per-worker estimate, per-process usage.

use std::collections::HashMap;
use std::process::Command;
use std::sync::OnceLock;

/// Environment override for the GPU memory backend: `nvidia-smi` or `none`.
pub const ENV_GPU_MEMORY_PROBE: &str = "BLENDER_AGENT_GPU_MEMORY_PROBE";

/// Where GPU memory readings come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuMemoryBackend {
    /// `nvidia-smi` (NVIDIA driver present): card memory and per-process usage.
    NvidiaSmi,
    /// No supported probe on this machine: every reading is unknown.
    None,
}

impl GpuMemoryBackend {
    pub fn name(self) -> &'static str {
        match self {
            Self::NvidiaSmi => "nvidia-smi",
            Self::None => "none",
        }
    }
}

/// The backend for this machine, chosen once per process.
pub fn backend() -> GpuMemoryBackend {
    static BACKEND: OnceLock<GpuMemoryBackend> = OnceLock::new();
    *BACKEND.get_or_init(|| {
        match std::env::var(ENV_GPU_MEMORY_PROBE)
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some("nvidia-smi") => GpuMemoryBackend::NvidiaSmi,
            Some("none") => GpuMemoryBackend::None,
            _ if ba_protocol::platform::nvidia_driver_present() => GpuMemoryBackend::NvidiaSmi,
            _ => GpuMemoryBackend::None,
        }
    })
}

/// VRAM kept free on top of the workers' estimate (other processes, render spikes).
pub const VRAM_HEADROOM_MIB: u64 = 1024;

/// Smallest per-worker estimate: a Blender process with a GPU context and a scene.
pub const MIN_WORKER_VRAM_MIB: u64 = 512;

/// Whole-card memory of the first GPU, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuMemory {
    pub total_mib: u64,
    pub used_mib: u64,
    pub free_mib: u64,
}

fn nvidia_smi(args: &[&str]) -> Option<String> {
    let output = Command::new("nvidia-smi").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Memory of the first GPU, or None when the [`backend`] cannot measure it.
pub fn query_gpu_memory() -> Option<GpuMemory> {
    match backend() {
        GpuMemoryBackend::NvidiaSmi => parse_gpu_memory(&nvidia_smi(&[
            "--query-gpu=memory.total,memory.used,memory.free",
            "--format=csv,noheader,nounits",
        ])?),
        GpuMemoryBackend::None => None,
    }
}

/// Parse `nvidia-smi --query-gpu=memory.total,memory.used,memory.free
/// --format=csv,noheader,nounits` (first GPU).
pub fn parse_gpu_memory(text: &str) -> Option<GpuMemory> {
    let line = text.lines().find(|line| !line.trim().is_empty())?;
    let mut values = line.split(',').map(|v| v.trim().parse::<u64>().ok());
    Some(GpuMemory {
        total_mib: values.next()??,
        used_mib: values.next()??,
        free_mib: values.next()??,
    })
}

/// VRAM in MiB per process (graphics and compute) on every GPU, or None when the
/// [`backend`] cannot measure it. With nvidia-smi, `--query-compute-apps` misses graphics
/// processes such as EEVEE/Workbench renders, so this reads the PIDS section of
/// `nvidia-smi -q`.
pub fn process_vram_mib() -> Option<HashMap<u32, u64>> {
    match backend() {
        GpuMemoryBackend::NvidiaSmi => {
            Some(parse_process_vram(&nvidia_smi(&["-q", "-d", "PIDS"])?))
        }
        GpuMemoryBackend::None => None,
    }
}

/// Parse the Processes section of `nvidia-smi -q -d PIDS`, summing a pid over GPUs.
pub fn parse_process_vram(text: &str) -> HashMap<u32, u64> {
    let mut out = HashMap::new();
    let mut pid: Option<u32> = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "Process ID" => pid = value.trim().parse().ok(),
            "Used GPU Memory" => {
                if let (Some(p), Some(mib)) = (
                    pid.take(),
                    value
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok()),
                ) {
                    *out.entry(p).or_insert(0) += mib;
                }
            }
            _ => {}
        }
    }
    out
}

/// How many of `wanted` new workers fit into `free_mib` when each needs
/// `per_worker_mib` and `headroom_mib` stays free.
pub fn workers_that_fit(
    wanted: usize,
    free_mib: u64,
    per_worker_mib: u64,
    headroom_mib: u64,
) -> usize {
    let per_worker = per_worker_mib.max(1);
    let fit = free_mib.saturating_sub(headroom_mib) / per_worker;
    wanted.min(usize::try_from(fit).unwrap_or(usize::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_card_memory() {
        let m = parse_gpu_memory("32607, 16781, 15328\n").unwrap();
        assert_eq!(
            m,
            GpuMemory {
                total_mib: 32607,
                used_mib: 16781,
                free_mib: 15328
            }
        );
        assert_eq!(parse_gpu_memory(""), None);
        assert_eq!(parse_gpu_memory("[N/A], 1, 2"), None);
    }

    #[test]
    fn parses_graphics_and_compute_processes() {
        let text = "GPU 00000000:01:00.0
    Processes
        GPU instance ID                   : N/A
        Process ID                        : 9996
            Type                          : G
            Name                          : /usr/bin/gnome-shell
            Used GPU Memory               : 138 MiB
        Process ID                        : 1657578
            Type                          : C
            Used GPU Memory               : 16368 MiB
        Process ID                        : 4242
            Type                          : G
            Used GPU Memory               : Not available in WDDM driver model
";
        let map = parse_process_vram(text);
        assert_eq!(map.get(&9996), Some(&138));
        assert_eq!(map.get(&1657578), Some(&16368));
        assert_eq!(map.get(&4242), None);
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn fit_keeps_headroom() {
        // 15 GB free, 3 GB per worker, 1 GB headroom: 4 fit.
        assert_eq!(workers_that_fit(8, 15_000, 3_000, 1024), 4);
        assert_eq!(workers_that_fit(2, 15_000, 3_000, 1024), 2);
        assert_eq!(workers_that_fit(3, 900, 512, 1024), 0);
        assert_eq!(workers_that_fit(3, 5_000, 0, 0), 3);
    }
}
