//! import_anim.bvh: the BVH parser and armature/empty builder, ported from import_bvh.py.
//!
//! The parser keeps stock's quirks (channel indices are global, duplicate joint names get a
//! `.NNN` suffix, a childless node's tip is its own head, zero-length tips move 10% of the scale
//! along Y). The armature path builds edit bones, applies the axis conversion with Blender's own
//! `object.transform_apply`, then bakes pose F-curves straight into a layer/strip/channelbag, as
//! the Python importer does.
//!
//! Input is bounded (128 MiB file, 100k joints, 1M frames, 4M motion entries) and channel
//! declarations are validated. Stock's `use_cyclic` is a `pass` in 5.3; here it adds a real
//! CYCLES modifier to every imported F-curve. Scene timing settings are captured before the first
//! change and restored if the import fails.

use super::{
    EulOrder, Mat4, axis_conversion, check_keys, display_name_from_filepath, enum_value,
    escape_identifier, eul_to_mat3, mat3_invert, mat3_to_euler, mat3_to_mat4, mat4_mul,
    mat4_to_mat3, mat4_to_quaternion, mat4_to_translation, mat4_translation, opt_bool, opt_float,
    opt_int, opt_string,
};
use crate::handlers::asset::scene::{
    Handles,
    rna::{Arg, R},
};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

const TARGETS: &[&str] = &["ARMATURE", "OBJECT"];
const IMPORT_ROTATE_MODES: &[&str] = &[
    "QUATERNION",
    "NATIVE",
    "XYZ",
    "XZY",
    "YXZ",
    "YZX",
    "ZXY",
    "ZYX",
];
const AXES: &[&str] = &["X", "Y", "Z", "-X", "-Y", "-Z"];

/// One BVH joint, with the parsed rest pose and motion channels.
struct Node {
    name: String,
    parent: Option<usize>,
    children: Vec<usize>,
    rest_head_world: [f32; 3],
    rest_head_local: [f32; 3],
    rest_tail_world: Option<[f32; 3]>,
    rest_tail_local: Option<[f32; 3]>,
    /// Motion channel indices in the motion line: Xposition, Yposition, Zposition, then
    /// Xrotation, Yrotation, Zrotation; -1 for a channel the file does not declare.
    channels: [i32; 6],
    /// The BVH rotation order: the channel order, as a string like `ZXY`.
    rot_order_str: String,
    /// One tuple per motion frame, plus the rest pose at index 0:
    /// `(lx, ly, lz, rx, ry, rz)` with rotations always in radians in XYZ slots.
    anim_data: Vec<[f64; 6]>,
    has_loc: bool,
    has_rot: bool,
}

/// The result of reading a file: the hierarchy in file order, its frame time and frame count.
struct Bvh {
    nodes: Vec<Node>,
    frame_time: Option<f64>,
    frame_count: Option<i64>,
}

fn lower(token: &str) -> String {
    token.to_ascii_lowercase()
}

/// Python's `float(token)`, rejecting a non-finite value (an overflowing exponent): every
/// coordinate, angle and frame duration derived from it would be unusable.
fn parse_float(token: &str) -> Result<f64, String> {
    let value = token
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid number '{token}'"))?;
    if !value.is_finite() {
        return Err(format!("non-finite number '{token}'"));
    }
    Ok(value)
}

fn parse_int(token: &str) -> Result<i64, String> {
    token
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("invalid integer '{token}'"))
}

/// One vector component as mathutils stores it: float(token) * float(scale), in f32.
fn scaled(token: &str, scale: f64) -> Result<f32, String> {
    let value = (parse_float(token)? as f32) * (scale as f32);
    if !value.is_finite() {
        return Err(format!("non-finite BVH offset '{token}'"));
    }
    Ok(value)
}

/// The euler order string for a rotation channel triple.
fn order_string(axes: [usize; 3]) -> &'static str {
    match axes {
        [0, 1, 2] => "XYZ",
        [0, 2, 1] => "XZY",
        [1, 0, 2] => "YXZ",
        [1, 2, 0] => "YZX",
        [2, 0, 1] => "ZXY",
        _ => "ZYX",
    }
}

/// The most bytes a BVH file may occupy. The whole file is read and tokenized, so its size is
/// checked before reading and enforced again while reading.
const MAX_BVH_BYTES: u64 = 128 * 1024 * 1024;

/// The most joints a hierarchy may declare.
const MAX_JOINTS: usize = 100_000;

/// The most motion frames a file may contain.
const MAX_FRAMES: usize = 1_000_000;

/// The most (frame, joint) motion entries, i.e. the size of every joint's animation data.
/// Each entry is six f64 values, so this bounds the importer's allocation.
const MAX_MOTION_ENTRIES: u64 = 4_000_000;

/// The most tokens one line may hold. A motion line has six numbers per joint and a hierarchy
/// line a handful, so this only rejects a malformed line before it is split into `String`s.
const MAX_LINE_TOKENS: usize = 600_000;

/// One line's whitespace-separated tokens, bounded before they are allocated.
fn tokenize(line: &str, line_number: usize) -> Result<Vec<String>, String> {
    let count = line.split_whitespace().count();
    if count > MAX_LINE_TOKENS {
        return Err(format!(
            "BVH line {line_number} has {count} tokens, above the {MAX_LINE_TOKENS} token limit"
        ));
    }
    Ok(line.split_whitespace().map(str::to_string).collect())
}

/// Reads a BVH file within `MAX_BVH_BYTES`: the size is checked before reading and the read is
/// capped, so a file that grows after the check cannot exceed the budget either.
fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot read '{}': {e}", path.display()))?;
    let length = file
        .metadata()
        .map_err(|e| format!("cannot read '{}': {e}", path.display()))?
        .len();
    if length > MAX_BVH_BYTES {
        return Err(format!(
            "'{}' is {length} bytes, above the {MAX_BVH_BYTES} byte BVH import budget",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(length as usize + 1);
    file.take(MAX_BVH_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read '{}': {e}", path.display()))?;
    if bytes.len() as u64 > MAX_BVH_BYTES {
        return Err(format!(
            "'{}' grew beyond the {MAX_BVH_BYTES} byte BVH import budget while it was read",
            path.display()
        ));
    }
    Ok(bytes)
}

/// Read the HIERARCHY and MOTION sections of a BVH file, as `read_bvh`.
///
/// Unlike stock, every token access is checked, the declared channel count and names are
/// validated (including that a joint declares either all three rotation channels or none),
/// numeric values must be finite, and the hierarchy, joint and motion size are bounded.
fn read_bvh(path: &Path, global_scale: f64) -> Result<Bvh, String> {
    let bytes = read_bounded(path)?;
    let text = String::from_utf8_lossy(&bytes);
    // Python's universal newlines: \r\n and \r are line endings too.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    // Lines are borrowed from the normalized text and tokenized one at a time. Tokenizing the
    // whole file up front allocated a `String` per number before any count was checked; the
    // line count is bounded first, and `tokenize` bounds each line as it is read.
    let line_limit = MAX_FRAMES + 4 * MAX_JOINTS + 8;
    let line_count = normalized
        .split('\n')
        .filter(|line| !line.split_whitespace().next().is_none())
        .count();
    if line_count > line_limit {
        return Err(format!(
            "'{}' has {line_count} non-empty lines, above the {line_limit} line limit",
            path.display()
        ));
    }
    let lines: Vec<&str> = normalized
        .split('\n')
        .filter(|line| !line.split_whitespace().next().is_none())
        .collect();
    if lines.is_empty() {
        return Err("This is not a BVH file".into());
    }
    if !lines[0]
        .split_whitespace()
        .next()
        .is_some_and(|token| lower(token) == "hierarchy")
    {
        return Err("This is not a BVH file".into());
    }

    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut nodes: Vec<Node> = Vec::new();
    // The parent stack: Some(node index), or None for an End Site placeholder / the root.
    let mut serial: Vec<Option<usize>> = vec![None];
    let mut frame_count: Option<i64> = None;
    let mut frame_time: Option<f64> = None;
    let mut channel_index: i64 = -1;
    let mut line_idx = 0usize;

    while line_idx < lines.len() {
        let mut row = tokenize(lines[line_idx], line_idx + 1)?;
        let token = row
            .first()
            .map(|token| lower(token))
            .ok_or("unexpected end of BVH hierarchy")?;

        if token == "root" || token == "joint" {
            if nodes.len() >= MAX_JOINTS {
                return Err(format!(
                    "BVH hierarchy has more than the {MAX_JOINTS} joint limit"
                ));
            }
            if row.len() > 2 {
                let name = row[1..].join("_");
                row.truncate(1);
                row.push(name);
            }
            let name = row
                .get(1)
                .ok_or_else(|| format!("BVH joint on line {} has no name", line_idx + 1))?
                .clone();
            let name = if by_name.contains_key(&name) {
                let original = name;
                let mut name_index = 1;
                loop {
                    let candidate = format!("{original}.{name_index:03}");
                    if !by_name.contains_key(&candidate) {
                        break candidate;
                    }
                    name_index += 1;
                }
            } else {
                name
            };

            line_idx += 2; // the OFFSET line
            let offset = lines
                .get(line_idx)
                .ok_or("unexpected end of BVH hierarchy")?;
            let offset = tokenize(offset, line_idx + 1)?;
            if offset.len() < 4 {
                return Err("malformed BVH OFFSET line".into());
            }
            let rest_head_local = [
                scaled(&offset[1], global_scale)?,
                scaled(&offset[2], global_scale)?,
                scaled(&offset[3], global_scale)?,
            ];
            line_idx += 1; // the CHANNELS line

            let channel_line = lines
                .get(line_idx)
                .ok_or("unexpected end of BVH hierarchy")?;
            let channel_line = tokenize(channel_line, line_idx + 1)?;
            if channel_line.len() < 2 || lower(&channel_line[0]) != "channels" {
                return Err("malformed BVH CHANNELS line".into());
            }
            let declared = parse_int(&channel_line[1])?;
            if declared < 0 || declared as usize != channel_line.len() - 2 {
                return Err(format!(
                    "BVH CHANNELS on line {} declares {declared} channels but lists {}",
                    line_idx + 1,
                    channel_line.len() - 2
                ));
            }

            let mut my_channel = [-1i32; 6];
            let mut my_rot_order = [None; 3];
            let mut seen = [false; 6];
            for channel in channel_line.iter().skip(2) {
                channel_index += 1;
                let (slot, rotation) = match lower(channel).as_str() {
                    "xposition" => (0, None),
                    "yposition" => (1, None),
                    "zposition" => (2, None),
                    "xrotation" => (3, Some(0)),
                    "yrotation" => (4, Some(1)),
                    "zrotation" => (5, Some(2)),
                    other => {
                        return Err(format!(
                            "BVH joint '{name}' declares an unknown channel '{other}'"
                        ));
                    }
                };
                if seen[slot] {
                    return Err(format!(
                        "BVH joint '{name}' declares the channel '{channel}' more than once"
                    ));
                }
                seen[slot] = true;
                my_channel[slot] = channel_index as i32;
                if let Some(axis) = rotation {
                    let order_index = my_rot_order.iter().flatten().count();
                    my_rot_order[order_index] = Some(axis);
                }
            }
            let rot_count = my_rot_order.iter().flatten().count();
            // Stock indexes the last token for a missing rotation axis; a joint must declare
            // all three rotations (in the order they are applied) or none at all.
            let axes = if rot_count == 0 {
                [0, 1, 2]
            } else if rot_count == 3 {
                [
                    my_rot_order[0].ok_or("incomplete BVH rotation order")?,
                    my_rot_order[1].ok_or("incomplete BVH rotation order")?,
                    my_rot_order[2].ok_or("incomplete BVH rotation order")?,
                ]
            } else {
                return Err(format!(
                    "BVH joint '{name}' declares {rot_count} rotation channels; a joint needs all three of Xrotation, Yrotation and Zrotation, or none"
                ));
            };

            let parent = serial.last().copied().flatten();
            let rest_head_world = match parent {
                Some(parent) => {
                    let p = &nodes[parent].rest_head_world;
                    [
                        p[0] + rest_head_local[0],
                        p[1] + rest_head_local[1],
                        p[2] + rest_head_local[2],
                    ]
                }
                None => rest_head_local,
            };
            // Stock's lookup maps the non-None channel axes; a rotation-less node is 'XYZ'.
            let rot_order_str = if rot_count == 0 {
                "XYZ".to_string()
            } else {
                order_string(axes).to_string()
            };

            let has_loc = my_channel[0] != -1 || my_channel[1] != -1 || my_channel[2] != -1;
            let has_rot = my_channel[3] != -1 || my_channel[4] != -1 || my_channel[5] != -1;
            let index = nodes.len();
            nodes.push(Node {
                name: name.clone(),
                parent,
                children: Vec::new(),
                rest_head_world,
                rest_head_local,
                rest_tail_world: None,
                rest_tail_local: None,
                channels: my_channel,
                rot_order_str,
                anim_data: vec![[0.0; 6]],
                has_loc,
                has_rot,
            });
            by_name.insert(name, index);
            serial.push(Some(index));

            line_idx += 1; // past the CHANNELS line
            continue;
        }

        // An End Site closes the tip of the joint above it.
        if row.len() >= 2 && token == "end" && lower(&row[1]) == "site" {
            line_idx += 2; // past "{" to OFFSET
            let offset = lines
                .get(line_idx)
                .ok_or("unexpected end of BVH hierarchy")?;
            let offset = tokenize(offset, line_idx + 1)?;
            if offset.len() < 4 {
                return Err("malformed BVH End Site OFFSET line".into());
            }
            let rest_tail = [
                scaled(&offset[1], global_scale)?,
                scaled(&offset[2], global_scale)?,
                scaled(&offset[3], global_scale)?,
            ];
            let joint = serial
                .last()
                .copied()
                .flatten()
                .ok_or("BVH End Site without a joint")?;
            let node = &mut nodes[joint];
            node.rest_tail_world = Some([
                node.rest_head_world[0] + rest_tail[0],
                node.rest_head_world[1] + rest_tail[1],
                node.rest_head_world[2] + rest_tail[2],
            ]);
            node.rest_tail_local = Some([
                node.rest_head_local[0] + rest_tail[0],
                node.rest_head_local[1] + rest_tail[1],
                node.rest_head_local[2] + rest_tail[2],
            ]);
            serial.push(None);
        }

        if row.len() == 1 && row[0] == "}" {
            if serial.len() <= 1 {
                return Err("unbalanced '}' in the BVH hierarchy".into());
            }
            serial.pop();
        }

        if row.len() == 1 && token == "motion" {
            if serial.len() > 1 {
                return Err("BVH hierarchy ends inside a joint (missing '}')".into());
            }
            line_idx += 1;
            if let Some(line) = lines.get(line_idx) {
                let line = tokenize(line, line_idx + 1)?;
                if line.len() == 2 && lower(&line[0]) == "frames:" {
                    let count = parse_int(&line[1])?;
                    if count < 0 || count as u64 > MAX_FRAMES as u64 {
                        return Err(format!(
                            "BVH MOTION declares {count} frames, outside 0..={MAX_FRAMES}"
                        ));
                    }
                    frame_count = Some(count);
                    line_idx += 1;
                }
            }
            if let Some(line) = lines.get(line_idx) {
                let line = tokenize(line, line_idx + 1)?;
                if line.len() == 3 && lower(&line[0]) == "frame" && lower(&line[1]) == "time:" {
                    let time = parse_float(&line[2])?;
                    // One explicit policy: a negative duration has no meaning and would run the
                    // animation backwards; zero is reported by the FPS update (stock's warning)
                    // and is allowed here.
                    if time < 0.0 {
                        return Err(format!(
                            "BVH MOTION Frame Time {time} is negative; a frame duration must be positive"
                        ));
                    }
                    frame_time = Some(time);
                    line_idx += 1;
                }
            }
            break;
        }

        line_idx += 1;
    }

    if nodes.is_empty() {
        return Err("BVH hierarchy contains no joints".into());
    }

    // Motion data: one line per frame, each joint's channels in file order. The declared frame
    // count must match the rows that are actually present, and every row must be exactly as
    // wide as the declared channels, or the animation would be shorter or shifted silently.
    let frames = lines.len().saturating_sub(line_idx);
    let joints = nodes.len();
    if frames as u64 * joints as u64 > MAX_MOTION_ENTRIES {
        return Err(format!(
            "BVH MOTION has {frames} frames for {joints} joints, above the {MAX_MOTION_ENTRIES} entry limit"
        ));
    }
    if let Some(declared) = frame_count
        && declared as usize != frames
    {
        return Err(format!(
            "BVH MOTION declares {declared} frames but contains {frames} motion rows"
        ));
    }
    let width = nodes
        .iter()
        .map(|node| {
            node.channels
                .iter()
                .filter(|&&channel| channel != -1)
                .count()
        })
        .sum::<usize>();
    for node in &mut nodes {
        node.anim_data.reserve(frames);
    }
    while line_idx < lines.len() {
        let line = tokenize(lines[line_idx], line_idx + 1)?;
        if line.len() != width {
            return Err(format!(
                "motion line {} has {} channels, but the hierarchy declares {width}",
                line_idx + 1,
                line.len()
            ));
        }
        for node in nodes.iter_mut() {
            let mut values = [0.0f64; 6];
            let read = |index: i32| -> Result<f64, String> {
                let index = usize::try_from(index)
                    .map_err(|_| format!("motion line {} has an invalid channel", line_idx + 1))?;
                let token = line.get(index).ok_or_else(|| {
                    format!("motion line {} has no channel {index}", line_idx + 1)
                })?;
                let value = parse_float(token)?;
                if !value.is_finite() {
                    return Err(format!(
                        "motion line {} channel {index} is not a finite number",
                        line_idx + 1
                    ));
                }
                Ok(value)
            };
            if node.channels[0] != -1 {
                values[0] = global_scale * read(node.channels[0])?;
            }
            if node.channels[1] != -1 {
                values[1] = global_scale * read(node.channels[1])?;
            }
            if node.channels[2] != -1 {
                values[2] = global_scale * read(node.channels[2])?;
            }
            if node.channels[3] != -1 || node.channels[4] != -1 || node.channels[5] != -1 {
                values[3] = read(node.channels[3])?.to_radians();
                values[4] = read(node.channels[4])?.to_radians();
                values[5] = read(node.channels[5])?.to_radians();
            }
            node.anim_data.push(values);
        }
        line_idx += 1;
    }

    // Children, in file order.
    for index in 0..nodes.len() {
        if let Some(parent) = nodes[index].parent {
            nodes[parent].children.push(index);
        }
    }

    // Tips: the child's head, the children's average, or the node's own head.
    for index in 0..nodes.len() {
        if nodes[index].rest_tail_world.is_none() {
            let (tail_world, tail_local) = {
                let node = &nodes[index];
                if node.children.is_empty() {
                    (node.rest_head_world, node.rest_head_local)
                } else if node.children.len() == 1 {
                    let child = &nodes[node.children[0]];
                    (
                        child.rest_head_world,
                        [
                            node.rest_head_local[0] + child.rest_head_local[0],
                            node.rest_head_local[1] + child.rest_head_local[1],
                            node.rest_head_local[2] + child.rest_head_local[2],
                        ],
                    )
                } else {
                    let mut world = [0.0f32; 3];
                    let mut local = [0.0f32; 3];
                    for child in &node.children {
                        let child = &nodes[*child];
                        for axis in 0..3 {
                            world[axis] += child.rest_head_world[axis];
                            local[axis] += child.rest_head_local[axis];
                        }
                    }
                    // stock multiplies by the double 1/n cast to float, it does not divide.
                    let scale = (1.0 / node.children.len() as f64) as f32;
                    (
                        [world[0] * scale, world[1] * scale, world[2] * scale],
                        [
                            node.rest_head_local[0] + local[0] * scale,
                            node.rest_head_local[1] + local[1] * scale,
                            node.rest_head_local[2] + local[2] * scale,
                        ],
                    )
                }
            };
            nodes[index].rest_tail_world = Some(tail_world);
            nodes[index].rest_tail_local = Some(tail_local);
        }

        // Make sure a tail is not the head: stock moves it 10% of the scale along Y.
        let local = nodes[index]
            .rest_tail_local
            .ok_or("BVH joint has no tail")?;
        let head = nodes[index].rest_head_local;
        let delta = [local[0] - head[0], local[1] - head[1], local[2] - head[2]];
        let length = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
        if length <= 0.001 * (global_scale as f32) {
            let shift = (global_scale / 10.0) as f32;
            let world = nodes[index]
                .rest_tail_world
                .ok_or("BVH joint has no tail")?;
            let node = &mut nodes[index];
            node.rest_tail_local = Some([local[0], local[1] + shift, local[2]]);
            node.rest_tail_world = Some([world[0], world[1] + shift, world[2]]);
        }
    }

    Ok(Bvh {
        nodes,
        frame_time,
        frame_count,
    })
}

/// Add an object to the active collection and select it.
fn add_object(name: &str, data: Option<R>) -> Result<R, String> {
    let ob = R::data()?.ptr("objects")?.make(
        "new",
        &[Arg::Str(name), data.map(Arg::Ptr).unwrap_or(Arg::Null)],
    )?;
    R::context()?
        .ptr("collection")?
        .ptr("objects")?
        .exec("link", &[Arg::Ptr(ob)])?;
    ob.exec("select_set", &[Arg::Bool(true)])?;
    Ok(ob)
}

/// `bpy.ops.object.mode_set(mode=...)` through Blender's own operator.
fn set_mode(engine: &BlenderEngine, mode: &str) -> Result<(), String> {
    let out = engine
        .op_call_json(
            "OBJECT_OT_mode_set",
            &format!("{{\"mode\":\"{mode}\"}}"),
            None,
        )
        .map_err(|e| e.message)?;
    let result: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    if result["ok"] != true {
        return Err(format!("cannot switch to {mode} mode: {out}"));
    }
    Ok(())
}

/// Create one F-curve per component with its keyframe coordinates.
fn bake_curves(
    bag: R,
    data_path: &str,
    group: &str,
    times: &[f64],
    values: &[Vec<f32>],
) -> Result<Vec<R>, String> {
    let mut curves = Vec::with_capacity(values.len());
    let curves_collection = bag.ptr("fcurves")?;
    for (axis, axis_values) in values.iter().enumerate() {
        let curve = curves_collection.make(
            "new",
            &[Arg::Str(data_path), Arg::Num(axis as f64), Arg::Str(group)],
        )?;
        let points = curve.ptr("keyframe_points")?;
        points.exec("add", &[Arg::Num(axis_values.len() as f64)])?;
        let mut co = Vec::with_capacity(axis_values.len() * 2);
        for (frame, value) in times.iter().zip(axis_values) {
            co.push(*frame as f32);
            co.push(*value);
        }
        points.put("co", &mut co)?;
        curves.push(curve);
    }
    Ok(curves)
}

fn set_linear(curves: &[R]) -> Result<(), String> {
    for curve in curves {
        let points = curve.ptr("keyframe_points")?;
        let count = points.len()?;
        if count > 0 {
            let mut interpolation = vec![1i32; count];
            points.put_ints("interpolation", &mut interpolation)?;
        }
    }
    Ok(())
}

/// The scene settings import_anim.bvh changes (FPS, frame range, current frame), captured before
/// the first mutation. Dropping it without `commit` restores every one of them, so a failure
/// part way through leaves the scene's timing untouched.
struct SceneSettingsGuard {
    scene: R,
    frame_current: i32,
    frame_subframe: f32,
    fps: f32,
    fps_base: f32,
    frame_start: i32,
    frame_end: i32,
    committed: bool,
}

impl SceneSettingsGuard {
    fn capture(scene: R) -> Result<Self, String> {
        let render = scene.ptr("render")?;
        Ok(Self {
            scene,
            frame_current: scene.int("frame_current")?,
            frame_subframe: scene.num("frame_subframe")?,
            fps: render.num("fps")?,
            fps_base: render.num("fps_base")?,
            frame_start: scene.int("frame_start")?,
            frame_end: scene.int("frame_end")?,
            committed: false,
        })
    }

    /// Writes back only the values that actually changed: a no-op restore must not run the
    /// properties' update paths.
    fn restore(&self) {
        if let Ok(render) = self.scene.ptr("render") {
            if render.num("fps").ok() != Some(self.fps) {
                let _ = render.write("fps", Arg::Num(f64::from(self.fps)));
            }
            if render.num("fps_base").ok() != Some(self.fps_base) {
                let _ = render.write("fps_base", Arg::Num(f64::from(self.fps_base)));
            }
        }
        if self.scene.int("frame_start").ok() != Some(self.frame_start) {
            let _ = self
                .scene
                .write("frame_start", Arg::Num(f64::from(self.frame_start)));
        }
        if self.scene.int("frame_end").ok() != Some(self.frame_end) {
            let _ = self
                .scene
                .write("frame_end", Arg::Num(f64::from(self.frame_end)));
        }
        let current = self.scene.int("frame_current").ok();
        let subframe = self.scene.num("frame_subframe").ok();
        if current != Some(self.frame_current) || subframe != Some(self.frame_subframe) {
            let _ = self
                .scene
                .frame_set(self.frame_current, self.frame_subframe);
        }
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for SceneSettingsGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.restore();
        }
    }
}

/// Every F-curve of an action, across its layers, strips and channelbags (5.x slotted actions).
fn action_fcurves(action: R) -> Result<Vec<R>, String> {
    let mut curves = Vec::new();
    for layer in action.ptr("layers")?.items()? {
        for strip in layer.ptr("strips")?.items()? {
            for bag in strip.ptr("channelbags")?.items()? {
                curves.extend(bag.ptr("fcurves")?.items()?);
            }
        }
    }
    Ok(curves)
}

/// `use_cyclic`: stock 5.3 has a `pass` where 2.5's cyclic modifier used to be added, so the
/// flag does nothing there. Baku applies a real CYCLES modifier to every imported F-curve, so
/// playback loops for both targets (stock's armature path documents the same intent).
fn add_cycles(curves: &[R]) -> Result<(), String> {
    for curve in curves {
        curve.ptr("modifiers")?.make("new", &[Arg::Str("CYCLES")])?;
    }
    Ok(())
}

/// Adds the cyclic modifier to every F-curve of an object's animation data.
fn add_cycles_to_object(ob: R) -> Result<(), String> {
    let Some(adt) = ob.opt("animation_data")? else {
        return Ok(());
    };
    let Some(action) = adt.opt("action")? else {
        return Ok(());
    };
    add_cycles(&action_fcurves(action)?)
}

/// `bvh_node_dict2objects`: one empty per joint with delta-location/rotation keyframes.
fn to_objects(nodes: &[Node], frame_start: i32, use_cyclic: bool) -> Result<Vec<R>, String> {
    let scene = R::context()?.ptr("scene")?;
    for ob in scene.ptr("objects")?.items()? {
        ob.exec("select_set", &[Arg::Bool(false)])?;
    }
    // Every empty stock adds, tail helpers included, is a 0.1 cube.
    let add_empty = |name: &str| -> Result<R, String> {
        let ob = add_object(name, None)?;
        ob.write("empty_display_type", Arg::Str("CUBE"))?;
        ob.write("empty_display_size", Arg::Num(0.1))?;
        Ok(ob)
    };
    let mut objects = Vec::with_capacity(nodes.len());
    for node in nodes.iter() {
        let ob = add_empty(&node.name)?;
        let reversed: String = node.rot_order_str.chars().rev().collect();
        ob.write("rotation_mode", Arg::Str(&reversed))?;
        objects.push(ob);
    }
    for (index, node) in nodes.iter().enumerate() {
        for child in &node.children {
            objects[*child].set_ptr("parent", Some(objects[index]))?;
        }
    }
    for (index, node) in nodes.iter().enumerate() {
        objects[index].write("location", Arg::Array(&node.rest_head_local))?;
    }
    for (index, node) in nodes.iter().enumerate() {
        if node.children.is_empty() {
            let tail_world = node.rest_tail_world.unwrap_or(node.rest_head_world);
            let ob = add_empty(&format!("{}_end", node.name))?;
            ob.set_ptr("parent", Some(objects[index]))?;
            ob.write(
                "location",
                Arg::Array(&[
                    tail_world[0] - node.rest_head_world[0],
                    tail_world[1] - node.rest_head_world[1],
                    tail_world[2] - node.rest_head_world[2],
                ]),
            )?;
        }
    }
    let frame_start = frame_start.max(1);
    for (index, node) in nodes.iter().enumerate() {
        let ob = objects[index];
        for (frame_current, anim) in node.anim_data.iter().enumerate() {
            let frame = frame_start as f64 + frame_current as f64;
            if node.has_loc {
                let diff = [
                    anim[0] as f32 - node.rest_head_world[0],
                    anim[1] as f32 - node.rest_head_world[1],
                    anim[2] as f32 - node.rest_head_world[2],
                ];
                ob.write("delta_location", Arg::Array(&diff))?;
                blender_sys::rna::keyframe_insert(ob.0, "delta_location", -1, Some(frame))
                    .map_err(|e| e.message)?;
            }
            if node.has_rot {
                ob.write(
                    "delta_rotation_euler",
                    Arg::Array(&[anim[3] as f32, anim[4] as f32, anim[5] as f32]),
                )?;
                blender_sys::rna::keyframe_insert(ob.0, "delta_rotation_euler", -1, Some(frame))
                    .map_err(|e| e.message)?;
            }
        }
    }
    if use_cyclic {
        for ob in &objects {
            add_cycles_to_object(*ob)?;
        }
    }
    Ok(objects)
}

/// `anim_utils.action_ensure_channelbag_for_slot`: first layer, first keyframe strip, and the
/// slot's channelbag.
fn ensure_channelbag(action: R, slot: R) -> Result<R, String> {
    let layers = action.ptr("layers")?;
    let layer = if layers.len()? > 0 {
        layers.at(0)?
    } else {
        layers.make("new", &[Arg::Str("Layer")])?
    };
    let strips = layer.ptr("strips")?;
    let strip = if strips.len()? > 0 {
        strips.at(0)?
    } else {
        strips.make("new", &[Arg::Str("KEYFRAME")])?
    };
    strip.make("channelbag", &[Arg::Ptr(slot), Arg::Bool(true)])
}

/// `bvh_node_dict2armature`: edit bones, pose rotation modes, and the baked action.
#[allow(clippy::too_many_arguments)]
fn to_armature(
    engine: &BlenderEngine,
    bvh_name: &str,
    nodes: &[Node],
    frame_time: f64,
    rotate_mode: &str,
    frame_start: i32,
    global_matrix: Mat4,
    use_fps_scale: bool,
    use_cyclic: bool,
) -> Result<R, String> {
    let frame_start = frame_start.max(1);
    let scene = R::context()?.ptr("scene")?;
    for ob in scene.ptr("objects")?.items()? {
        ob.exec("select_set", &[Arg::Bool(false)])?;
    }
    let arm_data = R::data()?
        .ptr("armatures")?
        .make("new", &[Arg::Str(bvh_name)])?;
    let arm_ob = add_object(bvh_name, Some(arm_data))?;
    R::context()?
        .ptr("view_layer")?
        .ptr("objects")?
        .set_ptr("active", Some(arm_ob))?;
    set_mode(engine, "OBJECT")?;
    set_mode(engine, "EDIT")?;

    // Average bone length, for the all-zero-length fallback.
    let mut average_bone_length = 0.0f64;
    let mut nonzero_count = 0usize;
    for node in nodes.iter() {
        let tail = node.rest_tail_local.unwrap_or(node.rest_head_local);
        let delta = [
            node.rest_head_local[0] - tail[0],
            node.rest_head_local[1] - tail[1],
            node.rest_head_local[2] - tail[2],
        ];
        let length = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
        if length != 0.0 {
            average_bone_length += length as f64;
            nonzero_count += 1;
        }
    }
    if average_bone_length == 0.0 {
        average_bone_length = 0.1;
    } else {
        average_bone_length /= nonzero_count as f64;
    }

    let setup = (|| -> Result<Vec<String>, String> {
        let edit_bones = arm_data.ptr("edit_bones")?;
        while edit_bones.len()? > 0 {
            let last = edit_bones.at(edit_bones.len()? - 1)?;
            edit_bones.exec("remove", &[Arg::Ptr(last)])?;
        }
        let mut zero_area: Vec<String> = Vec::new();
        let mut bones = Vec::with_capacity(nodes.len());
        let mut names = Vec::with_capacity(nodes.len());
        for node in nodes.iter() {
            let bone = edit_bones.make("new", &[Arg::Str(&node.name)])?;
            let name = bone.string("name")?;
            let head = node.rest_head_world;
            let mut tail = node.rest_tail_world.unwrap_or(node.rest_head_world);
            let delta = [head[0] - tail[0], head[1] - tail[1], head[2] - tail[2]];
            let length = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
            if length < 0.001 {
                match node.parent {
                    Some(parent) => {
                        let parent = &nodes[parent];
                        let parent_tail = parent.rest_tail_local.unwrap_or(parent.rest_head_local);
                        let ofs = [
                            parent.rest_head_local[0] - parent_tail[0],
                            parent.rest_head_local[1] - parent_tail[1],
                            parent.rest_head_local[2] - parent_tail[2],
                        ];
                        let ofs_length =
                            (ofs[0] * ofs[0] + ofs[1] * ofs[1] + ofs[2] * ofs[2]).sqrt();
                        if ofs_length != 0.0 {
                            tail = [tail[0] - ofs[0], tail[1] - ofs[1], tail[2] - ofs[2]];
                        } else {
                            tail[1] += average_bone_length as f32;
                        }
                    }
                    None => tail[1] += average_bone_length as f32,
                }
                zero_area.push(name.clone());
            }
            bone.write("head", Arg::Array(&head))?;
            bone.write("tail", Arg::Array(&tail))?;
            bones.push(bone);
            names.push(name);
        }
        for (index, node) in nodes.iter().enumerate() {
            let Some(parent) = node.parent else {
                continue;
            };
            let bone = bones[index];
            bone.set_ptr("parent", Some(bones[parent]))?;
            let parent_tail = nodes[parent]
                .rest_tail_local
                .unwrap_or(nodes[parent].rest_head_local);
            if !node.has_loc
                && !zero_area.contains(&names[parent])
                && parent_tail == node.rest_head_local
            {
                bone.set_bool("use_connect", true)?;
            }
        }
        Ok(names)
    })();
    set_mode(engine, "OBJECT")?;
    let names = setup?;

    let pose_bones = arm_ob.ptr("pose")?.ptr("bones")?;
    if rotate_mode == "NATIVE" {
        for (node, name) in nodes.iter().zip(&names) {
            let pose_bone = pose_bones
                .named(name)?
                .ok_or_else(|| format!("missing pose bone '{name}'"))?;
            pose_bone.write("rotation_mode", Arg::Str(&node.rot_order_str))?;
        }
    } else if rotate_mode != "QUATERNION" {
        for pose_bone in pose_bones.items()? {
            pose_bone.write("rotation_mode", Arg::Str(rotate_mode))?;
        }
    }
    R::context()?.ptr("view_layer")?.invoke("update")?;

    let adt = arm_ob.call("animation_data_create", &[])?;
    let action = R::data()?
        .ptr("actions")?
        .make("new", &[Arg::Str(bvh_name)])?;
    let slot = action
        .ptr("slots")?
        .make("new", &[Arg::Str("OBJECT"), Arg::Str("Slot")])?;
    let bag = ensure_channelbag(action, slot)?;
    adt.set_ptr("action", Some(action))?;
    adt.set_ptr("action_slot", Some(slot))?;

    let frame_count = nodes.first().map(|node| node.anim_data.len()).unwrap_or(0);
    let skip_frame = 1usize;
    let num_frame = if frame_count > skip_frame {
        frame_count - skip_frame
    } else {
        frame_count
    };
    if num_frame == 0 {
        return Ok(arm_ob);
    }

    let render = scene.ptr("render")?;
    let mut time = vec![frame_start as f64; num_frame];
    if use_fps_scale {
        let dt = render.int("fps")? as f64 * frame_time;
        for (frame_i, value) in time.iter_mut().enumerate().skip(1) {
            *value += frame_i as f64 * dt;
        }
    } else {
        for (frame_i, value) in time.iter_mut().enumerate().skip(1) {
            *value += frame_i as f64;
        }
    }

    let bones_data = arm_data.ptr("bones")?;
    let mut curves = Vec::new();
    for (node, name) in nodes.iter().zip(&names) {
        if node.anim_data.len() < num_frame + skip_frame {
            return Err(format!(
                "joint '{}' has fewer motion frames than the first joint",
                node.name
            ));
        }
        let rest_bone = bones_data
            .named(name)?
            .ok_or_else(|| format!("missing bone '{name}'"))?;
        let rest_matrix = mat4_to_mat3(&super::mat4_from_array(&rest_bone.array("matrix_local")?));
        let rest_inv = mat3_invert(&rest_matrix)
            .ok_or_else(|| format!("bone '{name}' has a degenerate rest matrix"))?;
        let rest4 = mat3_to_mat4(&rest_matrix);
        let inv4 = mat3_to_mat4(&rest_inv);

        if node.has_loc {
            let data_path = format!("pose.bones[\"{}\"].location", escape_identifier(name));
            let mut values: Vec<Vec<f32>> = (0..3).map(|_| Vec::with_capacity(num_frame)).collect();
            for frame_i in 0..num_frame {
                let anim = &node.anim_data[frame_i + skip_frame];
                let diff = [
                    anim[0] as f32 - node.rest_head_local[0],
                    anim[1] as f32 - node.rest_head_local[1],
                    anim[2] as f32 - node.rest_head_local[2],
                ];
                let matrix = mat4_mul(&inv4, &mat4_translation(diff));
                let location = mat4_to_translation(&matrix);
                for axis in 0..3 {
                    values[axis].push(location[axis]);
                }
            }
            curves.extend(bake_curves(bag, &data_path, &node.name, &time, &values)?);
        }

        if node.has_rot {
            let quaternion = rotate_mode == "QUATERNION";
            let data_path = if quaternion {
                format!(
                    "pose.bones[\"{}\"].rotation_quaternion",
                    escape_identifier(name)
                )
            } else {
                format!("pose.bones[\"{}\"].rotation_euler", escape_identifier(name))
            };
            let pose_order = if quaternion {
                None
            } else {
                let mode = if rotate_mode == "NATIVE" {
                    node.rot_order_str.clone()
                } else {
                    rotate_mode.to_string()
                };
                Some(
                    EulOrder::parse(&mode)
                        .ok_or_else(|| format!("invalid rotation mode '{mode}'"))?,
                )
            };
            let bvh_order = EulOrder::parse(&node.rot_order_str)
                .ok_or_else(|| format!("invalid BVH rotation order '{}'", node.rot_order_str))?;
            let euler_order = EulOrder::parse(&bvh_order.reversed())
                .ok_or_else(|| "invalid BVH rotation order".to_string())?;
            let components = if quaternion { 4 } else { 3 };
            let mut values: Vec<Vec<f32>> = (0..components)
                .map(|_| Vec::with_capacity(num_frame))
                .collect();
            let mut prev_euler = [0.0f32; 3];
            for frame_i in 0..num_frame {
                let anim = &node.anim_data[frame_i + skip_frame];
                let euler = [anim[3] as f32, anim[4] as f32, anim[5] as f32];
                let rotation = mat3_to_mat4(&eul_to_mat3(euler, euler_order));
                let matrix = mat4_mul(&mat4_mul(&inv4, &rotation), &rest4);
                if quaternion {
                    let q = mat4_to_quaternion(&matrix);
                    for (axis, value) in q.iter().enumerate() {
                        values[axis].push(*value);
                    }
                } else {
                    let euler = mat3_to_euler(
                        &mat4_to_mat3(&matrix),
                        pose_order.unwrap(),
                        Some(prev_euler),
                    );
                    prev_euler = euler;
                    for (axis, value) in euler.iter().enumerate() {
                        values[axis].push(*value);
                    }
                }
            }
            curves.extend(bake_curves(bag, &data_path, &node.name, &time, &values)?);
        }
    }
    set_linear(&curves)?;
    if use_cyclic {
        add_cycles(&curves)?;
    }

    arm_ob.write(
        "matrix_world",
        Arg::Array(&super::mat4_to_array(&global_matrix)),
    )?;
    let apply = engine
        .op_call_json(
            "OBJECT_OT_transform_apply",
            "{\"location\":false,\"rotation\":true,\"scale\":false}",
            None,
        )
        .map_err(|e| e.message)?;
    let result: Value = serde_json::from_str(&apply).map_err(|e| e.to_string())?;
    if result["ok"] != true {
        return Err(format!("cannot apply the BVH orientation: {apply}"));
    }
    Ok(arm_ob)
}

/// Python's `round()` for a float: half to even.
fn round_half_even(value: f64) -> i64 {
    let floor = value.floor();
    let fraction = value - floor;
    // Round half to even, as Python's round() on a float does.
    let round_up = fraction > 0.5 || (fraction == 0.5 && (floor as i64) % 2 != 0);
    let rounded = if round_up { floor + 1.0 } else { floor };
    rounded as i64
}

/// `import_bvh._update_scene_fps`.
fn update_scene_fps(scene: R, frame_time: f64, warnings: &mut Vec<String>) -> Result<(), String> {
    if frame_time == 0.0 {
        warnings.push(
            "Unable to update scene frame rate, as the BVH file contains a zero frame duration in its MOTION section"
                .into(),
        );
        return Ok(());
    }
    let render = scene.ptr("render")?;
    let new_fps = 1.0 / frame_time;
    if !new_fps.is_finite() || new_fps <= 0.0 {
        warnings.push(
            "Unable to update scene frame rate, as the BVH frame duration is not a positive number"
                .into(),
        );
        return Ok(());
    }
    let fps = round_half_even(new_fps);
    if fps < 1 || fps > i32::MAX as i64 {
        warnings.push(
            "Unable to update scene frame rate, as the BVH frame duration is outside the FPS range"
                .into(),
        );
        return Ok(());
    }
    render.write("fps", Arg::Num(fps as f64))?;
    render.write("fps_base", Arg::Num(fps as f64 / new_fps))?;
    Ok(())
}

/// `import_bvh._update_scene_duration`.
fn update_scene_duration(
    scene: R,
    frame_count: Option<i64>,
    frame_time: f64,
    frame_start: i32,
    use_fps_scale: bool,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let Some(frame_count) = frame_count else {
        warnings.push(
            "Unable to extend the scene duration, as the BVH file does not contain the number of frames in its MOTION section"
                .into(),
        );
        return Ok(());
    };
    if frame_count == 0 {
        return Ok(());
    }
    let last = if use_fps_scale {
        let render = scene.ptr("render")?;
        let scene_fps = render.num("fps")? as f64 / render.num("fps_base")? as f64;
        let scaled = (frame_count as f64 * frame_time * scene_fps).ceil();
        if !scaled.is_finite() {
            return Err("the BVH duration is not a finite number of frames".into());
        }
        (frame_start as i64)
            .checked_add(scaled as i64)
            .ok_or("the BVH duration overflows the scene frame range")?
    } else {
        (frame_start as i64)
            .checked_add(frame_count)
            .ok_or("the BVH duration overflows the scene frame range")?
    };
    let last = last
        .checked_sub(1)
        .ok_or("the BVH duration overflows the scene frame range")?;
    if last > i32::MAX as i64 {
        return Err(format!(
            "the BVH duration ({last}) exceeds the scene frame range"
        ));
    }
    if (scene.int("frame_end")? as i64) < last {
        scene.write("frame_end", Arg::Num(last as f64))?;
    }
    Ok(())
}

/// import_anim.bvh: parse a file and build the armature (or empties) plus its action.
pub(crate) fn load(engine: &BlenderEngine, options: &Value) -> Result<Value, String> {
    check_keys(
        options,
        &[
            "filepath",
            "target",
            "global_scale",
            "frame_start",
            "use_fps_scale",
            "update_scene_fps",
            "update_scene_duration",
            "use_cyclic",
            "rotate_mode",
            "axis_forward",
            "axis_up",
            // ExportHelper/ImportHelper's file-browser glob: declared by the operator, never a
            // parsing input.
            "filter_glob",
        ],
    )?;
    let filepath = opt_string(options, "filepath", "")?;
    if filepath.trim().is_empty() {
        return Err("filepath is required".into());
    }
    let target = enum_value(options, "target", "ARMATURE", TARGETS)?;
    let global_scale = opt_float(options, "global_scale", 1.0)?;
    if !global_scale.is_finite() {
        return Err("global_scale must be a finite number".into());
    }
    let global_scale = global_scale.clamp(9.999999747378752e-05, 1_000_000.0);
    let frame_start = opt_int(options, "frame_start", 1)?;
    let mut use_fps_scale = opt_bool(options, "use_fps_scale", false)?;
    let update_fps = opt_bool(options, "update_scene_fps", false)?;
    let update_duration = opt_bool(options, "update_scene_duration", false)?;
    let use_cyclic = opt_bool(options, "use_cyclic", false)?;
    let rotate_mode = enum_value(options, "rotate_mode", "NATIVE", IMPORT_ROTATE_MODES)?;
    let axis_forward = enum_value(options, "axis_forward", "-Z", AXES)?;
    let axis_up = enum_value(options, "axis_up", "Y", AXES)?;
    let global_matrix = axis_conversion(&axis_forward, &axis_up)?;

    let _handles = Handles::acquire()?;
    let ctx = R::context()?;
    let scene = ctx.ptr("scene")?;
    // Everything this importer changes about the scene's timing is captured before the first
    // mutation and restored if anything below fails.
    let settings = SceneSettingsGuard::capture(scene)?;
    let frame_orig = settings.frame_current;

    let path = Path::new(&filepath);
    let Bvh {
        nodes,
        frame_time,
        frame_count,
    } = read_bvh(path, global_scale)?;
    let mut warnings = Vec::new();
    let mut frame_time = frame_time;
    if frame_time.is_none() {
        warnings.push(
            "The BVH file does not contain frame duration in its MOTION section, assuming the BVH and Blender scene have the same frame rate"
                .into(),
        );
        let render = scene.ptr("render")?;
        frame_time = Some(render.num("fps_base")? as f64 / render.num("fps")? as f64);
        use_fps_scale = false;
    }
    let frame_time = frame_time.unwrap_or(0.0);
    if update_fps {
        update_scene_fps(scene, frame_time, &mut warnings)?;
        use_fps_scale = false;
    }
    if update_duration {
        update_scene_duration(
            scene,
            frame_count,
            frame_time,
            frame_start,
            use_fps_scale,
            &mut warnings,
        )?;
    }

    let bvh_name = display_name_from_filepath(&filepath);

    // Remember existing data blocks so a failure part way through unwinds.
    let data = R::data()?;
    let layer = ctx.ptr("view_layer")?.ptr("objects")?;
    let active = layer.opt("active")?;
    let selected = layer
        .items()?
        .into_iter()
        .filter(|ob| ob.call_bool("select_get").unwrap_or(false))
        .collect::<Vec<_>>();
    let mut existing = Vec::new();
    for kind in ["objects", "armatures", "actions"] {
        let collection = data.ptr(kind)?;
        let before = collection
            .items()?
            .into_iter()
            .map(|item| item.0.to_bits())
            .collect::<std::collections::HashSet<_>>();
        existing.push((collection, before));
    }

    let result = (|| -> Result<Value, String> {
        let objects: Vec<String> = if target == "ARMATURE" {
            let arm_ob = to_armature(
                engine,
                &bvh_name,
                &nodes,
                frame_time,
                &rotate_mode,
                frame_start,
                global_matrix,
                use_fps_scale,
                use_cyclic,
            )?;
            vec![arm_ob.string("name")?]
        } else if target == "OBJECT" {
            let objects = to_objects(&nodes, frame_start, use_cyclic)?;
            let mut names = Vec::with_capacity(objects.len());
            for ob in objects {
                names.push(ob.string("name")?);
            }
            names
        } else {
            return Err(format!(
                "Invalid target {target:?} (must be 'ARMATURE' or 'OBJECT')"
            ));
        };
        Ok(json!({
            "path": filepath,
            "target": target,
            "objects": objects,
            "joints": nodes.len(),
            "frames": frame_count.unwrap_or(0),
            "frame_time": frame_time,
            "warnings": warnings,
        }))
    })();

    // The final frame and depsgraph update are part of the transaction: a failure here still
    // removes everything the import created, and cleanup errors are collected instead of
    // replacing the primary error with a `?` return.
    let mut restore_errors: Vec<String> = Vec::new();
    if result.is_ok() {
        // stock restores the frame with frame_set(frame), which resets the subframe to 0; the
        // guard then only has to keep the other settings.
        if let Err(error) = scene.frame_set(frame_orig, 0.0) {
            restore_errors.push(format!("could not restore the frame: {error}"));
        }
    }
    if let Err(error) = engine.depsgraph_update() {
        restore_errors.push(format!("could not update the depsgraph: {}", error.message));
    }
    if result.is_ok() && restore_errors.is_empty() {
        // Dropping the guard would also restore FPS/frame range; committing keeps them, as the
        // operator's own settings changes.
        settings.commit();
    } else {
        // Dropping the guard restores FPS, frame range, current frame and subframe.
        for (collection, before) in existing {
            match collection.items() {
                Ok(items) => {
                    for item in items {
                        if !before.contains(&item.0.to_bits())
                            && let Err(error) =
                                collection.exec("remove", &[Arg::Ptr(item), Arg::Bool(true)])
                        {
                            restore_errors
                                .push(format!("could not remove a created data block: {error}"));
                        }
                    }
                }
                Err(error) => {
                    restore_errors.push(format!("could not list created data blocks: {error}"))
                }
            }
        }
        if let Err(error) = layer.set_ptr("active", active) {
            restore_errors.push(format!("could not restore the active object: {error}"));
        }
        for ob in selected {
            if let Err(error) = ob.exec("select_set", &[Arg::Bool(true)]) {
                restore_errors.push(format!("could not restore a selection: {error}"));
            }
        }
        drop(settings);
    }
    match result {
        Ok(value) if restore_errors.is_empty() => Ok(value),
        Ok(_) => Err(restore_errors.join("; ")),
        Err(error) if restore_errors.is_empty() => Err(error),
        Err(error) => Err(format!("{error}; cleanup: {}", restore_errors.join("; "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const SIMPLE: &str = "HIERARCHY\nROOT Hip\n{\n\tOFFSET 0.0 0.0 0.0\n\tCHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n\tJOINT Spine\n\t{\n\t\tOFFSET 1.0 2.0 3.0\n\t\tCHANNELS 3 Zrotation Xrotation Yrotation\n\t\tEnd Site\n\t\t{\n\t\t\tOFFSET 0.0 1.0 0.0\n\t\t}\n\t}\n}\nMOTION\nFrames: 2\nFrame Time: 0.033333\n0 0 0 0 0 0 1 2 3\n0 0 0 0 0 0 4 5 6\n";

    fn parse(text: &str) -> Result<Bvh, String> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        read_bvh(file.path(), 1.0)
    }

    #[test]
    fn parses_channels_and_motion() {
        let bvh = parse(SIMPLE).unwrap();
        assert_eq!(bvh.nodes.len(), 2);
        assert_eq!(bvh.nodes[0].rot_order_str, "ZXY");
        assert_eq!(bvh.nodes[1].anim_data.len(), 3);
        assert_eq!(bvh.frame_count, Some(2));
    }

    #[test]
    fn rejects_channel_count_mismatch() {
        let text = SIMPLE.replace(
            "CHANNELS 3 Zrotation Xrotation Yrotation",
            "CHANNELS 4 Zrotation Xrotation Yrotation",
        );
        assert!(parse(&text).is_err());
    }

    #[test]
    fn rejects_unknown_duplicate_and_partial_rotations() {
        let unknown = SIMPLE.replace(
            "CHANNELS 3 Zrotation Xrotation Yrotation",
            "CHANNELS 2 Zrotation Wrotation",
        );
        assert!(parse(&unknown).is_err());
        let duplicate = SIMPLE.replace(
            "CHANNELS 3 Zrotation Xrotation Yrotation",
            "CHANNELS 3 Zrotation Xrotation Zrotation",
        );
        assert!(parse(&duplicate).is_err());
        let partial = SIMPLE.replace(
            "CHANNELS 3 Zrotation Xrotation Yrotation",
            "CHANNELS 2 Zrotation Xrotation",
        );
        assert!(parse(&partial).is_err());
    }

    #[test]
    fn rejects_non_finite_motion_and_truncated_hierarchy() {
        let infinite = SIMPLE.replace("1 2 3", "1e999 2 3");
        assert!(parse(&infinite).is_err());
        assert!(parse("HIERARCHY\nROOT Hip\n{\nOFFSET 0 0 0\n").is_err());
        assert!(parse("HIERARCHY\nROOT\n{\nOFFSET 0 0 0\nCHANNELS 0\n}\n").is_err());
    }

    #[test]
    fn rejects_negative_frame_count() {
        let text = SIMPLE.replace("Frames: 2", "Frames: -1");
        assert!(parse(&text).is_err());
    }
}
