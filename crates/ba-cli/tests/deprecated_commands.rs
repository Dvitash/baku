//! Deprecated whole commands at the CLI (ba_spec::deprecated::DEPRECATED_COMMANDS).

use serde_json::Value;

/// Deprecated commands: describe names the replacement, and a call is checked locally as the
/// replacement (an unknown parameter fails before any daemon).
#[test]
fn deprecated_commands_point_at_their_replacement() {
    let ba_output = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ba"))
            .arg("--no-start")
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    for (old, new) in ba_spec::deprecated::DEPRECATED_COMMANDS {
        let described: Value =
            serde_json::from_str(&ba_output(&["describe", old, "--json"])).unwrap();
        assert_eq!(described["deprecated"], true);
        assert_eq!(described["replacement"], *new);
        let error = ba_output(&[old, "--json", "{\"no_such_param\": 1}"]);
        assert!(
            error.contains("VALIDATION_ERROR") && error.contains("no_such_param"),
            "{error}"
        );
        assert!(!error.contains("UNKNOWN_COMMAND"), "{error}");
    }
}
