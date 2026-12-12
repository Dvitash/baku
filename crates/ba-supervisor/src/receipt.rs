//! Creator receipts. A per-key lock joins concurrent retries across CLI/MCP
//! processes; a durable pre-send record fences a crash with an unknown outcome.
//! Close advances a per-document epoch without taking any operation locks.
use crate::logical::{now_secs, read_json, write_atomic};
use crate::{FileLock, paths::ensure_private_dir, validate_session_id};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const RETENTION: u64 = 86400;

pub enum Receipt {
    Replay(Value),
    Fresh(Pending),
}

pub struct Pending {
    _lock: FileLock,
    path: PathBuf,
    record: Value,
}

fn epoch(dir: &Path, id: &str) -> Result<u64, String> {
    validate_session_id(id).map_err(|e| e.to_string())?;
    match read_json(&dir.join(format!("closed-{id}")))? {
        None => Ok(0),
        Some(n) => n
            .as_u64()
            .ok_or_else(|| "invalid session generation".into()),
    }
}

pub fn close(root: &Path, id: &str) -> Result<(), String> {
    let dir = root.join("receipts");
    if !dir.exists() {
        return Ok(());
    }
    let next = epoch(&dir, id)?
        .checked_add(1)
        .ok_or("session generation overflow")?;
    write_atomic(
        &dir.join(format!("closed-{id}")),
        next.to_string().as_bytes(),
    )
}

pub fn begin(
    root: &Path,
    key: &str,
    command: &str,
    session: Option<&str>,
    args: &Value,
) -> Result<Receipt, String> {
    if key.is_empty() || key.len() > 128 || !key.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(
            "VALIDATION_ERROR: request_key must be 1–128 printable ASCII characters without spaces"
                .into(),
        );
    }
    let dir = root.join("receipts");
    ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    // Stable filename, not an equality check. Compare the actual key and
    // canonical arguments, so a hash collision can never replay another call.
    let hash = key.bytes().fold(0xcbf29ce484222325u64, |h, c| {
        (h ^ u64::from(c)).wrapping_mul(0x100000001b3)
    });
    let path = dir.join(format!("{hash:016x}.json"));
    let lock = FileLock::acquire(&dir.join(format!("key-{:02x}.lock", hash & 255)))
        .map_err(|e| e.to_string())?;
    let input = json!([key, command, session, args]);
    let now = now_secs();
    if let Some(record) = read_json(&path)?
        && record["expires"]
            .as_u64()
            .ok_or("invalid operation receipt")?
            > now
    {
        if record["input"] != input {
            return Err("INVALID_STATE: request key already used for different arguments".into());
        }
        let id = record["session"]
            .as_str()
            .ok_or("invalid operation target")?;
        if record["epoch"] != epoch(&dir, id)? {
            return Err(format!(
                "NOT_FOUND: session '{id}' was closed. Use session_list; use a new request_key for a new scene."
            ));
        }
        return match record.get("result") {
            Some(result) => Ok(Receipt::Replay(result.clone())),
            None => Err(format!(
                "OUTCOME_UNKNOWN: session '{id}' may have changed. Check session_info or job_list; do not repeat open/reset."
            )),
        };
    }
    Ok(Receipt::Fresh(Pending {
        _lock: lock,
        path,
        record: json!({"input":input,"expires":now+RETENTION}),
    }))
}

impl Pending {
    pub fn sending(&mut self, session: &str) -> Result<(), String> {
        self.record["session"] = json!(session);
        self.record["epoch"] = json!(epoch(self.path.parent().unwrap(), session)?);
        write_atomic(&self.path, self.record.to_string().as_bytes())
    }
    pub fn complete(mut self, result: &Value) -> Result<(), String> {
        self.record["result"] = result.clone();
        write_atomic(&self.path, self.record.to_string().as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crash_replay_and_close_are_distinct() {
        let root =
            std::env::temp_dir().join(format!("ba-key-{}-{}", std::process::id(), now_secs()));
        let retry = |key: &str| begin(&root, key, "session.reset", None, &json!({}));
        let Receipt::Fresh(mut lost) = retry("lost").unwrap() else {
            panic!()
        };
        lost.sending("s1").unwrap();
        drop(lost);
        assert!(retry("lost").err().unwrap().starts_with("OUTCOME_UNKNOWN"));
        let Receipt::Fresh(mut op) = retry("abc").unwrap() else {
            panic!()
        };
        op.sending("s2").unwrap();
        let other = root.clone();
        let join =
            std::thread::spawn(move || begin(&other, "abc", "session.reset", None, &json!({})));
        op.complete(&json!({"session":"s2"})).unwrap();
        assert!(matches!(join.join().unwrap(),Ok(Receipt::Replay(v)) if v["session"]=="s2"));
        assert!(begin(&root, "abc", "session.reset", Some("other"), &json!({})).is_err());
        close(&root, "s2").unwrap();
        assert!(retry("abc").err().unwrap().starts_with("NOT_FOUND"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
