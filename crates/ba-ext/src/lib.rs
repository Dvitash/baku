//! `ba-ext`: Baku's generic, domain-agnostic, 1-turn searchable extensions host.
//!
//! Pure Rust, zero Blender dependency, fail-closed integrity and confinement:
//! - RFC 8785 JCS + BLAKE3 canonical package identity (`baku.extension/1\0 || manifest_b3 || integrity_b3`)
//! - Project lockfile (`baku.extensions.lock`) with CAS blob store and atomic generations
//! - Offline inverted index with precomputed <=512B cards, exact `tag:`/`cap:`/`id:` filters,
//!   ranked free-text search, `QUERY_REQUIRED` guard (never dumps full catalog), <=2 KiB replies
//! - Verified Psychoscript ESM pin resolver (`ext:<32hex>`) enforcing closed per-operation
//!   import graphs, grant checks even on compiled cache hits, and `INDEX_CHANGED` fencing

pub mod archive;
pub mod error;
pub mod esm_scan;
pub mod index;
pub mod jcs;
pub mod lock;
pub mod manifest;
pub mod path_hygiene;
pub mod runtime;
pub mod semver;

pub use error::{ExtError, ExtErrorCode, ExtResult};
pub use index::{
    DEEP_HELP_HINT, ExtensionIndex, HOST_ENTRYPOINT_TEMPLATE, HOST_IMPORT_TEMPLATE,
    MAX_DEEP_HELP_BYTES, MAX_QUERY_BYTES, MAX_QUERY_TERMS, MAX_REPLY_BYTES, MAX_SEARCH_LIMIT,
    SearchCard, SearchReply, describe_extension, describe_selector, search_project, validate_query,
    validate_selector_syntax,
};
pub use jcs::{
    PACKAGE_ROOT_DOMAIN, blake3_hex, blake3_raw, compute_package_root, compute_package_root_hex,
    jcs_blake3_hex, jcs_blake3_raw, parse_json_strict, to_jcs_string,
};
pub use lock::{
    ENV_EXTENSIONS_PROJECT, InstallReceipt, LOCKFILE_NAME, LOCKFILE_SCHEMA, LockedAsset,
    LockedExtension, Lockfile, RemoveReceipt, VerifyReceipt, build_integrity_table, install,
    install_from_map, load_lockfile, remove, set_grants, verify_project, write_blob,
};
pub use manifest::{
    AssetSpec, EXTENSION_SCHEMA, ExtensionManifest, HOST_BLENDER_VERSION, HOST_RUNTIME_ABI,
    IntegrityEntry, IntegrityTable, KNOWN_EFFECTS, MAX_CARD_BYTES, OperationCardSpec,
    OperationSpec, QuickstartSpec, RuntimeSpec, validate_json_schema,
};
pub use runtime::{
    EXT_FILE_PREFIX, ResolvedOperation, current_selectors, parse_ext_file_id,
    resolve_ext_relative_import, resolve_selector,
};

use std::path::PathBuf;

/// Resolve the bound extensions project directory from an explicit path or `BAKU_EXTENSIONS_PROJECT`.
pub fn env_extensions_project() -> Option<PathBuf> {
    std::env::var_os(ENV_EXTENSIONS_PROJECT)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}
