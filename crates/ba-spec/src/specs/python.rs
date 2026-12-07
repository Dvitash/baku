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

fn health_param() -> Value {
    json!({
        "type": "boolean",
        "description": "Add the health block to the result. Defaults to config.python_health (true). Pass false for cheap repeated probes."
    })
}

/// Capped list of one kind of health finding.
fn health_list(items: Value, what: &str) -> Value {
    json!({
        "type": "object",
        "description": what,
        "properties": {
            "total": {"type": "integer", "minimum": 1, "description": "Number found; items lists at most 10."},
            "items": {"type": "array", "maxItems": 10, "items": items}
        },
        "required": ["total", "items"],
        "additionalProperties": false
    })
}

fn health_diff_section(what: &str) -> Value {
    let names = json!({"type": "array", "maxItems": 10, "items": {"type": "string"}});
    json!({
        "type": "object",
        "description": what,
        "properties": {
            "added": {"type": "integer", "minimum": 0},
            "removed": {"type": "integer", "minimum": 0},
            "renamed": {"type": "integer", "minimum": 0, "description": "Present under a new name (same rule as snapshot.diff renamed); not counted in added or removed."},
            "changed": {"type": "integer", "minimum": 0, "description": "Present before and after with a different transform, visibility, parent, mesh size, material slots, modifier/constraint list, custom props, drivers or keyframes (objects), or node/link counts or node names (materials)."},
            "added_names": names,
            "removed_names": names,
            "renamed_names": {
                "type": "array",
                "maxItems": 10,
                "items": {
                    "type": "object",
                    "properties": {"before": {"type": "string"}, "after": {"type": "string"}},
                    "required": ["before", "after"],
                    "additionalProperties": false
                }
            },
            "changed_names": names
        },
        "required": ["added", "removed", "renamed", "changed"],
        "additionalProperties": false
    })
}

/// The health block python.exec / python.run_file add after a successful run.
pub(crate) fn health_schema() -> Value {
    json!({
        "type": "object",
        "description": "Scene health after the run (absent when health is off; only an error string if gathering failed). Issue lists appear only when something was found. Gathering evaluates the depsgraph, as rendering would.",
        "properties": {
            "gpu": {
                "type": "object",
                "description": "Whether this session has the GPU, as session.ping reports it (enabled false: GPU-free, EEVEE/Workbench renders are refused).",
                "properties": {
                    "enabled": {"type": "boolean"},
                    "backend": {"type": "string", "description": "NONE, 'lazy' (not initialised yet), 'failed', VULKAN, OPENGL or METAL."},
                    "renderer": {"type": "string"},
                    "cycles_device": {"type": "string", "description": "Cycles compute device of this session (as session.info gpu.cycles_device): OPTIX, CUDA, HIP, ONEAPI, METAL, CPU, or 'lazy' when not resolved yet."},
                    "reason": {"type": "string", "description": "Why the session has no usable GPU or no Cycles compute device (as session.info gpu.reason)."}
                },
                "required": ["enabled", "backend", "cycles_device"],
                "additionalProperties": false
            },
            "counts": {
                "type": "object",
                "additionalProperties": {"type": "integer", "minimum": 1},
                "description": "Datablock count per non-empty bpy.data collection (objects, meshes, materials, lights, cameras, images, ...; window managers, screens and workspaces are left out)."
            },
            "invalid_drivers": health_list(json!({
                "type": "object",
                "properties": {
                    "id_type": {"type": "string", "description": "Owner datablock type as in ID.id_type (OBJECT, KEY, MATERIAL, ...). Drivers in a material/world/light node tree report the owner with a node_tree. data_path."},
                    "id": {"type": "string", "description": "Owner datablock name."},
                    "data_path": {"type": "string"},
                    "index": {"type": "integer"},
                    "reason": {"type": "string", "enum": ["invalid_data_path", "invalid_array_index", "python_blocked", "invalid_variable", "invalid_target", "invalid_expression"], "description": "invalid_data_path: the driven property does not resolve; invalid_array_index: index outside the property's array; python_blocked: Python expressions are disabled (auto-exec off); invalid_variable: a variable is set up wrongly or has an invalid name; invalid_target: a variable's target ID/property does not resolve; invalid_expression: the Python expression fails."},
                    "expression": {"type": "string", "description": "Scripted (Python) drivers only."},
                    "variable": {"type": "string", "description": "Offending variable for invalid_variable / invalid_target."},
                    "target": {
                        "type": "object",
                        "description": "invalid_target: the target that does not resolve (id null when no datablock is set).",
                        "properties": {
                            "id": {"type": ["string", "null"]},
                            "data_path": {"type": "string"},
                            "bone": {"type": "string"}
                        },
                        "required": ["id"],
                        "additionalProperties": false
                    },
                    "rna_path": {"type": "string", "description": "rna.get / rna.set path of the broken part: the target (invalid_target), the variable (invalid_variable), the driver settings (expression), or the driver F-curve (data_path/array_index)."}
                },
                "required": ["id_type", "id", "data_path", "index", "reason"],
                "additionalProperties": false
            }), "Drivers Blender cannot evaluate, on any datablock."),
            "dependency_cycles": health_list(json!({
                "type": "object",
                "properties": {
                    "relation": {"type": "string", "description": "The relation Blender ignored to break the cycle."},
                    "ids": {"type": "array", "items": {"type": "string"}, "description": "Datablocks on the loop."},
                    "operations": {"type": "array", "items": {"type": "string"}, "description": "Depsgraph operations on the loop, as Blender logs them (owner/component/OPERATION(name))."}
                },
                "required": ["relation", "ids", "operations"],
                "additionalProperties": false
            }), "Dependency cycles the depsgraph relations builder found; Blender evaluates them in an arbitrary order."),
            "missing_images": health_list(json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "filepath": {"type": "string"},
                    "reason": {"type": "string", "enum": ["file_not_found", "not_a_file", "no_filepath"], "description": "not_a_file: the path is a directory or an empty file. UDIM images need every tile's file."}
                },
                "required": ["name", "filepath", "reason"],
                "additionalProperties": false
            }), "File-backed images whose file is missing (packed and generated images excluded). Files are not decoded, so a corrupt file that exists is not caught."),
            "no_material": health_list(json!({"type": "string"}), "Render-visible mesh/curve/surface/text/metaball/hair/point-cloud objects with surface geometry and no material on any slot after evaluation; they render with the default material."),
            "zero_scale": health_list(json!({"type": "string"}), "Objects with a zero scale axis (info: often a deliberate way to hide; hide_render keeps the transform)."),
            "compositor": health_list(json!({
                "type": "object",
                "properties": {
                    "node_group": {"type": "string"},
                    "reason": {"type": "string", "enum": ["unbound", "compositing_disabled"], "description": "unbound: no scene effect or group node uses the tree; compositing_disabled: bound, but compositing or the effect is off for renders."}
                },
                "required": ["node_group", "reason"],
                "additionalProperties": false
            }), "Compositor node trees with nodes that renders skip; compositor.configure binds or enables them."),
            "diff": {
                "type": "object",
                "description": "Change since the previous health-enabled python run in this session (since: previous_run), or since just before this run when there was none (since: before_run; also after session.open / session.reset). Other commands' changes in between are included.",
                "properties": {
                    "since": {"type": "string", "enum": ["previous_run", "before_run"]},
                    "objects": health_diff_section("Objects added, removed or changed."),
                    "materials": health_diff_section("Materials added, removed or changed."),
                    "counts": {"type": "object", "additionalProperties": {"type": "integer"}, "description": "Non-zero change of each bpy.data collection's count."}
                },
                "required": ["since", "objects", "materials"],
                "additionalProperties": false
            },
            "elapsed_ms": {"type": "number", "minimum": 0, "description": "Time spent gathering this block, in milliseconds."},
            "error": {"type": "string", "description": "Why health could not be gathered (the run itself succeeded)."}
        },
        "additionalProperties": false
    })
}

fn timeout_schema(default_ms: u64) -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": MAX_TIMEOUT_MS,
        "default": default_ms,
        "description": "Wall-clock budget in milliseconds; defaults to config.python_timeout_ms. On expiry the script is interrupted and the call returns TIMEOUT with the captured output; the daemon stays alive."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "python.exec".into(),
            category: "python".into(),
            summary: "Run a Python snippet in Blender's embedded interpreter and return its result plus a scene health block; assign a JSON-serializable value to result to return it. Use a dedicated command when one exists; python.run_file runs a script file.".into(),
            description: "Runs agent-supplied Python in Blender's embedded CPython 3.13 with bpy, bmesh, mathutils and math available, plus the supplied params dict in scope. Captures stdout and stderr, serializes the script's 'result' variable when it sets one, and reports elapsed_ms. A wall-clock timeout_ms bounds runaway scripts with no 60 s cap; on timeout the call fails with TIMEOUT and the daemon survives. Python exceptions become BLENDER_ERROR including captured output and traceback. After a successful run the result carries a compact health block (result_schema.health): invalid drivers, dependency cycles, missing images, objects without materials, zero-scale objects, datablock counts and a diff against the previous run; pass health=false (or set config.python_health=false) to skip it. Each call is counted in session.info python and logged locally to python-calls.jsonl in the state dir (~/.local/state/blender-agent). This exists so agents can reach Python-implemented Blender functionality, add-ons and operators that the curated commands do not cover; it is a trusted escape hatch: run only code you would run yourself, and use it only when no typed command fits. Everything else in this server remains pure Rust.".into(),
            when_to_use: "Last resort for functionality the curated commands and rna.*/ops.call cannot express. Prefer scene/object/material/nodegraph/rig/anim commands first, then rna.get/set, then ops.call, and only then python.exec. Don't probe with Python what scene.object_inspect, camera.project, marker.shots or scene.validate report, or compute placements object.drop and camera.fit do; don't render through bpy.ops here (it takes no GPU slot), use the render commands. Use python.run_file for an existing script on disk.".into(),
            side_effects: "Arbitrary: the script can mutate any Blender data, write files, load add-ons or start long computations. The scene is marked dirty. On exception or timeout the daemon remains usable but partial mutations are not rolled back, so snapshot.save first when the change is risky.".into(),
            cost_hint: "The script's own work, plus one scene evaluation for the health block (health:false skips it).".into(),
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
                    "timeout_ms": timeout_schema(300_000),
                    "health": health_param()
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
                    "elapsed_ms": {"type": "number", "description": "Wall time of the script run in milliseconds (gathering health is timed separately in health.elapsed_ms)."},
                    "timed_out": {"type": "boolean"},
                    "hint": {"type": "string", "description": "Present when result is null although the code assigned top-level names: names a few and says how to return a value."},
                    "health": health_schema()
                },
                "required": ["stdout", "stderr", "result", "serializable", "elapsed_ms", "timed_out"],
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
            summary: "Run a Python script file in Blender's embedded interpreter, with argv and params, and return its result plus a scene health block. Use python.exec for short inline snippets.".into(),
            description: "Executes an existing .py file with Blender's embedded CPython 3.13, resolving relative paths against the daemon's working directory. Inside the script, __file__ is the absolute script path and __name__ is '__main__'. sys.argv is exactly [absolute script path] + argv, like `python script.py a b`; it is not Blender's command line, so there is no '--' separator to look for (a script written for `blender -P script.py -- a b` that slices after '--' should read sys.argv[1:] here). The script's directory is inserted at sys.path[0], so sibling modules import; nothing else is added. sys.argv and sys.path (including entries the script added) are restored afterwards. Example: {\"path\": \"/work/tools/build.py\", \"argv\": [\"--size\", \"2\"]} runs with sys.argv == [\"/work/tools/build.py\", \"--size\", \"2\"] and sys.path[0] == \"/work/tools\", so `import helpers` loads /work/tools/helpers.py. Like a fresh `blender -P` process, modules the run newly imported from the script's directory or from fresh_module_paths (e.g. a kit lib/ dir the script appends to sys.path) are dropped from sys.modules afterwards (success, exception or timeout), so edits to them are picked up by the next call; stdlib, bpy, add-ons, site-packages and modules imported before the call are never evicted. Pass fresh_modules=false to keep them cached. The params dict is available as 'params' (argv also as 'argv'). Captures stdout/stderr, serializes a 'result' variable when the script sets one, and reports elapsed_ms. timeout_ms is a wall-clock budget with no 60 s cap; timeout returns TIMEOUT with captured output and keeps the daemon alive. Python exceptions become BLENDER_ERROR with output and traceback. After a successful run the result carries a compact health block (result_schema.health): invalid drivers, dependency cycles, missing images, objects without materials, zero-scale objects, datablock counts and a diff against the previous run; pass health=false (or set config.python_health=false) to skip it. Use this for reusable or long scripts that live on disk; use python.exec for short inline probes. This is trusted code execution and an escape hatch, not our implementation layer. Each call is counted in session.info python and logged locally to python-calls.jsonl in the state dir (~/.local/state/blender-agent).".into(),
            when_to_use: "Use to run a reusable tool, an add-on-provided script or a long batch file without sending its source over the protocol. Prefer python.exec for one-off snippets and typed commands for anything they already cover.".into(),
            side_effects: "Arbitrary mutations through Blender's Python API, plus file/network access the script itself performs. The scene is marked dirty; partial mutations survive an exception or timeout.".into(),
            cost_hint: "The script's own work, plus one scene evaluation for the health block (health:false skips it).".into(),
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
                    "timeout_ms": timeout_schema(300_000),
                    "health": health_param()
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
                    "elapsed_ms": {"type": "number", "description": "Wall time of the script run in milliseconds (gathering health is timed separately in health.elapsed_ms)."},
                    "timed_out": {"type": "boolean"},
                    "health": health_schema()
                },
                "required": ["path", "stdout", "stderr", "result", "serializable", "elapsed_ms", "timed_out"],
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
