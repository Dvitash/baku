use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

const CONFIG_KEYS: [&str; 21] = [
    "gpu",
    "default_engine",
    "cycles_device",
    "pool_size",
    "max_workers",
    "prewarm_shaders",
    "cache_dir",
    "default_timeout_ms",
    "python_timeout_ms",
    "idle_shutdown_secs",
    "log_level",
    "inline_thumbnail_max_dim",
    "gl_shader_cache_size",
    "python_health",
    "gpu_slots",
    "gpu_min_free_mib",
    "gpu_slot_prefix",
    "gpu_slots_for_cpu_renders",
    "gpu_wait_timeout_ms",
    "script_max_source_bytes",
    "script_module_paths",
];

fn config_properties() -> Value {
    json!({
        "gpu": {
            "enum": ["auto", true, false],
            "default": "auto",
            "description": "Whether new daemons use Blender's GPU backend (Vulkan, Metal or OpenGL, whichever this Blender build uses on this platform). auto: enabled when the machine has a usable GPU device. false: GPU-free mode, Cycles on the CPU. Renders still queue for GPU slots. Env BLENDER_AGENT_GPU (auto, 1 or 0) wins; session.info gpu.reason reports which applied."
        },
        "default_engine": {
            "type": "string",
            "enum": ["BLENDER_EEVEE", "CYCLES", "BLENDER_WORKBENCH"],
            "description": "Engine used when a scene is reset or no explicit engine is given."
        },
        "cycles_device": {
            "type": "string",
            "enum": ["AUTO", "CPU", "CUDA", "OPTIX", "HIP", "METAL", "ONEAPI"],
            "default": "AUTO", "description": "Cycles compute device type, resolved at session start and reported as session.info gpu.cycles_device. AUTO picks the first backend with a usable device in the order OPTIX, CUDA, HIP, ONEAPI, METAL, then CPU. OPTIX/CUDA need NVIDIA, HIP AMD, ONEAPI Intel, METAL Apple silicon. Which device a render uses is scene.cycles.device."
        },
        "pool_size": {
            "type": "integer",
            "minimum": 0,
            "maximum": 64,
            "description": "Pool size last set by pool.scale; written to the config file only by pool.scale with its persist true. Informational: no daemon spawns workers from this value at start, so a config file never allocates VRAM. To change the pool, call pool.scale."
        },
        "max_workers": {
            "type": "integer",
            "minimum": 1,
            "maximum": 64,
            "default": 8,
            "description": "Cap on warm worker daemons one session may run; pool.scale, pool.prewarm and render.sequence worker counts are clamped to it with a warning. Env BLENDER_AGENT_MAX_WORKERS."
        },
        "prewarm_shaders": {
            "type": "boolean",
            "description": "Compile GPU and Cycles shaders when a worker starts instead of on the first render."
        },
        "cache_dir": {
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Absolute path to the shared cache root for GPU pipeline and Cycles kernel caches, exported to daemons as XDG_CACHE_HOME (honoured where Blender reads XDG_CACHE_HOME, i.e. Linux); null uses the default user cache."
        },
        "default_timeout_ms": {
            "type": "integer",
            "minimum": 1,
            "maximum": 86400000,
            "description": "Default client/job timeout."
        },
        "python_timeout_ms": {
            "type": "integer",
            "minimum": 1,
            "maximum": 86400000,
            "description": "Timeout for python.exec / python.run_file."
        },
        "idle_shutdown_secs": {
            "type": "integer",
            "minimum": 0,
            "maximum": 604800,
            "description": "Time without requests before the daemon shuts itself down and releases VRAM. 0 disables idle shutdown."
        },
        "log_level": {
            "type": "string",
            "enum": ["error", "warn", "info", "debug", "trace"],
            "description": "Daemon log verbosity."
        },
        "inline_thumbnail_max_dim": {
            "type": "integer",
            "minimum": 16,
            "maximum": 2048,
            "description": "Maximum dimension in pixels of inline base64 thumbnails returned by render commands."
        },
        "gl_shader_cache_size": {
            "type": "integer",
            "minimum": 0,
            "maximum": 68719476736u64,
            "default": 4294967296u64,
            "description": "NVIDIA shader disk cache budget in bytes, exported to new daemons as __GL_SHADER_DISK_CACHE_SIZE when that variable is unset and an NVIDIA driver is present. 0 leaves the driver default."
        },
        "python_health": {
            "type": "boolean",
            "default": true,
            "description": "Add the health summary (invalid drivers, dependency cycles, missing images, objects without materials, zero scale, datablock counts, diff against the previous run) to python.exec / python.run_file results; their health param overrides it per call. Env BLENDER_AGENT_PYTHON_HEALTH."
        },
        "gpu_slots": {
            "type": "integer",
            "minimum": 0,
            "maximum": 64,
            "default": 2,
            "description": "Machine-wide GPU slots, shared by every process with the same gpu_slot_prefix. A GPU session holds one only while a command renders (its pool workers render under it); when all are taken, renders queue and report gpu_wait_ms. 0 turns admission off. Env BLENDER_AGENT_GPU_SLOTS."
        },
        "gpu_min_free_mib": {
            "type": "integer",
            "minimum": 0,
            "maximum": 1048576,
            "default": 0,
            "description": "Free VRAM across the whole card (other programs' use counts) that a render waits for after getting a slot. 0 = no check. Where VRAM cannot be measured (nvidia-smi only) the check is skipped with a VRAM_UNKNOWN warning. Env BLENDER_AGENT_GPU_MIN_FREE_MIB."
        },
        "gpu_slot_prefix": {
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Lock file prefix of the GPU slots: slot n is an flock on '<prefix>-<n>.lock'. null = per-user default /tmp/ba-<uid>/gpu-slot. A shared path shares slots across users; a flock wrapper script's prefix with the same slot count counts both against one budget. Env BLENDER_AGENT_GPU_SLOT_PREFIX."
        },
        "gpu_slots_for_cpu_renders": {
            "type": "boolean",
            "default": false,
            "description": "Renders in GPU-free daemons (Cycles on the CPU) take GPU slots too. Env BLENDER_AGENT_GPU_SLOTS_FOR_CPU_RENDERS."
        },
        "gpu_wait_timeout_ms": {
            "type": "integer",
            "minimum": 0,
            "maximum": 86400000,
            "default": 60000,
            "description": "Longest a render waits for a GPU slot or gpu_min_free_mib before failing TIMEOUT (details.reason GPU_BUSY, free vs required MiB, the sessions holding the slots). Bounds background jobs at stage gpu_wait too; a synchronous request is also capped by default_timeout_ms. 0: no bound of its own. Env BLENDER_AGENT_GPU_WAIT_TIMEOUT_MS."
        },
        "script_max_source_bytes": {
            "type": "integer",
            "minimum": 1,
            "maximum": 1073741824,
            "default": 67108864,
            "description": "Cap on a script.run program's UTF-8 source and on each module file it imports. Env BLENDER_AGENT_SCRIPT_MAX_SOURCE_BYTES."
        },
        "script_module_paths": {
            "type": "array",
            "items": {"type": "string"},
            "default": [],
            "description": "Read-only directories script.run imports module files from (import './x.js' relative to the importing file, or 'kit/rig.js' under a path); files are only read, never outside these directories. script.run module_paths overrides them per call. Env BLENDER_AGENT_SCRIPT_MODULE_PATHS (':'-separated)."
        }
    })
}

fn config_object() -> Value {
    let required: Vec<Value> = CONFIG_KEYS
        .iter()
        .map(|key| Value::String((*key).to_string()))
        .collect();
    json!({
        "type": "object",
        "description": "Effective daemon configuration: file values plus environment overrides.",
        "properties": config_properties(),
        "required": required,
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    let key_enum: Vec<Value> = CONFIG_KEYS
        .iter()
        .map(|key| Value::String((*key).to_string()))
        .collect();

    vec![
        CommandSpec {
            name: "config.get".into(),
            category: "config".into(),
            summary: "Return the effective daemon configuration and the built-in defaults. Use pool.status for live worker-pool state.".into(),
            description: "Use config.set to change a value, config.reset to restore defaults.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "config": config_object(),
                    "defaults": config_object()
                },
                "required": ["config", "defaults"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Read the effective config and defaults.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Control,
        },
        CommandSpec {
            name: "config.set".into(),
            category: "config".into(),
            summary: "Sets this session daemon's configuration (timeouts, GPU slots, worker caps, ...); persist also saves them for future daemons. Use render.configure for the scene's own render settings.".into(),
            description: "Values are validated against documented types and ranges.\nRuntime effect by key: timeouts, log_level and inline_thumbnail_max_dim apply now; pool_size and prewarm_shaders act on the warm pool; cache_dir, idle_shutdown_secs, default_engine and cycles_device reach only new daemons through the file.\ndefault_engine does not retarget the open scene's render engine.\npool.scale changes pool size immediately; config.reset undoes overrides.".into(),
            side_effects: "Live config of this session daemon, the set keys in the user config file (e.g. ~/.config/blender-agent/config.json) when persist, and pool workers started or stopped; never scene data.".into(),
            cost_hint: "Cheap; pool changes may start or stop workers.".into(),
            params_schema: {
                let mut props = match config_properties() {
                    Value::Object(map) => map,
                    _ => unreachable!(),
                };
                props.insert(
                    "values".into(),
                    json!({
                        "type": "object",
                        "description": "Partial map of configuration key to new value; unlisted keys stay unchanged.",
                        "properties": config_properties(),
                        "minProperties": 1,
                        "additionalProperties": false
                    }),
                );
                props.insert(
                    "key".into(),
                    json!({"type": "string", "enum": key_enum.clone(), "description": "Single configuration key to update, paired with value; alternative to values."}),
                );
                props.insert(
                    "value".into(),
                    json!({"description": "New value for key."}),
                );
                props.insert(
                    "persist".into(),
                    json!({"type": "boolean", "default": false, "description": "Also merge the keys set here into the user config file, keeping its other keys, so every new daemon on this machine inherits them."}),
                );
                props.insert(
                    "apply_engine".into(),
                    json!({"type": "boolean", "default": true, "description": "Apply a cycles_device change to this session now; false stores the preference only. A GPU-free session only stores a GPU backend and keeps Cycles on the CPU."}),
                );
                json!({
                    "type": "object",
                    "properties": Value::Object(props),
                    "minProperties": 1,
                    "additionalProperties": false
                })
            },
            result_schema: json!({
                "type": "object",
                "properties": {
                    "updated": {"type": "array", "items": {"type": "string", "enum": key_enum.clone()}, "description": "Keys that were changed."},
                    "config": config_object()
                },
                "required": ["updated", "config"]
            }),
            examples: vec![
                CommandExample { params: json!({"values": {"log_level": "debug", "inline_thumbnail_max_dim": 512}}), note: "Verbose logs and larger inline thumbnails.".into() },
                CommandExample { params: json!({"values": {"python_timeout_ms": 1800000, "idle_shutdown_secs": 0}}), note: "Allow 30-minute Python jobs and keep the daemon alive.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "config.reset".into(),
            category: "config".into(),
            summary: "Reset given configuration keys, or all of them, to the built-in defaults. Use config.set to set explicit values.".into(),
            description: "Environment overrides outrank the file: a key can stay at its environment value after a reset, as reported in the effective config.\nPool and timeout changes take effect as for config.set.\nUse config.get to read effective values without changing them.".into(),
            side_effects: "Mutates the live config; with persist removes the reset keys from the user config file; delete_file deletes that file. Does not touch scene data, snapshots, or running jobs.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "description": "Config keys to reset; omit to reset every key.",
                        "items": {"type": "string", "enum": key_enum.clone()},
                        "minItems": 1,
                        "uniqueItems": true
                    },
                    "persist": {"type": "boolean", "default": false, "description": "Also remove the reset keys from the user config file, so new daemons use the defaults for them."},
                    "delete_file": {"type": "boolean", "default": false, "description": "Delete the user config file."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "reset": {"type": "array", "items": {"type": "string", "enum": key_enum.clone()}, "description": "Keys that were reset."},
                    "config": config_object()
                },
                "required": ["reset", "config"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Reset every configuration key to defaults.".into() },
                CommandExample { params: json!({"keys": ["log_level", "python_timeout_ms"]}), note: "Reset only the log level and Python timeout.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
