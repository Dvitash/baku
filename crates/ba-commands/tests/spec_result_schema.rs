//! Result-schema contract test: the real output of every GPU-free,
//! side-effect-free command must validate against its own published
//! `result_schema`.
//!
//! The companion `spec_examples_dispatch.rs` proves documented examples are
//! accepted; this test proves their real results are described. It is the cheap
//! net behind the pool.status drift (83cc59d made pool.status answer on the
//! daemon control plane, but its schema still described the supervisor's pool).
//!
//! Commands that need the GPU, external files, addons, spawned workers, the job
//! queue, snapshots, the session file or arbitrary Python are skipped: they are
//! not reproducible in-process without side effects. Every other command is
//! dispatched with each documented example. Commands whose examples reference
//! the guide's demo scene (HeroHead, Head, CameraRig, ...) are retried on a
//! small generated fixture, so each safe command produces at least one real
//! result to validate. The side-effecting pool and bake commands are validated
//! by `spec_result_schema_effects.rs` (and `spec_result_schema_gpu.rs`); job.*,
//! session.shutdown and addon.install by ba-daemon's `result_schema_socket.rs`.
//!
//! Each result is also wrapped as the MCP server returns it, and its
//! `structuredContent` must validate against the tool's projected outputSchema
//! (`ba_mcp::tools::output_schema`), which strict MCP clients enforce.

use ba_commands::handlers::config::set_config_path_override;
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::{CommandSpec, SpecRegistry};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;

/// Keep this list in sync with `spec_examples_dispatch.rs`; both tests answer
/// "is this example safe to run in-process, GPU-free and side-effect-free?".
const SIDE_EFFECTING: &[&str] = &[
    "addon.disable",
    "addon.enable",
    "addon.install",
    "asset.catalog",
    "asset.export",
    "asset.library",
    "asset.load",
    "bake.physics",
    "job.cancel",
    "job.list",
    "job.status",
    "job.wait",
    "ops.call",
    "pool.prewarm",
    "pool.scale",
    "python.exec",
    "python.run_file",
    "render.contact_sheet",
    "render.frame",
    "render.sequence",
    "session.open",
    "session.save",
    "session.shutdown",
    "snapshot.branch",
    "snapshot.diff",
    "snapshot.list",
    "snapshot.restore",
    "snapshot.save",
];

/// Objects and materials spec examples expect to exist (a small demo
/// scene). Examples are retried on this fixture when a fresh scene has none.
const FIXTURE_OBJECTS: &[(&str, &str)] = &[
    ("ArmL", "cube"),
    ("ArmR", "cube"),
    ("Body", "cube"),
    ("Camera", "camera"),
    ("CamClose", "camera"),
    ("CamWide", "camera"),
    ("CameraRig", "empty"),
    ("Controls_Column", "empty"),
    ("Controls_Hero", "empty"),
    ("Cube", "cube"),
    ("Empty", "empty"),
    ("Head", "cube"),
    ("HeroBody", "cube"),
    ("HeroCloth", "cube"),
    ("HeroHead", "cube"),
    ("Hero_Jaw", "cube"),
    ("Hero_Eye", "cube"),
    ("Light", "light"),
    ("OldCube", "cube"),
    ("Rig", "armature"),
    ("Statue", "cube"),
    ("Suzanne", "cube"),
    ("Terrain", "cube"),
    ("Wing", "cube"),
];

const FIXTURE_MATERIALS: &[&str] = &["BrushedCopper", "RoughStone", "SurfaceMat", "Eyes", "Mat"];

fn example_is_safe(cmd: &str, params: &Value) -> bool {
    if SIDE_EFFECTING.contains(&cmd) {
        return false;
    }
    // session.ping{init_gpu:true} initialises the GPU; the default example does not.
    if cmd == "session.ping" && params.get("init_gpu").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    true
}

fn truncate(result: &Value) -> String {
    let text = serde_json::to_string(result).unwrap_or_default();
    if text.chars().count() <= 600 {
        text
    } else {
        let prefix: String = text.chars().take(600).collect();
        format!("{prefix}... ({} bytes)", text.len())
    }
}

fn reset_scene(engine: &BlenderEngine) {
    engine.file_reset(320, 180, 1, 24).expect("file_reset");
}

fn build_fixture(
    cmd: &str,
    engine: &BlenderEngine,
    state: &mut SessionState,
    cfg: &mut BaConfig,
    handlers: &HandlerRegistry,
    specs: &SpecRegistry,
) {
    reset_scene(engine);
    for (name, kind) in FIXTURE_OBJECTS {
        let _ = handlers.dispatch(
            "object.create",
            &json!({"type": kind, "name": name}),
            engine,
            state,
            cfg,
            specs,
        );
    }
    for name in FIXTURE_MATERIALS {
        let _ = handlers.dispatch(
            "material.create",
            &json!({"name": name}),
            engine,
            state,
            cfg,
            specs,
        );
    }

    // Some examples update or remove existing state rather than creating it, so
    // add just what that command reads. constraint.add itself must start clean.
    if matches!(cmd, "constraint.remove" | "constraint.set") {
        let params = specs.get("constraint.add").unwrap().examples[0]
            .params
            .clone();
        let _ = handlers.dispatch("constraint.add", &params, engine, state, cfg, specs);
    }
    if cmd.starts_with("marker.") {
        let params = json!({"name": "close", "frame": 24, "camera": "Camera"});
        let _ = handlers.dispatch("marker.add", &params, engine, state, cfg, specs);
    }
    if matches!(cmd, "modifier.apply" | "modifier.remove" | "modifier.set") {
        for params in [
            json!({"object": "Head", "type": "SUBSURF", "name": "Subdivision", "props": {"levels": 2}}),
            json!({"object": "Head", "type": "BEVEL", "name": "Bevel"}),
            json!({"object": "Terrain", "type": "SUBSURF", "name": "Subdivision"}),
        ] {
            let _ = handlers.dispatch("modifier.add", &params, engine, state, cfg, specs);
        }
    }
    if cmd == "geonodes.inspect" {
        let params = specs.get("geonodes.apply").unwrap().examples[0]
            .params
            .clone();
        let _ = handlers.dispatch("geonodes.apply", &params, engine, state, cfg, specs);
    }
}

/// Problems of `result` against the command's result_schema, then of its MCP
/// structuredContent against the projected outputSchema.
fn schema_errors(spec: &CommandSpec, result: &Value) -> Vec<String> {
    let mut errs = ba_spec::validator::validate_params(result, &spec.result_schema);
    let structured = ba_mcp::result::tool_result(spec, result)["structuredContent"].clone();
    errs.extend(
        ba_spec::validator::validate_params(&structured, &ba_mcp::tools::output_schema(spec))
            .into_iter()
            .map(|err| format!("MCP outputSchema: {err}")),
    );
    errs
}

/// Run one example. Returns the result on success or a short error description.
fn run_example(
    spec: &CommandSpec,
    params: &Value,
    engine: &BlenderEngine,
    state: &mut SessionState,
    cfg: &mut BaConfig,
    handlers: &HandlerRegistry,
    specs: &SpecRegistry,
) -> Result<Value, String> {
    handlers
        .dispatch(&spec.name, params, engine, state, cfg, specs)
        .map_err(|error| format!("{} ({:?})", error.message, error.code))
}

#[test]
fn every_safe_command_result_matches_its_result_schema() {
    let dir = std::env::temp_dir().join(format!(
        "ba-spec-results-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    // Never let config.set/config.reset examples touch the user's real config.
    set_config_path_override(Some(dir.join("config.json")));

    let specs = SpecRegistry::load_all();
    let handlers = HandlerRegistry::new();

    // Blender can only be initialised once per process, GPU-free here.
    let engine = BlenderEngine::init_default(false).expect("ba_init(gpu=false)");
    let mut state = SessionState::new("spec-results");
    let mut cfg = BaConfig::default();
    assert_ne!(
        cfg.gpu,
        ba_protocol::GpuMode::On,
        "results must be checked in a GPU-free session"
    );

    let mut checked = 0usize;
    let mut results = 0usize;
    let mut skipped = 0usize;
    let mut drift: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut no_result = Vec::new();

    for spec in specs.all() {
        // Without the "script" feature script.run only reports that it is not built in.
        if SIDE_EFFECTING.contains(&spec.name.as_str())
            || (cfg!(not(feature = "script")) && spec.name == "script.run")
        {
            skipped += spec.examples.len();
            continue;
        }

        let mut command_results = 0usize;
        let mut command_errors = Vec::new();

        // First try the documented examples on a clean scene. If none produced a
        // result, retry on the demo fixture (many examples name guide objects).
        for attempt in 0..2 {
            if attempt == 0 {
                reset_scene(&engine);
            } else {
                if command_results > 0 {
                    break;
                }
                build_fixture(&spec.name, &engine, &mut state, &mut cfg, &handlers, &specs);
            }
            for (index, example) in spec.examples.iter().enumerate() {
                if !example_is_safe(&spec.name, &example.params) {
                    continue;
                }
                checked += 1;
                match run_example(
                    spec,
                    &example.params,
                    &engine,
                    &mut state,
                    &mut cfg,
                    &handlers,
                    &specs,
                ) {
                    Ok(result) => {
                        command_results += 1;
                        results += 1;
                        let errs = schema_errors(spec, &result);
                        if !errs.is_empty() {
                            drift.entry(spec.name.clone()).or_default().push(format!(
                                "example {index} {}: {}\n  result: {}",
                                example.params,
                                errs.join("; "),
                                truncate(&result)
                            ));
                        }
                    }
                    Err(error) => command_errors
                        .push(format!("example {index} {}: {}", example.params, error)),
                }
            }
        }

        if command_results == 0 {
            no_result.push(format!("{}: {}", spec.name, command_errors.join(" | ")));
        }
    }

    // python.exec / python.run_file, ops.call and session.save/open are listed as side-effecting
    // above, so their documented examples are skipped; a harmless call must still produce a
    // result that matches the published schema (this is where python.exec's missing
    // `timed_out` went unseen).
    let script = dir.join("probe.py");
    fs::write(&script, "result = {'ok': True}\n").unwrap();
    let blend = dir.join("probe.blend").to_string_lossy().into_owned();
    for (cmd, params) in [
        (
            "ops.call",
            json!({"op": "mesh.primitive_cube_add", "args": {"size": 2.0}}),
        ),
        ("session.save", json!({"path": blend})),
        ("session.open", json!({"path": blend})),
        ("python.exec", json!({"code": "result = {'ok': True}"})),
        (
            "python.run_file",
            json!({"path": script.to_string_lossy(), "params": {"a": 1}}),
        ),
    ] {
        let spec = specs.get(cmd).expect("python spec");
        let result = handlers
            .dispatch(cmd, &params, &engine, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|error| panic!("{cmd} failed: {} ({:?})", error.message, error.code));
        let errs = schema_errors(spec, &result);
        assert!(
            errs.is_empty(),
            "{cmd} result does not match its result_schema: {}\n  result: {}",
            errs.join("; "),
            truncate(&result)
        );
        results += 1;
    }

    // Documented examples cover only some scene.inspect variants: every combination of
    // compact and include_bounds (and the filters) must match on a scene with the detail
    // each row shape reports (modifier, constraint, material, parent).
    reset_scene(&engine);
    for (cmd, params) in [
        ("object.create", json!({"type": "cube", "name": "Body"})),
        (
            "object.create",
            json!({"type": "empty", "name": "Rig", "parent": "Body"}),
        ),
        ("object.create", json!({"type": "camera", "name": "Camera"})),
        ("modifier.add", json!({"object": "Body", "type": "SUBSURF"})),
        (
            "constraint.add",
            json!({"object": "Camera", "type": "TRACK_TO", "target": "Body"}),
        ),
        ("material.create", json!({"name": "Mat"})),
        (
            "material.assign",
            json!({"object": "Body", "material": "Mat"}),
        ),
    ] {
        handlers
            .dispatch(cmd, &params, &engine, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|error| panic!("{cmd} failed: {} ({:?})", error.message, error.code));
    }
    let spec = specs.get("scene.inspect").unwrap();
    for compact in [false, true] {
        for extra in [
            json!({}),
            json!({"include_bounds": true}),
            json!({"type_filter": "MESH"}),
            json!({"name_prefix": "R", "limit": 1}),
            json!({"limit": 0}),
        ] {
            let mut params = extra.clone();
            params["compact"] = json!(compact);
            let result = handlers
                .dispatch(
                    "scene.inspect",
                    &params,
                    &engine,
                    &mut state,
                    &mut cfg,
                    &specs,
                )
                .unwrap_or_else(|error| panic!("scene.inspect {params}: {}", error.message));
            let errs = schema_errors(spec, &result);
            assert!(
                errs.is_empty(),
                "scene.inspect {params} does not match its result_schema: {}\n  result: {}",
                errs.join("; "),
                truncate(&result)
            );
            results += 1;
        }
    }

    set_config_path_override(None);
    let _ = fs::remove_dir_all(&dir);

    let details: Vec<String> = drift
        .iter()
        .flat_map(|(name, rows)| rows.iter().map(move |row| format!("{name} {row}")))
        .collect();

    assert!(
        drift.is_empty(),
        "{checked} examples dispatched, {results} results validated, {skipped} side-effecting examples skipped; \
         these results do not match their result_schema: {:?}\n{}",
        drift.keys().collect::<Vec<_>>(),
        details.join("\n")
    );
    assert!(
        no_result.is_empty(),
        "no documented example produced a result for:\n{}",
        no_result.join("\n")
    );
}
