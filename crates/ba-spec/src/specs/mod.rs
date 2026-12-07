pub mod addon;
pub mod anim;
pub mod armature;
pub mod asset;
pub mod bake;
pub mod camera_light_world;
pub mod compositor;
pub mod config;
pub mod constraint;
pub mod escape;
pub mod geonodes;
pub mod jobs;
pub mod marker;
pub mod material;
pub mod mesh;
pub mod modifier;
pub mod nodegraph;
pub mod objects;
pub mod pool;
pub mod python;
pub mod render;
pub mod rig;
pub mod scene;
pub mod schema;
pub mod script;
pub mod session;
pub mod snapshot;
pub mod spatial;

use crate::job_options;
use crate::schema::CommandSpec;

/// Fast single-command lookup that constructs only the matching module's specs
/// instead of allocating all 83 command schemas on every CLI invocation.
pub fn find_spec(name: &str) -> Option<CommandSpec> {
    let prefix = name.split('.').next()?;
    let candidates: Vec<CommandSpec> = match prefix {
        "session" => session::specs(),
        "snapshot" => snapshot::specs(),
        "scene" => scene::specs(),
        "config" => config::specs(),
        "job" => jobs::specs(),
        "pool" => pool::specs(),
        "object" => objects::specs(),
        "mesh" => mesh::specs(),
        "material" => material::specs(),
        "nodegraph" => nodegraph::specs(),
        "modifier" => modifier::specs(),
        "geonodes" => geonodes::specs(),
        "constraint" => constraint::specs(),
        "camera" | "light" | "world" => camera_light_world::specs(),
        "rig" => rig::specs(),
        "anim" => anim::specs(),
        "marker" => marker::specs(),
        "armature" => armature::specs(),
        "render" => render::specs(),
        "bake" => bake::specs(),
        "compositor" => compositor::specs(),
        "asset" => asset::specs(),
        "schema" => schema::specs(),
        "python" => python::specs(),
        "script" => script::specs(),
        "addon" => addon::specs(),
        "rna" | "ops" => escape::specs(),
        _ => return None,
    };
    candidates
        .into_iter()
        .find(|s| s.name == name)
        .or_else(|| spatial::specs().into_iter().find(|s| s.name == name))
        .map(with_gpu_admission)
        .map(with_deprecation_warnings)
        .map(job_options::merge_into)
}

pub fn all_specs() -> Vec<CommandSpec> {
    let mut out = Vec::new();
    out.extend(session::specs());
    out.extend(snapshot::specs());
    out.extend(scene::specs());
    out.extend(config::specs());
    out.extend(jobs::specs());
    out.extend(pool::specs());
    out.extend(objects::specs());
    out.extend(mesh::specs());
    out.extend(material::specs());
    out.extend(nodegraph::specs());
    out.extend(modifier::specs());
    out.extend(geonodes::specs());
    out.extend(constraint::specs());
    out.extend(camera_light_world::specs());
    out.extend(rig::specs());
    out.extend(anim::specs());
    out.extend(marker::specs());
    out.extend(armature::specs());
    out.extend(render::specs());
    out.extend(bake::specs());
    out.extend(compositor::specs());
    out.extend(asset::specs());
    out.extend(schema::specs());
    out.extend(python::specs());
    out.extend(script::specs());
    out.extend(addon::specs());
    out.extend(escape::specs());
    out.extend(spatial::specs());
    out.into_iter()
        .map(with_gpu_admission)
        .map(with_deprecation_warnings)
        .map(job_options::merge_into)
        .collect()
}

/// Declare the result's `warnings` on commands that accept deprecated parameter names (see
/// [`crate::deprecated`]); the daemon reports each old name used there.
fn with_deprecation_warnings(mut spec: CommandSpec) -> CommandSpec {
    // Job-key entries ("*") answer with a job record when they submit one, not this result.
    let replaces = crate::deprecated::DEPRECATED_COMMANDS
        .iter()
        .any(|(_, new)| *new == spec.name);
    if !replaces && !crate::deprecated::for_command(&spec.name).any(|entry| entry.command != "*") {
        return spec;
    }
    let schema = &mut spec.result_schema;
    let branches: Vec<&mut serde_json::Value> = match schema.get("oneOf") {
        Some(_) => schema["oneOf"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .collect(),
        None => vec![schema],
    };
    for branch in branches {
        if let Some(props) = branch
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        {
            props.entry("warnings").or_insert_with(|| {
                serde_json::json!({
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Non-fatal notes, such as a deprecated parameter name and the one to pass instead."
                })
            });
        }
    }
    spec
}

/// Commands that can render on the GPU, and so take a GPU slot in GPU sessions (see
/// `ba_commands::handlers::gpu`; pool.scale renders a VRAM probe frame on a worker).
pub const GPU_SLOT_COMMANDS: &[&str] = &[
    "render.preview",
    "render.frame",
    "render.contact_sheet",
    "render.sequence",
    "pool.scale",
    "pool.prewarm",
    "ops.call",
];

/// Add the GPU admission fields to the result schema of the [`GPU_SLOT_COMMANDS`].
fn with_gpu_admission(mut spec: CommandSpec) -> CommandSpec {
    if !GPU_SLOT_COMMANDS.contains(&spec.name.as_str()) {
        return spec;
    }
    // The top-level properties, or each oneOf branch's (pool.prewarm).
    let schema = &mut spec.result_schema;
    let branches: Vec<&mut serde_json::Value> = match schema.get("oneOf") {
        Some(_) => schema["oneOf"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .collect(),
        None => vec![schema],
    };
    for branch in branches {
        let Some(props) = branch
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        props.insert(
            "gpu_wait_ms".into(),
            serde_json::json!({
                "type": "number",
                "description": "Present when the call took a machine-wide GPU slot (GPU sessions, config.gpu_slots > 0): milliseconds it queued for the slot and for free VRAM before rendering."
            }),
        );
        props.insert(
            "gpu_slot".into(),
            serde_json::json!({
                "type": "object",
                "description": "Present with gpu_wait_ms: the GPU slot the call held while it rendered (released when the call returned), or mode 'external' when an external scheduler had admitted the call.",
                "properties": {
                    "mode": {"type": "string", "enum": ["slot", "external"], "description": "slot: the call took a blender-agent GPU slot. external: the request carried gpu_admitted (BLENDER_AGENT_GPU_ADMITTED=1 in the client's or daemon's environment, set by an external scheduler that already holds GPU admission), so no slot was taken."},
                    "slot": {"type": ["integer", "null"], "minimum": 1, "description": "Slot number (1-based); null in external mode."},
                    "slots": {"type": "integer", "minimum": 1, "description": "config.gpu_slots."},
                    "lock": {"type": ["string", "null"], "description": "Lock file of the slot ('<gpu_slot_prefix>-<slot>.lock'); null in external mode."},
                    "waited_for": {"type": ["string", "null"], "enum": ["slot", "vram", null], "description": "What it queued for last: 'slot' (all slots taken), 'vram' (free VRAM below gpu_min_free_mib), or null (granted at once)."},
                    "min_free_mib": {"type": "integer", "description": "config.gpu_min_free_mib."},
                    "free_vram_mib": {"type": ["integer", "null"], "description": "Free VRAM of the card when the slot was granted, or null when not checked."},
                    "vram_check": {"type": "string", "enum": ["off", "ok", "unknown"], "description": "off: gpu_min_free_mib is 0; ok: free VRAM reached it; unknown: VRAM cannot be measured on this machine, so it was not checked."},
                    "warnings": {"type": "array", "items": {"type": "object"}, "description": "VRAM_UNKNOWN once per daemon when gpu_min_free_mib is set but VRAM cannot be measured."}
                },
                "required": ["mode", "slot", "slots", "lock", "waited_for", "min_free_mib", "free_vram_mib", "vram_check", "warnings"],
                "additionalProperties": false
            }),
        );
    }
    spec
}
