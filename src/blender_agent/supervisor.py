"""Headless Blender daemon launcher and lifecycle supervisor (MIT).

Note: This file is owned and expanded by WP-17 with persistent named sessions,
on-demand auto-start, stale socket cleanup, and crash recovery.
"""

from __future__ import annotations

import os
import secrets
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

from .client import BlenderClient


def find_blender_binary(explicit: str | None = None) -> str:
    """Locate the stock Blender binary (BLENDER_BIN > ~/opt/blender/blender > PATH)."""
    candidates: list[str | None] = [
        explicit,
        os.environ.get("BLENDER_BIN"),
        os.path.expanduser("~/opt/blender/blender"),
        shutil.which("blender"),
    ]
    for cand in candidates:
        if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
            return os.path.abspath(cand)
    raise FileNotFoundError(
        "Could not locate stock Blender executable. Set BLENDER_BIN or install to ~/opt/blender/blender."
    )


def _daemon_entry_script() -> str:
    """Resolve the daemon main.py path without importing blender_agent_daemon."""
    src_root = Path(__file__).resolve().parents[1]
    script = src_root / "blender_agent_daemon" / "main.py"
    if not script.is_file():
        raise FileNotFoundError(f"Daemon entry script not found: {script}")
    return str(script)


class DaemonSupervisor:
    """Starts, connects to, and cleanly stops a headless Blender daemon process."""

    def __init__(
        self,
        session_id: str = "default",
        socket_path: str | None = None,
        blender_bin: str | None = None,
        token: str | None = None,
        log_file: str | None = None,
        boot_timeout: float = 20.0,
    ) -> None:
        self.session_id = session_id
        self.blender_bin = find_blender_binary(blender_bin)
        runtime_dir = Path(os.environ.get("XDG_RUNTIME_DIR") or f"/tmp/blender-agent-{os.getuid()}")
        runtime_dir.mkdir(parents=True, exist_ok=True)
        self.socket_path = socket_path or str(runtime_dir / f"ba-{session_id}.sock")
        self.token = token if token is not None else secrets.token_hex(16)
        self.log_file = log_file
        self.boot_timeout = boot_timeout
        self.proc: subprocess.Popen[str] | None = None
        self.boot_ms: float = 0.0

    def start(self) -> BlenderClient:
        if self.proc is not None and self.proc.poll() is None:
            return self.client()

        Path(self.socket_path).parent.mkdir(parents=True, exist_ok=True)
        if os.path.exists(self.socket_path):
            os.unlink(self.socket_path)

        cmd = [
            self.blender_bin,
            "-b",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "-P",
            _daemon_entry_script(),
            "--",
            "--socket",
            self.socket_path,
            "--session-id",
            self.session_id,
        ]
        if self.log_file:
            cmd.extend(["--log-file", self.log_file])

        env = os.environ.copy()
        if self.token:
            env["BLENDER_AGENT_TOKEN"] = self.token

        t0 = time.perf_counter()
        self.proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )

        deadline = time.monotonic() + self.boot_timeout
        assert self.proc.stdout is not None
        ready = False
        collected_stdout: list[str] = []
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                stderr_out = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(
                    f"Blender daemon exited early (rc={self.proc.returncode}). "
                    f"stdout={''.join(collected_stdout)!r} stderr={stderr_out[-1000:]!r}"
                )
            line = self.proc.stdout.readline()
            if line:
                collected_stdout.append(line)
                if line.startswith("READY "):
                    ready = True
                    break
            else:
                time.sleep(0.01)

        if not ready:
            self.stop()
            raise TimeoutError(f"Blender daemon failed to become READY within {self.boot_timeout}s")

        self.boot_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        for stream in (self.proc.stdout, self.proc.stderr):
            if stream is not None:
                t = threading.Thread(target=lambda s=stream: [None for _ in s], daemon=True)
                t.start()
        return self.client()

    def client(self, timeout: float = 120.0) -> BlenderClient:
        return BlenderClient(self.socket_path, token=self.token, timeout=timeout)

    def stop(self, timeout: float = 5.0) -> None:
        if self.proc is not None and self.proc.poll() is None:
            try:
                with self.client(timeout=2.0) as c:
                    c.call("session.shutdown")
            except Exception:
                pass
            try:
                self.proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=3.0)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=2.0)
        self.proc = None
        if os.path.exists(self.socket_path):
            try:
                os.unlink(self.socket_path)
            except OSError:
                pass

    def __enter__(self) -> BlenderClient:
        return self.start()

    def __exit__(self, *_exc: Any) -> None:
        self.stop()