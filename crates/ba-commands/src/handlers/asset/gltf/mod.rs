//! Native glTF 2.0 export. All RNA access happens on the engine thread; the
//! document owns its buffers before temporary meshes or frame samples go away.
mod animation;
mod camera;
mod components;
mod doc;
mod draco;
mod extras;
pub(super) mod import;
mod instances;
mod ktx;
mod material;
mod mesh;
mod meshopt;
mod morph;
mod ordered;
use super::scene::rna;
mod skin;
mod texture;
mod variants;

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

/// The one basis conversion of an export, passed explicitly to every stage.
///
/// Node transforms, geometry, skin bind matrices and animation all take the same [`Axis`], so
/// `export_yup: false` cannot leave Z-up nodes over Y-up meshes. A thread-local would make the
/// conversion invisible at the call sites that must agree with each other.
#[derive(Clone, Copy, Debug)]
pub(super) struct Axis {
    y_up: bool,
}

impl Axis {
    /// glTF's own Y-up basis, the exporter's default.
    pub(super) const Y_UP: Self = Self { y_up: true };
    /// Blender's Z-up basis, written unconverted (`export_yup: false`).
    pub(super) const Z_UP: Self = Self { y_up: false };

    /// The 4x4 rotation from Blender axes to the export basis.
    fn matrix(self) -> Mat4 {
        if self.y_up { AXIS } else { Mat4::IDENTITY }
    }

    /// The same conversion applied to a whole transform (a change of basis).
    pub(super) fn transform(self, m: Mat4) -> Mat4 {
        let axis = self.matrix();
        axis * m * axis.transpose()
    }

    /// A point or direction in Blender axes, expressed in the export basis.
    pub(super) fn vector(self, v: Vec3) -> Vec3 {
        if self.y_up {
            Vec3::new(v.x, v.z, -v.y)
        } else {
            v
        }
    }
}

fn local(ob: R, parent: Option<R>, axis: Axis) -> Result<Mat4> {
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
                axis.matrix()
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
        * axis.transform(m)
        * correction(ob)?)
}

use super::scene::{self, decompose, guard::SceneRestoreGuard, with_mesh};

fn trs(node: &mut Value, m: Mat4) {
    let (translation, rotation, scale) = decompose(m);
    if translation != Vec3::ZERO {
        node["translation"] = json!(translation.to_array());
    }
    if !scale.abs_diff_eq(Vec3::ONE, 1e-6) {
        node["scale"] = json!(scale.to_array());
    }
    let rotation = if rotation.w < 0. { -rotation } else { rotation };
    if !rotation.abs_diff_eq(Quat::IDENTITY, 1e-6) {
        node["rotation"] = json!(rotation.to_array());
    }
}

pub(super) fn export(
    engine: &BlenderEngine,
    request: &ExportRequest,
    settings: &Value,
) -> Result<Value> {
    let axis = if settings["export_yup"].as_bool().unwrap_or(true) {
        Axis::Y_UP
    } else {
        Axis::Z_UP
    };
    let current_frame = settings["export_current_frame"].as_bool().unwrap_or(false);
    // Without `export_current_frame` the exporter starts from frame 0, as the add-on does.
    let mut guard = SceneRestoreGuard::capture(engine, if current_frame { None } else { Some(0) })?;
    let scene = guard.scene();
    let gathered = gather(engine, scene, request, settings, axis, &mut guard);
    // Finish the scene transaction first, then fold its errors into the gather result: a
    // restore failure must not hide the gather error, and vice versa.
    let (mut doc, names) = scene::combine(gathered, guard.finish())?;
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

fn gather(
    engine: &BlenderEngine,
    scene: R,
    request: &ExportRequest,
    settings: &Value,
    axis: Axis,
    guard: &mut SceneRestoreGuard<'_>,
) -> Result<(Doc, Vec<String>)> {
    let mut doc = Doc::new();
    doc.settings = settings.clone();
    doc.settings["export_apply"] = json!(request.apply_modifiers);
    doc.settings["export_draco_mesh_compression_enable"] =
        json!(request.compression == Compression::Draco);
    doc.root["scenes"][0]["name"] = json!(scene.string("name")?);
    if let Some(copyright) = settings["export_copyright"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        doc.root["asset"]["copyright"] = json!(copyright);
    }
    if doc.opt("export_extras", false)
        && let Some(extras) = extras::extras(&mut doc, scene)?
    {
        doc.root["scenes"][0]["extras"] = extras;
    }
    let mut objects = vec![];
    let mut names = vec![];
    let mut by_id = HashMap::new();
    let mut candidates = if doc.opt("use_active_collection", false) {
        let c = R::context()?
            .ptr("view_layer")?
            .ptr("active_layer_collection")?
            .ptr("collection")?;
        c.ptr(if doc.opt("use_active_collection_with_nested", true) {
            "all_objects"
        } else {
            "objects"
        })?
        .items()?
    } else {
        scene.ptr("objects")?.items()?
    };
    let mut renderable = std::collections::HashSet::new();
    if doc.opt("use_renderable", false) {
        instances::renderable(scene.ptr("collection")?, &mut renderable)?;
    }
    // Blender uses a natural sort (for example, .959 before .1000). The
    // order also determines the rows in EXT_mesh_gpu_instancing accessors.
    let names_by_id = candidates
        .iter()
        .map(|ob| Ok((ob.0.to_bits(), ob.string("name")?)))
        .collect::<Result<HashMap<_, _>>>()?;
    candidates
        .sort_by(|a, b| scene::natural(&names_by_id[&a.0.to_bits()], &names_by_id[&b.0.to_bits()]));
    // Serialize mesh and material resources on first use in the scene
    // hierarchy. Children follow the same natural order as scene roots.
    let mut children: HashMap<u64, Vec<R>> = HashMap::new();
    let mut roots = vec![];
    for ob in candidates.drain(..) {
        if let Some(parent) = ob.opt("parent")?
            && names_by_id.contains_key(&parent.0.to_bits())
        {
            children.entry(parent.0.to_bits()).or_default().push(ob);
        } else {
            roots.push(ob);
        }
    }
    roots.reverse();
    while let Some(ob) = roots.pop() {
        candidates.push(ob);
        if let Some(ch) = children.remove(&ob.0.to_bits()) {
            roots.extend(ch.into_iter().rev());
        }
    }
    let mut bone_shapes = std::collections::HashSet::new();
    for ob in &candidates {
        if ob.string("type")? == "ARMATURE"
            && let Some(pose) = ob.opt("pose")?
        {
            for bone in pose.ptr("bones")?.items()? {
                if let Some(shape) = bone.opt("custom_shape")? {
                    bone_shapes.insert(shape.0.to_bits());
                }
            }
        }
    }
    for ob in candidates {
        if bone_shapes.contains(&ob.0.to_bits()) && request.objects.is_empty() {
            continue;
        }
        let name = ob.string("name")?;
        if (!request.objects.is_empty() && !request.objects.contains(&name))
            || (request.selected_only && !ob.call_bool("select_get")?)
        {
            continue;
        }
        let kind = ob.string("type")?;
        if (kind == "CAMERA" && !doc.opt("export_cameras", false))
            || (kind == "LIGHT" && !doc.opt("export_lights", false))
            || (doc.opt("use_renderable", false)
                && (ob.boolean("hide_render")? || !renderable.contains(&ob.0.to_bits())))
            || (doc.opt("use_visible", false) && !ob.call_bool("visible_get")?)
        {
            continue;
        }
        let node = doc.push("nodes", json!({"name":name}));
        if doc.opt("export_extras", false)
            && let Some(extras) = extras::extras(&mut doc, ob)?
        {
            doc.root["nodes"][node]["extras"] = extras;
        }
        by_id.insert(ob.0.to_bits(), objects.len());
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
    // `export_skins: false` must not create a joint hierarchy at all: building it and then
    // clearing the list left orphan bone nodes and children under the armature in the file.
    if doc.opt("export_skins", true) {
        for obj in &mut objects {
            let ob = obj.ob;
            if ob.string("type")? == "ARMATURE" {
                obj.joints = skin::skeleton(&mut doc, ob, obj.node, axis)?;
            }
        }
    }
    for i in 0..objects.len() {
        let ob = objects[i].ob;
        let node = objects[i].node;
        let parent = ob
            .opt("parent")?
            .and_then(|p| by_id.get(&p.0.to_bits()).copied());
        objects[i].parent = parent.map(|p| objects[p].ob);
        let mut parent_node = parent.map(|p| objects[p].node);
        let mut transform = local(ob, objects[i].parent, axis)?;
        if let Some(p) = parent
            && ob.string("parent_type")? == "BONE"
        {
            let bone = ob.string("parent_bone")?;
            if let Some(joint) = objects[p].joints.iter().find(|j| j.name == bone) {
                parent_node = Some(joint.node);
                let rig = objects[p].ob;
                let pose = rig
                    .ptr("pose")?
                    .ptr("bones")?
                    .named(&bone)?
                    .ok_or("missing bone parent")?;
                let pose_world = skin::product(rig.matrix("matrix_world")?, pose.matrix("matrix")?);
                let rest_world = skin::product(
                    skin::product(rig.matrix("matrix_world")?, joint.rest),
                    axis.matrix(),
                );
                let delta = skin::product(
                    skin::inverse(skin::product(pose_world, axis.matrix())),
                    ob.matrix("matrix_world")?,
                );
                // The delta is already expressed against the converted pose, so only the
                // rest-to-parent part of the composition needs the change of basis.
                transform = axis.transform(skin::product(
                    skin::inverse(rest_world),
                    skin::product(rest_world, delta),
                ));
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
                        arm = by_id
                            .get(&rig.0.to_bits())
                            .map(|&j| &objects[j])
                            .filter(|a| !a.joints.is_empty());
                        if arm.is_some() {
                            break;
                        }
                    }
                }
                let base = (!request.apply_modifiers || modifiers.is_empty())
                    && ob.string("type")? == "MESH";
                // An armature modifier does not consume shape keys: its deformation is
                // disabled before the evaluated mesh is read, so the base mesh still carries
                // them. Dropping them here lost morphs of every rigged mesh.
                let morph_capable = base
                    || modifiers
                        .iter()
                        .all(|m| m.string("type").is_ok_and(|kind| kind == "ARMATURE"));
                let keys = if morph_capable && doc.opt("export_morph", true) {
                    morph::read(ob.ptr("data")?, axis)?
                } else {
                    vec![]
                };
                let mut write = |mesh: R| {
                    let weights = arm
                        .map(|a| skin::bind(&mut doc, ob, mesh, a, axis))
                        .transpose()?;
                    if let Some(index) =
                        mesh::write(&mut doc, ob, mesh, weights.as_ref(), &keys, axis)?
                    {
                        doc.root["nodes"][node]["mesh"] = json!(index);
                        if let Some(w) = weights {
                            let ibm = doc.floats("MAT4", &w.matrices, false, false)?;
                            doc.root["skins"][w.skin]["inverseBindMatrices"] = json!(ibm);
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
                if doc.opt("export_gn_mesh", false)
                    && modifiers
                        .iter()
                        .any(|m| m.string("type").as_deref() == Ok("NODES"))
                {
                    components::gather(&mut doc, ob, node, axis)?;
                }
                if doc.opt("export_morph_animation", true) {
                    objects[i].morphs = keys.iter().map(|k| k.key).collect();
                }
            }
            "POINTCLOUD" if doc.opt("export_pointclouds", true) => {
                if let Some(index) = mesh::pointcloud(&mut doc, ob.ptr("data")?, axis)? {
                    doc.root["nodes"][node]["mesh"] = json!(index);
                }
            }
            "CAMERA" | "LIGHT" => camera::write(&mut doc, ob, node, scene)?,
            _ => {}
        }
        let n = &mut doc.root["nodes"][node];
        trs(n, transform);
        if ob.string("parent_type")? == "BONE" {
            let (_, _, scale) = decompose(transform);
            if scale != Vec3::ONE {
                n["scale"] = json!(scale.to_array());
            }
        } else if let Some(q) = n.get_mut("rotation").and_then(Value::as_array_mut) {
            for v in &mut q[..3] {
                if v.as_f64().is_some_and(|x| x.abs() <= 2e-6) {
                    *v = json!(0);
                }
            }
        }
        attach(&mut doc, parent_node, node);
    }
    // Object children precede root bones in Blender's object hierarchy.
    for arm in objects.iter().filter(|o| !o.joints.is_empty()) {
        if let Some(children) = doc.root["nodes"][arm.node]
            .get_mut("children")
            .and_then(Value::as_array_mut)
        {
            children.sort_by_key(|id| arm.joints.iter().any(|b| *id == b.node));
        }
    }
    if doc.opt("export_hierarchy_full_collections", false) {
        instances::collections(&mut doc, scene, &objects)?;
    }
    instances::expand(&mut doc, scene, &objects, axis)?;
    if request.export_animations.unwrap_or(true) {
        animation::write(
            &mut doc,
            engine,
            scene,
            &objects,
            request.frame_range,
            axis,
            guard,
        )?;
        if doc.opt("export_pointer_animation", false)
            && !doc.opt("export_extras", false)
            && doc.setting("export_animation_mode", "ACTIONS") == "SCENE"
        {
            material::animate(&mut doc, engine, scene)?;
        }
    }
    if doc.opt("export_unused_images", false) {
        texture::unused_images(&mut doc)?;
    }
    instances::postorder(&mut doc)?;
    Ok((doc, names))
}
