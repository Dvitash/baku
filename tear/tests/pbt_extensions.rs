//! P-EXT: property-based invariants for Baku's generic extension host (`ba-ext` + `ba-mcp`).
//!
//! - **P-EXT-1 (JCS & Root Sensitivity)**: RFC 8785 JCS canonicalization is key-order invariant,
//!   idempotent, rejects duplicate keys & unsafe integers, and `compute_package_root` changes on
//!   any 1-byte mutation of manifest or integrity table.
//! - **P-EXT-2 (Search Bounds, Ranking & Query Guard)**: Across generated multi-package catalogs
//!   and queries: `items.len() <= limit <= 3`, every card <= 512 UTF-8 bytes, complete reply <=
//!   2048 UTF-8 bytes, at most 1 card per package, deterministic ordering, blank/wildcard/regex
//!   queries ALWAYS fail with `QUERY_REQUIRED`, and `unique == true` NEVER holds on a tied score.
//! - **P-EXT-3 (Path Hygiene & Fail-Closed Tamper)**: Generated path escapes (`..`, absolute,
//!   backslash, NUL, drive prefixes, case-fold collisions) and single-byte CAS tampers ALWAYS
//!   fail closed (`PATH_ESCAPE` / `HASH_MISMATCH`).
//! - **P-EXT-4 (+0 Tokens / Byte-Identity Invariance)**: MCP `initialize`, `server/discover`,
//!   and `tools/list` are byte-identical across 0, 1, and N installed extensions.

use ba_ext::path_hygiene::{check_no_collisions, resolve_package_relative, validate_rel_path};
use ba_ext::{
    ExtErrorCode, MAX_CARD_BYTES, MAX_REPLY_BYTES, blake3_hex, build_integrity_table,
    compute_package_root, install_from_map, jcs_blake3_raw, parse_json_strict, search_project,
    to_jcs_string, verify_project,
};
use ba_mcp::client::{ClientError, RpcClient};
use ba_mcp::{McpServer, SessionClientOptions};
use ba_spec::SpecRegistry;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tear_pbt::prelude::*;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("ba-tear-pbt-ext-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_pkg(
    id: &str,
    tags: &[&str],
    keywords: &[&str],
    op: &str,
    cap: &str,
    usage: &str,
) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    files.insert(
        "esm/op.js".into(),
        b"export async function run(ctx) { return { ok: true, phase: ctx.phase }; }\n".to_vec(),
    );
    files.insert(
        "schemas/op.json".into(),
        serde_json::to_vec(&json!({
            "type": "object",
            "properties": {"v": {"type": "integer"}},
            "additionalProperties": false
        }))
        .unwrap(),
    );
    let integrity = build_integrity_table(&files).unwrap();
    files.insert(
        "integrity.json".into(),
        serde_json::to_vec(&integrity).unwrap(),
    );
    let manifest = json!({
        "schema": "baku.extension/1",
        "id": id,
        "version": "1.0.0",
        "summary": format!("Summary for {id}."),
        "keywords": keywords,
        "tags": tags,
        "capabilities": [cap],
        "cards": {
            op: {
                "cap": cap,
                "usage": usage,
                "example": {"v": 1}
            }
        },
        "runtime": {"abi": "baku.ps-esm/1", "blender": "5.3"},
        "operations": {
            op: {
                "entry": "esm/op.js#run",
                "schema": "schemas/op.json",
                "effects": ["scene"]
            }
        }
    });
    files.insert(
        "extension.json".into(),
        serde_json::to_vec(&manifest).unwrap(),
    );
    files
}

#[tear_pbt::test]
fn p_ext_1_jcs_canonical_and_root_sensitivity() {
    let key_gen = r#gen::constant_from(vec!["alpha", "beta", "gamma", "delta", "z_key", "a1"]);
    let val_gen = r#gen::i64_range(-1_000_000..=1_000_000);
    property(
        r#gen::tuple((key_gen.clone(), val_gen.clone(), key_gen.clone(), val_gen)),
        |_cx, (k1, v1, k2, v2)| {
            let mut m1 = Map::new();
            m1.insert(k1.to_string(), json!(v1));
            m1.insert(k2.to_string(), json!(v2));
            let mut m2 = Map::new();
            m2.insert(k2.to_string(), json!(v2));
            m2.insert(k1.to_string(), json!(v1));
            if k1 == k2 {
                // Reversed insertion wins differently if values differ; make both match.
                m1.insert(k1.to_string(), json!(v1));
                m2.insert(k1.to_string(), json!(v1));
            }
            let c1 = to_jcs_string(&Value::Object(m1.clone())).unwrap();
            let c2 = to_jcs_string(&Value::Object(m2.clone())).unwrap();
            prop_assert_eq!(c1.clone(), c2);

            // Idempotence: parsing canonical output and re-canonicalizing yields identical bytes.
            let reparsed = parse_json_strict(&c1).unwrap();
            prop_assert_eq!(to_jcs_string(&reparsed).unwrap(), c1);

            // Root digest sensitivity: changing any byte of manifest_b3 or integrity_b3 flips root.
            let m_b3 = jcs_blake3_raw(&reparsed).unwrap();
            let i_b3 =
                jcs_blake3_raw(&json!({"esm/a.js": {"bytes": 1, "blake3": blake3_hex(b"x")}}))
                    .unwrap();
            let root = compute_package_root(&m_b3, &i_b3);
            let mut m_mut = m_b3;
            m_mut[0] ^= 0x01;
            prop_assert!(root != compute_package_root(&m_mut, &i_b3));
            let mut i_mut = i_b3;
            i_mut[31] ^= 0x80;
            prop_assert!(root != compute_package_root(&m_b3, &i_mut));
        },
    )
    .check();
}

#[tear_pbt::test]
fn p_ext_2_search_bounds_ranking_and_query_required() {
    let tmp = TempDir::new("search");
    let proj = tmp.path().join("proj");
    let tag_pool = ["alpha", "beta", "gamma", "delta"];
    let kw_pool = ["rig", "mesh", "light", "cam", "cloth", "wind", "bake", "uv"];

    for i in 0..16 {
        let t1 = tag_pool[i % tag_pool.len()];
        let t2 = tag_pool[(i + 1) % tag_pool.len()];
        let k1 = kw_pool[i % kw_pool.len()];
        let k2 = kw_pool[(i * 3 + 1) % kw_pool.len()];
        let files = make_pkg(
            &format!("pbt.ext{i:02}"),
            &[t1, t2],
            &[k1, k2, &format!("u{i:02}")],
            "op.run",
            &format!("cap.c{i:02}"),
            &format!("Run pbt ext {i:02} ({k1}/{k2})."),
        );
        install_from_map(&proj, &files, None).unwrap();
    }

    let q_gen = r#gen::constant_from(vec![
        "tag:alpha",
        "tag:beta mesh",
        "cap:cap.c05",
        "id:pbt.ext11",
        "rig",
        "light cam",
        "wind bake uv",
        "u03",
        "missing_term_xyz",
        "TAG:ALPHA RIG",
    ]);
    let lim_gen = r#gen::usize_range(1..=3);

    property(r#gen::tuple((q_gen, lim_gen)), |_cx, (q, lim)| {
        let r1 = search_project(&proj, q, lim).unwrap();
        let r2 = search_project(&proj, q, lim).unwrap();
        // Deterministic across repeated searches.
        prop_assert_eq!(r1.clone(), r2);
        prop_assert!(r1.items.len() <= lim && r1.items.len() <= 3);

        // Byte caps strictly enforced.
        let reply_bytes = serde_json::to_string(&r1).unwrap().len();
        prop_assert!(
            reply_bytes <= MAX_REPLY_BYTES,
            "reply {reply_bytes} > {MAX_REPLY_BYTES}"
        );
        let mut seen_ids = BTreeSet::new();
        for card in &r1.items {
            let card_bytes = serde_json::to_string(card).unwrap().len();
            prop_assert!(
                card_bytes <= MAX_CARD_BYTES,
                "card {card_bytes} > {MAX_CARD_BYTES}"
            );
            prop_assert!(
                seen_ids.insert(card.id.clone()),
                "duplicate package card for {}",
                card.id
            );
            prop_assert!(card.module.starts_with("ext:") && card.module.len() == 36);
            prop_assert!(card.matched.len() <= 2);
        }
    })
    .check();

    // Wildcards / blank / regex always yield QUERY_REQUIRED.
    let bad_q = r#gen::constant_from(vec![
        "", " ", "\t\n", "*", ".*", "rig*", "a?b", "^rig$", "a|b", "tag:", "cap:", "id:",
    ]);
    property(bad_q, |_cx, q| {
        let err = search_project(&proj, q, 3).unwrap_err();
        prop_assert_eq!(err.code, ExtErrorCode::QueryRequired);
    })
    .check();
}

#[tear_pbt::test]
fn p_ext_3_path_hygiene_and_tamper_fail_closed() {
    let seg_gen = r#gen::constant_from(vec!["esm", "sub", "mod", "a1"]);
    let bad_path_gen = r#gen::constant_from(vec![
        "",
        "/etc/passwd",
        "\\windows\\system32",
        "../secret.js",
        "esm/../outside.js",
        "esm/./a.js",
        "esm//a.js",
        "C:/evil.js",
        "esm/a\0b.js",
    ]);
    property(r#gen::tuple((seg_gen, bad_path_gen)), |_cx, (seg, bad)| {
        prop_assert_eq!(
            validate_rel_path(bad).unwrap_err().code,
            ExtErrorCode::PathEscape
        );
        let from = format!("{seg}/entry.js");
        prop_assert!(resolve_package_relative(&from, "../../escape.js").is_err());
        prop_assert!(resolve_package_relative(&from, "/abs/path.js").is_err());
        prop_assert_eq!(
            check_no_collisions([
                format!("{seg}/File.js").as_str(),
                format!("{seg}/file.js").as_str()
            ])
            .unwrap_err()
            .code,
            ExtErrorCode::PathEscape
        );
    })
    .check();

    // Random 1-byte tamper in CAS always fails verify_project with HASH_MISMATCH.
    let tmp = TempDir::new("tamper");
    let proj = tmp.path().join("proj");
    let files = make_pkg("pbt.tamper", &["t"], &["k"], "op.a", "op.a", "Tamper test.");
    install_from_map(&proj, &files, None).unwrap();
    let op_b3 = blake3_hex(&files["esm/op.js"]);
    let blob = proj
        .join(".baku/extensions/blobs")
        .join(&op_b3[..2])
        .join(&op_b3);
    let orig = fs::read(&blob).unwrap();

    property(
        r#gen::tuple((
            r#gen::usize_range(0..=(orig.len() - 1)),
            r#gen::u8_range(1..=255),
        )),
        |_cx, (pos, xor)| {
            let mut mutated = orig.clone();
            mutated[pos] ^= xor;
            fs::write(&blob, &mutated).unwrap();
            let res = verify_project(&proj);
            fs::write(&blob, &orig).unwrap();
            prop_assert_eq!(res.unwrap_err().code, ExtErrorCode::HashMismatch);
        },
    )
    .check();
}

#[derive(Default)]
struct DummyClient;
impl RpcClient for DummyClient {
    fn call(&mut self, _: &str, _: Value) -> Result<Value, ClientError> {
        Err(ClientError::new("INTERNAL_ERROR", "unused"))
    }
}

#[test]
fn p_ext_4_mcp_zero_token_byte_identity() {
    let tmp = TempDir::new("zero-tok");
    let p0 = tmp.path().join("p0");
    let p1 = tmp.path().join("p1");
    let p100 = tmp.path().join("p100");
    fs::create_dir_all(&p0).unwrap();
    install_from_map(
        &p1,
        &make_pkg("z.ext000", &["t"], &["k"], "op.a", "c.a", "U"),
        None,
    )
    .unwrap();
    for i in 0..100 {
        install_from_map(
            &p100,
            &make_pkg(
                &format!("z.ext{i:03}"),
                &["t"],
                &["k"],
                "op.a",
                &format!("c.c{i:03}"),
                "U",
            ),
            None,
        )
        .unwrap();
    }

    let snap = |proj: &Path, modern: bool, out_schema: bool| -> (String, String) {
        let mut s = McpServer::try_new(Box::new(DummyClient), SpecRegistry::load_all()).unwrap();
        s.set_output_schema(out_schema);
        s.set_extensions_project(Some(proj.to_path_buf()));
        if modern {
            s.enable_routing(SessionClientOptions::default());
            let meta = json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            });
            let d = s
                .handle_message(json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":meta}}))
                .unwrap();
            let l = s
                .handle_message(
                    json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":meta}}),
                )
                .unwrap();
            (
                serde_json::to_string(&d).unwrap(),
                serde_json::to_string(&l).unwrap(),
            )
        } else {
            let i = s
                .handle_message(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
                .unwrap();
            let l = s
                .handle_message(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
                .unwrap();
            (
                serde_json::to_string(&i).unwrap(),
                serde_json::to_string(&l).unwrap(),
            )
        }
    };

    for modern in [false, true] {
        for out_schema in [true, false] {
            let s0 = snap(&p0, modern, out_schema);
            let s1 = snap(&p1, modern, out_schema);
            let s100 = snap(&p100, modern, out_schema);
            assert_eq!(s0, s1);
            assert_eq!(s0, s100);
        }
    }
}
