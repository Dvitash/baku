//! Pure-Rust MCP stdio JSON-RPC 2.0 server (expanded by RS-17).

use ba_spec::SpecRegistry;

pub fn tool_count() -> usize {
    SpecRegistry::load_all().all().len()
}

pub fn run_mcp_stdio(_session_id: &str) -> i32 {
    eprintln!("MCP stdio server skeleton — full implementation in RS-17");
    0
}
