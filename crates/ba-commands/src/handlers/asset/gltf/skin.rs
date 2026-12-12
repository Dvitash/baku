//! glTF skins: the rest-pose joint hierarchy and per-vertex joint weights.
//!
//! Mirrors `blender/exp/skins.py`, `joints.py` and `primitive_extract.__get_bone_data`:
//! joint nodes under the armature node hold the rest transforms, the skin lists them with
//! inverse bind matrices, and every mesh vertex carries its strongest bone influences.
//!
//! As in Blender, skinned vertices are in Y-up world space; inverse bind matrices map them to bone space.

use std::cmp::Ordering;
use std::collections::HashMap;

use glam::Mat4;
use serde_json::{Value, json};

use super::{Doc, Object, R, Result, trs};

/// Blender's exporter drops influences at or below this weight (`min_influence`).
const MIN_INFLUENCE: f32 = 0.0001;
/// glTF's default bone-influence count per vertex.
const INFLUENCES: usize = 4;

/// A joint: its bone name, its glTF node and its rest transform in Blender armature space.
pub(super) struct Joint {
    pub name: String,
    pub node: usize,
    pub parent: Option<usize>,
    pub rest: Mat4,
}

/// A mesh's skin, with one joint set per mesh vertex (not per split loop vertex).
pub(super) struct Weights {
    pub skin: usize,
    pub joints: Vec<[u16; INFLUENCES]>,
    pub weights: Vec<[f32; INFLUENCES]>,
}

/// Creates the rest-pose joint nodes under the armature's node `node` and returns them.
///
/// Order matches the exporter: root bones then their descendants, siblings by natural name.
/// An object that is not an armature, or an armature without bones, yields no joints.
pub(super) fn skeleton(doc: &mut Doc, ob: R, node: usize) -> Result<Vec<Joint>> {
    if ob.string("type")? != "ARMATURE" {
        return Ok(Vec::new());
    }
    let pose_bones = ob.ptr("pose")?.ptr("bones")?;
    let count = pose_bones.len()?;
    if count == 0 {
        return Ok(Vec::new());
    }

    struct Bone {
        name: String,
        parent: Option<String>,
        rest: Mat4,
    }
    let mut bones = Vec::with_capacity(count);
    for pose_bone in pose_bones.items()? {
        let parent = pose_bone
            .opt("parent")?
            .map(|bone| bone.string("name"))
            .transpose()?;
        bones.push(Bone {
            name: pose_bone.string("name")?,
            parent,
            rest: pose_bone.ptr("bone")?.matrix("matrix_local")?,
        });
    }

    let by_name: HashMap<&str, usize> = bones
        .iter()
        .enumerate()
        .map(|(index, bone)| (bone.name.as_str(), index))
        .collect();
    let mut children = vec![Vec::new(); count];
    let mut roots = Vec::new();
    for (index, bone) in bones.iter().enumerate() {
        match bone
            .parent
            .as_deref()
            .and_then(|name| by_name.get(name))
            .copied()
        {
            Some(parent) if parent != index => children[parent].push(index),
            _ => roots.push(index),
        }
    }
    roots.sort_by(|&a, &b| natural(&bones[a].name, &bones[b].name));
    for siblings in &mut children {
        siblings.sort_by(|&a, &b| natural(&bones[a].name, &bones[b].name));
    }

    // Pre-order, so a parent's node exists before its children are attached to it.
    let mut order = Vec::with_capacity(count);
    let mut stack: Vec<usize> = roots.iter().rev().copied().collect();
    while let Some(index) = stack.pop() {
        order.push(index);
        stack.extend(children[index].iter().rev().copied());
    }

    let mut joints: Vec<Joint> = Vec::with_capacity(order.len());
    let mut placed: Vec<Option<usize>> = vec![None; count];
    for index in order {
        let bone = &bones[index];
        let parent = bone
            .parent
            .as_deref()
            .and_then(|name| by_name.get(name))
            .copied()
            .filter(|&parent| parent != index);
        // Rest transforms are armature-space in Blender and node-local in glTF. A root bone
        // additionally carries the Z-up to Y-up basis, exactly like the exporter's bone
        // correction matrix, so rest and animated transforms agree; deeper bones are relative
        // to their parent bone.
        let local = match parent.and_then(|parent| placed[parent]) {
            Some(parent) => inverse(joints[parent].rest) * bone.rest,
            None => super::AXIS * bone.rest,
        };
        let mut value = json!({ "name": bone.name.as_str() });
        trs(&mut value, local);
        let joint_node = doc.push("nodes", value);
        let attach_to = match parent.and_then(|parent| placed[parent]) {
            Some(parent) => joints[parent].node,
            None => node,
        };
        super::attach(doc, Some(attach_to), joint_node);
        placed[index] = Some(joints.len());
        joints.push(Joint {
            name: bone.name.clone(),
            node: joint_node,
            parent: parent.and_then(|parent| placed[parent]),
            rest: bone.rest,
        });
    }
    Ok(joints)
}

/// Creates the skin for mesh object `ob` from the armature's joints and the mesh's vertex groups.
pub(super) fn bind(doc: &mut Doc, ob: R, mesh: R, arm: &Object) -> Result<Weights> {
    if arm.joints.is_empty() {
        return Err(format!(
            "armature '{}' has no bones to bind a skin to",
            arm.name
        ));
    }
    let mut joint_of: HashMap<&str, u16> = HashMap::with_capacity(arm.joints.len());
    for (index, joint) in arm.joints.iter().enumerate() {
        let index = u16::try_from(index).map_err(|_| too_many_bones(&arm.name))?;
        joint_of.insert(joint.name.as_str(), index);
    }

    let armature_world = arm.ob.matrix("matrix_world")?;
    let to_joint_space = inverse(super::AXIS * armature_world);

    let mut group_to_joint = Vec::new();
    for group in ob.ptr("vertex_groups")?.items()? {
        let name = group.string("name")?;
        group_to_joint.push(joint_of.get(name.as_str()).copied());
    }

    let vertices = mesh.ptr("vertices")?.items()?;
    let mut joint_sets = vec![[0u16; INFLUENCES]; vertices.len()];
    let mut weight_sets = vec![[0f32; INFLUENCES]; vertices.len()];
    let mut unbound = Vec::new();
    let mut truncated = false;
    // Without a vertex group naming a bone nothing can bind: skip the per-vertex walk.
    if group_to_joint.iter().any(Option::is_some) {
        for (vertex, element) in vertices.iter().enumerate() {
            let mut joints = [0u16; INFLUENCES];
            let mut weights = [0f32; INFLUENCES];
            let mut used = 0;
            let mut accepted = 0;
            for group in element.ptr("groups")?.items()? {
                let weight = group.num("weight")?;
                if !weight.is_finite() || weight <= MIN_INFLUENCE {
                    continue;
                }
                let Some(joint) = group_to_joint
                    .get(group.int("group")?.max(0) as usize)
                    .copied()
                    .flatten()
                else {
                    continue;
                };
                accepted += 1;
                insert(&mut joints, &mut weights, &mut used, joint, weight);
            }
            if accepted > INFLUENCES {
                truncated = true;
            }
            let total: f32 = weights.iter().sum();
            if used == 0 || total <= 0.0 {
                unbound.push(vertex);
            } else {
                for weight in &mut weights {
                    *weight /= total;
                }
            }
            joint_sets[vertex] = joints;
            weight_sets[vertex] = weights;
        }
    } else {
        unbound.extend(0..vertices.len());
    }
    if truncated {
        doc.warnings.push(format!(
            "There are more than {INFLUENCES} joint vertex influences; the {INFLUENCES} with \
             highest weight are used and normalized."
        ));
    }

    let mut skin_joints: Vec<Value> = arm.joints.iter().map(|joint| json!(joint.node)).collect();
    // Vertices with no usable influence ride the armature's origin, like the exporter's
    // neutral bone: a joint holding the bare Z-up to Y-up basis.
    let neutral = if unbound.is_empty() {
        None
    } else {
        let mut value = json!({ "name": "neutral_bone" });
        trs(&mut value, super::AXIS);
        let neutral_node = doc.push("nodes", value);
        super::attach(doc, Some(arm.node), neutral_node);
        let index = u16::try_from(arm.joints.len()).map_err(|_| too_many_bones(&arm.name))?;
        skin_joints.push(json!(neutral_node));
        for &vertex in &unbound {
            joint_sets[vertex] = [index, 0, 0, 0];
            weight_sets[vertex] = [1.0, 0.0, 0.0, 0.0];
        }
        Some(index)
    };

    let mut matrices = Vec::with_capacity(16 * skin_joints.len());
    for joint in &arm.joints {
        matrices.extend_from_slice(&(inverse(joint.rest) * to_joint_space).to_cols_array());
    }
    if neutral.is_some() {
        matrices.extend_from_slice(&to_joint_space.to_cols_array());
    }
    let inverse_bind_matrices = doc.floats("MAT4", &matrices, false, false)?;
    let skin = doc.push(
        "skins",
        json!({
            "name": arm.name.as_str(),
            "joints": skin_joints,
            "inverseBindMatrices": inverse_bind_matrices,
        }),
    );
    Ok(Weights {
        skin,
        joints: joint_sets,
        weights: weight_sets,
    })
}

/// Insert one influence, strongest first; ties keep vertex group order and only the strongest
/// [`INFLUENCES`] survive.
fn insert(
    joints: &mut [u16; INFLUENCES],
    weights: &mut [f32; INFLUENCES],
    used: &mut usize,
    joint: u16,
    weight: f32,
) {
    let mut at = 0;
    while at < *used && weights[at] >= weight {
        at += 1;
    }
    if at == INFLUENCES {
        return;
    }
    let last = if *used < INFLUENCES {
        *used
    } else {
        INFLUENCES - 1
    };
    for index in (at..last).rev() {
        joints[index + 1] = joints[index];
        weights[index + 1] = weights[index];
    }
    joints[at] = joint;
    weights[at] = weight;
    if *used < INFLUENCES {
        *used += 1;
    }
}

fn too_many_bones(name: &str) -> String {
    format!("armature '{name}' has more than {} bones", u16::MAX)
}

/// A singular matrix has no usable inverse; identity keeps whatever is bound finite.
pub(super) fn inverse(matrix: Mat4) -> Mat4 {
    if matrix.determinant() == 0.0 {
        Mat4::IDENTITY
    } else {
        matrix.inverse()
    }
}

/// Blender's natural name order (`_natural_sort_key`): case-insensitive, numbers compared as
/// numbers, so `Bone2` sorts before `Bone10`.
fn natural(left: &str, right: &str) -> Ordering {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let (mut a, mut b) = (0, 0);
    loop {
        match (a < left.len(), b < right.len()) {
            (true, true) => {}
            (false, false) => return Ordering::Equal,
            (false, true) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
        }
        if left[a].is_ascii_digit() && right[b].is_ascii_digit() {
            let (a_end, b_end) = (digits(left, a), digits(right, b));
            let (left_number, right_number) = (
                without_zeros(&left[a..a_end]),
                without_zeros(&right[b..b_end]),
            );
            let order = left_number
                .len()
                .cmp(&right_number.len())
                .then_with(|| left_number.cmp(right_number));
            if order != Ordering::Equal {
                return order;
            }
            a = a_end;
            b = b_end;
        } else {
            let order = left[a]
                .to_ascii_lowercase()
                .cmp(&right[b].to_ascii_lowercase());
            if order != Ordering::Equal {
                return order;
            }
            a += 1;
            b += 1;
        }
    }
}

/// The end of the digit run starting at `from`.
fn digits(bytes: &[u8], from: usize) -> usize {
    let mut end = from;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    end
}

fn without_zeros(mut number: &[u8]) -> &[u8] {
    while let [b'0', rest @ ..] = number {
        number = rest;
    }
    number
}
