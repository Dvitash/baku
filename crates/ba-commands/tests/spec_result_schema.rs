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
//! result to validate.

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
    "asset.export",
    "asset.import",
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
    "render.preview",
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

/// Commands whose real result still violates its published schema. They are
/// product gaps, not schema-text drift, so this test records them instead of
/// rewriting their contract. Keep the list exact: fixing one must also remove
/// it here, and a new violation fails the test.
const KNOWN_RESULT_SCHEMA_DRIFT: &[(&str, &str)] = &[
    (
        "addon.list",
        "real rows are {name,enabled,loaded,is_extension,version,description,author,category,location,support,filepath} \
         plus top-level total/enabled_count/disabled_count/addon_paths/refresh; the schema promises count and \
         module/name/source rows",
    ),
    (
        "scene.inspect",
        "real collections rows are {name,objects}; the schema also requires parent, which the scene_full shim does not emit",
    ),
];

/// Objects and materials documented examples expect to exist (the AGENT_GUIDE
/// demo scene). Examples are retried on this fixture when a fresh scene has none.
const FIXTURE_OBJECTS: &[(&str, &str)] = &[
    ("ArmL", "cube"),
    ("ArmR", "cube"),
    ("Body", "cube"),
    ("Camera", "camera"),
    ("CameraRig", "empty"),
    ("CTRL_Column", "empty"),
    ("CTRL_Hero", "empty"),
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
    ("Statue", "cube"),
    ("Suzanne", "cube"),
    ("Terrain", "cube"),
    ("Wing", "cube"),
];

const FIXTURE_MATERIALS: &[&str] = &["BrushedCopper", "Clay", "ClayMat", "Eyes", "Mat"];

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
    assert!(!cfg.gpu, "results must be checked in a GPU-free session");

    let mut checked = 0usize;
    let mut results = 0usize;
    let mut skipped = 0usize;
    let mut drift: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut no_result = Vec::new();

    for spec in specs.all() {
        if SIDE_EFFECTING.contains(&spec.name.as_str()) {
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
                        let errs =
                            ba_spec::validator::validate_params(&result, &spec.result_schema);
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

    set_config_path_override(None);
    let _ = fs::remove_dir_all(&dir);

    let expected: std::collections::BTreeSet<&str> = KNOWN_RESULT_SCHEMA_DRIFT
        .iter()
        .map(|(name, _)| *name)
        .collect();
    let actual: std::collections::BTreeSet<&str> = drift.keys().map(String::as_str).collect();
    let unexpected: Vec<&str> = actual.difference(&expected).copied().collect();
    let fixed: Vec<&str> = expected.difference(&actual).copied().collect();
    let details: Vec<String> = drift
        .iter()
        .flat_map(|(name, rows)| rows.iter().map(move |row| format!("{name} {row}")))
        .collect();

    assert!(
        unexpected.is_empty() && fixed.is_empty(),
        "{checked} examples dispatched, {results} results validated, {skipped} side-effecting examples skipped; \
         result-schema drift changed. New/unexpected: {unexpected:?}; known drift that no longer reproduces \
         (remove it from KNOWN_RESULT_SCHEMA_DRIFT): {fixed:?}\n{}",
        details.join("\n")
    );
    assert!(
        no_result.is_empty(),
        "no documented example produced a result for:\n{}",
        no_result.join("\n")
    );
}
