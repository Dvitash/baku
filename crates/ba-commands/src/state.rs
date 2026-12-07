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

/// Scene state remembered after a health-enabled python run, diffed by the next one.
#[derive(Debug, Clone)]
pub struct HealthBaseline {
    pub digest: Value,
    pub counts: Value,
    /// Captured just before a run (no earlier health-enabled run in this scene).
    pub before_run: bool,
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
    pub health_baseline: Option<HealthBaseline>,
    /// Per-shot contact-sheet tiles (render.contact_sheet shots=true).
    pub shot_tiles: crate::shots::TileCache,
    /// python.* calls of this session, reported by session.info.
    pub python_calls: crate::python_calls::PythonCalls,
    /// script.run's ba.step checkpoints.
    pub script_checkpoints: crate::handlers::script::Checkpoints,
    /// Depsgraph evaluation left for the next command that needs it (see `eval`).
    pub eval_pending: Option<crate::eval::Pending>,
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
            health_baseline: None,
            shot_tiles: Default::default(),
            python_calls: crate::python_calls::PythonCalls::new(crate::python_calls::default_log()),
            script_checkpoints: Default::default(),
            eval_pending: None,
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
        // The session ends with this daemon: the snapshot dirs its crashed predecessors
        // left for recovery go too.
        remove_dead_session_dirs(&self.session_id);
    }
}

/// Remove every `<session>-<pid>` dir under the shm base whose daemon is gone.
fn remove_dead_session_dirs(session_id: &str) {
    let Ok(entries) = std::fs::read_dir(shm_base_dir()) else {
        return;
    };
    let prefix = format!("{session_id}-");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(pid) = pid.parse::<u32>()
            && !pid_running(pid)
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// True while pid exists and isn't a zombie.
fn pid_running(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !matches!(
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next()),
            Some("Z" | "X" | "x")
        ),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn drop_removes_dead_daemons_snapshot_dirs_of_the_session() {
        let session = format!("teartest-fix-lifecycle-drop{}", std::process::id());
        let mut exited = Command::new("true").spawn().expect("spawn true");
        let dead_pid = exited.id();
        exited.wait().expect("wait true");
        let mut running = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let dead = shm_base_dir().join(format!("{session}-{dead_pid}"));
        let live = shm_base_dir().join(format!("{session}-{}", running.id()));
        let other = shm_base_dir().join(format!("{session}x-{dead_pid}"));
        for dir in [&dead, &live, &other] {
            std::fs::create_dir_all(dir).expect("create dir");
            std::fs::write(dir.join("snap-0001.blend"), b"BLENDER").expect("write");
        }

        let state = SessionState::new(&session);
        let own = state.shm_dir.clone();
        assert!(own.is_dir());
        drop(state);

        let _ = running.kill();
        let _ = running.wait();
        let (dead_gone, live_kept, other_kept) = (!dead.exists(), live.exists(), other.exists());
        for dir in [&dead, &live, &other] {
            let _ = std::fs::remove_dir_all(dir);
        }
        assert!(!own.exists(), "own dir removed");
        assert!(dead_gone, "a crashed daemon's dir is removed");
        assert!(live_kept, "a running daemon's dir is kept");
        assert!(other_kept, "another session's dir is kept");
    }
}
