//! Ultra-fast native Rust CLI `ba` (ZERO libblender_agent.so DT_NEEDED -> ~1 ms startup!).
//! Expanded by RS-16 with typed flags, ba batch, daemon management, jobs, pool, config, mcp, docs.

use ba_protocol::Request;
use ba_spec::SpecRegistry;
use ba_supervisor::SessionManager;
use std::path::PathBuf;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" || args[0] == "commands" {
        let reg = SpecRegistry::load_all();
        println!("{}", serde_json::to_string_pretty(&reg.names()).unwrap());
        return;
    }
    if args[0] == "--socket" && args.len() >= 3 {
        let socket = PathBuf::from(&args[1]);
        let cmd = args[2].clone();
        let params: serde_json::Value = if args.len() >= 5 && args[3] == "--json" {
            serde_json::from_str(&args[4]).unwrap_or(serde_json::json!({}))
        } else {
            serde_json::json!({})
        };
        let req = Request {
            id: Some("cli".into()),
            cmd,
            params,
            token: std::env::var("BLENDER_AGENT_TOKEN").ok(),
        };
        match SessionManager::send_request(&socket, &req, Duration::from_secs(120)) {
            Ok(resp) if resp.ok => {
                println!("{}", serde_json::to_string(&resp.result.unwrap_or(serde_json::json!({}))).unwrap());
            }
            Ok(resp) => {
                eprintln!("{}", serde_json::to_string(&resp).unwrap());
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("{{\"ok\":false,\"error\":{{\"code\":\"CONNECTION_ERROR\",\"message\":{:?}}}}}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    eprintln!("Unknown CLI args (full CLI in RS-16): {:?}", args);
    std::process::exit(2);
}
