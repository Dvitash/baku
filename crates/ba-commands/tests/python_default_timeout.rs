//! python.exec / python.run_file without timeout_ms use the session's effective
//! config.python_timeout_ms (changed at runtime with config.set), not a fixed constant;
//! an explicit timeout_ms still wins. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

#[test]
fn python_default_timeout_follows_config() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fd-python-default-timeout");
    let mut cfg = BaConfig::default();
    let mut run = |cmd: &str, params: Value| {
        handlers.dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
    };

    // Default config (python_timeout_ms 300000): a run past the old 10 s cut succeeds.
    let out = run(
        "python.exec",
        json!({"code": "import time\ntime.sleep(11.0)\nresult = dict(done=True)\n"}),
    )
    .expect("an 11 s script without timeout_ms must not time out");
    assert_eq!(out["result"]["done"], true);

    run(
        "config.set",
        json!({"values": {"python_timeout_ms": 300}, "persist": false}),
    )
    .expect("set python_timeout_ms");

    let sleep = "import time\ntime.sleep(1.0)\nresult = 1\n";
    let err = run("python.exec", json!({"code": sleep})).expect_err("must time out");
    assert_eq!(err.code, ErrorCode::Timeout, "unexpected: {err:?}");
    assert_eq!(err.details.as_ref().unwrap()["timeout_ms"], 300, "{err:?}");

    let path =
        std::env::temp_dir().join(format!("ba-fd-default-timeout-{}.py", std::process::id()));
    std::fs::write(&path, sleep).unwrap();
    let file = path.to_string_lossy().to_string();
    let err = run("python.run_file", json!({"path": file})).expect_err("must time out");
    assert_eq!(err.code, ErrorCode::Timeout, "unexpected: {err:?}");
    assert_eq!(err.details.as_ref().unwrap()["timeout_ms"], 300, "{err:?}");

    // An explicit timeout_ms still wins over the config value.
    let out = run("python.run_file", json!({"path": file, "timeout_ms": 5000}))
        .expect("explicit timeout_ms must win");
    assert_eq!(out["result"], 1);

    // A raised config value applies to the next call without timeout_ms.
    run(
        "config.set",
        json!({"values": {"python_timeout_ms": 5000}, "persist": false}),
    )
    .expect("set python_timeout_ms");
    let out = run("python.exec", json!({"code": sleep})).expect("must finish within 5000 ms");
    assert_eq!(out["result"], 1);
    let _ = std::fs::remove_file(&path);
}
