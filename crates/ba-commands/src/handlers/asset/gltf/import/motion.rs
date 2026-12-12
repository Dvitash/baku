use super::{
    AXIS, Arg, Input, R, Result, Value, id, index, items, new_object, position, rotation, transform,
};
use blender_sys::BlenderEngine;
use glam::Vec3;
use std::collections::HashMap;

pub(super) struct Skeleton {
    pub ob: R,
    pub parent: Option<usize>,
    pub ids: Vec<usize>,
    pub names: Vec<String>,
}

pub(super) fn skeleton(
    engine: &BlenderEngine,
    input: &Input,
    idx: usize,
    skin: &Value,
    parents: &[Option<usize>],
) -> Result<Skeleton> {
    let nodes = items(&input.root["nodes"]);
    let ids = items(&skin["joints"])
        .iter()
        .map(index)
        .collect::<Result<Vec<_>>>()?;
    if ids.is_empty() || ids.iter().any(|&i| i >= nodes.len()) {
        return Err("invalid glTF joints".into());
    }
    let lookup = ids
        .iter()
        .enumerate()
        .map(|(i, &j)| (j, i))
        .collect::<HashMap<_, _>>();
    let parent = ids
        .iter()
        .filter_map(|&j| parents[j])
        .find(|j| !lookup.contains_key(j))
        .filter(|&j| nodes[j]["mesh"].is_null());
    let name = parent
        .and_then(|i| nodes[i]["name"].as_str())
        .or_else(|| skin["name"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Armature_{idx}"));
    let rig = R::data()?
        .ptr("armatures")?
        .make("new", &[Arg::Str(&name)])?;
    let ob = new_object(&name, Some(rig))?;
    engine.depsgraph_update().map_err(|e| e.message)?;
    R::context()?
        .ptr("view_layer")?
        .ptr("objects")?
        .set_ptr("active", Some(ob))?;
    ob.exec("select_set", &[Arg::Bool(true)])?;
    let mode = |name: &str| -> Result<()> {
        let out = engine
            .op_call_json(
                "OBJECT_OT_mode_set",
                &format!(r#"{{"mode":"{name}"}}"#),
                None,
            )
            .map_err(|e| e.message)?;
        let result: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
        if result["ok"] != true {
            return Err(format!("cannot switch armature to {name}: {out}"));
        }
        Ok(())
    };
    mode("EDIT")?;
    let mut names = Vec::new();
    let setup = (|| {
        let bones = rig.ptr("edit_bones")?;
        let mut made = vec![];
        let mut matrices = vec![];
        for &joint in &ids {
            let default = format!("Bone_{joint}");
            let bone = bones.make(
                "new",
                &[Arg::Str(nodes[joint]["name"].as_str().unwrap_or(&default))],
            )?;
            names.push(bone.string("name")?);
            let mut matrix = transform(&nodes[joint])?;
            let mut p = parents[joint];
            while let Some(parent) = p.filter(|i| lookup.contains_key(i)) {
                matrix = transform(&nodes[parent])? * matrix;
                p = parents[parent];
            }
            // Blender builds the edit-bone basis from the single-precision
            // quarter-turn quaternion, evaluating its matrix in double precision.
            let q = f64::from(std::f32::consts::FRAC_1_SQRT_2);
            let cos = (1. - 2. * q * q) as f32;
            let sin = (2. * q * q) as f32;
            let correction = glam::Mat4::from_cols(
                glam::Vec4::X,
                glam::Vec4::new(0., cos, sin, 0.),
                glam::Vec4::new(0., -sin, cos, 0.),
                glam::Vec4::W,
            );
            let mut edit = correction * matrix;
            edit.w_axis = if parents[joint].is_some_and(|parent| lookup.contains_key(&parent)) {
                // Rotate the child's offset back into its parent's edit basis.
                let base = transform(&nodes[joint])?.w_axis.truncate();
                let parent = matrix * transform(&nodes[joint])?.inverse();
                correction * parent * (base * sin).extend(0.) + AXIS.transpose() * parent.w_axis
            } else {
                AXIS.transpose() * matrix.w_axis
            };
            matrices.push(edit);
            made.push(bone);
        }
        for (i, &joint) in ids.iter().enumerate() {
            let bone = made[i];
            let matrix = matrices[i];
            let head = matrix.w_axis.truncate();
            let length = items(&nodes[joint]["children"])
                .iter()
                .filter_map(|v| lookup.get(&(v.as_u64()? as usize)))
                .map(|&child| head.distance(matrices[child].w_axis.truncate()))
                .find(|&v| v > 1e-6)
                .unwrap_or(1.);
            let tail = head + matrix.y_axis.truncate();
            bone.write("head", Arg::Array(&head.to_array()))?;
            bone.write("tail", Arg::Array(&tail.to_array()))?;
            bone.write("length", Arg::Num(length as f64))?;
            bone.exec(
                "align_roll",
                &[Arg::Array(&matrix.z_axis.truncate().to_array())],
            )?;
            if let Some(p) = parents[joint].and_then(|j| lookup.get(&j)) {
                bone.set_ptr("parent", Some(made[*p]))?;
            }
        }
        Ok::<(), String>(())
    })();
    mode("OBJECT")?;
    setup?;
    Ok(Skeleton {
        ob,
        parent,
        ids,
        names,
    })
}

pub(super) fn animate(
    input: &Input,
    objects: &[Option<R>],
    mesh_objects: &[Option<R>],
    rigs: &[Skeleton],
    scene: R,
) -> Result<()> {
    let render = scene.ptr("render")?;
    let fps = render.num("fps")? / render.num("fps_base")?;
    for (clip, anim) in items(&input.root["animations"]).iter().enumerate() {
        let mut slots = HashMap::new();
        let name = anim["name"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Animation_{clip}"));
        let action = R::data()?.ptr("actions")?.make("new", &[Arg::Str(&name)])?;
        let layer = action.ptr("layers")?.make("new", &[Arg::Str("layer0")])?;
        let strip = layer.ptr("strips")?.make("new", &[Arg::Str("KEYFRAME")])?;
        let mut channels = items(&anim["channels"]).iter().collect::<Vec<_>>();
        channels.sort_by_key(|c| {
            let node = c["target"]["node"].as_u64().unwrap_or_default() as usize;
            let skinned = input.root["nodes"][node]["skin"].is_number();
            (skinned, node)
        });
        for channel in channels {
            let target = &channel["target"];
            let Some(node) = id(&target["node"])? else {
                continue;
            };
            let Some(path) = target["path"].as_str() else {
                continue;
            };
            let (mut owner, prefix) = if let Some(Some(ob)) = objects.get(node) {
                (*ob, String::new())
            } else if let Some((rig, bone)) = rigs.iter().find_map(|s| {
                s.ids
                    .iter()
                    .position(|&j| j == node)
                    .map(|i| (s, &s.names[i]))
            }) {
                (
                    rig.ob,
                    format!("pose.bones[{}].", serde_json::to_string(bone).unwrap()),
                )
            } else {
                return Err("animation target not found".into());
            };
            if path == "weights"
                && let Some(Some(mesh)) = mesh_objects.get(node)
            {
                owner = *mesh;
            }
            let obj_name = owner.string("name")?;
            let sampler = items(&anim["samplers"])
                .get(index(&channel["sampler"])?)
                .ok_or("invalid animation sampler")?;
            let times = input.floats(index(&sampler["input"])?, 1)?;
            let interp = sampler["interpolation"].as_str().unwrap_or("LINEAR");
            let cubic = interp == "CUBICSPLINE";
            let mut paths = Vec::new();
            let width = match path {
                "weights" => {
                    owner = owner.ptr("data")?.ptr("shape_keys")?;
                    for key in owner.ptr("key_blocks")?.items()?.iter().skip(1) {
                        paths.push((
                            format!(
                                "key_blocks[{}].value",
                                serde_json::to_string(&key.string("name")?).unwrap()
                            ),
                            0,
                        ));
                    }
                    paths.len()
                }
                "translation" | "scale" | "rotation" => {
                    let field = match path {
                        "translation" => "location",
                        "scale" => "scale",
                        _ => "rotation_quaternion",
                    };
                    let width = if path == "rotation" { 4 } else { 3 };
                    for i in 0..width {
                        paths.push((format!("{prefix}{field}"), i));
                    }
                    width
                }
                _ => continue,
            };
            let values = input.floats(
                index(&sampler["output"])?,
                if path == "weights" { 1 } else { width },
            )?;
            let stride = width * if cubic { 3 } else { 1 };
            if width == 0
                || times.is_empty()
                || times.len().checked_mul(stride) != Some(values.len())
            {
                return Err("invalid animation output count".into());
            }
            let rest = transform(&input.root["nodes"][node])?;
            let (_, rest_rot, rest_translation) = rest.to_scale_rotation_translation();
            let (slot, bag) = if let Some(&pair) = slots.get(&owner.0.to_bits()) {
                pair
            } else {
                let slot = action.ptr("slots")?.make(
                    "new",
                    &[
                        Arg::Str(if path == "weights" { "KEY" } else { "OBJECT" }),
                        Arg::Str(&obj_name),
                    ],
                )?;
                let bag = strip.ptr("channelbags")?.make("new", &[Arg::Ptr(slot)])?;
                let ad = owner.call("animation_data_create", &[])?;
                if ad.opt("action")?.is_none() {
                    ad.set_ptr("action", Some(action))?;
                    ad.set_ptr("action_slot", Some(slot))?;
                } else {
                    let track = ad.ptr("nla_tracks")?.make("new", &[])?;
                    track.write("name", Arg::Str(&name))?;
                    let nla = track.ptr("strips")?.make(
                        "new",
                        &[
                            Arg::Str(&name),
                            Arg::Num(scene.int("frame_start")? as f64),
                            Arg::Ptr(action),
                        ],
                    )?;
                    nla.set_ptr("action_slot", Some(slot))?;
                    track.set_bool("mute", true)?;
                }
                slots.insert(owner.0.to_bits(), (slot, bag));
                (slot, bag)
            };
            let _ = slot;
            for (component, (field, idx)) in paths.iter().enumerate() {
                let curve = bag
                    .ptr("fcurves")?
                    .make("new", &[Arg::Str(field), Arg::Num(*idx as f64)])?;
                if path != "weights" {
                    let group_name = if prefix.is_empty() {
                        "Object Transforms".to_owned()
                    } else {
                        input.root["nodes"][node]["name"]
                            .as_str()
                            .unwrap_or("Bone")
                            .to_owned()
                    };
                    let groups = bag.ptr("groups")?;
                    let group = match groups.named(&group_name)? {
                        Some(group) => group,
                        None => groups.make("new", &[Arg::Str(&group_name)])?,
                    };
                    curve.set_ptr("group", Some(group))?;
                }
                let points = curve.ptr("keyframe_points")?;
                points.exec("add", &[Arg::Num(times.len() as f64)])?;
                let read = |row: &[f32]| match path {
                    "translation" if prefix.is_empty() => position(row)[component],
                    "rotation" if prefix.is_empty() => rotation(row)[component],
                    "rotation" => {
                        let q = rest_rot.conjugate() * glam::Quat::from_slice(row);
                        [q.w, q.x, q.y, q.z][component]
                    }
                    "translation" => {
                        (rest_rot.conjugate() * (Vec3::from_slice(row) - rest_translation))
                            [component]
                    }
                    "scale" if prefix.is_empty() => row[[0, 2, 1][component]],
                    _ => row[component],
                };
                let mut co = times
                    .iter()
                    .enumerate()
                    .flat_map(|(i, t)| {
                        [
                            t * fps,
                            read(&values[i * stride + if cubic { width } else { 0 }..]),
                        ]
                    })
                    .collect::<Vec<_>>();
                points.put("co", &mut co)?;
                for (i, key) in points.items()?.iter().enumerate() {
                    key.write(
                        "interpolation",
                        Arg::Str(match interp {
                            "STEP" => "CONSTANT",
                            "CUBICSPLINE" => "BEZIER",
                            _ => "LINEAR",
                        }),
                    )?;
                    if cubic {
                        let t = times[i];
                        let before = if i == 0 { 0. } else { (t - times[i - 1]) / 3. };
                        let after = if i + 1 == times.len() {
                            0.
                        } else {
                            (times[i + 1] - t) / 3.
                        };
                        let v = co[i * 2 + 1];
                        key.write("handle_left_type", Arg::Str("FREE"))?;
                        key.write("handle_right_type", Arg::Str("FREE"))?;
                        key.write(
                            "handle_left",
                            Arg::Array(&[
                                (t - before) * fps,
                                v - before * read(&values[i * stride..]),
                            ]),
                        )?;
                        key.write(
                            "handle_right",
                            Arg::Array(&[
                                (t + after) * fps,
                                v + after * read(&values[i * stride + 2 * width..]),
                            ]),
                        )?;
                    }
                }
                curve.invoke("update")?;
            }
        }
    }
    Ok(())
}

pub(super) fn display(engine: &BlenderEngine, rigs: &[Skeleton]) -> Result<()> {
    let ctx = R::context()?;
    let collection_name = "glTF_not_exported";
    let collections = R::data()?.ptr("collections")?;
    let hidden = match collections.named(collection_name)? {
        Some(c) => c,
        None => {
            let c = collections.make("new", &[Arg::Str(collection_name)])?;
            ctx.ptr("scene")?
                .ptr("collection")?
                .ptr("children")?
                .exec("link", &[Arg::Ptr(c)])?;
            c.set_bool("hide_viewport", true)?;
            c.set_bool("hide_render", true)?;
            c
        }
    };
    engine
        .op_call_json(
            "MESH_OT_primitive_ico_sphere_add",
            r#"{"radius":1,"location":[0,0,0]}"#,
            None,
        )
        .map_err(|e| e.message)?;
    blender_sys::rna::sync(true);
    let shape = ctx.ptr("view_layer")?.ptr("objects")?.ptr("active")?;
    if shape.string("type")? != "MESH" {
        return Err("failed to create bone display object".into());
    }
    hidden.ptr("objects")?.exec("link", &[Arg::Ptr(shape)])?;
    ctx.ptr("collection")?
        .ptr("objects")?
        .exec("unlink", &[Arg::Ptr(shape)])?;
    for rig in rigs {
        for pose in rig.ob.ptr("pose")?.ptr("bones")?.items()? {
            pose.set_ptr("custom_shape", Some(shape))?;
            pose.set_bool("use_custom_shape_bone_size", false)?;
        }
    }
    Ok(())
}
