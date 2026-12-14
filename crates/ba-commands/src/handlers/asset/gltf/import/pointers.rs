//! Import `KHR_animation_pointer` curves as ordinary F-curves: shader-node sockets for
//! materials, and camera and light data blocks for their own pointers.
//!
//! CUBICSPLINE key tangents are kept as Bezier handles instead of being flattened to linear
//! keys, so an animated material factor keeps its eased motion. Targets with no Blender property
//! are reported instead of silently skipped.
use super::super::material::tracks::{self, Source};
use super::{Arg, Input, R, Result, Value, index, items};
use std::collections::{HashMap, HashSet};

pub(super) fn pointer(channel: &Value) -> Option<&str> {
    channel
        .pointer("/target/extensions/KHR_animation_pointer/pointer")?
        .as_str()
}

/// One channel's key samples, in glTF's own key order.
struct Keys {
    times: Vec<f32>,
    /// `width` values per key, or `width` in-tangent, value and out-tangent values per key for
    /// CUBICSPLINE keys.
    values: Vec<f32>,
    width: usize,
    step: bool,
    cubic: bool,
}

impl Keys {
    fn read(input: &Input, sampler: &Value, width: usize) -> Result<Self> {
        let times = input.floats(index(&sampler["input"])?, 1)?;
        let cubic = sampler["interpolation"] == "CUBICSPLINE";
        let values = input.floats(index(&sampler["output"])?, width)?;
        let stride = width * if cubic { 3 } else { 1 };
        if times.is_empty()
            || times.len().checked_mul(stride) != Some(values.len())
            || times.windows(2).any(|pair| pair[1] <= pair[0])
        {
            return Err("invalid animation keys".into());
        }
        Ok(Self {
            times,
            values,
            width,
            step: sampler["interpolation"] == "STEP",
            cubic,
        })
    }

    fn stride(&self) -> usize {
        self.width * if self.cubic { 3 } else { 1 }
    }

    fn value(&self, key: usize, component: usize) -> f32 {
        self.values[key * self.stride() + if self.cubic { self.width } else { 0 } + component]
    }

    /// A CUBICSPLINE key's in (`out == false`) or out tangent: values per second.
    fn tangent(&self, key: usize, component: usize, out: bool) -> f32 {
        let base = key * self.stride() + if out { 2 * self.width } else { 0 };
        self.values[base + component]
    }

    fn scalars(&self, component: usize) -> Vec<f32> {
        (0..self.times.len())
            .map(|key| self.value(key, component))
            .collect()
    }
}

/// Write one component of `keys` as an F-curve on `path`, keeping CUBICSPLINE tangents.
fn write_curve(
    bag: R,
    path: &str,
    index: usize,
    keys: &Keys,
    component: usize,
    scale: f64,
    fps: f32,
) -> Result<()> {
    let curve = bag
        .ptr("fcurves")?
        .make("new", &[Arg::Str(path), Arg::Num(index as f64)])?;
    let points = curve.ptr("keyframe_points")?;
    points.exec("add", &[Arg::Num(keys.times.len() as f64)])?;
    let scale = scale as f32;
    let mut co = keys
        .times
        .iter()
        .enumerate()
        .flat_map(|(key, t)| [t * fps, keys.value(key, component) * scale])
        .collect::<Vec<_>>();
    points.put("co", &mut co)?;
    if !keys.cubic {
        points.put_ints(
            "interpolation",
            &mut vec![i32::from(!keys.step); keys.times.len()],
        )?;
        curve.invoke("update")?;
        return Ok(());
    }
    for (key, point) in points.items()?.iter().enumerate() {
        let t = keys.times[key];
        let before = if key == 0 {
            0.
        } else {
            (t - keys.times[key - 1]) / 3.
        };
        let after = if key + 1 == keys.times.len() {
            0.
        } else {
            (keys.times[key + 1] - t) / 3.
        };
        let value = keys.value(key, component) * scale;
        point.write("interpolation", Arg::Str("BEZIER"))?;
        point.write("handle_left_type", Arg::Str("FREE"))?;
        point.write("handle_right_type", Arg::Str("FREE"))?;
        point.write(
            "handle_left",
            Arg::Array(&[
                (t - before) * fps,
                value - before * keys.tangent(key, component, false) * scale,
            ]),
        )?;
        point.write(
            "handle_right",
            Arg::Array(&[
                (t + after) * fps,
                value + after * keys.tangent(key, component, true) * scale,
            ]),
        )?;
    }
    curve.invoke("update")
}

/// Write sampled values that have no key-level equivalent (a nonlinear mapping, a reciprocal) as
/// linear keys at the original sample times.
fn write_values(
    bag: R,
    path: &str,
    index: usize,
    times: &[f32],
    values: &[f32],
    step: bool,
    fps: f32,
) -> Result<()> {
    let curve = bag
        .ptr("fcurves")?
        .make("new", &[Arg::Str(path), Arg::Num(index as f64)])?;
    let points = curve.ptr("keyframe_points")?;
    points.exec("add", &[Arg::Num(times.len() as f64)])?;
    let mut co = times
        .iter()
        .zip(values)
        .flat_map(|(t, v)| [t * fps, *v])
        .collect::<Vec<_>>();
    points.put("co", &mut co)?;
    points.put_ints("interpolation", &mut vec![i32::from(!step); times.len()])?;
    curve.invoke("update")
}

/// An F-curve bag for `owner`, binding the action when no action drives it yet.
fn bag_for(owner: R, id_type: &str, label: &str, action: R, strip: R) -> Result<R> {
    let slot = action
        .ptr("slots")?
        .make("new", &[Arg::Str(id_type), Arg::Str(label)])?;
    let bag = strip.ptr("channelbags")?.make("new", &[Arg::Ptr(slot)])?;
    let data = owner.call("animation_data_create", &[])?;
    if data.opt("action")?.is_none() {
        data.set_ptr("action", Some(action))?;
        data.set_ptr("action_slot", Some(slot))?;
        return Ok(bag);
    }
    let track = data.ptr("nla_tracks")?.make("new", &[])?;
    track.write("name", Arg::Str(&action.string("name")?))?;
    let name = action.string("name")?;
    let nla = track
        .ptr("strips")?
        .make("new", &[Arg::Str(&name), Arg::Num(1.), Arg::Ptr(action)])?;
    nla.set_ptr("action_slot", Some(slot))?;
    track.set_bool("mute", true)?;
    Ok(bag)
}

/// The Blender property a camera or light pointer animates, with its factor and width.
fn data_pointer(
    pointer: &str,
    cameras: &[Option<R>],
    lights: &[Option<R>],
) -> Option<(R, &'static str, String, f64, usize)> {
    if let Some(rest) = pointer.strip_prefix("/cameras/") {
        let (index, path) = rest.split_once('/')?;
        let camera = cameras
            .get(index.parse::<usize>().ok()?)
            .copied()
            .flatten()?;
        let (property, scale, width) = match path {
            "perspective/yfov" => ("angle", 1., 1),
            "perspective/znear" => ("clip_start", 1., 1),
            "perspective/zfar" => ("clip_end", 1., 1),
            // Blender's ortho_scale spans the larger glTF half extent, so one axis animation
            // scales the square view.
            "orthographic/xmag" | "orthographic/ymag" => ("ortho_scale", 2., 1),
            _ => return None,
        };
        return Some((camera, "CAMERA", property.to_owned(), scale, width));
    }
    let rest = pointer.strip_prefix("/extensions/KHR_lights_punctual/lights/")?;
    let (index, path) = rest.split_once('/')?;
    let light = lights
        .get(index.parse::<usize>().ok()?)
        .copied()
        .flatten()?;
    // The static light importer writes energy = intensity / 683 for a SUN and
    // intensity * 4*pi / 683 for point and spot lights; an animated light must use the same
    // scale as its static value in the same file.
    let sun = light.string("type").is_ok_and(|kind| kind == "SUN");
    let (property, scale, width) = match path {
        "intensity" if sun => ("energy", 1. / 683., 1),
        "intensity" => ("energy", super::LIGHT_SCALE / 683., 1),
        "color" => ("color", 1., 3),
        // A directional light has no range; animating one would invent a cutoff the light does
        // not have.
        "range" if sun => return None,
        "range" => ("cutoff_distance", 1., 1),
        _ => return None,
    };
    Some((light, "LIGHT", property.to_owned(), scale, width))
}

/// Camera and light pointers, as F-curves on their data blocks.
#[allow(clippy::too_many_arguments)]
fn data_block_curves(
    input: &Input,
    anim: &Value,
    cameras: &[Option<R>],
    lights: &[Option<R>],
    action: R,
    strip: R,
    fps: f32,
    warnings: &mut Vec<String>,
) -> Result<()> {
    type Entries = Vec<(String, f64, usize, Value)>;
    let mut groups: Vec<(u64, R, &'static str, Entries)> = Vec::new();
    for channel in items(&anim["channels"]) {
        let Some(pointer) = pointer(channel) else {
            continue;
        };
        if pointer.starts_with("/nodes/")
            || pointer.starts_with("/meshes/")
            || pointer.starts_with("/materials/")
        {
            continue;
        }
        let sampler = items(&anim["samplers"])
            .get(index(&channel["sampler"])?)
            .ok_or("invalid pointer sampler")?
            .clone();
        let Some((owner, kind, property, scale, width)) = data_pointer(pointer, cameras, lights)
        else {
            warnings.push(format!(
                "KHR_animation_pointer target '{pointer}' has no Blender equivalent and was not imported"
            ));
            continue;
        };
        let entry = (property, scale, width, sampler);
        match groups.iter_mut().find(|(id, ..)| *id == owner.0.to_bits()) {
            Some((_, _, _, entries)) => entries.push(entry),
            None => groups.push((owner.0.to_bits(), owner, kind, vec![entry])),
        }
    }
    for (_, owner, kind, entries) in groups {
        let label = owner.string("name")?;
        let bag = bag_for(owner, kind, &label, action, strip)?;
        // Custom distance is a point/spot property; enabling it on a SUN adds a cutoff the
        // static importer never sets.
        if kind == "LIGHT" && !owner.string("type").is_ok_and(|kind| kind == "SUN") {
            owner.set_bool("use_custom_distance", true)?;
        }
        for (property, scale, width, sampler) in entries {
            let keys = Keys::read(input, &sampler, width)?;
            for component in 0..width {
                write_curve(bag, &property, component, &keys, component, scale, fps)?;
            }
        }
    }
    Ok(())
}

/// The `nodes[i].inputs[j].default_value` path of a socket's owning node.
fn socket_path(socket: R) -> Result<String> {
    let node = socket.ptr("node")?;
    let dir = if socket.boolean("is_output")? {
        "outputs"
    } else {
        "inputs"
    };
    let identifier = socket.string("identifier")?;
    let index = node
        .ptr(dir)?
        .items()?
        .iter()
        .position(|s| s.string("identifier").is_ok_and(|id| id == identifier))
        .ok_or("unknown socket")?;
    Ok(format!(
        "nodes[{}].{dir}[{index}].default_value",
        serde_json::json!(node.string("name")?)
    ))
}

/// Write one component of `keys` into a socket's F-curve, once per socket and component.
#[allow(clippy::too_many_arguments)]
fn direct(
    bag: R,
    seen: &mut HashSet<(u64, usize)>,
    socket: R,
    index: usize,
    keys: &Keys,
    component: usize,
    scale: f64,
    fps: f32,
) -> Result<()> {
    if !seen.insert((socket.0.to_bits(), index)) {
        return Ok(());
    }
    let path = socket_path(socket)?;
    write_curve(bag, &path, index, keys, component, scale, fps)
}

/// Write sampled values for a socket: a derived channel has no key-level equivalent.
fn sampled(
    bag: R,
    seen: &mut HashSet<(u64, usize)>,
    socket: R,
    index: usize,
    keys: &Keys,
    values: Vec<f32>,
    fps: f32,
) -> Result<()> {
    if !seen.insert((socket.0.to_bits(), index)) {
        return Ok(());
    }
    let path = socket_path(socket)?;
    write_values(bag, &path, index, &keys.times, &values, keys.step, fps)
}

/// Material pointers, as F-curves on the material's shader nodes.
#[allow(clippy::too_many_arguments)]
pub(super) fn material(
    input: &Input,
    anim: &Value,
    mats: &[R],
    cameras: &[Option<R>],
    lights: &[Option<R>],
    action: R,
    strip: R,
    fps: f32,
    warnings: &mut Vec<String>,
) -> Result<()> {
    data_block_curves(input, anim, cameras, lights, action, strip, fps, warnings)?;
    let mut targets: HashMap<usize, HashMap<&str, &Value>> = HashMap::new();
    for c in items(&anim["channels"]) {
        let Some((id, path)) = pointer(c)
            .and_then(|s| s.strip_prefix("/materials/"))
            .and_then(|s| s.split_once('/'))
        else {
            continue;
        };
        let id = id
            .parse::<usize>()
            .map_err(|_| "invalid material pointer")?;
        let sampler = items(&anim["samplers"])
            .get(index(&c["sampler"])?)
            .ok_or("invalid pointer sampler")?;
        targets.entry(id).or_default().insert(path, sampler);
    }
    let mut ids = targets.keys().copied().collect::<Vec<_>>();
    ids.sort_unstable();
    for id in ids {
        let tree = mats
            .get(id)
            .ok_or("material pointer out of bounds")?
            .ptr("node_tree")?;
        let fields = tracks::bindings(tree);
        let mut keys = HashMap::new();
        let mut matched: HashSet<&str> = HashSet::new();
        for f in &fields {
            let Some(sampler) = targets[&id].get(f.path.as_str()) else {
                continue;
            };
            matched.insert(f.path.as_str());
            let width = match f.source {
                Source::Base(..) => 4,
                Source::Color(_) | Source::Emission(_, _, false) => 3,
                Source::Transform(_, 0 | 2) => 2,
                _ => 1,
            };
            keys.insert(f.path.clone(), Keys::read(input, sampler, width)?);
        }
        let mut unmapped: Vec<&str> = targets[&id]
            .keys()
            .copied()
            .filter(|path| !matched.contains(path))
            .collect();
        unmapped.sort_unstable();
        for path in unmapped {
            warnings.push(format!(
                "material {id}: KHR_animation_pointer target '{path}' has no Blender equivalent and was not imported"
            ));
        }
        if keys.is_empty() {
            continue;
        }
        let label = mats[id].string("name")?;
        let bag = bag_for(tree, "NODETREE", &label, action, strip)?;
        let mut seen = HashSet::new();
        for f in fields {
            let Some(k) = keys.get(&f.path) else { continue };
            match f.source {
                Source::Scalar(s, m) => direct(bag, &mut seen, s, 0, k, 0, 1. / m as f64, fps)?,
                Source::Inverse(s) => {
                    let values = k
                        .scalars(0)
                        .iter()
                        .map(|&v| if v > 0. { 1. / v } else { 0. })
                        .collect();
                    sampled(bag, &mut seen, s, 0, k, values, fps)?
                }
                Source::Complement(s) => {
                    let values = k.scalars(0).iter().map(|v| 1. - v).collect();
                    sampled(bag, &mut seen, s, 0, k, values, fps)?
                }
                Source::Color(s)
                | Source::Base(Some(s), _)
                | Source::Emission(Some(s), _, false) => {
                    for component in 0..3 {
                        direct(bag, &mut seen, s, component, k, component, 1., fps)?;
                    }
                }
                Source::Emission(_, Some(s), true) => direct(bag, &mut seen, s, 0, k, 0, 1., fps)?,
                Source::Transform(n, i) => {
                    let inputs = n.ptr("inputs")?;
                    let socket = inputs
                        .named(["Location", "Rotation", "Scale"][i])?
                        .ok_or("missing mapping input")?;
                    if i == 0 {
                        let prefix = f
                            .path
                            .strip_suffix("offset")
                            .ok_or("invalid mapping path")?;
                        let scale = keys.get(&format!("{prefix}scale"));
                        let rotation = keys.get(&format!("{prefix}rotation"));
                        let sy = inputs
                            .named("Scale")?
                            .ok_or("no scale")?
                            .array("default_value")?[1];
                        let rz = inputs
                            .named("Rotation")?
                            .ok_or("no rotation")?
                            .array("default_value")?[2];
                        for component in 0..2 {
                            let values = (0..k.times.len())
                                .map(|key| {
                                    let scale = scale.map_or(sy, |k| k.value(key, 1));
                                    let angle = rotation.map_or(rz, |k| k.value(key, 0));
                                    if component == 0 {
                                        k.value(key, 0) + scale * angle.sin()
                                    } else {
                                        1. - k.value(key, 1) - scale * angle.cos()
                                    }
                                })
                                .collect();
                            sampled(bag, &mut seen, socket, component, k, values, fps)?;
                        }
                    } else if i == 1 {
                        sampled(bag, &mut seen, socket, 2, k, k.scalars(0), fps)?;
                    } else {
                        sampled(bag, &mut seen, socket, 0, k, k.scalars(0), fps)?;
                        sampled(bag, &mut seen, socket, 1, k, k.scalars(1), fps)?;
                    }
                }
                _ => (),
            }
            if let Source::Base(_, Some(s)) = f.source {
                direct(bag, &mut seen, s, 0, k, 3, 1., fps)?;
            }
        }
    }
    Ok(())
}
