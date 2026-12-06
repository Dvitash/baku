use crate::schema::CommandSpec;
use crate::specs;
use std::collections::BTreeMap;

pub struct SpecRegistry {
    specs: BTreeMap<String, CommandSpec>,
}

impl SpecRegistry {
    pub fn load_all() -> Self {
        let mut specs = BTreeMap::new();
        for s in specs::all_specs() {
            specs.insert(s.name.clone(), s);
        }
        Self { specs }
    }

    /// Fast single-command lookup without building the full 89-command registry.
    pub fn find_command(name: &str) -> Option<CommandSpec> {
        specs::find_spec(name)
    }

    pub fn get(&self, name: &str) -> Option<&CommandSpec> {
        self.specs.get(name)
    }

    pub fn get_by_mcp_name(&self, mcp_name: &str) -> Option<&CommandSpec> {
        self.specs.values().find(|s| s.mcp_tool_name() == mcp_name)
    }

    pub fn all(&self) -> Vec<&CommandSpec> {
        self.specs.values().collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.specs.keys().cloned().collect()
    }

    pub fn by_category(&self) -> BTreeMap<String, Vec<&CommandSpec>> {
        let mut grouped: BTreeMap<String, Vec<&CommandSpec>> = BTreeMap::new();
        for s in self.specs.values() {
            grouped.entry(s.category.clone()).or_default().push(s);
        }
        grouped
    }

    pub fn search(&self, query: &str) -> Vec<&CommandSpec> {
        let q = query.to_lowercase();
        self.specs
            .values()
            .filter(|s| {
                s.name.to_lowercase().contains(&q)
                    || s.summary.to_lowercase().contains(&q)
                    || s.description.to_lowercase().contains(&q)
                    || s.category.to_lowercase().contains(&q)
            })
            .collect()
    }
}
