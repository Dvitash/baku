//! A .blend stores paths, not the loaded contents of external files.
//! A render runs in another process and reads those files itself, so a file
//! that changed after the session read it would render bytes the author never
//! saw. Stamp every external input when the session loads it: [`Inputs::rebase`]
//! for a scene that was just opened, and [`Inputs::loaded`] for a file a program
//! read. A refresh never blesses a path it has not seen; an input without a
//! load-time stamp fails closed.
use crate::mirror::prop;
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::{BlenderEngine, rna};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// A pattern naming more files than this fails closed instead of turning every
/// render into thousands of stat calls.
const MAX_PATTERN_FILES: usize = 8192;
/// A cache directory with more entries than this fails closed.
const MAX_DIR_ENTRIES: usize = 8192;

#[derive(Debug, Default)]
pub struct Inputs {
    /// Every external path the scene can read, by path: images sharing one
    /// file cost one stamp. A path without a load-time stamp is unverified.
    files: BTreeMap<PathBuf, State>,
    /// The id that names each path, so an error points at the scene.
    labels: BTreeMap<PathBuf, String>,
    /// External kinds that exist but name no file we can check (fail closed).
    unverified: BTreeSet<String>,
    /// The .blend relative paths resolve against, when the session has one.
    blend: Option<PathBuf>,
    inspection_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    mtime: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    /// The size and modification time read when the session loaded the file.
    Loaded(Stamp),
    /// The file did not exist at load; a render reads the same nothing.
    Absent,
    /// First seen by a refresh: no way to know what the session read.
    Unverified,
    /// A cache or bake directory, by the files it held at load.
    Dir(Vec<(OsString, Stamp)>),
}

fn invalid(reason: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::InvalidState, reason)
        .with_hint("Reload the changed input or reopen the scene before rendering.")
}

/// What the path holds now. Only a regular file (or a directory for a cache)
/// is a stamp; anything unreadable is never blessed.
fn load(path: &Path) -> State {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => dir_stamp(path),
        Ok(meta) if meta.is_file() => match meta.modified() {
            Ok(mtime) => State::Loaded(Stamp {
                len: meta.len(),
                mtime,
            }),
            Err(_) => State::Unverified,
        },
        Ok(_) => State::Unverified,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::Absent,
        Err(_) => State::Unverified,
    }
}

/// A geometry-nodes bake may split metadata and blobs into subfolders.
/// Fail closed on links, unreadable entries, or an unbounded walk.
fn dir_stamp(path: &Path) -> State {
    fn walk(
        base: &Path,
        path: &Path,
        out: &mut Vec<(OsString, Stamp)>,
        depth: usize,
    ) -> Option<()> {
        if depth > 16 {
            return None;
        }
        for entry in std::fs::read_dir(path).ok()? {
            let entry = entry.ok()?;
            if out.len() >= MAX_DIR_ENTRIES || entry.file_type().ok()?.is_symlink() {
                return None;
            }
            let meta = entry.metadata().ok()?;
            let file = entry.path();
            let name = file.strip_prefix(base).ok()?.as_os_str().to_owned();
            out.push((
                name,
                Stamp {
                    len: meta.len(),
                    mtime: meta.modified().ok()?,
                },
            ));
            if meta.is_dir() {
                walk(base, &file, out, depth + 1)?
            }
        }
        Some(())
    }
    let mut stamps = Vec::new();
    if walk(path, path, &mut stamps, 0).is_none() {
        return State::Unverified;
    }
    stamps.sort_by(|a, b| a.0.cmp(&b.0));
    State::Dir(stamps)
}

impl Inputs {
    /// Only the load boundary can introduce a verified path. A later
    /// scan sees file names, but cannot know which bytes Blender read.
    pub fn rebase(&mut self, eng: &BlenderEngine) -> Result<(), CommandError> {
        self.files.clear();
        self.imported(eng)
    }
    pub fn imported(&mut self, eng: &BlenderEngine) -> Result<(), CommandError> {
        self.rescan(eng, true)
    }
    pub fn refresh(&mut self, eng: &BlenderEngine) -> Result<(), CommandError> {
        self.rescan(eng, false)
    }
    fn rescan(&mut self, eng: &BlenderEngine, import: bool) -> Result<(), CommandError> {
        let blend = PathBuf::from(eng.file_path());
        self.inspection_error = Some("Could not resolve external render inputs".into());
        let found = crate::mirror::with_scope(|| {
            scan(&blend).ok_or_else(|| invalid("Could not inspect render inputs"))
        })?;
        self.adopt(blend, found, import);
        self.inspection_error = None;
        Ok(())
    }
    pub fn inspection_error(&self) -> Option<&str> {
        self.inspection_error.as_deref()
    }

    fn adopt(&mut self, blend: PathBuf, found: Found, import: bool) {
        self.blend = (!blend.as_os_str().is_empty()).then_some(blend);
        let mut files = BTreeMap::new();
        let mut labels = BTreeMap::new();
        for (label, path) in found.files.into_iter().chain(found.dirs) {
            let state = self.files.remove(&path).unwrap_or_else(|| {
                if import {
                    load(&path)
                } else {
                    State::Unverified
                }
            });
            labels.entry(path.clone()).or_insert(label);
            files.entry(path).or_insert(state);
        }
        self.files = files;
        self.labels = labels;
        self.unverified = found.unverified;
    }

    /// A program read this file (or this cache directory). Stamp it now so a
    /// later `fs.write` is not blessed by a refresh. Paths are absolute or
    /// start with `//` against the session's .blend; call it when the read
    /// happens, before the program can write the file.
    pub fn loaded(&mut self, path: &Path) {
        let path = self.resolve_loaded(path);
        self.files.insert(path.clone(), load(&path));
    }

    fn resolve_loaded(&self, path: &Path) -> PathBuf {
        let text = path.to_string_lossy();
        let Some(rest) = text.strip_prefix("//") else {
            return normalize(path.to_owned());
        };
        normalize(
            self.blend
                .as_ref()
                .and_then(|blend| blend.parent())
                .unwrap_or(Path::new(""))
                .join(rest),
        )
    }

    /// `Image.reload` re-reads the image now, so its files are loaded again.
    /// Other RNA functions and bulk writes leave the stamps alone.
    pub(crate) fn reloaded(&mut self, h: f64, func: u32) {
        let Some(ty) = crate::mirror::descriptor(h) else {
            return;
        };
        let function = ty["funcs"]
            .get(func as usize)
            .and_then(|f| f.get(0))
            .and_then(|v| v.as_str());
        if ty["name"] != "Image" || function != Some("reload") {
            return;
        }
        let blend = self.blend.clone().unwrap_or_default();
        let Some(image) = text(h, "name_full") else {
            return;
        };
        let Some(found) = crate::mirror::with_scope(|| Ok(scan(&blend)))
            .ok()
            .flatten()
        else {
            return;
        };
        let label = format!("image {image}");
        let adopted: Vec<PathBuf> = found
            .files
            .iter()
            .filter(|(name, _)| *name == label)
            .map(|(_, path)| path.clone())
            .collect();
        self.adopt(blend, found, false);
        for path in adopted {
            self.files.insert(path.clone(), load(&path));
        }
    }

    pub fn verify(&self) -> Result<(), CommandError> {
        if let Some(e) = &self.inspection_error {
            return Err(invalid(e));
        }
        if let Some(label) = self.unverified.first() {
            return Err(invalid(format!("{label}: cannot verify an external input")));
        }
        for (path, state) in &self.files {
            let reason = match state {
                State::Loaded(before) => match std::fs::metadata(path) {
                    Ok(meta) if meta.is_file() => {
                        let now = meta.modified().ok().map(|mtime| Stamp {
                            len: meta.len(),
                            mtime,
                        });
                        match now {
                            Some(now) if now == *before => continue,
                            Some(now) if now.len != before.len => "changed size",
                            Some(_) => "changed modification time",
                            None => "missing or unreadable",
                        }
                    }
                    _ => "missing or unreadable",
                },
                State::Absent => match std::fs::metadata(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    _ => "appeared after the session read its inputs",
                },
                State::Unverified => "unverified file or path change",
                State::Dir(before) => match dir_stamp(path) {
                    State::Dir(now) if now == *before => continue,
                    State::Absent => "cache was removed",
                    State::Dir(_) => "cache changed",
                    _ => "cache is unreadable",
                },
            };
            let label = self
                .labels
                .get(path)
                .map(String::as_str)
                .unwrap_or_default();
            let name = if label.is_empty() {
                path.display().to_string()
            } else {
                format!("{label}: {}", path.display())
            };
            return Err(invalid(format!("{name}: {reason}"))
                .with_details(json!({"inputs":[{"path":path,"reason":reason,"id":label}]})));
        }
        Ok(())
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.keys().map(PathBuf::as_path)
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.unverified.is_empty()
    }
}

// --------------------------------------------------------------------------- //
// The dependency walk
// --------------------------------------------------------------------------- //

#[derive(Default)]
struct Found {
    files: Vec<(String, PathBuf)>,
    dirs: Vec<(String, PathBuf)>,
    unverified: BTreeSet<String>,
}

impl Found {
    fn file(&mut self, label: &str, path: PathBuf) {
        self.files.push((label.to_owned(), path));
    }
    fn dir(&mut self, label: &str, path: PathBuf) {
        self.dirs.push((label.to_owned(), path));
    }
    fn unknown(&mut self, label: impl Into<String>) {
        self.unverified.insert(label.into());
    }
}

/// Every external file a render can read: images (file, sequence, movie and
/// UDIM tiles), volumes, Alembic/USD caches, fonts, movie clips, sounds,
/// linked libraries, mesh caches, IES/OSL files, sequencer media, disk point
/// caches and geometry-node disk bakes. Packed data is session data, not a
/// file the renderer reads.
fn scan(blend: &Path) -> Option<Found> {
    let data = rna::root(0).ok()?;
    let mut found = Found::default();
    scan_libraries(&mut found, data, blend);
    scan_images(&mut found, data, blend);
    for (collection, kind) in [
        ("volumes", "volume"),
        ("cache_files", "cache"),
        ("fonts", "font"),
        ("movieclips", "movie clip"),
        ("sounds", "sound"),
    ] {
        scan_files(&mut found, data, blend, collection, kind)
    }
    scan_objects(&mut found, data, blend);
    scan_scenes(&mut found, data, blend);
    scan_node_trees(&mut found, data, blend);
    Some(found)
}

fn scan_libraries(found: &mut Found, data: f64, blend: &Path) {
    let Some(libraries) = items(data, "libraries") else {
        return found.unknown("libraries");
    };
    for library in libraries {
        let Some(name) = text(library, "name") else {
            found.unknown("library (unreadable)");
            continue;
        };
        if pointer(library, "packed_file").flatten().is_some() {
            continue;
        }
        let label = format!("library {name}");
        match library_file(library, blend, 0) {
            Some(path) => found.file(&label, path),
            None => found.unknown(label),
        }
    }
}

fn scan_images(found: &mut Found, data: f64, blend: &Path) {
    let Some(images) = items(data, "images") else {
        return found.unknown("images");
    };
    for image in images {
        let Some(name) = text(image, "name_full") else {
            found.unknown("image (unreadable)");
            continue;
        };
        let label = format!("image {name}");
        let Some(source) = text(image, "source") else {
            found.unknown(label);
            continue;
        };
        let (base, linked_packed) = origin(image, blend);
        if linked_packed {
            continue;
        }
        match source.as_str() {
            "GENERATED" | "VIEWER" => {}
            "TILED" => scan_udim(found, image, &label, &base),
            "FILE" | "SEQUENCE" | "MOVIE" => scan_image_file(found, image, &label, &base, &source),
            _ => found.unknown(format!("{label}: source {source}")),
        }
    }
}

fn scan_image_file(found: &mut Found, image: f64, label: &str, base: &Path, source: &str) {
    let Some(raw) = text(image, "filepath") else {
        found.unknown(label);
        return;
    };
    if raw.is_empty() {
        return;
    }
    let packed_files = items(image, "packed_files").unwrap_or_default();
    if (source == "FILE" && !packed_files.is_empty())
        || (packed_files.is_empty() && pointer(image, "packed_file").flatten().is_some())
    {
        return;
    }
    let packed: BTreeSet<PathBuf> = packed_files
        .iter()
        .filter_map(|packed| resolve(&text(*packed, "filepath")?, base))
        .collect();
    let frames = match source {
        "SEQUENCE" => int(image, "frame_duration").unwrap_or(1),
        _ => 0,
    };
    match expand(&raw, base, frames) {
        Some(paths) => {
            for path in paths {
                if !packed.contains(&path) {
                    found.file(label, path);
                }
            }
        }
        None => found.unknown(format!("{label} ({raw})")),
    }
}

/// A UDIM's `filepath` is the tile pattern and `tiles` lists the loaded tile
/// numbers; `packed_files` names the tiles that are already session data.
fn scan_udim(found: &mut Found, image: f64, label: &str, base: &Path) {
    let Some(raw) = text(image, "filepath") else {
        found.unknown(label);
        return;
    };
    if raw.is_empty() {
        return;
    }
    let packed_files = items(image, "packed_files").unwrap_or_default();
    if packed_files.is_empty() && pointer(image, "packed_file").flatten().is_some() {
        return;
    }
    let packed: BTreeSet<i64> = packed_files
        .iter()
        .filter_map(|packed| int(*packed, "tile_number"))
        .collect();
    let Some(tiles) = items(image, "tiles") else {
        return found.unknown(label);
    };
    if !raw.contains("<UDIM>") && !raw.contains("<UVTILE>") && tiles.len() > 1 {
        return found.unknown(label);
    }
    for tile in tiles {
        let Some(number) = int(tile, "number") else {
            found.unknown(label);
            return;
        };
        if packed.contains(&number) {
            continue;
        }
        let uv = number - 1001;
        let tile_path = raw
            .replace("<UDIM>", &number.to_string())
            .replace("<UVTILE>", &format!("u{}_v{}", uv % 10 + 1, uv / 10 + 1));
        if let Some(path) = resolve(&tile_path, base) {
            found.file(label, path);
        }
    }
}

fn scan_files(found: &mut Found, data: f64, blend: &Path, collection: &'static str, kind: &str) {
    let Some(entries) = items(data, collection) else {
        return found.unknown(collection);
    };
    for id in entries {
        let Some(name) = text(id, "name") else {
            found.unknown(kind);
            continue;
        };
        let label = format!("{kind} {name}");
        let (base, linked_packed) = origin(id, blend);
        if linked_packed || pointer(id, "packed_file").flatten().is_some() {
            continue;
        }
        let Some(raw) = text(id, "filepath") else {
            found.unknown(label);
            continue;
        };
        if raw.is_empty() || raw == "<builtin>" {
            continue;
        }
        let frames = if flag(id, "is_sequence") == Some(true)
            || text(id, "source").as_deref() == Some("SEQUENCE")
        {
            int(id, "frame_duration").unwrap_or(1)
        } else {
            0
        };
        match expand(&raw, &base, frames) {
            Some(paths) => {
                for path in paths {
                    found.file(&label, path)
                }
            }
            None => found.unknown(label),
        }
    }
}

fn scan_objects(found: &mut Found, data: f64, blend: &Path) {
    let Some(objects) = items(data, "objects") else {
        return found.unknown("objects");
    };
    for object in objects {
        let Some(modifiers) = items(object, "modifiers") else {
            return found.unknown("modifiers");
        };
        if modifiers.is_empty() {
            continue;
        }
        // Most objects carry modifiers that name no file; read the name and
        // the library base only once a cache, bake or point cache is found.
        let relevant: Vec<f64> = modifiers
            .into_iter()
            .filter(|modifier| {
                matches!(
                    text(*modifier, "type").as_deref(),
                    Some(
                        "MESH_CACHE"
                            | "NODES"
                            | "CLOTH"
                            | "SOFT_BODY"
                            | "PARTICLE_SYSTEM"
                            | "DYNAMIC_PAINT"
                    )
                )
            })
            .collect();
        if relevant.is_empty() {
            continue;
        }
        let name = text(object, "name").unwrap_or_default();
        let (base, linked_packed) = origin(object, blend);
        if linked_packed {
            continue;
        }
        for modifier in relevant {
            let Some(kind) = text(modifier, "type") else {
                found.unknown(format!("object {name} modifier (unreadable)"));
                continue;
            };
            let label = format!("object {name} {kind} modifier");
            match kind.as_str() {
                "MESH_CACHE" => scan_mesh_cache(found, modifier, &label, &base),
                "NODES" => scan_bakes(found, modifier, &label, &base),
                "CLOTH" | "SOFT_BODY" => {
                    if let Some(cache) = pointer(modifier, "point_cache").flatten() {
                        scan_point_cache(found, cache, &label, &base);
                    }
                }
                "PARTICLE_SYSTEM" => {
                    if let Some(system) = pointer(modifier, "particle_system").flatten()
                        && let Some(cache) = pointer(system, "point_cache").flatten()
                    {
                        scan_point_cache(found, cache, &label, &base);
                    }
                }
                "DYNAMIC_PAINT" => {
                    if let Some(settings) = pointer(modifier, "canvas_settings").flatten() {
                        let Some(surfaces) = items(settings, "canvas_surfaces") else {
                            found.unknown(label);
                            continue;
                        };
                        for surface in surfaces {
                            if let Some(cache) = pointer(surface, "point_cache").flatten() {
                                scan_point_cache(found, cache, &label, &base)
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn scan_mesh_cache(found: &mut Found, modifier: f64, label: &str, base: &Path) {
    let Some(raw) = text(modifier, "filepath") else {
        found.unknown(label);
        return;
    };
    if raw.is_empty() {
        return;
    }
    match expand(&raw, base, 0) {
        Some(paths) => {
            for path in paths {
                found.file(label, path);
            }
        }
        None => found.unknown(label),
    }
}

/// Geometry-node bakes live in the .blend unless the bake target is the disk;
/// a disk bake reads its directory at render time.
fn scan_bakes(found: &mut Found, modifier: f64, label: &str, base: &Path) {
    let bakes = items(modifier, "bakes").unwrap_or_default();
    if bakes.is_empty() {
        return;
    }
    let default_directory = text(modifier, "bake_directory").unwrap_or_default();
    for bake in bakes {
        let disk = match text(bake, "bake_target").as_deref() {
            Some("DISK") => true,
            Some("PACKED") => false,
            _ => text(modifier, "bake_target").as_deref() == Some("DISK"),
        };
        if !disk {
            continue;
        }
        let directory = if flag(bake, "use_custom_path").unwrap_or(false) {
            text(bake, "directory").unwrap_or_default()
        } else {
            default_directory.clone()
        };
        if directory.is_empty() {
            found.unknown(format!("{label} (disk bake with no directory)"));
            continue;
        }
        match resolve(&directory, base) {
            Some(path) => found.dir(label, path),
            None => found.unknown(label),
        }
    }
}

fn scan_point_cache(found: &mut Found, cache: f64, label: &str, base: &Path) {
    if !flag(cache, "use_disk_cache").unwrap_or(false) {
        return;
    }
    let raw = text(cache, "filepath").unwrap_or_default();
    let path = if raw.is_empty() {
        let (Some(directory), Some(stem)) = (base.parent(), base.file_stem()) else {
            found.unknown(format!("{label} (disk cache with no path)"));
            return;
        };
        directory.join(format!("blendcache_{}", stem.to_string_lossy()))
    } else {
        match resolve(&raw, base) {
            Some(path) => path,
            None => {
                found.unknown(label);
                return;
            }
        }
    };
    found.dir(label, path);
}

fn scan_scenes(found: &mut Found, data: f64, blend: &Path) {
    for scene in items(data, "scenes").unwrap_or_default() {
        let Some(name) = text(scene, "name") else {
            continue;
        };
        let (base, linked_packed) = origin(scene, blend);
        if linked_packed {
            continue;
        }
        if let Some(world) = pointer(scene, "rigidbody_world").flatten()
            && let Some(cache) = pointer(world, "point_cache").flatten()
        {
            scan_point_cache(
                found,
                cache,
                &format!("scene {name} rigid body cache"),
                &base,
            );
        }
        if let Some(editor) = pointer(scene, "sequence_editor").flatten() {
            scan_strips(found, editor, &format!("scene {name} strip"), &base, 0);
        }
    }
}

fn scan_strips(found: &mut Found, holder: f64, label: &str, base: &Path, depth: usize) {
    if depth > 16 {
        found.unknown(format!("{label} (nested)"));
        return;
    }
    let Some(strips) = items(holder, "strips") else {
        return found.unknown(label);
    };
    for strip in strips {
        let Some(kind) = text(strip, "type") else {
            found.unknown(label);
            continue;
        };
        match kind.as_str() {
            "MOVIE" => {
                if let Some(raw) = text(strip, "filepath")
                    && !raw.is_empty()
                {
                    match resolve(&raw, base) {
                        Some(path) => found.file(label, path),
                        None => found.unknown(label),
                    }
                }
            }
            "IMAGE" => {
                let directory = text(strip, "directory").unwrap_or_default();
                for element in items(strip, "elements").unwrap_or_default() {
                    let Some(name) = text(element, "filename") else {
                        continue;
                    };
                    if name.is_empty() {
                        continue;
                    }
                    let path = Path::new(&directory).join(name);
                    if let Some(path) = resolve(&path.to_string_lossy(), base) {
                        found.file(label, path);
                    }
                }
            }
            "META" => scan_strips(found, strip, label, base, depth + 1),
            _ => {}
        }
    }
}

fn scan_node_trees(found: &mut Found, data: f64, blend: &Path) {
    for (kind, collection) in [
        ("material", "materials"),
        ("world", "worlds"),
        ("light", "lights"),
    ] {
        for id in items(data, collection).unwrap_or_default() {
            let Some(name) = text(id, "name") else {
                continue;
            };
            if !used(id) || !flag(id, "use_nodes").unwrap_or(true) {
                continue;
            }
            let (base, linked_packed) = origin(id, blend);
            if linked_packed {
                continue;
            }
            if let Some(tree) = pointer(id, "node_tree").flatten() {
                scan_nodes(found, tree, &format!("{kind} {name}"), &base);
            }
        }
    }
    for group in items(data, "node_groups").unwrap_or_default() {
        if !used(group) {
            continue;
        }
        let Some(name) = text(group, "name") else {
            continue;
        };
        let (base, linked_packed) = origin(group, blend);
        if linked_packed {
            continue;
        }
        scan_nodes(found, group, &format!("node group {name}"), &base);
    }
}

fn scan_nodes(found: &mut Found, tree: f64, label: &str, base: &Path) {
    let Some(nodes) = items(tree, "nodes") else {
        return found.unknown(label);
    };
    for node in nodes {
        let Some(kind) = text(node, "bl_idname") else {
            found.unknown(format!("{label} node (unreadable)"));
            continue;
        };
        // An internal IES/OSL node holds a Text datablock, which the .blend
        // carries; only EXTERNAL reads the file again.
        let external = matches!(kind.as_str(), "ShaderNodeTexIES" | "ShaderNodeScript")
            && text(node, "mode").as_deref() == Some("EXTERNAL");
        if !external {
            continue;
        }
        let raw = text(node, "filepath").unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        match resolve(&raw, base) {
            Some(path) => found.file(&format!("{label} {kind}"), path),
            None => found.unknown(label),
        }
    }
}

/// The files a name can read: the numbered frames it names plus the existing
/// files that match its `#` pattern, so a sequence starting at frame 100 is
/// still stamped. `frames` is the sequence length, 0 for a single file.
fn expand(raw: &str, base: &Path, frames: i64) -> Option<Vec<PathBuf>> {
    let path = resolve(raw, base)?;
    let text = path.to_string_lossy();
    if frames > MAX_PATTERN_FILES as i64 {
        return None;
    }
    let (hash, digits, first) = if let Some(hash) = text.find('#') {
        (
            hash,
            text[hash..].chars().take_while(|c| *c == '#').count(),
            1,
        )
    } else if frames > 0 {
        // Most Blender sequences name an actual numbered frame, not a
        // template (smoke.0100.vdb or diffuse_0001.png).
        let stem = path.file_stem()?.to_str()?;
        let digits = stem.bytes().rev().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let offset = stem.len() - digits;
        (
            text.rfind(stem)? + offset,
            digits,
            stem[offset..].parse::<i64>().ok()?,
        )
    } else {
        return Some(vec![path]);
    };
    if digits > 18 {
        return None;
    }
    let prefix = &text[..hash];
    let suffix = &text[hash + digits..];
    let directory = path.parent().unwrap_or(Path::new("."));
    let stem = prefix.rsplit(std::path::is_separator).next()?;
    let mut paths = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(stem) || !name.ends_with(suffix) {
                continue;
            }
            if name.len() < stem.len() + suffix.len() {
                continue;
            }
            let middle = &name[stem.len()..name.len() - suffix.len()];
            if !middle.is_empty() && middle.bytes().all(|b| b.is_ascii_digit()) {
                paths.insert(directory.join(&name));
                if paths.len() > MAX_PATTERN_FILES {
                    return None;
                }
            }
        }
    }
    for frame in first..first.checked_add(frames.max(0))? {
        paths.insert(PathBuf::from(format!(
            "{prefix}{frame:0width$}{suffix}",
            width = digits
        )));
    }
    (paths.len() <= MAX_PATTERN_FILES).then(|| paths.into_iter().collect())
}

// --------------------------------------------------------------------------- //
// RNA helpers
// --------------------------------------------------------------------------- //

/// RNA property indices never change for a type; a linear scan of the type's
/// property names per read is what made a thousand-object walk slow.
fn prop_cached(h: f64, name: &'static str) -> Option<u32> {
    thread_local! {
        static PROPS: std::cell::RefCell<BTreeMap<(u32, &'static str), Option<u32>>> =
            const { std::cell::RefCell::new(BTreeMap::new()) };
    }
    let kind = (h as u64 % 65536) as u32;
    PROPS.with_borrow_mut(|cache| *cache.entry((kind, name)).or_insert_with(|| prop(h, name)))
}
fn read(h: f64, key: &'static str) -> Option<rna::Value> {
    rna::get(h, prop_cached(h, key)?).ok()
}
fn text(h: f64, key: &'static str) -> Option<String> {
    Some(read(h, key)?.text().into_owned())
}
fn int(h: f64, key: &'static str) -> Option<i64> {
    let value = read(h, key)?;
    matches!(value.tag, rna::NUMBER | rna::BOOL).then_some(value.num as i64)
}
fn flag(h: f64, key: &'static str) -> Option<bool> {
    Some(int(h, key)? != 0)
}
/// `Some(None)` is a null pointer, `None` a property this type does not have.
fn pointer(h: f64, key: &'static str) -> Option<Option<f64>> {
    let value = read(h, key)?;
    Some((value.tag == rna::HANDLE).then_some(value.num))
}
fn items(h: f64, kind: &'static str) -> Option<Vec<f64>> {
    rna::coll_items(read(h, kind)?.num, |items| items.to_vec()).ok()
}
/// An ID nothing references is not evaluated, so its files are not inputs.
fn used(h: f64) -> bool {
    int(h, "users").is_none_or(|users| users > 0)
}

/// The .blend that an ID's relative paths resolve against: its library's file,
/// or the session's own file.
fn origin(id: f64, blend: &Path) -> (PathBuf, bool) {
    let Some(library) = pointer(id, "library").flatten() else {
        return (blend.to_owned(), false);
    };
    let packed = pointer(library, "packed_file").flatten().is_some();
    match library_file(library, blend, 0) {
        Some(file) => (file, packed),
        None => (blend.to_owned(), packed),
    }
}

fn library_file(library: f64, blend: &Path, depth: usize) -> Option<PathBuf> {
    if depth > 64 {
        return None;
    }
    let parent = match pointer(library, "parent")? {
        Some(parent) => library_file(parent, blend, depth + 1)?,
        None => blend.to_owned(),
    };
    resolve(&text(library, "filepath")?, &parent)
}

fn resolve(raw: &str, base: &Path) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    let path = match raw.strip_prefix("//") {
        Some(rest) => base.parent().unwrap_or(Path::new("")).join(rest),
        None => PathBuf::from(raw),
    };
    Some(normalize(path))
}

/// Lexically remove `.` and `..` so one file has one path across scans (a save
/// may rewrite a path as relative through its parent).
fn normalize(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(name)) if name != ".." => {
                    out.pop();
                }
                _ => {
                    if !out.has_root() {
                        out.push("..");
                    }
                }
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}
