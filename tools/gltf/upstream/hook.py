"""Test adapter, loaded before the unmodified Blender and Khronos drivers."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace

import bpy


def export(**kwargs):
    # .blend inputs go straight to the native engine. For a roundtrip, let
    # the real importer do its work and transfer the live scene to libbaku.
    with tempfile.TemporaryDirectory() as scratch:
        source = bpy.data.filepath
        if not source or Path(source).name == 'empty.blend':
            source = str(Path(scratch) / 'imported.blend')
            bpy.ops.wm.save_as_mainfile(filepath=source, copy=True, relative_remap=True)
        request = json.dumps(dict(scene=source, options=kwargs))
        result = subprocess.run([os.environ['BA_GLTF_WRITER']], input=request, text=True)
        if result.returncode:
            raise RuntimeError(f"Native glTF export failed ({result.returncode})")
    return {'FINISHED'}


# bpy.ops synthesizes its submodule on demand, so keep the override on bpy.ops.
bpy.ops.export_scene = SimpleNamespace(gltf=export)
