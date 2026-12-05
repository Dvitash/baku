"""Shared pytest fixtures for real headless Blender daemon integration tests."""

from __future__ import annotations

import os
import tempfile
import uuid
from pathlib import Path
from typing import Iterator

import pytest

from blender_agent.client import BlenderClient
from blender_agent.supervisor import DaemonSupervisor


@pytest.fixture(scope="session")
def daemon_supervisor() -> Iterator[DaemonSupervisor]:
    """Start one warm headless Blender daemon for the entire test session."""
    tmp_dir = Path(tempfile.mkdtemp(prefix="ba-pytest-"))
    sock_path = str(tmp_dir / "daemon.sock")
    sup = DaemonSupervisor(
        session_id=f"pytest-{uuid.uuid4().hex[:8]}",
        socket_path=sock_path,
        log_file=str(tmp_dir / "daemon.log"),
    )
    sup.start()
    try:
        yield sup
    finally:
        sup.stop()
        if tmp_dir.exists():
            for child in tmp_dir.iterdir():
                try:
                    child.unlink()
                except OSError:
                    pass
            try:
                tmp_dir.rmdir()
            except OSError:
                pass


@pytest.fixture(scope="session")
def daemon(daemon_supervisor: DaemonSupervisor) -> Iterator[BlenderClient]:
    """Session-scoped connected BlenderClient."""
    c = daemon_supervisor.client(timeout=120.0)
    c.connect()
    try:
        yield c
    finally:
        c.close()


@pytest.fixture()
def client(daemon: BlenderClient) -> BlenderClient:
    """Function-scoped client reset to a clean lightweight EEVEE scene before each test."""
    daemon.call(
        "session.reset",
        {
            "width": 320,
            "height": 180,
            "percentage": 100,
            "samples": 4,
            "clear_snapshots": True,
        },
    )
    return daemon
