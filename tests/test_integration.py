"""End-to-end cross-WP integration tests across all merged packages."""

from __future__ import annotations

import io
import json
import os
import tempfile
import uuid
from pathlib import Path

from blender_agent.cli.main import main as cli_main
from blender_agent.client import BlenderClient
from blender_agent.mcp.server import MCPServer
from blender_agent.supervisor import SessionManager
from blender_agent_spec.registry import SPEC_REGISTRY


def test_all_56_commands_registered_in_daemon_and_mcp(client: BlenderClient) -> None:
    info = client.call("session.info")
    spec_names = SPEC_REGISTRY.names()
    assert len(spec_names) == 56
    assert sorted(info["commands"]) == spec_names

    mcp = MCPServer(client=client)
    tools_resp = mcp.handle_message({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})
    mcp_names = sorted(t["name"] for t in tools_resp["result"]["tools"])
    assert mcp_names == sorted(s.mcp_tool_name() for s in SPEC_REGISTRY.all())


def test_cross_wp_scene_rig_anim_snapshot_preview_pipeline(client: BlenderClient, tmp_path: Path) -> None:
    # Build geometry + procedural bmesh + clay material + rig + 2s animation + camera/light/world
    client.call("object.create", {"name": "Head", "type": "ico_sphere", "location": [0, 0, 1.0], "smooth": True, "params": {"subdivisions": 2}})
    client.call("mesh.bmesh_ops", {"object": "Head", "ops": [{"op": "noise_displace", "strength": 0.08, "scale": 2.0, "seed": 7}]})
    client.call("object.create", {"name": "Jaw", "type": "cube", "location": [0, -0.4, 0.5], "scale": [0.45, 0.35, 0.25], "parent": "Head"})

    # Material shorthand + nodegraph.inspect coexistence
    client.call("material.create", {"name": "Clay", "base_color": [0.78, 0.42, 0.28, 1.0], "clay_preset": True, "assign_to": ["Head", "Jaw"]})
    ng = client.call("nodegraph.inspect", {"target_type": "material", "target": "Clay"})
    assert ng["node_count"] >= 4

    # Geometry Nodes + modifier stack coexistence
    client.call("modifier.add", {"object": "Head", "type": "SUBSURF", "name": "Sub", "props": {"levels": 1, "render_levels": 1}})
    client.call(
        "geonodes.apply",
        {
            "object": "Jaw",
            "modifier": "GN",
            "interface_inputs": [
                {"name": "Geometry", "socket_type": "NodeSocketGeometry"},
                {"name": "ZShift", "socket_type": "NodeSocketFloat", "default": 0.0},
            ],
            "interface_outputs": [{"name": "Geometry", "socket_type": "NodeSocketGeometry"}],
            "nodes": [
                {"name": "Combine", "type": "ShaderNodeCombineXYZ"},
                {"name": "SetPos", "type": "GeometryNodeSetPosition"},
            ],
            "links": [
                {"from": "Group Input.Geometry", "to": "SetPos.Geometry"},
                {"from": "Group Input.ZShift", "to": "Combine.Z"},
                {"from": "Combine.Vector", "to": "SetPos.Offset"},
                {"from": "SetPos.Geometry", "to": "Group Output.Geometry"},
            ],
            "input_values": {"ZShift": 0.05},
        },
    )

    # Controls + guarded simple-expression driver + 2s keyframes
    client.call(
        "rig.define_controls",
        {
            "object": "CTRL_Head",
            "create_empty_if_missing": True,
            "controls": [{"name": "jaw_open", "default": 0.0, "min": 0.0, "max": 1.0}],
        },
    )
    drv = client.call(
        "rig.drive",
        {
            "object": "Jaw",
            "data_path": "rotation_euler",
            "index": 0,
            "expression": "jaw_open * -0.5",
            "variables": [{"name": "jaw_open", "type": "SINGLE_PROP", "target": "CTRL_Head", "data_path": '["jaw_open"]'}],
        },
    )
    assert drv["is_simple_expression"] is True
    assert drv["is_valid"] is True

    client.call(
        "anim.keyframe",
        {
            "object": "CTRL_Head",
            "data_path": '["jaw_open"]',
            "keys": [[1, 0.0, "LINEAR"], [5, 1.0, "LINEAR"]],
            "stepped_on_2s": True,
        },
    )
    p1 = client.call("anim.pose_eval", {"frame": 1, "objects": ["Jaw"]})
    p2 = client.call("anim.pose_eval", {"frame": 2, "objects": ["Jaw"]})
    p5 = client.call("anim.pose_eval", {"frame": 5, "objects": ["Jaw"]})
    # Stepped on 2s (offset 1): frame 2 holds frame 1; frame 5 is rotated by -0.5 rad
    assert abs(p1["objects"]["Jaw"]["local_rotation_euler"][0] - p2["objects"]["Jaw"]["local_rotation_euler"][0]) < 1e-4
    assert abs(p5["objects"]["Jaw"]["local_rotation_euler"][0] - (-0.5)) < 1e-3

    # Camera, light, world, validate
    client.call("camera.configure", {"name": "Cam", "location": [0, -4.5, 1.4], "look_at": [0, 0, 0.9], "lens": 50.0})
    client.call("light.configure", {"name": "Key", "light_type": "AREA", "location": [3, -3, 4], "energy": 500, "look_at": [0, 0, 1]})
    client.call("world.configure", {"color": [0.05, 0.05, 0.07], "strength": 0.6})
    val = client.call("scene.validate")
    assert val["ok"] is True

    # Snapshot -> mutate -> diff -> restore
    snap = client.call("snapshot.save", {"name": "good_head"})
    assert Path(snap["path"]).is_file()
    client.call("object.transform", {"name": "Head", "location": [10, 0, 1]})
    diff = client.call("snapshot.diff", {"name": "good_head"})
    assert "Head" in diff["modified"]
    client.call("snapshot.restore", {"name": "good_head"})
    insp = client.call("scene.object_inspect", {"name": "Head"})
    assert abs(insp["transform"]["location"][0]) < 1e-4

    # Tiny preview & 2-frame contact sheet
    prev = client.call("render.preview", {"out": str(tmp_path / "prev.png"), "width": 160, "height": 90, "samples": 2, "frame": 5})
    assert prev["width"] == 160 and prev["height"] == 90
    assert prev["stats"]["is_blank"] is False

    sheet = client.call("render.contact_sheet", {"out": str(tmp_path / "sheet.png"), "frames": [1, 5], "cols": 2, "tile_width": 160, "tile_height": 90, "samples": 2})
    assert Path(sheet["path"]).is_file()
    assert sheet["cols"] == 2 and sheet["rows"] == 1


def test_cli_snapshot_crash_recovery_and_mcp_wire(tmp_path: Path, monkeypatch) -> None:
    runtime = Path(tempfile.mkdtemp(prefix="ba-int-"))
    session_id = f"int-{uuid.uuid4().hex[:8]}"
    monkeypatch.setenv("XDG_RUNTIME_DIR", str(runtime))
    mgr = SessionManager(runtime_dir=runtime)
    try:
        # Start session & save a snapshot through SessionManager.call
        mgr.call(session_id, "object.create", {"name": "Survivor", "type": "cube"})
        snap = mgr.call(session_id, "snapshot.save", {"name": "cp1"})
        assert Path(snap["path"]).is_file()

        # Verify persisted last_snapshot_path in session record
        rec = json.loads((runtime / "blender-agent" / "sessions" / f"{session_id}.json").read_text())
        assert rec.get("last_snapshot_path") == snap["path"]

        # Verify ba mcp subcommand wires straight to real MCP server over stdio
        stdin_buf = io.StringIO(
            json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}) + "\n"
            + json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "scene_inspect", "arguments": {}}}) + "\n"
        )
        stdout_buf = io.StringIO()
        monkeypatch.setattr("sys.stdin", stdin_buf)
        monkeypatch.setattr("sys.stdout", stdout_buf)
        rc = cli_main(["--session", session_id, "mcp"])
        assert rc == 0
        lines = [json.loads(line) for line in stdout_buf.getvalue().splitlines() if line.strip()]
        assert lines[0]["result"]["serverInfo"]["name"] == "blender-agent"
        scene_res = json.loads(lines[1]["result"]["content"][0]["text"])
        assert any(o["name"] == "Survivor" for o in scene_res["objects"])
    finally:
        mgr.stop(session_id)
