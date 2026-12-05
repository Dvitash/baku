//! Rust-cached RNA / operator / node-socket search oracle (`schema.search`, `schema.describe`).
//!
//! The oracle index, tokenising, ranking, kind detection, suggestions, caching and
//! payload assembly are pure Rust. Blender exposes no C enumeration for RNA/operator
//! registries yet, so the temporary adapter below only extracts raw API facts; every
//! agent-visible decision is made here.
//!
//! SHIM_TODO(ba_schema_introspect_json: int32_t ba_schema_introspect_json(const char *request_json, char **out_json))
//! walks the RNA struct registry, operator registry and node registration directly in
//! ba_shim.cc and returns the same raw facts, removing the temporary Python adapter.
//! TEMP_PY_ADAPTER: adapter_introspect is the only call site of the temporary
//! ba_python_exec introspection shim in this module.

use crate::handlers::python::shim_value;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

const KIND_STRUCT: &str = "struct";
const KIND_OPERATOR: &str = "operator";
const KIND_SHADER_NODE: &str = "shader_node";
const KIND_GEOMETRY_NODE: &str = "geometry_node";
const KIND_COMPOSITOR_NODE: &str = "compositor_node";
const KIND_FUNCTION_NODE: &str = "function_node";
const KIND_MODIFIER: &str = "modifier";
const KIND_CONSTRAINT: &str = "constraint";

const ALL_KINDS: [&str; 8] = [
    KIND_STRUCT,
    KIND_OPERATOR,
    KIND_SHADER_NODE,
    KIND_GEOMETRY_NODE,
    KIND_COMPOSITOR_NODE,
    KIND_FUNCTION_NODE,
    KIND_MODIFIER,
    KIND_CONSTRAINT,
];
const NODE_KINDS: [&str; 4] = [
    KIND_SHADER_NODE,
    KIND_GEOMETRY_NODE,
    KIND_COMPOSITOR_NODE,
    KIND_FUNCTION_NODE,
];

const DESCRIPTION_PREVIEW: usize = 240;
const SOCKET_PREVIEW: usize = 8;
const INDEX_TIMEOUT_MS: i64 = 180_000;
const DESCRIBE_TIMEOUT_MS: i64 = 120_000;

// SHIM_TODO(ba_schema_introspect_json: int32_t ba_schema_introspect_json(const char *request_json, char **out_json))
// TEMP_PY_ADAPTER
fn adapter_introspect(
    engine: &BlenderEngine,
    request: Value,
    timeout_ms: i64,
) -> Result<Value, CommandError> {
    shim_value(
        engine,
        SCHEMA_ADAPTER_SHIM,
        request,
        "<schema.adapter>",
        "schema introspection",
        timeout_ms,
    )
}

fn is_node_kind(kind: &str) -> bool {
    NODE_KINDS.contains(&kind)
}

fn node_kind_static(kind: &str) -> &'static str {
    match kind {
        KIND_SHADER_NODE => KIND_SHADER_NODE,
        KIND_GEOMETRY_NODE => KIND_GEOMETRY_NODE,
        KIND_COMPOSITOR_NODE => KIND_COMPOSITOR_NODE,
        KIND_FUNCTION_NODE => KIND_FUNCTION_NODE,
        _ => KIND_STRUCT,
    }
}

fn kind_from_node(raw: &RawNode) -> &'static str {
    node_kind_static(&raw.kind)
}

#[derive(Debug, Clone, Deserialize)]
struct RawStruct {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RawOperator {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    headless_safe: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct RawNode {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    outputs: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawIndex {
    #[serde(default)]
    blender_version: String,
    #[serde(default)]
    structs: BTreeMap<String, RawStruct>,
    #[serde(default)]
    operators: BTreeMap<String, RawOperator>,
    #[serde(default)]
    nodes: BTreeMap<String, RawNode>,
    #[serde(default)]
    modifiers: Vec<String>,
    #[serde(default)]
    constraints: Vec<String>,
}

#[derive(Debug)]
struct Entry {
    kind: &'static str,
    id: String,
    name: String,
    description: String,
    id_lower: String,
    name_lower: String,
    haystack: String,
    headless_safe: Option<bool>,
    inputs: Vec<String>,
    outputs: Vec<String>,
}

#[derive(Debug)]
struct OracleIndex {
    blender_version: String,
    entries: Vec<Entry>,
    operators: BTreeMap<String, RawOperator>,
    nodes: BTreeMap<String, RawNode>,
    structs: BTreeMap<String, RawStruct>,
    modifiers: BTreeSet<String>,
    constraints: BTreeSet<String>,
    postings: HashMap<u32, Vec<u32>>,
}

fn trigram_key(window: &[u8]) -> u32 {
    ((window[0] as u32) << 16) | ((window[1] as u32) << 8) | window[2] as u32
}

impl OracleIndex {
    fn new(raw: RawIndex) -> Self {
        let modifiers: BTreeSet<String> = raw.modifiers.iter().cloned().collect();
        let constraints: BTreeSet<String> = raw.constraints.iter().cloned().collect();
        let mut entries = Vec::with_capacity(raw.structs.len() + raw.operators.len());

        for (id, info) in &raw.structs {
            let kind = if let Some(node) = raw.nodes.get(id) {
                kind_from_node(node)
            } else if modifiers.contains(id) {
                KIND_MODIFIER
            } else if constraints.contains(id) {
                KIND_CONSTRAINT
            } else {
                KIND_STRUCT
            };
            let (inputs, outputs) = raw
                .nodes
                .get(id)
                .map(|node| (node.inputs.clone(), node.outputs.clone()))
                .unwrap_or_default();
            entries.push(Entry {
                kind,
                id: id.clone(),
                name: info.name.clone(),
                description: info.description.clone(),
                id_lower: id.to_lowercase(),
                name_lower: info.name.to_lowercase(),
                haystack: format!("{} {} {}", id, info.name, info.description).to_lowercase(),
                headless_safe: None,
                inputs,
                outputs,
            });
        }
        for (id, info) in &raw.operators {
            entries.push(Entry {
                kind: KIND_OPERATOR,
                id: id.clone(),
                name: info.name.clone(),
                description: info.description.clone(),
                id_lower: id.to_lowercase(),
                name_lower: info.name.to_lowercase(),
                haystack: format!("{} {} {}", id, info.name, info.description).to_lowercase(),
                headless_safe: Some(info.headless_safe),
                inputs: Vec::new(),
                outputs: Vec::new(),
            });
        }

        let mut postings: HashMap<u32, Vec<u32>> = HashMap::new();
        for (idx, entry) in entries.iter().enumerate() {
            let bytes = entry.haystack.as_bytes();
            if bytes.len() < 3 {
                continue;
            }
            for window in bytes.windows(3) {
                postings
                    .entry(trigram_key(window))
                    .or_default()
                    .push(idx as u32);
            }
        }

        Self {
            blender_version: raw.blender_version,
            entries,
            operators: raw.operators,
            nodes: raw.nodes,
            structs: raw.structs,
            modifiers,
            constraints,
            postings,
        }
    }

    fn candidates(&self, tokens: &[String]) -> Vec<u32> {
        let mut smallest: Option<&Vec<u32>> = None;
        let mut used_postings = false;
        for token in tokens {
            let bytes = token.as_bytes();
            if bytes.len() < 3 {
                continue;
            }
            for window in bytes.windows(3) {
                let Some(list) = self.postings.get(&trigram_key(window)) else {
                    return Vec::new();
                };
                used_postings = true;
                if smallest.is_none_or(|current| list.len() < current.len()) {
                    smallest = Some(list);
                }
            }
        }
        match (used_postings, smallest) {
            (true, Some(list)) => list.clone(),
            _ => (0..self.entries.len() as u32).collect(),
        }
    }

    fn search(
        &self,
        tokens: &[String],
        category: &str,
        headless_only: bool,
        limit: usize,
    ) -> (usize, Vec<Value>) {
        let query_lower = tokens.join(" ");
        let candidates = self.candidates(tokens);
        let mut ranked: Vec<(f64, &Entry)> = Vec::new();
        for idx in candidates {
            let entry = &self.entries[idx as usize];
            if category != "all" && entry.kind != category {
                continue;
            }
            if headless_only && entry.kind == KIND_OPERATOR && entry.headless_safe != Some(true) {
                continue;
            }
            if let Some(score) = score_entry(entry, &query_lower, tokens) {
                ranked.push((score, entry));
            }
        }
        ranked.sort_by(|(sa, a), (sb, b)| {
            sb.partial_cmp(sa)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.len().cmp(&b.id.len()))
                .then_with(|| a.id.cmp(&b.id))
        });
        let total = ranked.len();
        let items = ranked
            .into_iter()
            .take(limit)
            .map(|(_, entry)| search_item(entry))
            .collect();
        (total, items)
    }
}

fn score_entry(entry: &Entry, query_lower: &str, tokens: &[String]) -> Option<f64> {
    if !tokens.iter().all(|token| entry.haystack.contains(token)) {
        return None;
    }
    let identifier = entry.id_lower.as_str();
    let name = entry.name_lower.as_str();
    let mut score = if identifier == query_lower {
        1000.0
    } else if identifier.starts_with(query_lower) {
        850.0
    } else if name == query_lower {
        800.0
    } else if name.starts_with(query_lower) {
        720.0
    } else if identifier.contains(query_lower) {
        600.0
    } else if name.contains(query_lower) {
        520.0
    } else {
        260.0
    };
    for token in tokens {
        if identifier == token || identifier.ends_with(&format!(".{}", token)) {
            score += 60.0;
        } else if identifier.starts_with(token) {
            score += 45.0;
        } else if identifier.contains(token) {
            score += 15.0;
        }
        if name.starts_with(token) {
            score += 30.0;
        } else if name.contains(token) {
            score += 12.0;
        }
    }
    Some(score - identifier.len() as f64 * 0.01)
}

fn description_preview(description: &str) -> String {
    if description.chars().count() <= DESCRIPTION_PREVIEW {
        return description.to_string();
    }
    let mut out: String = description.chars().take(DESCRIPTION_PREVIEW - 3).collect();
    out.truncate(out.trim_end().len());
    out.push_str("...");
    out
}

fn search_item(entry: &Entry) -> Value {
    let mut item = json!({
        "kind": entry.kind,
        "id": entry.id,
        "name": entry.name,
        "description": description_preview(&entry.description),
    });
    if entry.kind == KIND_OPERATOR {
        item["headless_safe"] = json!(entry.headless_safe.unwrap_or(false));
    } else if is_node_kind(entry.kind) {
        item["sockets_preview"] = json!({
            "inputs": entry.inputs.iter().take(SOCKET_PREVIEW).cloned().collect::<Vec<_>>(),
            "outputs": entry.outputs.iter().take(SOCKET_PREVIEW).cloned().collect::<Vec<_>>(),
        });
    }
    item
}

fn tokenize(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_lowercase)
        .collect()
}

struct OracleCache {
    index: Option<Arc<OracleIndex>>,
    describes: HashMap<String, Value>,
}

fn cache() -> &'static Mutex<OracleCache> {
    static CACHE: OnceLock<Mutex<OracleCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(OracleCache {
            index: None,
            describes: HashMap::new(),
        })
    })
}

fn lock_cache() -> std::sync::MutexGuard<'static, OracleCache> {
    cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn load_index(ctx: &mut CommandContext<'_>) -> Result<(Arc<OracleIndex>, f64, bool), CommandError> {
    if let Some(index) = lock_cache().index.clone() {
        return Ok((index, 0.0, true));
    }
    let started = Instant::now();
    let raw = adapter_introspect(ctx.engine, json!({"op": "index"}), INDEX_TIMEOUT_MS)?;
    let parsed: RawIndex = serde_json::from_value(raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("schema introspection returned an unexpected shape: {}", e),
        )
        .with_details(json!({"shim": "ba_schema_introspect_json"}))
    })?;
    let build_ms = started.elapsed().as_secs_f64() * 1000.0;
    let index = Arc::new(OracleIndex::new(parsed));
    lock_cache().index = Some(index.clone());
    ctx.state.oracle_cache = Some(json!({
        "built": true,
        "blender_version": index.blender_version,
        "build_ms": (build_ms * 1000.0).round() / 1000.0,
        "entries": index.entries.len(),
        "operators": index.operators.len(),
        "nodes": index.nodes.len(),
        "structs": index.structs.len(),
        "modifiers": index.modifiers.len(),
        "constraints": index.constraints.len(),
    }));
    Ok((index, build_ms, false))
}

pub fn handle_search(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    let tokens = tokenize(query);
    if tokens.is_empty() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "query must contain at least one letter or digit",
        )
        .with_hint("Example: {\"query\": \"Principled\"} or {\"query\": \"displace\", \"category\": \"modifier\"}."));
    }
    let category = params
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("all");
    if category != "all" && !ALL_KINDS.contains(&category) {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("Unknown category '{}'", category),
        )
        .with_hint(format!("Use one of: all, {}", ALL_KINDS.join(", "))));
    }
    let headless_only = params
        .get("headless_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 20,
        Some(value) => match value.as_u64() {
            Some(n) if (1..=100).contains(&n) => n as usize,
            _ => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "limit must be an integer between 1 and 100",
                )
                .with_hint(
                    "Start with the default 20; raise it only when you need a broader survey.",
                ));
            }
        },
    };

    let (index, build_ms, cached) = load_index(ctx)?;
    let (total_matches, items) = index.search(&tokens, category, headless_only, limit);
    Ok(json!({
        "query": query,
        "category": category,
        "total_matches": total_matches,
        "index_build_ms": (build_ms * 1000.0).round() / 1000.0,
        "index_cached": cached,
        "blender_version": index.blender_version,
        "items": items,
    }))
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn pool_for<'a>(index: &'a OracleIndex, kind: Option<&str>) -> Vec<(&'a str, &'static str)> {
    let mut pool = Vec::new();
    match kind {
        Some(KIND_OPERATOR) => {
            pool.extend(
                index
                    .operators
                    .keys()
                    .map(|id| (id.as_str(), KIND_OPERATOR)),
            );
        }
        Some(node_kind) if is_node_kind(node_kind) => {
            pool.extend(
                index
                    .nodes
                    .iter()
                    .filter(|(_, node)| node.kind == node_kind)
                    .map(|(id, _)| (id.as_str(), node_kind_static(node_kind))),
            );
        }
        Some(KIND_MODIFIER) => {
            pool.extend(
                index
                    .modifiers
                    .iter()
                    .map(|id| (id.as_str(), KIND_MODIFIER)),
            );
        }
        Some(KIND_CONSTRAINT) => {
            pool.extend(
                index
                    .constraints
                    .iter()
                    .map(|id| (id.as_str(), KIND_CONSTRAINT)),
            );
        }
        Some(KIND_STRUCT) => {
            pool.extend(index.structs.keys().map(|id| (id.as_str(), KIND_STRUCT)));
        }
        _ => {
            pool.extend(
                index
                    .operators
                    .keys()
                    .map(|id| (id.as_str(), KIND_OPERATOR)),
            );
            pool.extend(
                index
                    .nodes
                    .iter()
                    .map(|(id, node)| (id.as_str(), kind_from_node(node))),
            );
            pool.extend(
                index
                    .modifiers
                    .iter()
                    .map(|id| (id.as_str(), KIND_MODIFIER)),
            );
            pool.extend(
                index
                    .constraints
                    .iter()
                    .map(|id| (id.as_str(), KIND_CONSTRAINT)),
            );
            pool.extend(index.structs.keys().map(|id| (id.as_str(), KIND_STRUCT)));
        }
    }
    pool
}

fn resolve(
    index: &OracleIndex,
    identifier: &str,
    kind: Option<&str>,
) -> Option<(String, &'static str)> {
    let pool = pool_for(index, kind);
    if let Some((id, resolved_kind)) = pool.iter().find(|(id, _)| *id == identifier) {
        return Some(((*id).to_string(), *resolved_kind));
    }
    let lowered = identifier.to_lowercase();
    let mut matches: Vec<(&str, &'static str)> = pool
        .into_iter()
        .filter(|(id, _)| id.to_lowercase() == lowered)
        .collect();
    matches.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(b.0)));
    matches
        .first()
        .map(|(id, resolved_kind)| ((*id).to_string(), *resolved_kind))
}

fn suggestions(index: &OracleIndex, identifier: &str, kind: Option<&str>) -> Vec<String> {
    let pool = pool_for(index, kind);
    let lowered = identifier.to_lowercase();
    let threshold = (identifier.chars().count() / 2).max(3);
    let mut scored: Vec<(usize, &str)> = Vec::new();
    for (id, _) in pool {
        let candidate = id.to_lowercase();
        let distance = if candidate == lowered {
            0
        } else if candidate.contains(&lowered) || lowered.contains(&candidate) {
            1
        } else {
            levenshtein(&lowered, &candidate)
        };
        if distance <= threshold {
            scored.push((distance, id));
        }
    }
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(b.1))
    });
    scored
        .into_iter()
        .take(8)
        .map(|(_, id)| id.to_string())
        .collect()
}

fn not_found(index: &OracleIndex, identifier: &str, kind: Option<&str>) -> CommandError {
    let detected = resolve(index, identifier, None).map(|(_, resolved)| resolved);
    let suggestions = suggestions(index, identifier, kind);
    let mut error = CommandError::new(
        ErrorCode::NotFound,
        format!("No {} named '{}'", kind.unwrap_or("API item"), identifier),
    )
    .with_hint("Call schema.search first to discover exact identifiers, then schema.describe.")
    .with_details(json!({
        "id": identifier,
        "kind": kind,
        "detected_kind": detected,
        "suggestions": suggestions,
    }));
    if let Some(detected) = detected {
        error.message = format!(
            "No {} named '{}' (it exists as a {})",
            kind.unwrap_or("API item"),
            identifier,
            detected
        );
    }
    error
}

fn text(raw: &Value, key: &str) -> String {
    raw.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn flag(raw: &Value, key: &str) -> bool {
    raw.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn nullable(raw: &Value, key: &str) -> Value {
    raw.get(key).cloned().unwrap_or(Value::Null)
}

fn assemble_property(raw: &Value) -> Value {
    let mut out = json!({
        "name": text(raw, "name"),
        "type": text(raw, "type"),
        "subtype": text(raw, "subtype"),
        "description": text(raw, "description"),
        "readonly": flag(raw, "readonly"),
        "animatable": flag(raw, "animatable"),
        "required": flag(raw, "required"),
        "inherited_from": nullable(raw, "inherited_from"),
    });
    for key in [
        "min",
        "max",
        "hard_min",
        "hard_max",
        "enum",
        "default",
        "fixed_type",
    ] {
        if let Some(value) = raw.get(key) {
            out[key] = value.clone();
        }
    }
    if let Some(length) = raw.get("array_length").and_then(Value::as_u64) {
        if length > 1 {
            out["array_length"] = json!(length);
        }
    }
    out
}

fn assemble_function(raw: &Value) -> Value {
    let parameters: Vec<Value> = raw
        .get("parameters")
        .and_then(Value::as_array)
        .map(|parameters| {
            parameters
                .iter()
                .map(|parameter| {
                    json!({
                        "name": text(parameter, "name"),
                        "type": text(parameter, "type"),
                        "required": flag(parameter, "required"),
                        "output": flag(parameter, "output"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "name": text(raw, "name"),
        "description": text(raw, "description"),
        "parameters": parameters,
    })
}

fn assemble_socket(raw: &Value) -> Value {
    let mut out = json!({
        "name": text(raw, "name"),
        "identifier": text(raw, "identifier"),
        "type": text(raw, "type"),
    });
    for key in [
        "default_value",
        "is_multi_input",
        "enabled",
        "is_unavailable",
    ] {
        if let Some(value) = raw.get(key) {
            out[key] = value.clone();
        }
    }
    out
}

fn struct_payload(raw: &Value, kind: &str) -> Value {
    let properties: Vec<Value> = raw
        .get("properties")
        .and_then(Value::as_array)
        .map(|properties| properties.iter().map(assemble_property).collect())
        .unwrap_or_default();
    let functions: Vec<Value> = raw
        .get("functions")
        .and_then(Value::as_array)
        .map(|functions| functions.iter().map(assemble_function).collect())
        .unwrap_or_default();
    json!({
        "kind": kind,
        "id": text(raw, "id"),
        "name": text(raw, "name"),
        "description": text(raw, "description"),
        "blender_version": text(raw, "blender_version"),
        "base": nullable(raw, "base"),
        "properties": properties,
        "functions": functions,
    })
}

fn operator_payload(raw: &Value) -> Value {
    let parameters: Vec<Value> = raw
        .get("parameters")
        .and_then(Value::as_array)
        .map(|parameters| parameters.iter().map(assemble_property).collect())
        .unwrap_or_default();
    json!({
        "kind": KIND_OPERATOR,
        "id": text(raw, "id"),
        "name": text(raw, "name"),
        "description": text(raw, "description"),
        "blender_version": text(raw, "blender_version"),
        "base": Value::Null,
        "headless_safe": flag(raw, "headless_safe"),
        "poll_error": nullable(raw, "poll_error"),
        "parameters": parameters,
    })
}

fn node_payload(raw: &Value, kind: &str) -> Value {
    let inputs: Vec<Value> = raw
        .get("inputs")
        .and_then(Value::as_array)
        .map(|sockets| sockets.iter().map(assemble_socket).collect())
        .unwrap_or_default();
    let outputs: Vec<Value> = raw
        .get("outputs")
        .and_then(Value::as_array)
        .map(|sockets| sockets.iter().map(assemble_socket).collect())
        .unwrap_or_default();
    let properties: Vec<Value> = raw
        .get("properties")
        .and_then(Value::as_array)
        .map(|properties| properties.iter().map(assemble_property).collect())
        .unwrap_or_default();
    json!({
        "kind": kind,
        "id": text(raw, "id"),
        "name": text(raw, "name"),
        "description": text(raw, "description"),
        "blender_version": text(raw, "blender_version"),
        "base": nullable(raw, "base"),
        "inputs": inputs,
        "outputs": outputs,
        "properties": properties,
    })
}

pub fn handle_describe(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let identifier = params.get("id").and_then(Value::as_str).unwrap_or("");
    if identifier.trim().is_empty() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "id must be a non-empty RNA struct, operator, node, modifier or constraint identifier",
        )
        .with_hint("Use schema.search to find one, e.g. {\"id\": \"ShaderNodeBsdfPrincipled\"}."));
    }
    let requested_kind = match params.get("kind") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_str() {
            Some(kind) if ALL_KINDS.contains(&kind) => Some(kind),
            _ => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    "kind must be one of the schema oracle kinds",
                )
                .with_hint(format!("Use one of: {}", ALL_KINDS.join(", "))));
            }
        },
    };

    let (index, _, _) = load_index(ctx)?;
    let Some((resolved_id, kind)) = resolve(&index, identifier, requested_kind) else {
        return Err(not_found(&index, identifier, requested_kind));
    };
    let cache_key = format!("{}:{}", kind, resolved_id);
    if let Some(payload) = lock_cache().describes.get(&cache_key).cloned() {
        return Ok(payload);
    }

    let raw = adapter_introspect(
        ctx.engine,
        json!({"op": "describe", "id": resolved_id, "kind": kind}),
        DESCRIBE_TIMEOUT_MS,
    )?;
    if !raw.is_object() {
        return Err(CommandError::new(
            ErrorCode::InternalError,
            "schema introspection returned a non-object describe payload",
        ));
    }
    let payload = match kind {
        KIND_OPERATOR => operator_payload(&raw),
        node_kind if is_node_kind(node_kind) => node_payload(&raw, node_kind),
        _ => struct_payload(&raw, kind),
    };
    lock_cache().describes.insert(cache_key, payload.clone());
    Ok(payload)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("schema.search", handle_search);
    reg.register("schema.describe", handle_describe);
}

const SCHEMA_ADAPTER_SHIM: &str = r#"import bpy

_op = params['op']

def _ba_ser(value):
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        if value != value or value in (float('inf'), float('-inf')):
            return None
        return round(value, 5)
    if isinstance(value, (list, tuple)):
        return [_ba_ser(item) for item in value]
    if isinstance(value, dict):
        return {str(key): _ba_ser(item) for key, item in value.items()}
    if hasattr(value, '__iter__') and not isinstance(value, (bytes, bytearray)):
        try:
            return [_ba_ser(item) for item in value]
        except Exception:
            return str(value)
    return str(value)

def _ba_number(value):
    try:
        if value is None or isinstance(value, bool):
            return None
        if isinstance(value, (int, float)):
            return value
    except Exception:
        pass
    return None

def _ba_find_rna(identifier):
    for type_name in dir(bpy.types):
        cls = getattr(bpy.types, type_name, None)
        rna = getattr(cls, 'bl_rna', None)
        if rna is not None and rna.identifier == identifier:
            return rna
    return None

def _ba_owner(rna, identifier):
    owner = rna
    base = getattr(rna, 'base', None)
    while base is not None:
        try:
            if identifier in set(base.properties.keys()):
                owner = base
        except Exception:
            break
        base = getattr(base, 'base', None)
    return owner.identifier

def _ba_property(prop, rna, owner_id):
    entry = {
        'name': prop.identifier,
        'type': prop.type,
        'subtype': prop.subtype,
        'description': prop.description or '',
        'readonly': bool(getattr(prop, 'is_readonly', False)),
        'animatable': bool(getattr(prop, 'is_animatable', False)),
        'required': bool(getattr(prop, 'is_required', False)),
        'inherited_from': None,
    }
    if rna is not None:
        inherited = _ba_owner(rna, prop.identifier)
        entry['inherited_from'] = inherited if inherited != owner_id else None
    if prop.type in ('INT', 'FLOAT'):
        entry['min'] = _ba_number(getattr(prop, 'soft_min', None))
        entry['max'] = _ba_number(getattr(prop, 'soft_max', None))
        entry['hard_min'] = _ba_number(getattr(prop, 'hard_min', None))
        entry['hard_max'] = _ba_number(getattr(prop, 'hard_max', None))
    entry['array_length'] = int(getattr(prop, 'array_length', 0) or 0)
    if prop.type == 'ENUM':
        try:
            entry['enum'] = [item.identifier for item in prop.enum_items]
        except Exception:
            entry['enum'] = []
        try:
            entry['default'] = _ba_ser(prop.default)
        except Exception:
            pass
    elif prop.type in ('POINTER', 'COLLECTION'):
        fixed_type = getattr(prop, 'fixed_type', None)
        entry['fixed_type'] = fixed_type.identifier if fixed_type is not None else None
    if prop.type in ('BOOLEAN', 'INT', 'FLOAT', 'STRING') and 'default' not in entry:
        try:
            if getattr(prop, 'array_length', 0) > 1:
                entry['default'] = _ba_ser(list(prop.default_array))
            else:
                entry['default'] = _ba_ser(prop.default)
        except Exception:
            pass
    return entry

def _ba_props(rna, owner_id):
    if rna is None:
        return []
    return [_ba_property(prop, rna, owner_id) for prop in rna.properties if prop.identifier != 'rna_type']

def _ba_functions(rna):
    if rna is None:
        return []
    out = []
    for function in rna.functions:
        out.append({
            'name': function.identifier,
            'description': function.description or '',
            'parameters': [{'name': parameter.identifier, 'type': parameter.type, 'required': bool(parameter.is_required), 'output': bool(parameter.is_output)} for parameter in function.parameters],
        })
    return out

def _ba_socket(socket, detail):
    if not detail:
        return str(getattr(socket, 'name', ''))
    entry = {'name': str(getattr(socket, 'name', '')), 'identifier': str(getattr(socket, 'identifier', '')), 'type': str(getattr(socket, 'type', ''))}
    try:
        default = getattr(socket, 'default_value', None)
        if default is not None:
            entry['default_value'] = _ba_ser(default)
    except Exception:
        pass
    for attr in ('is_multi_input', 'enabled', 'is_unavailable'):
        try:
            value = getattr(socket, attr, None)
            if value is not None:
                entry[attr] = bool(value)
        except Exception:
            pass
    return entry

def _ba_probe_nodes(detail):
    out = {}
    material = bpy.data.materials.new('__ba_schema_probe_shader__')
    if getattr(material, 'node_tree', None) is None and hasattr(material, 'use_nodes'):
        material.use_nodes = True
    shader_tree = getattr(material, 'node_tree', None)
    geo_tree = bpy.data.node_groups.new('__ba_schema_probe_geo__', 'GeometryNodeTree')
    comp_tree = bpy.data.node_groups.new('__ba_schema_probe_comp__', 'CompositorNodeTree')
    tree_for = {'ShaderNode': shader_tree, 'GeometryNode': geo_tree, 'CompositorNode': comp_tree, 'FunctionNode': geo_tree}
    kind_for = {'ShaderNode': 'shader_node', 'GeometryNode': 'geometry_node', 'CompositorNode': 'compositor_node', 'FunctionNode': 'function_node'}
    try:
        for cls in sorted(dir(bpy.types)):
            kind = None
            tree = None
            for prefix, candidate_kind in kind_for.items():
                if cls.startswith(prefix):
                    kind = candidate_kind
                    tree = tree_for[prefix]
                    break
            if kind is None or tree is None:
                continue
            try:
                node = tree.nodes.new(cls)
            except Exception:
                node = None
                if kind == 'function_node' and shader_tree is not None:
                    try:
                        node = shader_tree.nodes.new(cls)
                    except Exception:
                        node = None
                if node is None:
                    continue
            try:
                rna = node.bl_rna
                out[cls] = {'kind': kind, 'name': rna.name or cls, 'description': rna.description or '', 'inputs': [_ba_socket(socket, detail) for socket in node.inputs], 'outputs': [_ba_socket(socket, detail) for socket in node.outputs]}
            except Exception:
                out.pop(cls, None)
            finally:
                try:
                    node.id_data.nodes.remove(node)
                except Exception:
                    pass
    finally:
        for tree in (geo_tree, comp_tree):
            try:
                bpy.data.node_groups.remove(tree)
            except Exception:
                pass
        try:
            bpy.data.materials.remove(material)
        except Exception:
            pass
    return out

def _ba_structs():
    out = {}
    for type_name in dir(bpy.types):
        cls = getattr(bpy.types, type_name, None)
        rna = getattr(cls, 'bl_rna', None)
        if rna is None:
            continue
        ident = rna.identifier
        if ident in out:
            continue
        out[ident] = {'name': rna.name, 'description': rna.description or '', 'base': rna.base.identifier if rna.base else None}
    return out

def _ba_ops_index():
    out = {}
    for category in dir(bpy.ops):
        if category.startswith('_'):
            continue
        cat = getattr(bpy.ops, category, None)
        if cat is None:
            continue
        for name in dir(cat):
            if name.startswith('_'):
                continue
            op = getattr(cat, name, None)
            if op is None:
                continue
            try:
                rna = op.get_rna_type()
            except Exception:
                continue
            try:
                safe = bool(op.poll())
            except Exception:
                safe = False
            out[category + '.' + name] = {'name': rna.name, 'description': rna.description or '', 'headless_safe': safe}
    return out

def _ba_index():
    structs = _ba_structs()
    return {
        'blender_version': bpy.app.version_string,
        'structs': structs,
        'operators': _ba_ops_index(),
        'nodes': _ba_probe_nodes(False),
        'modifiers': [ident for ident in structs if ident.endswith('Modifier') and ident != 'Modifier'],
        'constraints': [ident for ident in structs if ident.endswith('Constraint') and ident != 'Constraint'],
    }

def _ba_describe_struct(identifier):
    rna = _ba_find_rna(identifier)
    if rna is None:
        return {'id': identifier, 'name': identifier, 'description': '', 'blender_version': bpy.app.version_string, 'base': None, 'properties': [], 'functions': []}
    return {'id': identifier, 'name': rna.name, 'description': rna.description or '', 'blender_version': bpy.app.version_string, 'base': rna.base.identifier if rna.base else None, 'properties': _ba_props(rna, identifier), 'functions': _ba_functions(rna)}

def _ba_describe_operator(identifier):
    category, op_name = identifier.split('.', 1)
    operator = getattr(getattr(bpy.ops, category), op_name)
    rna = operator.get_rna_type()
    try:
        safe = bool(operator.poll())
        poll_error = None
    except Exception as exc:
        safe = False
        poll_error = (type(exc).__name__ + ': ' + str(exc))[:300]
    return {'id': identifier, 'name': rna.name, 'description': rna.description or '', 'blender_version': bpy.app.version_string, 'headless_safe': safe, 'poll_error': poll_error, 'parameters': _ba_props(rna, identifier)}

def _ba_describe_node(identifier, kind):
    detail = _ba_probe_nodes(True)
    node = detail.get(identifier)
    if node is None:
        return {'id': identifier, 'name': identifier, 'description': '', 'blender_version': bpy.app.version_string, 'base': None, 'inputs': [], 'outputs': [], 'properties': []}
    rna = _ba_find_rna(identifier)
    return {'id': identifier, 'name': node['name'], 'description': node['description'], 'blender_version': bpy.app.version_string, 'base': rna.base.identifier if rna is not None and rna.base else None, 'inputs': node['inputs'], 'outputs': node['outputs'], 'properties': _ba_props(rna, identifier)}

if _op == 'index':
    result = _ba_index()
elif _op == 'describe':
    if params['kind'] == 'operator':
        result = _ba_describe_operator(params['id'])
    elif params['kind'] in ('shader_node', 'geometry_node', 'compositor_node', 'function_node'):
        result = _ba_describe_node(params['id'], params['kind'])
    else:
        result = _ba_describe_struct(params['id'])
else:
    result = {'error': 'unknown adapter request'}
"#;
