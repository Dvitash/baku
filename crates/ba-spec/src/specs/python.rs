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
        "description": "Add the health block to the result. Defaults to config.python_health (true)."
    })
}

/// Capped list of one kind of health finding.
fn health_list(items: Value, what: &str) -> Value {
    json!({
        "type": "object",
        "description": what,
        "properties": {
            "total": {"type": "integer", "minimum": 1, "description": "Total number found; `items` lists at most 10."},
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
            "changed": {"type": "integer", "minimum": 0, "description": "Present before and after with a difference. Objects: transform, visibility, parent, mesh size, material slots, modifier/constraint list, custom props, drivers or keyframes. Materials: node/link counts or node names."},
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
        "description": "Scene health after the run; issue lists appear only when something was found. Gathering evaluates the depsgraph, as rendering would.",
        "properties": {
            "gpu": {
                "type": "object",
                "description": "GPU availability for this session, as reported by session.ping. When enabled is false, EEVEE/Workbench renders are refused.",
                "properties": {
                    "enabled": {"type": "boolean"},
                    "backend": {"type": "string", "description": "NONE, 'lazy' (not read yet), 'failed', VULKAN, OPENGL or METAL."},
                    "renderer": {"type": "string"},
                    "cycles_device": {"type": "string", "description": "Cycles compute device type, as session.info gpu.cycles_device."},
                    "reason": {"type": "string", "description": "Why the session has no usable GPU, as session.info gpu.reason."}
                },
                "required": ["enabled", "backend", "cycles_device"],
                "additionalProperties": false
            },
            "counts": {
                "type": "object",
                "additionalProperties": {"type": "integer", "minimum": 1},
                "description": "Datablock count per non-empty bpy.data collection (objects, meshes, materials, lights, cameras, images, ...); window managers, screens and workspaces excluded."
            },
            "invalid_drivers": health_list(json!({
                "type": "object",
                "properties": {
                    "id_type": {"type": "string", "description": "Owner datablock type as in ID.id_type (OBJECT, KEY, MATERIAL, ...). Drivers in a material/world/light node tree report the owner with a node_tree. data_path."},
                    "id": {"type": "string", "description": "Owner datablock name."},
                    "data_path": {"type": "string"},
                    "index": {"type": "integer"},
                    "reason": {"type": "string", "enum": ["invalid_data_path", "invalid_array_index", "python_blocked", "invalid_variable", "invalid_target", "invalid_expression"], "description": "invalid_data_path: the driven property does not resolve; invalid_array_index: index outside the property's array; python_blocked: Python expressions disabled (auto-exec off); invalid_variable: a variable is set up wrongly or has an invalid name; invalid_target: a variable's target ID/property does not resolve; invalid_expression: the Python expression fails."},
                    "expression": {"type": "string", "description": "Scripted (Python) drivers only."},
                    "variable": {"type": "string", "description": "Offending variable for invalid_variable / invalid_target."},
                    "target": {
                        "type": "object",
                        "description": "The target that does not resolve; id null when no datablock is set.",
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
            }), "File-backed images whose file is missing; packed and generated images excluded. Files are not decoded, so a corrupt file that exists is not caught."),
            "no_material": health_list(json!({"type": "string"}), "Render-visible mesh/curve/surface/text/metaball/hair/point-cloud objects with surface geometry and no material on any slot after evaluation; they render with the default material."),
            "zero_scale": health_list(json!({"type": "string"}), "Objects with a zero scale axis; hide_render keeps the transform."),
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
                "description": "previous_run: change since the previous health-enabled python run in this session. before_run: change since just before this run; used when there was no such previous run, and after session.open / session.reset. Other commands' changes in between are included.",
                "properties": {
                    "since": {"type": "string", "enum": ["previous_run", "before_run"]},
                    "objects": health_diff_section("Objects added, removed, renamed or changed."),
                    "materials": health_diff_section("Materials added, removed, renamed or changed."),
                    "counts": {"type": "object", "additionalProperties": {"type": "integer"}, "description": "Non-zero change of each bpy.data collection's count."}
                },
                "required": ["since", "objects", "materials"],
                "additionalProperties": false
            },
            "elapsed_ms": {"type": "number", "minimum": 0, "description": "Time spent gathering this block."},
            "error": {"type": "string", "description": "Why health could not be gathered; the run itself succeeded."}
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
        "description": "Wall-clock budget; defaults to config.python_timeout_ms. On expiry the script is interrupted and the call returns TIMEOUT with the captured output; the daemon stays alive."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "python.exec".into(),
            category: "python".into(),
            summary: "Runs a Python snippet in Blender's embedded interpreter and returns its result plus a scene health block. Use python.run_file for a script on disk.".into(),
            description: "bpy, bmesh, mathutils, math and params are in scope (embedded CPython 3.13).\nPrecedence: typed commands, then rna.get/rna.set, then ops.call, then python.exec. Render with the render commands, not bpy.ops (takes no GPU slot).\nExceptions fail with BLENDER_ERROR carrying captured output and traceback; partial mutations are not rolled back, so snapshot.save first when risky.\nCounted in session.info python; logged to python-calls.jsonl in the state dir (~/.local/state/blender-agent).".into(),
            side_effects: "Arbitrary: the script can mutate any Blender data, write files, load add-ons or start long computations; marks the scene dirty.".into(),
            cost_hint: "The script's own work, plus one scene evaluation for the health block.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Python source to execute; set a top-level 'result' variable to return structured data."
                    },
                    "params": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "Dict exposed to the script as 'params'."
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
                    "serializable": {"type": "boolean", "description": "False: 'result' was not JSON-serializable and carries a string representation instead."},
                    "elapsed_ms": {"type": "number", "description": "Wall time of the script run; health gathering is timed separately in health.elapsed_ms."},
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
            summary: "Run a Python script file in Blender's embedded interpreter with argv and params; returns its result plus a scene health block. Use python.exec for inline snippets.".into(),
            description: "Blender's embedded CPython 3.13; relative paths resolve against the daemon's working directory.\nIn the script: `__file__` = absolute script path, `__name__` = '__main__', script's directory inserted at sys.path[0], sys.argv = [absolute script path] + argv (no '--' separator; a `blender -P` script that slices after '--' must read sys.argv[1:]).\nsys.argv and sys.path, including entries the script added, are restored afterwards.\nSet a `result` variable to return a value; an uncaught exception returns BLENDER_ERROR with output and traceback.".into(),
            side_effects: "Arbitrary mutations via Blender's Python API plus any file/network access the script performs; marks the scene dirty, and partial mutations survive an exception or timeout.".into(),
            cost_hint: "The script's own work, plus one scene evaluation for the health block.".into(),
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
                        "description": "Arguments exposed as sys.argv[1:] and as the global 'argv'."
                    },
                    "params": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "Dict exposed to the script as 'params'."
                    },
                    "fresh_modules": {
                        "type": "boolean",
                        "default": true,
                        "description": "Drop modules newly imported during this run from the script's directory or fresh_module_paths out of sys.modules afterwards (on success, exception or timeout) so the next call re-imports edited files; stdlib, bpy, add-ons, site-packages and modules imported before the call are never evicted."
                    },
                    "fresh_module_paths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Extra directories (e.g. a lib/ dir the script appends to sys.path) whose newly imported modules are also refreshed; relative paths resolve against the daemon's working directory."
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
                    "elapsed_ms": {"type": "number", "description": "Wall time of the script run; health gathering is timed separately in health.elapsed_ms."},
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
