# Baku Extensions Host (`feat/baku-extensions`) — Design & Proof

Pure-Rust, domain-agnostic, 1-turn searchable extensions host for Baku (`baku.extension/1`).
Zero Blender C++ patch changes (`patches/` untouched), zero Python/Node/Bun dependencies, zero `libbaku.so` linkage in `ba` CLI.

## 1. Architecture Overview

| Layer | Crate / Files | Responsibility |
|---|---|---|
| Core package, crypto, lock, index & runtime pin resolver | `crates/ba-ext` | RFC 8785 JCS + BLAKE3 package identity, strict manifest/integrity/ESM-DAG verification, safe pure-Rust `.tar`/`.tar.gz` reader, `baku.extensions.lock` + CAS blob store, offline inverted index, `ext:<32hex>` selector resolver |
| Turn-1 discovery cue & static guide | `crates/ba-spec/src/guide.md`, `tests/turn1_cues.rs` | Single domain-agnostic Turn-1 nudge in `MCP primer` + static `extensions` topic section before `CLI` |
| MCP local discovery & deep help | `crates/ba-mcp/src/{tools,server,stdio}.rs`, `tests/extensions_mcp.rs` | `ba_describe` `query` param + `extensions` topic local dispatch; optional `ba_describe {command: hit.module, full: true}`; `+0` tokens per installed extension |
| Psychoscript ESM runtime | `crates/ba-commands/src/handlers/{script_modules,script}.rs`, `crates/ba-commands/src/state.rs`, `tests/extensions_e2e.rs` | `ext:<32hex>` pin resolver before `module_paths` (never falls back), digest-keyed compiled cache `(pkg, rel, blob_b3, abi)`, two-phase `plan` -> `apply` host facade, `ba.extensions.{list,describe,load,use}` |
| Generic CLI | `crates/ba-cli/src/{args,main,extension_cmd,registry_cmds}.rs`, `tests/extension_cli.rs` | `ba extension install\|list\|describe\|verify\|remove` and `ba mcp --extensions <dir>` |
| PBT & MBT | `tear/tests/{pbt_extensions,mbt_extensions}.rs`, `tear/Cargo.toml` | Property-based invariants (`P-EXT-1..4`) and randomized lifecycle state-machine (`M-EXT`) |

## 2. Cryptographic Identity, Lockfile & Confinement

- **Canonical identity (`crates/ba-ext/src/jcs.rs`)**:
  - Strict JSON parser rejects duplicate object keys, non-finite floats, and unsafe integers outside `[-(2^53 - 1), 2^53 - 1]`.
  - RFC 8785 JCS canonicalization sorts object keys by UTF-16 code units.
  - `manifest_b3 = BLAKE3(JCS(extension.json))`, `integrity_b3 = BLAKE3(JCS(integrity.json))`.
  - Canonical root digest: `pkg = BLAKE3("baku.extension/1\0" || raw32(manifest_b3) || raw32(integrity_b3))`.
- **Fail-closed verification (`crates/ba-ext/src/{manifest,archive,path_hygiene,esm_scan,lock}.rs`)**:
  - Rejects symlinks, hardlinks, device nodes, absolute paths, `..` traversal, backslashes, NUL bytes, Windows drive prefixes, and case-fold / Unicode NFKC path collisions.
  - Scans all package ESM files at install/verify time; rejects undeclared imports, non-literal dynamic `import(expr)`, import cycles, and cross-operation module leakage outside `needs`/`optional`.
  - `baku.extensions.lock` atomically pins `{id, version, pkg, manifest_b3, integrity_b3, asset_roots, grants}` and lock `generation` after staging verified blobs in `<project>/.baku/extensions/blobs/` and writing the immutable index generation `<project>/.baku/extensions/index/gen-<N>.json`.
  - Re-checks lock generation, full BLAKE3 root, ABI, and grants on every `import("ext:<32hex>")` and `submit(input)` call—even on compiled bytecode cache hits (`INDEX_CHANGED` on stale selector, `CAPABILITY_MISSING` on revoked grant, `HASH_MISMATCH` on tampered blob).

## 3. 1-Turn Search & Token Budget Proof

Measured on the **actual wire JSON** emitted by `ba mcp` (`initialize` + `tools/list`) using `o200k_base` (`tiktoken`):

| Surface | Baseline (`0.6.1` / `origin/dev`) | `feat/baku-extensions` | Delta (o200k) |
|---|---:|---:|---:|
| `initialize.instructions` (MCP primer) | 795 | 824 | **+29** |
| `ba_describe` tool definition | 298 | 299 | **+1** |
| Full `tools/list` | 12,279 | 12,280 | **+1** |
| Slim `--no-output-schema` `tools/list` | 6,599 | 6,600 | **+1** |
| **Total startup (`instructions + full tools/list`)** | **13,074** | **13,104** | **+30** |
| **Total startup (`instructions + slim tools/list`)** | **7,394** | **7,424** | **+30** |
| **Per installed extension (0 vs 1 vs 100)** | — | **Byte-identical** | **+0** |

Byte-identity across **0, 1, and 100 installed extensions** is asserted for both legacy (`initialize` + `tools/list`) and stateless (`server/discover` + `tools/list`) MCP modes, with and without `outputSchema`, in both `crates/ba-mcp/tests/extensions_mcp.rs` and `tear/tests/pbt_extensions.rs`.

Search invariants enforced at index and query time:
- `ba_describe {topic: "extensions"}` without `query`: static usage only (zero disk scan).
- Blank, whitespace-only, wildcard (`*`, `?`, `.*`), regex, empty filter, >160B, or >12-term queries: `QUERY_REQUIRED` (never dumps full catalog).
- `tag:x`, `cap:x`, `id:x` exact intersections + NFKC/case-fold compound+split free-text scoring; top 3 max (`1 <= k <= 3`), best operation per package, deterministic tie-break (`unique: false` on ties), `<= 512` UTF-8 bytes/card, `<= 2048` UTF-8 bytes complete reply.
- Host-owned immutable card templates (`const {submit}=await import(params.module)` / `return await submit(params.input)`) + `ba.extensions.use(params)` resolving the exact same verified loader.

## 4. Verification Summary

- `cargo fmt --all -- --check` & `tear`: PASS
- `./tools/check-old-name.sh`: PASS
- `cargo clippy --workspace --all-targets -- -D warnings`: PASS
- `cargo clippy -p ba-commands --features script --all-targets -- -D warnings`: PASS
- `cargo clippy --manifest-path tear/Cargo.toml --all-targets -- -D warnings`: PASS
- `cargo clippy --target x86_64-pc-windows-gnu --workspace --all-targets -- -D warnings`: PASS
- `patches/` diff against `origin/dev`: empty (zero C++ patch changes)
- `ba` CLI binary `ldd`: zero `libbaku.so` linkage
- Workspace tests (`ba-ext`, `ba-protocol`, `ba-spec`, `ba-imaging`, `ba-supervisor`, `ba-mcp`, `ba-cli`): **491 passed, 0 failed** (3 ignored)
- Blender 5.3 + Psychoscript tests (`ba-commands --features script`: `extensions_e2e`, `script_modules`, `script_run`, `spec_contract`): **31 passed, 0 failed**
- `tear` full PBT/MBT suite (`cargo test --locked --manifest-path tear/Cargo.toml`): **78 passed, 0 failed** (including `pbt_extensions` 4/4 and `mbt_extensions` 1/1)