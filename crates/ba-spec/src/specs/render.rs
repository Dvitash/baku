//! Render command specs: configure, fast preview modes, stills, contact sheets and
//! frame sequences.
//!
//! Handler contract (RS-11): previews use `ba_render_frame`; contact sheets and
//! sequences use ONE `ba_render_anim` call per chunk (never one render per frame) and
//! tile/label pixels with pure-Rust `ba-imaging`. Temporary render overrides are always
//! restored. `eevee_fast` must only toggle `use_simplify`/`simplify_subdiv` and must
//! never touch `use_shadows` or `use_raytracing` (that forces a shader recompile).

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// Pixel luminance statistics computed by `ba-imaging`.
fn stats_schema() -> Value {
    json!({
        "type": "object",
        "description": "Pixel luminance statistics computed in pure Rust from the written image.",
        "properties": {
            "width": {"type": "integer"},
            "height": {"type": "integer"},
            "mean_luma": {"type": "number", "description": "Mean luminance in 0..1."},
            "min_luma": {"type": "number", "description": "Minimum luminance in 0..1."},
            "max_luma": {"type": "number", "description": "Maximum luminance in 0..1."},
            "std_luma": {"type": "number", "description": "Luminance standard deviation."},
            "clipped_pct": {"type": "number", "description": "Percentage of pixels at or above full white."},
            "is_blank": {
                "type": "boolean",
                "description": "True when the frame is essentially black or uniform (likely a failed render or bad framing)."
            }
        },
        "required": ["width", "height", "mean_luma", "min_luma", "max_luma", "std_luma", "clipped_pct", "is_blank"],
        "additionalProperties": false
    })
}

/// Result schema shared by render.preview and render.frame, plus the command's own `extra`
/// properties.
fn still_result_schema(has_preview_mode: bool, thumbnail: bool, extra: Value) -> Value {
    let mut props = serde_json::Map::new();
    props.insert(
        "path".into(),
        json!({"type": "string", "description": "Absolute path of the written image file."}),
    );
    props.insert("frame".into(), json!({"type": "integer"}));
    props.insert("width".into(), json!({"type": "integer", "description": "Actual pixel width after resolution percentage."}));
    props.insert("height".into(), json!({"type": "integer", "description": "Actual pixel height after resolution percentage."}));
    props.insert("bytes".into(), json!({"type": "integer"}));
    props.insert(
        "render_ms".into(),
        json!({"type": "number", "description": "Render plus encode time in milliseconds."}),
    );
    props.insert("first_render_in_session".into(), first_render_schema());
    props.insert(
        "elapsed_ms".into(),
        json!({"type": "number", "description": "Wall time of the whole call in milliseconds."}),
    );
    props.insert("stats".into(), stats_schema());
    props.insert("warnings".into(), render_warnings_schema());
    if has_preview_mode {
        props.insert(
            "preview_mode".into(),
            json!({"type": "string", "enum": ["workbench", "eevee_fast", "eevee_full"]}),
        );
    }
    if thumbnail {
        props.insert("inline_thumbnail".into(), inline_thumbnail_result());
    }
    if let Value::Object(extra) = extra {
        props.extend(extra);
    }
    json!({
        "type": "object",
        "properties": Value::Object(props),
        "required": ["path", "frame", "width", "height", "bytes", "render_ms", "stats"],
        "additionalProperties": false
    })
}

/// A shot of marker.shots plus which of its tile frames were reused or rendered.
fn shot_tile_schema() -> Value {
    let mut shot = crate::specs::marker::shot_schema();
    shot["properties"]["reused_frames"] = json!({"type": "array", "items": {"type": "integer"}, "description": "Tile frames taken from the session cache."});
    shot["properties"]["rendered_frames"] = json!({"type": "array", "items": {"type": "integer"}, "description": "Tile frames rendered by this call."});
    shot["required"] = json!([
        "name",
        "index",
        "marker_frame",
        "frame_start",
        "frame_end",
        "frame_count",
        "camera",
        "reused_frames",
        "rendered_frames"
    ]);
    shot
}

fn shot_cache_schema() -> Value {
    json!({
        "type": "object",
        "description": "With shots: what the tile cache did.",
        "properties": {
            "enabled": {"type": "boolean", "description": "False when this call neither read nor stored tiles."},
            "reason": {"type": ["string", "null"], "description": "Why the cache was off (cache=false, a scene with point caches/simulations/bakes/sequencer strips, or a digest error)."},
            "tiles_reused": {"type": "integer"},
            "tiles_rendered": {"type": "integer"},
            "digest_ms": {"type": "number", "description": "Time spent saving and digesting the scene for the cache keys."},
            "isolated_cameras": {"type": "array", "items": {"type": "string"}, "description": "Shot cameras digested on their own: editing one re-renders only its shots."},
            "entries": {"type": "integer", "description": "Tiles held by the session cache after this call."},
            "bytes": {"type": "integer", "description": "Bytes held by the session cache after this call (bounded at 256 MiB)."}
        },
        "required": ["enabled", "reason", "tiles_reused", "tiles_rendered", "digest_ms", "isolated_cameras", "entries", "bytes"],
        "additionalProperties": false
    })
}

fn render_warnings_schema() -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": "Warnings and errors Blender printed during the render (e.g. EEVEE 'Shadow buffer full', 'Too many lights'), plus notes about the request itself (e.g. stats not decoded for a file format, fewer pool workers than requested). No judgement of image content: read stats (render.sequence: each frames row) for that. GPU allocation failures (e.g. 'Could not allocate shadow atlas. Most likely out of GPU memory.') instead fail the call with BLENDER_ERROR, details.gpu_out_of_memory=true, details.gpu_messages and the would-be result in details.result."})
}

fn first_render_schema() -> Value {
    json!({"type": "boolean", "description": "True when this was the first render with this engine in this daemon process, so its time includes one-off EEVEE shader compilation / Cycles kernel loading (served from the on-disk shader caches when they are warm). Later renders reuse compiled shaders, except for new or changed materials."})
}

/// Param describing the fast-preview strategy.
fn preview_mode_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["workbench", "eevee_fast", "eevee_full"],
        "default": "eevee_fast",
        "description": "Render strategy, fastest first. workbench: solid shading, no materials, lights or shadows, samples ignored; for framing and layout. eevee_fast (default): EEVEE with simplify on and simplify_subdiv=0, materials and lighting intact, no shader recompile. eevee_full: production fidelity, simplify off. All three need a GPU session; a GPU-free session renders Cycles on the CPU (render.frame engine CYCLES)."
    })
}

fn inline_thumbnail_schema() -> Value {
    json!({
        "type": "boolean",
        "default": false,
        "description": "Embed a base64 PNG thumbnail (longest side config.inline_thumbnail_max_dim) in the result's inline_thumbnail so MCP clients can show it inline without reading the file."
    })
}

/// The result's inline_thumbnail (render.preview, render.frame, render.contact_sheet).
fn inline_thumbnail_result() -> Value {
    json!({
        "type": ["object", "null"],
        "description": "The thumbnail when inline_thumbnail=true, else null.",
        "properties": {
            "mime": {"type": "string", "enum": ["image/png"]},
            "encoding": {"type": "string", "enum": ["base64"]},
            "max_dim": {"type": "integer", "description": "Longest-side cap that was applied."},
            "width": {"type": "integer"},
            "height": {"type": "integer"},
            "bytes": {"type": "integer", "description": "Size of the PNG before base64 encoding."},
            "base64": {"type": "string"}
        },
        "required": ["mime", "encoding", "max_dim", "width", "height", "bytes", "base64"],
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "render.configure".into(),
            category: "render".into(),
            summary: "Set the scene's persistent render settings: engine, resolution, samples, frame range, colour management and output format. Use the overrides on render.frame or render.preview for a single render; no params reads the current settings.".into(),
            description: "Updates the active scene's render settings in place; only supplied parameters change, so incremental calls are safe, and a call without params changes nothing and reports the current settings. engine selects BLENDER_EEVEE, BLENDER_WORKBENCH or CYCLES, and cycles_device selects the Cycles compute backend (AUTO, CPU, CUDA, OPTIX, HIP, METAL or ONEAPI) through the in-process C ABI. Switching the engine to CYCLES without cycles_device applies the configured default device (config cycles_device); later calls that do not pass cycles_device keep the current device. The compute backend is a Blender preference, not scene data: a .blend does not store it (it keeps only scene.cycles.device CPU/GPU), so this daemon chooses it. render.configure cycles_device sets it, and switching the engine to CYCLES through render.configure applies the config cycles_device default (AUTO). In a GPU session a Cycles render with no device chosen yet (e.g. a .blend that opened already on Cycles) applies that default first, so it never silently renders on the CPU; a device chosen earlier, CPU included, is kept. GPU denoising (denoising_use_gpu) runs on the chosen device. In a GPU-free session (gpu = false, the default) Cycles always runs on the CPU (AUTO resolves to CPU) and a GPU backend request fails with INVALID_STATE. samples sets both EEVEE taa_render_samples and Cycles samples so switching engines keeps the same budget. width/height are pixels and percentage is applied on top. Color management follows Blender 5.x AgX defaults: view_transform, look, exposure (stops) and gamma. The full resulting configuration is returned. Use render.preview to temporarily override quality without changing these settings.".into(),
            when_to_use: "Use to establish persistent scene render defaults before stills or sequences. Use render.preview for throwaway fast look-dev renders, and render.frame for a single still with per-call overrides.".into(),
            side_effects: "Mutates persistent scene.render and scene.view_settings/display_settings values and switches the active engine/device. Marks the scene dirty. Switching EEVEE shadow/raytracing settings may trigger a shader recompile; this command only changes what was explicitly requested.".into(),
            cost_hint: "Cheap; switching the Cycles device can take longer.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "engine": {
                        "type": "string",
                        "enum": ["BLENDER_EEVEE", "BLENDER_WORKBENCH", "CYCLES"],
                        "description": "Render engine to activate."
                    },
                    "cycles_device": {
                        "type": "string",
                        "enum": ["AUTO", "CPU", "CUDA", "OPTIX", "HIP", "METAL", "ONEAPI"],
                        "description": "Cycles compute backend (affects engine=CYCLES only). AUTO tries OPTIX, CUDA, HIP, METAL, ONEAPI, then CPU; the result reports the chosen backend. GPU backends need a GPU session; a GPU-free session answers INVALID_STATE (AUTO resolves to CPU there)."
                    },
                    "width": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Render width in pixels."},
                    "height": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Render height in pixels."},
                    "percentage": {"type": "integer", "minimum": 1, "maximum": 32767, "description": "Resolution percentage applied on top of width/height."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 16777216, "description": "Render samples for EEVEE (taa_render_samples) and Cycles."},
                    "fps": {"type": "integer", "minimum": 1, "maximum": 32767, "description": "Scene frames per second."},
                    "frame_start": {"type": "integer", "minimum": -1048574, "maximum": 1048574, "description": "Scene frame range start."},
                    "frame_end": {"type": "integer", "minimum": -1048574, "maximum": 1048574, "description": "Scene frame range end."},
                    "frame_step": {"type": "integer", "minimum": 1, "maximum": 1048574, "description": "Scene frame step."},
                    "file_format": {"type": "string", "enum": ["PNG", "JPEG", "OPEN_EXR"], "description": "Still-image output format."},
                    "color_mode": {"type": "string", "enum": ["BW", "RGB", "RGBA"], "description": "Output color channels."},
                    "film_transparent": {"type": "boolean", "description": "Render transparent film (alpha background)."},
                    "view_transform": {"type": "string", "enum": ["AgX", "Standard", "Filmic"], "description": "Color-management view transform."},
                    "look": {"type": "string", "description": "Color-management look, for example 'AgX - Medium High Contrast' or 'None'."},
                    "exposure": {"type": "number", "minimum": -20.0, "maximum": 20.0, "description": "Color-management exposure in stops."},
                    "gamma": {"type": "number", "minimum": 0.01, "maximum": 10.0, "description": "Color-management gamma."},
                    "use_shadows": {"type": "boolean", "description": "Enable EEVEE shadows (ignored by Cycles/Workbench). Changing it can trigger an EEVEE shader recompile."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "engine": {"type": "string"},
                    "resolution": {
                        "type": "array",
                        "items": {"type": "integer"},
                        "minItems": 3,
                        "maxItems": 3,
                        "description": "[width, height, percentage]."
                    },
                    "samples": {"type": "integer", "description": "Active-engine sample count (eevee_samples for EEVEE, cycles_samples for Cycles)."},
                    "eevee_samples": {"type": ["integer", "null"]},
                    "cycles_samples": {"type": ["integer", "null"]},
                    "fps": {"type": "integer"},
                    "fps_base": {"type": "number", "description": "FPS multiplier; normally 1.0."},
                    "frame_start": {"type": "integer"},
                    "frame_end": {"type": "integer"},
                    "frame_step": {"type": "integer"},
                    "file_format": {"type": "string"},
                    "color_mode": {"type": "string"},
                    "file_extension": {"type": "boolean", "description": "Whether the output path gets the format extension."},
                    "film_transparent": {"type": "boolean"},
                    "view_transform": {"type": "string"},
                    "look": {"type": "string"},
                    "exposure": {"type": "number"},
                    "gamma": {"type": "number"},
                    "use_shadows": {"type": "boolean"},
                    "use_raytracing": {"type": "boolean"},
                    "use_simplify": {"type": "boolean"},
                    "simplify_subdiv": {"type": "integer", "description": "Render subdivision level used when use_simplify is on."},
                    "warnings": {"type": "array", "items": {"type": "string"}, "description": "Non-fatal problems such as a Cycles device that could not be activated."},
                    "shader_recompile_risk": {"type": "boolean", "description": "True when this call changed an EEVEE switch that can trigger a shader recompile."},
                    "cycles": {"type": "object", "description": "Raw ba_cycles_set_device info, present only when this call configured a Cycles device."}
                },
                "required": ["engine", "resolution", "samples", "eevee_samples", "cycles_samples", "fps", "fps_base", "frame_start", "frame_end", "frame_step", "file_format", "color_mode", "file_extension", "film_transparent", "view_transform", "look", "exposure", "gamma", "use_shadows", "use_raytracing", "use_simplify", "simplify_subdiv", "warnings", "shader_recompile_risk"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "engine": "BLENDER_EEVEE",
                        "width": 1920,
                        "height": 1080,
                        "samples": 16,
                        "view_transform": "AgX",
                        "film_transparent": false
                    }),
                    note: "Production-quality EEVEE still with AgX color management".into()
                },
                CommandExample {
                    params: json!({
                        "engine": "CYCLES",
                        "cycles_device": "AUTO",
                        "width": 1280,
                        "height": 720,
                        "samples": 64,
                        "file_format": "OPEN_EXR",
                        "color_mode": "RGBA"
                    }),
                    note: "Cycles on the best available GPU backend, EXR output for compositing".into()
                },
                CommandExample {
                    params: json!({"width": 320, "height": 180, "percentage": 100, "samples": 4}),
                    note: "Fast draft resolution for agent observe loops".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "render.preview".into(),
            category: "render".into(),
            summary: "Render a small, fast still (workbench, eevee_fast or eevee_full) with pixel stats and an optional inline thumbnail. Use it for framing and look checks; render.frame for final quality.".into(),
            description: "Temporarily overrides the scene at the requested small resolution (default 320x180) and sample count (default 4), renders the requested frame (default: scene.frame_current), through the camera param's camera when given, to a PNG through the warm in-process session, then restores every original render setting. preview_mode picks the cost/fidelity point: workbench (fastest; solid shading, no materials/lights, ignores samples), eevee_fast (EEVEE with simplify on and subdivision disabled; materials and lighting intact; never toggles shadows/raytracing so no shader recompile), or eevee_full (production fidelity, simplify disabled). Returns the path, actual pixel size, render time, luminance statistics (check is_blank), and an optional base64 PNG thumbnail for inline MCP display. This is the primary observe-act-loop command: render, inspect stats, adjust, render again in the same warm session. In a GPU session the call queues for a machine-wide GPU slot itself (gpu_wait_ms), so call it directly rather than inside a GPU lock script or through python.exec.".into(),
            when_to_use: "Use for fast look-dev and framing checks during iteration. Use render.frame for one final-quality still with persistent scene settings; use render.contact_sheet for several frames of motion; use render.sequence for full animation output.".into(),
            side_effects: "Temporarily mutates render engine, resolution, samples, simplify and possibly film/format settings, then restores them and the previous frame in a finally block. Writes one PNG to disk (default: the session's RAM-backed scratch directory). Does not change persistent scene settings.".into(),
            cost_hint: "Cheapest render; workbench is fastest, eevee_full slowest.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "frame": {"type": "integer", "description": "Frame to render (defaults to scene.frame_current)."},
                    "camera": {"type": "string", "minLength": 1, "description": "Render through this camera object for this call only; scene.camera and camera-bound markers are restored afterwards."},
                    "preview_mode": preview_mode_schema(),
                    "width": {"type": "integer", "minimum": 4, "maximum": 65536, "default": 320, "description": "Preview width in pixels."},
                    "height": {"type": "integer", "minimum": 4, "maximum": 65536, "default": 180, "description": "Preview height in pixels."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 16777216, "default": 4, "description": "Render samples; ignored by workbench."},
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Output PNG file or directory. Defaults to an auto-named file in the session's RAM-backed scratch directory (/dev/shm on Linux, the temp dir elsewhere)."
                    },
                    "inline_thumbnail": inline_thumbnail_schema()
                },
                "additionalProperties": false
            }),
            result_schema: still_result_schema(
                true,
                true,
                json!({
                    "engine": {"type": "string", "description": "Render engine the preview mode used."},
                    "samples": {"type": "integer", "description": "Samples the preview rendered with."},
                    "simplify_subdiv": {"type": ["integer", "null"], "description": "Simplify subdivision level forced for this call, or null when the preview mode turned Simplify off or kept the scene's."},
                    "camera": {"type": ["string", "null"], "description": "The camera rendered through (null only when the scene has none)."},
                    "camera_source": {"type": ["string", "null"], "enum": ["override", "marker", "scene", null], "description": "Where camera came from: the camera param, the camera-bound timeline marker active at the frame, or scene.camera."},
                }),
            ),
            examples: vec![
                CommandExample {
                    params: json!({"width": 320, "height": 180, "samples": 4}),
                    note: "Default fast eevee_fast preview of the current frame".into()
                },
                CommandExample {
                    params: json!({"preview_mode": "workbench", "frame": 1, "width": 320, "height": 180}),
                    note: "Workbench layout check".into()
                },
                CommandExample {
                    params: json!({"frame": 12, "width": 160, "height": 90, "samples": 2, "path": "/tmp/preview.png", "inline_thumbnail": true}),
                    note: "Tiny preview of frame 12 with an inline thumbnail".into()
                }
            ],
            mutating: false,
            returns_image: true,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "render.frame".into(),
            category: "render".into(),
            summary: "Render one frame with the scene's render settings, or per-call overrides, to a file. Use render.preview for cheap checks while iterating.".into(),
            description: "Renders a single still using the current scene configuration, or with optional per-call overrides (width, height, percentage, samples, engine, camera, file_format, film_transparent) that apply only to this render and are restored afterwards, as is the previous current frame. Unlike render.preview it does not force a small size, a preview mode or scene simplify, so this is the final-quality still path. Returns the image path, actual dimensions, bytes, render time, luminance stats, and an optional base64 thumbnail.".into(),
            when_to_use: "Use for final-quality stills and hero frames. Use render.preview for cheap iteration, render.contact_sheet for several frames of motion, and render.sequence for animation output.".into(),
            side_effects: "Temporarily applies per-call overrides (camera included) and the requested frame, then restores them. Writes one image file to disk. Does not change persistent scene settings.".into(),
            cost_hint: "Full render: grows with resolution, samples and scene complexity.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "frame": {"type": "integer", "description": "Frame to render (defaults to scene.frame_current)."},
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Output image file or directory. Defaults to an auto-named file in the session's RAM-backed scratch directory (/dev/shm on Linux, the temp dir elsewhere)."
                    },
                    "width": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Optional width override in pixels."},
                    "height": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Optional height override in pixels."},
                    "percentage": {"type": "integer", "minimum": 1, "maximum": 32767, "description": "Optional resolution percentage override."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 16777216, "description": "Optional render-samples override."},
                    "engine": {"type": "string", "enum": ["BLENDER_EEVEE", "BLENDER_WORKBENCH", "CYCLES"], "description": "Optional engine override."},
                    "camera": {"type": "string", "minLength": 1, "description": "Render through this camera object for this call only; scene.camera and camera-bound markers are restored afterwards."},
                    "file_format": {"type": "string", "enum": ["PNG", "JPEG", "OPEN_EXR"], "description": "Optional output format override."},
                    "film_transparent": {"type": "boolean", "description": "Optional transparent-film override."},
                    "inline_thumbnail": inline_thumbnail_schema()
                },
                "additionalProperties": false
            }),
            result_schema: still_result_schema(
                false,
                true,
                json!({
                    "file_format": {"type": "string", "description": "File format written (file_format param, else the scene's)."},
                    "camera": {"type": ["string", "null"], "description": "The camera rendered through (null only when the scene has none)."},
                    "camera_source": {"type": ["string", "null"], "enum": ["override", "marker", "scene", null], "description": "Where camera came from: the camera param, the camera-bound timeline marker active at the frame, or scene.camera."},
                }),
            ),
            examples: vec![
                CommandExample {
                    params: json!({"frame": 1}),
                    note: "Render frame 1 with the scene's configured resolution and samples".into()
                },
                CommandExample {
                    params: json!({
                        "frame": 24,
                        "path": "/tmp/shots/hero_0024.png",
                        "width": 1920,
                        "height": 1080,
                        "samples": 64
                    }),
                    note: "Full-resolution still with a temporary quality override".into()
                }
            ],
            mutating: false,
            returns_image: true,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "render.contact_sheet".into(),
            category: "render".into(),
            summary: "Render sampled frames, or one tile per shot with shots:true, into one labelled grid image; with images it tiles existing frame files instead, without rendering. Use it to review motion or shots at a glance; render.sequence writes every frame.".into(),
            description: "Renders a list of frames (or an evenly sampled count across the scene frame range) as tiles, composites them into a cols x rows grid with dark borders, stamps a crisp 5x7 bitmap label on every tile (the frame number F001, F012, ... or a custom label from 'labels' / timeline marker names, drawn on a full-width dark strip and shrunk/clipped to the tile width), optionally adds a 'title' header strip, writes one PNG, and restores the scene render settings and current frame afterwards. Tiles are rendered with as few ba_render_anim calls as possible: each contiguous/stepped frame run builds the render dependency graph once instead of once per tile, and tiling plus labels are composed in pure Rust. preview_mode chooses how tiles render: scene (the default) uses the scene's own engine, samples, Simplify, colour management and compositor (when the scene enables compositing), exactly as render.frame renders the same frame at tile_width x tile_height, so Cycles scenes and looks built in shaders or the compositor show as they will render; workbench, eevee_fast and eevee_full are the fast preview strategies of render.preview. Use this instead of many render.preview calls when you need to see motion. For variant comparison grids put one variant per frame (camera switched by camera-bound timeline markers, properties keyed CONSTANT): every tile renders from the camera its frame's marker selects, and labels_from_markers names the tiles after those markers. shots=true makes one tile per shot instead (the shots of marker.shots: the middle frame, or per_shot frames at the centres of equal parts of the shot), labelled \"shot / camera\", rendered in eevee_fast unless preview_mode says otherwise, and cached per session: a later call re-renders only tiles whose inputs changed and reports which were reused. A tile's cache key is a digest of everything the saved scene holds (all datablocks byte for byte, so animation, drivers, materials, node values, world, render and colour settings, modifiers and packed data all count; the active camera, the markers and the current frame are left out because the key carries the tile's camera and frame), the size and modification time of external files (images, libraries, volumes, cache files, fonts, movie clips), the tile's camera and frame, and the render options (engine/preview_mode, samples, simplify, tile size, Cycles device). A shot camera that nothing else references (no children, constraint, driver, modifier or node pointing at it, not inside an instanced collection) is digested on its own together with camera data and actions only it uses, so editing it re-renders only its shots. Scenes with physics or particle point caches, geometry-node simulation or bake nodes or bakes, or sequencer strips are never cached (their frames depend on history or files the digest cannot see), nor are tiles when cache=false. Not covered: Python state outside the scene (frame-change handlers, add-on globals, scripted drivers reading external data). The cache holds up to 256 MiB of tiles per daemon, least recently used first out, and ends with the daemon. images tiles PNG/JPEG files already on disk (a directory, a file-name pattern, or a list such as render.sequence's frames rows) instead of rendering: nothing renders, no GPU slot is taken and it works in GPU-free sessions; each image is scaled to fit its tile, frames/count/frame_start/frame_end select among them by the frame number in the file name, labels/labels_from_markers apply as usual, and shots=true shows the image nearest each shot tile labelled \"shot / camera\".".into(),
            when_to_use: "Use to review animation timing, multiple angles, or a labelled grid of per-frame variants in one image. Use render.preview for a single still, render.frame for final stills, and render.sequence when you need every frame on disk or a video.".into(),
            side_effects: "Temporarily overrides resolution (and, in the preview modes, samples, engine and simplify), renders a contiguous stepped range through ba_render_anim (writing temporary per-frame tiles), and restores settings and the current frame. Writes the final contact-sheet PNG plus temporary tile files. Does not change persistent scene settings.".into(),
            cost_hint: "One preview render per tile; grows with tile count, size and preview_mode.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "images": {
                        "anyOf": [
                            {"type": "string", "minLength": 1},
                            {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 512,
                                "items": {"anyOf": [
                                    {"type": "string", "minLength": 1},
                                    {"type": "object", "properties": {"path": {"type": "string", "minLength": 1}, "frame": {"type": "integer"}}, "required": ["path"], "additionalProperties": {}}
                                ]}
                            }
                        ],
                        "description": "Tile existing PNG/JPEG files instead of rendering (no GPU): a directory or pattern (dir/frame_*.png), ordered by the frame number in each file name, or a list of paths or {path, frame} rows (render.sequence frames rows as-is). Not combinable with preview_mode, samples, warmup or cache."
                    },
                    "frames": {
                        "type": "array",
                        "items": {"type": "integer"},
                        "minItems": 1,
                        "maxItems": 256,
                        "description": "Explicit frame numbers to render, in grid order. Ignored when count is supplied."
                    },
                    "count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 256,
                        "description": "Number of evenly sampled frames across frame_start..frame_end."
                    },
                    "frame_start": {"type": "integer", "description": "Sampling range start, or the range shots are resolved over (defaults to scene.frame_start)."},
                    "frame_end": {"type": "integer", "description": "Sampling range end, or the range shots are resolved over (defaults to scene.frame_end)."},
                    "shots": {"type": "boolean", "default": false, "description": "One tile per shot of marker.shots (or per_shot tiles), labelled \"shot / camera\", reusing cached tiles whose inputs did not change. Not combinable with frames, count or labels_from_markers."},
                    "per_shot": {"type": "integer", "minimum": 1, "maximum": 64, "default": 1, "description": "With shots: frames per shot, at the centres of equal parts of the shot (1 = the middle frame); one row per shot when > 1."},
                    "cache": {"type": "boolean", "default": true, "description": "With shots: reuse and store tiles in the session's tile cache. false renders every tile and stores none."},
                    "cols": {"type": "integer", "minimum": 1, "maximum": 32, "description": "Grid columns; defaults to ceil(sqrt(frame_count)), or per_shot with shots and per_shot > 1."},
                    "tile_width": {"type": "integer", "minimum": 16, "maximum": 2048, "default": 320, "description": "Per-frame tile width in pixels."},
                    "tile_height": {"type": "integer", "minimum": 16, "maximum": 2048, "default": 180, "description": "Per-frame tile height in pixels; with images a missing side follows the first image's aspect ratio."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 256, "description": "Render samples per tile; ignored by workbench. Default: the scene's own samples in preview_mode scene, 4 in the preview modes."},
                    "preview_mode": {
                        "type": "string",
                        "enum": ["scene", "workbench", "eevee_fast", "eevee_full"],
                        "default": "scene",
                        "description": "scene = the scene's engine and render settings, compositor included (matches render.frame of the frame at the tile size). workbench / eevee_fast / eevee_full = the fast preview strategies described in render.preview. Defaults to eevee_fast when shots is true."
                    },
                    "border": {"type": "integer", "minimum": 0, "maximum": 32, "default": 2, "description": "Dark gutter/border thickness in pixels."},
                    "label_scale": {"type": "integer", "minimum": 0, "maximum": 16, "description": "Pixel-font scale; 0 auto-sizes from tile dimensions. Custom labels shrink (down to half) and then clip with '..' to fit the tile width."},
                    "labels": {
                        "type": "array",
                        "items": {"type": "string", "maxLength": 200},
                        "minItems": 1,
                        "maxItems": 512,
                        "description": "One label per rendered frame, in the order of 'frames' (or the frames sampled by 'count'), drawn instead of the frame number; an empty string keeps the number. A length mismatch is a VALIDATION_ERROR. The pixel font covers A-Z, a-z, 0-9 and common punctuation."
                    },
                    "label_position": {"type": "string", "enum": ["over", "above", "none"], "default": "over", "description": "Where tile labels go: \"over\" on a dark strip over the top of each tile, \"above\" in a band above each tile so the render stays fully visible, \"none\" not drawn ('labels' is still reported)."},
                    "labels_from_markers": {"type": "boolean", "default": false, "description": "When true and 'labels' is not given, label each tile with the name of the timeline marker at or before its frame (frame number before the first marker or for unnamed markers). Not combinable with shots=true, whose tiles are labelled \"shot / camera\"."},
                    "title": {"type": "string", "maxLength": 200, "description": "Optional title drawn centred in a dark header strip across the top of the sheet (adds 11 x label_scale pixels of height)."},
                    "warmup": {"type": "boolean", "default": false, "description": "Render the first frame once as a throwaway before the tiles, so shader compilation on a cold daemon is reported in warmup_render_ms instead of inflating frame_times_ms / frame_ms."},
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Output PNG path (defaults to a temp path in the session shm dir)."
                    },
                    "inline_thumbnail": inline_thumbnail_schema()
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "width": {"type": "integer"},
                    "height": {"type": "integer"},
                    "cols": {"type": "integer"},
                    "rows": {"type": "integer"},
                    "frames": {"type": "array", "items": {"type": "integer"}},
                    "images": {"type": "array", "items": {"type": "string"}, "description": "With images: the file of each tile, in grid order."},
                    "labels": {"type": "array", "items": {"type": "string"}, "description": "Label drawn on each tile, in grid order (custom text or the F001-style frame label)."},
                    "title": {"type": ["string", "null"], "description": "Header title, or null."},
                    "label_position": {"type": "string", "enum": ["over", "above", "none"], "description": "Resolved label placement."},
                    "preview_mode": {"type": "string", "enum": ["scene", "workbench", "eevee_fast", "eevee_full"]},
                    "engine": {"type": "string", "description": "Render engine the tiles used."},
                    "tile_width": {"type": "integer", "description": "Tile width in pixels."},
                    "tile_height": {"type": "integer", "description": "Tile height in pixels."},
                    "label_scale": {"type": "integer", "description": "Pixel-font scale used (auto-sized when label_scale was 0)."},
                    "render_mode": {"type": "string", "enum": ["anim", "anim_per_frame"], "description": "Shape of the frame list: anim when it fits one stepped range (gcd of the gaps, at most 4x the requested frames), anim_per_frame otherwise. Either way the tiles are rendered by one call over exactly the requested frames."},
                    "anim_frames_rendered": {"type": "integer", "description": "Frames Blender reported rendering for the tiles (excluding the warm-up frame); with shots only the tiles not taken from the cache."},
                    "planned_frames": {"type": "integer", "description": "Frames in that stepped range (anim) or in the requested list (anim_per_frame)."},
                    "requested_frames": {"type": "number", "description": "Number of frames requested."},
                    "compose_ms": {"type": "number", "description": "Time spent tiling, labelling and encoding the sheet in milliseconds."},
                    "stats": stats_schema(),
                    "frame_ms": {"type": "number", "description": "Average per-frame render time in milliseconds."},
                    "frame_times_ms": {"type": "array", "items": {"type": "number"}, "description": "Per-frame wall times in milliseconds, in grid order, from each tile's file write (the first also holds render setup and shader compilation; see first_frame_ms / warmup_ms). Falls back to the average when Blender reports a different frame count. With shots: only the tiles rendered by this call."},
                    "first_frame_ms": {"type": ["number", "null"], "description": "Wall time of the first tile, measured from the render call start to its file write: includes render setup (depsgraph sync) and any shader compilation."},
                    "steady_frame_ms": {"type": ["number", "null"], "description": "Mean wall time of the tiles after the first; null with a single tile."},
                    "warmup_ms": {"type": ["number", "null"], "description": "first_frame_ms - steady_frame_ms (>= 0): the one-off warm-up the first tile paid, mostly shader compilation on a cold daemon. An estimate, not a direct compile-time measurement."},
                    "warmup_render_ms": {"type": ["number", "null"], "description": "Wall time of the throwaway warm-up frame when warmup=true, else null."},
                    "first_render_in_session": {"type": "boolean", "description": "True when this was the first render with this engine in this daemon process (and warmup was off), so the first tile includes one-off shader compilation."},
                    "elapsed_ms": {"type": "number", "description": "Wall time of the whole call in milliseconds."},
                    "bytes": {"type": "integer"},
                    "inline_thumbnail": inline_thumbnail_result(),
                    "shots": {
                        "type": "array",
                        "description": "With shots: each shot (as marker.shots reports it) with the frames of its tiles taken from the cache and rendered by this call.",
                        "items": shot_tile_schema()
                    },
                    "cache": shot_cache_schema(),
                    "warnings": render_warnings_schema()
                },
                "required": ["path", "width", "height", "cols", "rows", "frames", "elapsed_ms", "bytes"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "frames": [1, 12, 24, 36],
                        "tile_width": 320,
                        "tile_height": 180,
                        "samples": 4,
                        "preview_mode": "workbench"
                    }),
                    note: "Fast 2x2 Workbench review sheet of four key frames".into()
                },
                CommandExample {
                    params: json!({"count": 9, "frame_start": 1, "frame_end": 48, "cols": 3}),
                    note: "Nine frames sampled evenly across the scene range, rendered with the scene's own engine and settings".into()
                },
                CommandExample {
                    params: json!({"shots": true, "tile_width": 320, "tile_height": 180}),
                    note: "One eevee_fast tile per camera-marker shot; repeat calls re-render only the shots that changed".into()
                },
                CommandExample {
                    params: json!({
                        "frames": [1, 2, 3, 4],
                        "labels": ["18mm wide", "35mm f/2.8", "50mm h=0.9m", "85mm portrait"],
                        "title": "Lens sweep",
                        "tile_width": 480,
                        "tile_height": 270,
                        "preview_mode": "eevee_fast"
                    }),
                    note: "Labelled variant grid: one variant per frame (cameras switched by timeline markers) with a title header".into()
                },
                CommandExample {
                    params: json!({"frames": [1, 2, 3, 4], "labels_from_markers": true, "cols": 4}),
                    note: "Name each tile after the timeline marker at or before its frame".into()
                },
                CommandExample {
                    params: json!({"images": "/tmp/renders/frame_*.png", "count": 12, "labels_from_markers": true}),
                    note: "Twelve frames sampled from a rendered sequence on disk, without rendering".into()
                }
            ],
            mutating: false,
            returns_image: true,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "render.sequence".into(),
            category: "render".into(),
            summary: "Render a frame range to numbered PNG files, optionally split across warm workers and encoded to MP4. Use render.contact_sheet for a quick motion review.".into(),
            description: "Renders frame_start..frame_end (with frame_step) into out_dir as frame_####.png. Work is split into contiguous chunks; each chunk is rendered by ONE ba_render_anim call so the render dependency graph and shaders are reused across frames, and per-chunk timings are reported. workers=1 renders in this session daemon. workers>1 (default: the pool size from pool.scale, 1 without a pool) splits the frames into that many contiguous slices across this session's warm worker daemons: the pool grows to that size if needed (clamped by max_workers and, in GPU sessions, the VRAM guard; see pool_warnings), each worker opens a copy of the session's current state and renders its slice with the same parameters, and the frames are identical to a workers=1 render (same scene, same seeds). Progress is the sum of the workers' frames; job.cancel cancels every worker's slice. Each frames row (path plus image stats) is computed here over the merged sequence in frame order; fewer than two available workers falls back to rendering here, with a warning. As a background job it still occupies this session (workers or not): later scene commands in the session wait for it, so use another session for other scene work meanwhile and job.wait (not sleep or job.status polling) for the result. Like every render command it queues for a GPU slot itself (gpu_wait_ms): don't wrap it in a GPU lock script. Every expected frame file is verified to exist. Optional encode_mp4 assembles the frames with ffmpeg (H.264, yuv420p, scene fps unless fps is given). Render overrides are restored afterwards; the persistent scene settings are untouched. Returns the output directory, the frames (path and stats each), chunk timings, the engine, samples, resolution and device the frames rendered with, and optional video path.".into(),
            when_to_use: "Use for full animation output to disk or a review MP4. Use render.contact_sheet for quick motion review, render.frame for one final still, and render.preview for look-dev. Prefer workers>1 only when the scene has multiple parallel-safe chunks and the pool is warm.".into(),
            side_effects: "Writes one PNG per rendered frame into out_dir (and may overwrite existing frame_####.png files) and optionally an MP4. Temporarily overrides resolution/samples/engine and restores them. With workers>1, may start pool workers (see pool.scale) and saves a temporary copy of the scene for them (removed afterwards). Runs ffmpeg when encode_mp4 is set.".into(),
            cost_hint: "One full render per frame; consider background:true and job.wait.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "frame_start": {"type": "integer", "description": "First frame (defaults to scene.frame_start)."},
                    "frame_end": {"type": "integer", "description": "Last frame (defaults to scene.frame_end)."},
                    "frame_step": {"type": "integer", "minimum": 1, "maximum": 1048574, "description": "Frame step (default 1)."},
                    "out_dir": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Directory that receives frame_####.png files; it is created when missing."
                    },
                    "chunk_size": {"type": "integer", "minimum": 1, "maximum": 10000, "description": "Frames per chunk (default 10)."},
                    "workers": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Pool workers to split the frames across (default: the current pool size, or 1 without a pool; 1 renders in this session daemon)."},
                    "width": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Optional render width override in pixels."},
                    "height": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Optional render height override in pixels."},
                    "percentage": {"type": "integer", "minimum": 1, "maximum": 32767, "description": "Optional resolution percentage override."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 16777216, "description": "Optional render-samples override."},
                    "fps": {"type": "integer", "minimum": 1, "maximum": 32767, "description": "FPS used when encoding MP4 (defaults to scene.render.fps)."},
                    "encode_mp4": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional MP4 output path (relative paths resolve inside out_dir). Requires ffmpeg on PATH."
                    }
                },
                "required": ["out_dir"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "out_dir": {"type": "string"},
                    "frames_rendered": {"type": "integer"},
                    "frame_count": {"type": "integer", "minimum": 1, "description": "Frames the range selects."},
                    "chunk_size": {"type": "integer", "minimum": 1, "description": "Frames per ba_render_anim call (per worker when workers > 1)."},
                    "frames": {
                        "type": "array",
                        "description": "Every written frame in frame order: its file and plain image stats (see render.frame stats; the stats are absent when the file could not be read).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "frame": {"type": "integer"},
                                "path": {"type": "string"},
                                "mean_luma": {"type": "number"},
                                "clipped_pct": {"type": "number"},
                                "is_blank": {"type": "boolean"}
                            },
                            "required": ["frame", "path"],
                            "additionalProperties": false
                        }
                    },
                    "chunks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "frame_start": {"type": "integer"},
                                "frame_end": {"type": "integer"},
                                "elapsed_ms": {"type": "number", "description": "Wall time of the chunk in milliseconds."},
                                "frame_count": {"type": "integer"},
                                "first_frame_ms": {"type": ["number", "null"], "description": "First frame of the chunk including its render setup / shader compilation."},
                                "worker": {"type": "integer", "description": "Worker index that rendered the chunk, when workers>1."}
                            },
                            "required": ["frame_start", "frame_end", "elapsed_ms"],
                            "additionalProperties": false
                        }
                    },
                    "first_frame_ms": {"type": ["number", "null"], "description": "Wall time of the first frame, measured from the render call start to its file write: includes render setup (depsgraph sync) and any shader compilation."},
                    "steady_frame_ms": {"type": ["number", "null"], "description": "Mean wall time of the frames that were not first in their chunk; null when every chunk has one frame."},
                    "warmup_ms": {"type": ["number", "null"], "description": "first_frame_ms - steady_frame_ms (>= 0): the one-off warm-up the first frame paid, mostly shader compilation on a cold daemon. An estimate, not a direct compile-time measurement."},
                    "first_render_in_session": {"type": "boolean", "description": "True when this was the first render with this engine in this daemon process."},
                    "elapsed_ms": {"type": "number", "description": "Wall time of the whole call in milliseconds."},
                    "video_path": {"type": ["string", "null"]},
                    "workers": {"type": "integer", "minimum": 1, "description": "Daemons that rendered the frames (1 = this session daemon)."},
                    "engine": {"type": "string", "description": "Render engine the frames used."},
                    "samples": {"type": ["integer", "null"], "description": "Samples per frame (override, else the scene's); null for Workbench."},
                    "resolution": {"type": "array", "items": {"type": "integer"}, "minItems": 3, "maxItems": 3, "description": "[width, height, percentage] the frames rendered at (overrides, else the scene's)."},
                    "device": {"type": "string", "description": "Where the frames rendered: Cycles' compute backend (CPU, CUDA, OPTIX, ...), or GPU for EEVEE and Workbench."},
                    "pool_warnings": {
                        "type": "array",
                        "description": "Structured reasons fewer workers than requested rendered (MAX_WORKERS, VRAM_LIMIT, VRAM_UNKNOWN; see pool.scale); their messages are also in warnings.",
                        "items": {"type": "object", "required": ["code", "requested", "granted", "message"]}
                    },
                    "warnings": render_warnings_schema()
                },
                "required": ["out_dir", "frames_rendered", "frames", "chunks", "elapsed_ms", "video_path", "workers", "engine", "samples", "resolution", "device"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"frame_start": 1, "frame_end": 48, "out_dir": "/tmp/shot", "chunk_size": 8}),
                    note: "Warm-daemon chunked sequence render".into()
                },
                CommandExample {
                    params: json!({
                        "frame_start": 1,
                        "frame_end": 96,
                        "out_dir": "/tmp/shot",
                        "chunk_size": 12,
                        "workers": 4,
                        "encode_mp4": "/tmp/shot/sequence.mp4"
                    }),
                    note: "Parallel warm-worker chunks plus MP4 encode".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
