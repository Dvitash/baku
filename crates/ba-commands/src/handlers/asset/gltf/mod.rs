//! Native glTF 2.0 export. All RNA access happens on the engine thread; the
//! document owns its buffers before temporary meshes or frame samples go away.
mod animation;
mod camera;
mod doc;
mod draco;
mod material;
mod mesh;
mod meshopt;
mod morph;
mod rna;
mod skin;
mod texture;

use super::{AssetFormat, Compression, ExportRequest};
use blender_sys::BlenderEngine;
use doc::Doc;
use glam::{Mat4, Quat, Vec3, Vec4};
use rna::R;
use serde_json::{Value, json};
use skin::Joint;
use std::{collections::HashMap, path::Path};

type Result<T> = std::result::Result<T, String>;

struct Object {
    ob: R,
    name: String,
    node: usize,
    parent: Option<R>,
    joints: Vec<Joint>,
    morphs: Vec<R>,
}

const AXIS: Mat4 = Mat4::from_cols(Vec4::X, Vec4::NEG_Z, Vec4::Y, Vec4::W);

fn yup(m: Mat4) -> Mat4 {
    AXIS * m * AXIS.transpose()
}

fn local(ob: R, parent: Option<R>) -> Result<Mat4> {
    let world = ob.matrix("matrix_world")?;
    let m = if let Some(parent) = parent {
        let inv = parent.matrix("matrix_world")?.inverse();
        if inv.is_finite() {
            inv * world
        } else {
            ob.matrix("matrix_local")?
        }
    } else {
        world
    };
    // A camera or light looks along local -Z in both conventions. Convert
    // its world space, but leave the axes inside that local frame alone.
    let correction = |ob: R| -> Result<Mat4> {
        Ok(
            if matches!(ob.string("type")?.as_str(), "CAMERA" | "LIGHT") {
                AXIS
            } else {
                Mat4::IDENTITY
            },
        )
    };
    Ok(parent
        .map(correction)
        .transpose()?
        .unwrap_or(Mat4::IDENTITY)
        .transpose()
        * yup(m)
        * correction(ob)?)
}

// Both static nodes and sampled channels need the same sign convention
// for mirrored objects, and zero scales must not produce NaN quaternions.
fn decompose(m: Mat4) -> (Vec3, Quat, Vec3) {
    let (scale, rotation, translation) = m.to_scale_rotation_translation();
    let rotation = if rotation.is_finite() {
        rotation.normalize()
    } else {
        Quat::IDENTITY
    };
    (translation, rotation, scale)
}

fn trs(node: &mut Value, m: Mat4) {
    let (translation, rotation, scale) = decompose(m);
    if translation != Vec3::ZERO {
        node["translation"] = json!(translation.to_array());
    }
    if scale != Vec3::ONE {
        node["scale"] = json!(scale.to_array());
    }
    if rotation != Quat::IDENTITY {
        node["rotation"] = json!(rotation.to_array());
    }
}

// A call from script.run shares the program's RNA handles. Starting a second
// table here would invalidate every object the caller still holds.
struct Handles(bool);
impl Drop for Handles {
    fn drop(&mut self) {
        if self.0 {
            blender_sys::rna::end();
        }
    }
}

pub(super) fn export(engine: &BlenderEngine, request: &ExportRequest) -> Result<Value> {
    let own = !crate::handlers::script::rna_active();
    if own {
        blender_sys::rna::begin().map_err(|e| e.message)?;
    }
    let _handles = Handles(own);
    let scene = R::context()?.ptr("scene")?;
    let frame = scene.int("frame_current")?;
    let subframe = scene.num("frame_subframe")?;
    engine.scene_set_frame(0).map_err(|e| e.message)?;
    let gathered = gather(engine, scene, request);
    scene.frame_set(frame, subframe)?;
    let (mut doc, names) = gathered?;
    let warnings = std::mem::take(&mut doc.warnings);
    let bytes = doc.write(
        Path::new(&request.path),
        request.format == AssetFormat::Glb,
        request.compression,
    )?;
    let mut result = json!({"objects":names,"bytes":bytes});
    ba_spec::deprecated::attach_warnings(&mut result, &warnings);
    Ok(result)
}

fn attach(doc: &mut Doc, parent: Option<usize>, node: usize) {
    let list = match parent {
        Some(p) => &mut doc.root["nodes"][p]["children"],
        None => &mut doc.root["scenes"][0]["nodes"],
    };
    if list.is_null() {
        *list = json!([]);
    }
    list.as_array_mut().unwrap().push(json!(node));
}

fn gather(engine: &BlenderEngine, scene: R, request: &ExportRequest) -> Result<(Doc, Vec<String>)> {
    let mut doc = Doc::new();
    doc.root["scenes"][0]["name"] = json!(scene.string("name")?);
    let mut objects = vec![];
    let mut names = vec![];
    let mut by_name = HashMap::new();
    for ob in scene.ptr("objects")?.items()? {
        let name = ob.string("name")?;
        if (!request.objects.is_empty() && !request.objects.contains(&name))
            || (request.selected_only && !ob.call_bool("select_get")?)
        {
            continue;
        }
        let node = doc.push("nodes", json!({"name":name}));
        by_name.insert(name.clone(), objects.len());
        names.push(name.clone());
        objects.push(Object {
            ob,
            name,
            node,
            parent: None,
            joints: vec![],
            morphs: vec![],
        });
    }
    if objects.is_empty() {
        doc.root["scenes"][0]
            .as_object_mut()
            .unwrap()
            .remove("nodes");
    }
    for obj in &mut objects {
        let ob = obj.ob;
        if ob.string("type")? == "ARMATURE" {
            obj.joints = skin::skeleton(&mut doc, ob, obj.node)?;
        }
    }
    for i in 0..objects.len() {
        let ob = objects[i].ob;
        let node = objects[i].node;
        let parent = ob
            .opt("parent")?
            .map(|p| p.string("name"))
            .transpose()?
            .and_then(|n| by_name.get(&n).copied());
        objects[i].parent = parent.map(|p| objects[p].ob);
        let mut parent_node = parent.map(|p| objects[p].node);
        let mut transform = local(ob, objects[i].parent)?;
        if let Some(p) = parent
            && ob.string("parent_type")? == "BONE"
        {
            let bone = ob.string("parent_bone")?;
            if let Some(joint) = objects[p].joints.iter().find(|j| j.name == bone) {
                parent_node = Some(joint.node);
                transform = (AXIS * joint.rest).inverse() * transform;
            }
        }
        match ob.string("type")?.as_str() {
            "MESH" | "CURVE" | "SURFACE" | "FONT" | "META" => {
                let modifiers = ob.ptr("modifiers")?.items()?;
                let mut arm = None;
                for modifier in &modifiers {
                    if modifier.string("type")? == "ARMATURE"
                        && let Some(rig) = modifier.opt("object")?
                    {
                        arm = by_name
                            .get(&rig.string("name")?)
                            .map(|&j| &objects[j])
                            .filter(|a| !a.joints.is_empty());
                        if arm.is_some() {
                            break;
                        }
                    }
                }
                let base = !request.apply_modifiers && ob.string("type")? == "MESH";
                let keys = if base {
                    morph::read(ob.ptr("data")?)?
                } else {
                    vec![]
                };
                let mut write = |mesh: R| {
                    let weights = arm.map(|a| skin::bind(&mut doc, ob, mesh, a)).transpose()?;
                    if let Some(index) = mesh::write(&mut doc, ob, mesh, weights.as_ref(), &keys)? {
                        doc.root["nodes"][node]["mesh"] = json!(index);
                        if let Some(w) = weights {
                            doc.root["nodes"][node]["skin"] = json!(w.skin);
                            transform = Mat4::IDENTITY;
                        }
                    }
                    Ok(())
                };
                if base {
                    write(ob.ptr("data")?)?;
                } else {
                    with_mesh(ob, &modifiers, request.apply_modifiers, write)?;
                }
                objects[i].morphs = keys.iter().map(|k| k.key).collect();
            }
            "CAMERA" | "LIGHT" => camera::write(&mut doc, ob, node, scene)?,
            _ => {}
        }
        trs(&mut doc.root["nodes"][node], transform);
        attach(&mut doc, parent_node, node);
    }
    if request.export_animations.unwrap_or(true) {
        animation::write(&mut doc, engine, scene, &objects, request.frame_range)?;
    }
    if !request.objects.is_empty() {
        names.clone_from(&request.objects);
    }
    Ok((doc, names))
}

// Evaluate the stack without baking the armature deformation into the bind mesh.
// Clear temporary geometry before restoring the modifiers (and re-evaluating).
fn with_mesh(
    ob: R,
    modifiers: &[R],
    apply: bool,
    write: impl FnOnce(R) -> Result<()>,
) -> Result<()> {
    let mut disabled = vec![];
    let result = (|| {
        let (owner, mesh) = if apply {
            for m in modifiers {
                if m.string("type")? == "ARMATURE" && m.boolean("show_viewport")? {
                    m.set_bool("show_viewport", false)?;
                    disabled.push(*m);
                }
            }
            let graph = R::context()?.call("evaluated_depsgraph_get", &[])?;
            let owner = ob.call("evaluated_get", &[graph])?;
            (owner, owner.evaluated_mesh(graph)?)
        } else {
            (ob, ob.call("to_mesh", &[])?)
        };
        let result = write(mesh);
        owner.invoke("to_mesh_clear")?;
        result
    })();
    let mut restore = Ok(());
    for m in disabled {
        restore = restore.and(m.set_bool("show_viewport", true));
    }
    restore.and(result)
}
