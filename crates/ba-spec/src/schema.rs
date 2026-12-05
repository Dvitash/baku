use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandExample {
    pub params: Value,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandSpec {
    pub name: String,
    pub category: String,
    pub summary: String,
    pub description: String,
    pub when_to_use: String,
    pub side_effects: String,
    pub cost_hint: String,
    pub params_schema: Value,
    pub result_schema: Value,
    pub examples: Vec<CommandExample>,
    pub mutating: bool,
    pub returns_image: bool,
}

impl CommandSpec {
    pub fn mcp_tool_name(&self) -> String {
        self.name.replace('.', "_")
    }
}
