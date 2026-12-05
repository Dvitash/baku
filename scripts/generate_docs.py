#!/usr/bin/env python3
"""Generate or verify ``docs/COMMANDS.md`` from the single-source command registry.

Usage::

    uv run python scripts/generate_docs.py            # write docs/COMMANDS.md
    uv run python scripts/generate_docs.py --check    # fail if stale (CI)
    uv run python scripts/generate_docs.py --stdout   # print, do not write
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
SRC_DIR = REPO_ROOT / "src"
if str(SRC_DIR) not in sys.path:
    sys.path.insert(0, str(SRC_DIR))

from blender_agent.docs_gen import (  # noqa: E402  (path bootstrap must run first)
    check_commands_markdown,
    generate_commands_markdown,
    write_commands_markdown,
)

DEFAULT_OUTPUT = REPO_ROOT / "docs" / "COMMANDS.md"


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Generate docs/COMMANDS.md from SPEC_REGISTRY."
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Exit non-zero when the output file is missing or out of date.",
    )
    parser.add_argument(
        "--stdout",
        action="store_true",
        help="Print the generated Markdown instead of writing a file.",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=DEFAULT_OUTPUT,
        help=f"Output path (default: {DEFAULT_OUTPUT}).",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)

    if args.stdout:
        if args.check:
            print("--stdout and --check are mutually exclusive", file=sys.stderr)
            return 2
        sys.stdout.write(generate_commands_markdown())
        return 0

    if args.check:
        ok, message = check_commands_markdown(args.output)
        print(message, file=sys.stdout if ok else sys.stderr)
        return 0 if ok else 1

    changed = write_commands_markdown(args.output)
    state = "Wrote" if changed else "Unchanged"
    print(f"{state} {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
