//! Discoverability: with no guide, every rule that prevented measured agent misuse (the old
//! AGENT_GUIDE fast path and the eval findings) must be reachable where an agent looks at the
//! moment of need: `ba --help`, the MCP server instructions, a command's spec text (`ba
//! describe`), an error or result hint, or the CLI's own output. The rules live here, in the
//! test, not in a document; each place is asserted to carry its text.

use ba_spec::SpecRegistry;
use std::process::Command;

/// Where a rule's text must be found.
#[derive(Debug, Clone, Copy)]
enum Place {
    /// `ba --help`.
    Help,
    /// The MCP server's `instructions`.
    Mcp,
    /// A command's spec text: summary, description, when_to_use, params and examples.
    Spec(&'static str),
    /// A hint built into a daemon, handler or MCP source file (results and errors).
    Source(&'static str),
    /// The combined output of `ba <args>` (no daemon involved).
    Output(&'static [&'static str]),
}

use Place::*;

/// (rule, place, text that must appear there).
const RULES: &[(&str, Place, &str)] = &[
    (
        "long work: job.wait, never sleep loops",
        Help,
        "ba job.wait --job_id ID blocks until done (no sleep",
    ),
    (
        "long work: job.wait, never sleep loops",
        Mcp,
        "job_wait blocks until it ends (never sleep or poll job_status)",
    ),
    (
        "long work: job.wait, never sleep loops",
        Spec("job.wait"),
        "Use this instead of sleep loops or polling job.status",
    ),
    (
        "long work: job.wait, never sleep loops",
        Spec("job.status"),
        "Use job.wait instead of polling this in a loop",
    ),
    (
        "long work: job.wait, never sleep loops",
        Source("ba-daemon/src/server.rs"),
        "Call job.wait {{\\\"job_id\\\"",
    ),
    ("background jobs", Help, "--background returns a job_id"),
    ("background jobs", Mcp, "takes background: true"),
    (
        "background jobs",
        Spec("render.sequence"),
        "Run as a background job: returns {job_id} at once; then job.wait.",
    ),
    (
        "other session while a background job runs",
        Help,
        "do other scene work with --session OTHER",
    ),
    (
        "other session while a background job runs",
        Spec("render.sequence"),
        "use another session for other scene work meanwhile",
    ),
    (
        "other session while a background job runs",
        Source("ba-daemon/src/server.rs"),
        "so do other scene work in another session meanwhile",
    ),
    (
        "other session while a background job runs",
        Source("ba-mcp/src/server.rs"),
        "to keep working while a background job holds it",
    ),
    (
        "inspect with commands, not Python probes",
        Help,
        "Ask ba, not Python: scene.object_inspect, camera.project, marker.shots, scene.validate",
    ),
    (
        "inspect with commands, not Python probes",
        Mcp,
        "Ask ba before Python: scene_object_inspect",
    ),
    (
        "inspect with commands, not Python probes",
        Spec("scene.object_inspect"),
        "Use it instead of Python probe scripts",
    ),
    (
        "inspect with commands, not Python probes",
        Spec("python.exec"),
        "Don't probe with Python what scene.object_inspect",
    ),
    (
        "describe before guessing params",
        Help,
        "ba describe <cmd> --json",
    ),
    (
        "describe before guessing params",
        Help,
        "Never guess a parameter",
    ),
    (
        "describe before guessing params",
        Mcp,
        "before guessing parameters",
    ),
    (
        "describe before guessing params",
        Output(&["object.transform", "--location", "[1,2,3]"]),
        "Run \\\"ba describe object.transform\\\" for the full schema",
    ),
    (
        "JSON-looking strings stay strings",
        Help,
        "a text that looks like JSON stays a JSON string",
    ),
    (
        "JSON-looking strings stay strings",
        Mcp,
        "a text that looks like JSON stays a string",
    ),
    (
        "JSON-looking strings stay strings",
        Spec("rna.set"),
        "a STRING property takes a JSON string",
    ),
    (
        "JSON-looking strings stay strings",
        Spec("rig.drive"),
        "never an array",
    ),
    (
        "GPU-free sessions and EEVEE",
        Help,
        "GPU-free by default: Cycles renders on the CPU; EEVEE and Workbench need BLENDER_AGENT_GPU=1",
    ),
    (
        "GPU-free sessions and EEVEE",
        Mcp,
        "GPU-free by default (Cycles on the CPU; EEVEE and Workbench need a GPU",
    ),
    (
        "GPU-free sessions and EEVEE",
        Spec("render.preview"),
        "All three need a GPU session",
    ),
    (
        "GPU-free sessions and EEVEE",
        Spec("session.ping"),
        "gpu.enabled says whether this session has the GPU",
    ),
    (
        "GPU-free sessions and EEVEE",
        Source("ba-commands/src/handlers/render.rs"),
        "This session runs GPU-free",
    ),
    (
        "don't wrap renders",
        Help,
        "Render commands queue for a GPU slot themselves: call them directly, never inside lock",
    ),
    (
        "don't wrap renders",
        Mcp,
        "render tools queue for a GPU slot themselves, so call them directly, not through python_exec",
    ),
    (
        "don't wrap renders",
        Spec("render.preview"),
        "rather than inside a GPU lock script or through python.exec",
    ),
    (
        "don't wrap renders",
        Spec("render.sequence"),
        "don't wrap it in a GPU lock script",
    ),
    (
        "don't wrap renders",
        Spec("python.exec"),
        "don't render through bpy.ops here",
    ),
    (
        "GPU busy",
        Source("ba-commands/src/handlers/gpu.rs"),
        "\"reason\": \"GPU_BUSY\"",
    ),
    ("GPU busy", Spec("config.set"), "GPU_BUSY"),
    (
        "place and frame with object.drop and camera.fit",
        Help,
        "place with object.drop, frame with camera.fit (one framing for a frame range)",
    ),
    (
        "place and frame with object.drop and camera.fit",
        Mcp,
        "place with object_drop and frame with camera_fit",
    ),
    (
        "place and frame with object.drop and camera.fit",
        Spec("object.transform"),
        "To rest an object on the",
    ),
    (
        "place and frame with object.drop and camera.fit",
        Spec("camera.fit"),
        "frame_start/frame_end/frame_step fit one camera to the union",
    ),
    (
        "place and frame with object.drop and camera.fit",
        Spec("object.drop"),
        "without computing heights",
    ),
    (
        "trust marker.shots",
        Spec("marker.shots"),
        "exactly the camera Blender uses at each frame",
    ),
    (
        "trust marker.shots",
        Spec("marker.shots"),
        "No frame stepping is needed to check it",
    ),
    ("trust marker.shots", Help, "marker.shots"),
    (
        "params from a file or stdin",
        Help,
        "--json @params.json or --json - (stdin heredoc)",
    ),
    (
        "params from a file or stdin",
        Output(&["scene.inspect", "--json", "{bad"]),
        "--json @params.json, or pipe them in with --json -",
    ),
    (
        "many commands in one call",
        Help,
        "ba batch sends a fixed JSONL list",
    ),
    (
        "many commands in one call",
        Output(&["batch", "--help"]),
        "--stop-on-error",
    ),
    (
        "loops and dependent steps: script.run, no Python inside",
        Help,
        "Compose many commands in one call with ba script FILE",
    ),
    (
        "loops and dependent steps: script.run, no Python inside",
        Mcp,
        "prefer script_run: a JavaScript program that calls the commands",
    ),
    (
        "loops and dependent steps: script.run, no Python inside",
        Spec("script.run"),
        "scripts replace Python and needing it means a command is missing",
    ),
    (
        "loops and dependent steps: script.run, no Python inside",
        Output(&["script", "--help"]),
        "Run a JavaScript file (or stdin) with script.run",
    ),
    (
        "health block after python",
        Help,
        "results carry a health block",
    ),
    (
        "health block after python",
        Mcp,
        "python_exec results carry a health block",
    ),
    (
        "health block after python",
        Spec("python.exec"),
        "plus a scene health block",
    ),
    (
        "snapshots before risky edits",
        Help,
        "snapshot.save / snapshot.diff / snapshot.restore",
    ),
    (
        "snapshots before risky edits",
        Mcp,
        "snapshot_save before risky edits",
    ),
    (
        "snapshots before risky edits",
        Spec("snapshot.save"),
        "Use it before risky edits",
    ),
    ("error codes", Help, "ba describe --errors lists the codes"),
    (
        "error codes",
        Mcp,
        "ba_describe {\"errors\": true} for every error code",
    ),
    (
        "error codes",
        Output(&["describe", "--errors"]),
        "VALIDATION_ERROR",
    ),
    (
        "error codes",
        Output(&["describe", "--errors"]),
        "Retry unchanged only when retryable",
    ),
    (
        "nested params in the describe text",
        Output(&["describe", "object.create"]),
        "params.size ",
    ),
    (
        "driver repair",
        Spec("scene.validate"),
        "invalid_driver issues also carry a fix_hint with the exact rna.set path",
    ),
    (
        "code mode",
        Help,
        "run ba with tools.shell inside execute, or use ba mcp's tools as tools.ba.*",
    ),
    ("code mode", Mcp, "await tools.ba.<tool>(args)"),
    ("stop what you start", Help, "ba daemon stop --session NAME"),
];

fn spec_text(registry: &SpecRegistry, command: &str) -> String {
    let spec = registry
        .get(command)
        .unwrap_or_else(|| panic!("{command} is no command"));
    format!(
        "{}\n{}\n{}\n{}\n{}",
        spec.summary,
        spec.description,
        spec.when_to_use,
        serde_json::to_string(&spec.params_schema).unwrap(),
        serde_json::to_string(&spec.examples).unwrap()
    )
}

fn ba_output(args: &[&str]) -> String {
    let runtime = std::env::temp_dir().join(format!("ba-discoverability-{}", std::process::id()));
    let output = Command::new(env!("CARGO_BIN_EXE_ba"))
        .args(args)
        .args(["--no-start"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("BLENDER_AGENT_RUNTIME_DIR", &runtime)
        .env("XDG_CONFIG_HOME", &runtime)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&runtime);
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn source(path: &str) -> String {
    let full = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("{}: {e}", full.display()))
}

#[test]
fn every_rule_is_reachable_where_agents_look() {
    let registry = SpecRegistry::load_all();
    let help = ba_output(&["--help"]);
    let mut missing = Vec::new();
    for (rule, place, text) in RULES {
        let haystack = match place {
            Help => help.clone(),
            Mcp => ba_mcp::server::MCP_INSTRUCTIONS.to_string(),
            Spec(command) => spec_text(&registry, command),
            Source(path) => source(path),
            Output(args) => ba_output(args),
        };
        if !haystack.contains(text) {
            missing.push(format!("{rule}: {place:?} lacks {text:?}"));
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

/// The intro an agent reads first stays short: about 15 lines of `ba --help`, before Usage.
#[test]
fn help_intro_stays_short() {
    let help = ba_output(&["--help"]);
    let intro = help
        .split("Start here:\n")
        .nth(1)
        .and_then(|rest| rest.split("\nUsage:").next())
        .expect("help has a Start here intro before Usage");
    let lines = intro.trim_end().lines().count();
    assert!(lines <= 18, "{lines} intro lines");
}
