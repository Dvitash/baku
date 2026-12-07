use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

const CONFIG_KEYS: [&str; 22] = [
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
    "preview_mode",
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
            "description": "Whether new daemons use Blender's GPU backend (Vulkan, Metal or OpenGL, whichever this Blender build uses on this platform). auto: when this machine has a usable GPU device; false: GPU-free mode (Cycles on the CPU). The GPU module initialises lazily and renders still queue for GPU slots. Env BLENDER_AGENT_GPU (auto, 1 or 0) wins; session.info gpu.reason says which applied."
        },
        "default_engine": {
            "type": "string",
            "enum": ["BLENDER_EEVEE", "CYCLES", "BLENDER_WORKBENCH"],
            "description": "Engine used when a new scene is reset or no explicit engine is given."
        },
        "cycles_device": {
            "type": "string",
            "enum": ["AUTO", "CPU", "CUDA", "OPTIX", "HIP", "METAL", "ONEAPI"],
            "description": "Cycles device preference. AUTO (default) picks the first backend with a usable device in the order OPTIX, CUDA, HIP, METAL, ONEAPI, then CPU. OPTIX/CUDA need NVIDIA, HIP AMD, METAL Apple silicon, ONEAPI Intel."
        },
        "pool_size": {
            "type": "integer",
            "minimum": 0,
            "maximum": 64,
            "description": "Pool size last set by pool.scale (written to the config file only with its persist true). Informational: no daemon spawns workers from this value at start, so a config file never allocates VRAM; call pool.scale."
        },
        "max_workers": {
            "type": "integer",
            "minimum": 1,
            "maximum": 64,
            "default": 8,
            "description": "Cap on warm worker daemons one session may run: pool.scale, pool.prewarm workers and render.sequence workers are clamped to it (with a warning). Env BLENDER_AGENT_MAX_WORKERS."
        },
        "prewarm_shaders": {
            "type": "boolean",
            "description": "Compile GPU and Cycles shaders when a worker starts instead of on the first render."
        },
        "cache_dir": {
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Shared cache root, exported to daemons as XDG_CACHE_HOME, for GPU pipeline and Cycles kernel caches (honoured where Blender reads XDG_CACHE_HOME, i.e. Linux). null uses the default user cache. Absolute path."
        },
        "default_timeout_ms": {
            "type": "integer",
            "minimum": 1,
            "maximum": 86400000,
            "description": "Default client/job timeout in milliseconds (max 24 h)."
        },
        "python_timeout_ms": {
            "type": "integer",
            "minimum": 1,
            "maximum": 86400000,
            "description": "Timeout for python.exec / python.run_file in milliseconds. There is no 60 s cap; raise it for long simulations."
        },
        "idle_shutdown_secs": {
            "type": "integer",
            "minimum": 0,
            "maximum": 604800,
            "description": "Seconds without requests before the daemon shuts itself down and releases VRAM. 0 disables idle shutdown."
        },
        "log_level": {
            "type": "string",
            "enum": ["error", "warn", "info", "debug", "trace"],
            "description": "Daemon log verbosity."
        },
        "preview_mode": {
            "type": "string",
            "enum": ["workbench", "eevee_fast", "eevee_full"],
            "description": "Preset of the deprecated render.preview alias when it passes none: workbench (solid shading, fastest), eevee_fast (EEVEE, subdivision simplified), eevee_full (production fidelity)."
        },
        "inline_thumbnail_max_dim": {
            "type": "integer",
            "minimum": 16,
            "maximum": 2048,
            "description": "Maximum pixel dimension of inline base64 thumbnails returned by render commands."
        },
        "gl_shader_cache_size": {
            "type": "integer",
            "minimum": 0,
            "maximum": 68719476736u64,
            "default": 4294967296u64,
            "description": "NVIDIA shader disk cache budget in bytes, exported to new daemons as __GL_SHADER_DISK_CACHE_SIZE when that variable is unset and an NVIDIA driver is present. A larger budget stops other scenes' shaders evicting yours. 0 leaves the driver default."
        },
        "python_health": {
            "type": "boolean",
            "default": true,
            "description": "Add the health summary (invalid drivers, dependency cycles, missing images, objects without materials, zero scale, datablock counts and a diff against the previous run) to python.exec / python.run_file results. Their health param overrides it per call. Env BLENDER_AGENT_PYTHON_HEALTH."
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
            "description": "Free VRAM (MiB, whole card, so other programs' use counts) a render waits for after getting a slot. 0 = no check. Where VRAM cannot be measured (nvidia-smi only) the check is skipped with a VRAM_UNKNOWN warning. Env BLENDER_AGENT_GPU_MIN_FREE_MIB."
        },
        "gpu_slot_prefix": {
            "type": ["string", "null"],
            "minLength": 1,
            "description": "Lock file prefix of the GPU slots: slot n is an flock on '<prefix>-<n>.lock'. null = per-user default (/tmp/ba-<uid>/gpu-slot). Point it at a shared path to share slots across users, or at a flock wrapper script's prefix (same slot count) so both count against one budget. Env BLENDER_AGENT_GPU_SLOT_PREFIX."
        },
        "gpu_slots_for_cpu_renders": {
            "type": "boolean",
            "default": false,
            "description": "Renders in GPU-free daemons (Cycles on the CPU) take GPU slots too: for tests, or to throttle CPU renders the same way. Env BLENDER_AGENT_GPU_SLOTS_FOR_CPU_RENDERS."
        },
        "gpu_wait_timeout_ms": {
            "type": "integer",
            "minimum": 0,
            "maximum": 86400000,
            "default": 60000,
            "description": "Longest a synchronous render waits for a GPU slot or gpu_min_free_mib before failing with TIMEOUT (details.reason GPU_BUSY, free vs required MiB). Background jobs keep waiting (stage gpu_wait) until job.cancel. 0 = only default_timeout_ms. Env BLENDER_AGENT_GPU_WAIT_TIMEOUT_MS."
        },
        "script_max_source_bytes": {
            "type": "integer",
            "minimum": 1,
            "maximum": 1073741824,
            "default": 67108864,
            "description": "Cap in bytes on a script.run program's source (UTF-8) and on each module file it imports; a sanity limit (default 64 MiB). Env BLENDER_AGENT_SCRIPT_MAX_SOURCE_BYTES."
        },
        "script_module_paths": {
            "type": "array",
            "items": {"type": "string"},
            "default": [],
            "description": "Read-only directories script.run imports module files from (import './x.js' relative to the importing file, or 'kit/rig.js' under a path); script.run module_paths overrides them per call. Files are only read, never outside these directories. Env BLENDER_AGENT_SCRIPT_MODULE_PATHS (':'-separated)."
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
        "description": "Effective daemon configuration (file values plus environment overrides).",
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
            summary: "Return the effective daemon configuration and the built-in defaults. Use pool.status for live worker state rather than configured values.".into(),
            description: "Reports the live configuration: engine/device defaults, worker pool size, shader prewarm and cache directory, client and Python timeouts, idle shutdown, log level, preview mode, and inline thumbnail size. 'config' is the effective value after the config file and environment overrides; 'defaults' is the built-in baseline useful for deciding what to reset.".into(),
            when_to_use: "Use before changing settings, to explain runtime behavior (for example why previews are using a particular mode), or to compare against defaults. Use config.set to change values, config.reset to return to defaults, and pool.status for live worker-pool state rather than configured pool_size.".into(),
            side_effects: "None.".into(),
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
            summary: "Set this session daemon's configuration values (preview mode, timeouts, GPU slots, pool size, ...); persist: true also saves them for future daemons. Use render.configure for the scene's own render settings.".into(),
            description: "Applies a partial map of configuration keys to the running daemon. By default the change lasts for this session only and the config file is untouched; persist: true also merges just the keys set here into the user config file (other keys in the file stay as they are) so newly spawned daemons on this machine inherit them. Unlisted keys are unchanged; values are validated against the documented types and ranges. Runtime effects depend on the key: timeouts/log level/preview mode/thumbnail size apply immediately, pool_size and prewarm_shaders affect the supervisor's warm pool, and cache_dir/idle_shutdown_secs/default engine/device only reach new daemons through the file (persist: true). Changing default_engine does NOT retarget the currently open scene's render engine.".into(),
            when_to_use: "Use to tune the environment once (for example preview_mode=workbench, python_timeout_ms=1800000) rather than repeating per-command parameters. Use render.configure for the active scene's engine/resolution/samples; use pool.scale to change pool size right now; use config.reset to undo overrides.".into(),
            side_effects: "Mutates the live config of this session daemon. With persist: true, also writes the set keys into the user config file (for example ~/.config/blender-agent/config.json), where they outlive this daemon and apply to every new daemon on the machine. Some changes (pool size, prewarm, cache dir) trigger supervisor work or only affect future daemons; none of them alter scene data.".into(),
            cost_hint: "Cheap; changing pool settings may start or stop workers.".into(),
            params_schema: {
                let mut props = match config_properties() {
                    Value::Object(map) => map,
                    _ => unreachable!(),
                };
                props.insert(
                    "values".into(),
                    json!({
                        "type": "object",
                        "description": "Partial config map: key -> new value. Unlisted keys stay unchanged.",
                        "properties": config_properties(),
                        "minProperties": 1,
                        "additionalProperties": false
                    }),
                );
                props.insert(
                    "key".into(),
                    json!({"type": "string", "enum": key_enum.clone(), "description": "Single configuration key to update (paired with value)."}),
                );
                props.insert(
                    "value".into(),
                    json!({"description": "New value for the specified single key."}),
                );
                props.insert(
                    "persist".into(),
                    json!({"type": "boolean", "default": false, "description": "Also write the keys set here into the user config file (merged; other keys in the file are kept), so every new daemon on this machine inherits them. Leave false for settings only this session needs."}),
                );
                props.insert(
                    "apply_engine".into(),
                    json!({"type": "boolean", "default": true, "description": "Apply a cycles_device change to this session now; false only stores the preference. A GPU-free session only stores a GPU backend and keeps Cycles on the CPU."}),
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
                CommandExample { params: json!({"values": {"preview_mode": "workbench", "inline_thumbnail_max_dim": 512}}), note: "Faster previews and larger inline thumbnails.".into() },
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
            description: "Restores the built-in defaults of the listed keys in this session daemon, or of every key when 'keys' is omitted. With persist: true it also removes those keys from the user config file (other keys in the file stay). Returns the keys that changed and the resulting effective configuration. Environment overrides still win over the file, so a key can remain at its environment value after a reset; that is reported through the effective config.".into(),
            when_to_use: "Use to undo a tuning experiment, recover from a bad persisted value, or return a machine to known defaults. Use config.set to set explicit values; use config.get to see effective values and defaults without changing anything.".into(),
            side_effects: "Mutates the live config; with persist: true removes the reset keys from the user config file, and delete_file deletes that file. Does not touch scene data, snapshots, or running jobs. A pool or timeout change takes effect as described for config.set.".into(),
            cost_hint: "Cheap; persisting writes one small file.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "description": "Config keys to reset. Omit to reset every key.",
                        "items": {"type": "string", "enum": key_enum.clone()},
                        "minItems": 1,
                        "uniqueItems": true
                    },
                    "persist": {"type": "boolean", "default": false, "description": "Also remove the reset keys from the user config file, so new daemons use the defaults for them too."},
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
                CommandExample { params: json!({"keys": ["preview_mode", "python_timeout_ms"]}), note: "Reset only the preview mode and Python timeout.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
