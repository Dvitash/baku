//! RS-18 tests: deterministic COMMANDS.md generation, --check freshness, and
//! agent-first documentation completeness for every registered spec.

use ba_docs::{
    CheckStatus, WriteOutcome, check_commands_markdown, check_rendered, first_diff_line,
    generate_commands_markdown, generate_commands_markdown_from, is_generated,
    write_commands_markdown,
};
use ba_spec::{CommandExample, CommandPlane, CommandSpec, SpecRegistry};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "ba_docs_rs18_{}_{}_{}",
        std::process::id(),
        stamp,
        tag
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn demo_spec() -> CommandSpec {
    CommandSpec {
        name: "demo.thing".into(),
        category: "demo".into(),
        summary: "Do a | thing.".into(),
        description: "Line one\nline two.".into(),
        when_to_use: "When demoing an agent workflow.".into(),
        side_effects: "Changes the demo scene.".into(),
        cost_hint: "< 1 ms".into(),
        params_schema: json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Target | name"},
                "rig": {
                    "type": "object",
                    "properties": {
                        "depth": {"type": "integer", "minimum": 0, "maximum": 8, "default": 2},
                        "mode": {"type": "string", "enum": ["fast", "full"]}
                    },
                    "required": ["depth"]
                },
                "points": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {"x": {"type": "number"}},
                        "required": ["x"]
                    }
                },
                "kind": {"anyOf": [{"type": "string"}, {"type": "number"}]},
                "flags": {"type": "array", "items": {"type": "boolean"}}
            },
            "required": ["name"],
            "additionalProperties": false
        }),
        result_schema: json!({
            "type": "object",
            "properties": {"ok": {"type": "boolean"}, "path": {"type": "string"}}
        }),
        examples: vec![
            CommandExample {
                params: json!({"name": "x"}),
                note: "Minimal".into(),
            },
            CommandExample {
                params: json!({"name": "y", "rig": {"depth": 3}}),
                note: "Nested".into(),
            },
        ],
        mutating: true,
        returns_image: false,
        plane: CommandPlane::Scene,
    }
}

#[test]
fn generated_markdown_is_deterministic_and_covers_registry() {
    let registry = SpecRegistry::load_all();
    let first = generate_commands_markdown(&registry);
    let second = generate_commands_markdown(&registry);
    assert_eq!(first, second, "generation must be byte-identical");
    assert!(is_generated(&first));
    assert!(first.starts_with("# blender-agent command reference\n"));
    for spec in registry.all() {
        assert!(
            first.contains(&format!("### `{}`", spec.name)),
            "missing section for {}",
            spec.name
        );
        assert!(
            first.contains(&format!("<a id=\"cmd-{}\"></a>", spec.name)),
            "missing anchor for {}",
            spec.name
        );
    }
    let count = registry.all().len();
    assert!(first.contains(&format!("covers **{count} ")));
    let by_cat = registry.by_category();
    let (category, specs) = by_cat.iter().next().unwrap();
    let cat_count = specs.len();
    let noun = if cat_count == 1 {
        "command"
    } else {
        "commands"
    };
    assert!(
        first.contains(&format!("## {category} ({cat_count} {noun})")),
        "category heading carries its command count"
    );
    assert!(!first.contains("NaN"));
}

#[test]
fn categories_and_commands_are_sorted() {
    let registry = SpecRegistry::load_all();
    let md = generate_commands_markdown(&registry);
    let categories: Vec<&str> = md
        .lines()
        .filter_map(|l| l.strip_prefix("## "))
        .filter(|l| !l.starts_with("Contents"))
        .map(|l| l.split(" (").next().unwrap_or(l))
        .collect();
    let mut sorted = categories.clone();
    sorted.sort();
    assert_eq!(categories, sorted, "categories must be sorted");

    for commands in registry.by_category().values() {
        let mut prev = "";
        for spec in commands {
            assert!(spec.name.as_str() >= prev, "commands must be name-sorted");
            prev = spec.name.as_str();
        }
    }
}

#[test]
fn nested_params_are_flattened_with_types_and_required_flags() {
    let spec = demo_spec();
    let md = generate_commands_markdown_from(&[&spec]);

    assert!(md.contains("| `name` | string (len >= 1) | yes | Target \\| name |"));
    assert!(md.contains("| `rig` | object | no |"));
    assert!(md.contains("| `rig.depth` | integer (min 0, max 8) | yes | default: 2 |"));
    assert!(md.contains("| `rig.mode` | enum(\"fast\" | \"full\") | no |"));
    assert!(md.contains("| `points` | array<object> | no |"));
    assert!(md.contains("| `points[].x` | number | yes |"));
    assert!(md.contains("| `flags` | array<boolean> | no |"));
    assert!(md.contains("| `kind` | number | string | no |"));
    assert!(md.contains("| `ok` | boolean |"));
}

#[test]
fn descriptions_are_collapsed_and_pipes_escaped() {
    let spec = demo_spec();
    let md = generate_commands_markdown_from(&[&spec]);
    assert!(md.contains("**Description:** Line one line two."));
    assert!(md.contains("Do a \\| thing."));
    assert!(!md.contains("Line one\nline two"));
}

#[test]
fn examples_are_rendered_as_stable_json_blocks() {
    let spec = demo_spec();
    let md = generate_commands_markdown_from(&[&spec]);
    assert!(md.contains("**Example 1:** (Minimal)"));
    assert!(md.contains("**Example 2:** (Nested)"));
    assert!(md.contains("```json\n{\n  \"name\": \"x\"\n}\n```"));
    assert_eq!(md.matches("```json").count(), 2);
    assert_eq!(md.matches("\n```\n").count(), 2, "fenced blocks must close");
    assert!(md.contains("**Cost:** < 1 ms"));
    assert!(md.contains("**Mutating:** yes"));
    assert!(md.contains("**Returns image:** no"));
    assert!(md.contains("**Plane:** scene"));
}

#[test]
fn empty_registry_renders_a_valid_header() {
    let md = generate_commands_markdown_from(&[]);
    assert!(md.contains("covers **0 commands** in **0 categories**"));
    assert!(is_generated(&md));
}

#[test]
fn write_then_check_round_trip() {
    let dir = temp_dir("roundtrip");
    let path = dir.join("docs/COMMANDS.md");
    let registry = SpecRegistry::load_all();

    let written = write_commands_markdown(&registry, &path).unwrap();
    assert!(matches!(written, WriteOutcome::Written { .. }));
    assert!(path.is_file());
    assert_eq!(
        write_commands_markdown(&registry, &path).unwrap(),
        WriteOutcome::Unchanged
    );

    let outcome = check_commands_markdown(&registry, &path).unwrap();
    assert_eq!(outcome.status, CheckStatus::UpToDate);
    assert!(outcome.message(&path).contains("up to date"));

    std::fs::write(&path, "stale content\n").unwrap();
    let outcome = check_commands_markdown(&registry, &path).unwrap();
    assert!(matches!(outcome.status, CheckStatus::Stale { .. }));
    assert!(outcome.message(&path).contains("ba docs --write"));

    let missing = dir.join("docs/NOPE.md");
    let outcome = check_commands_markdown(&registry, &missing).unwrap();
    assert_eq!(outcome.status, CheckStatus::Missing);
    assert!(outcome.actual_bytes.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_line_is_one_based() {
    assert_eq!(first_diff_line("a\nb\nc\n", "a\nb\nc\n"), 4);
    assert_eq!(first_diff_line("a\nb\nc\n", "a\nX\nc\n"), 2);
    assert_eq!(first_diff_line("a\nb\nc\n", "a\nb\n"), 3);
    assert_eq!(first_diff_line("a\n", "a\nb\n"), 2);
    let outcome = check_rendered("a\nb\n", "a\nb\nc\n");
    assert_eq!(outcome.status, CheckStatus::Stale { first_diff_line: 3 });
}

#[test]
fn committed_reference_is_current_when_rust_generated() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/COMMANDS.md");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "docs/COMMANDS.md must be committed ({}): {e}",
            path.display()
        )
    });
    assert!(
        is_generated(&text),
        "docs/COMMANDS.md must be the generated reference; regenerate it with `ba docs --write`"
    );
    let registry = SpecRegistry::load_all();
    let outcome = check_commands_markdown(&registry, &path).unwrap();
    assert!(outcome.is_up_to_date(), "{}", outcome.message(&path));
}

#[test]
fn every_registered_spec_is_agent_first() {
    let registry = SpecRegistry::load_all();
    assert!(!registry.all().is_empty());
    for spec in registry.all() {
        let name = &spec.name;
        assert!(name.contains('.'), "{name}: expected category.command");
        assert!(!spec.category.trim().is_empty(), "{name}: empty category");
        assert!(!spec.summary.trim().is_empty(), "{name}: empty summary");
        assert!(
            !spec.description.trim().is_empty(),
            "{name}: empty description"
        );
        assert!(
            !spec.when_to_use.trim().is_empty(),
            "{name}: empty when_to_use"
        );
        assert!(
            !spec.side_effects.trim().is_empty(),
            "{name}: empty side_effects"
        );
        assert!(!spec.cost_hint.trim().is_empty(), "{name}: empty cost_hint");
        assert!(
            !spec.examples.is_empty(),
            "{name}: needs at least one example"
        );
        assert!(
            spec.params_schema.is_object(),
            "{name}: params_schema must be an object"
        );
        assert!(
            spec.result_schema.is_object(),
            "{name}: result_schema must be an object"
        );
        assert!(
            !spec.mcp_tool_name().contains('.'),
            "{name}: MCP name must not contain dots"
        );
    }
}
