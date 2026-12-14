//! glTF 2.0 import. Decode the document in Rust, then build native data blocks
//! on the Blender thread, sharing a script's handle table if there is one.
mod geometry;
mod input;
mod materials;
mod motion;
mod pointers;
use super::{AXIS, R, Result, rna::Arg};
use crate::handlers::asset::scene::Handles;
use blender_sys::BlenderEngine;
use glam::{Mat4, Quat, Vec3};
use input::Input;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

/// The most (scene × node) links one import may create. Every scene links its own reachable
/// set, so a file with many scenes repeats that work; this bounds it before anything is built.
const MAX_SCENE_LINKS: usize = 4_000_000;

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}
fn index(value: &Value) -> Result<usize> {
    value
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| "invalid glTF index".into())
}
fn id(value: &Value) -> Result<Option<usize>> {
    if value.is_null() {
        Ok(None)
    } else {
        index(value).map(Some)
    }
}
fn array<const N: usize>(value: &Value, default: [f32; N]) -> Result<[f32; N]> {
    if value.is_null() {
        return Ok(default);
    }
    if items(value).len() != N {
        return Err("invalid glTF vector length".into());
    }
    let mut result = default;
    for (dst, v) in result.iter_mut().zip(items(value)) {
        *dst = v.as_f64().ok_or("invalid glTF vector")? as f32;
        if !dst.is_finite() {
            return Err("nonfinite glTF value".into());
        }
    }
    Ok(result)
}
fn position(v: &[f32]) -> [f32; 3] {
    [v[0], -v[2], v[1]]
}
fn rotation(v: &[f32]) -> [f32; 4] {
    [v[3], v[0], -v[2], v[1]]
}
fn transform(n: &Value) -> Result<Mat4> {
    if !n["matrix"].is_null() {
        return Ok(Mat4::from_cols_array(&array(
            &n["matrix"],
            Mat4::IDENTITY.to_cols_array(),
        )?));
    }
    let q = Quat::from_array(array(&n["rotation"], [0., 0., 0., 1.])?);
    if !q.is_normalized() {
        return Err("invalid node quaternion".into());
    }
    Ok(Mat4::from_scale_rotation_translation(
        Vec3::from_array(array(&n["scale"], [1.; 3])?),
        q,
        Vec3::from_array(array(&n["translation"], [0.; 3])?),
    ))
}
fn set_transform(ob: R, m: Mat4) -> Result<()> {
    let (s, q, t) = m.to_scale_rotation_translation();
    let q = if q.is_finite() {
        q.normalize()
    } else {
        Quat::IDENTITY
    };
    ob.write("rotation_mode", Arg::Str("QUATERNION"))?;
    ob.write("location", Arg::Array(&t.to_array()))?;
    ob.write("rotation_quaternion", Arg::Array(&[q.w, q.x, q.y, q.z]))?;
    ob.write("scale", Arg::Array(&s.to_array()))
}

/// A new object, linked into the scene's master collection. Imported nodes are created
/// unlinked with [`new_node`] and placed in their glTF scene's collection afterwards.
fn new_object(name: &str, data: Option<R>) -> Result<R> {
    let ob = new_node(name, data)?;
    R::context()?
        .ptr("scene")?
        .ptr("collection")?
        .ptr("objects")?
        .exec("link", &[Arg::Ptr(ob)])?;
    Ok(ob)
}

fn new_node(name: &str, data: Option<R>) -> Result<R> {
    R::data()?.ptr("objects")?.make(
        "new",
        &[Arg::Str(name), data.map(Arg::Ptr).unwrap_or(Arg::Null)],
    )
}

/// One custom property, written with the type its JSON value has.
///
/// Objects and data blocks get all their properties through the typed ID-property setter, so a
/// JSON integer becomes an `IDP_INT` and a JSON double an `IDP_DOUBLE` without writing a
/// temporary half-value first. Nested objects are flattened into dotted keys, and values with no
/// ID-property equivalent (string lists, mixed arrays) become JSON text, which `extras::extras`
/// reads back into the original shape.
fn extras(engine: &BlenderEngine, ob: R, values: &Value) -> Result<()> {
    let Some(values) = values.as_object() else {
        return Ok(());
    };
    let mut payload = serde_json::Map::new();
    for (key, value) in values {
        if key == "targetNames" || key.is_empty() {
            continue;
        }
        flatten(key, value, &mut payload)?;
    }
    for (key, value) in payload {
        set_typed(engine, ob, &key, &value)?;
    }
    Ok(())
}

/// Custom properties of a data block (mesh or point cloud extras).
pub(super) fn data_extras(engine: &BlenderEngine, data: R, values: &Value) -> Result<()> {
    let Some(values) = values.as_object() else {
        return Ok(());
    };
    let mut payload = serde_json::Map::new();
    for (key, value) in values {
        if key == "targetNames" || key.is_empty() {
            continue;
        }
        flatten(key, value, &mut payload)?;
    }
    for (key, value) in payload {
        set_typed(engine, data, &key, &value)?;
    }
    Ok(())
}

fn flatten(key: &str, value: &Value, out: &mut serde_json::Map<String, Value>) -> Result<()> {
    if key.len() > 63 {
        return Err(format!("extra '{key}' is longer than 63 bytes"));
    }
    match value {
        Value::Null => Ok(()),
        Value::Object(map) => {
            for (child, value) in map {
                flatten(&format!("{key}.{child}"), value, out)?;
            }
            Ok(())
        }
        Value::Array(items) if !items.iter().all(Value::is_number) => {
            out.insert(
                key.to_owned(),
                Value::String(serde_json::to_string(value).map_err(|e| e.to_string())?),
            );
            Ok(())
        }
        value => {
            out.insert(key.to_owned(), value.clone());
            Ok(())
        }
    }
}

/// The raw ID handle an encoded RNA handle (`handle * 65536 + type id`) names.
fn raw_handle(id: R) -> u64 {
    let encoded = id.0;
    if !encoded.is_finite() || encoded < 0.0 || encoded >= ((u64::MAX - 1) as f64) {
        u64::MAX
    } else {
        (encoded / 65_536.0) as u64
    }
}

/// The type tag and JSON text `engine.rna_idprop_set_typed` takes for one extras value.
fn typed_value(value: &Value) -> Result<(&'static str, String)> {
    Ok(match value {
        Value::Bool(flag) => ("bool", flag.to_string()),
        Value::Number(number) if number.is_i64() || number.is_u64() => ("int", number.to_string()),
        Value::Number(number) => ("float", number.to_string()),
        Value::String(text) => (
            "string",
            serde_json::to_string(text).map_err(|e| e.to_string())?,
        ),
        Value::Array(items) if items.iter().all(Value::is_number) => {
            let integers = items.iter().all(|item| item.is_i64() || item.is_u64());
            let tag = if integers { "int[]" } else { "float[]" };
            (tag, Value::Array(items.clone()).to_string())
        }
        other => (
            "string",
            serde_json::to_string(&other.to_string()).map_err(|e| e.to_string())?,
        ),
    })
}

fn set_typed(engine: &BlenderEngine, id: R, key: &str, value: &Value) -> Result<()> {
    let (tag, json) = typed_value(value)?;
    engine
        .rna_idprop_set_typed(raw_handle(id), key, tag, &json)
        .map_err(|error| format!("extras '{key}': {error}"))
}
fn camera(camera: &Value, name: &str) -> Result<R> {
    let cam = R::data()?.ptr("cameras")?.make("new", &[Arg::Str(name)])?;
    let kind = camera["type"].as_str().ok_or("missing camera type")?;
    let props = &camera[kind];
    let number = |k: &str, d: f64| Arg::Num(props[k].as_f64().unwrap_or(d));
    cam.write("clip_start", number("znear", 0.1))?;
    cam.write("clip_end", number("zfar", 1e12))?;
    match kind {
        "orthographic" => {
            cam.write("type", Arg::Str("ORTHO"))?;
            cam.write(
                "ortho_scale",
                Arg::Num(
                    2. * props["xmag"]
                        .as_f64()
                        .unwrap_or(1.)
                        .max(props["ymag"].as_f64().unwrap_or(1.)),
                ),
            )?;
        }
        "perspective" => {
            cam.write("sensor_fit", Arg::Str("VERTICAL"))?;
            cam.write("angle", number("yfov", 0.8))?;
        }
        _ => return Err(format!("unknown camera type {kind}")),
    }
    Ok(cam)
}

/// The punctual light's inverse intensity scale, shared with `KHR_animation_pointer` import.
const LIGHT_SCALE: f64 = 4. * std::f64::consts::PI;

fn light(light: &Value, name: &str) -> Result<R> {
    let kind = match light["type"].as_str() {
        Some("spot") => "SPOT",
        Some("point") => "POINT",
        Some("directional") => "SUN",
        _ => return Err("invalid punctual light type".into()),
    };
    let data = R::data()?
        .ptr("lights")?
        .make("new", &[Arg::Str(name), Arg::Str(kind)])?;
    let scale = if kind == "SUN" { 1. } else { LIGHT_SCALE };
    data.write(
        "energy",
        Arg::Num(light["intensity"].as_f64().unwrap_or(1.) * scale / 683.),
    )?;
    data.write("color", Arg::Array(&array(&light["color"], [1.; 3])?))?;
    if kind == "SPOT" {
        let outer = light["spot"]["outerConeAngle"]
            .as_f64()
            .unwrap_or(std::f64::consts::FRAC_PI_4);
        let inner = light["spot"]["innerConeAngle"].as_f64().unwrap_or(0.);
        if outer <= 0. || inner >= outer {
            return Err("invalid spot cone".into());
        }
        data.write("spot_size", Arg::Num(outer * 2.))?;
        data.write("spot_blend", Arg::Num(1. - inner / outer))?;
    }
    if let Some(range) = light["range"].as_f64() {
        data.set_bool("use_custom_distance", true)?;
        data.write("cutoff_distance", Arg::Num(range))?;
    }
    Ok(data)
}

/// Check the hierarchy before assigning parent pointers. Blender must never
/// see a graph with cycles or two distinct parents for the same node.
fn parents(nodes: &[Value]) -> Result<Vec<Option<usize>>> {
    let mut result = vec![None; nodes.len()];
    for (i, node) in nodes.iter().enumerate() {
        for child in items(&node["children"]) {
            let c = index(child)?;
            if c >= nodes.len() || result[c].replace(i).is_some() {
                return Err("invalid glTF child".into());
            }
        }
    }
    let mut seen = vec![false; nodes.len()];
    let mut stack: Vec<usize> = result
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.is_none().then_some(i))
        .collect();
    while let Some(i) = stack.pop() {
        seen[i] = true;
        for c in items(&nodes[i]["children"]) {
            stack.push(index(c)?);
        }
    }
    if seen.contains(&false) {
        return Err("glTF node cycle".into());
    }
    Ok(result)
}

/// The nodes each glTF scene reaches, in document order.
///
/// A node outside every scene is not part of the document's presentation and is not imported;
/// with several scenes the importer makes one collection per scene, as the stock importer does.
fn scene_membership(root: &Value, count: usize) -> Result<Vec<Vec<usize>>> {
    let scenes = items(&root["scenes"]);
    let nodes = items(&root["nodes"]);
    if scenes.is_empty() {
        return Ok(vec![(0..count).collect()]);
    }
    let mut membership = Vec::with_capacity(scenes.len());
    for scene in scenes {
        let mut seen = HashSet::new();
        let mut stack: Vec<usize> = items(&scene["nodes"])
            .iter()
            .map(index)
            .collect::<Result<_>>()?;
        while let Some(node) = stack.pop() {
            if node >= count {
                return Err("invalid glTF scene node".into());
            }
            if !seen.insert(node) {
                continue;
            }
            for child in items(&nodes[node]["children"]) {
                stack.push(index(child)?);
            }
        }
        let mut reached: Vec<usize> = seen.into_iter().collect();
        reached.sort_unstable();
        membership.push(reached);
    }
    Ok(membership)
}

/// Everything created between a capture and a rollback, and the user's state to restore.
struct Transaction {
    collections: Vec<(R, HashSet<u64>)>,
    /// The scene's KHR_materials_variants entries that existed before, so a failed import
    /// removes the ones its materials appended to the scene.
    scene_variants: Option<(R, HashSet<u64>)>,
    active: Option<R>,
    selection: Vec<R>,
    frame: i32,
    subframe: f32,
    mode: String,
}

impl Transaction {
    fn capture(ctx: R, scene: R) -> Result<Self> {
        let layer = ctx.ptr("view_layer")?.ptr("objects")?;
        let active = layer.opt("active")?;
        let selection = layer
            .items()?
            .into_iter()
            .filter(|ob| ob.call_bool("select_get").unwrap_or(false))
            .collect::<Vec<_>>();
        let mut collections = vec![];
        for kind in [
            "objects",
            "meshes",
            "pointclouds",
            "armatures",
            "cameras",
            "lights",
            "materials",
            "node_groups",
            "images",
            "actions",
            "collections",
        ] {
            let collection = R::data()?.ptr(kind)?;
            let before = collection
                .items()?
                .into_iter()
                .map(|v| v.0.to_bits())
                .collect::<HashSet<_>>();
            collections.push((collection, before));
        }
        // A snapshot that could not be read is not "no entries": it must not license removing
        // every variant on rollback.
        let scene_variants = scene
            .ptr("gltf2_KHR_materials_variants_variants")
            .ok()
            .and_then(|list| {
                list.items().ok().map(|items| {
                    (
                        list,
                        items.into_iter().map(|item| item.0.to_bits()).collect(),
                    )
                })
            });
        Ok(Self {
            collections,
            scene_variants,
            active,
            selection,
            frame: scene.int("frame_current")?,
            subframe: scene.num("frame_subframe")?,
            mode: ctx.string("mode").unwrap_or_else(|_| "OBJECT".into()),
        })
    }

    /// Remove every data block created since the capture, then put the frame, mode, active
    /// object and selection back. Every step is attempted: one failing cleanup must not hide
    /// the import error or leave later blocks behind.
    fn rollback(self, engine: &BlenderEngine, ctx: R, scene: R) -> Vec<String> {
        let mut errors = vec![];
        let remove_created = |collection: R, before: HashSet<u64>, errors: &mut Vec<String>| {
            let created = match collection.items() {
                Ok(items) => items,
                Err(error) => {
                    errors.push(error);
                    return;
                }
            };
            for item in created {
                if before.contains(&item.0.to_bits()) {
                    continue;
                }
                if let Err(error) = collection.exec("remove", &[Arg::Ptr(item), Arg::Bool(true)]) {
                    errors.push(format!("could not remove a created data block: {error}"));
                }
            }
        };
        for (collection, before) in self.collections {
            remove_created(collection, before, &mut errors);
        }
        if let Some((list, before)) = self.scene_variants {
            remove_created(list, before, &mut errors);
        }
        if let Err(error) = scene.frame_set(self.frame, self.subframe) {
            errors.push(format!("could not restore the frame: {error}"));
        }
        // Reactivate the user's object before switching mode back: mode_set acts on the active
        // object, so the reverse order applied the old mode to the object the import left
        // active. `set_mode` maps context names (EDIT_MESH → EDIT) and checks the operator's
        // JSON `ok`, which `op_call_json` succeeding does not imply.
        if let Ok(layer) = ctx.ptr("view_layer").and_then(|layer| layer.ptr("objects")) {
            if let Err(error) = layer.set_ptr("active", self.active) {
                errors.push(format!("could not restore the active object: {error}"));
            }
            for ob in &self.selection {
                if let Err(error) = ob.exec("select_set", &[Arg::Bool(true)]) {
                    errors.push(format!("could not restore a selection: {error}"));
                }
            }
        }
        if self.mode != "OBJECT" {
            let current = ctx.string("mode").unwrap_or_else(|_| "OBJECT".into());
            if current != self.mode
                && let Err(error) = crate::handlers::asset::scene::set_mode(engine, &self.mode)
            {
                errors.push(format!("could not restore {} mode: {error}", self.mode));
            }
        }
        if let Err(error) = engine.depsgraph_update() {
            errors.push(format!("could not update the depsgraph: {}", error.message));
        }
        errors
    }
}

/// The absolute paths of the file's libraries, as `asset.load` reports them.
fn library_inventory() -> Vec<String> {
    let Ok(libraries) = R::data().and_then(|data| data.ptr("libraries")) else {
        return vec![];
    };
    libraries
        .items()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|library| {
            library
                .string("filepath_abs")
                .or_else(|_| library.string("filepath"))
                .ok()
                .filter(|path| !path.is_empty())
        })
        .collect()
}

pub(crate) fn load(engine: &BlenderEngine, path: &Path, options: &Value) -> Result<Value> {
    let input = Input::open(path)?;
    let root = &input.root;
    let nodes = items(&root["nodes"]);
    let parents = parents(nodes)?;
    let membership = scene_membership(root, nodes.len())?;
    let reachable: HashSet<usize> = membership.iter().flatten().copied().collect();
    let links = nodes.len().saturating_mul(membership.len());
    if links > MAX_SCENE_LINKS {
        return Err(format!(
            "the file links {links} scene/node pairs, above the {MAX_SCENE_LINKS} link budget"
        ));
    }
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let _guard = Handles::acquire()?;
    let ctx = R::context()?;
    let scene = ctx.ptr("scene")?;
    let transaction = Transaction::capture(ctx, scene)?;
    let result = build(
        engine,
        &input,
        &canonical,
        options,
        &parents,
        &membership,
        &reachable,
    );
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            let cleanup = transaction.rollback(engine, ctx, scene);
            if cleanup.is_empty() {
                Err(error)
            } else {
                Err(format!("{error}; cleanup: {}", cleanup.join("; ")))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build(
    engine: &BlenderEngine,
    input: &Input,
    canonical: &Path,
    options: &Value,
    parents: &[Option<usize>],
    membership: &[Vec<usize>],
    reachable: &HashSet<usize>,
) -> Result<Value> {
    let root = &input.root;
    let nodes = items(&root["nodes"]);
    let ctx = R::context()?;
    let scene = ctx.ptr("scene")?;
    let mut warnings = Vec::new();
    let skipped = nodes.len().saturating_sub(reachable.len());
    if skipped > 0 {
        warnings.push(format!(
            "{skipped} node(s) belong to no glTF scene and were not imported"
        ));
    }
    let mats = materials::read(input, options, &mut warnings)?;
    let cameras_count = items(&root["cameras"]).len();
    let lights_count = items(&root["extensions"]["KHR_lights_punctual"]["lights"]).len();
    let mut cameras = vec![None; cameras_count];
    let mut lights = vec![None; lights_count];
    let mut objects = vec![None; nodes.len()];
    let mut mesh_objects = vec![None; nodes.len()];
    let mut names = vec![];
    let mut shadowed: Vec<Value> = vec![];
    // Objects that belong to a node without being its own object (a secondary camera or light
    // component, or the copies of a gpu-instanced node), linked with it below.
    let mut attached: HashMap<usize, Vec<R>> = HashMap::new();
    let mut mesh_cache = HashMap::new();
    let mut skeletons = vec![];
    let mut joints = HashSet::new();
    // Skeleton armatures are linked to the scene when they are created; linking them again
    // with their node would be a duplicate.
    let mut already_linked: HashSet<u64> = HashSet::new();
    for (i, skin) in items(&root["skins"]).iter().enumerate() {
        let skeleton = motion::skeleton(
            engine,
            input,
            i,
            skin,
            parents,
            options["guess_original_bind_pose"] != false,
        )?;
        for &j in &skeleton.ids {
            joints.insert(j);
        }
        if let Some(id) = skeleton.parent {
            objects[id] = Some(skeleton.ob);
        }
        names.push(skeleton.ob.string("name")?);
        already_linked.insert(skeleton.ob.0.to_bits());
        skeletons.push(skeleton);
    }
    for (i, node) in nodes.iter().enumerate() {
        if joints.contains(&i) || !reachable.contains(&i) {
            continue;
        }
        let fallback = format!("Node_{i}");
        let mut name = node["name"].as_str().map(str::to_owned).unwrap_or(fallback);
        let mut correction = Mat4::IDENTITY;
        let ob = if let Some(existing) = objects[i] {
            existing
        } else if let Some(m) = id(&node["mesh"])? {
            let mesh = items(&root["meshes"])
                .get(m)
                .ok_or("mesh index out of range")?;
            let points = geometry::is_pointcloud(mesh, options);
            let default_name = format!("{}_{m}", if points { "PointCloud" } else { "Mesh" });
            let mesh_name = mesh["name"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or(default_name);
            if node["name"].is_null() {
                name = mesh_name.clone();
            }
            let skin = id(&node["skin"])?
                .map(|s| skeletons.get(s).ok_or("skin index out of range"))
                .transpose()?;
            // Per-node morph weights make the shape-key values node-specific, so such a
            // node cannot share the mesh data of its siblings.
            let weights = node["weights"].as_array().filter(|w| !w.is_empty());
            // Shape key actions belong to mesh data. Instances with
            // independent weights need independent key datablocks.
            let shared = skin.is_none()
                && weights.is_none()
                && !items(&mesh["primitives"])
                    .iter()
                    .any(|p| p["targets"].is_array());
            let data = if shared && let Some(&data) = mesh_cache.get(&m) {
                data
            } else {
                let collection = if points { "pointclouds" } else { "meshes" };
                R::data()?
                    .ptr(collection)?
                    .make("new", &[Arg::Str(&mesh_name)])?
            };
            let instance = &node["extensions"]["EXT_mesh_gpu_instancing"]["attributes"];
            let split = instance.is_object()
                || skin.is_some()
                    && (!items(&node["children"]).is_empty()
                        || items(&root["animations"]).iter().any(|a| {
                            items(&a["channels"])
                                .iter()
                                .any(|c| c["target"]["node"] == i)
                        }));
            let holder = if split {
                Some(new_node(&name, None)?)
            } else {
                None
            };
            let ob = new_node(if split { &mesh_name } else { &name }, Some(data))?;
            mesh_objects[i] = Some(ob);
            if !shared || !mesh_cache.contains_key(&m) {
                geometry::populate(
                    engine,
                    input,
                    mesh,
                    ob,
                    data,
                    &mats,
                    skin,
                    points,
                    options,
                    weights.map(Vec::as_slice),
                )?;
                if skin.is_none() {
                    mesh_cache.insert(m, data);
                }
            }
            if let Some(skin) = skin {
                let modifier = ob
                    .ptr("modifiers")?
                    .make("new", &[Arg::Str("Armature"), Arg::Str("ARMATURE")])?;
                modifier.set_ptr("object", Some(skin.ob))?;
                ob.set_ptr("parent", Some(skin.ob))?;
            }
            if let Some(holder) = holder {
                if instance.is_object() {
                    let values = |key: &str, width: usize| -> Result<Option<Vec<f32>>> {
                        id(&instance[key])?
                            .map(|i| input.floats(i, width))
                            .transpose()
                    };
                    let t = values("TRANSLATION", 3)?;
                    let q = values("ROTATION", 4)?;
                    let s = values("SCALE", 3)?;
                    let counts = [
                        t.as_ref().map(|v| v.len() / 3),
                        q.as_ref().map(|v| v.len() / 4),
                        s.as_ref().map(|v| v.len() / 3),
                    ];
                    let count = counts
                        .iter()
                        .flatten()
                        .next()
                        .copied()
                        .ok_or("missing instancing transforms")?;
                    if count == 0
                        || count > 1_000_000
                        || counts.iter().flatten().any(|&c| c != count)
                    {
                        return Err("invalid instance counts".into());
                    }
                    for j in 0..count {
                        let child = if j == 0 {
                            ob
                        } else {
                            new_node(&mesh_name, Some(data))?
                        };
                        let pos = t
                            .as_ref()
                            .map_or(Vec3::ZERO, |v| Vec3::from_slice(&v[j * 3..]));
                        let rot = q
                            .as_ref()
                            .map_or(Quat::IDENTITY, |v| Quat::from_slice(&v[j * 4..]));
                        let scale = s
                            .as_ref()
                            .map_or(Vec3::ONE, |v| Vec3::from_slice(&v[j * 3..]));
                        if !rot.is_normalized() {
                            return Err("invalid instance quaternion".into());
                        }
                        set_transform(
                            child,
                            AXIS.transpose()
                                * Mat4::from_scale_rotation_translation(scale, rot, pos)
                                * AXIS,
                        )?;
                        child.set_ptr("parent", Some(holder))?;
                        if j != 0 {
                            names.push(child.string("name")?);
                            attached.entry(i).or_default().push(child);
                        }
                    }
                } else {
                    set_transform(ob, Mat4::IDENTITY)?;
                }
                names.push(ob.string("name")?);
                holder
            } else {
                ob
            }
        } else if let Some(idx) = id(&node["camera"])? {
            let prop = items(&root["cameras"])
                .get(idx)
                .ok_or("camera index out of range")?;
            correction = AXIS.transpose();
            let data = camera(prop, prop["name"].as_str().unwrap_or(&name))?;
            cameras[idx] = Some(data);
            new_node(&name, Some(data))?
        } else if let Some(idx) = id(&node["extensions"]["KHR_lights_punctual"]["light"])? {
            let prop = items(&root["extensions"]["KHR_lights_punctual"]["lights"])
                .get(idx)
                .ok_or("light index out of range")?;
            correction = AXIS.transpose();
            let data = light(prop, prop["name"].as_str().unwrap_or(&name))?;
            lights[idx] = Some(data);
            new_node(&name, Some(data))?
        } else {
            new_node(&name, None)?
        };
        // A node may carry a mesh and a camera or light. The secondary components become child
        // objects of the node's object instead of being dropped.
        for (kind, data) in [
            ("camera", id(&node["camera"])?),
            (
                "light",
                id(&node["extensions"]["KHR_lights_punctual"]["light"])?,
            ),
        ] {
            let Some(idx) = data else { continue };
            let (prop, data) = match kind {
                "camera" => {
                    if cameras[idx].is_some() {
                        continue;
                    }
                    let prop = items(&root["cameras"])
                        .get(idx)
                        .ok_or("camera index out of range")?;
                    let data = camera(prop, prop["name"].as_str().unwrap_or(&name))?;
                    cameras[idx] = Some(data);
                    (prop, data)
                }
                _ => {
                    if lights[idx].is_some() {
                        continue;
                    }
                    let prop = items(&root["extensions"]["KHR_lights_punctual"]["lights"])
                        .get(idx)
                        .ok_or("light index out of range")?;
                    let data = light(prop, prop["name"].as_str().unwrap_or(&name))?;
                    lights[idx] = Some(data);
                    (prop, data)
                }
            };
            let _ = prop;
            let child = new_node(&format!("{name}_{kind}"), Some(data))?;
            set_transform(child, AXIS.transpose())?;
            child.set_ptr("parent", Some(ob))?;
            names.push(child.string("name")?);
            attached.entry(i).or_default().push(child);
        }
        let m = if node["skin"].is_number() && ob.string("type")? == "MESH" {
            Mat4::IDENTITY
        } else {
            AXIS.transpose() * transform(node)? * AXIS * correction
        };
        if node["matrix"].is_null() && node["skin"].is_null() && correction == Mat4::IDENTITY {
            let loc = position(&array(&node["translation"], [0.; 3])?);
            let q = rotation(&array(&node["rotation"], [0., 0., 0., 1.])?);
            let [x, y, z] = array(&node["scale"], [1.; 3])?;
            ob.write("rotation_mode", Arg::Str("QUATERNION"))?;
            ob.write("location", Arg::Array(&loc))?;
            ob.write("rotation_quaternion", Arg::Array(&q))?;
            ob.write("scale", Arg::Array(&[x, z, y]))?;
        } else {
            set_transform(ob, m)?;
        }
        extras(engine, ob, &node["extras"])?;
        let actual = ob.string("name")?;
        // A name already taken in the file makes Blender rename the new object; report the
        // shadowing like asset.load does instead of hiding it.
        if actual != name && actual.starts_with(&name) {
            shadowed.push(json!({"type": "objects", "name": name}));
        }
        if objects[i].is_none() {
            names.push(actual);
        }
        objects[i] = Some(ob);
    }
    for (i, &parent) in parents.iter().enumerate() {
        if let (Some(ob), Some(p)) = (objects[i], parent)
            && (nodes[i]["skin"].is_null() || ob.string("type")? == "EMPTY")
            && reachable.contains(&i)
        {
            if let Some(parent) = objects[p] {
                ob.set_ptr("parent", Some(parent))?;
            } else if let Some(rig) = skeletons.iter().find(|rig| rig.ids.contains(&p)) {
                ob.set_ptr("parent", Some(rig.ob))?;
                ob.write("parent_type", Arg::Str("BONE"))?;
                let mut loc =
                    motion::local_translation(transform(&nodes[i])?.w_axis.truncate(), true);
                loc.y -= rig.lengths[rig.ids.iter().position(|&j| j == p).unwrap()];
                ob.write("location", Arg::Array(&loc.to_array()))?;
                let q = motion::BASIS.conjugate()
                    * Quat::from_array(
                        ob.array("rotation_quaternion")?
                            .try_into()
                            .map(|[w, x, y, z]: [f32; 4]| [x, y, z, w])
                            .map_err(|_| "bad rotation")?,
                    );
                ob.write("rotation_quaternion", Arg::Array(&[q.w, q.x, q.y, q.z]))?;
                ob.write(
                    "parent_bone",
                    Arg::Str(&rig.names[rig.ids.iter().position(|&j| j == p).unwrap()]),
                )?;
            }
        }
    }
    // Place each node's object in its glTF scene: the active one alone uses the scene's own
    // collection, several scenes each get a collection of their own.
    let multiple = membership.len() > 1;
    for (index, members) in membership.iter().enumerate() {
        let target = if multiple {
            let fallback = format!("Scene_{index}");
            let name = items(&root["scenes"])[index]["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .unwrap_or(&fallback);
            let collection = R::data()?
                .ptr("collections")?
                .make("new", &[Arg::Str(name)])?;
            scene
                .ptr("collection")?
                .ptr("children")?
                .exec("link", &[Arg::Ptr(collection)])?;
            Some(collection)
        } else {
            None
        };
        let objects_collection = match target {
            Some(collection) => collection.ptr("objects")?,
            None => scene.ptr("collection")?.ptr("objects")?,
        };
        for &node in members {
            if let Some(Some(ob)) = objects.get(node)
                && !already_linked.contains(&ob.0.to_bits())
            {
                objects_collection.exec("link", &[Arg::Ptr(*ob)])?;
            }
            for child in attached.get(&node).into_iter().flatten() {
                objects_collection.exec("link", &[Arg::Ptr(*child)])?;
            }
        }
    }
    if options["disable_bone_shape"] != true && !skeletons.is_empty() {
        motion::display(engine, &skeletons)?;
    }
    warnings.extend(motion::animate(
        input,
        &objects,
        &mesh_objects,
        &skeletons,
        scene,
        &mats,
        &cameras,
        &lights,
    )?);
    let selected = names.iter().collect::<HashSet<_>>();
    for ob in ctx.ptr("view_layer")?.ptr("objects")?.items()? {
        ob.exec(
            "select_set",
            &[Arg::Bool(selected.contains(&ob.string("name")?))],
        )?;
    }
    if let Some(active) = objects.iter().flatten().next() {
        ctx.ptr("view_layer")?
            .ptr("objects")?
            .set_ptr("active", Some(*active))?;
    }
    engine.depsgraph_update().map_err(|e| e.message)?;
    let mut result = json!({
        "path": canonical.to_string_lossy(),
        "link": false,
        "override": false,
        "loaded_count": names.len(),
        "datablocks": {"objects": names},
        "libraries": library_inventory(),
        "shadowed": shadowed,
    });
    ba_spec::deprecated::attach_warnings(&mut result, &warnings);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{flatten, scene_membership, typed_value};
    use serde_json::json;

    #[test]
    fn extras_keep_their_json_type() {
        assert_eq!(typed_value(&json!(true)).unwrap(), ("bool", "true".into()));
        assert_eq!(typed_value(&json!(7)).unwrap(), ("int", "7".into()));
        assert_eq!(typed_value(&json!(7.0)).unwrap(), ("float", "7.0".into()));
        assert_eq!(
            typed_value(&json!("text")).unwrap(),
            ("string", "\"text\"".into())
        );
        assert_eq!(
            typed_value(&json!([1, 2, 3])).unwrap(),
            ("int[]", "[1,2,3]".into())
        );
        assert_eq!(
            typed_value(&json!([1.5, 2.0])).unwrap(),
            ("float[]", "[1.5,2.0]".into())
        );
    }

    #[test]
    fn nested_extras_flatten_to_dotted_keys() {
        let mut out = serde_json::Map::new();
        flatten(
            "root",
            &json!({"child": {"deep": 2.0}, "list": [1, 2]}),
            &mut out,
        )
        .unwrap();
        assert_eq!(out["root.child.deep"], json!(2.0));
        assert_eq!(out["root.list"], json!([1, 2]));
        assert!(flatten(&"k".repeat(64), &json!(1), &mut out).is_err());
    }

    #[test]
    fn scene_membership_follows_scene_roots() {
        let root = json!({
            "nodes": [
                {"children": [1]},
                {"mesh": 0},
                {"mesh": 0}
            ],
            "scenes": [{"nodes": [0]}, {"nodes": [2]}]
        });
        assert_eq!(
            scene_membership(&root, 3).unwrap(),
            vec![vec![0, 1], vec![2]]
        );
        let unassigned = json!({"nodes": [{}, {}], "scenes": [{"nodes": [1]}]});
        assert_eq!(scene_membership(&unassigned, 2).unwrap(), vec![vec![1]]);
    }
}
