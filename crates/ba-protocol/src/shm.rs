//! /dev/shm bulk buffer helpers (expanded by RS-01).

use std::path::PathBuf;

pub fn shm_base_dir() -> PathBuf {
    let shm = PathBuf::from("/dev/shm");
    if shm.is_dir() {
        shm.join("blender-agent")
    } else {
        std::env::temp_dir().join("blender-agent")
    }
}
