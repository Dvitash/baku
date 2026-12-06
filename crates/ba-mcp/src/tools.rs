//! MCP tool definitions generated directly from ba-spec.
//!
//! The registry is the single source of truth: every command becomes one MCP
//! tool, its description is the registry summary verbatim (what it does and
//! which neighbour to use instead; the long description stays in `ba describe`
//! and docs/COMMANDS.md so tools/list stays small), and its inputSchema is the
//! registry parameter schema. Agent-first metadata that has no direct MCP field
//! (when_to_use, side effects, cost, examples) is carried in _meta so it never
//! drifts and never gets rewritten.

use ba_spec::{CommandSpec, SpecRegistry};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const MAX_TOOL_NAME_LEN: usize = 128;

#[derive(Debug, Clone)]
pub struct ToolEntry {
    pub spec: CommandSpec,
    pub mcp_name: String,
}

#[derive(Debug, Clone)]
pub struct ToolIndex {
    entries: Vec<ToolEntry>,
    by_mcp_name: BTreeMap<String, usize>,
    by_command_name: BTreeMap<String, usize>,
}

impl ToolIndex {
    pub fn from_specs(specs: &[CommandSpec]) -> Result<Self, String> {
        let mut entries = Vec::with_capacity(specs.len());
        for spec in specs {
            let mcp_name = spec.mcp_tool_name();
            validate_tool_name(&mcp_name)?;
            entries.push(ToolEntry {
                spec: spec.clone(),
                mcp_name,
            });
        }
        entries.sort_by(|a, b| a.mcp_name.cmp(&b.mcp_name));

        let mut by_mcp_name = BTreeMap::new();
        let mut by_command_name = BTreeMap::new();
        for (index, entry) in entries.iter().enumerate() {
            if by_mcp_name.insert(entry.mcp_name.clone(), index).is_some() {
                return Err(format!(
                    "duplicate MCP tool name '{}' (command '{}')",
                    entry.mcp_name, entry.spec.name
                ));
            }
            by_command_name.insert(entry.spec.name.clone(), index);
        }
        Ok(Self {
            entries,
            by_mcp_name,
            by_command_name,
        })
    }

    pub fn from_registry(registry: &SpecRegistry) -> Result<Self, String> {
        let specs: Vec<CommandSpec> = registry.all().into_iter().cloned().collect();
        Self::from_specs(&specs)
    }

    pub fn entries(&self) -> &[ToolEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Resolve either the MCP (underscored) tool name or the dotted daemon
    /// command name. Being forgiving here keeps hand-written agents working.
    pub fn resolve(&self, name: &str) -> Option<&ToolEntry> {
        if let Some(&index) = self.by_mcp_name.get(name) {
            return self.entries.get(index);
        }
        self.by_command_name
            .get(name)
            .and_then(|&index| self.entries.get(index))
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.entries.iter().map(tool_definition).collect()
    }
}

pub fn validate_tool_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_TOOL_NAME_LEN {
        return Err(format!(
            "MCP tool name must be 1..={MAX_TOOL_NAME_LEN} bytes, got {}: '{name}'",
            name.len()
        ));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(format!(
            "MCP tool name '{name}' contains characters outside [A-Za-z0-9_.-]"
        ));
    }
    Ok(())
}

/// The registry parameter schema, copied exactly. A malformed or missing schema
/// degrades to an object schema so the tool stays callable.
pub fn input_schema(spec: &CommandSpec) -> Value {
    match &spec.params_schema {
        Value::Object(_) => {
            let mut schema = spec.params_schema.clone();
            if schema.get("type").is_none() {
                schema["type"] = json!("object");
            }
            schema
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

pub fn tool_definition(entry: &ToolEntry) -> Value {
    let spec = &entry.spec;
    json!({
        "name": entry.mcp_name,
        "title": spec.name,
        "description": spec.summary,
        "inputSchema": input_schema(spec),
        "annotations": {
            "title": spec.name,
            "readOnlyHint": !spec.mutating,
            "openWorldHint": false
        },
        "_meta": {
            "blender-agent/command": spec.name,
            "blender-agent/category": spec.category,
            "blender-agent/when_to_use": spec.when_to_use,
            "blender-agent/side_effects": spec.side_effects,
            "blender-agent/cost_hint": spec.cost_hint,
            "blender-agent/mutating": spec.mutating,
            "blender-agent/returns_image": spec.returns_image,
            "blender-agent/examples": spec.examples
        }
    })
}
