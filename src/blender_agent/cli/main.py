"""Entry point stub for `ba` CLI (full implementation owned by WP-18)."""

from __future__ import annotations

import json
import sys

from blender_agent_spec.registry import SPEC_REGISTRY


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if not args or args[0] in ("-h", "--help", "commands"):
        print(json.dumps({"commands": SPEC_REGISTRY.names()}, indent=2))
        return 0
    print("CLI stub — see WP-18", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
