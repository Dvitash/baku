//! docs/AGENT_GUIDE.md "Code mode": its example and recipes stay in step with the tools.
//!
//! The example lives in docs/examples/code-mode-shots.js and the guide embeds it
//! verbatim. Every `tools.ba.<tool>({...})` call in the guide's code-mode section and
//! in the file must name a registered MCP tool and pass only that command's parameter
//! names (canonical ones: deprecated names are not in the specs), with every required
//! one present. The live test runs the file through `ba mcp` stdio with
//! docs/examples/run-code-mode.mjs, which hands a script results and errors the way
//! OpenCode code mode does, in an auto-started GPU-free daemon (Cycles on the CPU,
//! tiny frames); it is skipped when neither node nor bun is on PATH.

use ba_mcp::tools::DESCRIBE_TOOL;
use ba_spec::SpecRegistry;
use ba_spec::job_options::{JOB_OPTION_KEYS, accepts_job_options};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

const EXAMPLE: &str = "docs/examples/code-mode-shots.js";

fn repo_file(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("read {}: {e}", full.display()))
}

/// The guide's "Code mode" section, up to the next level-2 heading.
fn code_mode_section(guide: &str) -> &str {
    let start = guide
        .find("\n## Code mode")
        .expect("AGENT_GUIDE has a Code mode section");
    let rest = &guide[start + 1..];
    let end = rest.find("\n## ").map_or(rest.len(), |end| end + 1);
    &rest[..end]
}

fn js_blocks(markdown: &str) -> Vec<&str> {
    markdown
        .split("```js\n")
        .skip(1)
        .map(|block| &block[..block.find("```").expect("closed js fence")])
        .collect()
}

/// One `tools.ba.<tool>(...)` call: the tool, and the top-level keys of its argument
/// when that is an object literal (None for any other argument). `spread` is true
/// when the literal spreads another object, so required keys cannot be checked.
#[derive(Debug)]
struct Call {
    tool: String,
    keys: Option<Vec<String>>,
    spread: bool,
}

fn tool_calls(source: &str) -> Vec<Call> {
    let mut calls = Vec::new();
    let mut rest = source;
    while let Some(at) = rest.find("tools.ba.") {
        rest = &rest[at + "tools.ba.".len()..];
        let name_len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let tool = rest[..name_len].to_string();
        let after = rest[name_len..].trim_start();
        assert!(after.starts_with('('), "tools.ba.{tool} is not called");
        let argument = after[1..].trim_start();
        let (keys, spread) = if argument.starts_with('{') {
            let (keys, spread) = object_keys(argument);
            (Some(keys), spread)
        } else {
            (None, false)
        };
        calls.push(Call { tool, keys, spread });
    }
    calls
}

/// Top-level keys of the object literal `text` starts with: `key: value`,
/// `"key": value` and shorthand `key`, skipping strings, template literals and
/// nested brackets. Returns whether it has a `...spread`.
fn object_keys(text: &str) -> (Vec<String>, bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut keys = Vec::new();
    let mut spread = false;
    let mut depth = 0usize;
    let mut expect_key = true;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '"' | '\'' | '`' => {
                let start = i;
                i = skip_string(&chars, i);
                if depth == 1 && expect_key && c != '`' {
                    keys.push(chars[start + 1..i - 1].iter().collect());
                    expect_key = false;
                }
                continue;
            }
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            ',' if depth == 1 => expect_key = true,
            ':' if depth == 1 => expect_key = false,
            '.' if depth == 1 && expect_key && chars[i..].starts_with(&['.', '.', '.']) => {
                spread = true;
                expect_key = false;
                i += 3;
                continue;
            }
            c if depth == 1 && expect_key && (c.is_ascii_alphabetic() || c == '_' || c == '$') => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$')
                {
                    i += 1;
                }
                keys.push(chars[start..i].iter().collect());
                expect_key = false;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    (keys, spread)
}

/// Index just past the string literal opening at `start` (template literals skip
/// their `${...}` parts by brace depth).
fn skip_string(chars: &[char], start: usize) -> usize {
    let quote = chars[start];
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '$' if quote == '`' && chars.get(i + 1) == Some(&'{') => {
                let mut depth = 0;
                while i < chars.len() {
                    match chars[i] {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            c if c == quote => return i + 1,
            _ => {}
        }
        i += 1;
    }
    panic!("unterminated string literal");
}

/// Parameter names a schema accepts at the top level, alternatives included.
fn schema_properties(schema: &Value, out: &mut BTreeSet<String>) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        out.extend(properties.keys().cloned());
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        for alternative in schema
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            schema_properties(alternative, out);
        }
    }
}

fn check_calls(source: &str, origin: &str, registry: &SpecRegistry) -> usize {
    let calls = tool_calls(source);
    for call in &calls {
        if call.tool == DESCRIBE_TOOL {
            assert_eq!(
                call.keys.as_deref(),
                Some(&["command".to_string()][..]),
                "{origin}: {call:?}"
            );
            continue;
        }
        let spec = registry
            .all()
            .into_iter()
            .find(|spec| spec.mcp_tool_name() == call.tool)
            .unwrap_or_else(|| panic!("{origin}: tools.ba.{} is no MCP tool", call.tool));
        let Some(keys) = &call.keys else { continue };
        let mut allowed = BTreeSet::new();
        schema_properties(&spec.params_schema, &mut allowed);
        if accepts_job_options(&spec.name) {
            allowed.extend(JOB_OPTION_KEYS.iter().map(|key| key.to_string()));
        }
        for key in keys {
            assert!(
                allowed.contains(key),
                "{origin}: tools.ba.{} has no parameter '{key}' (accepts {allowed:?})",
                call.tool
            );
        }
        if !call.spread {
            for required in spec.params_schema["required"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let required = required.as_str().unwrap();
                assert!(
                    keys.iter().any(|key| key == required),
                    "{origin}: tools.ba.{} misses required '{required}'",
                    call.tool
                );
            }
        }
    }
    calls.len()
}

#[test]
fn guide_embeds_the_example_verbatim() {
    let guide = repo_file("docs/AGENT_GUIDE.md");
    let example = repo_file(EXAMPLE);
    assert!(
        code_mode_section(&guide).contains(&format!("```js\n{example}```")),
        "docs/AGENT_GUIDE.md must embed {EXAMPLE} unchanged in a js block"
    );
}

#[test]
fn code_mode_calls_match_the_tools() {
    let registry = SpecRegistry::load_all();
    let example = repo_file(EXAMPLE);
    let example_calls = check_calls(&example, EXAMPLE, &registry);
    assert!(
        example_calls >= 15,
        "parsed only {example_calls} calls in {EXAMPLE}"
    );
    let guide = repo_file("docs/AGENT_GUIDE.md");
    let blocks = js_blocks(code_mode_section(&guide));
    assert!(
        blocks.len() >= 7,
        "example, error helper and recipes: {}",
        blocks.len()
    );
    let mut guide_calls = 0;
    for (index, block) in blocks.iter().enumerate() {
        guide_calls += check_calls(
            block,
            &format!("AGENT_GUIDE code-mode block {index}"),
            &registry,
        );
    }
    assert!(
        guide_calls > example_calls,
        "recipes add calls: {guide_calls}"
    );
}

#[test]
fn key_parser_reads_literals() {
    let calls = tool_calls(
        r#"await tools.ba.camera_fit({ camera: shot.camera, objects: ["a", "b"], "fill": f({x: 1}), apply })
        await tools.ba.job_wait({ job_id, label: `${a.b}, c: d`, ...rest })
        await tools.ba[name](args); await tools.ba.scene_inspect(args)"#,
    );
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].tool, "camera_fit");
    assert_eq!(
        calls[0].keys.as_ref().unwrap(),
        &["camera", "objects", "fill", "apply"]
    );
    assert!(!calls[0].spread);
    assert_eq!(calls[1].keys.as_ref().unwrap(), &["job_id", "label"]);
    assert!(calls[1].spread);
    assert!(calls[2].keys.is_none());
}

fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    names.iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

#[test]
fn example_runs_through_ba_mcp() {
    let Some(js) = find_on_path(&["node", "bun"]) else {
        eprintln!("skipped: neither node nor bun is on PATH");
        return;
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let runtime = std::env::temp_dir().join(format!("ba-code-mode-example-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&runtime);
    std::fs::create_dir_all(&runtime).unwrap();
    let session = format!("code-mode-example-{}", std::process::id());
    let path = format!("{}:/usr/bin:/bin", js.parent().unwrap().display());
    let ba = env!("CARGO_BIN_EXE_ba");
    let output = Command::new(&js)
        .current_dir(&root)
        .args([
            "docs/examples/run-code-mode.mjs",
            EXAMPLE,
            "--session",
            &session,
        ])
        .env_clear()
        .env("PATH", &path)
        .env("BA", ba)
        .env("BLENDER_AGENT_RUNTIME_DIR", &runtime)
        .output()
        .unwrap();
    let _ = Command::new(ba)
        .args(["daemon", "stop", "--session", &session])
        .env_clear()
        .env("PATH", &path)
        .env("BLENDER_AGENT_RUNTIME_DIR", &runtime)
        .output();
    let _ = std::fs::remove_dir_all(&runtime);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    let result: Value = serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("{stdout}"));

    assert_eq!(
        result["shots"],
        serde_json::json!(["sh010 CamWide 1-12", "sh020 CamClose 13-24"])
    );
    let missing = result["health"]["no_material"]["items"].as_array().unwrap();
    assert!(missing.iter().any(|name| name == "Hero"), "{result}");
    let framing = result["framing"].as_array().unwrap();
    assert_eq!(framing[0]["fixed"], false, "{result}");
    assert_eq!(framing[1]["fixed"], true, "{result}");
    assert_eq!(framing[1]["before"][1]["in_frame"], false, "{result}");
    for shot in framing {
        for row in shot["after"].as_array().unwrap() {
            assert_eq!(row["in_frame"], true, "{result}");
            assert_eq!(row["cropped"], serde_json::json!([]), "{result}");
        }
    }
    assert_eq!(result["contact_sheet"]["tiles_rendered"], 4, "{result}");
    let sheet = PathBuf::from(result["contact_sheet"]["path"].as_str().unwrap());
    assert!(sheet.is_file(), "{result}");
    assert_eq!(result["sequence"]["state"], "succeeded", "{result}");
    assert_eq!(result["sequence"]["frames"], 6, "{result}");
    let _ = std::fs::remove_dir_all(sheet.parent().unwrap());
}
