//! Deterministic COMMANDS.md generator from ba-spec (expanded by RS-18).

use ba_spec::SpecRegistry;

pub fn generate_commands_markdown(registry: &SpecRegistry) -> String {
    let mut out = String::from("# blender-agent Commands\n\n");
    for spec in registry.all() {
        out.push_str(&format!("## `{}`\n\n{}\n\n", spec.name, spec.summary));
    }
    out
}
