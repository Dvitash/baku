//! export_anim.bvh: the HIERARCHY/MOTION writer, ported from export_bvh.py.
//!
//! Bone order, channel order, euler continuity and number formatting follow the Python writer
//! exactly; `Matrix.to_euler(order, prev_euler)` uses the same single-precision blenlib maths as
//! the importer (see the module above).
//!
//! The file is streamed through a `BufWriter` into a temporary file and renamed on success, bone
//! names are sanitized into single BVH tokens, the hierarchy depth and frame×bone count are
//! bounded, and the scene's frame/subframe are restored when the export ends.

use super::{
    EulOrder, Mat4, check_keys, enum_value, mat3_to_euler, mat4_from_array, mat4_invert, mat4_mul,
    mat4_to_mat3, mat4_to_translation, mat4_translation, opt_bool, opt_float, opt_int, opt_string,
};
use crate::handlers::asset::scene::{Handles, rna::R};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

const EXPORT_ROTATE_MODES: &[&str] = &["NATIVE", "XYZ", "XZY", "YXZ", "YZX", "ZXY", "ZYX"];

/// The rotation order a pose bone's mode writes: anything that is not an XYZ permutation is
/// written as XYZ, as `ensure_rot_order`.
fn ensure_rot_order(mode: &str) -> String {
    let mut letters: Vec<char> = mode.chars().collect();
    letters.sort_unstable();
    if letters != ['X', 'Y', 'Z'] {
        "XYZ".to_string()
    } else {
        mode.to_string()
    }
}

fn order_permutation(order: &str) -> [usize; 3] {
    match order {
        "XZY" => [0, 2, 1],
        "YXZ" => [1, 0, 2],
        "YZX" => [1, 2, 0],
        "ZXY" => [2, 0, 1],
        "ZYX" => [2, 1, 0],
        _ => [0, 1, 2],
    }
}

/// The facts about one armature bone the writer needs, read once per export.
struct Bone {
    /// The sanitized name written to the file.
    name: String,
    /// Blender's own bone name, used to look the pose bone up.
    pose_name: String,
    parent: Option<String>,
    head_local: [f32; 3],
    tail_local: [f32; 3],
    head: [f32; 3],
    use_connect: bool,
    matrix_local: Mat4,
    rotation_mode: String,
}

/// A bone as the motion loop decorates it: rest matrices and the euler continuity state.
struct Decorated {
    name: String,
    pose_bone: R,
    parent: Option<usize>,
    head_local: [f32; 3],
    head: [f32; 3],
    rest_arm_mat: Mat4,
    rest_arm_imat: Mat4,
    pose_mat: Mat4,
    pose_imat: Mat4,
    prev_euler: [f32; 3],
    skip_position: bool,
    rotation: [usize; 3],
    order: EulOrder,
}

fn read_vec3(bone: R, key: &str) -> Result<[f32; 3], String> {
    let values = bone.array(key)?;
    let values: [f32; 3] = values
        .try_into()
        .map_err(|values: Vec<f32>| format!("{key}: expected 3 numbers, got {}", values.len()))?;
    Ok(values)
}

fn read_mat4(bone: R, key: &str) -> Result<Mat4, String> {
    Ok(mat4_from_array(&bone.array(key)?))
}

/// The deepest bone hierarchy the writer walks; deeper armatures are rejected instead of
/// recursing natively without bound.
const MAX_NODE_DEPTH: usize = 512;

/// The most (frame, bone) motion entries one export may write, bounding both the walk and the
/// output size.
const MAX_EXPORT_MOTION_ENTRIES: u64 = 10_000_000;

/// Writes formatted text to a file, turning an I/O error into the operator's error string.
macro_rules! bvh_write {
    ($writer:expr, $($arg:tt)*) => {
        $writer.format(format_args!($($arg)*))?
    };
}

/// A buffered BVH file writer that reports its path on failure.
struct BvhWriter<W: Write> {
    inner: W,
    path: String,
}

impl<W: Write> BvhWriter<W> {
    fn text(&mut self, text: &str) -> Result<(), String> {
        self.inner
            .write_all(text.as_bytes())
            .map_err(|error| self.error(error))
    }

    fn format(&mut self, args: std::fmt::Arguments<'_>) -> Result<(), String> {
        self.inner
            .write_fmt(args)
            .map_err(|error| self.error(error))
    }

    fn error(&self, error: std::io::Error) -> String {
        format!("cannot write '{}': {error}", self.path)
    }

    /// Flushes the buffer explicitly so a full disk is reported instead of silently dropped when
    /// the writer is dropped.
    fn finish(mut self) -> Result<(), String> {
        self.inner
            .flush()
            .map_err(|error| format!("cannot write '{}': {error}", self.path))
    }
}

/// A partially written export: unless it is committed, dropping it removes the temporary file so
/// a failed export never leaves a truncated BVH behind (and never overwrites the target).
struct TempOutput {
    path: PathBuf,
    committed: bool,
}

impl TempOutput {
    fn create(target: &Path) -> Result<(std::fs::File, Self), String> {
        let parent = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create '{}': {error}", parent.display()))?;
        let base = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "export.bvh".to_string());
        for attempt in 0..100 {
            let path = parent.join(format!(".{base}.{}.{attempt}.tmp", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok((
                        file,
                        Self {
                            path,
                            committed: false,
                        },
                    ));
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
        Err(format!(
            "cannot create a temporary file next to '{}'",
            target.display()
        ))
    }

    fn commit(mut self, target: &Path) -> Result<(), String> {
        match std::fs::rename(&self.path, target) {
            Ok(()) => {
                self.committed = true;
                Ok(())
            }
            Err(error) => {
                // The message promises the export is still at `path`: keep it. Deleting it in
                // `Drop` would destroy the only complete copy after a failed rename.
                self.committed = true;
                Err(format!(
                    "cannot replace '{}': {error} (the export is in '{}')",
                    target.display(),
                    self.path.display()
                ))
            }
        }
    }
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The scene's current frame and subframe, restored when the export ends however it ends.
struct FrameGuard {
    scene: R,
    frame: i32,
    subframe: f32,
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        let _ = self.scene.frame_set(self.frame, self.subframe);
    }
}

/// A bone name as one BVH token: whitespace (newlines included) would split the name and corrupt
/// the hierarchy. Names that collide after sanitizing get a numeric suffix so the hierarchy
/// stays unambiguous.
fn sanitize_bone_names(names: Vec<String>) -> Result<Vec<String>, String> {
    let mut seen: HashSet<String> = HashSet::with_capacity(names.len());
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let base: String = name
            .chars()
            .map(|character| {
                if character.is_whitespace() {
                    '_'
                } else {
                    character
                }
            })
            .collect();
        if base.is_empty() {
            return Err("an armature bone has an empty name".into());
        }
        let mut candidate = base.clone();
        let mut index = 1;
        while !seen.insert(candidate.clone()) {
            candidate = format!("{base}.{index:03}");
            index += 1;
        }
        out.push(candidate);
    }
    Ok(out)
}

/// \`write_armature\`: write the hierarchy and motion of \`obj\`'s armature.
#[allow(clippy::too_many_arguments)]
fn write_armature(
    engine: &BlenderEngine,
    obj: R,
    filepath: &str,
    frame_start: i32,
    frame_end: i32,
    global_scale: f64,
    rotate_mode: &str,
    root_transform_only: bool,
    sort_children_by_names: bool,
) -> Result<Value, String> {
    let arm = obj.ptr("data")?;
    let arm_bones = arm.ptr("bones")?;
    let pose_bones = obj.ptr("pose")?.ptr("bones")?;

    let mut infos: Vec<Bone> = Vec::new();
    for bone in arm_bones.items()? {
        let name = bone.string("name")?;
        let parent = bone
            .opt("parent")?
            .map(|parent| parent.string("name"))
            .transpose()?;
        let pose_bone = pose_bones
            .named(&name)?
            .ok_or_else(|| format!("missing pose bone '{name}'"))?;
        infos.push(Bone {
            name: name.clone(),
            pose_name: name,
            parent,
            head_local: read_vec3(bone, "head_local")?,
            tail_local: read_vec3(bone, "tail_local")?,
            head: read_vec3(bone, "head")?,
            use_connect: bone.boolean("use_connect")?,
            matrix_local: read_mat4(bone, "matrix_local")?,
            rotation_mode: pose_bone.string("rotation_mode")?,
        });
    }
    // The BVH writes sanitized names; Blender's own names (unique per armature) are still needed
    // to look pose bones up, so both are kept.
    let output_names = sanitize_bone_names(infos.iter().map(|bone| bone.name.clone()).collect())?;
    let remap: HashMap<String, String> = infos
        .iter()
        .map(|bone| bone.name.clone())
        .zip(output_names.iter().cloned())
        .collect();
    for (info, output) in infos.iter_mut().zip(output_names) {
        info.name = output;
    }
    for info in &mut infos {
        if let Some(parent) = &info.parent {
            let mapped = remap.get(parent).cloned().ok_or_else(|| {
                format!("bone '{parent}' has a parent that is not in the armature")
            })?;
            info.parent = Some(mapped);
        }
    }
    let by_name: HashMap<String, usize> = infos
        .iter()
        .enumerate()
        .map(|(index, bone)| (bone.name.clone(), index))
        .collect();

    // The frame range and the motion budget are validated before the file or the scene is
    // touched.
    let frame_count = i64::from(frame_end)
        .checked_sub(i64::from(frame_start))
        .and_then(|delta| delta.checked_add(1))
        .filter(|count| *count > 0)
        .ok_or_else(|| {
            format!(
                "invalid frame range: frame_end ({frame_end}) is before frame_start ({frame_start})"
            )
        })?;
    if (frame_count as u64).saturating_mul(infos.len() as u64) > MAX_EXPORT_MOTION_ENTRIES {
        return Err(format!(
            "exporting {frame_count} frames for {} bones exceeds the {MAX_EXPORT_MOTION_ENTRIES} motion entry limit",
            infos.len()
        ));
    }

    // Children by parent name ("" for the roots), in bone creation order.
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    children.insert(String::new(), Vec::new());
    for bone in &infos {
        children.insert(bone.name.clone(), Vec::new());
    }
    for bone in &infos {
        let key = bone.parent.clone().unwrap_or_default();
        children.entry(key).or_default().push(bone.name.clone());
    }
    if sort_children_by_names {
        for list in children.values_mut() {
            list.sort();
        }
    }

    let mut serialized: Vec<String> = Vec::new();
    let mut node_locations: HashMap<String, [f32; 3]> = HashMap::new();
    let _ = engine;

    let (temp_file, temp) = TempOutput::create(Path::new(filepath))?;
    let mut writer = BvhWriter {
        inner: BufWriter::new(temp_file),
        path: filepath.to_string(),
    };
    writer.text("HIERARCHY\n")?;

    #[allow(clippy::too_many_arguments)]
    fn write_node<W: Write>(
        name: &str,
        depth: usize,
        writer: &mut BvhWriter<W>,
        children: &HashMap<String, Vec<String>>,
        by_name: &HashMap<String, usize>,
        infos: &[Bone],
        serialized: &mut Vec<String>,
        node_locations: &mut HashMap<String, [f32; 3]>,
        global_scale: f64,
        rotate_mode: &str,
        root_transform_only: bool,
    ) -> Result<(), String> {
        if depth > MAX_NODE_DEPTH {
            return Err(format!(
                "the bone hierarchy nests deeper than the {MAX_NODE_DEPTH} level limit"
            ));
        }
        let info = &infos[by_name[name]];
        let indent_str = "\t".repeat(depth);
        let loc = info.head_local;
        node_locations.insert(name.to_string(), loc);
        let order = if rotate_mode == "NATIVE" {
            ensure_rot_order(&info.rotation_mode)
        } else {
            rotate_mode.to_string()
        };
        let loc = match &info.parent {
            Some(parent) => {
                let parent_loc = node_locations[parent];
                [
                    loc[0] - parent_loc[0],
                    loc[1] - parent_loc[1],
                    loc[2] - parent_loc[2],
                ]
            }
            None => loc,
        };
        if depth > 0 {
            bvh_write!(writer, "{indent_str}JOINT {name}\n");
        } else {
            bvh_write!(writer, "{indent_str}ROOT {name}\n");
        }
        bvh_write!(writer, "{indent_str}{{\n");
        let scale = global_scale as f32;
        bvh_write!(
            writer,
            "{indent_str}\tOFFSET {:.6} {:.6} {:.6}\n",
            (loc[0] * scale) as f64,
            (loc[1] * scale) as f64,
            (loc[2] * scale) as f64
        );
        let rotations: String = order
            .chars()
            .map(|axis| format!("{axis}rotation"))
            .collect::<Vec<_>>()
            .join(" ");
        if (info.use_connect || root_transform_only) && info.parent.is_some() {
            bvh_write!(writer, "{indent_str}\tCHANNELS 3 {rotations}\n");
        } else {
            bvh_write!(
                writer,
                "{indent_str}\tCHANNELS 6 Xposition Yposition Zposition {rotations}\n"
            );
        }
        let my_children = &children[name];
        if !my_children.is_empty() {
            for child in my_children {
                serialized.push(child.clone());
                write_node(
                    child,
                    depth + 1,
                    writer,
                    children,
                    by_name,
                    infos,
                    serialized,
                    node_locations,
                    global_scale,
                    rotate_mode,
                    root_transform_only,
                )?;
            }
        } else {
            let node_loc = node_locations[name];
            let tail = info.tail_local;
            bvh_write!(writer, "{indent_str}\tEnd Site\n");
            bvh_write!(writer, "{indent_str}\t{{\n");
            bvh_write!(
                writer,
                "{indent_str}\t\tOFFSET {:.6} {:.6} {:.6}\n",
                ((tail[0] - node_loc[0]) * scale) as f64,
                ((tail[1] - node_loc[1]) * scale) as f64,
                ((tail[2] - node_loc[2]) * scale) as f64
            );
            bvh_write!(writer, "{indent_str}\t}}\n");
        }
        bvh_write!(writer, "{indent_str}}}\n");
        Ok(())
    }

    let roots = &children[""];
    if roots.len() == 1 {
        let key = roots[0].clone();
        serialized.push(key.clone());
        write_node(
            &key,
            0,
            &mut writer,
            &children,
            &by_name,
            &infos,
            &mut serialized,
            &mut node_locations,
            global_scale,
            rotate_mode,
            root_transform_only,
        )?;
    } else {
        // A dummy parent node, named so no bone uses the name.
        let mut index = 0usize;
        let mut key = format!("__{index}");
        while children.contains_key(&key) {
            index += 1;
            key = format!("__{index}");
        }
        bvh_write!(writer, "ROOT {key}\n");
        bvh_write!(writer, "{{\n");
        bvh_write!(writer, "\tOFFSET 0.0 0.0 0.0\n");
        bvh_write!(writer, "\tCHANNELS 0\n");
        for child in roots {
            serialized.push(child.clone());
            write_node(
                child,
                1,
                &mut writer,
                &children,
                &by_name,
                &infos,
                &mut serialized,
                &mut node_locations,
                global_scale,
                rotate_mode,
                root_transform_only,
            )?;
        }
        bvh_write!(writer, "}}\n");
    }

    let mut decorated: Vec<Decorated> = Vec::with_capacity(serialized.len());
    for name in &serialized {
        let info = &infos[by_name[name.as_str()]];
        let order = if rotate_mode == "NATIVE" {
            ensure_rot_order(&info.rotation_mode)
        } else {
            rotate_mode.to_string()
        };
        // The matrix is decomposed in the reverse order (stock's rot_order_str_reverse) and
        // the components are written in the forward order's axis sequence.
        let reversed: String = order.chars().rev().collect();
        let eul_order = EulOrder::parse(&reversed)
            .ok_or_else(|| format!("invalid rotation order '{order}'"))?;
        let rest_arm_imat = mat4_invert(&info.matrix_local)
            .ok_or_else(|| format!("bone '{name}' has a degenerate rest matrix"))?;
        let pose_bone = pose_bones
            .named(&info.pose_name)?
            .ok_or_else(|| format!("missing pose bone '{}'", info.pose_name))?;
        let pose_mat = read_mat4(pose_bone, "matrix")?;
        let pose_imat = mat4_invert(&pose_mat)
            .ok_or_else(|| format!("bone '{name}' has a degenerate pose matrix"))?;
        decorated.push(Decorated {
            name: name.clone(),
            pose_bone,
            parent: None,
            head_local: info.head_local,
            head: info.head,
            rest_arm_mat: info.matrix_local,
            rest_arm_imat,
            pose_mat,
            pose_imat,
            prev_euler: [0.0; 3],
            skip_position: (info.use_connect || root_transform_only) && info.parent.is_some(),
            rotation: order_permutation(&order),
            order: eul_order,
        });
    }
    let decorated_by_name: HashMap<String, usize> = decorated
        .iter()
        .enumerate()
        .map(|(index, bone)| (bone.name.clone(), index))
        .collect();
    for index in 0..decorated.len() {
        if let Some(parent) = &infos[by_name[decorated[index].name.as_str()]].parent {
            decorated[index].parent = decorated_by_name.get(parent.as_str()).copied();
        }
    }

    let scene = R::context()?.ptr("scene")?;
    let frame = FrameGuard {
        scene,
        frame: scene.int("frame_current")?,
        subframe: scene.num("frame_subframe")?,
    };
    let render = scene.ptr("render")?;
    let fps = render.num("fps")? as f64;
    let fps_base = render.num("fps_base")? as f64;
    writer.text("MOTION\n")?;
    bvh_write!(writer, "Frames: {frame_count}\n");
    let frame_time = 1.0 / (fps / fps_base);
    if !frame_time.is_finite() {
        return Err("the scene frame rate is not usable for a BVH export".into());
    }
    bvh_write!(writer, "Frame Time: {:.6}\n", frame_time);

    let scale = global_scale as f32;
    for frame_number in frame_start..=frame_end {
        scene.frame_set(frame_number, 0.0)?;
        // The pose bone handles are resolved once: bpy's exporter reuses its PoseBone objects,
        // and one lookup per bone per frame would allocate tens of thousands of handles.
        for bone in decorated.iter_mut() {
            bone.pose_mat = read_mat4(bone.pose_bone, "matrix")?;
            bone.pose_imat = mat4_invert(&bone.pose_mat)
                .ok_or_else(|| format!("bone '{}' has a degenerate pose matrix", bone.name))?;
        }
        // Parents' rest matrices, pose inverses and heads for this frame.
        let parents: Vec<Option<(Mat4, Mat4, [f32; 3])>> = decorated
            .iter()
            .map(|bone| {
                bone.parent.map(|parent| {
                    (
                        decorated[parent].rest_arm_mat,
                        decorated[parent].pose_imat,
                        decorated[parent].head_local,
                    )
                })
            })
            .collect();
        for (index, bone) in decorated.iter_mut().enumerate() {
            let trans = mat4_translation(bone.head_local);
            let negated = [
                -bone.head_local[0],
                -bone.head_local[1],
                -bone.head_local[2],
            ];
            let itrans = mat4_translation(negated);
            let (matrix, loc) = match parents[index] {
                Some((parent_rest, parent_pose_imat, parent_head)) => {
                    let mut matrix = mat4_mul(&parent_rest, &parent_pose_imat);
                    matrix = mat4_mul(&matrix, &bone.pose_mat);
                    matrix = mat4_mul(&matrix, &bone.rest_arm_imat);
                    let matrix = mat4_mul(&mat4_mul(&itrans, &matrix), &trans);
                    let translation = mat4_to_translation(&matrix);
                    let offset = [
                        bone.head_local[0] - parent_head[0],
                        bone.head_local[1] - parent_head[1],
                        bone.head_local[2] - parent_head[2],
                    ];
                    (
                        matrix,
                        [
                            translation[0] + offset[0],
                            translation[1] + offset[1],
                            translation[2] + offset[2],
                        ],
                    )
                }
                None => {
                    let matrix = mat4_mul(&bone.pose_mat, &bone.rest_arm_imat);
                    let matrix = mat4_mul(&mat4_mul(&itrans, &matrix), &trans);
                    let translation = mat4_to_translation(&matrix);
                    (
                        matrix,
                        [
                            translation[0] + bone.head[0],
                            translation[1] + bone.head[1],
                            translation[2] + bone.head[2],
                        ],
                    )
                }
            };
            let euler = mat3_to_euler(&mat4_to_mat3(&matrix), bone.order, Some(bone.prev_euler));
            if !bone.skip_position {
                bvh_write!(
                    writer,
                    "{:.6} {:.6} {:.6} ",
                    (loc[0] * scale) as f64,
                    (loc[1] * scale) as f64,
                    (loc[2] * scale) as f64
                );
            }
            bvh_write!(
                writer,
                "{:.6} {:.6} {:.6} ",
                degrees(euler[bone.rotation[0]]),
                degrees(euler[bone.rotation[1]]),
                degrees(euler[bone.rotation[2]])
            );
            bone.prev_euler = euler;
        }
        writer.text("\n")?;
    }
    drop(frame);
    writer.finish()?;
    temp.commit(Path::new(filepath))?;
    Ok(json!({
        "path": filepath,
        "frames": frame_count,
        "bones": serialized.len(),
        "frame_start": frame_start,
        "frame_end": frame_end,
    }))
}

/// Python's `math.degrees`.
fn degrees(radians: f32) -> f64 {
    radians as f64 * (180.0 / std::f64::consts::PI)
}

/// export_anim's poll(): the context object is an armature. The `active` name is an override's
/// object (context_override's active_object/object), otherwise the context's own is used.
pub(crate) fn poll(engine: &BlenderEngine, active: Option<&str>) -> Result<bool, String> {
    let _ = engine;
    let _handles = Handles::acquire()?;
    let obj = match active {
        Some(name) => R::data()?.ptr("objects")?.named(name)?,
        // bpy's C.object is the view layer's active object.
        None => R::context()?
            .ptr("view_layer")?
            .ptr("objects")?
            .opt("active")?,
    };
    let Some(obj) = obj else {
        return Ok(false);
    };
    Ok(obj.string("type")? == "ARMATURE")
}

/// export_anim.bvh: write the active armature's pose as a BVH file.
pub(crate) fn save(
    engine: &BlenderEngine,
    options: &Value,
    active: Option<&str>,
) -> Result<Value, String> {
    check_keys(
        options,
        &[
            "filepath",
            "check_existing",
            "global_scale",
            "frame_start",
            "frame_end",
            "rotate_mode",
            "root_transform_only",
            "sort_children_by_names",
            "filter_glob",
        ],
    )?;
    let filepath = opt_string(options, "filepath", "")?;
    if filepath.trim().is_empty() {
        return Err("filepath is required".into());
    }
    // ExportHelper's file-browser properties: `check_existing` only asks the UI to confirm an
    // overwrite and `filter_glob` filters the browser listing. Neither changes what is written.
    let _check_existing = opt_bool(options, "check_existing", true)?;
    let global_scale = opt_float(options, "global_scale", 1.0)?;
    if !global_scale.is_finite() {
        return Err("global_scale must be a finite number".into());
    }
    let global_scale = global_scale.clamp(9.999999747378752e-05, 1_000_000.0);
    let mut frame_start = opt_int(options, "frame_start", 0)?;
    let mut frame_end = opt_int(options, "frame_end", 0)?;
    let rotate_mode = enum_value(options, "rotate_mode", "NATIVE", EXPORT_ROTATE_MODES)?;
    let root_transform_only = opt_bool(options, "root_transform_only", false)?;
    let sort_children_by_names = opt_bool(options, "sort_children_by_names", false)?;

    let _handles = Handles::acquire()?;
    let ctx = R::context()?;
    let scene = ctx.ptr("scene")?;
    if frame_start == 0 && frame_end == 0 {
        frame_start = scene.int("frame_start")?;
        frame_end = scene.int("frame_end")?;
    }
    if frame_end < frame_start {
        return Err(format!(
            "invalid frame range: frame_end ({frame_end}) is before frame_start ({frame_start})"
        ));
    }
    let obj = match active {
        Some(name) => R::data()?.ptr("objects")?.named(name)?,
        None => ctx.ptr("view_layer")?.ptr("objects")?.opt("active")?,
    }
    .ok_or("export_anim.bvh needs an active armature object")?;
    if obj.string("type")? != "ARMATURE" {
        return Err("export_anim.bvh needs an active armature object".into());
    }
    write_armature(
        engine,
        obj,
        &filepath,
        frame_start,
        frame_end,
        global_scale,
        &rotate_mode,
        root_transform_only,
        sort_children_by_names,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_bone_names() {
        let names = sanitize_bone_names(vec![
            "a b".to_string(),
            "a\nb".to_string(),
            "plain".to_string(),
        ])
        .unwrap();
        assert_eq!(names, vec!["a_b", "a_b.001", "plain"]);
        assert_eq!(sanitize_bone_names(vec!["x".into()]).unwrap(), vec!["x"]);
        assert!(sanitize_bone_names(vec![String::new()]).is_err());
    }
}
