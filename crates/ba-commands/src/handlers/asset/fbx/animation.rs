//! FBX animation stacks, layers and curves: reuses shared action discovery and
//! state restoration in `asset::scene::animation`, matching Blender's per-object
//! `<object>|<action>` stack convention, compatible action matching, XYZ Euler
//! continuity, collinear keyframe simplification, blend shape `DeformPercent`
//! (0..100), and camera focal animation.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use blender_sys::BlenderEngine;
use glam::DMat4;
use ufbx_write::{KEYFRAME_LINEAR, KTIME_SECOND, Node, Vec3, make_euler_continuous_deg};

use super::super::scene::{self, Result, animation as shared, rna::R};
use super::skin::FbxJoint;
use super::{FbxCtx, FbxObject, decompose_fbx, dinverse, f32_to_dmat4, object_fbx_matrix};

const EPSILON: f64 = 1e-4;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TargetKey {
    NodeTrs(u64),
    Morph(u64),
    CameraFocal(u64),
    CameraFocusDist(u64),
}

enum SampledChannel {
    NodeTrs {
        node: Node,
        t_keys: Option<Vec<(i64, Vec3)>>,
        r_keys: Option<Vec<(i64, Vec3)>>,
        s_keys: Option<Vec<(i64, Vec3)>>,
    },
    Morph {
        channel_id: u64,
        keys: Vec<(i64, f64)>,
    },
    CameraProp {
        cam_id: u64,
        prop: &'static str,
        keys: Vec<(i64, f64)>,
    },
}

struct Clip {
    name: String,
    start_ktime: i64,
    end_ktime: i64,
    channels: Vec<SampledChannel>,
    seen: HashSet<TargetKey>,
}

pub(super) fn write(
    ctx: &mut FbxCtx<'_>,
    engine: &BlenderEngine,
    scene: R,
    objects: &[FbxObject],
    range: Option<(i64, i64)>,
    guard: &mut scene::guard::SceneRestoreGuard<'_>,
) -> Result<()> {
    let targets: Vec<shared::AnimTarget> = objects
        .iter()
        .map(|o| shared::AnimTarget {
            ob: o.ob,
            is_armature: o.ob_type == "ARMATURE",
            has_morphs: !o.morphs.is_empty(),
        })
        .collect();
    let (mut plans, mut saved) = shared::collect_plans(&mut ctx.warnings, &targets)?;

    add_compatible_object_actions(&mut plans, objects)?;
    add_camera_data_actions(&mut plans, &mut saved, objects)?;

    // Armed before the first mutation: a sampling-budget error inside the loop still restores
    // every swapped action, NLA flag and slot through the export's scene transaction.
    guard.adopt_animation(saved);
    if plans.is_empty() {
        return Ok(());
    }

    let fps = scene::frames_per_second(scene) as f64;
    let mut clips: Vec<Clip> = Vec::new();

    for (index, plan) in plans {
        let Some(object) = objects.get(index) else {
            continue;
        };
        let Some(act_range) = shared::action_range(plan.action, range)? else {
            continue;
        };
        if let Err(error) = shared::activate(&plan) {
            ctx.warnings.push(format!(
                "animation '{}' could not be made active: {error}",
                plan.name
            ));
            continue;
        }

        let (channels, t_start, t_end) = sample_plan(
            engine,
            ctx.global_matrix,
            ctx.global_scale,
            object,
            objects,
            &plan,
            act_range,
            fps,
        )?;
        if channels.is_empty() {
            continue;
        }

        let stack_name = format!("{}|{}", object.name, plan.name);
        let at = match clips.iter().position(|c| c.name == stack_name) {
            Some(at) => at,
            None => {
                clips.push(Clip {
                    name: stack_name,
                    start_ktime: t_start,
                    end_ktime: t_end,
                    channels: Vec::new(),
                    seen: HashSet::new(),
                });
                clips.len() - 1
            }
        };
        let clip = &mut clips[at];
        clip.start_ktime = clip.start_ktime.min(t_start);
        clip.end_ktime = clip.end_ktime.max(t_end);
        for ch in channels {
            let key = match &ch {
                SampledChannel::NodeTrs { node, .. } => TargetKey::NodeTrs(node.0),
                SampledChannel::Morph { channel_id, .. } => TargetKey::Morph(*channel_id),
                SampledChannel::CameraProp { cam_id, prop, .. } => {
                    if *prop == "FocalLength" {
                        TargetKey::CameraFocal(*cam_id)
                    } else {
                        TargetKey::CameraFocusDist(*cam_id)
                    }
                }
            };
            if clip.seen.insert(key) {
                clip.channels.push(ch);
            }
        }
    }

    clips.retain(|c| !c.channels.is_empty());
    clips.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });

    for (idx, clip) in clips.into_iter().enumerate() {
        let stack = ctx.fbx.create_anim_stack(&clip.name);
        ctx.fbx
            .anim_stack_set_time_range(stack, clip.start_ktime, clip.end_ktime);
        if idx == 0 {
            ctx.fbx.set_active_anim_stack(stack);
        }
        let layer = ctx.fbx.create_anim_layer(stack, &clip.name);
        for ch in clip.channels {
            match ch {
                SampledChannel::NodeTrs {
                    node,
                    t_keys,
                    r_keys,
                    s_keys,
                } => {
                    if let Some(keys) = t_keys {
                        let prop = ctx.fbx.node_animate_translation(node, layer)?;
                        for (t, v) in keys {
                            ctx.fbx.anim_add_keyframe_vec3(prop, t, v, KEYFRAME_LINEAR);
                        }
                        ctx.fbx.anim_finish_keyframes(prop);
                    }
                    if let Some(keys) = r_keys {
                        let prop = ctx.fbx.node_animate_rotation(node, layer)?;
                        for (t, v) in keys {
                            ctx.fbx.anim_add_keyframe_vec3(prop, t, v, KEYFRAME_LINEAR);
                        }
                        ctx.fbx.anim_finish_keyframes(prop);
                    }
                    if let Some(keys) = s_keys {
                        let prop = ctx.fbx.node_animate_scaling(node, layer)?;
                        for (t, v) in keys {
                            ctx.fbx.anim_add_keyframe_vec3(prop, t, v, KEYFRAME_LINEAR);
                        }
                        ctx.fbx.anim_finish_keyframes(prop);
                    }
                }
                SampledChannel::Morph { channel_id, keys } => {
                    let prop = ctx.fbx.animate_prop(channel_id, "DeformPercent", layer)?;
                    for (t, v) in keys {
                        ctx.fbx.anim_add_keyframe_real(prop, t, v, KEYFRAME_LINEAR);
                    }
                    ctx.fbx.anim_finish_keyframes(prop);
                }
                SampledChannel::CameraProp { cam_id, prop, keys } => {
                    let anim = ctx.fbx.animate_prop(cam_id, prop, layer)?;
                    for (t, v) in keys {
                        ctx.fbx.anim_add_keyframe_real(anim, t, v, KEYFRAME_LINEAR);
                    }
                    ctx.fbx.anim_finish_keyframes(anim);
                }
            }
        }
    }

    Ok(())
}

fn add_compatible_object_actions(
    plans: &mut Vec<(usize, shared::Plan)>,
    objects: &[FbxObject],
) -> Result<()> {
    let library = R::data()?.ptr("actions")?.items()?;
    if library.is_empty() {
        return Ok(());
    }
    let mut existing: HashSet<(usize, u64, u8)> = plans
        .iter()
        .map(|(idx, p)| (*idx, p.action.0.to_bits(), p.target.key()))
        .collect();

    for (index, obj) in objects.iter().enumerate() {
        let Some(data) = obj.ob.opt("animation_data")? else {
            continue;
        };
        let bone_names: HashSet<&str> = obj.joints.iter().map(|j| j.name.as_str()).collect();
        for &action in &library {
            let bits = action.0.to_bits();
            if existing.contains(&(index, bits, shared::Target::Object.key())) {
                continue;
            }
            for slot in shared::children(action, "slots") {
                if slot.string("target_id_type").ok().as_deref() != Some("OBJECT") {
                    continue;
                }
                let Some(paths) = shared::fcurves(action, Some(slot)) else {
                    continue;
                };
                if paths.is_empty() {
                    continue;
                }
                if paths
                    .iter()
                    .all(|p| path_valid_for_object(p, obj.ob_type == "ARMATURE", &bone_names))
                {
                    let name = action.string("name")?;
                    if existing.insert((index, bits, shared::Target::Object.key())) {
                        plans.push((
                            index,
                            shared::Plan {
                                data,
                                action,
                                slot_id: Some(slot.string("identifier")?),
                                target: shared::Target::Object,
                                name,
                            },
                        ));
                    }
                    break;
                }
            }
        }
    }
    Ok(())
}

fn path_valid_for_object(path: &str, is_armature: bool, bones: &HashSet<&str>) -> bool {
    if matches!(
        path,
        "location"
            | "rotation_euler"
            | "rotation_quaternion"
            | "rotation_axis_angle"
            | "scale"
            | "delta_location"
            | "delta_rotation_euler"
            | "delta_rotation_quaternion"
            | "delta_scale"
            | "hide_viewport"
            | "hide_render"
    ) {
        return true;
    }
    if is_armature
        && let Some(rest) = path.strip_prefix("pose.bones[\"")
        && let Some(end) = rest.find("\"]")
    {
        let bone_name = &rest[..end];
        return bones.contains(bone_name);
    }
    false
}

fn add_camera_data_actions(
    plans: &mut Vec<(usize, shared::Plan)>,
    saved: &mut Vec<shared::Saved>,
    objects: &[FbxObject],
) -> Result<()> {
    let mut existing: HashSet<(usize, u64)> = plans
        .iter()
        .map(|(idx, p)| (*idx, p.action.0.to_bits()))
        .collect();
    for (index, obj) in objects.iter().enumerate() {
        if obj.camera.is_none() {
            continue;
        }
        let Ok(cam_data) = obj.ob.ptr("data") else {
            continue;
        };
        let Some(anim_data) = cam_data.opt("animation_data")? else {
            continue;
        };
        saved.push(shared::Saved::capture(anim_data)?);
        let Some(action) = anim_data.opt("action")? else {
            continue;
        };
        let slot = anim_data.opt("action_slot")?;
        let bits = action.0.to_bits();
        if existing.insert((index, bits)) {
            let name = action.string("name")?;
            plans.push((
                index,
                shared::Plan {
                    data: anim_data,
                    action,
                    slot_id: slot.map(|slot| slot.string("identifier")).transpose()?,
                    target: shared::Target::Object,
                    name,
                },
            ));
        }
    }
    Ok(())
}

fn frame_to_ktime(frame: i64, start_frame: i64, fps: f64) -> i64 {
    let sec = ((frame - start_frame) as f64) / fps;
    (sec * (KTIME_SECOND as f64)).round() as i64
}

/// A span this long or shorter is sampled every frame: it is the cheapest correct answer.
const DENSE_SPAN: i64 = 10_000;
/// Most frames one adaptive clip may keep. A nonlinear clip that needs more is refused instead
/// of silently losing its inter-key motion.
const MAX_SAMPLES: usize = 20_000;
/// Most frames one adaptive clip may *evaluate*, kept or not.
///
/// A probe that is later refined away still costs a full scene evaluation, so the budget must
/// cover the work, not only the retained result. Bisection over a 10,000-frame span inspects
/// each frame about once and never spends more than this; a clip that would is refused.
const MAX_PROBES: usize = 50_000;
/// Largest deviation from linear interpolation a dropped frame may have, relative to its value.
const SAMPLE_TOLERANCE: f64 = 1e-4;

/// One evaluated frame of a plan.
struct Sample {
    ktime: i64,
    /// Object translation, rotation and scale in FBX space.
    object: Option<(Vec3, Vec3, Vec3)>,
    /// Camera focal length and focus distance in FBX units.
    camera: Option<(f64, f64)>,
    /// Joint translation, rotation and scale, in bone order.
    bones: Vec<(Vec3, Vec3, Vec3)>,
    /// Blend shape values, in morph order.
    morph: Vec<f64>,
}

/// Evaluate `plan` at one frame.
#[allow(clippy::too_many_arguments)]
fn evaluate(
    engine: &BlenderEngine,
    global_matrix: DMat4,
    global_scale: f64,
    object: &FbxObject,
    plan: &shared::Plan,
    frame: i64,
    start_origin: i64,
    fps: f64,
    parent_type: Option<&str>,
    camera: Option<R>,
    poses: Option<&[R]>,
) -> Result<Sample> {
    let current = i32::try_from(frame)
        .map_err(|_| format!("frame {frame} is outside Blender's frame range"))?;
    engine.scene_set_frame(current).map_err(|e| e.message)?;
    let mut sample = Sample {
        ktime: frame_to_ktime(frame, start_origin, fps),
        object: None,
        camera: None,
        bones: Vec::new(),
        morph: Vec::new(),
    };
    match plan.target {
        shared::Target::Shape => {
            for m in &object.morphs {
                sample.morph.push((m.key.num("value")? as f64) * 100.0);
            }
        }
        shared::Target::Object => {
            let m = object_fbx_matrix(
                global_matrix,
                object.ob,
                &object.ob_type,
                parent_type,
                object.bone_parent_length,
                object.parent_idx.is_none(),
            )?;
            sample.object = Some(decompose_fbx(m));
            if let Some(camera) = camera {
                let lens = camera.num("lens").unwrap_or(50.0) as f64;
                let focus = camera
                    .opt("dof")
                    .ok()
                    .flatten()
                    .and_then(|d| d.num("focus_distance").ok())
                    .unwrap_or(10.0) as f64;
                sample.camera = Some((lens, focus * 1000.0 * global_scale));
            }
            if let Some(poses) = poses {
                for (bi, joint) in object.joints.iter().enumerate() {
                    let pose = poses[bi].matrix("matrix").map(f32_to_dmat4)?;
                    let local = match joint.parent {
                        Some(parent) => {
                            dinverse(poses[parent].matrix("matrix").map(f32_to_dmat4)?) * pose
                        }
                        None => pose,
                    };
                    sample.bones.push(decompose_fbx(local));
                }
            }
        }
    }
    Ok(sample)
}

/// Whether `value` strays from the time-weighted linear interpolation of `first` and
/// `last` at fraction `alpha` beyond tolerance.
///
/// The weight is the probe's exact position in the span, not a fixed half: a symmetric
/// ease-in-out is 0.5 at the midpoint but 0.15625 (not 0.25) at the quarter point, and a
/// midpoint-only test never sees it.
fn near(value: f64, first: f64, last: f64, alpha: f64) -> bool {
    let expected = first + (last - first) * alpha;
    (value - expected).abs() <= SAMPLE_TOLERANCE * value.abs().max(1.0)
}

fn vec_near(centre: Vec3, first: Vec3, last: Vec3, alpha: f64) -> bool {
    near(centre.x, first.x, last.x, alpha)
        && near(centre.y, first.y, last.y, alpha)
        && near(centre.z, first.z, last.z, alpha)
}

/// Whether `probe` strays from the chord between `left` and `right` at `alpha` beyond
/// tolerance. Every output channel is checked.
fn deviates(left: &Sample, probe: &Sample, right: &Sample, alpha: f64) -> bool {
    if let (Some(first), Some(centre), Some(last)) = (left.object, probe.object, right.object)
        && !(vec_near(centre.0, first.0, last.0, alpha)
            && vec_near(centre.1, first.1, last.1, alpha)
            && vec_near(centre.2, first.2, last.2, alpha))
    {
        return true;
    }
    if let (Some(first), Some(centre), Some(last)) = (left.camera, probe.camera, right.camera)
        && !(near(centre.0, first.0, last.0, alpha) && near(centre.1, first.1, last.1, alpha))
    {
        return true;
    }
    for ((centre, first), last) in probe.bones.iter().zip(&left.bones).zip(&right.bones) {
        if !(vec_near(centre.0, first.0, last.0, alpha)
            && vec_near(centre.1, first.1, last.1, alpha)
            && vec_near(centre.2, first.2, last.2, alpha))
        {
            return true;
        }
    }
    for ((centre, first), last) in probe.morph.iter().zip(&left.morph).zip(&right.morph) {
        if !near(*centre, *first, *last, alpha) {
            return true;
        }
    }
    false
}

/// The frames to evaluate: every frame for short spans, and for long ones a refine-where-needed
/// set seeded with the endpoints and the actions' keyed frames.
///
/// Every kept interval is bisected until its midpoint is within [`SAMPLE_TOLERANCE`] of the line
/// between its ends, so the same eased motion is represented at span 10,000 and at span 10,001.
/// When that needs more than [`MAX_SAMPLES`] frames the clip is refused rather than written as
/// wrong linear segments.
#[allow(clippy::too_many_arguments)]
fn sample_frames(
    engine: &BlenderEngine,
    global_matrix: DMat4,
    global_scale: f64,
    object: &FbxObject,
    plan: &shared::Plan,
    range: shared::Range,
    fps: f64,
    parent_type: Option<&str>,
    camera: Option<R>,
    poses: Option<&[R]>,
    cache: &mut BTreeMap<i64, Sample>,
) -> Result<Vec<i64>> {
    // Every actual scene evaluation counts against the work budget, including probes that are
    // later refined away: counting only retained frames let a pathological clip hide its cost.
    let mut probes = 0usize;
    let mut fill = |frame: i64, cache: &mut BTreeMap<i64, Sample>| -> Result<()> {
        if let std::collections::btree_map::Entry::Vacant(entry) = cache.entry(frame) {
            probes += 1;
            if probes > MAX_PROBES {
                return Err(format!(
                    "animation '{}' needed more than {MAX_PROBES} evaluated frames between {} and {}; its motion is too nonlinear for this sampling budget",
                    plan.name, range.start, range.end
                ));
            }
            entry.insert(evaluate(
                engine,
                global_matrix,
                global_scale,
                object,
                plan,
                frame,
                range.start,
                fps,
                parent_type,
                camera,
                poses,
            )?);
        }
        Ok(())
    };
    if range.end - range.start <= DENSE_SPAN {
        let frames = (range.start..=range.end).collect::<Vec<_>>();
        for &frame in &frames {
            fill(frame, cache)?;
        }
        return Ok(frames);
    }
    let mut seeded = BTreeSet::new();
    seeded.insert(range.start);
    seeded.insert(range.end);
    let slot = shared::resolve_slot(plan.action, plan.slot_id.as_deref())?;
    if let Some(curves) = shared::action_fcurves(plan.action, slot) {
        for fcu in curves {
            if let Ok(keypoints) = fcu.ptr("keyframe_points")
                && let Ok(coords) = keypoints.floats("co", 2)
            {
                for pair in coords.as_chunks::<2>().0 {
                    let frame = pair[0].round() as i64;
                    if frame > range.start && frame < range.end {
                        seeded.insert(frame);
                    }
                }
            }
        }
    }
    let mut frames: Vec<i64> = seeded.into_iter().collect();
    if frames.len() > MAX_SAMPLES {
        return Err(format!(
            "animation '{}' has {} keyed frames, more than the {MAX_SAMPLES} frame sampling budget: its motion cannot be represented faithfully",
            plan.name,
            frames.len()
        ));
    }
    for &frame in &frames {
        fill(frame, cache)?;
    }
    let mut index = 0;
    while index + 1 < frames.len() {
        let (first, last) = (frames[index], frames[index + 1]);
        if last - first <= 1 {
            index += 1;
            continue;
        }
        let span = (last - first) as f64;
        // Quarter points, not just the midpoint: a symmetric ease-in-out passes y(0.5) == 0.5
        // exactly while being far off the chord at 0.25 and 0.75.
        let mut off_chord = false;
        for quarter in 1..4 {
            let offset = ((span * quarter as f64) / 4.0).round() as i64;
            let probe = first + offset.clamp(1, last - first - 1);
            if probe == first || probe == last {
                continue;
            }
            fill(probe, cache)?;
            let alpha = (probe - first) as f64 / span;
            if deviates(&cache[&first], &cache[&probe], &cache[&last], alpha) {
                off_chord = true;
                break;
            }
        }
        if !off_chord {
            index += 1;
            continue;
        }
        let mid = first + (last - first) / 2;
        if frames.len() >= MAX_SAMPLES {
            return Err(format!(
                "animation '{}' needs more than {MAX_SAMPLES} frames to stay within {SAMPLE_TOLERANCE}: its motion between frames {first} and {last} is too nonlinear for this sampling budget",
                plan.name
            ));
        }
        fill(mid, cache)?;
        frames.insert(index + 1, mid);
    }
    Ok(frames)
}

#[allow(clippy::too_many_arguments)]
fn sample_plan(
    engine: &BlenderEngine,
    global_matrix: DMat4,
    global_scale: f64,
    object: &FbxObject,
    objects: &[FbxObject],
    plan: &shared::Plan,
    range: shared::Range,
    fps: f64,
) -> Result<(Vec<SampledChannel>, i64, i64)> {
    if plan.target == shared::Target::Object && object.skinned {
        return Ok((Vec::new(), 0, 0));
    }

    let parent_type = object.parent_idx.map(|p| objects[p].ob_type.as_str());
    let flags = match plan.target {
        shared::Target::Object => shared::object_flags(
            plan.action,
            shared::resolve_slot(plan.action, plan.slot_id.as_deref())?,
        ),
        shared::Target::Shape => shared::Flags::default(),
    };
    let cam_data = if plan.target == shared::Target::Object && object.camera.is_some() {
        object.ob.ptr("data").ok()
    } else {
        None
    };
    let pose_handles = if plan.target == shared::Target::Object && !object.joints.is_empty() {
        let bones = object.ob.ptr("pose")?.ptr("bones")?;
        handles(bones, &object.joints)?
    } else {
        None
    };

    let mut cache = BTreeMap::new();
    let frames = sample_frames(
        engine,
        global_matrix,
        global_scale,
        object,
        plan,
        range,
        fps,
        parent_type,
        cam_data,
        pose_handles.as_deref(),
        &mut cache,
    )?;

    let mut times: Vec<i64> = Vec::with_capacity(frames.len());
    let mut obj_t: Vec<Vec3> = Vec::new();
    let mut obj_r: Vec<Vec3> = Vec::new();
    let mut obj_s: Vec<Vec3> = Vec::new();
    let mut bone_t: Vec<Vec<Vec3>> = vec![Vec::new(); object.joints.len()];
    let mut bone_r: Vec<Vec<Vec3>> = vec![Vec::new(); object.joints.len()];
    let mut bone_s: Vec<Vec<Vec3>> = vec![Vec::new(); object.joints.len()];
    let mut morph_vals: Vec<Vec<f64>> = vec![Vec::new(); object.morphs.len()];
    let mut cam_lens: Vec<f64> = Vec::new();
    let mut cam_focus: Vec<f64> = Vec::new();

    for frame in &frames {
        let sample = &cache[frame];
        times.push(sample.ktime);
        match plan.target {
            shared::Target::Shape => {
                for (i, value) in sample.morph.iter().enumerate() {
                    morph_vals[i].push(*value);
                }
            }
            shared::Target::Object => {
                if let Some((t, mut r, s)) = sample.object {
                    if let Some(&prev) = obj_r.last() {
                        r = make_euler_continuous_deg(prev, r);
                    }
                    obj_t.push(t);
                    obj_r.push(r);
                    obj_s.push(s);
                }
                if let Some((lens, focus)) = sample.camera {
                    cam_lens.push(lens);
                    cam_focus.push(focus);
                }
                for (bi, &(bt, mut br, bs)) in sample.bones.iter().enumerate() {
                    if let Some(&prev) = bone_r[bi].last() {
                        br = make_euler_continuous_deg(prev, br);
                    }
                    bone_t[bi].push(bt);
                    bone_r[bi].push(br);
                    bone_s[bi].push(bs);
                }
            }
        }
    }

    let t_start = times.first().copied().unwrap_or(0);
    let t_end = times.last().copied().unwrap_or(0);
    let mut channels = Vec::new();

    match plan.target {
        shared::Target::Shape => {
            for (i, m) in object.morphs.iter().enumerate() {
                let keys = simplify_scalar(&times, &morph_vals[i], true);
                if !keys.is_empty() {
                    channels.push(SampledChannel::Morph {
                        channel_id: m.channel.0,
                        keys,
                    });
                }
            }
        }
        shared::Target::Object => {
            let t_keys = simplify_vec3(&times, &obj_t, flags.translation);
            let r_keys = simplify_vec3(&times, &obj_r, flags.rotation);
            let s_keys = simplify_vec3(&times, &obj_s, flags.scale);
            if t_keys.is_some() || r_keys.is_some() || s_keys.is_some() {
                channels.push(SampledChannel::NodeTrs {
                    node: object.node,
                    t_keys,
                    r_keys,
                    s_keys,
                });
            }
            if let Some(cam) = object.camera {
                let lens_keys = simplify_scalar(&times, &cam_lens, false);
                if !lens_keys.is_empty() {
                    channels.push(SampledChannel::CameraProp {
                        cam_id: cam.0,
                        prop: "FocalLength",
                        keys: lens_keys,
                    });
                }
                let focus_keys = simplify_scalar(&times, &cam_focus, false);
                if !focus_keys.is_empty() {
                    channels.push(SampledChannel::CameraProp {
                        cam_id: cam.0,
                        prop: "FocusDistance",
                        keys: focus_keys,
                    });
                }
            }
            if pose_handles.is_some() {
                for (bi, joint) in object.joints.iter().enumerate() {
                    let t_keys = simplify_vec3(&times, &bone_t[bi], true);
                    let r_keys = simplify_vec3(&times, &bone_r[bi], true);
                    let s_keys = simplify_vec3(&times, &bone_s[bi], true);
                    if t_keys.is_some() || r_keys.is_some() || s_keys.is_some() {
                        channels.push(SampledChannel::NodeTrs {
                            node: joint.node,
                            t_keys,
                            r_keys,
                            s_keys,
                        });
                    }
                }
            }
        }
    }

    Ok((channels, t_start, t_end))
}

/// The pose-bone handles of every exported joint, in joint order.
fn handles(bones: R, joints: &[FbxJoint]) -> Result<Option<Vec<R>>> {
    let handles = joints
        .iter()
        .map(|j| {
            bones
                .named(&j.name)?
                .ok_or_else(|| format!("missing pose bone '{}'", j.name))
        })
        .collect::<Result<Vec<R>>>()?;
    Ok(Some(handles))
}
fn is_vec3_constant(values: &[Vec3]) -> bool {
    let Some(first) = values.first() else {
        return true;
    };
    values.iter().all(|v| {
        (v.x - first.x).abs() < EPSILON
            && (v.y - first.y).abs() < EPSILON
            && (v.z - first.z).abs() < EPSILON
    })
}

/// The worst interior sample of the span `first..last` against its chord: the index whose
/// relative deviation is largest.
fn worst_vec3(times: &[i64], values: &[Vec3], first: usize, last: usize) -> Option<usize> {
    let dt = (times[last] - times[first]) as f64;
    let mut worst: Option<(usize, f64)> = None;
    for i in (first + 1)..last {
        let alpha = if dt.abs() > 0.0 {
            (times[i] - times[first]) as f64 / dt
        } else {
            0.0
        };
        let a = values[first];
        let b = values[last];
        let v = values[i];
        let error = [
            (v.x - (a.x + (b.x - a.x) * alpha)).abs() / v.x.abs().max(1.0),
            (v.y - (a.y + (b.y - a.y) * alpha)).abs() / v.y.abs().max(1.0),
            (v.z - (a.z + (b.z - a.z) * alpha)).abs() / v.z.abs().max(1.0),
        ]
        .into_iter()
        .fold(0.0f64, f64::max);
        if worst.is_none_or(|(_, e)| error > e) {
            worst = Some((i, error));
        }
    }
    worst.map(|(index, _)| index)
}

fn worst_scalar(times: &[i64], values: &[f64], first: usize, last: usize) -> Option<usize> {
    let dt = (times[last] - times[first]) as f64;
    let mut worst: Option<(usize, f64)> = None;
    for i in (first + 1)..last {
        let alpha = if dt.abs() > 0.0 {
            (times[i] - times[first]) as f64 / dt
        } else {
            0.0
        };
        let expected = values[first] + (values[last] - values[first]) * alpha;
        let error = (values[i] - expected).abs() / values[i].abs().max(1.0);
        if worst.is_none_or(|(_, e)| error > e) {
            worst = Some((i, error));
        }
    }
    worst.map(|(index, _)| index)
}

/// Keeps start/end and the samples a chord would misrepresent, dropping everything else only
/// when *every* discarded sample in the span stays within [`SAMPLE_TOLERANCE`] of that chord.
///
/// This is the Douglas–Peucker split: each span is checked against its worst interior sample,
/// so the retained curve's error is bounded over the whole span instead of at one neighbour.
fn simplify_vec3(times: &[i64], values: &[Vec3], keep_constant: bool) -> Option<Vec<(i64, Vec3)>> {
    if times.is_empty() || values.len() != times.len() {
        return None;
    }
    if is_vec3_constant(values) {
        if !keep_constant {
            return None;
        }
        return if times.len() >= 2 {
            Some(vec![
                (times[0], values[0]),
                (*times.last().unwrap(), *values.last().unwrap()),
            ])
        } else {
            Some(vec![(times[0], values[0])])
        };
    }
    let n = times.len();
    if n <= 2 {
        return Some(times.iter().copied().zip(values.iter().copied()).collect());
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut pending = vec![(0usize, n - 1)];
    while let Some((first, last)) = pending.pop() {
        let Some(index) = worst_vec3(times, values, first, last) else {
            continue;
        };
        let dt = (times[last] - times[first]) as f64;
        let alpha = if dt.abs() > 0.0 {
            (times[index] - times[first]) as f64 / dt
        } else {
            0.0
        };
        let a = values[first];
        let b = values[last];
        let v = values[index];
        let error = [
            (v.x - (a.x + (b.x - a.x) * alpha)).abs() / v.x.abs().max(1.0),
            (v.y - (a.y + (b.y - a.y) * alpha)).abs() / v.y.abs().max(1.0),
            (v.z - (a.z + (b.z - a.z) * alpha)).abs() / v.z.abs().max(1.0),
        ]
        .into_iter()
        .fold(0.0f64, f64::max);
        if error <= SAMPLE_TOLERANCE {
            continue;
        }
        keep[index] = true;
        pending.push((first, index));
        pending.push((index, last));
    }
    Some(
        times
            .iter()
            .copied()
            .zip(values.iter().copied())
            .zip(keep)
            .filter_map(|((time, value), keep)| keep.then_some((time, value)))
            .collect(),
    )
}

fn simplify_scalar(times: &[i64], values: &[f64], keep_constant: bool) -> Vec<(i64, f64)> {
    if times.is_empty() || values.len() != times.len() {
        return Vec::new();
    }
    let first = values[0];
    let constant = values.iter().all(|&v| (v - first).abs() < EPSILON);
    if constant {
        if !keep_constant {
            return Vec::new();
        }
        return if times.len() >= 2 {
            vec![
                (times[0], values[0]),
                (*times.last().unwrap(), *values.last().unwrap()),
            ]
        } else {
            vec![(times[0], values[0])]
        };
    }
    let n = times.len();
    if n <= 2 {
        return times.iter().copied().zip(values.iter().copied()).collect();
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut pending = vec![(0usize, n - 1)];
    while let Some((first, last)) = pending.pop() {
        let Some(index) = worst_scalar(times, values, first, last) else {
            continue;
        };
        let dt = (times[last] - times[first]) as f64;
        let alpha = if dt.abs() > 0.0 {
            (times[index] - times[first]) as f64 / dt
        } else {
            0.0
        };
        let expected = values[first] + (values[last] - values[first]) * alpha;
        let error = (values[index] - expected).abs() / values[index].abs().max(1.0);
        if error <= SAMPLE_TOLERANCE {
            continue;
        }
        keep[index] = true;
        pending.push((first, index));
        pending.push((index, last));
    }
    times
        .iter()
        .copied()
        .zip(values.iter().copied())
        .zip(keep)
        .filter_map(|((time, value), keep)| keep.then_some((time, value)))
        .collect()
}
