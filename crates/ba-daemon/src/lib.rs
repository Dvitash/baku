//! In-process Rust Blender daemon with Unix-socket server & job queue (expanded by RS-15).

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, ErrorCode, Request, Response, read_frame, write_frame};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::time::Instant;

pub fn serve_session(
    socket_path: &Path,
    session_id: &str,
    token: Option<&str>,
    init_gpu: bool,
) -> Result<(), String> {
    let engine = BlenderEngine::init_default(init_gpu).map_err(|e| e.to_string())?;
    let specs = SpecRegistry::load_all();
    let handlers = HandlerRegistry::new();
    let mut state = SessionState::new(session_id);
    let mut config = BaConfig::default();

    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path).map_err(|e| e.to_string())?;
    let _ = std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600));

    println!("READY {}", socket_path.display());

    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        while let Ok(Some(req)) = read_frame::<_, Request>(&mut stream) {
            let t0 = Instant::now();
            if let Some(expected) = token {
                if req.token.as_deref() != Some(expected) {
                    let resp = Response::err(
                        req.id,
                        ba_protocol::CommandError::new(ErrorCode::AuthError, "Invalid token").to_body(),
                        t0.elapsed().as_secs_f64() * 1000.0,
                    );
                    let _ = write_frame(&mut stream, &resp);
                    continue;
                }
            }
            let resp = match handlers.dispatch(&req.cmd, &req.params, &engine, &mut state, &mut config, &specs) {
                Ok(val) => Response::ok(req.id, val, t0.elapsed().as_secs_f64() * 1000.0),
                Err(e) => Response::err(req.id, e.to_body(), t0.elapsed().as_secs_f64() * 1000.0),
            };
            if write_frame(&mut stream, &resp).is_err() {
                break;
            }
            if state.shutdown_requested {
                break;
            }
        }
        if state.shutdown_requested {
            break;
        }
    }

    let _ = std::fs::remove_file(socket_path);
    Ok(())
}
