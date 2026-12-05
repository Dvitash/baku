use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut socket = PathBuf::from("/tmp/ba-default.sock");
    let mut session = "default".to_string();
    let mut token: Option<String> = std::env::var("BLENDER_AGENT_TOKEN").ok();
    let mut init_gpu = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" if i + 1 < args.len() => { socket = PathBuf::from(&args[i + 1]); i += 2; }
            "--session" if i + 1 < args.len() => { session = args[i + 1].clone(); i += 2; }
            "--token" if i + 1 < args.len() => { token = Some(args[i + 1].clone()); i += 2; }
            "--init-gpu" => { init_gpu = true; i += 1; }
            _ => { i += 1; }
        }
    }
    if let Err(e) = ba_daemon::serve_session(&socket, &session, token.as_deref(), init_gpu) {
        eprintln!("daemon error: {}", e);
        std::process::exit(1);
    }
}
