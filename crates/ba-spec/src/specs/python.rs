//! Embedded-Python capability specs. Python is an agent-facing escape hatch only; the
//! implementation of every other command is pure Rust.
//!
//! Handler contract (RS-13): scripts run in Blender's embedded CPython with `bpy` in
//! scope. A wall-clock timeout is enforced in Rust/Python and returns Timeout with any
//! captured output, leaving the daemon alive. There is deliberately no 60 s cap.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// 24 hours: a protocol-level guard against accidental infinite budgets, not a policy cap.
const MAX_TIMEOUT_MS: u64 = 86_400_000;

fn timeout_schema(default_ms: u64) -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": MAX_TIMEOUT_MS,
        "default": default_ms,
        "description": "Wall-clock execution budget in milliseconds. Defaults to config.python_timeout_ms (300000); there is no 60 s cap, so long simulations or batch scripts may use minutes or hours. On expiry the script is interrupted, the call returns TIMEOUT with captured output, and the daemon stays alive."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "python.exec".into(),
            category: "python".into(),
            summary: "Execute a Python snippet inside Blender's embedded interpreter (trusted escape hatch).".into(),
            description: "Runs agent-supplied Python in Blender's embedded CPython 3.13 with bpy, bmesh, mathutils and math available, plus the supplied params dict in scope. Captures stdout and stderr, serializes the script's 'result' variable when it sets one, and reports exec_ms. A wall-clock timeout_ms bounds runaway scripts with no 60 s cap; on timeout the call fails with TIMEOUT and the daemon survives. Python exceptions become BLENDER_ERROR including captured output and traceback. This exists so agents can reach Python-implemented Blender functionality, add-ons and operators that the curated commands do not cover; it is a trusted escape hatch: run only code you would run yourself, and use it only when no typed command fits. Everything else in this server remains pure Rust.".into(),
            when_to_use: "Last resort for functionality the curated commands and rna.*/ops.call cannot express. Prefer scene/object/material/nodegraph/rig/anim commands first, then rna.get/set, then ops.call, and only then python.exec. Use python.run_file for an existing script on disk.".into(),
            side_effects: "Arbitrary: the script can mutate any Blender data, write files, load add-ons or start long computations. The scene is marked dirty. On exception or timeout the daemon remains usable but partial mutations are not rolled back, so snapshot.save first when the change is risky.".into(),
            cost_hint: "Process startup is 0 ms (in-process); cost is entirely the script's work. Simple probes are < 1 ms.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Python source to execute. Set a top-level 'result' variable to return structured data."
                    },
                    "params": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "Optional dict exposed to the script as 'params'."
                    },
                    "timeout_ms": timeout_schema(300_000)
                },
                "required": ["code"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "stdout": {"type": "string"},
                    "stderr": {"type": "string"},
                    "result": {},
                    "serializable": {"type": "boolean", "description": "Whether 'result' was JSON-serializable; false returns a string representation instead."},
                    "exec_ms": {"type": "number"},
                    "timed_out": {"type": "boolean"}
                },
                "required": ["stdout", "stderr", "result", "serializable", "exec_ms", "timed_out"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"code": "result = {'objects': len(bpy.data.objects)}"}),
                    note: "Return a structured count from the live scene".into()
                },
                CommandExample {
                    params: json!({"code": "result = params['a'] + params['b']", "params": {"a": 2, "b": 3}}),
                    note: "Use caller-supplied params".into()
                },
                CommandExample {
                    params: json!({"code": "bpy.ops.wm.save_mainfile()", "timeout_ms": 600000}),
                    note: "A long operation with a 10-minute budget".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "python.run_file".into(),
            category: "python".into(),
            summary: "Run a Python file inside Blender's embedded interpreter (trusted escape hatch).".into(),
            description: "Executes an existing .py file with Blender's embedded CPython 3.13, resolving relative paths against the daemon's working directory. Inside the script, __file__ is the absolute script path and __name__ is '__main__'. sys.argv is exactly [absolute script path] + argv, like `python script.py a b`; it is not Blender's command line, so there is no '--' separator to look for (a script written for `blender -P script.py -- a b` that slices after '--' should read sys.argv[1:] here). The script's directory is inserted at sys.path[0], so sibling modules import; nothing else is added. sys.argv and sys.path (including entries the script added) are restored afterwards. Example: {\"path\": \"/work/tools/build.py\", \"argv\": [\"--size\", \"2\"]} runs with sys.argv == [\"/work/tools/build.py\", \"--size\", \"2\"] and sys.path[0] == \"/work/tools\", so `import helpers` loads /work/tools/helpers.py. Like a fresh `blender -P` process, modules the run newly imported from the script's directory or from fresh_module_paths (e.g. a kit lib/ dir the script appends to sys.path) are dropped from sys.modules afterwards (success, exception or timeout), so edits to them are picked up by the next call; stdlib, bpy, add-ons, site-packages and modules imported before the call are never evicted. Pass fresh_modules=false to keep them cached. The params dict is available as 'params' (argv also as 'argv'). Captures stdout/stderr, serializes a 'result' variable when the script sets one, and reports exec_ms. timeout_ms is a wall-clock budget with no 60 s cap; timeout returns TIMEOUT with captured output and keeps the daemon alive. Python exceptions become BLENDER_ERROR with output and traceback. Use this for reusable or long scripts that live on disk; use python.exec for short inline probes. This is trusted code execution and an escape hatch, not our implementation layer.".into(),
            when_to_use: "Use to run a reusable tool, an add-on-provided script or a long batch file without sending its source over the protocol. Prefer python.exec for one-off snippets and typed commands for anything they already cover.".into(),
            side_effects: "Arbitrary mutations through Blender's Python API, plus file/network access the script itself performs. The scene is marked dirty; partial mutations survive an exception or timeout.".into(),
            cost_hint: "Cost is the script's work; file read plus interpreter entry is < 1 ms".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Path to the .py file to execute."
                    },
                    "argv": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Arguments exposed as sys.argv[1:] (also as the global 'argv'); sys.argv[0] is always the absolute script path. No '--' separator is added."
                    },
                    "params": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "Optional dict exposed to the script as 'params'."
                    },
                    "fresh_modules": {
                        "type": "boolean",
                        "default": true,
                        "description": "Drop modules newly imported during this run from the script's directory or fresh_module_paths from sys.modules afterwards, so the next call re-imports edited files (blender -P semantics). false keeps them cached."
                    },
                    "fresh_module_paths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Extra directories (e.g. a lib/ dir the script adds to sys.path) whose newly imported modules are also refreshed. Relative paths resolve against the daemon's working directory."
                    },
                    "timeout_ms": timeout_schema(300_000)
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "stdout": {"type": "string"},
                    "stderr": {"type": "string"},
                    "result": {},
                    "serializable": {"type": "boolean"},
                    "exec_ms": {"type": "number"},
                    "timed_out": {"type": "boolean"}
                },
                "required": ["path", "stdout", "stderr", "result", "serializable", "exec_ms", "timed_out"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"path": "/tmp/scripts/export_turntable.py", "argv": ["--frames", "120"], "timeout_ms": 900000}),
                    note: "Run a 15-minute turntable export script".into()
                },
                CommandExample {
                    params: json!({"path": "/tmp/scripts/probe.py", "params": {"object": "Hero"}}),
                    note: "Pass structured params to a probe script".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
