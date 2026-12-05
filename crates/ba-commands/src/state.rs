use ba_protocol::shm::shm_base_dir;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub name: String,
    pub path: PathBuf,
    pub branch: String,
    pub parent: Option<String>,
    pub note: String,
    pub created_at: f64,
    pub bytes: u64,
    pub objects: usize,
    #[serde(skip)]
    pub digest: Value,
}

pub struct SessionState {
    pub session_id: String,
    pub started_at: Instant,
    pub shm_dir: PathBuf,
    pub command_count: u64,
    pub dirty: bool,
    pub shutdown_requested: bool,
    pub filepath: String,
    pub snapshots: BTreeMap<String, SnapshotMeta>,
    pub snapshot_order: Vec<String>,
    pub branches: BTreeMap<String, Option<String>>,
    pub current_branch: String,
    pub current_snapshot: Option<String>,
    pub snapshot_seq: u64,
    pub oracle_cache: Option<Value>,
}

impl SessionState {
    pub fn new(session_id: impl Into<String>) -> Self {
        let session_id = session_id.into();
        let pid = std::process::id();
        let shm_dir = shm_base_dir().join(format!("{}-{}", session_id, pid));
        let _ = std::fs::create_dir_all(&shm_dir);
        let mut branches = BTreeMap::new();
        branches.insert("main".to_string(), None);
        Self {
            session_id,
            started_at: Instant::now(),
            shm_dir,
            command_count: 0,
            dirty: false,
            shutdown_requested: false,
            filepath: String::new(),
            snapshots: BTreeMap::new(),
            snapshot_order: Vec::new(),
            branches,
            current_branch: "main".to_string(),
            current_snapshot: None,
            snapshot_seq: 0,
            oracle_cache: None,
        }
    }

    pub fn clear_snapshots(&mut self) {
        for meta in self.snapshots.values() {
            let _ = std::fs::remove_file(&meta.path);
        }
        self.snapshots.clear();
        self.snapshot_order.clear();
        self.branches.clear();
        self.branches.insert("main".to_string(), None);
        self.current_branch = "main".to_string();
        self.current_snapshot = None;
        self.snapshot_seq = 0;
    }
}

impl Drop for SessionState {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.shm_dir);
    }
}
