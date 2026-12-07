//! script.run: a confined JavaScript program (psychoscript) that calls ba commands in-process.
//!
//! Handler contract: the program runs in a bytecode VM inside the daemon with no file,
//! network, process or timer access. Its only reach is the `ba` namespace (one function
//! per command, the same validation and errors as the socket), `params` and `console`.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::json;

/// 24 hours: a protocol-level guard against accidental infinite budgets, not a policy cap.
const MAX_TIMEOUT_MS: u64 = 86_400_000;

pub fn specs() -> Vec<CommandSpec> {
    vec![CommandSpec {
        name: "script.run".into(),
        category: "script".into(),
        summary: "Run a JavaScript program inside Blender that edits data directly through bpy's layer (D.objects, C.scene) and calls ba commands as functions (await ba.scene.inspect({...})), returning one result. Use it for building and for chaining commands with loops and logic in one round trip.".into(),
        description: "Runs code as an async JavaScript function body in a confined VM (psychoscript) inside the daemon, next to the session: each ba call runs in-process without a socket round trip. The way to compose many commands: loops, branches and dependent steps in one request. A ba-daemon built with --no-default-features lacks it and returns INVALID_STATE. Globals: ba, bulk, bpy, D, C, globalThis, fs, params and console. bpy has bpy.data, bpy.context and bpy.ops as in Python; D and C are bpy.data and bpy.context, which are Blender's data and context as in bpy, on Blender's thread, each access a direct call (well under a microsecond): D.meshes.new('m'), D.objects.new('o', mesh), C.scene.collection.objects.link(ob), D.objects.remove(ob); properties read and write as in bpy (ob.location = [0, 0, 1], ob.location[2] = 1 writes through, ob.location.toArray() copies; enums are identifier strings, enum flags arrays of strings, pointers struct objects or null); collections are read by key and index as in bpy (D.objects['Cube'], ob.modifiers[0], [-1]; undefined when missing; the collection's own members win over item names, so an object named 'keys' is D.objects.get('keys'): use .get(name) for names that may clash or are computed at runtime) and have .get(name or index, default), .length, iteration, .keys(), .find(name), and their RNA functions (ob.modifiers.new('Sub', 'SUBSURF'), tree.nodes.new('ShaderNodeMath'), tree.links.new(a.outputs.get(0), b.inputs.get(0))); every RNA function takes positional arguments or one trailing {name: value} object; ob.keyframe_insert('location', index, frame) keys as bpy does; ob['prop'] = value sets an ID property on IDs, pose bones and every struct that has them (null removes it; ob.keys(), ob.get(k, default), ob.pop(k) as in bpy; a new name close to a property name is refused as a likely typo); bpy.ops.mesh.primitive_cube_add({size: 2}, {active_object: ob}) runs an operator with keyword arguments and a context override and returns its status (['FINISHED']), bpy.ops.x.y.poll() whether it can run; coll.foreach_get(attr, typedArray) and coll.foreach_set(attr, typedArray) move bulk data (me.vertices.foreach_set('co', new Float32Array(...))). Data removed while the program holds it (by a remove function, an operator or a ba command) throws a catchable Error ('StructRNA of type Object has been removed') instead of crashing. RNA functions that touch files (Image.save, pack/unpack, library load/write) and Preferences writes are refused: saves and renders go through ba commands. Build with D and C; ask (inspect, camera, overlaps, validate) and render with ba commands, which see the program's edits. ba has one function per command named like the command (ba.object.create(params), ba.scene.object_inspect(params), ba.rna.get(params)); each takes the command's params object, validates it as the socket does (deprecated names accepted), runs it and returns a promise of its result object. JavaScript has one number type, so 2.0 reaches a command as 2: existing FLOAT properties stay FLOAT, and a new custom property needs {value: 2, type: 'FLOAT'} to be one. Calls run in the order they are made, awaited or not; await them (or use .then / Promise.all) to use results. A failing command rejects with an Error whose message starts with the command name and that carries code, retryable, fix_hint, details and command, so try/catch can branch on e.code; a failure nobody awaits does not stop the program but is reported in first_error. No Python inside scripts: python.exec, python.run_file and ops.call of Python-running operators fail with INVALID_STATE, because scripts replace Python and needing it means a command is missing; use existing commands (ba search), or python.exec outside the script; each attempt is counted in session.info python. Every other command is callable, renders and saves included; job.* and script.run itself are not (the script holds the session). params is the params object passed here. The program comes either as code or as path, the file the daemon reads (exactly one of the two): path is the way to run a file over MCP or the socket, and it needs no shell, which also keeps a program containing $' or quotes out of a shell string. bulk (also ba.bulk) holds the typed-array calls: bulk.mesh_upload({object, positions, face_vertices, face_sizes, smooth}) replaces an existing mesh object's geometry from a Float32Array (x, y, z per vertex) and Int32Arrays (face vertex indices, vertices per face) without converting them to JSON, for large generated meshes. bulk.vertex_groups({object, groups: [{name, indices?: Int32Array, weights: Float32Array | number, mode?}], mode?, remove?, clear?}) sets vertex-group weights as mesh.vertex_groups does, and bulk.vertex_group_weights({object, groups?}) returns {vertices, groups: [{name, weights: Float32Array}]} with one weight per vertex. console.log/info/warn/error lines are returned in logs. return value (or the last expression) is the result; it must be JSON data. Supported: let/const, destructuring, arrow and async functions, classes (no #private fields), closures, generators, for...of, try/catch, template strings, optional chaining, Map/Set, JSON, Math, RegExp, typed arrays. Modules: import { f } from './lib/x.js' (relative to the importing file) or from 'kit/rig.js' (under a module path) loads a file from module_paths or config.script_module_paths, read-only and never outside them; modules use export and import like ES modules (no live bindings), run once per program, and are compiled once and cached by path, size and modification time (result modules); an error in a module names its file, line and column. Files: fs works under root (read and write) and the module paths (read only; a path not under root is looked up there), by a path relative to the base or an absolute path inside it (so a path a command returned can be passed straight back); a path outside them, '..' above a base and symlinks leading out are refused (VALIDATION_ERROR). fs.read(path) and fs.write(path, text) are UTF-8 text only (write is atomic: a temporary file renamed over the target; parents created; returns the absolute path, listed in files) and each file is at most config.script_max_source_bytes; fs.list(dir = '.') (names, directories ending in '/'), fs.exists(path) and fs.stat(path) ({path, kind: 'file' or 'dir', bytes (null for a directory), modified_at: epoch seconds}) work for any file, a .blend included (open one with session.open). Not available: fetch, timers, eval/Function, other files, Python. Discovery: ba.describe(name, {full?}) gives what ba describe NAME --json prints (full: true, the whole spec) and ba.search(words) what ba search WORDS --json prints, so a script can look a command up without a round trip. Steps: await ba.step(name, fn, inputs?) runs fn(inputs) and checkpoints the scene in RAM afterwards, keyed by a hash of the steps before it, the step's name, its source (String(fn)), its inputs (JSON) and the imported module files; when a later run reaches a step whose key has a checkpoint, the step is skipped and gives its recorded value, and the scene is restored from the checkpoint before the next call, so editing step 4 re-runs step 4 onward and a run that failed in step 4 resumes there. The key covers the steps, not code between them: make scene changes inside steps; a re-run first step starts from the scene as it is (reset or open a file first for a clean start). Restoring a checkpoint replaces Blender's data, so D/C handles taken before skipped steps are stale after them: take them inside steps or after. At most 64 checkpoints or 4 GiB per session are kept (least recently used dropped); they live in the session's RAM directory and go with the session. Atomic: when the run fails, the scene is rolled back to before the run (saved in RAM before its first change; details.rolled_back); atomic: false keeps the changes made up to the failure. A run that leaves a value an existing F-curve or driver overrides fails with INVALID_STATE and details.overridden (object, field, data_path, index, overridden_by; up to 10, overridden_total counts them), because the next evaluation replaces that value: key or drive the channel instead of writing it. Keying the channel in the same run, and a run that ends on another frame, are not reported. The session's scene, settings and compiled modules stay between runs. The result is compact: summary {calls, errors, logs, elapsed_ms, steps_run, steps_skipped}, the return value as JSON (cut past max_result_bytes, 8 KiB by default, with result_truncated saying so; full_result: true keeps it whole), warnings and files (images, videos, .blend) from the commands, and first_error. A run that changed the scene also returns changed (objects and materials added, removed, renamed and changed: counts and up to 10 names) and, when the scene has any, problems {errors, warnings, info, top: up to 3 of the most severe with their fix (notes only when nothing worse)}, the facts scene.validate reports. Image paths are in files; images: true also returns them as PNG data in images (at most 8, longest side 1536), which MCP attaches as images, so a program can render and look at its work in one call. detail: true adds detail {logs, calls per command with counts and times, steps, modules}. Limits: timeout_ms is wall-clock and includes the commands' own time (a running command is not interrupted; the program stops at its next step), max_heap_mb caps the program's own memory, max_output_bytes caps logs and result. config.script_max_source_bytes caps the source (64 MiB). With background: true it runs as a job; job.cancel stops it at its next step or call. An uncaught error fails the call with a short message, file:line:col (step 'name' when inside a ba.step): message, and a hint (the failing command's hint, or the closest command name for a misspelt ba function; inside a step, that a re-run resumes at that step): the failing command's code when a ba call threw it, TIMEOUT for the time limit, VALIDATION_ERROR for syntax the VM does not accept, SCRIPT_ERROR for anything else the program threw; details carry file, line, column, step, stack, the last log lines, summary, first_error, rolled_back, and changed when atomic: false kept the changes.".into(),
        when_to_use: "Use for multi-step work that needs control flow or many dependent calls (inspect, decide, act, verify) in one call, and for building or editing scenes through D and C. Use a single command when one suffices.".into(),
        side_effects: "Whatever the called commands do; on failure, atomic: true (default) rolls the scene back to before the run.".into(),
        cost_hint: "The commands' own time plus a few microseconds of VM time per call; starting the VM costs well under a millisecond.".into(),
        params_schema: json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "minLength": 1,
                    "description": "JavaScript source, run as the body of an async function: use await and return. Exactly one of code or path."
                },
                "params": {
                    "type": "object",
                    "additionalProperties": true,
                    "description": "Data exposed to the program as the global params."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_TIMEOUT_MS,
                    "description": "Wall-clock budget in milliseconds, including the commands' time; defaults to config.default_timeout_ms."
                },
                "max_heap_mb": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 65536,
                    "default": 1024,
                    "description": "Cap on the program's reachable memory in MiB; over it the program stops."
                },
                "max_output_bytes": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 4194304,
                    "description": "Cap on the bytes of logs and result kept; the rest is cut and truncated is true."
                },
                "module_paths": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Read-only directories to import module files from; defaults to config.script_module_paths."
                },
                "path": {
                    "type": "string",
                    "description": "The program's file, run instead of code (exactly one of the two): the daemon reads it, errors name it instead of <program>, and its directory is a module path, so its relative imports ('./lib/x.js') resolve next to it. With root it resolves under it as fs.read does, relative or absolute, and a path outside the root is refused; without one it must be an absolute path to a readable file. ba script FILE sends it."
                },
                "root": {
                    "type": "string",
                    "description": "Absolute path of an existing directory fs reads and writes text files under (the production root); module paths are readable too."
                },
                "atomic": {
                    "type": "boolean",
                    "default": true,
                    "description": "Roll the scene back to before the run when the run fails; false keeps the changes made up to the failure."
                },
                "detail": {
                    "type": "boolean",
                    "default": false,
                    "description": "Add detail: logs, per-command call counts and times, steps and modules."
                },
                "images": {
                    "type": "boolean",
                    "default": false,
                    "description": "Return the run's rendered images as PNG data in images (at most 8, longest side 1536), so the program can look at what it rendered in this call. The files keep their own size on disk."
                },
                "full_result": {
                    "type": "boolean",
                    "default": false,
                    "description": "Return the whole return value, however large."
                },
                "max_result_bytes": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 8192,
                    "description": "Bytes of the return value's JSON shown (about 2k tokens by default); past it the result is cut and result_truncated says so."
                }
            },
            "required": [],
            "additionalProperties": false
        }),
        result_schema: json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "object",
                    "properties": {
                        "calls": {"type": "integer", "minimum": 0, "description": "ba calls made."},
                        "errors": {"type": "integer", "minimum": 0, "description": "ba calls that failed (caught or not)."},
                        "logs": {"type": "integer", "minimum": 0, "description": "console lines (in detail.logs)."},
                        "elapsed_ms": {"type": "number", "description": "Wall time of the whole program."},
                        "steps_run": {"type": "integer", "minimum": 0, "description": "ba.step steps run (present when there were steps)."},
                        "steps_skipped": {"type": "integer", "minimum": 0, "description": "ba.step steps skipped from their checkpoint."}
                    },
                    "required": ["calls", "errors", "logs", "elapsed_ms"]
                },
                "result": {"description": "The program's return value (or last expression) as JSON; null when it returns nothing; a string cut at max_result_bytes when result_truncated is present."},
                "result_truncated": {"type": "string", "description": "Present when the result was cut: its full size and how to get it."},
                "truncated": {"type": "boolean", "description": "Whether max_output_bytes cut the logs or result."},
                "warnings": {"type": "array", "items": {"type": "string"}, "description": "Distinct command warnings, prefixed with the command (at most 20)."},
                "files": {"type": "array", "items": {"type": "string"}, "description": "Image, video and .blend paths the commands wrote or returned and files fs.write wrote (at most 20 from commands)."},
                "images": {
                    "type": "array",
                    "description": "With images: true, the run's rendered images as PNG data (path, width, height, mime, base64), in the order the commands wrote them.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "width": {"type": "integer"},
                            "height": {"type": "integer"},
                            "mime": {"type": "string"},
                            "base64": {"type": "string"}
                        },
                        "required": ["path", "width", "height", "mime", "base64"],
                        "additionalProperties": false
                    }
                },
                "changed": {
                    "type": "object",
                    "description": "Present when the run changed the scene: objects and materials, each {added, removed, renamed, changed} counts with up to 10 names.",
                    "properties": {"objects": {"type": "object"}, "materials": {"type": "object"}}
                },
                "problems": {
                    "type": "object",
                    "description": "Present when a run that changed the scene left problems: counts by severity and up to 3 of the most severe (severity, code, object, message, fix_hint, fix {command, params, cli} when known).",
                    "properties": {
                        "errors": {"type": "integer", "minimum": 0},
                        "warnings": {"type": "integer", "minimum": 0},
                        "info": {"type": "integer", "minimum": 0},
                        "top": {"type": "array", "items": {"type": "object"}},
                        "more": {"type": "string"}
                    },
                    "required": ["errors", "warnings", "info", "top"]
                },
                "first_error": {
                    "type": "object",
                    "description": "The first ba call that failed, even when the program caught it.",
                    "properties": {
                        "command": {"type": "string"},
                        "code": {"type": "string"},
                        "message": {"type": "string"},
                        "fix_hint": {"type": "string"},
                        "line": {"type": "integer"},
                        "column": {"type": "integer"}
                    },
                    "required": ["command", "code", "message"]
                },
                "detail": {
                    "type": "object",
                    "description": "With detail: true.",
                    "properties": {
                        "logs": {"type": "array", "items": {"type": "string"}, "description": "console lines in order; console.error/warn lines are prefixed [error]/[warn]."},
                        "calls": {
                            "type": "object",
                            "properties": {
                                "count": {"type": "integer", "minimum": 0},
                                "elapsed_ms": {"type": "number", "description": "Time spent in commands."},
                                "commands": {
                                    "type": "object",
                                    "description": "Per command name: count, errors and elapsed_ms.",
                                    "additionalProperties": {
                                        "type": "object",
                                        "properties": {
                                            "count": {"type": "integer", "minimum": 0},
                                            "errors": {"type": "integer", "minimum": 0},
                                            "elapsed_ms": {"type": "number"}
                                        },
                                        "required": ["count", "errors", "elapsed_ms"]
                                    }
                                }
                            },
                            "required": ["count", "elapsed_ms", "commands"]
                        },
                        "steps": {"type": "array", "items": {"type": "object", "properties": {"name": {"type": "string"}, "how": {"enum": ["run", "skipped"]}}, "required": ["name", "how"]}},
                        "modules": {
                            "type": "object",
                            "description": "Present when the program imported module files.",
                            "properties": {
                                "loaded": {"type": "integer", "minimum": 0, "description": "Module files run."},
                                "cache_hits": {"type": "integer", "minimum": 0, "description": "Of those, compiled earlier and unchanged since."},
                                "compile_ms": {"type": "number", "description": "Time spent reading and compiling the others."}
                            },
                            "required": ["loaded", "cache_hits", "compile_ms"]
                        }
                    },
                    "required": ["logs", "calls", "steps"]
                }
            },
            "required": ["summary", "result", "truncated"],
            "additionalProperties": false
        }),
        examples: vec![
            CommandExample {
                params: json!({"code": "const s = await ba.scene.inspect({type_filter: ['MESH']});\nreturn s.objects.map(o => o.name);"}),
                note: "Read the scene and return the mesh names".into(),
            },
            CommandExample {
                params: json!({"code": "for (const [i, name] of params.names.entries()) {\n  await ba.object.create({type: 'cube', name, location: [i * 2, 0, 0]});\n}\nreturn (await ba.scene.inspect({})).objects.length;", "params": {"names": ["A", "B", "C"]}}),
                note: "Create objects in a loop from caller data".into(),
            },
            CommandExample {
                params: json!({"code": "try {\n  await ba.scene.object_inspect({name: 'Missing'});\n} catch (e) {\n  return {code: e.code, hint: e.fix_hint};\n}"}),
                note: "Branch on a command's error code".into(),
            },
            CommandExample {
                params: json!({"code": "await ba.step('blockout', async () => {\n  for (const name of ['A', 'B']) await ba.object.create({type: 'cube', name});\n});\nawait ba.step('materials', async (m) => {\n  await ba.material.create({name: m.name});\n}, {name: 'Red'});\nreturn 'ok';"}),
                note: "Checkpointed steps: a re-run skips the unchanged steps".into(),
            },
        ],
        mutating: true,
        returns_image: true,
        plane: CommandPlane::Scene,
    }]
}
