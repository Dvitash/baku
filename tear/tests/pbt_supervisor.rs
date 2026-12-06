//! Native properties over ba-supervisor naming (RS-14).
//!
//!   P-SUP-1  validate_session_id accepts exactly the documented grammar:
//!            1..=SESSION_ID_MAX_LEN bytes, first ASCII alphanumeric, then
//!            [A-Za-z0-9._-].
//!   P-SUP-2  socket_path_for is deterministic, at most MAX_SOCKET_PATH_BYTES, distinct for
//!            distinct (root, session), uses <root>/sockets/<id>.sock while it fits, and the
//!            short /tmp root otherwise.
//!   P-SUP-3  record/log/lock paths live inside the runtime root and differ per session; pool
//!            worker session ids are distinct valid ids.
//!
//! Nothing here starts a daemon: SessionManager::new only creates private directories, and
//! WorkerPool::new/session_id never call ensure().

use ba_protocol::BaConfig;
use ba_supervisor::paths::short_socket_root;
use ba_supervisor::{
    MAX_SOCKET_PATH_BYTES, SESSION_ID_MAX_LEN, SessionManager, WorkerPool, socket_path_for,
    validate_session_id,
};
use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tear_pbt::prelude::*;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ba-tear-pbt-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create per-case temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn path_bytes(path: &Path) -> usize {
    path.as_os_str().as_bytes().len()
}

/// The reference grammar from the validator's contract: 1..=64 bytes, an ASCII alphanumeric
/// first byte, then ASCII alphanumerics or '.', '_' and '-'.
fn reference_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > SESSION_ID_MAX_LEN {
        return false;
    }
    let first_ok = bytes[0].is_ascii_alphanumeric();
    let rest_ok = bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    first_ok && rest_ok
}

/// A mix of valid ids and adversarial near-misses (bad first byte, bad byte, unicode, length).
fn session_id_gen() -> Gen<String> {
    r#gen::one_of(vec![
        r#gen::string().max_len(80),
        r#gen::ascii_printable().max_len(80),
        r#gen::alphanumeric().max_len(70),
        r#gen::alphanumeric()
            .min_len(1)
            .max_len(40)
            .map(|s| format!("-{s}")),
        r#gen::alphanumeric()
            .min_len(1)
            .max_len(40)
            .map(|s| format!(".{s}")),
        r#gen::alphanumeric()
            .min_len(1)
            .max_len(40)
            .map(|s| format!("{s}.")),
        r#gen::alphanumeric()
            .min_len(1)
            .max_len(40)
            .map(|s| format!("{s}/x")),
        r#gen::alphanumeric()
            .min_len(1)
            .max_len(40)
            .map(|s| format!("{s} {s}")),
        r#gen::alphanumeric().min_len(61).max_len(70),
    ])
}

#[tear_pbt::test(profile = "pr")]
fn p_sup_1_validate_session_id() {
    // Exhaustive short alphabet, including the boundary characters.
    let alphabet = ["a", "Z", "0", ".", "-", "_", "/", " ", "é", "\n"];
    for a in alphabet {
        for b in alphabet {
            let id = format!("{a}{b}");
            assert_eq!(
                validate_session_id(&id).is_ok(),
                reference_session_id(&id),
                "P-SUP-1: two-character id {id:?}"
            );
        }
        assert_eq!(
            validate_session_id(a).is_ok(),
            reference_session_id(a),
            "P-SUP-1: one-character id {a:?}"
        );
    }

    property(session_id_gen(), |cx, id| {
        let expected = reference_session_id(&id);
        cx.collect(if id.is_empty() {
            "empty"
        } else if id.len() > SESSION_ID_MAX_LEN {
            "too-long"
        } else if expected {
            "valid"
        } else {
            "invalid"
        });
        assert_eq!(
            validate_session_id(&id).is_ok(),
            expected,
            "P-SUP-1: id {id:?} ({} bytes)",
            id.len()
        );
    })
    .property_id("P-SUP-1")
    .title("validate_session_id accepts exactly the reference grammar")
    .example(String::new())
    .example("a".to_string())
    .example("0abc".to_string())
    .example("a.b_c-D9".to_string())
    .example("-abc".to_string())
    .example(".abc".to_string())
    .example("_abc".to_string())
    .example("abc/def".to_string())
    .example("abc def".to_string())
    .example("abc\n".to_string())
    .example("é".to_string())
    .example("aé".to_string())
    .example("a".repeat(SESSION_ID_MAX_LEN))
    .example("a".repeat(SESSION_ID_MAX_LEN + 1))
    .check();
}

fn root_gen() -> Gen<PathBuf> {
    r#gen::one_of(vec![
        r#gen::alphanumeric()
            .min_len(1)
            .max_len(24)
            .map(|s| PathBuf::from(format!("/tmp/{s}"))),
        r#gen::alphanumeric()
            .min_len(80)
            .max_len(140)
            .map(|s| PathBuf::from(format!("/var/tmp/{s}"))),
        r#gen::alphanumeric()
            .min_len(80)
            .max_len(140)
            .map(|s| PathBuf::from(format!("/tmp/{s}/nested/root"))),
        r#gen::constant(PathBuf::from("/")),
        r#gen::string()
            .max_len(40)
            .map(|s| PathBuf::from(format!("/tmp/r{s}"))),
    ])
}

fn short_session_id_gen() -> Gen<String> {
    r#gen::alphanumeric().min_len(1).max_len(64)
}

#[tear_pbt::test(profile = "pr")]
fn p_sup_2_socket_paths() {
    // Exact length boundary: <root>/sockets/<id>.sock at MAX_SOCKET_PATH_BYTES fits, one byte
    // more falls back to the short root.
    let id = "x".repeat(20);
    let tail = format!("/sockets/{id}.sock");
    let root_at_limit = MAX_SOCKET_PATH_BYTES - tail.len();
    let root = PathBuf::from(format!("/{}", "r".repeat(root_at_limit - 1)));
    assert_eq!(path_bytes(&root), root_at_limit);
    let at_limit = socket_path_for(&root, &id);
    assert_eq!(at_limit, root.join("sockets").join(format!("{id}.sock")));
    assert_eq!(path_bytes(&at_limit), MAX_SOCKET_PATH_BYTES);
    let longer_root = PathBuf::from(format!("/{}", "r".repeat(root_at_limit)));
    let fallback = socket_path_for(&longer_root, &id);
    assert!(
        fallback.starts_with(short_socket_root()),
        "P-SUP-2: one byte over the limit must use the short root"
    );
    assert!(
        path_bytes(&fallback) <= MAX_SOCKET_PATH_BYTES,
        "P-SUP-2: short fallback must fit the socket limit"
    );

    let case = r#gen::tuple((
        root_gen(),
        short_session_id_gen(),
        root_gen(),
        short_session_id_gen(),
    ));
    property(case, |cx, (root_a, id_a, root_b, id_b)| {
        let a = socket_path_for(&root_a, &id_a);
        let a_again = socket_path_for(&root_a, &id_a);
        assert_eq!(
            a, a_again,
            "P-SUP-2: socket_path_for is not deterministic for ({root_a:?}, {id_a:?})"
        );
        assert!(
            path_bytes(&a) <= MAX_SOCKET_PATH_BYTES,
            "P-SUP-2: {a:?} is {} bytes for ({root_a:?}, {id_a:?})",
            path_bytes(&a)
        );

        let b = socket_path_for(&root_b, &id_b);
        if root_a == root_b && id_a == id_b {
            assert_eq!(a, b, "P-SUP-2: equal inputs gave different paths");
        } else {
            assert_ne!(
                a, b,
                "P-SUP-2: distinct inputs ({root_a:?}, {id_a:?}) and ({root_b:?}, {id_b:?}) share {a:?}"
            );
        }

        let candidate = root_a.join("sockets").join(format!("{id_a}.sock"));
        if path_bytes(&candidate) <= MAX_SOCKET_PATH_BYTES {
            assert_eq!(
                a, candidate,
                "P-SUP-2: short path must be <root>/sockets/<id>.sock"
            );
            cx.collect("direct");
        } else {
            assert!(
                a.starts_with(short_socket_root()),
                "P-SUP-2: long root {root_a:?} did not use the short root"
            );
            assert_eq!(
                a.parent(),
                Some(short_socket_root().as_path()),
                "P-SUP-2: fallback must sit directly in the short root"
            );
            assert_eq!(
                a.extension().and_then(|e| e.to_str()),
                Some("sock"),
                "P-SUP-2: fallback must end in .sock"
            );
            cx.collect("short-root");
        }
    })
    .property_id("P-SUP-2")
    .title("socket_path_for is deterministic, bounded, distinct and falls back for long roots")
    .example((
        PathBuf::from(format!("/tmp/{}", "r".repeat(120))),
        "worker-0".to_string(),
        PathBuf::from(format!("/tmp/{}", "r".repeat(121))),
        "worker-0".to_string(),
    ))
    .example((
        PathBuf::from("/tmp/short"),
        "a".to_string(),
        PathBuf::from("/tmp/short"),
        "b".to_string(),
    ))
    .example((
        PathBuf::from("/tmp/short"),
        "a".to_string(),
        PathBuf::from(format!("/var/tmp/{}", "r".repeat(120))),
        "a".to_string(),
    ))
    .check();
}

fn short_valid_id_gen() -> Gen<String> {
    r#gen::alphanumeric().min_len(1).max_len(20)
}

#[tear_pbt::test(profile = "pr")]
fn p_sup_3_manager_paths() {
    let case = r#gen::tuple((short_valid_id_gen(), short_valid_id_gen(), session_id_gen()));
    property(case, |cx, (a, b, arbitrary)| {
        let dir = TempDir::new("manager");
        let manager = SessionManager::new(Some(dir.path().to_path_buf()), BaConfig::default());
        assert!(
            manager.init_error.is_none(),
            "P-SUP-3: runtime directories failed to initialise: {:?}",
            manager.init_error
        );
        let root = manager.runtime_root.clone();

        for id in [&a, &b] {
            let socket = manager.socket_path(id).expect("short id socket path");
            let record = manager.record_path(id).expect("short id record path");
            let log = manager.log_path(id).expect("short id log path");
            let lock = manager.lock_path(id).expect("short id lock path");
            assert_eq!(
                record,
                root.join("sessions").join(format!("{id}.json")),
                "P-SUP-3: record path for {id:?}"
            );
            assert_eq!(
                log,
                root.join("logs").join(format!("{id}.log")),
                "P-SUP-3: log path for {id:?}"
            );
            assert_eq!(
                lock,
                root.join("locks").join(format!("{id}.lock")),
                "P-SUP-3: lock path for {id:?}"
            );
            assert_eq!(
                socket,
                socket_path_for(&root, id),
                "P-SUP-3: socket path for {id:?}"
            );
            for path in [&record, &log, &lock, &socket] {
                assert!(
                    path.starts_with(&root),
                    "P-SUP-3: {path:?} escapes the runtime root {root:?}"
                );
            }
            assert_ne!(record, log, "P-SUP-3: record and log collide for {id:?}");
            assert_ne!(record, lock, "P-SUP-3: record and lock collide for {id:?}");
            assert_ne!(log, lock, "P-SUP-3: log and lock collide for {id:?}");
            assert_ne!(
                socket, record,
                "P-SUP-3: socket and record collide for {id:?}"
            );
        }

        if a != b {
            assert_ne!(
                manager.record_path(&a).unwrap(),
                manager.record_path(&b).unwrap(),
                "P-SUP-3: records collide for {a:?} and {b:?}"
            );
            assert_ne!(
                manager.log_path(&a).unwrap(),
                manager.log_path(&b).unwrap(),
                "P-SUP-3: logs collide for {a:?} and {b:?}"
            );
            assert_ne!(
                manager.lock_path(&a).unwrap(),
                manager.lock_path(&b).unwrap(),
                "P-SUP-3: locks collide for {a:?} and {b:?}"
            );
            assert_ne!(
                manager.socket_path(&a).unwrap(),
                manager.socket_path(&b).unwrap(),
                "P-SUP-3: sockets collide for {a:?} and {b:?}"
            );
            cx.collect("distinct-sessions");
        }

        // Arbitrary ids may be invalid; the helpers must then refuse rather than build a path
        // that could escape the root. Valid ones stay in the root for record/log/lock.
        let valid = validate_session_id(&arbitrary).is_ok();
        if valid {
            for path in [
                manager.record_path(&arbitrary).expect("record path"),
                manager.log_path(&arbitrary).expect("log path"),
                manager.lock_path(&arbitrary).expect("lock path"),
            ] {
                assert!(
                    path.starts_with(&root),
                    "P-SUP-3: {path:?} escapes the runtime root for valid id {arbitrary:?}"
                );
            }
            let socket = manager.socket_path(&arbitrary).expect("socket path");
            assert!(
                path_bytes(&socket) <= MAX_SOCKET_PATH_BYTES,
                "P-SUP-3: socket path for {arbitrary:?} is {} bytes",
                path_bytes(&socket)
            );
        } else {
            assert!(
                manager.socket_path(&arbitrary).is_err(),
                "P-SUP-3: socket for invalid {arbitrary:?}"
            );
            assert!(
                manager.record_path(&arbitrary).is_err(),
                "P-SUP-3: record for invalid {arbitrary:?}"
            );
            assert!(
                manager.log_path(&arbitrary).is_err(),
                "P-SUP-3: log for invalid {arbitrary:?}"
            );
            assert!(
                manager.lock_path(&arbitrary).is_err(),
                "P-SUP-3: lock for invalid {arbitrary:?}"
            );
            cx.collect("rejected-id");
        }
    })
    .property_id("P-SUP-3")
    .title("session record, log, lock and socket paths stay inside the runtime root")
    .check();
}

fn prefix_gen() -> Gen<String> {
    r#gen::one_of(vec![
        r#gen::string().max_len(70),
        r#gen::alphanumeric().max_len(70),
        r#gen::constant(String::new()),
        r#gen::constant("pool".to_string()),
        r#gen::constant("bad prefix/with:stuff".to_string()),
        r#gen::constant("-leading-dash".to_string()),
        r#gen::constant("x".repeat(100)),
    ])
}

#[tear_pbt::test(profile = "pr")]
fn p_sup_3_pool_session_ids() {
    let case = r#gen::tuple((prefix_gen(), r#gen::usize_range(0..=1000)));
    property(case, |cx, (prefix, index)| {
        let dir = TempDir::new("pool");
        let manager = SessionManager::new(Some(dir.path().to_path_buf()), BaConfig::default());
        let pool = WorkerPool::new(manager, 8).with_prefix(&prefix);
        assert!(
            !pool.prefix().is_empty(),
            "P-SUP-3: sanitized prefix is empty"
        );
        let id = pool.session_id(index);
        assert!(
            validate_session_id(&id).is_ok(),
            "P-SUP-3: pool id {id:?} for prefix {prefix:?} is not valid"
        );
        assert_eq!(
            pool.session_id(index),
            id,
            "P-SUP-3: pool id for index {index} is not deterministic"
        );
        assert_ne!(
            pool.session_id(index),
            pool.session_id(index.wrapping_add(1)),
            "P-SUP-3: neighbouring pool ids collide for prefix {prefix:?}"
        );

        let ids: Vec<String> = (0..8).map(|i| pool.session_id(i)).collect();
        let unique: HashSet<&String> = ids.iter().collect();
        assert_eq!(
            unique.len(),
            ids.len(),
            "P-SUP-3: pool ids are not distinct for prefix {prefix:?}: {ids:?}"
        );
        for id in &ids {
            assert!(
                validate_session_id(id).is_ok(),
                "P-SUP-3: pool id {id:?} is not valid for prefix {prefix:?}"
            );
        }
        cx.collect(if prefix.is_empty() {
            "empty-prefix"
        } else if prefix.len() > 48 {
            "long-prefix"
        } else {
            "prefix"
        });
    })
    .property_id("P-SUP-3")
    .title("pool worker session ids are distinct valid ids")
    .example((String::new(), 0))
    .example(("pool".to_string(), 0))
    .example(("bad prefix/with:stuff".to_string(), 7))
    .example(("-leading-dash".to_string(), 3))
    .example(("x".repeat(100), 1000))
    .check();
}
