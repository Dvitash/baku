use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BaConfig {
    pub default_engine: String,
    pub cycles_device: String,
    pub pool_size: usize,
    pub prewarm_shaders: bool,
    pub cache_dir: Option<PathBuf>,
    pub default_timeout_ms: u64,
    pub python_timeout_ms: u64,
    pub idle_shutdown_secs: u64,
    pub log_level: String,
    pub preview_mode: String,
    pub inline_thumbnail_max_dim: u32,
}

impl Default for BaConfig {
    fn default() -> Self {
        Self {
            default_engine: "BLENDER_EEVEE".to_string(),
            cycles_device: "OPTIX".to_string(),
            pool_size: 2,
            prewarm_shaders: false,
            cache_dir: None,
            default_timeout_ms: 600_000,
            python_timeout_ms: 300_000,
            idle_shutdown_secs: 600,
            log_level: "info".to_string(),
            preview_mode: "eevee_fast".to_string(),
            inline_thumbnail_max_dim: 320,
        }
    }
}
