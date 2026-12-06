use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandExample {
    pub params: Value,
    pub note: String,
}

/// Where the daemon answers a command relative to the job queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandPlane {
    /// Reads or writes Blender/scene state on the actor thread. Runs only after
    /// every job queued before it was accepted has finished.
    Scene,
    /// Daemon control (health, config, pool and job status, shutdown). Answered
    /// without waiting for queued or running jobs.
    Control,
}

impl CommandPlane {
    pub fn as_str(self) -> &'static str {
        match self {
            CommandPlane::Scene => "scene",
            CommandPlane::Control => "control",
        }
    }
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
    pub plane: CommandPlane,
}

impl CommandSpec {
    pub fn mcp_tool_name(&self) -> String {
        self.name.replace('.', "_")
    }
}
