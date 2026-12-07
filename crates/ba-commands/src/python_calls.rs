//! Counts the session's python.* calls (python.exec, python.run_file, and python attempts from
//! script.run) by a short fingerprint, and appends one JSONL record per call to a local,
//! size-bounded file, so the commands that scripts still lack can be ranked. Nothing leaves
//! the machine.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The log rotates to `<name>.1` past this size, so at most twice this is kept.
pub const LOG_MAX_BYTES: u64 = 1 << 20;
/// Fingerprints listed in session.info.
const TOP: usize = 5;
/// Characters of the code line kept in a fingerprint.
const LINE_CHARS: usize = 60;

pub struct PythonCalls {
    pub total: u64,
    pub script_attempts: u64,
    /// Fingerprint -> (count, command).
    counts: BTreeMap<String, (u64, String)>,
    pub log: PathBuf,
}

impl PythonCalls {
    pub fn new(log: PathBuf) -> Self {
        Self {
            total: 0,
            script_attempts: 0,
            counts: BTreeMap::new(),
            log,
        }
    }

    /// Count one call and append its record; `via_script` marks a refused script.run attempt.
    pub fn record(&mut self, session: &str, command: &str, fingerprint: &str, via_script: bool) {
        self.total += 1;
        if via_script {
            self.script_attempts += 1;
        }
        let entry = self
            .counts
            .entry(fingerprint.to_string())
            .or_insert_with(|| (0, command.to_string()));
        entry.0 += 1;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_secs_f64() * 1000.0).round() / 1000.0)
            .unwrap_or(0.0);
        let line = json!({"ts": ts, "session": session, "command": command, "fingerprint": fingerprint, "via_script": via_script});
        append(&self.log, &line);
    }

    /// The compact block session.info reports: totals, the most frequent fingerprints, the log.
    pub fn summary(&self) -> Value {
        let mut top: Vec<(&String, &(u64, String))> = self.counts.iter().collect();
        top.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(b.0)));
        let top: Vec<Value> = top
            .into_iter()
            .take(TOP)
            .map(|(fingerprint, (count, command))| {
                json!({"fingerprint": fingerprint, "command": command, "count": count})
            })
            .collect();
        json!({
            "total": self.total,
            "script_attempts": self.script_attempts,
            "top": top,
            "log": self.log.to_string_lossy(),
        })
    }
}

/// Calls of deprecated command names (ba_spec::deprecated::DEPRECATED_COMMANDS) in this
/// process (one daemon = one session), by old name. Recorded where the alias is resolved, before
/// the replacement runs.
static DEPRECATED: std::sync::Mutex<BTreeMap<String, u64>> = std::sync::Mutex::new(BTreeMap::new());

/// Count one call of deprecated command `command` and append its record to the log.
pub fn record_deprecated(session: &str, command: &str, replacement: &str) {
    *DEPRECATED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(command.to_string())
        .or_default() += 1;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs_f64() * 1000.0).round() / 1000.0)
        .unwrap_or(0.0);
    let line = json!({"ts": ts, "session": session, "command": command, "deprecated": replacement});
    append(&default_log(), &line);
}

/// Deprecated command names called in this session, with counts.
pub fn deprecated_summary() -> Value {
    json!(*DEPRECATED.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The log file: `python-calls.jsonl` in the persistent state dir
/// ([`ba_protocol::platform::state_dir`], e.g. `~/.local/state/blender-agent`), so it survives reboots.
pub fn default_log() -> PathBuf {
    ba_protocol::platform::state_dir().join("python-calls.jsonl")
}

/// The first line of `code` that is not blank, a comment or an import, cut to a few dozen
/// characters, plus a hash of the whole code: "<line> #<8 hex>".
pub fn fingerprint(code: &str) -> String {
    let line = code
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !line.starts_with('#')
                && !line.starts_with("import ")
                && !line.starts_with("from ")
        })
        .unwrap_or("");
    let mut cut: String = line.chars().take(LINE_CHARS).collect();
    if line.chars().count() > LINE_CHARS {
        cut.push_str("...");
    }
    format!("{cut} #{:08x}", fnv1a(code.as_bytes()) as u32)
}

/// FNV-1a, 64-bit: a stable short hash for fingerprints (not a security property).
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Append one JSON line, rotating to `<file>.1` past [`LOG_MAX_BYTES`]; failures are ignored
/// (the counter is advisory).
fn append(path: &Path, line: &Value) {
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() >= LOG_MAX_BYTES) {
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(".1");
        let _ = std::fs::rename(path, rotated);
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_skip_imports_and_comments_and_hash_the_code() {
        let a = fingerprint("import bpy\n# probe\n\nsc = bpy.context.scene\nresult = 1");
        assert!(a.starts_with("sc = bpy.context.scene #"), "{a}");
        assert_ne!(
            a,
            fingerprint("import bpy\nsc = bpy.context.scene\nresult = 2")
        );
        let long = fingerprint(&"x".repeat(200));
        assert!(
            long.starts_with(&format!("{}... #", "x".repeat(LINE_CHARS))),
            "{long}"
        );
    }

    #[test]
    fn tests_log_under_the_cargo_state_dir_not_the_users() {
        // .cargo/config.toml sets BLENDER_AGENT_STATE_DIR for processes cargo runs.
        let log = default_log();
        assert!(
            log.ends_with("target/test-state/python-calls.jsonl"),
            "{}",
            log.display()
        );
    }

    #[test]
    fn records_count_rank_and_rotate() {
        let dir = std::env::temp_dir().join(format!("ba-python-calls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = dir.join("python-calls.jsonl");
        let mut calls = PythonCalls::new(log.clone());
        calls.record("s", "python.exec", "a #1", false);
        calls.record("s", "python.exec", "b #2", false);
        calls.record("s", "python.exec", "b #2", true);
        let summary = calls.summary();
        assert_eq!(summary["total"], 3);
        assert_eq!(summary["script_attempts"], 1);
        assert_eq!(
            summary["top"][0],
            json!({"fingerprint": "b #2", "command": "python.exec", "count": 2})
        );
        let lines: Vec<Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2]["via_script"], true);
        assert_eq!(lines[2]["session"], "s");

        std::fs::write(&log, vec![b'x'; LOG_MAX_BYTES as usize]).unwrap();
        calls.record("s", "python.run_file", "c #3", false);
        assert!(dir.join("python-calls.jsonl.1").is_file());
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
