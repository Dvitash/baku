//! Exchange-format export ("asset.export"): geometry for another tool. .blend data comes in
//! through asset_library.rs (asset.load) and a .blend is written by session.save.
//!
//! Blender's glTF/FBX exporters are Python operators and its OBJ/STL/USD/Alembic ones are C
//! operators. All path/format validation and extension detection is pure Rust; the exporter
//! runs through ba_asset_io_json, with the generic selection/modifier/animation parameters
//! mapped to that exporter's own option names here (exporter_options).
//!
//! Parameter contract assumed for the RS-05 specs:
//!   asset.export: {path: string (required), format: enum(GLB|GLTF|...), objects: [string],
//!                  selected_only: bool, apply_modifiers: bool, export_animations: bool,
//!                  frame_start/frame_end: int}

use super::asset_gltf::{GltfFile, Staging};
use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The extensions asset.export writes; each sets its format.
const EXTENSIONS: &str = ".glb, .gltf, .usd, .usda, .usdc, .usdz, .abc, .obj, .stl, .fbx";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetFormat {
    Glb,
    Gltf,
    Usd,
    Usdz,
    Abc,
    Obj,
    Stl,
    Fbx,
}

impl AssetFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Glb => "glb",
            Self::Gltf => "gltf",
            Self::Usd => "usd",
            Self::Usdz => "usdz",
            Self::Abc => "abc",
            Self::Obj => "obj",
            Self::Stl => "stl",
            Self::Fbx => "fbx",
        }
    }

    /// The spec's format name (format's enum); USD covers .usdz too.
    fn spec_name(self) -> &'static str {
        match self {
            Self::Glb => "GLB",
            Self::Gltf => "GLTF",
            Self::Usd | Self::Usdz => "USD",
            Self::Abc => "ALEMBIC",
            Self::Obj => "OBJ",
            Self::Stl => "STL",
            Self::Fbx => "FBX",
        }
    }

    /// What the format writes, for an error.
    fn what(self) -> &'static str {
        match self {
            Self::Glb => "binary glTF",
            Self::Gltf => "separate files (.gltf + .bin)",
            Self::Usd | Self::Usdz => "USD",
            Self::Abc => "Alembic",
            Self::Obj => "OBJ",
            Self::Stl => "STL",
            Self::Fbx => "FBX",
        }
    }

    /// The path endings the format writes, for an error.
    fn extensions(self) -> &'static str {
        match self {
            Self::Glb => ".glb",
            Self::Gltf => ".gltf",
            Self::Usd | Self::Usdz => ".usd, .usda, .usdc or .usdz",
            Self::Abc => ".abc",
            Self::Obj => ".obj",
            Self::Stl => ".stl",
            Self::Fbx => ".fbx",
        }
    }

    fn from_spec_name(name: &str) -> Option<Self> {
        [
            Self::Glb,
            Self::Gltf,
            Self::Usd,
            Self::Abc,
            Self::Obj,
            Self::Stl,
            Self::Fbx,
        ]
        .into_iter()
        .find(|format| format.spec_name().eq_ignore_ascii_case(name.trim()))
    }

    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "glb" => Some(Self::Glb),
            "gltf" => Some(Self::Gltf),
            "usd" | "usda" | "usdc" => Some(Self::Usd),
            "usdz" => Some(Self::Usdz),
            "abc" => Some(Self::Abc),
            "obj" => Some(Self::Obj),
            "stl" => Some(Self::Stl),
            "fbx" => Some(Self::Fbx),
            _ => None,
        }
    }
}

struct ExportRequest {
    path: String,
    format: AssetFormat,
    objects: Vec<String>,
    selected_only: bool,
    apply_modifiers: bool,
    /// None keeps the exporter's own default.
    export_animations: Option<bool>,
    frame_range: Option<(i64, i64)>,
    gltf_format: &'static str,
}

/// The exporter's own option names for asset.export's generic parameters. Selection is
/// on for selected_only and for an objects list (the shim selects exactly those objects
/// for the export and restores the selection). `scene_range` is the scene's frame range,
/// used where an exporter takes explicit frames.
fn exporter_options(
    request: &ExportRequest,
    scene_range: (i64, i64),
    frame_current: i64,
) -> Result<Map<String, Value>, CommandError> {
    let format = request.format;
    let selection = request.selected_only || !request.objects.is_empty();
    let animate = request.export_animations;
    let (start, end) = request.frame_range.unwrap_or(scene_range);
    let mut options = Map::new();
    let mut set = |key: &str, value: Value| {
        options.insert(key.to_string(), value);
    };
    let no_animation = || {
        invalid(
            format!("{} files hold no animation", format.name()),
            "Omit export_animations and frame_start/frame_end, or export to glb/gltf, fbx, usd, abc or obj.",
        )
    };
    let modifiers_always_applied = || {
        invalid(
            format!(
                "The {} exporter always writes modifier results",
                format.name()
            ),
            "Omit apply_modifiers, or export to glb/gltf, fbx, obj or stl to keep modifiers unapplied.",
        )
    };
    match format {
        AssetFormat::Obj => {
            set("export_selected_objects", json!(selection));
            set("apply_modifiers", json!(request.apply_modifiers));
            if let Some(animate) = animate {
                set("export_animation", json!(animate));
            }
            if animate == Some(true) {
                set("start_frame", json!(start));
                set("end_frame", json!(end));
            }
        }
        AssetFormat::Stl => {
            if animate == Some(true) {
                return Err(no_animation());
            }
            set("export_selected_objects", json!(selection));
            set("apply_modifiers", json!(request.apply_modifiers));
        }
        AssetFormat::Usd | AssetFormat::Usdz => {
            if !request.apply_modifiers {
                return Err(modifiers_always_applied());
            }
            set("selected_objects_only", json!(selection));
            if let Some(animate) = animate {
                set("export_animation", json!(animate));
            }
        }
        AssetFormat::Abc => {
            if !request.apply_modifiers {
                return Err(modifiers_always_applied());
            }
            set("selected", json!(selection));
            match animate {
                Some(false) => {
                    set("start", json!(frame_current));
                    set("end", json!(frame_current));
                }
                Some(true) => {
                    set("start", json!(start));
                    set("end", json!(end));
                }
                None => {}
            }
        }
        AssetFormat::Glb | AssetFormat::Gltf => {
            set("use_selection", json!(selection));
            set("export_apply", json!(request.apply_modifiers));
            // The exporter's own default, named so a resized JPEG is encoded as it encoded it.
            set(
                "export_image_quality",
                json!(super::asset_gltf::GLTF_IMAGE_QUALITY),
            );
            if let Some(animate) = animate {
                set("export_animations", json!(animate));
            }
            if request.frame_range.is_some() {
                set("export_frame_range", json!(true));
            }
        }
        AssetFormat::Fbx => {
            set("use_selection", json!(selection));
            set("use_mesh_modifiers", json!(request.apply_modifiers));
            if let Some(animate) = animate {
                set("bake_anim", json!(animate));
            }
        }
    }
    Ok(options)
}

/// frame_start/frame_end as a range: each defaults to the scene's when only the other is
/// given. None when neither is.
fn frame_range_param(
    params: &Value,
    scene_range: impl Fn() -> (i64, i64),
) -> Result<Option<(i64, i64)>, CommandError> {
    let read = |key: &str| match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or_else(|| {
            invalid(
                format!("'{key}' must be an integer frame"),
                "Example: {\"frame_start\": 1, \"frame_end\": 48}.",
            )
        }),
    };
    let (start, end) = (read("frame_start")?, read("frame_end")?);
    if start.is_none() && end.is_none() {
        return Ok(None);
    }
    let (scene_start, scene_end) = scene_range();
    let range = (start.unwrap_or(scene_start), end.unwrap_or(scene_end));
    if range.0 > range.1 {
        return Err(invalid(
            format!("frame_start {} is after frame_end {}", range.0, range.1),
            "Pass frame_start <= frame_end.",
        ));
    }
    Ok(Some(range))
}

fn invalid(message: impl Into<String>, hint: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(hint)
}

fn opt_string(params: &Value, key: &str) -> Result<Option<String>, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| invalid(format!("'{}' must be a string", key), "Pass a JSON string.")),
    }
}

fn required_path(params: &Value) -> Result<(String, PathBuf), CommandError> {
    let Some(raw) = opt_string(params, "path")? else {
        return Err(invalid(
            "Missing required field 'path'",
            "Pass the absolute file path, e.g. {\"path\": \"/tmp/hero.glb\"}.",
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid(
            "'path' must not be empty",
            "Pass the absolute file path, e.g. {\"path\": \"/tmp/hero.glb\"}.",
        ));
    }
    // Already home-expanded by HandlerRegistry::dispatch.
    Ok((trimmed.to_string(), PathBuf::from(trimmed)))
}

fn bool_param(params: &Value, key: &str, default: bool) -> Result<bool, CommandError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| invalid(format!("'{}' must be a boolean", key), "Use true or false.")),
    }
}

fn string_list(params: &Value, keys: &[&str]) -> Result<Vec<String>, CommandError> {
    let mut key = None;
    let mut value = None;
    for candidate in keys {
        if let Some(found) = params.get(*candidate)
            && !found.is_null()
        {
            key = Some(*candidate);
            value = Some(found);
            break;
        }
    }
    let (Some(key), Some(value)) = (key, value) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid(
            format!("'{}' must be an array of object names", key),
            format!(
                "Pass '{}': [\"Hero\", \"Props\"] or omit it to use the whole scene.",
                key
            ),
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(invalid(
                format!("'{}' must contain only strings", key),
                "Object names must be exact Blender object names.",
            ));
        };
        if name.trim().is_empty() {
            return Err(invalid(
                format!("'{}' contains an empty name", key),
                "Use exact non-empty object names, or omit the filter.",
            ));
        }
        out.push(name.to_string());
    }
    Ok(out)
}

/// The format the path's extension sets. An explicit format must be that one: a .glb path with
/// format GLTF would otherwise write .gltf + .bin beside it.
fn resolve_format(params: &Value, path: &Path) -> Result<AssetFormat, CommandError> {
    let from_path = AssetFormat::from_path(path);
    let Some(requested) = opt_string(params, "format")? else {
        return from_path.ok_or_else(|| {
            invalid(
                format!(
                    "Cannot tell the export format from '{}': the path must end in one of {EXTENSIONS}",
                    path.display()
                ),
                "Use one of those extensions; the format follows from it.",
            )
        });
    };
    let requested = AssetFormat::from_spec_name(&requested).ok_or_else(|| {
        invalid(
            format!("Unsupported asset format '{requested}'"),
            "Omit format: the path's extension sets it.",
        )
    })?;
    match from_path {
        Some(format) if format.spec_name() == requested.spec_name() => Ok(format),
        Some(format) => {
            let ext = path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            Err(invalid(
                format!(
                    "path ends in .{ext}; use format: '{}' for {} or a {} path for {}",
                    format.spec_name(),
                    format.what(),
                    requested.extensions(),
                    requested.what()
                ),
                "Omit format: the path's extension sets it.",
            ))
        }
        None => Err(invalid(
            format!(
                "path '{}' does not end in {}, which format '{}' writes",
                path.display(),
                requested.extensions(),
                requested.spec_name()
            ),
            format!(
                "Use a {} path, or omit format and let the extension set it.",
                requested.extensions()
            ),
        )),
    }
}

fn scene_object_names(engine: &blender_sys::BlenderEngine) -> Vec<String> {
    engine
        .scene_inspect_json()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| {
            doc.get("objects").and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn ensure_export_parent(path: &Path) -> Result<(), CommandError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!(
                    "Could not create output directory '{}': {}",
                    parent.display(),
                    e
                ),
            )
            .with_hint(
                "Check that the destination is writable, or export to an existing directory.",
            )
        })?;
    }
    Ok(())
}

// Every operator-backed format exports in C through one `ba_asset_io_json("export", ...)`
// call; .blend export already uses the existing ba_file_save C primitive in handle_export.
fn export_asset_via_blender(
    engine: &BlenderEngine,
    request: &ExportRequest,
) -> Result<Value, CommandError> {
    let scene_range = (
        super::bake::scene_frame(engine, "scene.frame_start", 1),
        super::bake::scene_frame(engine, "scene.frame_end", 250),
    );
    let frame_current = super::bake::scene_frame(engine, "scene.frame_current", scene_range.0);
    let options = exporter_options(request, scene_range, frame_current)?;
    let payload = json!({
        "path": request.path,
        "format": request.format.name(),
        "objects": request.objects,
        "gltf_format": request.gltf_format,
        "options": options,
    });
    // Exporters without explicit frames (glTF, FBX, USD) export the scene range.
    let raw = match request.frame_range {
        Some((start, end)) => super::bake::with_scene_range(engine, start, end, || {
            engine.asset_io_json("export", &payload.to_string())
        })?,
        None => engine.asset_io_json("export", &payload.to_string()),
    }
    .map_err(map_shim_err)?;
    let mut val: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid ba_asset_io_json output: {e}"),
        )
    })?;
    let exported_list = if !request.objects.is_empty() {
        json!(request.objects)
    } else if request.selected_only {
        val.get("selected_objects")
            .cloned()
            .unwrap_or_else(|| json!([]))
    } else {
        json!(scene_object_names(engine))
    };
    if let Some(obj) = val.as_object_mut() {
        obj.remove("imported_objects");
        obj.remove("selected_objects");
        obj.insert("objects".to_string(), exported_list);
    }
    Ok(val)
}

/// max_texture_edge and budget, which only a glTF export takes.
struct WebPolicy {
    max_texture_edge: Option<u32>,
    budget: Option<Map<String, Value>>,
}

fn web_policy(params: &Value, gltf: bool) -> Result<WebPolicy, CommandError> {
    let max_texture_edge = match params.get("max_texture_edge") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|v| (1..=16384).contains(v))
                .ok_or_else(|| {
                    invalid(
                        "max_texture_edge must be an integer from 1 to 16384",
                        "Pass the longest texture side in pixels, e.g. 1024.",
                    )
                })? as u32,
        ),
    };
    let budget = match params.get("budget") {
        None | Some(Value::Null) => None,
        Some(Value::Object(limits)) => {
            for (key, value) in limits {
                if !super::asset_gltf::LIMITS.contains(&key.as_str()) {
                    return Err(invalid(
                        format!("Unknown budget limit '{key}'"),
                        format!("Limits: {}.", super::asset_gltf::LIMITS.join(", ")),
                    ));
                }
                if value.as_u64().is_none_or(|v| v < 1) {
                    return Err(invalid(
                        format!("budget.{key} must be a positive integer"),
                        "Pass the most the export may have, e.g. {\"triangles\": 100000}.",
                    ));
                }
            }
            Some(limits.clone())
        }
        Some(_) => {
            return Err(invalid(
                "budget must be an object of limits",
                "e.g. {\"triangles\": 100000, \"texture_bytes\": 67108864}.",
            ));
        }
    };
    if !gltf && (max_texture_edge.is_some() || budget.is_some()) {
        return Err(invalid(
            "max_texture_edge and budget need a glTF export",
            "Export to a .glb or .gltf path, or omit them.",
        ));
    }
    Ok(WebPolicy {
        max_texture_edge,
        budget,
    })
}

/// The staged glTF export capped, measured and held to its budget: its receipt and its file's
/// bytes.
fn finish_gltf(
    file: &Path,
    max_texture_edge: Option<u32>,
    budget: Option<&Map<String, Value>>,
) -> Result<(Value, u64), CommandError> {
    let failed = |e: String| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Could not read back the exported glTF: {e}"),
        )
        .with_hint("Nothing was written. Report the scene if it exports with another format.")
    };
    let mut written = GltfFile::read(file).map_err(failed)?;
    if let Some(edge) = max_texture_edge {
        written.cap_textures(edge).map_err(|e| {
            CommandError::new(ErrorCode::BlenderError, format!("max_texture_edge: {e}"))
                .with_hint("Nothing was written. Omit max_texture_edge for this file.")
        })?;
    }
    let receipt = written.measure().map_err(failed)?;
    if let Some(budget) = budget {
        let violations = receipt.violations(budget);
        if !violations.is_empty() {
            let summary: Vec<String> = violations
                .iter()
                .map(|v| {
                    format!(
                        "{} {} > {}",
                        v["limit"].as_str().unwrap_or(""),
                        v["actual"],
                        v["max"]
                    )
                })
                .collect();
            return Err(invalid(
                format!("Export over budget: {}", summary.join("; ")),
                "Nothing was written. Reduce what details.violations[].top lists, or raise the limits.",
            )
            .with_details(json!({"violations": violations, "gltf": receipt.value})));
        }
    }
    let bytes = std::fs::metadata(file)
        .map_err(|e| failed(e.to_string()))?
        .len();
    Ok((receipt.value, bytes))
}

/// asset.export - export the current scene or selected objects to a 3D asset.
pub fn handle_export(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let (path_text, path) = required_path(params)?;
    if path.is_dir() {
        return Err(invalid(
            format!("Asset export path is a directory: '{}'", path.display()),
            "Pass a file path including a supported extension, e.g. /tmp/hero.glb.",
        ));
    }
    let format = resolve_format(params, &path)?;
    let gltf = matches!(format, AssetFormat::Glb | AssetFormat::Gltf);
    let web = web_policy(params, gltf)?;
    let objects = string_list(params, &["objects"])?;
    let apply_modifiers = bool_param(params, "apply_modifiers", true)?;
    let selected_only = bool_param(params, "selected_only", false)?;
    let export_animations = match params.get("export_animations") {
        None | Some(Value::Null) => None,
        Some(_) => Some(bool_param(params, "export_animations", true)?),
    };
    let frame_range = frame_range_param(params, || {
        (
            super::bake::scene_frame(ctx.engine, "scene.frame_start", 1),
            super::bake::scene_frame(ctx.engine, "scene.frame_end", 250),
        )
    })?;
    if !objects.is_empty() && selected_only {
        return Err(invalid(
            "Pass either objects or selected_only, not both",
            "objects exports exactly the listed objects; selected_only exports the current selection.",
        ));
    }
    // A frame range asks for animation.
    if frame_range.is_some() && export_animations == Some(false) {
        return Err(invalid(
            "frame_start/frame_end need export_animations",
            "Omit export_animations (a frame range turns it on) or drop the frame range for a static export.",
        ));
    }
    let export_animations = export_animations.or(frame_range.map(|_| true));
    ensure_export_parent(&path)?;

    if !objects.is_empty() {
        let available = scene_object_names(ctx.engine);
        let missing: Vec<&String> = objects
            .iter()
            .filter(|name| !available.iter().any(|existing| existing == *name))
            .collect();
        if !missing.is_empty() {
            return Err(CommandError::new(
                ErrorCode::NotFound,
                format!(
                    "Objects not found: {}",
                    missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                ),
            )
            .with_hint("Use scene.inspect to list exact object names, or omit 'objects' to export the whole scene.")
            .with_details(json!({"missing": missing, "available_count": available.len()})));
        }
    }

    let gltf_format = match format {
        AssetFormat::Glb => "GLB",
        AssetFormat::Gltf => "GLTF_SEPARATE",
        _ => "",
    };
    // Every glTF export is written beside the destination first: measured, its textures capped
    // and its budget checked there, then published; nothing is left behind otherwise.
    let staging = match gltf {
        true => Some(Staging::new(&path).map_err(|e| {
            CommandError::new(ErrorCode::BlenderError, format!("Could not export: {e}"))
                .with_hint("Check that the destination's directory is writable.")
        })?),
        false => None,
    };
    let export_path = match &staging {
        Some(staging) => staging.file().to_string_lossy().into_owned(),
        None => path_text.clone(),
    };
    let request = ExportRequest {
        path: export_path,
        format,
        objects,
        selected_only,
        apply_modifiers,
        export_animations,
        frame_range,
        gltf_format,
    };
    let mut result = export_asset_via_blender(ctx.engine, &request)?;
    if let Some(staging) = staging {
        let (receipt, bytes) =
            finish_gltf(staging.file(), web.max_texture_edge, web.budget.as_ref())?;
        staging.publish(&path).map_err(|e| {
            CommandError::new(ErrorCode::BlenderError, format!("Could not export: {e}"))
                .with_hint("Check that the destination's directory is writable.")
        })?;
        if let Some(obj) = result.as_object_mut() {
            obj.insert("bytes".to_string(), json!(bytes));
            obj.insert("gltf".to_string(), receipt);
        }
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert("path".to_string(), json!(path_text));
        obj.insert("format".to_string(), json!(format.name()));
        obj.insert("apply_modifiers".to_string(), json!(apply_modifiers));
        obj.insert(
            "elapsed_ms".to_string(),
            json!((started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0),
        );
    }
    Ok(result)
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("asset.export", handle_export);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(format: AssetFormat) -> ExportRequest {
        ExportRequest {
            path: "/tmp/x".into(),
            format,
            objects: Vec::new(),
            selected_only: false,
            apply_modifiers: true,
            export_animations: None,
            frame_range: None,
            gltf_format: "",
        }
    }

    fn options(request: &ExportRequest) -> Value {
        Value::Object(exporter_options(request, (1, 250), 7).unwrap())
    }

    fn format_of(path: &str, format: Option<&str>) -> Result<AssetFormat, CommandError> {
        let params = match format {
            Some(format) => json!({"path": path, "format": format}),
            None => json!({"path": path}),
        };
        resolve_format(&params, Path::new(path))
    }

    #[test]
    fn the_extension_sets_the_format_and_an_explicit_one_must_match_it() {
        for (path, format) in [
            ("/t/a.glb", AssetFormat::Glb),
            ("/t/a.GLTF", AssetFormat::Gltf),
            ("/t/a.usda", AssetFormat::Usd),
            ("/t/a.usdz", AssetFormat::Usdz),
            ("/t/a.abc", AssetFormat::Abc),
            ("/t/a.obj", AssetFormat::Obj),
            ("/t/a.stl", AssetFormat::Stl),
            ("/t/a.fbx", AssetFormat::Fbx),
        ] {
            assert_eq!(format_of(path, None).unwrap(), format, "{path}");
            assert_eq!(
                format_of(path, Some(format.spec_name())).unwrap(),
                format,
                "{path}"
            );
        }
        let message = |path, format| format_of(path, Some(format)).unwrap_err().message;
        assert_eq!(
            message("/t/a.glb", "GLTF"),
            "path ends in .glb; use format: 'GLB' for binary glTF or a .gltf path for separate files (.gltf + .bin)"
        );
        assert_eq!(
            message("/t/a.gltf", "GLB"),
            "path ends in .gltf; use format: 'GLTF' for separate files (.gltf + .bin) or a .glb path for binary glTF"
        );
        assert_eq!(
            message("/t/a.obj", "FBX"),
            "path ends in .obj; use format: 'OBJ' for OBJ or a .fbx path for FBX"
        );
        assert_eq!(
            message("/t/a.glb", "USD"),
            "path ends in .glb; use format: 'GLB' for binary glTF or a .usd, .usda, .usdc or .usdz path for USD"
        );
        assert_eq!(
            message("/t/a.txt", "GLB"),
            "path '/t/a.txt' does not end in .glb, which format 'GLB' writes"
        );
        let err = format_of("/t/a.txt", None).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError);
        assert!(
            err.message.ends_with(
                "the path must end in one of .glb, .gltf, .usd, .usda, .usdc, .usdz, .abc, .obj, .stl, .fbx"
            ),
            "{err:?}"
        );
        assert!(format_of("/t/noext", None).is_err());
    }

    #[test]
    fn generic_parameters_map_to_each_exporters_options() {
        let mut gltf = request(AssetFormat::Glb);
        gltf.objects = vec!["Hero".into()];
        gltf.apply_modifiers = false;
        gltf.export_animations = Some(true);
        gltf.frame_range = Some((10, 20));
        assert_eq!(
            options(&gltf),
            json!({"use_selection": true, "export_apply": false, "export_image_quality": 75, "export_animations": true, "export_frame_range": true})
        );
        let mut fbx = request(AssetFormat::Fbx);
        fbx.selected_only = true;
        fbx.export_animations = Some(false);
        assert_eq!(
            options(&fbx),
            json!({"use_selection": true, "use_mesh_modifiers": true, "bake_anim": false})
        );
        // Omitted export_animations keeps the exporter's default.
        assert_eq!(
            options(&request(AssetFormat::Usd)),
            json!({"selected_objects_only": false})
        );
        let mut abc = request(AssetFormat::Abc);
        abc.export_animations = Some(false);
        assert_eq!(
            options(&abc),
            json!({"selected": false, "start": 7, "end": 7})
        );
        abc.export_animations = Some(true);
        abc.frame_range = Some((3, 9));
        assert_eq!(
            options(&abc),
            json!({"selected": false, "start": 3, "end": 9})
        );
        let mut obj = request(AssetFormat::Obj);
        obj.export_animations = Some(true);
        assert_eq!(
            options(&obj),
            json!({"export_selected_objects": false, "apply_modifiers": true, "export_animation": true, "start_frame": 1, "end_frame": 250})
        );
    }

    #[test]
    fn unsupported_combinations_are_rejected() {
        let mut stl = request(AssetFormat::Stl);
        stl.export_animations = Some(true);
        let error = exporter_options(&stl, (1, 250), 1).unwrap_err();
        assert!(
            error.message.contains("hold no animation"),
            "{}",
            error.message
        );
        for format in [AssetFormat::Usd, AssetFormat::Abc] {
            let mut r = request(format);
            r.apply_modifiers = false;
            let error = exporter_options(&r, (1, 250), 1).unwrap_err();
            assert!(error.message.contains("always writes modifier results"));
        }
    }

    #[test]
    fn frame_range_defaults_the_missing_end_to_the_scene() {
        let scene = || (1, 250);
        assert_eq!(frame_range_param(&json!({}), scene).unwrap(), None);
        assert_eq!(
            frame_range_param(&json!({"frame_end": 24}), scene).unwrap(),
            Some((1, 24))
        );
        assert_eq!(
            frame_range_param(&json!({"frame_start": 100}), scene).unwrap(),
            Some((100, 250))
        );
        assert!(frame_range_param(&json!({"frame_start": 9, "frame_end": 3}), scene).is_err());
    }
}
