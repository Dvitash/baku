//! glTF animations: sample Blender actions into node TRS and morph weight channels.
//!
//! Mirrors the sampled path of `io_scene_gltf2`'s `ACTIONS` mode: every action assigned to an
//! exported object (active, on a single-strip NLA track, or, for a lone armature, anywhere in
//! `bpy.data.actions`) becomes one glTF animation named after the action. Each action is sampled
//! on its own frame range, clipped to the requested playback range, with the scene frame stepping
//! through Blender's own evaluation. Negative frames slide or crop, ranges align to the frame-step
//! grid, and `export_anim_slide_to_zero` shifts clips as the add-on does. Optimization keeps the
//! first and last key of a constant channel; channels that an action does not key are dropped for
//! objects but kept for bones and morphs according to the add-on's keep options. Interpolation is
//! STEP for constant two-key channels and for curves whose first key is constant. Quaternion
//! samples are made sign-continuous so linear interpolation never takes the long way round.
//!
//! Limitations: the shim cannot write pose bone matrices, so bones that an action does not key
//! keep the pose left by the previously sampled action (`reset_pose_bones` is not reproduced),
//! nor can it reset shape key values (`export_morph_reset_sk_data`).

use std::collections::{HashMap, HashSet};

use super::{AXIS, decompose, skin::inverse};
use blender_sys::BlenderEngine;
use glam::Mat4;
use serde_json::{Value, json};

use super::{Doc, Object, R, Result, local};

/// The add-on's threshold for two channel values being the same (`fcurve_is_constant`).
const EPSILON: f32 = 0.0001;

/// Where an animation channel writes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Path {
    Translation,
    Rotation,
    Scale,
    Weights,
}

impl Path {
    fn gltf(self) -> &'static str {
        match self {
            Self::Translation => "translation",
            Self::Rotation => "rotation",
            Self::Scale => "scale",
            Self::Weights => "weights",
        }
    }

    fn accessor(self) -> &'static str {
        match self {
            Self::Translation | Self::Scale => "VEC3",
            Self::Rotation => "VEC4",
            Self::Weights => "SCALAR",
        }
    }

    fn width(self) -> usize {
        match self {
            Self::Translation | Self::Scale => 3,
            Self::Rotation => 4,
            Self::Weights => 1,
        }
    }

    fn key(self) -> u8 {
        match self {
            Self::Translation => 0,
            Self::Rotation => 1,
            Self::Scale => 2,
            Self::Weights => 3,
        }
    }
}

/// The data block an action drives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Object,
    Shape,
}

impl Target {
    fn key(self) -> u8 {
        match self {
            Self::Object => 0,
            Self::Shape => 1,
        }
    }
}

/// One action, its slot and the animation data it is sampled through.
struct Plan {
    data: R,
    action: R,
    slot: Option<R>,
    target: Target,
    name: String,
}

/// The state to put back after sampling, per animation data block.
struct Saved {
    data: R,
    action: Option<R>,
    slot: Option<R>,
    use_nla: Option<bool>,
    tweak: Option<bool>,
}

impl Saved {
    fn capture(data: R) -> Self {
        Self {
            data,
            action: data.opt("action").ok().flatten(),
            slot: data.opt("action_slot").ok().flatten(),
            use_nla: data.boolean("use_nla").ok(),
            tweak: data.boolean("use_tweak_mode").ok(),
        }
    }

    /// Drop-time restoration must not fail the export, so writes are best effort.
    fn restore(&self) {
        let _ = self.data.set_ptr("action", self.action);
        if self.action.is_some() {
            let _ = self.data.set_ptr("action_slot", self.slot);
        }
        if let Some(use_nla) = self.use_nla {
            let _ = self.data.set_bool("use_nla", use_nla);
        }
        if let Some(tweak) = self.tweak {
            let _ = self.data.set_bool("use_tweak_mode", tweak);
        }
    }
}

/// Restores every action and NLA setting when sampling ends, including on error.
struct Restore(Vec<Saved>);

impl Drop for Restore {
    fn drop(&mut self) {
        for saved in self.0.iter().rev() {
            saved.restore();
        }
    }
}

/// One animation per action, clipped to the requested playback range.
/// The enclosing export restores the frame after the actions are restored.
pub(super) fn write(
    doc: &mut Doc,
    engine: &BlenderEngine,
    scene: R,
    objects: &[Object],
    range: Option<(i64, i64)>,
) -> Result<()> {
    let (plans, saved) = collect_plans(doc, objects)?;
    if plans.is_empty() {
        return Ok(());
    }

    let options = Options::read(doc);
    if options.animation_mode != "ACTIONS" {
        doc.warnings.push(format!(
            "animation mode '{}' is not supported; exporting actions instead",
            options.animation_mode
        ));
    }

    let _restore = Restore(saved);
    let fps = frames_per_second(scene);
    let bounds = range.or_else(|| options.frame_range.then(|| scene_bounds(scene)));
    let mut reference = None;
    let mut clips: Vec<Clip> = Vec::new();

    for (index, plan) in plans {
        let Some(object) = objects.get(index) else {
            continue;
        };
        let Some(range) =
            action_range(plan.action, bounds, &options)?.map(|range| range.aligned(&mut reference))
        else {
            continue;
        };
        if range.start > range.end {
            continue;
        }
        if let Err(error) = activate(&plan) {
            doc.warnings.push(format!(
                "animation '{}' could not be made active: {error}",
                plan.name
            ));
            continue;
        }
        let skinned = doc
            .root
            .get("nodes")
            .and_then(|nodes| nodes.get(object.node))
            .and_then(|node| node.get("skin"))
            .is_some();
        let bone = bone_parent(object, objects)?;
        let channels = sample(engine, object, &plan, range, fps, bone, skinned, &options)?;
        if channels.is_empty() {
            continue;
        }
        let at = match clips.iter().position(|clip| clip.name == plan.name) {
            Some(at) => at,
            None => {
                clips.push(Clip {
                    name: plan.name.clone(),
                    channels: Vec::new(),
                    seen: HashSet::new(),
                });
                clips.len() - 1
            }
        };
        let clip = &mut clips[at];
        for channel in channels {
            if clip.seen.insert((channel.node, channel.path.key())) {
                clip.channels.push(channel);
            }
        }
    }

    clips.retain(|clip| !clip.channels.is_empty());
    clips.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    for clip in clips {
        push_animation(doc, clip)?;
    }
    Ok(())
}

/// A glTF animation under construction.
struct Clip {
    name: String,
    channels: Vec<Channel>,
    seen: HashSet<(usize, u8)>,
}

/// A finished channel: reduced keys in seconds and flattened values.
struct Channel {
    node: usize,
    path: Path,
    times: Vec<f32>,
    values: Vec<f32>,
    interpolation: &'static str,
}

/// The export options that affect sampling, with the add-on's defaults.
struct Options {
    frame_range: bool,
    step: i64,
    negative: String,
    slide_to_zero: bool,
    optimize: bool,
    keep_armature: bool,
    keep_object: bool,
    fallback: &'static str,
    animation_mode: String,
}

impl Options {
    fn read(doc: &Doc) -> Self {
        let step = doc
            .setting("export_frame_step", "1")
            .parse::<i64>()
            .unwrap_or(1)
            .clamp(1, 120);
        let fallback = if doc.setting("export_sampling_interpolation_fallback", "LINEAR") == "STEP"
        {
            "STEP"
        } else {
            "LINEAR"
        };
        Self {
            frame_range: doc.opt("export_frame_range", false),
            step,
            negative: doc.setting("export_negative_frame", "SLIDE"),
            slide_to_zero: doc.opt("export_anim_slide_to_zero", false),
            optimize: doc.opt("export_optimize_animation_size", true),
            keep_armature: doc.opt("export_optimize_animation_keep_anim_armature", true),
            keep_object: doc.opt("export_optimize_animation_keep_anim_object", false),
            fallback,
            animation_mode: doc.setting("export_animation_mode", "ACTIONS"),
        }
    }
}

/// A frame range to sample, inclusive.
#[derive(Clone, Copy)]
struct Range {
    start: i64,
    end: i64,
    step: i64,
    /// Frames subtracted from the sample times.
    offset: i64,
}

impl Range {
    /// Aligns the start to the same frame-step grid as the first exported action, as
    /// `_align_frame_start` does for multi-frame sampling rates.
    fn aligned(self, reference: &mut Option<i64>) -> Self {
        let reference = *reference.get_or_insert(self.start);
        if self.step == 1 {
            return self;
        }
        let start = reference - (reference - self.start).div_euclid(self.step) * self.step;
        Self { start, ..self }
    }
}

/// Collects the actions of every object, remembering state to restore.
type Plans = Vec<(usize, Plan)>;
fn collect_plans(doc: &mut Doc, objects: &[Object]) -> Result<(Plans, Vec<Saved>)> {
    let armatures: Vec<usize> = objects
        .iter()
        .enumerate()
        .filter(|(_, object)| is_armature(object))
        .map(|(index, _)| index)
        .collect();
    let single_armature = (armatures.len() == 1).then(|| armatures[0]);

    let mut plans = Vec::new();
    let mut saved = Vec::new();

    for (index, object) in objects.iter().enumerate() {
        let mut seen = HashSet::new();
        let mut actions = HashSet::new();

        if let Some(data) = object.ob.opt("animation_data")? {
            saved.push(Saved::capture(data));
            add_active(
                &mut plans,
                index,
                data,
                Target::Object,
                &mut seen,
                &mut actions,
            )?;
            add_tracks(
                doc,
                &mut plans,
                index,
                data,
                Target::Object,
                &mut seen,
                &mut actions,
            )?;
            if single_armature == Some(index) {
                add_armature_actions(&mut plans, index, data, &mut seen, &mut actions)?;
            }
        }

        if !object.morphs.is_empty()
            && let Some(data) = shape_animation(object.ob)?
        {
            saved.push(Saved::capture(data));
            add_active(
                &mut plans,
                index,
                data,
                Target::Shape,
                &mut seen,
                &mut actions,
            )?;
            add_tracks(
                doc,
                &mut plans,
                index,
                data,
                Target::Shape,
                &mut seen,
                &mut actions,
            )?;
        }
    }
    Ok((plans, saved))
}

fn is_armature(object: &Object) -> bool {
    object
        .ob
        .string("type")
        .is_ok_and(|kind| kind == "ARMATURE")
}

fn shape_animation(ob: R) -> Result<Option<R>> {
    let Some(shape_keys) = ob.ptr("data")?.opt("shape_keys")? else {
        return Ok(None);
    };
    shape_keys.opt("animation_data")
}

/// The plan for an animation data block's active action.
fn add_active(
    plans: &mut Vec<(usize, Plan)>,
    index: usize,
    data: R,
    default: Target,
    seen: &mut HashSet<(u64, u8, String)>,
    actions: &mut HashSet<u64>,
) -> Result<()> {
    let Some(action) = data.opt("action")? else {
        return Ok(());
    };
    let slot = data.opt("action_slot").ok().flatten();
    let Some(target) = target(slot, default) else {
        return Ok(());
    };
    let name = action.string("name")?;
    let bits = action.0.to_bits();
    if seen.insert((bits, target.key(), identifier(slot))) {
        actions.insert(bits);
        plans.push((
            index,
            Plan {
                data,
                action,
                slot,
                target,
                name,
            },
        ));
    }
    Ok(())
}

/// Plans for the actions on an animation data block's NLA tracks. Multi-strip tracks are skipped,
/// as the add-on does in `ACTIONS` mode.
fn add_tracks(
    doc: &mut Doc,
    plans: &mut Vec<(usize, Plan)>,
    index: usize,
    data: R,
    default: Target,
    seen: &mut HashSet<(u64, u8, String)>,
    actions: &mut HashSet<u64>,
) -> Result<()> {
    let Some(tracks) = data.opt("nla_tracks")? else {
        return Ok(());
    };
    for track in tracks.items()? {
        let mut strips = Vec::new();
        for strip in children(track, "strips") {
            if strip.boolean("mute").unwrap_or(false) {
                continue;
            }
            if let Some(action) = strip.opt("action")? {
                strips.push((strip, action));
            }
        }
        if strips.len() > 1 {
            let name = track.string("name").unwrap_or_default();
            doc.warnings.push(format!(
                "NLA track '{name}' has {} strips; only single-strip tracks are exported in action mode",
                strips.len()
            ));
            continue;
        }
        for (strip, action) in strips {
            let slot = strip.opt("action_slot").ok().flatten();
            let Some(target) = target(slot, default) else {
                continue;
            };
            let name = action.string("name")?;
            let bits = action.0.to_bits();
            if seen.insert((bits, target.key(), identifier(slot))) {
                actions.insert(bits);
                plans.push((
                    index,
                    Plan {
                        data,
                        action,
                        slot,
                        target,
                        name,
                    },
                ));
            }
        }
    }
    Ok(())
}

/// With a lone armature, the add-on also exports every other armature action in the file
/// (`export_anim_single_armature`, on by default).
fn add_armature_actions(
    plans: &mut Vec<(usize, Plan)>,
    index: usize,
    data: R,
    seen: &mut HashSet<(u64, u8, String)>,
    actions: &mut HashSet<u64>,
) -> Result<()> {
    let library = R::data()?.ptr("actions")?;
    for action in library.items()? {
        let bits = action.0.to_bits();
        if actions.contains(&bits) {
            continue;
        }
        for slot in children(action, "slots") {
            if slot.string("target_id_type").ok().as_deref() != Some("OBJECT") {
                continue;
            }
            let Some(paths) = fcurves(action, Some(slot)) else {
                continue;
            };
            if !paths
                .iter()
                .any(|curve| curve.path.starts_with("pose.bones"))
            {
                continue;
            }
            let name = action.string("name")?;
            if seen.insert((bits, Target::Object.key(), identifier(Some(slot)))) {
                actions.insert(bits);
                plans.push((
                    index,
                    Plan {
                        data,
                        action,
                        slot: Some(slot),
                        target: Target::Object,
                        name,
                    },
                ));
            }
            break;
        }
    }
    Ok(())
}

fn target(slot: Option<R>, default: Target) -> Option<Target> {
    match slot.and_then(|slot| slot.string("target_id_type").ok()) {
        Some(kind) if kind == "OBJECT" => Some(Target::Object),
        Some(kind) if kind == "KEY" => Some(Target::Shape),
        // Material, mesh-data and other slots are not exported as node animation.
        Some(_) => None,
        None => Some(default),
    }
}

fn identifier(slot: Option<R>) -> String {
    slot.and_then(|slot| slot.string("identifier").ok())
        .unwrap_or_default()
}

/// Makes an animation data block evaluate one action, without NLA or tweak mode.
fn activate(plan: &Plan) -> Result<()> {
    if plan.data.boolean("use_tweak_mode").is_ok() {
        let _ = plan.data.set_bool("use_tweak_mode", false);
    }
    if plan.data.boolean("use_nla").is_ok() {
        let _ = plan.data.set_bool("use_nla", false);
    }
    plan.data.set_ptr("action", Some(plan.action))?;
    if let Some(slot) = plan.slot {
        // Blender binds a matching slot when the action is assigned; an explicit bind is best
        // effort so an unwritable slot cannot drop the whole clip.
        let _ = plan.data.set_ptr("action_slot", Some(slot));
    }
    Ok(())
}

/// An action's frame range, cropped and clipped like `prepare_actions_range`.
fn action_range(action: R, limit: Option<(i64, i64)>, options: &Options) -> Result<Option<Range>> {
    let bounds = action.array("frame_range")?;
    if bounds.len() < 2 {
        return Ok(None);
    }
    let mut start = bounds[0].trunc() as i64;
    let mut end = bounds[1].trunc() as i64;
    if let Some((first, last)) = limit {
        start = start.max(first);
        end = end.min(last);
    }
    if options.negative == "CROP" && start < 0 {
        start = 0;
    }
    if start > end {
        return Ok(None);
    }
    let offset = if options.slide_to_zero && start > 0 {
        start
    } else if options.negative == "SLIDE" {
        start.min(0)
    } else {
        0
    };
    Ok(Some(Range {
        start,
        end,
        step: options.step,
        offset,
    }))
}

/// The scene's playback range, used when `export_frame_range` is on.
fn scene_bounds(scene: R) -> (i64, i64) {
    (
        scene.int("frame_start").unwrap_or(1) as i64,
        scene.int("frame_end").unwrap_or(250) as i64,
    )
}

fn frames_per_second(scene: R) -> f32 {
    let (fps, base) = match scene.ptr("render") {
        Ok(render) => (
            render.int("fps").unwrap_or(24),
            render.num("fps_base").unwrap_or(1.0),
        ),
        Err(_) => (24, 1.0),
    };
    let base = if base.is_finite() && base > 0.0 {
        base
    } else {
        1.0
    };
    (fps.max(1) as f32) / base
}

/// Samples one action for one object.
fn sample(
    engine: &BlenderEngine,
    object: &Object,
    plan: &Plan,
    range: Range,
    fps: f32,
    bone: Option<(R, String)>,
    skinned: bool,
    options: &Options,
) -> Result<Vec<Channel>> {
    // A skinned mesh's node transform is ignored by glTF and the exported node is identity.
    if plan.target == Target::Object && skinned {
        return Ok(Vec::new());
    }
    // An object bone-parented inside the armature is expressed against the animated pose at
    // every frame, exactly as the add-on's `object_caching` parent matrix does.
    let bone_pose = match bone {
        Some((armature, name)) => armature.ptr("pose")?.ptr("bones")?.named(&name)?,
        None => None,
    };
    let mut builder = Builder::new();
    let curves = fcurves(plan.action, plan.slot).unwrap_or_default();
    let flags = match plan.target {
        Target::Object => object_flags(&curves),
        Target::Shape => Flags::default(),
    };
    let morph_steps = key_steps(&curves);
    let pose = match plan.target {
        Target::Object if !object.joints.is_empty() => Some(Pose::new(object, &curves)?),
        _ => None,
    };

    let mut frame = range.start;
    while frame <= range.end {
        let current = i32::try_from(frame)
            .map_err(|_| format!("frame {frame} is outside Blender's frame range"))?;
        engine
            .scene_set_frame(current)
            .map_err(|error| error.message)?;
        builder.tick((frame - range.offset) as f32 / fps);

        match plan.target {
            Target::Shape => {
                for key in &object.morphs {
                    let name = key.string("name").unwrap_or_default();
                    let step = morph_steps.get(&name).copied().unwrap_or(false);
                    builder.add(
                        object.node,
                        Path::Weights,
                        &[key.num("value")?],
                        Animated::new(true, step, true),
                    );
                }
            }
            Target::Object => {
                let mut matrix = local(object.ob, object.parent)?;
                if let Some(bone) = &bone_pose {
                    matrix = (AXIS * bone.matrix("matrix")?).inverse() * matrix;
                }
                let (translation, rotation, scale) = decompose(matrix);
                builder.add(
                    object.node,
                    Path::Translation,
                    &translation.to_array(),
                    flags.translation.keep(options),
                );
                builder.add(
                    object.node,
                    Path::Rotation,
                    &rotation.to_array(),
                    flags.rotation.keep(options),
                );
                builder.add(
                    object.node,
                    Path::Scale,
                    &scale.to_array(),
                    flags.scale.keep(options),
                );
                if let Some(pose) = &pose {
                    pose.sample(object, &mut builder, options)?;
                }
            }
        }
        frame += range.step;
    }
    builder.finish(options)
}

/// The armature object and bone name an object is parented to, when that bone is one of the
/// exported joints.
fn bone_parent(object: &Object, objects: &[Object]) -> Result<Option<(R, String)>> {
    if object.ob.string("parent_type")? != "BONE" {
        return Ok(None);
    }
    let Some(parent) = object.parent else {
        return Ok(None);
    };
    let Some(armature) = objects
        .iter()
        .find(|candidate| candidate.ob.0.to_bits() == parent.0.to_bits())
    else {
        return Ok(None);
    };
    let name = object.ob.string("parent_bone")?;
    Ok(armature
        .joints
        .iter()
        .any(|joint| joint.name == name)
        .then_some((armature.ob, name)))
}

/// A channel's keying state, matching `node_channel_is_animated` and interpolation.
#[derive(Clone, Copy)]
struct Animated {
    animated: bool,
    step: bool,
    keep: bool,
}

impl Animated {
    fn new(animated: bool, step: bool, keep: bool) -> Self {
        Self {
            animated,
            step: animated && step,
            keep: animated || keep,
        }
    }

    /// Objects keep unkeyed channels only with `export_optimize_animation_keep_anim_object`.
    fn keep(self, options: &Options) -> Self {
        Self::new(self.animated, self.step, options.keep_object)
    }

    /// Bones keep unkeyed channels with `export_optimize_animation_keep_anim_armature`.
    fn bone(self, options: &Options) -> Self {
        Self::new(self.animated, self.step, options.keep_armature)
    }
}

impl Default for Animated {
    fn default() -> Self {
        Self::new(false, false, false)
    }
}

/// Which object TRS channels the action keys and how their curves interpolate.
#[derive(Clone, Copy, Default)]
struct Flags {
    translation: Animated,
    rotation: Animated,
    scale: Animated,
}

fn object_flags(curves: &[Curve]) -> Flags {
    let find = |names: &[&str]| {
        curves
            .iter()
            .find(|curve| names.contains(&curve.path.as_str()))
            .map_or(Animated::new(false, false, false), |curve| {
                Animated::new(true, curve.step, false)
            })
    };
    Flags {
        translation: find(&["location", "delta_location"]),
        rotation: find(&[
            "rotation_quaternion",
            "rotation_euler",
            "delta_rotation_quaternion",
            "delta_rotation_euler",
        ]),
        scale: find(&["scale", "delta_scale"]),
    }
}

/// One fcurve's data path and whether its first key is constant interpolation.
struct Curve {
    path: String,
    step: bool,
}

/// The fcurves of an action's channelbag for `slot`.
///
/// `None` means the layout could not be read; an empty vector means the action really has no
/// fcurves. Blender 5 stores curves under layers and strips; the legacy `Action.fcurves` is a
/// fallback.
fn fcurves(action: R, slot: Option<R>) -> Option<Vec<Curve>> {
    let layers = action.ptr("layers").ok()?;
    let mut curves = Vec::new();
    let mut found = false;
    for layer in layers.items().ok()? {
        let strips = layer.ptr("strips").ok()?.items().ok()?;
        for strip in strips {
            for bag in children(strip, "channelbags") {
                if let Some(slot) = slot {
                    match (bag.int("slot_handle"), slot.int("handle")) {
                        (Ok(bag_slot), Ok(handle)) if bag_slot != handle => continue,
                        _ => {}
                    }
                }
                let Ok(fcurves) = bag.ptr("fcurves") else {
                    continue;
                };
                found = true;
                collect_curves(fcurves, &mut curves)?;
            }
        }
    }
    if found {
        return Some(curves);
    }
    collect_curves(action.ptr("fcurves").ok()?, &mut curves)?;
    Some(curves)
}

fn collect_curves(collection: R, curves: &mut Vec<Curve>) -> Option<()> {
    for curve in collection.items().ok()? {
        let path = curve.string("data_path").ok()?;
        let step = curve
            .ptr("keyframe_points")
            .ok()
            .and_then(|points| points.items().ok())
            .and_then(|points| {
                points
                    .first()
                    .and_then(|key| key.string("interpolation").ok())
            })
            .is_some_and(|interpolation| interpolation == "CONSTANT");
        curves.push(Curve { path, step });
    }
    Some(())
}

/// First-key STEP state per shape key, from `key_blocks["Name"].value` curves.
fn key_steps(curves: &[Curve]) -> HashMap<String, bool> {
    let mut steps = HashMap::new();
    for curve in curves {
        let Some(rest) = curve.path.strip_prefix("key_blocks[\"") else {
            continue;
        };
        let Some((name, property)) = rest.split_once("\"].") else {
            continue;
        };
        if property == "value" {
            steps.entry(name.to_string()).or_insert(curve.step);
        }
    }
    steps
}

/// Bone channel state keyed by bone name, from `pose.bones["Name"].property`.
fn bone_flags(curves: &[Curve]) -> HashMap<String, Flags> {
    let mut bones: HashMap<String, Flags> = HashMap::new();
    for curve in curves {
        let Some(rest) = curve.path.strip_prefix("pose.bones[\"") else {
            continue;
        };
        let Some((name, property)) = rest.split_once("\"].") else {
            continue;
        };
        let flags = bones.entry(name.to_string()).or_default();
        let slot = match property {
            "location" | "delta_location" => &mut flags.translation,
            "rotation_quaternion"
            | "rotation_euler"
            | "delta_rotation_quaternion"
            | "delta_rotation_euler" => &mut flags.rotation,
            "scale" | "delta_scale" => &mut flags.scale,
            _ => continue,
        };
        if !slot.animated {
            *slot = Animated::new(true, curve.step, false);
        }
    }
    bones
}

/// Bone order is fixed at bind time. Sample in that same order even if
/// Blender stores the pose channels in a different order.
struct Pose {
    bones: Vec<R>,
    flags: Vec<Flags>,
}

impl Pose {
    fn new(object: &Object, curves: &[Curve]) -> Result<Self> {
        let bones = object.ob.ptr("pose")?.ptr("bones")?;
        let by_name = bone_flags(curves);
        let mut handles = Vec::with_capacity(object.joints.len());
        let mut flags = Vec::with_capacity(object.joints.len());
        for joint in &object.joints {
            handles.push(
                bones
                    .named(&joint.name)?
                    .ok_or_else(|| format!("missing pose bone '{}'", joint.name))?,
            );
            flags.push(by_name.get(&joint.name).copied().unwrap_or_default());
        }
        Ok(Self {
            bones: handles,
            flags,
        })
    }

    fn sample(&self, object: &Object, builder: &mut Builder, options: &Options) -> Result<()> {
        let poses = self
            .bones
            .iter()
            .map(|bone| bone.matrix("matrix"))
            .collect::<Result<Vec<Mat4>>>()?;
        for ((joint, pose), flags) in object.joints.iter().zip(&poses).zip(&self.flags) {
            let local = match joint.parent {
                Some(parent) => inverse(poses[parent]) * *pose,
                None => AXIS * *pose,
            };
            let (translation, rotation, scale) = decompose(local);
            builder.add(
                joint.node,
                Path::Translation,
                &translation.to_array(),
                flags.translation.bone(options),
            );
            builder.add(
                joint.node,
                Path::Rotation,
                &rotation.to_array(),
                flags.rotation.bone(options),
            );
            builder.add(
                joint.node,
                Path::Scale,
                &scale.to_array(),
                flags.scale.bone(options),
            );
        }
        Ok(())
    }
}

/// Accumulates per-frame samples for one object and action.
struct Builder {
    times: Vec<f32>,
    pending: Vec<Pending>,
    lookup: HashMap<(usize, u8), usize>,
}

struct Pending {
    node: usize,
    path: Path,
    state: Animated,
    values: Vec<f32>,
}

impl Builder {
    fn new() -> Self {
        Self {
            times: Vec::new(),
            pending: Vec::new(),
            lookup: HashMap::new(),
        }
    }

    fn tick(&mut self, seconds: f32) {
        self.times.push(seconds);
    }

    fn add(&mut self, node: usize, path: Path, value: &[f32], state: Animated) {
        let position = match self.lookup.get(&(node, path.key())) {
            Some(&position) => position,
            None => {
                let position = self.pending.len();
                self.pending.push(Pending {
                    node,
                    path,
                    state,
                    values: Vec::new(),
                });
                self.lookup.insert((node, path.key()), position);
                position
            }
        };
        self.pending[position].values.extend_from_slice(value);
    }

    /// Reduces constant channels and turns frames into accessor-ready channels.
    fn finish(self, options: &Options) -> Result<Vec<Channel>> {
        let count = self.times.len();
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut channels = Vec::with_capacity(self.pending.len());
        for mut pending in self.pending {
            let width = if pending.path == Path::Weights {
                pending.values.len() / count
            } else {
                pending.path.width()
            };
            if pending.values.len() != count * width {
                return Err(format!(
                    "node {} {} channel has {} values for {count} samples",
                    pending.node,
                    pending.path.gltf(),
                    pending.values.len()
                ));
            }
            if pending.path == Path::Rotation {
                continuous(&mut pending.values, width);
            }
            let constant = is_constant(&pending.values, width);
            let state = pending.state;
            if constant && count >= 2 && !state.keep {
                continue;
            }
            if count == 1 && !state.animated && !state.keep {
                continue;
            }
            // Optimization keeps only the first and last key of a constant channel; without it
            // every sample is kept. Keyed constant channels become a STEP channel.
            let reduce = constant && count >= 2 && options.optimize;
            let indices: Vec<usize> = if reduce {
                vec![0, count - 1]
            } else {
                (0..count).collect()
            };
            let mut times = Vec::with_capacity(indices.len());
            let mut values = Vec::with_capacity(indices.len() * width);
            for &index in &indices {
                times.push(self.times[index]);
                values.extend_from_slice(&pending.values[index * width..(index + 1) * width]);
            }
            // Matches the add-on's `__gather_interpolation` on the final key count: STEP is kept,
            // two equal or unkeyed keys are a step, and longer sampled channels use the fallback.
            let interpolation = match indices.len() {
                0 | 1 => {
                    if state.animated && !state.step {
                        options.fallback
                    } else {
                        "STEP"
                    }
                }
                2 => {
                    if constant || !state.animated || state.step {
                        "STEP"
                    } else {
                        options.fallback
                    }
                }
                _ => {
                    if state.step {
                        "STEP"
                    } else {
                        options.fallback
                    }
                }
            };
            channels.push(Channel {
                node: pending.node,
                path: pending.path,
                times,
                values,
                interpolation,
            });
        }
        Ok(channels)
    }
}

/// Makes consecutive quaternions take the shorter arc.
fn continuous(values: &mut [f32], width: usize) {
    let mut previous = 0;
    for sample in 1..values.len() / width {
        let at = sample * width;
        let dot: f32 = (0..width)
            .map(|component| values[previous + component] * values[at + component])
            .sum();
        if dot < 0.0 {
            for component in 0..width {
                values[at + component] = -values[at + component];
            }
        }
        previous = at;
    }
}

fn is_constant(values: &[f32], width: usize) -> bool {
    (0..width).all(|component| {
        let mut low = f32::INFINITY;
        let mut high = f32::NEG_INFINITY;
        for sample in values.chunks_exact(width) {
            low = low.min(sample[component]);
            high = high.max(sample[component]);
        }
        high - low < EPSILON
    })
}

/// Packs a clip's accessors and appends the animation.
fn push_animation(doc: &mut Doc, clip: Clip) -> Result<()> {
    let mut samplers: Vec<Value> = Vec::with_capacity(clip.channels.len());
    let mut channels: Vec<Value> = Vec::with_capacity(clip.channels.len());
    let mut inputs = HashMap::new();
    let mut outputs = HashMap::new();
    for channel in clip.channels {
        let key = channel
            .times
            .iter()
            .map(|v| v.to_bits())
            .collect::<Vec<_>>();
        let input = match inputs.get(&key) {
            Some(&i) => i,
            None => {
                let i = doc.floats("SCALAR", &channel.times, true, false)?;
                inputs.insert(key, i);
                i
            }
        };
        let kind = channel.path.accessor();
        let key = (
            kind,
            channel
                .values
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
        );
        let output = match outputs.get(&key) {
            Some(&index) => index,
            None => {
                let index = doc.floats(kind, &channel.values, false, false)?;
                outputs.insert(key, index);
                index
            }
        };
        let sampler = samplers.len();
        samplers.push(json!({
            "input": input,
            "output": output,
            "interpolation": channel.interpolation,
        }));
        channels.push(json!({
            "sampler": sampler,
            "target": { "node": channel.node, "path": channel.path.gltf() },
        }));
    }
    doc.push(
        "animations",
        json!({ "name": clip.name, "samplers": samplers, "channels": channels }),
    );
    Ok(())
}

fn children(parent: R, key: &str) -> Vec<R> {
    parent
        .ptr(key)
        .and_then(|collection| collection.items())
        .unwrap_or_default()
}
