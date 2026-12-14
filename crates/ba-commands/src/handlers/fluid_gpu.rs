//! GPU fluid bake handler: `bake.physics` with `solver: "GPU"`.
//!
//! The bake itself runs in the pure-Rust + standalone-WGSL `ba-fluid-gpu` solver,
//! never in Mantaflow. This module only translates the request: it builds a
//! `DomainConfig` (mode, preset, grid, bounds, gravity, fps, particle budget),
//! the emitters and the colliders from the flexible `gpu_fluid` JSON, steps a
//! `FluidSession` once per requested frame, then hands the liquid surface
//! straight to Blender in memory (`engine.mesh_upload`, zero disk serialization)
//! and/or writes the gas frames as `.vdb` / the liquid cache as `.bfluid`.
//!
//! Everything stays lazy: parsing, [`presets_json`] and [`shader_preset_json`]
//! (and building a session or its domain) never create a `wgpu` instance,
//! adapter or device. The GPU is acquired by `FluidSession::step_frame` on the
//! first simulated frame, so a daemon that never runs a GPU fluid bake never
//! initialises a graphics driver.

use ba_fluid_gpu::bench_scene;
use ba_fluid_gpu::collider::Collider;
use ba_fluid_gpu::config::{
    BoundaryMask, DomainConfig, GasConfig, GasPreset, LiquidConfig, LiquidPreset, SolverMode,
};
use ba_fluid_gpu::emitter::{GasEmitter, LiquidEmitter};
use ba_fluid_gpu::export::{self, BfluidFrame};
use ba_fluid_gpu::session::FluidSession;
use ba_fluid_gpu::{FluidError, MAX_GRID_RES, MIN_GRID_RES};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Grid the solver builds when `gpu_fluid.resolution` is absent.
const DEFAULT_RESOLUTION: [u32; 3] = [64, 64, 64];
/// Grid the canonical shorthand scenes build when `resolution` is absent.
const SCENE_RESOLUTION: [u32; 3] = [128, 128, 128];
/// Liquid particle budget the canonical shorthand scenes build with.
const SCENE_PARTICLES: u32 = 200_000;

/// Shape variants of `ba_fluid_gpu::emitter::LiquidEmitterShape`.
const LIQUID_SHAPES: [&str; 7] = [
    "Sphere",
    "Box",
    "Cylinder",
    "Jet",
    "CrownRing",
    "WallSplat",
    "MeshSurface",
];
/// Shape variants of `ba_fluid_gpu::emitter::GasEmitterShape`.
const GAS_SHAPES: [&str; 4] = ["Sphere", "Box", "Cylinder", "Jet"];
/// Shape variants of `ba_fluid_gpu::collider::ColliderShape`.
const COLLIDER_SHAPES: [&str; 6] = [
    "Plane",
    "Box",
    "Sphere",
    "Capsule",
    "Cylinder",
    "TriangleMesh",
];

/// Hint for an unknown liquid preset.
const LIQUID_PRESET_HINT: &str =
    "Liquid presets: arterial_blood, thick_blood, water, ooze, honey (gpu_fluid.preset).";
/// Hint for an unknown gas preset.
const GAS_PRESET_HINT: &str = "Gas presets: fire, smoke, explosion, steam (gpu_fluid.preset).";

// ---------------------------------------------------------------------------
// Preset introspection
// ---------------------------------------------------------------------------

/// Every built-in liquid, gas, adhesion and shader preset as one JSON value.
///
/// Pure data: no `wgpu` instance is created and no VRAM is allocated.
pub fn presets_json() -> Value {
    ba_fluid_gpu::list_presets_json()
}

/// One Cycles material preset (Beer-Lambert liquid or blackbody volume) by name.
///
/// Accepts the same aliases as `ba_fluid_gpu::materials::material_preset_by_name`
/// (`"Arterial Blood"`, `"arterial-blood"`, `"blood"`, `"fire"`, ...).
pub fn shader_preset_json(name: &str) -> Result<Value, CommandError> {
    let preset = ba_fluid_gpu::materials::material_preset_by_name(name).ok_or_else(|| {
        validation(
            format!("Unknown fluid material preset '{name}'"),
            "Use arterial_blood, thick_blood, water, ooze, honey, fire, smoke, explosion or steam.",
        )
    })?;
    serde_json::to_value(&preset).map_err(|error| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Cannot serialize fluid material preset '{name}': {error}"),
        )
    })
}

// ---------------------------------------------------------------------------
// Script entry point
// ---------------------------------------------------------------------------

/// JSON entry point for scripts: `presets`, `shader_preset` or `bake`.
///
/// Only `bake` can reach the GPU; the introspection actions are pure data.
pub fn run_gpu_fluid_script(engine: &BlenderEngine, params: &Value) -> Result<Value, CommandError> {
    let empty = Value::Object(Map::new());
    let params = if params.is_null() { &empty } else { params };
    let Some(map) = params.as_object() else {
        return Err(validation(
            "'params' must be an object",
            "Pass {\"action\": \"presets\"}, {\"action\": \"shader_preset\", \"name\": \"arterial_blood\"} or {\"action\": \"bake\", \"frame_start\": 1, \"frame_end\": 24, \"gpu_fluid\": {...}}.",
        ));
    };
    let action = match get(map, "action") {
        None => "solve",
        Some(Value::String(action)) => action.trim(),
        Some(other) => {
            return Err(validation(
                format!("'action' must be a string, got {other}"),
                "Use action \"presets\", \"shader_preset\" or \"bake\".",
            ));
        }
    };
    match action {
        "presets" | "list_presets" => Ok(presets_json()),
        "shader_preset" | "preset" | "material" => {
            let Some(Value::String(name)) = get(map, "name").or_else(|| get(map, "preset")) else {
                return Err(validation(
                    "'name' is required for action \"shader_preset\"",
                    "Pass {\"action\": \"shader_preset\", \"name\": \"arterial_blood\"}.",
                ));
            };
            shader_preset_json(name)
        }
        "bake" | "solve" => {
            let objects = match get(map, "objects") {
                None => Vec::new(),
                Some(value) => object_names(value)?,
            };
            let frame_start = match get(map, "frame_start") {
                None => 1,
                Some(value) => integer(value, "frame_start")?,
            };
            let frame_end = match get(map, "frame_end") {
                Some(value) => integer(value, "frame_end")?,
                None => match get(map, "frames") {
                    Some(value) => {
                        let count = integer(value, "frames")?;
                        if count < 1 {
                            return Err(validation("'frames' must be >= 1", "Pass frames >= 1."));
                        }
                        frame_start + count - 1
                    }
                    None => frame_start,
                },
            };
            let gpu_fluid = match get(map, "gpu_fluid") {
                Some(v) => v.clone(),
                None => {
                    // Accept flat ba.fluid.solve({ scene, preset, resolution, output_object, ... }) directly
                    let mut flat = map.clone();
                    for meta in ["action", "objects", "frame_start", "frame_end", "frames"] {
                        flat.remove(meta);
                    }
                    Value::Object(flat)
                }
            };
            run_gpu_fluid_bake(engine, &objects, frame_start, frame_end, &gpu_fluid)
        }
        other => Err(validation(
            format!("Unknown fluid action '{other}'"),
            "Use action \"presets\", \"shader_preset\" or \"bake\".",
        )),
    }
}

// ---------------------------------------------------------------------------
// bake.physics solver=GPU
// ---------------------------------------------------------------------------

/// One fully configured GPU fluid bake, ready for a lazy `FluidSession`.
struct GpuFluidPlan {
    domain: DomainConfig,
    liquid: Vec<LiquidEmitter>,
    gas: Vec<GasEmitter>,
    colliders: Vec<Collider>,
    output_object: String,
    vdb_dir: Option<PathBuf>,
    bfluid_dir: Option<PathBuf>,
    include_velocity: bool,
}

/// Simulate `frame_start..=frame_end` with the GPU fluid solver and return a
/// `bake.physics` result object.
///
/// `gpu_fluid` is read flexibly (see `gpu_fluid_plan`): every key is optional,
/// and emitters/colliders accept both the crate's serialized form and a friendly
/// `{"shape": {"type": "sphere", ...}}` tag.
pub fn run_gpu_fluid_bake(
    engine: &BlenderEngine,
    objects: &[String],
    frame_start: i64,
    frame_end: i64,
    gpu_fluid: &Value,
) -> Result<Value, CommandError> {
    let (frame_count, mut cache_frame) = frame_window(frame_start, frame_end)?;

    let blend_file = engine.file_path();
    let plan = gpu_fluid_plan(&blend_file, objects, gpu_fluid)?;
    let GpuFluidPlan {
        domain,
        liquid,
        gas,
        colliders,
        output_object,
        vdb_dir,
        bfluid_dir,
        include_velocity,
    } = plan;
    let mode = domain.mode;
    let resolution = domain.resolution;
    let domain_min = domain.domain_min;
    let domain_max = domain.domain_max;
    let gravity = domain.gravity;
    let fps = domain.fps;
    let max_particles = domain.liquid.max_particles;
    let preset = json!({"liquid": domain.liquid.preset, "gas": domain.gas.preset});

    // A brand-new session is completely lazy: no instance, adapter or device exists
    // until step_frame. init_domain and add_* only validate and store plain data.
    let mut session = FluidSession::new();
    session.init_domain(domain).map_err(fluid_error)?;
    for emitter in liquid {
        session.add_emitter(emitter).map_err(fluid_error)?;
    }
    for emitter in gas {
        session.add_gas_emitter(emitter).map_err(fluid_error)?;
    }
    for collider in colliders {
        session.add_obstacle(collider).map_err(fluid_error)?;
    }
    let liquid_emitters = session.liquid_emitters().len();
    let gas_emitters = session.gas_emitters().len();
    let collider_count = session.obstacles().len();

    if let Some(dir) = &vdb_dir {
        create_dir("vdb_dir", dir)?;
    }
    if let Some(dir) = &bfluid_dir {
        create_dir("bfluid_dir", dir)?;
    }

    let started = Instant::now();
    let mut step_ms = 0.0f64;
    let mut mesh_ms = 0.0f64;
    let mut peak_particles = 0u32;
    let mut peak_whitewater = 0u32;
    let mut peak_bricks = 0u32;
    let mut max_temp_k = 0.0f32;
    let mut mesh_frames = 0u32;
    let mut vertices = 0usize;
    let mut triangles = 0usize;
    let mut overflow = false;
    let mut vdb_frames = 0u32;
    let mut vdb_bytes = 0usize;
    let mut bfluid_frames = 0u32;
    let mut bfluid_bytes = 0usize;

    for offset in 0..frame_count {
        let frame_number = frame_start + offset;
        let telemetry = session.step_frame().map_err(fluid_error)?;
        if let Some(liquid) = &telemetry.liquid {
            step_ms += liquid.step_ms;
            peak_particles = peak_particles.max(liquid.particle_count);
            peak_whitewater = peak_whitewater.max(liquid.whitewater_count);
        }
        if let Some(gas) = &telemetry.gas {
            step_ms += gas.step_ms;
            peak_bricks = peak_bricks.max(gas.active_bricks);
            max_temp_k = max_temp_k.max(gas.max_temp_k);
        }

        // A gas-only solve has no surface; extracting a mesh needs the liquid solver.
        let mesh = if mode == SolverMode::Gas {
            None
        } else {
            let mesh = session.extract_mesh().map_err(fluid_error)?;
            mesh_ms += mesh.extract_ms;
            Some(mesh)
        };

        if let (Some(dir), Some(mesh)) = (&bfluid_dir, mesh.as_ref()) {
            let cache = BfluidFrame {
                frame: cache_frame,
                mesh: mesh.clone(),
                whitewater: session.read_whitewater().map_err(fluid_error)?,
            };
            let path = dir.join(format!("frame_{frame_number:04}.bfluid"));
            bfluid_bytes += export::write_bfluid_file(&path, &cache).map_err(fluid_error)?;
            bfluid_frames += 1;
        }

        if let Some(mesh) = &mesh
            && !mesh.is_empty()
        {
            // Zero disk serialization: the payload goes straight to Blender 5.3.
            let payload = export::to_blender_mesh_payload(mesh, true).map_err(fluid_error)?;
            engine
                .mesh_upload(
                    &output_object,
                    &payload.verts_xyz,
                    &payload.face_verts,
                    &payload.face_sizes,
                    true,
                )
                .map_err(super::session::map_shim_err)?;
            mesh_frames += 1;
            vertices = mesh.vertex_count();
            triangles = mesh.triangle_count();
            overflow |= mesh.vertex_overflow || mesh.triangle_overflow;
        }

        if let Some(dir) = &vdb_dir {
            let path = dir.join(format!("frame_{frame_number:04}.vdb"));
            vdb_bytes += session
                .export_vdb(&path, include_velocity)
                .map_err(fluid_error)?;
            vdb_frames += 1;
        }

        cache_frame = cache_frame.saturating_add(1);
    }

    if mode == SolverMode::Liquid && mesh_frames == 0 {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!(
                "The GPU liquid bake produced no surface mesh over frames {frame_start}..{frame_end}"
            ),
        )
        .with_hint("Check that the emitters lie inside domain_min..domain_max, that their frame window overlaps the bake range, and that the preset actually seeds particles.")
        .with_details(json!({
            "mode": "liquid",
            "resolution": resolution,
            "frame_start": frame_start,
            "frame_end": frame_end,
            "emitters": liquid_emitters,
            "colliders": collider_count,
        })));
    }

    let elapsed_ms = round_ms(started.elapsed().as_secs_f64() * 1000.0);
    let frames = frame_count.max(1) as f64;
    let adapter = session.adapter_summary().map(|summary| {
        json!({
            "name": summary.name,
            "backend": summary.backend,
            "device_type": summary.device_type,
        })
    });
    let details = json!({
        "mode": mode,
        "preset": preset,
        "resolution": resolution,
        "domain_min": domain_min,
        "domain_max": domain_max,
        "gravity": gravity,
        "fps": fps,
        "max_particles": max_particles,
        "emitters": liquid_emitters,
        "gas_emitters": gas_emitters,
        "colliders": collider_count,
        "output_object": output_object,
        "mesh": {
            "frames": mesh_frames,
            "vertices": vertices,
            "triangles": triangles,
            "overflow": overflow,
            "avg_ms": mesh_ms / frames,
        },
        "vdb": vdb_dir.as_ref().map(|dir| json!({
            "dir": dir.display().to_string(),
            "frames": vdb_frames,
            "bytes": vdb_bytes,
            "include_velocity": include_velocity,
        })),
        "bfluid": bfluid_dir.as_ref().map(|dir| json!({
            "dir": dir.display().to_string(),
            "frames": bfluid_frames,
            "bytes": bfluid_bytes,
        })),
        "adapter": adapter,
        "liquid": {
            "particles_peak": peak_particles,
            "whitewater_peak": peak_whitewater,
        },
        "gas": {
            "active_bricks_peak": peak_bricks,
            "max_temp_k": max_temp_k,
        },
        "avg_step_ms": step_ms / frames,
        "avg_frame_ms": elapsed_ms / frames,
    });

    Ok(json!({
        "count": 1,
        "baked": [json!({
            "object": output_object,
            "objects": [output_object],
            "kind": "FLUID",
            "frame_start": frame_start,
            "frame_end": frame_end,
            "frame_count": frame_count,
            "elapsed_ms": elapsed_ms,
        })],
        "skipped": [],
        "errors": [],
        "frame_start": frame_start,
        "frame_end": frame_end,
        "frame_step": 1,
        "total_frames": frame_count,
        "types": ["fluid"],
        "requested_objects": objects,
        "solver": "GPU",
        "gpu_fluid": details,
        "elapsed_ms": elapsed_ms,
    }))
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

/// Validate the requested frame window and return `(frame_count, first_cache_frame)`.
fn frame_window(frame_start: i64, frame_end: i64) -> Result<(i64, u32), CommandError> {
    if frame_start < 0 {
        return Err(validation(
            format!("frame_start ({frame_start}) must be >= 0 for solver=GPU"),
            "The GPU solver starts at frame 0; pass frame_start: 0 or later.",
        ));
    }
    if frame_end < frame_start {
        return Err(validation(
            format!("frame_end ({frame_end}) must be >= frame_start ({frame_start})"),
            "For a single-frame bake pass frame_start: 12, frame_end: 12.",
        ));
    }
    let first = u32::try_from(frame_start).map_err(|_| {
        validation(
            format!("frame_start ({frame_start}) is beyond the GPU solver's frame range"),
            "Bake a range that starts inside 0..=4294967295.",
        )
    })?;
    Ok((frame_end - frame_start + 1, first))
}

/// Resolve `gpu_fluid` into a fully validated plan (no GPU work).
fn gpu_fluid_plan(
    blend_file: &str,
    objects: &[String],
    params: &Value,
) -> Result<GpuFluidPlan, CommandError> {
    let empty = Value::Object(Map::new());
    let params = if params.is_null() { &empty } else { params };
    let Some(map) = params.as_object() else {
        return Err(validation(
            "'gpu_fluid' must be an object",
            "Pass gpu_fluid: {\"mode\": \"liquid\", \"preset\": \"arterial_blood\", \"resolution\": [64, 64, 64]} or omit it.",
        ));
    };

    let scene = match get(map, "scene") {
        None => None,
        Some(Value::String(raw)) => Some(Scene::parse(raw).ok_or_else(|| {
            validation(
                format!("Unknown fluid scene '{raw}'"),
                "Use scene: \"blood_wall_splat\", \"fireball\" or \"adhesion_probe\", or drop it to build the domain from gpu_fluid.",
            )
        })?),
        Some(other) => {
            return Err(validation(
                format!("'scene' must be a string, got {other}"),
                "Use scene: \"blood_wall_splat\", \"fireball\" or \"adhesion_probe\".",
            ));
        }
    };
    let scene_mode = scene.map(|scene| {
        if scene.is_gas() {
            SolverMode::Gas
        } else {
            SolverMode::Liquid
        }
    });
    let mode = match get(map, "mode") {
        None => scene_mode.unwrap_or(SolverMode::Liquid),
        Some(Value::String(raw)) => {
            let mode = parse_mode(raw)?;
            if let Some(scene) = scene
                && !scene.supports(mode)
            {
                return Err(validation(
                    format!("mode \"{raw}\" cannot run the \"{}\" scene", scene.label()),
                    "blood_wall_splat and adhesion_probe are liquid scenes, fireball is a gas scene; mode \"coupled\" runs either.",
                ));
            }
            mode
        }
        Some(other) => {
            return Err(validation(
                format!("'mode' must be a string, got {other}"),
                "Use mode: \"liquid\", \"gas\" or \"coupled\".",
            ));
        }
    };

    let mut domain = DomainConfig::default();
    let mut liquid: Vec<LiquidEmitter> = Vec::new();
    let mut gas: Vec<GasEmitter> = Vec::new();
    let mut colliders: Vec<Collider> = Vec::new();
    match scene {
        None => {
            domain.resolution = DEFAULT_RESOLUTION;
            domain.boundaries = match mode {
                SolverMode::Liquid => BoundaryMask::all_closed(),
                SolverMode::Gas => BoundaryMask::open_sides_and_top(),
                SolverMode::Coupled => BoundaryMask::open_top(),
            };
        }
        Some(Scene::BloodWallSplat) => {
            let (built, emitters, obstacles) =
                bench_scene::blood_wall_splat_and_crown_splash(SCENE_RESOLUTION, SCENE_PARTICLES);
            domain = built;
            liquid = emitters;
            colliders = obstacles;
        }
        Some(Scene::AdhesionProbe) => {
            let (built, emitters, obstacles) = bench_scene::vertical_wall_adhesion_probe(true);
            domain = built;
            liquid = emitters;
            colliders = obstacles;
        }
        Some(Scene::Fireball) => {
            let (built, emitters, obstacles) =
                bench_scene::fireball_explosion_smoke(SCENE_RESOLUTION);
            domain = built;
            gas = emitters;
            colliders = obstacles;
        }
    }
    domain.mode = mode;

    if let Some(value) = get(map, "preset") {
        let Some(raw) = value.as_str() else {
            return Err(validation(
                format!("'preset' must be a string, got {value}"),
                "Liquid presets: arterial_blood, thick_blood, water, ooze, honey. Gas presets: fire, smoke, explosion, steam.",
            ));
        };
        match mode {
            SolverMode::Gas => {
                let Some(preset) = gas_preset(raw) else {
                    return Err(validation(
                        format!("Unknown gas preset '{raw}'"),
                        GAS_PRESET_HINT,
                    ));
                };
                domain.gas = GasConfig::from_preset(preset);
            }
            SolverMode::Liquid => {
                let Some(preset) = liquid_preset(raw) else {
                    return Err(validation(
                        format!("Unknown liquid preset '{raw}'"),
                        LIQUID_PRESET_HINT,
                    ));
                };
                domain.liquid = LiquidConfig::from_preset(preset);
            }
            SolverMode::Coupled => {
                if let Some(preset) = liquid_preset(raw) {
                    domain.liquid = LiquidConfig::from_preset(preset);
                } else if let Some(preset) = gas_preset(raw) {
                    domain.gas = GasConfig::from_preset(preset);
                } else {
                    return Err(validation(
                        format!("Unknown fluid preset '{raw}'"),
                        "Liquid presets: arterial_blood, thick_blood, water, ooze, honey. Gas presets: fire, smoke, explosion, steam.",
                    ));
                }
            }
        }
    }

    if let Some(value) = get(map, "resolution") {
        domain.resolution = resolution(value)?;
    }
    if let Some(value) = get(map, "domain_min") {
        domain.domain_min = vec3(value, "domain_min")?;
    }
    if let Some(value) = get(map, "domain_max") {
        domain.domain_max = vec3(value, "domain_max")?;
    }
    if let Some(value) = get(map, "gravity") {
        domain.gravity = vec3(value, "gravity")?;
    }
    if let Some(value) = get(map, "fps") {
        domain.fps = number(value, "fps")?;
    }
    if let Some(value) = get(map, "max_particles") {
        domain.liquid.max_particles = count(value, "max_particles")?;
    }

    if let Some(value) = get(map, "emitters") {
        liquid = liquid_emitters(value)?;
    }
    if let Some(value) = get(map, "gas_emitters") {
        gas = gas_emitters(value)?;
    }
    if let Some(value) = get(map, "colliders") {
        colliders = colliders_from(value)?;
    }

    if let Some(value) = get(map, "output_object") {
        let Some(name) = value
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            return Err(validation(
                format!("'output_object' must be a non-empty object name, got {value}"),
                "Pass the Blender object that receives the GPU liquid surface, e.g. \"FluidGPU\".",
            ));
        };
        let output_object = name.to_string();
        return finish_plan(
            domain,
            liquid,
            gas,
            colliders,
            output_object,
            blend_file,
            map,
        );
    }
    let output_object = objects
        .first()
        .cloned()
        .unwrap_or_else(|| "FluidGPU".to_string());
    finish_plan(
        domain,
        liquid,
        gas,
        colliders,
        output_object,
        blend_file,
        map,
    )
}

/// Validate the domain and read the optional cache directories.
fn finish_plan(
    domain: DomainConfig,
    liquid: Vec<LiquidEmitter>,
    gas: Vec<GasEmitter>,
    colliders: Vec<Collider>,
    output_object: String,
    blend_file: &str,
    map: &Map<String, Value>,
) -> Result<GpuFluidPlan, CommandError> {
    let vdb_dir = directory(blend_file, map, "vdb_dir")?;
    let bfluid_dir = directory(blend_file, map, "bfluid_dir")?;
    if vdb_dir.is_some() && domain.mode == SolverMode::Liquid {
        return Err(validation(
            "'vdb_dir' needs mode \"gas\" or \"coupled\"",
            "Gas, smoke, fire and explosion frames are the OpenVDB sequence; liquid surfaces go to output_object and bfluid_dir.",
        ));
    }
    if bfluid_dir.is_some() && domain.mode == SolverMode::Gas {
        return Err(validation(
            "'bfluid_dir' needs mode \"liquid\" or \"coupled\"",
            "A gas-only solve has no liquid surface to cache; write the volume with vdb_dir.",
        ));
    }
    let include_velocity = match get(map, "include_velocity") {
        None => true,
        Some(Value::Bool(include)) => *include,
        Some(other) => {
            return Err(validation(
                format!("'include_velocity' must be a boolean, got {other}"),
                "Pass include_velocity: true (default) to write the velocity grid into each .vdb frame.",
            ));
        }
    };
    domain.validate().map_err(fluid_error)?;
    Ok(GpuFluidPlan {
        domain,
        liquid,
        gas,
        colliders,
        output_object,
        vdb_dir,
        bfluid_dir,
        include_velocity,
    })
}

/// Canonical shorthand scenes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scene {
    /// Sticky vertical wall splat + crown splash (arterial blood, liquid).
    BloodWallSplat,
    /// Sparse fireball explosion + smoke around a deflector sphere (gas).
    Fireball,
    /// Compact vertical wall adhesion probe (thick blood, liquid).
    AdhesionProbe,
}

impl Scene {
    fn parse(raw: &str) -> Option<Self> {
        Some(match normalize_key(raw).as_str() {
            "bloodwallsplat" | "blood" => Self::BloodWallSplat,
            "fireball" | "explosion" => Self::Fireball,
            "adhesionprobe" | "adhesion" => Self::AdhesionProbe,
            _ => return None,
        })
    }

    fn is_gas(self) -> bool {
        self == Self::Fireball
    }

    /// True when `mode` can run this scene: a liquid scene runs liquid or
    /// coupled, a gas scene runs gas or coupled.
    fn supports(self, mode: SolverMode) -> bool {
        if self.is_gas() {
            mode != SolverMode::Liquid
        } else {
            mode != SolverMode::Gas
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::BloodWallSplat => "blood_wall_splat",
            Self::Fireball => "fireball",
            Self::AdhesionProbe => "adhesion_probe",
        }
    }
}

// ---------------------------------------------------------------------------
// Emitters and colliders
// ---------------------------------------------------------------------------

/// Liquid emitters from `gpu_fluid.emitters` (defaults fill every omitted key).
fn liquid_emitters(value: &Value) -> Result<Vec<LiquidEmitter>, CommandError> {
    let items = as_array(value, "emitters")?;
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let defaults = json!({
            "id": format!("liquid_emitter_{}", index + 1),
            "initial_velocity": [0.0, 0.0, 0.0],
            "continuous": false,
            "particles_per_cell": 2,
            "start_frame": 0,
            "end_frame": null,
            "jitter": 0.25,
            "enabled": true,
        });
        let filled = with_defaults(defaults, item);
        let tagged = tagged_shape(&filled, &LIQUID_SHAPES, "emitters", index)?;
        out.push(from_json(tagged, "emitters", index)?);
    }
    Ok(out)
}

/// Gas emitters from `gpu_fluid.gas_emitters` (defaults fill every omitted key).
fn gas_emitters(value: &Value) -> Result<Vec<GasEmitter>, CommandError> {
    let items = as_array(value, "gas_emitters")?;
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let defaults = json!({
            "id": format!("gas_emitter_{}", index + 1),
            "density": 1.0,
            "temperature_k": 1800.0,
            "fuel": 1.0,
            "speed": 2.0,
            "emission_rate": 1.0,
            "start_frame": 0,
            "end_frame": null,
            "enabled": true,
        });
        let filled = with_defaults(defaults, item);
        let tagged = tagged_shape(&filled, &GAS_SHAPES, "gas_emitters", index)?;
        out.push(from_json(tagged, "gas_emitters", index)?);
    }
    Ok(out)
}

/// Colliders from `gpu_fluid.colliders` (defaults fill every omitted key).
fn colliders_from(value: &Value) -> Result<Vec<Collider>, CommandError> {
    let items = as_array(value, "colliders")?;
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let defaults = json!({
            "id": format!("collider_{}", index + 1),
            "linear_velocity": [0.0, 0.0, 0.0],
            "angular_velocity": [0.0, 0.0, 0.0],
            "sticky": false,
            "friction_override": null,
            "adhesion_override": null,
            "enabled": true,
        });
        let filled = with_defaults(defaults, item);
        let tagged = tagged_shape(&filled, &COLLIDER_SHAPES, "colliders", index)?;
        out.push(from_json(tagged, "colliders", index)?);
    }
    Ok(out)
}

/// Overlay `given` onto `defaults` (both must be objects to merge).
fn with_defaults(defaults: Value, given: &Value) -> Value {
    let (Value::Object(mut out), Value::Object(given)) = (defaults, given) else {
        return given.clone();
    };
    for (key, item) in given {
        let merged = match out.get(key) {
            Some(existing) if existing.is_object() && item.is_object() => {
                with_defaults(existing.clone(), item)
            }
            _ => item.clone(),
        };
        out.insert(key.clone(), merged);
    }
    Value::Object(out)
}

/// Rewrite a friendly `{"shape": {"type": "sphere", ...}}` into the crate's
/// externally tagged `{"shape": {"Sphere": {...}}}` form, leaving an already
/// tagged shape alone.
fn tagged_shape(
    value: &Value,
    variants: &[&str],
    key: &str,
    index: usize,
) -> Result<Value, CommandError> {
    let Some(object) = value.as_object() else {
        return Err(validation(
            format!("{key}[{index}] must be an object, got {value}"),
            "Each entry is an object with a shape, e.g. {\"shape\": {\"type\": \"sphere\", \"center\": [0, 0, 1], \"radius\": 0.25}}.",
        ));
    };
    let Some(shape) = object.get("shape").and_then(Value::as_object) else {
        // Missing or malformed shapes are reported by the typed deserialiser.
        return Ok(value.clone());
    };
    let friendly = shape
        .get("type")
        .or_else(|| shape.get("kind"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let (tag, friendly) = match friendly {
        Some(tag) => (tag, true),
        None if shape.len() == 1 => match shape.keys().next() {
            Some(tag) => (tag.clone(), false),
            None => return Ok(value.clone()),
        },
        None => return Ok(value.clone()),
    };
    let Some(variant) = canonical_variant(&tag, variants) else {
        return Err(validation(
            format!("{key}[{index}]: unknown shape '{tag}'"),
            format!("Use one of {variants:?} (e.g. \"type\": \"sphere\")."),
        ));
    };
    let fields = if friendly {
        let mut fields = shape.clone();
        fields.remove("type");
        fields.remove("kind");
        fields
    } else {
        // Already externally tagged: the variant's value holds the fields.
        match shape.get(&tag) {
            Some(Value::Object(fields)) => fields.clone(),
            Some(_) | None => return Ok(value.clone()),
        }
    };
    let mut shape = Map::new();
    shape.insert(variant.to_string(), Value::Object(fields));
    let mut out = object.clone();
    out.insert("shape".to_string(), Value::Object(shape));
    Ok(Value::Object(out))
}

/// The shape variant named by `tag`, matched case-, `-`- and `_`-insensitively.
fn canonical_variant<'a>(tag: &str, variants: &[&'a str]) -> Option<&'a str> {
    let key = normalize_key(tag);
    variants
        .iter()
        .copied()
        .find(|variant| normalize_key(variant) == key)
}

/// Lowercase ASCII alphanumerics only, so `crown_ring`, `Crown Ring` and
/// `crownRing` all name the same thing.
fn normalize_key(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn from_json<T: DeserializeOwned>(
    value: Value,
    key: &str,
    index: usize,
) -> Result<T, CommandError> {
    serde_json::from_value(value).map_err(|error| {
        validation(
            format!("{key}[{index}]: {error}"),
            format!("{key}[{index}] takes the ba-fluid-gpu emitter/collider fields, e.g. {{\"shape\": {{\"type\": \"sphere\", \"center\": [0, 0, 1], \"radius\": 0.25}}}}."),
        )
    })
}

// ---------------------------------------------------------------------------
// Presets and modes
// ---------------------------------------------------------------------------

fn parse_mode(raw: &str) -> Result<SolverMode, CommandError> {
    Ok(match normalize_key(raw).as_str() {
        "liquid" => SolverMode::Liquid,
        "gas" => SolverMode::Gas,
        "coupled" => SolverMode::Coupled,
        _ => {
            return Err(validation(
                format!("Unknown fluid mode '{raw}'"),
                "Use mode: \"liquid\", \"gas\" or \"coupled\".",
            ));
        }
    })
}

fn liquid_preset(name: &str) -> Option<LiquidPreset> {
    Some(match normalize_key(name).as_str() {
        "arterialblood" | "blood" => LiquidPreset::ArterialBlood,
        "thickblood" => LiquidPreset::ThickBlood,
        "water" => LiquidPreset::Water,
        "ooze" => LiquidPreset::Ooze,
        "honey" => LiquidPreset::Honey,
        _ => return None,
    })
}

fn gas_preset(name: &str) -> Option<GasPreset> {
    Some(match normalize_key(name).as_str() {
        "fire" => GasPreset::Fire,
        "smoke" => GasPreset::Smoke,
        "explosion" => GasPreset::Explosion,
        "steam" => GasPreset::Steam,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Parameter readers
// ---------------------------------------------------------------------------

/// A present, non-null value of `key`.
fn get<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|value| !value.is_null())
}

fn as_array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], CommandError> {
    value.as_array().map(Vec::as_slice).ok_or_else(|| {
        validation(
            format!("'{key}' must be an array, got {value}"),
            format!("Pass {key}: [ ... ] or omit it."),
        )
    })
}

fn object_names(value: &Value) -> Result<Vec<String>, CommandError> {
    let items = as_array(value, "objects")?;
    let mut names = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(validation(
                format!("'objects' must contain only strings, got {item}"),
                "Object names are exact Blender object names, e.g. \"FluidGPU\".",
            ));
        };
        if name.trim().is_empty() {
            return Err(validation(
                "'objects' contains an empty object name",
                "Use exact non-empty object names, or omit objects.",
            ));
        }
        names.push(name.to_string());
    }
    Ok(names)
}

fn integer(value: &Value, key: &str) -> Result<i64, CommandError> {
    value.as_i64().ok_or_else(|| {
        validation(
            format!("'{key}' must be an integer, got {value}"),
            "Frames are whole numbers, e.g. frame_start: 1.",
        )
    })
}

fn number(value: &Value, key: &str) -> Result<f32, CommandError> {
    let parsed = value.as_f64().ok_or_else(|| {
        validation(
            format!("'{key}' must be a number, got {value}"),
            format!("{key} is a scalar, e.g. {key}: 24."),
        )
    })?;
    let parsed = parsed as f32;
    if !parsed.is_finite() {
        return Err(validation(
            format!("'{key}' must be finite, got {value}"),
            format!("{key} is a finite scalar, e.g. {key}: 24."),
        ));
    }
    Ok(parsed)
}

fn count(value: &Value, key: &str) -> Result<u32, CommandError> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| {
            validation(
                format!("'{key}' must be a non-negative integer, got {value}"),
                format!("{key} is a whole particle/iteration count, e.g. {key}: 500000."),
            )
        })
}

fn vec3(value: &Value, key: &str) -> Result<[f32; 3], CommandError> {
    let items = as_array(value, key)?;
    if items.len() != 3 {
        return Err(validation(
            format!("'{key}' must hold exactly 3 numbers, got {}", items.len()),
            format!("Pass {key}: [x, y, z], e.g. [0.0, 0.0, -9.81]."),
        ));
    }
    let mut out = [0.0f32; 3];
    for (axis, item) in items.iter().enumerate() {
        out[axis] = number(item, key)?;
    }
    Ok(out)
}

fn resolution(value: &Value) -> Result<[u32; 3], CommandError> {
    let items = as_array(value, "resolution")?;
    if items.len() != 3 {
        return Err(validation(
            format!(
                "'resolution' must hold exactly 3 integers, got {}",
                items.len()
            ),
            "Pass resolution: [nx, ny, nz], e.g. [64, 64, 64].",
        ));
    }
    let mut out = [0u32; 3];
    for (axis, item) in items.iter().enumerate() {
        let dimension = count(item, "resolution")?;
        if !(MIN_GRID_RES..=MAX_GRID_RES).contains(&dimension) {
            return Err(validation(
                format!(
                    "resolution[{axis}]={dimension} must be in {MIN_GRID_RES}..={MAX_GRID_RES}"
                ),
                "Each axis is a multiple of 8 between 8 and 512, e.g. [64, 64, 64].",
            ));
        }
        out[axis] = dimension;
    }
    Ok(out)
}

fn directory(
    blend_file: &str,
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<PathBuf>, CommandError> {
    let Some(value) = get(map, key) else {
        return Ok(None);
    };
    let Some(raw) = value.as_str() else {
        return Err(validation(
            format!("'{key}' must be a directory path, got {value}"),
            format!("Pass {key}: \"//fluid_frames\" or an absolute path, or omit it."),
        ));
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let expanded = crate::expand_path(raw, blend_file)?;
    Ok(Some(PathBuf::from(expanded)))
}

fn create_dir(label: &str, dir: &Path) -> Result<(), CommandError> {
    std::fs::create_dir_all(dir).map_err(|error| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("cannot create {label} '{}': {error}", dir.display()),
        )
        .with_hint("Pass a directory this machine can write to, or omit the directory to skip writing frames.")
    })
}

// ---------------------------------------------------------------------------
// Errors and numbers
// ---------------------------------------------------------------------------

fn validation(message: impl Into<String>, hint: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(hint)
}

fn round_ms(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

/// Map a solver failure onto the protocol's error codes, keeping the reason.
fn fluid_error(error: FluidError) -> CommandError {
    let kind = fluid_error_kind(&error);
    let (code, hint) = match &error {
        FluidError::InvalidConfig(_) | FluidError::InvalidGeometry(_) => {
            (ErrorCode::ValidationError, None)
        }
        FluidError::InvalidState(_) => (ErrorCode::InvalidState, None),
        FluidError::Cancelled => (
            ErrorCode::JobCancelled,
            Some("The bake was cancelled; run it again to finish the frame range."),
        ),
        FluidError::MemoryBudgetExceeded { .. } => (
            ErrorCode::ValidationError,
            Some("Lower resolution or max_particles, or raise the domain's memory budget."),
        ),
        FluidError::GpuUnavailable(_) => (
            ErrorCode::InvalidState,
            Some(
                "Run it on a machine with a working Vulkan, Metal or DX12 adapter, or use solver: \"MANTAFLOW\".",
            ),
        ),
        FluidError::GpuExecution(_) => (ErrorCode::InternalError, None),
        FluidError::BufferOverflow { .. } => (
            ErrorCode::InternalError,
            Some("Lower resolution or max_particles so the GPU buffers fit the adapter."),
        ),
        FluidError::Io(_) => (ErrorCode::InternalError, None),
    };
    let mut error = CommandError::new(code, error.to_string())
        .with_details(json!({"source": "ba-fluid-gpu", "kind": kind}));
    if let Some(hint) = hint {
        error = error.with_hint(hint);
    }
    error
}

fn fluid_error_kind(error: &FluidError) -> &'static str {
    match error {
        FluidError::InvalidConfig(_) => "invalid_config",
        FluidError::InvalidState(_) => "invalid_state",
        FluidError::MemoryBudgetExceeded { .. } => "memory_budget_exceeded",
        FluidError::GpuUnavailable(_) => "gpu_unavailable",
        FluidError::GpuExecution(_) => "gpu_execution",
        FluidError::BufferOverflow { .. } => "buffer_overflow",
        FluidError::InvalidGeometry(_) => "invalid_geometry",
        FluidError::Cancelled => "cancelled",
        FluidError::Io(_) => "io",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ba_fluid_gpu::collider::ColliderShape;
    use ba_fluid_gpu::emitter::{GasEmitterShape, LiquidEmitterShape};

    fn plan(params: Value) -> Result<GpuFluidPlan, CommandError> {
        gpu_fluid_plan("", &[], &params)
    }

    fn validation_error(params: Value) -> CommandError {
        let error = plan(params).err().expect("expected a validation error");
        assert_eq!(error.code, ErrorCode::ValidationError, "{error:?}");
        error
    }

    #[test]
    fn presets_and_shader_presets_are_pure_data() {
        assert!(!ba_fluid_gpu::gpu_context::is_gpu_initialized());
        let presets = presets_json();
        assert_eq!(presets["crate"], "ba-fluid-gpu");
        assert_eq!(presets["liquid_presets"].as_array().map(Vec::len), Some(6));
        assert_eq!(presets["gas_presets"].as_array().map(Vec::len), Some(5));
        assert_eq!(
            presets["adhesion_presets"].as_array().map(Vec::len),
            Some(5)
        );
        assert_eq!(
            presets["shaders"].as_array().map(Vec::len),
            Some(ba_fluid_gpu::shaders::SHADER_COUNT)
        );

        let blood = shader_preset_json("Arterial Blood").unwrap();
        assert_eq!(blood["kind"], "liquid");
        assert_eq!(blood["name"], "arterial_blood");
        assert_eq!(shader_preset_json("fire").unwrap()["kind"], "volume");
        assert_eq!(shader_preset_json("honey").unwrap()["name"], "honey");
        let error = shader_preset_json("lava").unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationError);
        assert!(error.message.contains("lava"));
        // Neither call above may have created a wgpu instance, adapter or device.
        assert!(!ba_fluid_gpu::gpu_context::is_gpu_initialized());
    }

    #[test]
    fn omitted_gpu_fluid_is_a_64_cube_arterial_blood_bake() {
        let plan = plan(Value::Null).unwrap();
        assert_eq!(plan.domain.mode, SolverMode::Liquid);
        assert_eq!(plan.domain.resolution, DEFAULT_RESOLUTION);
        assert_eq!(plan.domain.liquid.preset, LiquidPreset::ArterialBlood);
        assert_eq!(plan.domain.boundaries, BoundaryMask::all_closed());
        assert_eq!(plan.domain.fps, 24.0);
        assert_eq!(plan.output_object, "FluidGPU");
        assert!(plan.liquid.is_empty());
        assert!(plan.gas.is_empty());
        assert!(plan.colliders.is_empty());
        assert!(plan.vdb_dir.is_none());
        assert!(plan.bfluid_dir.is_none());
        assert!(plan.include_velocity);
    }

    #[test]
    fn preset_and_domain_overrides_reach_the_config() {
        let plan = plan(json!({
            "preset": "Thick Blood",
            "resolution": [32, 24, 16],
            "domain_min": [-2.0, -2.0, 0.0],
            "domain_max": [2.0, 2.0, 4.0],
            "gravity": [0.0, 0.0, -3.5],
            "fps": 48,
            "max_particles": 9000,
        }))
        .unwrap();
        assert_eq!(plan.domain.resolution, [32, 24, 16]);
        assert_eq!(plan.domain.domain_min, [-2.0, -2.0, 0.0]);
        assert_eq!(plan.domain.domain_max, [2.0, 2.0, 4.0]);
        assert_eq!(plan.domain.gravity, [0.0, 0.0, -3.5]);
        assert_eq!(plan.domain.fps, 48.0);
        assert_eq!(plan.domain.liquid.preset, LiquidPreset::ThickBlood);
        assert_eq!(plan.domain.liquid.max_particles, 9_000);
        assert!(plan.domain.liquid.viscosity > 0.3);
    }

    #[test]
    fn gas_mode_opens_the_top_and_parses_gas_emitters() {
        let plan = plan(json!({
            "mode": "Gas",
            "preset": "smoke",
            "gas_emitters": [{
                "shape": {"type": "sphere", "center": [0.0, 0.0, 1.0], "radius": 0.2},
                "temperature_k": 450.0,
            }],
        }))
        .unwrap();
        assert_eq!(plan.domain.mode, SolverMode::Gas);
        assert_eq!(plan.domain.gas.preset, GasPreset::Smoke);
        assert_eq!(plan.domain.boundaries, BoundaryMask::open_sides_and_top());
        assert_eq!(plan.gas.len(), 1);
        assert!(matches!(plan.gas[0].shape, GasEmitterShape::Sphere { .. }));
        assert_eq!(plan.gas[0].id, "gas_emitter_1");
        assert_eq!(plan.gas[0].temperature_k, 450.0);
        assert_eq!(plan.gas[0].emission_rate, 1.0);
        assert!(plan.gas[0].enabled);
    }

    #[test]
    fn liquid_emitters_accept_friendly_and_serialized_shapes() {
        let plan = plan(json!({
            "emitters": [
                {
                    "shape": {
                        "type": "wall_splat",
                        "origin": [0.0, 0.0, 1.0],
                        "target_normal": [1.0, 0.0, 0.0],
                        "radius": 0.2,
                        "speed": 3.0,
                        "spread_angle_rad": 0.2,
                    },
                },
                {
                    "shape": {"Sphere": {"center": [0.0, 0.0, 1.0], "radius": 0.25}},
                    "jitter": 0.5,
                },
            ],
        }))
        .unwrap();
        assert_eq!(plan.liquid.len(), 2);
        assert!(matches!(
            plan.liquid[0].shape,
            LiquidEmitterShape::WallSplat { .. }
        ));
        assert!(matches!(
            plan.liquid[1].shape,
            LiquidEmitterShape::Sphere { .. }
        ));
        assert_eq!(plan.liquid[0].id, "liquid_emitter_1");
        assert_eq!(plan.liquid[1].jitter, 0.5);
        assert!(!plan.liquid[1].continuous);
        assert_eq!(plan.liquid[1].particles_per_cell, 2);
    }

    #[test]
    fn colliders_accept_friendly_shapes_and_fill_defaults() {
        let plan = plan(json!({
            "colliders": [{
                "shape": {"type": "box", "center": [0.7, 0.0, 1.0], "half_extents": [0.15, 0.95, 1.0]},
                "sticky": true,
            }],
        }))
        .unwrap();
        assert_eq!(plan.colliders.len(), 1);
        assert!(matches!(plan.colliders[0].shape, ColliderShape::Box { .. }));
        assert!(plan.colliders[0].sticky);
        assert_eq!(plan.colliders[0].id, "collider_1");
        assert_eq!(plan.colliders[0].linear_velocity, [0.0, 0.0, 0.0]);
        assert!(plan.colliders[0].friction_override.is_none());
    }

    #[test]
    fn scenes_build_their_canonical_setup() {
        let blood = plan(json!({"scene": "blood_wall_splat"})).unwrap();
        assert_eq!(blood.domain.mode, SolverMode::Liquid);
        assert_eq!(blood.domain.resolution, SCENE_RESOLUTION);
        assert_eq!(blood.liquid.len(), 3);
        assert_eq!(blood.colliders.len(), 1);
        assert!(
            blood
                .liquid
                .iter()
                .any(|emitter| matches!(emitter.shape, LiquidEmitterShape::WallSplat { .. }))
        );

        let fireball = plan(json!({"scene": "fireball", "resolution": [48, 48, 48]})).unwrap();
        assert_eq!(fireball.domain.mode, SolverMode::Gas);
        assert_eq!(fireball.domain.gas.preset, GasPreset::Explosion);
        assert_eq!(fireball.domain.resolution, [48, 48, 48]);
        assert_eq!(fireball.gas.len(), 1);
        assert_eq!(fireball.colliders.len(), 1);

        let adhesion = plan(json!({"scene": "adhesion_probe", "preset": "ooze"})).unwrap();
        assert_eq!(adhesion.domain.liquid.preset, LiquidPreset::Ooze);
        assert_eq!(adhesion.domain.resolution, [48, 48, 48]);
        assert_eq!(adhesion.liquid.len(), 1);
    }

    #[test]
    fn output_object_defaults_to_the_first_requested_object() {
        let objects = ["Hero".to_string()];
        let default = gpu_fluid_plan("", &objects, &json!({})).unwrap();
        assert_eq!(default.output_object, "Hero");
        let chosen = gpu_fluid_plan("", &objects, &json!({"output_object": "Splash"})).unwrap();
        assert_eq!(chosen.output_object, "Splash");
        assert_eq!(
            gpu_fluid_plan("", &objects, &json!({"output_object": " "}))
                .err()
                .map(|error| error.code),
            Some(ErrorCode::ValidationError)
        );
    }

    #[test]
    fn blend_relative_cache_directories_are_expanded() {
        let plan = gpu_fluid_plan(
            "/tmp/hero.blend",
            &[],
            &json!({"mode": "gas", "vdb_dir": "//fluid_cache"}),
        )
        .unwrap();
        assert_eq!(plan.vdb_dir.as_deref(), Some(Path::new("/tmp/fluid_cache")));
        assert!(plan.bfluid_dir.is_none());
    }

    #[test]
    fn incompatible_modes_and_unknown_values_are_validation_errors() {
        for params in [
            json!({"mode": "plasma"}),
            json!({"mode": "gas", "preset": "arterial_blood"}),
            json!({"mode": "liquid", "preset": "fire"}),
            json!({"scene": "blood_wall_splat", "mode": "gas"}),
            json!({"scene": "fireball", "mode": "liquid"}),
            json!({"scene": "unknown"}),
            json!({"preset": "lava"}),
            json!({"resolution": [7, 64, 64]}),
            json!({"resolution": [64, 64]}),
            json!({"domain_max": [-1.0, 1.0, 2.0]}),
            json!({"gravity": [0.0, 0.0, "down"]}),
            json!({"emitters": [{"shape": {"type": "blob"}}]}),
            json!({"colliders": ["wall"]}),
            json!({"vdb_dir": "/tmp/vdb"}),
            json!({"mode": "gas", "bfluid_dir": "/tmp/cache"}),
            json!({"max_particles": 0}),
        ] {
            validation_error(params);
        }
    }

    #[test]
    fn frame_window_rejects_negative_and_inverted_ranges() {
        assert_eq!(frame_window(1, 24).unwrap(), (24, 1));
        assert_eq!(frame_window(0, 0).unwrap(), (1, 0));
        for (start, end) in [(-1, 4), (4, 3)] {
            let error = frame_window(start, end).unwrap_err();
            assert_eq!(error.code, ErrorCode::ValidationError);
        }
    }
}
