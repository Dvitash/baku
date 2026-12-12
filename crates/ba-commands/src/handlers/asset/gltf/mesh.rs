//! Bulk-read point and corner attributes, then split only at attribute seams.
//! A primitive owns its vertex table: indices never cross material boundaries.
use super::{Doc, R, Result, material, morph::Morph, skin::Weights};
use glam::Vec3;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

struct Attribute {
    name: String,
    width: usize,
    data: Vec<f32>,
    point: bool,
}

fn xyz(mut values: Vec<f32>, round: bool) -> Vec<f32> {
    for v in values.as_chunks_mut::<3>().0 {
        let mut a = Vec3::new(v[0], v[2], -v[1]);
        if round {
            a = Vec3::from_array(a.to_array().map(|x| (x * 1e4).round_ties_even() / 1e4));
        }
        v.copy_from_slice(&a.to_array());
    }
    values
}

fn attributes(doc: &mut Doc, mesh: R) -> Result<Vec<Attribute>> {
    let mut attrs = vec![
        Attribute {
            name: "POSITION".into(),
            width: 3,
            data: xyz(mesh.ptr("vertices")?.floats("co", 3)?, false),
            point: true,
        },
        Attribute {
            name: "NORMAL".into(),
            width: 3,
            data: xyz(mesh.ptr("corner_normals")?.floats("vector", 3)?, true),
            point: false,
        },
    ];
    for v in attrs[1].data.as_chunks_mut::<3>().0 {
        let normal = Vec3::from_slice(v).try_normalize().unwrap_or(Vec3::Y);
        v.copy_from_slice(&normal.to_array());
    }
    for (i, layer) in mesh.ptr("uv_layers")?.items()?.into_iter().enumerate() {
        let mut data = layer.ptr("uv")?.floats("vector", 2)?;
        for v in data.iter_mut().skip(1).step_by(2) {
            *v = 1. - *v;
        }
        attrs.push(Attribute {
            name: format!("TEXCOORD_{i}"),
            width: 2,
            data,
            point: false,
        });
    }
    let tangents = if attrs.len() > 2 {
        match mesh.invoke("calc_tangents") {
            Ok(()) => true,
            Err(e) => {
                doc.warnings
                    .push(format!("{}: omitted tangents: {e}", mesh.string("name")?));
                false
            }
        }
    } else {
        false
    };
    if tangents {
        let loops = mesh.ptr("loops")?;
        let tangents = xyz(loops.floats("tangent", 3)?, true);
        let signs = loops.floats("bitangent_sign", 1)?;
        let data = tangents
            .as_chunks::<3>()
            .0
            .iter()
            .zip(signs)
            .flat_map(|(v, s)| [v[0], v[1], v[2], s.signum()])
            .collect();
        attrs.push(Attribute {
            name: "TANGENT".into(),
            width: 4,
            data,
            point: false,
        });
    }
    let layers = mesh.ptr("color_attributes")?;
    let render = layers.int("render_color_index")?;
    let colors = if render >= 0 && (render as usize) < layers.len()? {
        Some(layers.at(render as usize)?)
    } else {
        layers.opt("active_color")?
    };
    if let Some(colors) = colors {
        attrs.push(Attribute {
            name: "COLOR_0".into(),
            width: 4,
            data: colors
                .ptr("data")?
                .floats("color", 4)?
                .into_iter()
                .map(|c| c.clamp(0., 1.))
                .collect(),
            point: colors.string("domain")? == "POINT",
        });
    }
    Ok(attrs)
}

pub(super) fn write(
    doc: &mut Doc,
    ob: R,
    mesh: R,
    skin: Option<&Weights>,
    morphs: &[Morph],
) -> Result<Option<usize>> {
    mesh.invoke("calc_loop_triangles")?;
    let tris = mesh.ptr("loop_triangles")?;
    if tris.len()? == 0 {
        return Ok(None);
    }
    let corners = tris.ints("loops", 3)?;
    let materials = tris.ints("material_index", 1)?;
    let vertex = mesh.ptr("loops")?.ints("vertex_index", 1)?;
    let mut attrs = attributes(doc, mesh)?;
    // A skinned mesh node carries no local transform. Put its geometry
    // in world space so skinning starts from the same bind pose as Blender.
    let bind = if skin.is_some() {
        super::yup(ob.matrix("matrix_world")?)
    } else {
        glam::Mat4::IDENTITY
    };
    let normal_matrix = super::skin::inverse(bind).transpose();
    if skin.is_some() {
        for a in &mut attrs {
            for v in a.data.chunks_exact_mut(a.width) {
                let transformed = match a.name.as_str() {
                    "POSITION" => bind.transform_point3(Vec3::from_slice(v)),
                    "NORMAL" => normal_matrix
                        .transform_vector3(Vec3::from_slice(v))
                        .normalize_or_zero(),
                    "TANGENT" => bind
                        .transform_vector3(Vec3::from_slice(v))
                        .normalize_or_zero(),
                    _ => break,
                };
                v[..3].copy_from_slice(&transformed.to_array());
            }
        }
    }
    let vertex_count = attrs[0].data.len() / 3;
    if vertex.iter().any(|&v| v as usize >= vertex_count)
        || corners.iter().any(|&c| c as usize >= vertex.len())
        || attrs
            .iter()
            .any(|a| a.data.len() != a.width * if a.point { vertex_count } else { vertex.len() })
        || morphs
            .iter()
            .any(|m| m.delta.len() != vertex_count || m.normals.len() != vertex.len())
        || skin.is_some_and(|s| s.joints.len() != vertex_count || s.weights.len() != vertex_count)
    {
        return Err("mesh attribute lengths disagree with topology".into());
    }
    let slots = ob.ptr("material_slots")?;
    let mut groups = BTreeMap::<usize, Vec<usize>>::new();
    for (tri, slot) in corners.as_chunks::<3>().0.iter().zip(materials) {
        groups
            .entry(slot as usize)
            .or_default()
            .extend(tri.iter().map(|&c| c as usize));
    }
    let mut primitives = Vec::new();
    for (slot, loops) in groups {
        let mut primitive = json!({"attributes":{}});
        let mat = if slot < slots.len()? {
            slots.at(slot)?.opt("material")?
        } else {
            let mats = mesh.ptr("materials")?;
            if slot < mats.len()? {
                Some(mats.at(slot)?)
            } else {
                None
            }
        };
        if let Some(mat) = mat {
            primitive["material"] = json!(material::write(doc, mat)?);
        }
        let mut vertices = Vec::new();
        let mut indices = Vec::with_capacity(loops.len());
        let mut unique = HashMap::new();
        let mut key = vec![];
        for c in loops {
            let v = vertex[c] as usize;
            key.clear();
            key.push(v as u32);
            for a in attrs.iter().filter(|a| !a.point) {
                key.extend(
                    a.data[c * a.width..(c + 1) * a.width]
                        .iter()
                        .map(|x| if *x == 0. { 0 } else { x.to_bits() }),
                );
            }
            for morph in morphs {
                key.extend(morph.normals[c].map(f32::to_bits));
            }
            let index = if let Some(&idx) = unique.get(&key) {
                idx
            } else {
                let idx = vertices.len() as u32;
                vertices.push((v, c));
                unique.insert(key.clone(), idx);
                idx
            };
            indices.push(index);
        }
        for a in &attrs {
            let mut data = Vec::with_capacity(vertices.len() * a.width);
            for &(v, c) in &vertices {
                let start = if a.point { v } else { c } * a.width;
                data.extend_from_slice(&a.data[start..start + a.width]);
            }
            let kind = match a.width {
                2 => "VEC2",
                3 => "VEC3",
                _ => "VEC4",
            };
            primitive["attributes"][&a.name] =
                json!(doc.floats(kind, &data, a.name == "POSITION", true)?);
        }
        if let Some(s) = skin {
            let joints: Vec<_> = vertices.iter().flat_map(|&(v, _)| s.joints[v]).collect();
            let weights: Vec<_> = vertices.iter().flat_map(|&(v, _)| s.weights[v]).collect();
            primitive["attributes"]["JOINTS_0"] = json!(doc.joints(&joints)?);
            primitive["attributes"]["WEIGHTS_0"] =
                json!(doc.floats("VEC4", &weights, false, true)?);
        }
        primitive["indices"] = json!(doc.indices(&indices)?);
        if !morphs.is_empty() {
            let mut targets = vec![];
            for m in morphs {
                let delta: Vec<_> = vertices
                    .iter()
                    .flat_map(|&(v, _)| {
                        bind.transform_vector3(Vec3::from_array(m.delta[v]))
                            .to_array()
                    })
                    .collect();
                let normals: Vec<_> = vertices
                    .iter()
                    .flat_map(|&(_, c)| {
                        normal_matrix
                            .transform_vector3(Vec3::from_array(m.normals[c]))
                            .to_array()
                    })
                    .collect();
                targets.push(json!({"POSITION":doc.floats("VEC3",&delta,true,true)?,"NORMAL":doc.floats("VEC3",&normals,false,true)?}));
            }
            primitive["targets"] = Value::Array(targets);
        }
        primitives.push(primitive);
    }
    let mut out = json!({"name":ob.ptr("data")?.string("name")?,"primitives":primitives});
    if !morphs.is_empty() {
        out["weights"] = json!(morphs.iter().map(|m| m.weight).collect::<Vec<_>>());
        out["extras"] = json!({"targetNames":morphs.iter().map(|m|&m.name).collect::<Vec<_>>()});
    }
    Ok(Some(doc.push("meshes", out)))
}
