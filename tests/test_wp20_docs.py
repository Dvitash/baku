"""WP-20: docs generator coverage and documentation contract tests."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

from blender_agent.docs_gen import (
    check_commands_markdown,
    generate_commands_markdown,
)
from blender_agent_spec.registry import SPEC_REGISTRY
from blender_agent_spec.schema import CommandSpec

REPO_ROOT = Path(__file__).resolve().parents[1]
COMMANDS_PATH = REPO_ROOT / "docs" / "COMMANDS.md"
SCRIPT_PATH = REPO_ROOT / "scripts" / "generate_docs.py"


def _section(markdown: str, name: str) -> str:
    marker = f'<a id="cmd-{name}"></a>'
    assert marker in markdown, f"missing anchor for {name}"
    start = markdown.index(marker)
    next_start = markdown.find('<a id="cmd-', start + len(marker))
    return markdown[start:] if next_start == -1 else markdown[start:next_start]


def _run_script(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT_PATH), *args],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=60,
    )


def test_generated_markdown_covers_every_registered_command() -> None:
    specs = SPEC_REGISTRY.all()
    markdown = generate_commands_markdown()

    assert specs, "registry should contain at least the session commands"
    assert f"**{len(specs)} command" in markdown

    for category in SPEC_REGISTRY.by_category():
        assert f"## {category}" in markdown

    for spec in specs:
        section = _section(markdown, spec.name)
        assert f"### {spec.name}" in section
        assert ("**Mutating**" if spec.mutating else "**Read-only**") in section
        if spec.returns_image:
            assert "**Returns an image**" in section

        summary = " ".join(spec.summary.split()).replace("|", "\\|")
        description = " ".join(spec.description.split()).replace("|", "\\|")
        assert summary in section
        assert description in section

        for param in (spec.params_schema.get("properties") or {}):
            assert f"| `{param}` |" in section, f"{spec.name} is missing param row {param}"
        for field in (spec.result_schema.get("properties") or {}):
            assert f"| `{field}` |" in section, f"{spec.name} is missing result row {field}"

        for example in spec.examples or []:
            params = example.get("params") or {}
            rendered = json.dumps(params, indent=2, ensure_ascii=False)
            assert rendered in section, f"{spec.name} example is not rendered"


def test_generated_markdown_is_deterministic() -> None:
    assert generate_commands_markdown() == generate_commands_markdown()


def test_generator_reads_the_registry_not_a_hardcoded_list() -> None:
    class FakeRegistry:
        def __init__(self, specs: list[CommandSpec]) -> None:
            self._specs = specs

        def all(self) -> list[CommandSpec]:
            return sorted(self._specs, key=lambda spec: spec.name)

        def by_category(self) -> dict[str, list[CommandSpec]]:
            grouped: dict[str, list[CommandSpec]] = {}
            for spec in self.all():
                grouped.setdefault(spec.category, []).append(spec)
            return dict(sorted(grouped.items()))

    fake_spec = CommandSpec(
        name="fake.command",
        category="fake",
        summary="A command that exists only in the test registry.",
        description="Proves the generator is data-driven.",
        params_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "A label."},
                "options": {
                    "type": "object",
                    "properties": {
                        "loud": {"type": "boolean", "default": False},
                    },
                    "required": ["loud"],
                },
            },
            "required": ["name"],
        },
        result_schema={
            "type": "object",
            "properties": {"ok": {"type": "boolean"}},
            "required": ["ok"],
        },
        examples=[{"params": {"name": "x", "options": {"loud": True}}, "note": "demo"}],
        mutating=False,
    )

    markdown = generate_commands_markdown(FakeRegistry([fake_spec]))

    assert "fake.command" in markdown
    assert "session.ping" not in markdown
    assert "| `options.loud` |" in markdown
    assert "`false`" in markdown
    assert '"loud": true' in markdown
    assert "**Read-only**" in markdown


def test_committed_commands_markdown_is_current() -> None:
    assert COMMANDS_PATH.is_file(), "docs/COMMANDS.md must be committed"
    expected = generate_commands_markdown()
    assert COMMANDS_PATH.read_text(encoding="utf-8") == expected

    ok, message = check_commands_markdown(COMMANDS_PATH)
    assert ok, message


def test_generate_docs_script_check_passes() -> None:
    result = _run_script("--check")
    assert result.returncode == 0, result.stdout + result.stderr
    assert "up to date" in result.stdout


def test_generate_docs_script_writes_and_detects_stale_output(tmp_path: Path) -> None:
    target = tmp_path / "COMMANDS.md"

    written = _run_script("--output", str(target))
    assert written.returncode == 0, written.stdout + written.stderr
    assert target.is_file()
    assert "Wrote" in written.stdout

    current = _run_script("--check", "--output", str(target))
    assert current.returncode == 0, current.stdout + current.stderr

    target.write_text("stale\n", encoding="utf-8")
    stale = _run_script("--check", "--output", str(target))
    assert stale.returncode == 1
    assert "out of date" in stale.stderr

    target.unlink()
    missing = _run_script("--check", "--output", str(target))
    assert missing.returncode == 1
    assert "missing" in missing.stderr


def test_agent_guide_teaches_the_observe_act_loop_and_escape_hatches() -> None:
    text = (REPO_ROOT / "docs" / "AGENT_GUIDE.md").read_text(encoding="utf-8")
    required = [
        "observe-act loop",
        "scene.inspect",
        "scene.object_inspect",
        "scene.validate",
        "snapshot.save",
        "snapshot.restore",
        "snapshot.branch",
        "snapshot.diff",
        "render.preview",
        "render.contact_sheet",
        "render.sequence",
        "is_blank",
        "Render budget",
        "DRIVER_UNSAFE",
        "is_simple_expression",
        "allow_python_expr",
        "stepped_on_2s",
        "anim.pose_eval",
        "Escape hatches",
        "schema.search",
        "schema.describe",
        "rna.get",
        "rna.set",
        "ops.call",
        "script.exec",
        "headless_only",
        "Verification status",
    ]
    missing = [phrase for phrase in required if phrase not in text]
    assert not missing, f"AGENT_GUIDE.md is missing: {missing}"


def test_readme_is_a_working_quickstart_with_links_and_licensing() -> None:
    text = (REPO_ROOT / "README.md").read_text(encoding="utf-8")
    required = [
        "Quickstart",
        "uv sync --extra dev --python 3.13",
        "BLENDER_BIN",
        "ba daemon start",
        "ba daemon stop",
        "session.ping",
        "snapshot.save",
        "render.preview",
        "mcpServers",
        "ba mcp",
        "MIT",
        "GPL-3.0-or-later",
        "docs/ARCHITECTURE.md",
        "docs/PROTOCOL.md",
        "docs/COMMANDS.md",
        "docs/AGENT_GUIDE.md",
        "docs/RESEARCH.md",
    ]
    missing = [phrase for phrase in required if phrase not in text]
    assert not missing, f"README.md is missing: {missing}"
