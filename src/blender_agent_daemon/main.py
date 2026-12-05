"""Entry point executed inside `blender -b --factory-startup -P main.py` (GPL-3.0-or-later)."""

from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path

# Ensure repo src/ is importable inside Blender's bundled Python
_SRC_DIR = str(Path(__file__).resolve().parents[1])
if _SRC_DIR not in sys.path:
    sys.path.insert(0, _SRC_DIR)

from blender_agent_daemon.server import serve  # noqa: E402


def _parse_args() -> argparse.Namespace:
    argv = sys.argv
    extra = argv[argv.index("--") + 1 :] if "--" in argv else []
    parser = argparse.ArgumentParser(prog="blender_agent_daemon")
    parser.add_argument("--socket", required=True, help="Unix socket path to bind")
    parser.add_argument("--session-id", default="default", help="Logical session identifier")
    parser.add_argument("--log-file", default=None, help="Optional daemon log file path")
    parser.add_argument("--token-file", default=None, help="Optional file containing auth token")
    return parser.parse_args(extra)


def main() -> int:
    args = _parse_args()
    token = os.environ.get("BLENDER_AGENT_TOKEN")
    if not token and args.token_file and os.path.isfile(args.token_file):
        token = Path(args.token_file).read_text(encoding="utf-8").strip()
    return serve(
        socket_path=args.socket,
        session_id=args.session_id,
        token=token or None,
        log_file=args.log_file,
    )


if __name__ == "__main__":
    raise SystemExit(main())
