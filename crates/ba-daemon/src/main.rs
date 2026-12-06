//! `ba-daemon` command line (RS-15).
//!
//! Spawned by `ba-supervisor` / `ba daemon start`. Prints `READY <socket>` once
//! bound. GPU init is opt-in (`--gpu` or `BLENDER_AGENT_GPU=1`) so an idle daemon
//! never holds VRAM needed by other workloads.

use ba_daemon::ServerOptions;
use std::path::PathBuf;
use std::time::Duration;

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn usage() {
    println!(
        "ba-daemon {}\n\
         \n\
         Usage: ba-daemon [OPTIONS]\n\
         \n\
         Options:\n\
           --socket PATH            Unix socket to listen on (default /tmp/ba-default.sock)\n\
           --session NAME           Session id reported by session.info (default 'default')\n\
           --token TOKEN            Required request token (or BLENDER_AGENT_TOKEN)\n\
           --gpu | --init-gpu       Initialise Blender's GPU backend (Vulkan, Metal or OpenGL) and Cycles GPU devices.\n\
                                    Default is OFF: no VRAM is held while idle.\n\
           --no-gpu                 Force GPU init off\n\
           --idle-shutdown SECS     Exit after SECS idle with no clients/jobs (0 disables)\n\
           --no-idle                Disable idle shutdown\n\
           --pool-index N           Warm worker slot in the session's pool\n\
           --owner-pid PID          Pool worker: shut down when process PID is gone\n\
           --config PATH            Config file to load/persist (default $XDG_CONFIG_HOME)\n\
           --warm                   Queue a small shader prewarm job after startup (needs --gpu)\n\
           --max-jobs N             Finished jobs kept for job.list (default 256)\n\
           --log-level LEVEL        trace|debug|info|warn|error\n\
           -h, --help               Show this help\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = ServerOptions {
        token: std::env::var("BLENDER_AGENT_TOKEN")
            .ok()
            .filter(|token| !token.is_empty()),
        ..ServerOptions::default()
    };
    if let Ok(raw) = std::env::var("BLENDER_AGENT_GPU") {
        opts.gpu = parse_bool(&raw);
    } else if let Ok(raw) = std::env::var("BA_INIT_GPU") {
        eprintln!("[ba-daemon] warning: BA_INIT_GPU is deprecated; use BLENDER_AGENT_GPU instead");
        opts.gpu = parse_bool(&raw);
    }
    if let Ok(raw) = std::env::var("BLENDER_AGENT_IDLE_SHUTDOWN_SECS")
        && let Ok(secs) = raw.trim().parse::<u64>()
    {
        opts.idle_shutdown = Some(Duration::from_secs(secs));
    }
    if let Ok(raw) = std::env::var("BLENDER_AGENT_CONFIG")
        && !raw.trim().is_empty()
    {
        opts.config_path = Some(PathBuf::from(raw));
    }

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--socket" if index + 1 < args.len() => {
                opts.socket_path = PathBuf::from(&args[index + 1]);
                index += 2;
            }
            "--session" if index + 1 < args.len() => {
                opts.session_id = args[index + 1].clone();
                index += 2;
            }
            "--token" if index + 1 < args.len() => {
                opts.token = Some(args[index + 1].clone());
                index += 2;
            }
            "--gpu" | "--init-gpu" => {
                opts.gpu = true;
                index += 1;
            }
            "--no-gpu" => {
                opts.gpu = false;
                index += 1;
            }
            "--idle-shutdown" | "--idle-shutdown-secs" | "--idle-timeout"
                if index + 1 < args.len() =>
            {
                match args[index + 1].trim().parse::<u64>() {
                    Ok(secs) => opts.idle_shutdown = Some(Duration::from_secs(secs)),
                    Err(_) => {
                        eprintln!(
                            "ba-daemon: invalid --idle-shutdown value '{}' (expected seconds)",
                            args[index + 1]
                        );
                        std::process::exit(2);
                    }
                }
                index += 2;
            }
            "--no-idle" => {
                opts.idle_shutdown = Some(Duration::ZERO);
                index += 1;
            }
            "--pool-index" if index + 1 < args.len() => {
                match args[index + 1].trim().parse::<usize>() {
                    Ok(slot) => opts.pool_index = Some(slot),
                    Err(_) => {
                        eprintln!(
                            "ba-daemon: invalid --pool-index value '{}'",
                            args[index + 1]
                        );
                        std::process::exit(2);
                    }
                }
                index += 2;
            }
            "--owner-pid" if index + 1 < args.len() => {
                match args[index + 1].trim().parse::<u32>() {
                    Ok(pid) => opts.owner_pid = Some(pid),
                    Err(_) => {
                        eprintln!("ba-daemon: invalid --owner-pid value '{}'", args[index + 1]);
                        std::process::exit(2);
                    }
                }
                index += 2;
            }
            "--config" if index + 1 < args.len() => {
                opts.config_path = Some(PathBuf::from(&args[index + 1]));
                index += 2;
            }
            "--warm" | "--prewarm" => {
                opts.prewarm_on_start = true;
                index += 1;
            }
            "--max-jobs" if index + 1 < args.len() => {
                match args[index + 1].trim().parse::<usize>() {
                    Ok(count) => opts.max_jobs_retained = count.max(8),
                    Err(_) => {
                        eprintln!("ba-daemon: invalid --max-jobs value '{}'", args[index + 1]);
                        std::process::exit(2);
                    }
                }
                index += 2;
            }
            "--log-level" if index + 1 < args.len() => {
                opts.log_level = Some(args[index + 1].clone());
                index += 2;
            }
            "--help" | "-h" => {
                usage();
                return;
            }
            other => {
                eprintln!("ba-daemon: unknown argument '{}'", other);
                usage();
                std::process::exit(2);
            }
        }
    }

    // Still single-threaded: set the NVIDIA shader cache budget before Blender loads the GPU
    // driver (only when an NVIDIA driver is installed).
    if let Some(path) = &opts.config_path {
        ba_commands::handlers::config::set_config_path_override(Some(path.clone()));
    }
    let (config, _) = ba_commands::handlers::config::load_config();
    let current = std::env::var_os(ba_daemon::GL_SHADER_CACHE_SIZE_ENV);
    if let Some(size) = ba_daemon::gl_shader_cache_size_default(
        current.as_deref(),
        config.gl_shader_cache_size,
        ba_protocol::platform::gpu_vendor_present(ba_protocol::platform::GpuVendor::Nvidia),
    ) {
        // SAFETY: no other threads exist yet, so nothing reads the environment concurrently.
        unsafe { std::env::set_var(ba_daemon::GL_SHADER_CACHE_SIZE_ENV, size) };
    }

    // Pool workers are this same binary.
    ba_commands::handlers::pool::configure_owner(ba_commands::handlers::pool::PoolOwner {
        daemon_program: std::env::current_exe().ok(),
        idle_shutdown_secs: opts.idle_shutdown.map(|d| d.as_secs()),
    });

    match ba_daemon::serve_session_with(opts) {
        Ok(()) => {}
        Err(error) => {
            eprintln!("daemon error: {}", error);
            std::process::exit(1);
        }
    }
}
