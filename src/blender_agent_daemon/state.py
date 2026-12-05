"""Mutable session state owned by the running Blender daemon (GPL-3.0-or-later)."""

from __future__ import annotations

import os
import shutil
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any


@dataclass
class DaemonState:
    session_id: str
    socket_path: str
    shm_dir: Path
    started_at: float = field(default_factory=time.monotonic)
    command_count: int = 0
    dirty: bool = False
    shutdown_requested: bool = False
    # Snapshot metadata (managed by snapshot.* handlers)
    snapshots: dict[str, dict[str, Any]] = field(default_factory=dict)
    snapshot_order: list[str] = field(default_factory=list)
    branches: dict[str, str | None] = field(default_factory=lambda: {"main": None})
    current_branch: str = "main"
    current_snapshot: str | None = None
    snapshot_seq: int = 0
    # Cached RNA/node-socket index (managed by schema.* handlers)
    schema_cache: dict[str, Any] | None = None

    @classmethod
    def create(cls, session_id: str, socket_path: str) -> "DaemonState":
        base = Path("/dev/shm") if Path("/dev/shm").is_dir() else Path("/tmp")
        shm_dir = base / "blender-agent" / f"{session_id}-{os.getpid()}"
        shm_dir.mkdir(parents=True, exist_ok=True)
        return cls(session_id=session_id, socket_path=socket_path, shm_dir=shm_dir)

    def clear_snapshots(self) -> int:
        removed = 0
        for meta in list(self.snapshots.values()):
            p = Path(meta.get("path", ""))
            if p.is_file():
                try:
                    p.unlink()
                    removed += 1
                except OSError:
                    pass
        self.snapshots.clear()
        self.snapshot_order.clear()
        self.branches = {"main": None}
        self.current_branch = "main"
        self.current_snapshot = None
        self.snapshot_seq = 0
        return removed

    def cleanup(self) -> None:
        if self.shm_dir.exists():
            shutil.rmtree(self.shm_dir, ignore_errors=True)
