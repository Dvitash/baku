//! Asset import/export handlers ("asset.import", "asset.export").
//!
//! Blender's glTF/FBX importers are Python operators and its OBJ/STL/USD/
//! Alembic/appenders are C operators. All path/format/mode/scale validation,
//! extension detection and object-name checks are pure Rust. The one missing
//! execution step per operation is isolated in an adapter function.
//!
//! SHIM_TODO(ba_asset_import: int32_t ba_asset_import(const char *path, const char *format, const char *mode, const char *objects_json, double scale, int32_t pack_images, int32_t merge_vertices, char **out_json))
//! SHIM_TODO(ba_asset_export: int32_t ba_asset_export(const char *path, const char *format, const char *objects_json, int32_t apply_modifiers, char **out_json))
//! The import adapter would use BLO_library_append_* for .blend and the RNA
//! operators otherwise. .blend export already uses the existing ba_file_save
//! C primitive directly, so only operator-backed formats need the export adapter.
//!
//! Parameter contract assumed for the RS-05 specs:
//!   asset.import: {path: string (required), format: enum(auto|blend|glb|gltf|usd|
//!                  usdz|abc|obj|stl|fbx), mode: append|link (blend only),
//!                  objects: [string] (blend name filter, alias names),
//!                  scale: number > 0 (not glTF/GLB/.blend), pack_images: bool,
//!                  merge_vertices: bool}
//!   asset.export: {path: string (required), format: enum(auto|...), objects: [string],
//!                  apply_modifiers: bool, compress: bool (.blend only)}

use super::bake::{python_with_payload, run_python};
use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

const FORMATS: &str = "blend, glb, gltf, usd, usdz, abc, obj, stl, fbx";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetFormat {
    Blend,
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
            Self::Blend => "blend",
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

    fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "blend" | "blender" => Some(Self::Blend),
            "glb" => Some(Self::Glb),
            "gltf" => Some(Self::Gltf),
            "usd" | "usda" | "usdc" => Some(Self::Usd),
            "usdz" => Some(Self::Usdz),
            "abc" | "alembic" => Some(Self::Abc),
            "obj" | "wavefront" => Some(Self::Obj),
            "stl" => Some(Self::Stl),
            "fbx" => Some(Self::Fbx),
            _ => None,
        }
    }

    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "blend" => Some(Self::Blend),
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

struct ImportRequest {
    path: String,
    format: AssetFormat,
    objects: Vec<String>,
    scale: f64,
    pack_images: bool,
    merge_vertices: bool,
    mode: String,
}

struct ExportRequest {
    path: String,
    format: AssetFormat,
    objects: Vec<String>,
    apply_modifiers: bool,
    gltf_format: &'static str,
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

fn scale_param(params: &Value) -> Result<f64, CommandError> {
    match params.get("scale") {
        None | Some(Value::Null) => Ok(1.0),
        Some(value) => {
            let Some(scale) = value.as_f64() else {
                return Err(invalid(
                    "'scale' must be a number",
                    "Use 1.0 for asset units unchanged.",
                ));
            };
            if !scale.is_finite() || scale <= 0.0 {
                return Err(invalid(
                    format!("'scale' must be a positive finite number, got {}", scale),
                    "Use 1.0 for unchanged units, 0.01 to convert centimetres to metres, etc.",
                ));
            }
            Ok(scale)
        }
    }
}

fn string_list(params: &Value, keys: &[&str]) -> Result<Vec<String>, CommandError> {
    let mut key = None;
    let mut value = None;
    for candidate in keys {
        if let Some(found) = params.get(*candidate) {
            if !found.is_null() {
                key = Some(*candidate);
                value = Some(found);
                break;
            }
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

fn resolve_format(params: &Value, path: &Path) -> Result<AssetFormat, CommandError> {
    let requested = opt_string(params, "format")?.unwrap_or_else(|| "auto".to_string());
    if requested.eq_ignore_ascii_case("auto") {
        return AssetFormat::from_path(path).ok_or_else(|| {
            invalid(
                format!(
                    "Cannot determine asset format from '{}'",
                    path.display()
                ),
                format!(
                    "Supported formats: {}. Use a matching extension or pass format explicitly, e.g. \"obj\".",
                    FORMATS
                ),
            )
        });
    }
    AssetFormat::from_token(&requested).ok_or_else(|| {
        invalid(
            format!("Unsupported asset format '{}'", requested),
            format!("Supported formats: {}.", FORMATS),
        )
    })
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

// TEMP_PY_ADAPTER(ba_asset_import): Python bodies for import_asset_via_blender.
const IMPORT_BLEND_BODY: &str = r#"
scene = bpy.context.scene
before_objects = {o.name for o in bpy.data.objects}
before_collections = {c.name for c in bpy.data.collections}
link = P["mode"] == "link"
requested = list(P["objects"])

with bpy.data.libraries.load(P["path"], link=link) as (src, dst):
    src_objects = list(src.objects)
    src_collections = list(src.collections)
    if requested:
        missing = [name for name in requested
                   if name not in src_objects and name not in src_collections]
        if missing:
            raise ValueError("Names not found in %s: %s (available: %s)"
                             % (P["path"], missing, sorted(src_objects + src_collections)))
        keep = set(requested)
        dst.objects = [name for name in src_objects if name in keep]
        dst.collections = [name for name in src_collections if name in keep]
    else:
        dst.objects = list(src_objects)
        dst.collections = list(src_collections)

nested_collections = set()
for collection in dst.collections:
    if collection is None:
        continue
    for child in collection.children:
        nested_collections.add(child.name)

for collection in dst.collections:
    if collection is None or collection.name in nested_collections:
        continue
    try:
        scene.collection.children.link(collection)
    except Exception:
        pass

member_objects = set()
for collection in dst.collections:
    if collection is None:
        continue
    for ob in collection.all_objects:
        member_objects.add(ob.name)

for ob in dst.objects:
    if ob is None or ob.name in member_objects:
        continue
    try:
        scene.collection.objects.link(ob)
    except Exception:
        pass

imported_objects = sorted(o.name for o in bpy.data.objects if o.name not in before_objects)
imported_collections = sorted(c.name for c in bpy.data.collections if c.name not in before_collections)
result = {
    "mode": P["mode"],
    "imported_objects": imported_objects,
    "imported_collections": imported_collections,
    "imported_count": len(imported_objects),
    "object_count": len(bpy.data.objects),
}
"#;

const IMPORT_COMMON_BEFORE: &str = r#"
before_objects = {o.name for o in bpy.data.objects}
before_collections = {c.name for c in bpy.data.collections}
"#;

const IMPORT_COMMON_AFTER: &str = r#"
imported_objects = sorted(o.name for o in bpy.data.objects if o.name not in before_objects)
imported_collections = sorted(c.name for c in bpy.data.collections if c.name not in before_collections)
result = {
    "imported_objects": imported_objects,
    "imported_collections": imported_collections,
    "imported_count": len(imported_objects),
    "object_count": len(bpy.data.objects),
}
"#;

fn import_call(format: AssetFormat) -> &'static str {
    match format {
        AssetFormat::Blend => "",
        AssetFormat::Glb | AssetFormat::Gltf => {
            "bpy.ops.import_scene.gltf(filepath=P[\"path\"], import_pack_images=P[\"pack_images\"], merge_vertices=P[\"merge_vertices\"])\n"
        }
        AssetFormat::Usd | AssetFormat::Usdz => {
            "bpy.ops.wm.usd_import(filepath=P[\"path\"], scale=P[\"scale\"])\n"
        }
        AssetFormat::Abc => "bpy.ops.wm.alembic_import(filepath=P[\"path\"], scale=P[\"scale\"])\n",
        AssetFormat::Obj => {
            "bpy.ops.wm.obj_import(filepath=P[\"path\"], global_scale=P[\"scale\"])\n"
        }
        AssetFormat::Stl => {
            "bpy.ops.wm.stl_import(filepath=P[\"path\"], global_scale=P[\"scale\"])\n"
        }
        AssetFormat::Fbx => {
            "if hasattr(bpy.ops.wm, \"fbx_import\"):\n    bpy.ops.wm.fbx_import(filepath=P[\"path\"], global_scale=P[\"scale\"])\nelse:\n    bpy.ops.import_scene.fbx(filepath=P[\"path\"], global_scale=P[\"scale\"])\n"
        }
    }
}

fn import_body(format: AssetFormat) -> String {
    if format == AssetFormat::Blend {
        return IMPORT_BLEND_BODY.to_string();
    }
    let mut body = String::new();
    body.push_str(IMPORT_COMMON_BEFORE);
    body.push_str(import_call(format));
    body.push_str(IMPORT_COMMON_AFTER);
    body
}

// TEMP_PY_ADAPTER(ba_asset_export): Python bodies for export_asset_via_blender.
const EXPORT_COMMON: &str = r#"
previous_selected = [o.name for o in bpy.context.selected_objects]
previous_active = bpy.context.view_layer.objects.active.name if bpy.context.view_layer.objects.active else None
objs = list(P["objects"])
if objs:
    missing = [name for name in objs if bpy.data.objects.get(name) is None]
    if missing:
        raise ValueError("Objects not found: %s (available: %s)"
                         % (missing, sorted(o.name for o in bpy.data.objects)))
    bpy.ops.object.select_all(action="DESELECT")
    for name in objs:
        bpy.data.objects[name].select_set(True)
    bpy.context.view_layer.objects.active = bpy.data.objects[objs[0]]
selected = bool(objs)
"#;

const EXPORT_COMMON_AFTER: &str = r#"
for name in previous_selected:
    ob = bpy.data.objects.get(name)
    if ob is not None:
        ob.select_set(True)
previous = bpy.data.objects.get(previous_active) if previous_active else None
if previous is not None:
    bpy.context.view_layer.objects.active = previous

import os
try:
    size = os.path.getsize(P["path"])
except OSError:
    size = 0
exported = objs if objs else [o.name for o in bpy.context.scene.objects]
result = {
    "bytes": size,
    "objects_exported": sorted(exported),
    "object_count": len(exported),
}
"#;

fn export_call(format: AssetFormat) -> &'static str {
    match format {
        AssetFormat::Blend => "",
        AssetFormat::Glb | AssetFormat::Gltf => {
            "bpy.ops.export_scene.gltf(filepath=P[\"path\"], export_format=P[\"gltf_format\"], use_selection=selected, export_apply=P[\"apply_modifiers\"])\n"
        }
        AssetFormat::Usd | AssetFormat::Usdz => {
            "bpy.ops.wm.usd_export(filepath=P[\"path\"], selected_objects_only=selected)\n"
        }
        AssetFormat::Abc => "bpy.ops.wm.alembic_export(filepath=P[\"path\"], selected=selected)\n",
        AssetFormat::Obj => {
            "bpy.ops.wm.obj_export(filepath=P[\"path\"], export_selected_objects=selected, apply_modifiers=P[\"apply_modifiers\"], export_materials=True)\n"
        }
        AssetFormat::Stl => {
            "bpy.ops.wm.stl_export(filepath=P[\"path\"], export_selected_objects=selected, apply_modifiers=P[\"apply_modifiers\"])\n"
        }
        AssetFormat::Fbx => {
            "bpy.ops.export_scene.fbx(filepath=P[\"path\"], use_selection=selected, use_mesh_modifiers=P[\"apply_modifiers\"])\n"
        }
    }
}

fn export_body(format: AssetFormat) -> String {
    let mut body = String::new();
    body.push_str(EXPORT_COMMON);
    body.push_str(export_call(format));
    body.push_str(EXPORT_COMMON_AFTER);
    body
}

fn ensure_export_parent(path: &Path) -> Result<(), CommandError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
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
    }
    Ok(())
}

// SHIM_TODO(ba_asset_import: int32_t ba_asset_import(const char *path, const char *format, const char *mode, const char *objects_json, double scale, int32_t pack_images, int32_t merge_vertices, char **out_json))
// TEMP_PY_ADAPTER: the only execution step missing from the C ABI. Path/format/
// mode/scale validation and name checks already run in Rust.
fn import_asset_via_blender(
    engine: &BlenderEngine,
    request: &ImportRequest,
) -> Result<Value, CommandError> {
    let payload = json!({
        "path": request.path,
        "objects": request.objects,
        "scale": request.scale,
        "pack_images": request.pack_images,
        "merge_vertices": request.merge_vertices,
        "mode": request.mode,
    });
    let body = import_body(request.format);
    let code = python_with_payload(&payload, &body);
    run_python(
        engine,
        &code,
        &format!("asset.import ({})", request.format.name()),
    )
}

// SHIM_TODO(ba_asset_export: int32_t ba_asset_export(const char *path, const char *format, const char *objects_json, int32_t apply_modifiers, char **out_json))
// TEMP_PY_ADAPTER: only for the operator-backed formats; .blend export already
// uses the existing ba_file_save C primitive directly in handle_export.
fn export_asset_via_blender(
    engine: &BlenderEngine,
    request: &ExportRequest,
) -> Result<Value, CommandError> {
    let payload = json!({
        "path": request.path,
        "objects": request.objects,
        "apply_modifiers": request.apply_modifiers,
        "gltf_format": request.gltf_format,
    });
    let body = export_body(request.format);
    let code = python_with_payload(&payload, &body);
    run_python(
        engine,
        &code,
        &format!("asset.export ({})", request.format.name()),
    )
}

/// asset.import - import a 3D asset into the current scene.
pub fn handle_import(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let (path_text, path) = required_path(params)?;
    let metadata = std::fs::metadata(&path).map_err(|e| {
        CommandError::new(
            ErrorCode::NotFound,
            format!("Asset file not found: '{}' ({})", path.display(), e),
        )
        .with_hint(format!(
            "Check the path. asset.import supports existing {} files.",
            FORMATS
        ))
    })?;
    if !metadata.is_file() {
        return Err(invalid(
            format!("Asset path is not a file: '{}'", path.display()),
            "Pass a file path, not a directory.",
        ));
    }

    let format = resolve_format(params, &path)?;
    let objects = string_list(params, &["objects", "names"])?;
    let scale = scale_param(params)?;
    let pack_images = bool_param(params, "pack_images", true)?;
    let merge_vertices = bool_param(params, "merge_vertices", false)?;
    if (scale - 1.0).abs() > f64::EPSILON
        && matches!(
            format,
            AssetFormat::Glb | AssetFormat::Gltf | AssetFormat::Blend
        )
    {
        return Err(invalid(
            format!("scale is not supported for {} imports", format.name()),
            "Import at native scale, then use object.transform with delta: true to rescale the roots.",
        ));
    }

    let mode = if format == AssetFormat::Blend {
        let raw = opt_string(params, "mode")?.unwrap_or_else(|| "append".to_string());
        let normalized = raw.to_ascii_lowercase();
        if normalized != "append" && normalized != "link" {
            return Err(invalid(
                format!("Unsupported .blend import mode '{}'", raw),
                "Use mode: \"append\" (editable copy) or \"link\" (read-only library link).",
            ));
        }
        normalized
    } else {
        if params.get("mode").is_some() {
            return Err(invalid(
                "'mode' only applies to .blend assets",
                format!(
                    "Remove 'mode' for {} imports (only blend supports append/link).",
                    format.name()
                ),
            ));
        }
        String::new()
    };

    let request = ImportRequest {
        path: path_text,
        format,
        objects,
        scale,
        pack_images,
        merge_vertices,
        mode,
    };
    let mut result = import_asset_via_blender(ctx.engine, &request)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("path".to_string(), json!(request.path));
        obj.insert("format".to_string(), json!(format.name()));
        obj.insert("scale".to_string(), json!(scale));
        obj.insert(
            "elapsed_ms".to_string(),
            json!((started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0),
        );
    }
    Ok(result)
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
    let objects = string_list(params, &["objects"])?;
    let apply_modifiers = bool_param(params, "apply_modifiers", true)?;
    let compress = bool_param(params, "compress", false)?;
    if format == AssetFormat::Blend && !objects.is_empty() {
        return Err(invalid(
            "The objects filter is not supported for .blend export",
            "asset.export writes the whole current file for .blend; export to glb/obj/usd/fbx for a selected-object asset.",
        ));
    }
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

    if format == AssetFormat::Blend {
        let bytes = ctx
            .engine
            .file_save(&path, true, compress)
            .map_err(map_shim_err)?;
        let names = scene_object_names(ctx.engine);
        return Ok(json!({
            "path": path_text,
            "format": format.name(),
            "bytes": bytes,
            "objects_exported": names,
            "object_count": names.len(),
            "compress": compress,
            "elapsed_ms": (started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0,
        }));
    }

    let gltf_format = match format {
        AssetFormat::Glb => "GLB",
        AssetFormat::Gltf => "GLTF_SEPARATE",
        _ => "",
    };
    let request = ExportRequest {
        path: path_text,
        format,
        objects,
        apply_modifiers,
        gltf_format,
    };
    let mut result = export_asset_via_blender(ctx.engine, &request)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("path".to_string(), json!(request.path));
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
    reg.register("asset.import", handle_import);
    reg.register("asset.export", handle_export);
}
