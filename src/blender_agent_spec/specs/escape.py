"""Escape-hatch command specifications: RNA paths, operators, and scripts (MIT)."""

from __future__ import annotations

from ..schema import CommandSpec

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="rna.get",
        category="escape",
        summary="Read any Blender RNA value by a safe dot/bracket path.",
        description=(
            "Resolves a dot/bracket path rooted at bpy.data or bpy.context.scene without "
            "using eval (for example 'scene.render.fps', 'objects[\"Cube\"].location', "
            "'materials[\"Mat\"].node_tree.nodes[0].inputs[0].default_value'). Returns a "
            "JSON-serialized value plus basic RNA metadata such as readonly, enum choices "
            "and array length. Use this to inspect properties before rna.set."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "minLength": 1,
                    "description": (
                        "RNA path. Segments are attributes separated by dots; collections "
                        "use ['Name'] or [index]. Optionally prefix with 'data.' or 'scene.'."
                    ),
                },
            },
            "required": ["path"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "value": {},
                "type": {"type": "string", "description": "Python type name of the value."},
                "rna_type": {
                    "type": ["string", "null"],
                    "description": "RNA property type (INT, FLOAT, ENUM, ...) when known.",
                },
                "readonly": {"type": ["boolean", "null"]},
                "array_length": {"type": "integer"},
                "enum": {"type": "array", "items": {"type": "string"}},
                "min": {"type": ["number", "null"]},
                "max": {"type": ["number", "null"]},
            },
            "required": ["path", "value", "type"],
        },
        examples=[
            {"params": {"path": "scene.render.fps"}, "note": "Read the scene frame rate"},
            {
                "params": {"path": "objects[\"Cube\"].location"},
                "note": "Read an object's location vector",
            },
            {
                "params": {"path": "materials[\"Mat\"].node_tree.nodes[0].name"},
                "note": "Read a shader node's name",
            },
        ],
        mutating=False,
    ),
    CommandSpec(
        name="rna.set",
        category="escape",
        summary="Set any writable Blender RNA property by path with validation.",
        description=(
            "Resolves a dot/bracket path rooted at bpy.data or bpy.context.scene and assigns "
            "value. Rejects readonly properties with INVALID_STATE and validates primitive "
            "types, vector lengths and enum identifiers. Supports indexed assignment for "
            "arrays/vectors (e.g. 'objects[\"Cube\"].location[2]') and custom properties via "
            "['prop_name']. Returns the previous and new serialized values."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Writable RNA path (attribute, collection index, or custom property key).",
                },
                "value": {
                    "description": "New value. Scalars, vectors, strings, booleans, null, or an existing ID name.",
                },
            },
            "required": ["path", "value"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "previous": {},
                "value": {},
                "type": {"type": "string"},
                "rna_type": {"type": ["string", "null"]},
                "changed": {"type": "boolean"},
            },
            "required": ["path", "previous", "value", "type", "changed"],
        },
        examples=[
            {"params": {"path": "scene.render.fps", "value": 24}, "note": "Set frame rate"},
            {
                "params": {"path": "objects[\"Cube\"].location", "value": [0, 0, 2]},
                "note": "Move an object",
            },
            {
                "params": {"path": "scene.render.engine", "value": "BLENDER_EEVEE"},
                "note": "Set a render engine enum",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="ops.call",
        category="escape",
        summary="Invoke a bpy.ops operator with a pre-flight poll check.",
        description=(
            "Calls bpy.ops.<category>.<operator> with optional kwargs and an optional context "
            "override (active_object, selected_objects, mode). Runs operator.poll() first and "
            "raises INVALID_STATE with an explanation when the operator cannot run in the "
            "current headless context. Prefer curated commands and bpy.data APIs; this is the "
            "operator escape hatch."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "minLength": 3,
                    "description": "Operator path such as 'mesh.primitive_cube_add'.",
                },
                "args": {
                    "type": "object",
                    "description": "Keyword arguments passed to the operator.",
                    "additionalProperties": True,
                },
                "context_override": {
                    "type": "object",
                    "description": "Optional temporary context override applied around poll and call.",
                    "properties": {
                        "active_object": {"type": "string", "description": "Object name."},
                        "selected_objects": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Object names to place in selected_objects.",
                        },
                        "mode": {
                            "type": "string",
                            "description": "Context mode string, e.g. 'EDIT' or 'OBJECT'.",
                        },
                    },
                    "additionalProperties": False,
                },
            },
            "required": ["op"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "op": {"type": "string"},
                "polled": {"type": "boolean"},
                "status": {"type": "array", "items": {"type": "string"}},
                "ms": {"type": "number"},
                "active_object": {"type": ["string", "null"]},
            },
            "required": ["op", "polled", "status", "ms"],
        },
        examples=[
            {
                "params": {"op": "mesh.primitive_cube_add", "args": {"size": 2.0}},
                "note": "Add a cube via a headless-safe operator",
            },
            {
                "params": {
                    "op": "object.mode_set",
                    "args": {"mode": "EDIT"},
                    "context_override": {"active_object": "Cube", "selected_objects": ["Cube"]},
                },
                "note": "Enter edit mode with an explicit context",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="script.exec",
        category="escape",
        summary="Execute an audited Python snippet inside the Blender daemon.",
        description=(
            "Compiles and executes Python in the daemon with bpy, bmesh, mathutils, math and "
            "the supplied params dict in scope. Captures Python stdout/stderr, returns the "
            "JSON-serialized 'result' variable if the script sets one, and reports exec_ms. "
            "A timeout_ms alarm bounds runaway scripts. Exceptions become BLENDER_ERROR with "
            "captured output and traceback; the daemon stays alive. This is a trusted escape "
            "hatch: only run code you would run yourself."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Python source to execute.",
                },
                "params": {
                    "type": "object",
                    "description": "Optional dict exposed to the script as 'params'.",
                    "additionalProperties": True,
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 60000,
                    "description": "Wall-clock timeout in milliseconds (default 10000).",
                },
            },
            "required": ["code"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "stdout": {"type": "string"},
                "stderr": {"type": "string"},
                "result": {},
                "serializable": {"type": "boolean"},
                "exec_ms": {"type": "number"},
            },
            "required": ["stdout", "stderr", "result", "exec_ms"],
        },
        examples=[
            {
                "params": {
                    "code": "import bpy\nresult = {'objects': len(bpy.data.objects)}\nprint('ok')"
                },
                "note": "Inspect the scene and return structured data",
            },
            {
                "params": {"code": "result = params['a'] + params['b']", "params": {"a": 2, "b": 3}},
                "note": "Use caller-supplied params",
            },
        ],
        mutating=True,
    ),
]
