//! Shared animation action discovery, state restoration, and fcurve inspection.

use std::collections::HashSet;

use super::{Result, rna::R};

/// The data block an action drives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Object,
    Shape,
}

impl Target {
    pub fn key(self) -> u8 {
        match self {
            Self::Object => 0,
            Self::Shape => 1,
        }
    }
}

/// One action, its slot and the animation data it is sampled through.
///
/// The slot is stored by identifier, never as a handle: assigning an action rewrites its slots,
/// so an `ActionSlot` pointer captured earlier can be removed by the time it is used.
pub struct Plan {
    pub data: R,
    pub action: R,
    pub slot_id: Option<String>,
    pub target: Target,
    pub name: String,
}

/// The action's slot with this identifier. A missing slot is an error, not "no slot": the
/// caller asked for a specific identity and cannot silently bind another one.
pub fn find_slot_by_id(action: R, slot_id: &str) -> Result<R> {
    let slots = action.ptr("slots")?;
    slots
        .items()?
        .into_iter()
        .find(|&slot| slot.string("identifier").ok().as_deref() == Some(slot_id))
        .ok_or_else(|| {
            format!(
                "action '{}' has no slot '{slot_id}'",
                action.string("name").unwrap_or_default()
            )
        })
}

/// The slot handle a plan's identifier names, if any.
pub fn resolve_slot(action: R, slot_id: Option<&str>) -> Result<Option<R>> {
    slot_id.map(|id| find_slot_by_id(action, id)).transpose()
}

/// Assign `action` to `data` and bind exactly the slot with `slot_id`, then verify the
/// identity that Blender actually bound: an action assignment auto-picks a slot, and a
/// "best effort" bind left the wrong one (or an auto-picked one where there was none).
pub fn bind(data: R, action: Option<R>, slot_id: Option<&str>) -> Result<()> {
    let Some(action) = action else {
        data.set_ptr("action", None)?;
        // Clearing an action usually clears its slot. A refused null write is only an error
        // when a slot is still bound; otherwise the requested state already holds.
        if let Err(error) = data.set_ptr("action_slot", None)
            && data.opt("action_slot")?.is_some()
        {
            return Err(error);
        }
        return Ok(());
    };
    data.set_ptr("action", Some(action))?;
    let expected = resolve_slot(action, slot_id)?;
    // A refused bind is only reported when the requested identity is not already in effect:
    // assigning the action auto-binds a slot, and a redundant write of the same value may fail.
    let bind_error = data.set_ptr("action_slot", expected).err();
    let bound = data.opt("action_slot")?;
    let bound_id = bound.map(|slot| slot.string("identifier")).transpose()?;
    let same = match (slot_id, bound_id.as_deref()) {
        (Some(want), Some(have)) => want == have,
        (None, None) => true,
        _ => false,
    };
    if same {
        return Ok(());
    }
    if let Some(error) = bind_error {
        return Err(error);
    }
    // Blender may auto-bind a slot on assignment even when the original had none. Clearing it
    // once is allowed; if it comes back, the requested identity cannot be represented.
    data.set_ptr("action_slot", expected)?;
    let bound = data.opt("action_slot")?;
    let bound_id = bound.map(|slot| slot.string("identifier")).transpose()?;
    let same = match (slot_id, bound_id.as_deref()) {
        (Some(want), Some(have)) => want == have,
        (None, None) => true,
        _ => false,
    };
    if same {
        Ok(())
    } else {
        Err(format!(
            "action '{}' bound slot {} instead of {}",
            action.string("name").unwrap_or_default(),
            bound
                .and_then(|slot| slot.string("identifier").ok())
                .unwrap_or_else(|| "none".into()),
            slot_id.unwrap_or("none")
        ))
    }
}

/// Saved animation state per animation data block; restored on drop.
pub struct Saved {
    data: R,
    action: Option<R>,
    slot_id: Option<String>,
    use_nla: Option<bool>,
    tweak: Option<bool>,
    /// Every NLA track's original `(handle, mute, is_solo)`, captured before sampling.
    tracks: Vec<(R, bool, bool)>,
}

impl Saved {
    /// Capture a data block's action, slot and every NLA track flag.
    ///
    /// A failed read is an error: capturing `None` would restore a state the user did not have.
    pub fn capture(data: R) -> Result<Self> {
        let slot = data.opt("action_slot")?;
        let slot_id = slot.map(|slot| slot.string("identifier")).transpose()?;
        let mut tracks = Vec::new();
        if let Some(list) = data.opt("nla_tracks")? {
            for track in list.items()? {
                tracks.push((track, track.boolean("mute")?, track.boolean("is_solo")?));
            }
        }
        Ok(Self {
            data,
            action: data.opt("action")?,
            slot_id,
            use_nla: Some(data.boolean("use_nla")?),
            tweak: Some(data.boolean("use_tweak_mode")?),
            tracks,
        })
    }

    /// The data block this state belongs to.
    pub fn data(&self) -> R {
        self.data
    }

    /// The action it had, if any.
    pub fn action(&self) -> Option<R> {
        self.action
    }

    /// Put the data block back, reporting every write that fails (not just the first).
    pub fn restore(&self) -> Result<()> {
        let mut errors: Vec<String> = Vec::new();
        let mut keep = |result: Result<()>| {
            if let Err(error) = result {
                errors.push(error);
            }
        };
        for (track, mute, solo) in &self.tracks {
            keep(track.set_bool("mute", *mute));
            keep(track.set_bool("is_solo", *solo));
        }
        keep(bind(self.data, self.action, self.slot_id.as_deref()));
        if let Some(use_nla) = self.use_nla {
            keep(self.data.set_bool("use_nla", use_nla));
        }
        if let Some(tweak) = self.tweak {
            keep(self.data.set_bool("use_tweak_mode", tweak));
        }
        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.pop().unwrap()),
            _ => Err(errors.join("; ")),
        }
    }
}

/// Restores every action and NLA setting when sampling ends, including on error.
pub struct Restore {
    saved: Vec<Saved>,
    armed: bool,
}

impl Restore {
    pub fn new(saved: Vec<Saved>) -> Self {
        Self { saved, armed: true }
    }

    /// Restore everything, returning the first failure. Later restorations still run.
    pub fn finish(mut self) -> Result<()> {
        self.armed = false;
        let mut result = Ok(());
        for saved in self.saved.iter().rev() {
            if let Err(error) = saved.restore()
                && result.is_ok()
            {
                result = Err(error);
            }
        }
        result
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for saved in self.saved.iter().rev() {
            let _ = saved.restore();
        }
    }
}
/// Inclusive frame range to sample.
#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub start: i64,
    pub end: i64,
}

/// Minimal view of an exported object needed for shared action discovery.
pub struct AnimTarget {
    pub ob: R,
    pub is_armature: bool,
    pub has_morphs: bool,
}

pub type CollectedPlans = (Vec<(usize, Plan)>, Vec<Saved>);

/// Collects the actions of every exported object, remembering state to restore.
pub fn collect_plans(warnings: &mut Vec<String>, objects: &[AnimTarget]) -> Result<CollectedPlans> {
    let armatures: Vec<usize> = objects
        .iter()
        .enumerate()
        .filter(|(_, o)| o.is_armature)
        .map(|(i, _)| i)
        .collect();
    let single_armature = if armatures.len() == 1 {
        Some(armatures[0])
    } else {
        None
    };

    let mut plans = Vec::new();
    let mut saved = Vec::new();

    for (index, object) in objects.iter().enumerate() {
        let mut seen = HashSet::new();
        let mut actions = HashSet::new();

        if let Some(data) = object.ob.opt("animation_data")? {
            saved.push(Saved::capture(data)?);
            add_active(
                &mut plans,
                index,
                data,
                Target::Object,
                &mut seen,
                &mut actions,
            )?;
            add_tracks(
                warnings,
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

        if object.has_morphs
            && let Some(data) = shape_animation(object.ob)?
        {
            saved.push(Saved::capture(data)?);
            add_active(
                &mut plans,
                index,
                data,
                Target::Shape,
                &mut seen,
                &mut actions,
            )?;
            add_tracks(
                warnings,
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

fn shape_animation(ob: R) -> Result<Option<R>> {
    let Some(shape_keys) = ob.ptr("data")?.opt("shape_keys")? else {
        return Ok(None);
    };
    shape_keys.opt("animation_data")
}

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
    let slot = data.opt("action_slot")?;
    let Some(target) = target_kind(slot, default) else {
        return Ok(());
    };
    let slot_id = slot.map(|slot| slot.string("identifier")).transpose()?;
    let name = action.string("name")?;
    let bits = action.0.to_bits();
    if seen.insert((bits, target.key(), slot_id.clone().unwrap_or_default())) {
        actions.insert(bits);
        plans.push((
            index,
            Plan {
                data,
                action,
                slot_id,
                target,
                name,
            },
        ));
    }
    Ok(())
}

fn add_tracks(
    warnings: &mut Vec<String>,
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
            warnings.push(format!(
                "NLA track '{name}' has {} strips; only single-strip tracks are exported in action mode",
                strips.len()
            ));
            continue;
        }
        for (strip, action) in strips {
            let slot = strip.opt("action_slot")?;
            let Some(target) = target_kind(slot, default) else {
                continue;
            };
            let slot_id = slot.map(|slot| slot.string("identifier")).transpose()?;
            let name = action.string("name")?;
            let bits = action.0.to_bits();
            if seen.insert((bits, target.key(), slot_id.clone().unwrap_or_default())) {
                actions.insert(bits);
                plans.push((
                    index,
                    Plan {
                        data,
                        action,
                        slot_id,
                        target,
                        name,
                    },
                ));
            }
        }
    }
    Ok(())
}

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
            if !paths.iter().any(|path| path.starts_with("pose.bones")) {
                continue;
            }
            let name = action.string("name")?;
            let slot_id = slot.string("identifier")?;
            if seen.insert((bits, Target::Object.key(), slot_id.clone())) {
                actions.insert(bits);
                plans.push((
                    index,
                    Plan {
                        data,
                        action,
                        slot_id: Some(slot_id),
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

fn target_kind(slot: Option<R>, default: Target) -> Option<Target> {
    match slot.and_then(|slot| slot.string("target_id_type").ok()) {
        Some(kind) if kind == "OBJECT" => Some(Target::Object),
        Some(kind) if kind == "KEY" => Some(Target::Shape),
        Some(_) => None,
        None => Some(default),
    }
}

/// Makes a data block evaluate one plan's action and slot, without NLA or tweak mode.
pub fn activate(plan: &Plan) -> Result<()> {
    plan.data.set_bool("use_tweak_mode", false)?;
    plan.data.set_bool("use_nla", false)?;
    bind(plan.data, Some(plan.action), plan.slot_id.as_deref())
}

pub fn action_range(action: R, limit: Option<(i64, i64)>) -> Result<Option<Range>> {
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
    Ok((start <= end).then_some(Range { start, end }))
}

#[derive(Clone, Copy)]
pub struct Flags {
    pub translation: bool,
    pub rotation: bool,
    pub scale: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            translation: true,
            rotation: true,
            scale: true,
        }
    }
}

pub fn object_flags(action: R, slot: Option<R>) -> Flags {
    let Some(paths) = fcurves(action, slot) else {
        return Flags::default();
    };
    let animated = |names: &[&str]| paths.iter().any(|path| names.contains(&path.as_str()));
    Flags {
        translation: animated(&["location", "delta_location"]),
        rotation: animated(&[
            "rotation_quaternion",
            "rotation_euler",
            "rotation_axis_angle",
            "delta_rotation_quaternion",
            "delta_rotation_euler",
        ]),
        scale: animated(&["scale", "delta_scale"]),
    }
}

/// Returns all F-curve handles for `action` (filtered by `slot` when given).
pub fn action_fcurves(action: R, slot: Option<R>) -> Option<Vec<R>> {
    let layers = action.ptr("layers").ok()?;
    let mut out = Vec::new();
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
                let Ok(curves) = bag.ptr("fcurves") else {
                    continue;
                };
                found = true;
                out.extend(curves.items().ok()?);
            }
        }
    }
    if found {
        return Some(out);
    }
    let curves = action.ptr("fcurves").ok()?;
    out.extend(curves.items().ok()?);
    Some(out)
}

pub fn fcurves(action: R, slot: Option<R>) -> Option<Vec<String>> {
    let curves = action_fcurves(action, slot)?;
    let mut paths = Vec::with_capacity(curves.len());
    for curve in curves {
        paths.push(curve.string("data_path").ok()?);
    }
    Some(paths)
}

pub fn children(parent: R, key: &str) -> Vec<R> {
    parent
        .ptr(key)
        .and_then(|collection| collection.items())
        .unwrap_or_default()
}
