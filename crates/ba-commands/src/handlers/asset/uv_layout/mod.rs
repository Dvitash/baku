//! Native port of Blender 5.3's io_mesh_uv_layout add-on: uv.export_layout.
//!
//! The add-on (scripts/addons_core/io_mesh_uv_layout, 565 lines of Python) exports the active
//! UV layout as PNG, SVG or EPS. This module reproduces it exactly: the same object, polygon and
//! colour selection over RNA, the same tile grouping and file naming, and byte-identical SVG and
//! EPS output. PNG is rasterised in Rust with the same coverage, blending and alpha semantics as
//! the add-on's GPU offscreen pass (see png.rs).
//!
//! Everything runs on the engine thread and holds no RNA handle after the export returns.
//! UVs are validated as finite, UDIM tile arithmetic is checked (ten columns), every writer stages
//! its file through a temporary and renames it, and PNG rasterisation is bounded by a per-tile and
//! per-export pixel budget.

mod eps;
mod fmt;
mod png;
mod svg;

use super::scene::rna::R;
use super::scene::{Handles, Result};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The pixel budget for one rasterised tile. A tile buffer is four bytes per pixel, so this caps
/// one allocation at 256 MiB instead of the 2 GiB a 32768x32768 size would need.
const MAX_TILE_PIXELS: u64 = 64 * 1024 * 1024;

/// The pixel budget for every tile of one export: 256M pixels (1 GiB of RGBA8) in total.
const MAX_EXPORT_PIXELS: u64 = 256 * 1024 * 1024;

/// The most tiles one export may write. UDIM's row limit does not bound the row count, so a
/// mesh spread over a million v-rows would otherwise try to write a million files.
const MAX_LAYOUT_TILES: usize = 1024;

/// The most (tile × polygon) shapes the vector formats may emit. SVG and EPS have no pixel
/// buffer, so their output size is bounded by this product instead.
const MAX_LAYOUT_SHAPES: usize = 4_000_000;

/// Which UV tiles to write: only [0, 1], or the UDIM/UVTILE groups UVs fall in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tiles {
    None,
    Udim,
    Uv,
}

/// The output format, the operator's mode property.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Svg,
    Eps,
    Png,
}

impl Mode {
    fn extension(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Eps => "eps",
            Self::Png => "png",
        }
    }
}

/// One polygon of the export: its UVs in loop order and the fill colour of its material.
pub struct Face {
    pub uvs: Vec<[f64; 2]>,
    pub color: [f64; 3],
}

/// The operator's keyword arguments, defaulted as its RNA declares them. `filepath` is the
/// caller's requested output path, as stock's ExportHelper property is; the writers create it
/// through a temporary file and rename, so a failed export cannot leave it half written.
pub struct Params {
    pub filepath: String,
    pub export_all: bool,
    pub export_tiles: Tiles,
    pub modified: bool,
    pub mode: Mode,
    pub width: i32,
    pub height: i32,
    pub opacity: f64,
}

impl Params {
    /// The operator's arguments, as bpy.ops would apply them: defaults from the RNA, enums by
    /// identifier, ranges clamped.
    pub fn parse(args: &Value) -> Result<Self> {
        let unknown = args.as_object().map(|object| {
            object
                .keys()
                .filter(|key| {
                    !matches!(
                        key.as_str(),
                        "filepath"
                            | "export_all"
                            | "export_tiles"
                            | "modified"
                            | "mode"
                            | "size"
                            | "opacity"
                            | "check_existing"
                    )
                })
                .cloned()
                .collect::<Vec<_>>()
        });
        if let Some(unknown) = unknown.filter(|keys| !keys.is_empty()) {
            return Err(format!(
                "uv.export_layout() got an unexpected keyword argument '{}'",
                unknown[0]
            ));
        }
        let filepath = match args.get("filepath") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => return Err("filepath: expected a string".into()),
        };
        let boolean = |key: &str, default: bool| -> Result<bool> {
            match args.get(key) {
                None | Some(Value::Null) => Ok(default),
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| format!("{key}: expected a boolean")),
            }
        };
        let export_all = boolean("export_all", false)?;
        let modified = boolean("modified", false)?;
        // ExportHelper's file-browser confirmation flag: validated for compatibility with the
        // operator's declared keyword, but it never changes what is written.
        let _ = boolean("check_existing", true)?;
        let export_tiles = match args.get("export_tiles") {
            None | Some(Value::Null) => Tiles::None,
            Some(Value::String(text)) => match text.as_str() {
                "NONE" => Tiles::None,
                "UDIM" => Tiles::Udim,
                "UV" => Tiles::Uv,
                other => {
                    return Err(format!(
                        "export_tiles: '{}' is not one of NONE, UDIM, UV",
                        other
                    ));
                }
            },
            Some(_) => return Err("export_tiles: expected an enum identifier".into()),
        };
        let mode = match args.get("mode") {
            None | Some(Value::Null) => Mode::Png,
            Some(Value::String(text)) => Mode::parse(text)?,
            Some(_) => return Err("mode: expected an enum identifier".into()),
        };
        let (mut width, mut height) = (1024, 1024);
        if let Some(value) = args.get("size").filter(|value| !value.is_null()) {
            let list = value
                .as_array()
                .filter(|list| list.len() == 2)
                .ok_or("size: expected two integers")?;
            let mut numbers = [0i32; 2];
            for (slot, item) in numbers.iter_mut().zip(list) {
                let number = item
                    .as_i64()
                    .or_else(|| item.as_f64().map(|number| number as i64))
                    .ok_or("size: expected two integers")?;
                *slot = number.clamp(8, 32768) as i32;
            }
            width = numbers[0];
            height = numbers[1];
        }
        let opacity = match args.get("opacity") {
            None | Some(Value::Null) => 0.25,
            Some(value) => value
                .as_f64()
                .ok_or("opacity: expected a number")?
                .clamp(0.0, 1.0),
        };
        Ok(Self {
            filepath,
            export_all,
            export_tiles,
            modified,
            mode,
            width,
            height,
            opacity,
        })
    }
}

impl Mode {
    fn parse(text: &str) -> Result<Self> {
        match text {
            "SVG" => Ok(Self::Svg),
            "EPS" => Ok(Self::Eps),
            "PNG" => Ok(Self::Png),
            other => Err(format!("mode: '{}' is not one of SVG, EPS, PNG", other)),
        }
    }
}

/// The names context_override pins, as the add-on's context sees them.
#[derive(Default)]
struct Overrides {
    active: Option<String>,
    selected: Option<Vec<String>>,
}

fn context_of(override_value: &Value) -> Result<Overrides> {
    let mut context = Overrides::default();
    let Some(fields) = override_value.as_object() else {
        return Ok(context);
    };
    let name_of = |key: &str, value: &Value| -> Result<String> {
        match value {
            Value::String(text) => Ok(text.clone()),
            Value::Object(object) => object
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("context_override.{key}: expected an object with a name")),
            Value::Null => Ok(String::new()),
            _ => Err(format!(
                "context_override.{key}: expected an object or name"
            )),
        }
    };
    if let Some(value) = fields.get("active_object").or_else(|| fields.get("object")) {
        let name = name_of("active_object", value)?;
        if !name.is_empty() {
            context.active = Some(name);
        }
    }
    if let Some(value) = fields.get("selected_objects") {
        let list = value
            .as_array()
            .ok_or("context_override.selected_objects: expected a list")?;
        let mut names = Vec::with_capacity(list.len());
        for item in list {
            names.push(name_of("selected_objects", item)?);
        }
        context.selected = Some(names);
    }
    Ok(context)
}

/// The objects the add-on exports: the selected meshes with a UV layer, plus the active one.
fn objects_to_export(scene: R, context: &Overrides) -> Result<Vec<(R, String)>> {
    let mut out: Vec<(R, String)> = Vec::new();
    let consider = |ob: R, out: &mut Vec<(R, String)>| -> Result<()> {
        if ob.string("type")? != "MESH" {
            return Ok(());
        }
        let mesh = ob.ptr("data")?;
        if mesh.ptr("uv_layers")?.len()? == 0 {
            return Ok(());
        }
        let name = ob.string("name")?;
        if !out.iter().any(|(_, seen)| *seen == name) {
            out.push((ob, name));
        }
        Ok(())
    };
    let objects = scene.ptr("objects")?;
    match &context.selected {
        Some(names) => {
            for name in names {
                if let Some(ob) = objects.named(name)? {
                    consider(ob, &mut out)?;
                }
            }
            if let Some(active) = &context.active
                && let Some(ob) = objects.named(active)?
            {
                consider(ob, &mut out)?;
            }
        }
        None => {
            if let Some(active) = &context.active {
                // An overridden active object is the only object the operator sees when no
                // selected_objects override accompanies it: falling back to the view layer's
                // (un-overridden) selection would export different objects than the context
                // the operator was called with.
                if let Some(ob) = objects.named(active)? {
                    consider(ob, &mut out)?;
                }
            } else {
                // bpy's context.selected_objects and context.active_object read the view layer's
                // selection and active object (bpy synthesises both from ViewLayer.objects).
                let view_layer = R::context()?.ptr("view_layer")?;
                let objects = view_layer.ptr("objects")?;
                for ob in objects.items()? {
                    if ob.call_bool("select_get")? {
                        consider(ob, &mut out)?;
                    }
                }
                if let Ok(Some(active)) = objects.opt("active") {
                    consider(active, &mut out)?;
                }
            }
        }
    }
    Ok(out)
}

/// Writes `target` through a temporary file in the same directory and renames it on success, so a
/// failed export never leaves a partial file behind or truncates an existing one. The write is
/// flushed and checked before the rename.
pub(super) fn write_atomically(
    target: &Path,
    write: impl FnOnce(&mut std::fs::File) -> Result<()>,
) -> Result<()> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create '{}': {error}", parent.display()))?;
    let base = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "layout".to_string());
    let mut temp: Option<(PathBuf, std::fs::File)> = None;
    for attempt in 0..100 {
        let path = parent.join(format!(".{base}.{}.{attempt}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                temp = Some((path, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "cannot create a temporary file next to '{}': {error}",
                    target.display()
                ));
            }
        }
    }
    let Some((temp_path, mut file)) = temp else {
        return Err(format!(
            "cannot create a temporary file next to '{}'",
            target.display()
        ));
    };
    let written = (|| -> Result<()> {
        write(&mut file)?;
        file.flush()
            .map_err(|error| format!("cannot write '{}': {error}", target.display()))
    })();
    if let Err(error) = written {
        drop(file);
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    drop(file);
    std::fs::rename(&temp_path, target).map_err(|error| {
        let _ = std::fs::remove_file(&temp_path);
        format!("cannot replace '{}': {error}", target.display())
    })
}

/// The active object of the context, context.active_object.
fn active_object(context: &Overrides) -> Result<Option<R>> {
    if let Some(name) = &context.active {
        let scene = R::context()?.ptr("scene")?;
        return scene.ptr("objects")?.named(name);
    }
    let view_layer = R::context()?.ptr("view_layer")?;
    view_layer.ptr("objects")?.opt("active")
}

/// uv.export_layout.poll(): the active object is a mesh that has a UV layer.
pub fn poll(override_value: &Value) -> Result<bool> {
    let context = context_of(override_value)?;
    let _handles = Handles::acquire()?;
    let Some(ob) = active_object(&context)? else {
        return Ok(false);
    };
    if ob.string("type")? != "MESH" {
        return Ok(false);
    }
    Ok(ob.ptr("data")?.ptr("uv_layers")?.len()? != 0)
}

/// Run the operator: read the context's meshes over RNA, group the UVs into tiles, and write one
/// file per tile in the requested format.
pub fn export(engine: &BlenderEngine, args: &Value, override_value: &Value) -> Result<Value> {
    let params = Params::parse(args)?;
    if params.filepath.is_empty() {
        return Err("uv.export_layout needs a filepath".into());
    }
    let context = context_of(override_value)?;
    let _handles = Handles::acquire()?;

    let edit_restore = match active_object(&context)? {
        Some(ob) if ob.string("mode")? == "EDIT" => {
            set_object_mode(engine, &ob, "OBJECT")?;
            Some(ob)
        }
        _ => None,
    };

    let exported = (|| -> Result<Vec<PathBuf>> {
        let faces = collect_faces(&context, params.export_all, params.modified)?;
        let different_colors = fmt::distinct_colors(&faces);
        let tiles = tiles_to_export(&faces, params.export_tiles)?;
        // Validate the whole plan before the first file is written: a budget checked per tile
        // in the writing loop publishes tiles 1..N-1 and then fails on tile N, overwriting
        // files that belong to the previous export.
        if tiles.is_empty() {
            return Err("the export has no UV tiles to write".into());
        }
        if tiles.len() > MAX_LAYOUT_TILES {
            return Err(format!(
                "the export needs {} tiles, above the {MAX_LAYOUT_TILES} tile budget",
                tiles.len()
            ));
        }
        let per_tile_pixels =
            u64::from(params.width.unsigned_abs()) * u64::from(params.height.unsigned_abs());
        match params.mode {
            Mode::Png => {
                if per_tile_pixels > MAX_TILE_PIXELS {
                    return Err(format!(
                        "one {0}x{1} tile needs {per_tile_pixels} pixels, above the {MAX_TILE_PIXELS} per-tile pixel budget",
                        params.width, params.height
                    ));
                }
                let total = per_tile_pixels
                    .checked_mul(tiles.len() as u64)
                    .ok_or("the export's pixel count overflowed")?;
                if total > MAX_EXPORT_PIXELS {
                    return Err(format!(
                        "the export needs {total} pixels across its {} tiles, above the {MAX_EXPORT_PIXELS} pixel budget",
                        tiles.len()
                    ));
                }
            }
            Mode::Svg | Mode::Eps => {
                let shapes = faces.len().saturating_mul(tiles.len());
                if shapes > MAX_LAYOUT_SHAPES {
                    return Err(format!(
                        "the export needs {shapes} tile/polygon shapes, above the {MAX_LAYOUT_SHAPES} budget"
                    ));
                }
            }
        }
        let path = Path::new(&params.filepath);
        let dirname = path.parent().unwrap_or_else(|| Path::new(""));
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stem = strip_tile_suffix(&filename, params.export_tiles, params.mode);
        let mut files = Vec::new();
        for tile in &tiles {
            let mut filepath = dirname.join(&stem).to_string_lossy().into_owned();
            match params.export_tiles {
                // UDIM numbering is 1001 + u + v * 10 with u in 0..10 (checked in
                // tiles_to_export); the arithmetic is 64-bit so a large v cannot wrap.
                Tiles::Udim => filepath.push_str(&format!(
                    ".{:04}",
                    1001i64 + i64::from(tile[0]) + i64::from(tile[1]) * 10
                )),
                Tiles::Uv => filepath.push_str(&format!(
                    ".u{}_v{}",
                    i64::from(tile[0]) + 1,
                    i64::from(tile[1]) + 1
                )),
                Tiles::None => {}
            }
            let filepath = ensure_ext(&filepath, &format!(".{}", params.mode.extension()));
            let target = Path::new(&filepath);
            match params.mode {
                Mode::Svg => svg::write(
                    target,
                    *tile,
                    &faces,
                    params.width,
                    params.height,
                    params.opacity,
                )?,
                Mode::Eps => eps::write(
                    target,
                    *tile,
                    &faces,
                    &different_colors,
                    params.width,
                    params.height,
                    params.opacity,
                )?,
                Mode::Png => png::write(
                    target,
                    *tile,
                    &faces,
                    params.width,
                    params.height,
                    params.opacity,
                )?,
            }
            files.push(PathBuf::from(filepath));
        }
        Ok(files)
    })();

    let restore = match &edit_restore {
        Some(ob) => set_object_mode(engine, ob, "EDIT"),
        None => Ok(()),
    };
    let files = exported?;
    restore?;

    Ok(json!({
        "files": files
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        "mode": match params.mode {
            Mode::Svg => "SVG",
            Mode::Eps => "EPS",
            Mode::Png => "PNG",
        },
    }))
}

/// bpy.ops.object.mode_set(mode=mode) on the object the context override named: the operator
/// acts on the view layer's active object, so `ob` is made active first. A refused call is an
/// error (the export has to know that the mode did not change) rather than being ignored.
fn set_object_mode(engine: &BlenderEngine, ob: &R, mode: &str) -> Result<()> {
    R::context()?
        .ptr("view_layer")?
        .ptr("objects")?
        .set_ptr("active", Some(*ob))?;
    let args = json!({ "mode": mode }).to_string();
    let out = engine
        .op_call_json("OBJECT_OT_mode_set", &args, None)
        .map_err(|e| e.message)?;
    let result: Value = serde_json::from_str(&out)
        .map_err(|error| format!("object.mode_set: invalid operator result: {error}"))?;
    if result["ok"] != true {
        return Err(format!("object.mode_set(mode={mode}) failed: {out}"));
    }
    Ok(())
}

/// The add-on's mesh iteration: every exported object's mesh, evaluated when modified.
fn collect_faces(context: &Overrides, export_all: bool, modified: bool) -> Result<Vec<Face>> {
    let scene = R::context()?.ptr("scene")?;
    let objects = objects_to_export(scene, context)?;
    let mut faces = Vec::new();
    for (ob, _name) in objects {
        if modified {
            let graph = R::context()?.call("evaluated_depsgraph_get", &[])?;
            let evaluated = ob.call("evaluated_get", &[graph])?;
            let mesh = evaluated.call("to_mesh", &[])?;
            let result = faces_of_mesh(mesh, export_all, &mut faces);
            evaluated.invoke("to_mesh_clear")?;
            result?;
        } else {
            faces_of_mesh(ob.ptr("data")?, export_all, &mut faces)?;
        }
    }
    Ok(faces)
}

/// iter_polygon_data_to_draw: each selected (or every) polygon with its material's fill colour.
fn faces_of_mesh(mesh: R, export_all: bool, faces: &mut Vec<Face>) -> Result<()> {
    let uv_layers = mesh.ptr("uv_layers")?;
    let uv_layer = match uv_layers.opt("active")? {
        Some(layer) => layer,
        None => uv_layers.at(0)?,
    };
    let uvs = uv_layer.ptr("uv")?.floats("vector", 2)?;
    let materials = mesh.ptr("materials")?.items()?;
    let polygons = mesh.ptr("polygons")?.items()?;
    for polygon in polygons {
        if !export_all && !polygon.boolean("select")? {
            continue;
        }
        let start = polygon.int("loop_start")? as usize;
        let total = polygon.int("loop_total")? as usize;
        let mut corners = Vec::with_capacity(total);
        for loop_index in start..start + total {
            let offset = loop_index * 2;
            if offset + 1 >= uvs.len() {
                return Err("uv layer has fewer loops than the mesh polygons".into());
            }
            let uv = [f64::from(uvs[offset]), f64::from(uvs[offset + 1])];
            if !uv[0].is_finite() || !uv[1].is_finite() {
                return Err(
                    "the mesh's UV layer contains a non-finite coordinate (NaN or infinity)".into(),
                );
            }
            corners.push(uv);
        }
        let index = polygon.int("material_index")?;
        let color = match usize::try_from(index).ok().and_then(|i| materials.get(i)) {
            Some(material) => match material.array("diffuse_color") {
                Ok(values) if values.len() >= 3 => [
                    f64::from(values[0]),
                    f64::from(values[1]),
                    f64::from(values[2]),
                ],
                _ => [0.8, 0.8, 0.8],
            },
            None => [0.8, 0.8, 0.8],
        };
        faces.push(Face {
            uvs: corners,
            color,
        });
    }
    Ok(())
}

/// tiles_to_export: the (u, v) tiles the UVs fall in, ignoring UVs exactly on a tile's upper or
/// right edge.
///
/// Non-finite UVs are rejected. A UDIM tile's `u` must be below 10 because the file numbering is
/// `1001 + u + v * 10`: `u = 10` would silently alias the next row's first tile.
pub fn tiles_to_export(faces: &[Face], tiles: Tiles) -> Result<Vec<[i32; 2]>> {
    if tiles == Tiles::None {
        return Ok(vec![[0, 0]]);
    }
    // A set, not a linear scan: a detailed mesh has thousands of corners per tile and the
    // O(N²) `contains` dominated the export.
    let mut found: std::collections::HashSet<[i32; 2]> = std::collections::HashSet::new();
    for face in faces {
        for uv in &face.uvs {
            let (u, v) = (uv[0], uv[1]);
            if !u.is_finite() || !v.is_finite() {
                return Err(
                    "the UV layout contains a non-finite coordinate; it cannot be tiled".into(),
                );
            }
            let mut x = u.floor();
            let mut y = v.floor();
            if x > 0.0 && u < x + 1e-6 {
                x -= 1.0;
            }
            if y > 0.0 && v < y + 1e-6 {
                y -= 1.0;
            }
            if x < 0.0 || y < 0.0 {
                continue;
            }
            // f64-to-i32 casts saturate, so an enormous tile coordinate becomes i32::MAX rather
            // than wrapping (and is rejected below for UDIM).
            let tile = [x as i32, y as i32];
            if tiles == Tiles::Udim && tile[0] >= 10 {
                return Err(format!(
                    "UV tile u={} is outside the UDIM range (u 1..10): its number would alias the next row",
                    i64::from(tile[0]) + 1
                ));
            }
            found.insert(tile);
        }
    }
    let mut found: Vec<[i32; 2]> = found.into_iter().collect();
    found.sort_by(|a, b| (a[0], a[1]).cmp(&(b[0], b[1])));
    Ok(found)
}

/// The file name with the tile numbering and the format extension stripped, as the add-on's
/// regular expressions do.
///
/// All offsets come from `str::get`, which returns `None` when the byte offset is not a UTF-8
/// character boundary: a raw `len() - 4` slice panics on a name like "éabc", whose last four
/// bytes start inside the two-byte "é".
fn strip_tile_suffix(filename: &str, tiles: Tiles, mode: Mode) -> String {
    let mut stem = filename;
    let extension = format!(".{}", mode.extension());
    if let Some(head) = strip_ascii_case_insensitive_suffix(stem, &extension) {
        stem = head;
    }
    match tiles {
        Tiles::None => {}
        Tiles::Udim => {
            if let Some(index) = stem.len().checked_sub(5)
                && let Some(tail) = stem.get(index..)
                && tail.as_bytes()[0] == b'.'
                && tail[1..].bytes().all(|byte| byte.is_ascii_digit())
            {
                stem = &stem[..index];
            }
        }
        Tiles::Uv => {
            if let Some(index) = stem.rfind(".u") {
                let tail = stem.get(index + 2..).unwrap_or("");
                let valid = match tail.split_once("_v") {
                    Some((u, v)) => {
                        !u.is_empty()
                            && !v.is_empty()
                            && u.bytes().all(|byte| byte.is_ascii_digit())
                            && v.bytes().all(|byte| byte.is_ascii_digit())
                    }
                    None => false,
                };
                if valid {
                    stem = &stem[..index];
                }
            }
        }
    }
    stem.to_string()
}

/// `str::strip_suffix` with the add-on's case-insensitive extension comparison, on a character
/// boundary only.
fn strip_ascii_case_insensitive_suffix<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let start = text.len().checked_sub(suffix.len())?;
    let tail = text.get(start..)?;
    if tail.eq_ignore_ascii_case(suffix) {
        Some(&text[..start])
    } else {
        None
    }
}

/// bpy.path.ensure_ext: append the extension unless the path already ends with it.
fn ensure_ext(path: &str, extension: &str) -> String {
    if path.to_lowercase().ends_with(&extension.to_lowercase()) {
        path.to_string()
    } else {
        format!("{path}{extension}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(uvs: Vec<[f64; 2]>) -> Face {
        Face {
            uvs,
            color: [0.0, 0.0, 0.0],
        }
    }

    #[test]
    fn strips_suffixes_without_splitting_utf8() {
        // "é" is two bytes, so the extension's byte offset (len - 4) lands inside it: a raw
        // slice would panic, a boundary-checked one leaves the name alone.
        assert_eq!(strip_tile_suffix("éabc", Tiles::None, Mode::Png), "éabc");
        assert_eq!(
            strip_tile_suffix("écube.png", Tiles::None, Mode::Png),
            "écube"
        );
        assert_eq!(strip_tile_suffix("é", Tiles::Udim, Mode::Png), "é");
        assert_eq!(strip_tile_suffix("é", Tiles::Uv, Mode::Png), "é");
        assert_eq!(
            strip_tile_suffix("layout.1001.svg", Tiles::Udim, Mode::Svg),
            "layout"
        );
        assert_eq!(
            strip_tile_suffix("layout.u3_v2.eps", Tiles::Uv, Mode::Eps),
            "layout"
        );
        assert_eq!(strip_tile_suffix("éa.1001", Tiles::Udim, Mode::Png), "éa");
    }

    #[test]
    fn rejects_udim_tiles_that_would_alias_a_row() {
        // u = 10.0 is the upper edge of tile 9, which the edge rule folds back into tile 9;
        // u = 10.5 is genuinely the eleventh column and would alias the next row's first tile.
        assert_eq!(
            tiles_to_export(&[face(vec![[10.0, 0.0]])], Tiles::Udim).unwrap(),
            vec![[9, 0]]
        );
        assert!(tiles_to_export(&[face(vec![[10.5, 0.0]])], Tiles::Udim).is_err());
        assert_eq!(
            tiles_to_export(&[face(vec![[9.5, 0.5], [0.5, 1.5]])], Tiles::Udim).unwrap(),
            vec![[0, 1], [9, 0]]
        );
        // UV tiles have no UDIM numbering, so a column past ten is fine there.
        assert_eq!(
            tiles_to_export(&[face(vec![[10.5, 0.0]])], Tiles::Uv).unwrap(),
            vec![[10, 0]]
        );
    }

    #[test]
    fn rejects_non_finite_uvs() {
        assert!(tiles_to_export(&[face(vec![[f64::NAN, 0.0]])], Tiles::Uv).is_err());
        assert!(tiles_to_export(&[face(vec![[0.0, f64::INFINITY]])], Tiles::Udim).is_err());
    }
}
