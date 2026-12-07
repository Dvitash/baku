//! authoring: scene authoring through the socket against the scene model (tear/PROPERTIES.md).
//!
//! **M-AUTH-1** after every op, scene.inspect + scene.object_inspect (and nodegraph.inspect for
//! node trees) agree with the model (objects, types, local transforms, parents, collections,
//! visibility, material slots, modifiers, constraints, custom props incl. arrays, drivers,
//! keyframes, mesh counts, material node graphs). **M-AUTH-2** the independent bpy.data probe
//! (script.run) agrees with the model. **M-AUTH-3** an op the model knows is invalid fails with
//! the documented code and leaves the scene unchanged (both oracles). M-ALL-1/2/3 come from the
//! harness. Every check is enforced: there are no known-bug masks.
//!
//! The model follows the commands' documentation (ba describe). Values are generated on tear's
//! tape (names, indices, tenths) so they shrink; an index picks the object at that position
//! modulo the object count.
//!
//! World matrices: commands that read an object's world matrix (keep_transform reparenting,
//! parenting on create, deleting a parent, look_at) read Blender's *evaluated* matrix_world,
//! which includes constraint effects. The model doesn't evaluate constraints, so such an op is
//! skipped when an active constraint (unmuted, influence > 0, with a target) sits on an object
//! whose world matrix it reads.
//!
//! Not modelled (undocumented): apply_transform on an object with children, delta rotation on an
//! object whose Euler triple came from a matrix decomposition (several triples are equal; which
//! one Blender holds isn't documented), mesh.from_data on a name that belongs to a non-mesh
//! object, applying a disabled modifier by name, which modifier types curve/text objects accept
//! (the reply decides; a refusal must leave the scene unchanged), look_at straight up/down (the
//! up-axis fallback) or at the object's own origin, the node tree of a material made by
//! material.create or a nodegraph patch on a new material (Blender's default nodes),
//! material.create's shader values.

use crate::harness::client::check_error;
use crate::harness::{self, AppTest, Choice, Client, Ctx, Daemon, DaemonOpts};
use crate::model::{self, Constraint, FCurve, Graph, MeshCounts, Modifier, Obj, Scene, Source, V3};
use ba_protocol::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tear_host::{ErasedTest, Failure, GenDesc, TestInfo, g};

/// The planted bug --plant-bug selects: the model forgets renames (M-AUTH-1).
const BUG: &str = "skip-rename";
/// Other plants (--bug-name): linked duplicates modelled as deep copies (M-AUTH-2 only: the probe
/// sees data sharing), the wrong expected code for a missing object (M-AUTH-3), an error checked
/// without its fix hint (M-ALL-2), a mesh buffer of the daemon left in /dev/shm (M-ALL-3).
const BUG_LINKED: &str = "linked-as-deep";
const BUG_CODE: &str = "wrong-error-code";
const BUG_HINT: &str = "drop-fix-hint";
const BUG_LEAK: &str = "leak-mesh-buffer";
/// Planted: the last requested frame is not keyed, so the channel is missing it.
const BUG_KEYS: &str = "key-skips-last";
/// Planted: the F-modifier is added twice, so each curve carries one more than the model knows.
const BUG_FMOD: &str = "fmod-added-twice";
const MAX_OBJECTS: usize = 8;

const COLLECTIONS: [&str; 2] = ["ColA", "ColB"];
const MATERIALS: [&str; 3] = ["Mat", "Red", "Blue"];
const KINDS: [&str; 9] = [
    "cube",
    "plane",
    "ico_sphere",
    "monkey",
    "empty",
    "camera",
    "light",
    "curve",
    "text",
];
const MOD_KINDS: [&str; 3] = ["SUBSURF", "SMOOTH", "DISPLACE"];
const CON_KINDS: [&str; 4] = ["COPY_LOCATION", "LIMIT_LOCATION", "TRACK_TO", "COPY_SCALE"];
const PROP_KEYS: [&str; 3] = ["p", "q", "r"];
/// (track_axis, up_axis) pairs look_at is driven with.
const LOOK_AXES: [(&str, &str); 4] = [("-Z", "Y"), ("Y", "Z"), ("X", "Z"), ("-Y", "Z")];
/// Shader nodes nodegraph.apply builds: (name, type).
const GNODES: [(&str, &str); 3] = [
    ("Output", "ShaderNodeOutputMaterial"),
    ("Principled", "ShaderNodeBsdfPrincipled"),
    ("Noise", "ShaderNodeTexNoise"),
];
/// Links between them: (from node, from socket identifier, to node, to socket identifier).
const GLINKS: [(&str, &str, &str, &str); 2] = [
    ("Principled", "BSDF", "Output", "Surface"),
    ("Noise", "Fac", "Principled", "Roughness"),
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PropVal {
    /// 0 float, 1 float array, 2 {default,min,max} metadata, 3 delete (null).
    pub kind: i64,
    pub v: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bad {
    pub kind: i64,
    pub a: i64,
    pub b: i64,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Op {
    Create {
        kind: String,
        name: Option<String>,
        loc: [i64; 3],
        parent: Option<i64>,
        collection: Option<String>,
    },
    FromData {
        name: Option<String>,
        shape: i64,
        replace: Option<i64>,
        loc: [i64; 3],
    },
    MatCreate {
        name: String,
    },
    Reset,
    SaveOpen,
    Invalid(Bad),
    Transform {
        obj: i64,
        loc: [i64; 3],
        rot: Option<[i64; 3]>,
        scale: Option<i64>,
        delta: bool,
    },
    LookAt {
        obj: i64,
        target: [i64; 3],
        axes: i64,
    },
    Bake {
        obj: i64,
    },
    Rename {
        obj: i64,
        new_name: String,
    },
    Reparent {
        obj: i64,
        parent: Option<i64>,
        keep: bool,
    },
    Hide {
        obj: i64,
        viewport: Option<bool>,
        render: Option<bool>,
    },
    Prop {
        obj: i64,
        key: String,
        val: PropVal,
    },
    MoveCollection {
        obj: i64,
        collection: String,
    },
    Delete {
        objs: Vec<i64>,
    },
    Duplicate {
        obj: i64,
        new_name: Option<String>,
        linked: bool,
        offset: [i64; 3],
    },
    Join {
        target: i64,
        sources: Vec<i64>,
        keep: bool,
    },
    MatAssign {
        obj: i64,
        mat: i64,
        slot: i64,
    },
    NodeGraph {
        mat: String,
        nodes: [bool; 3],
        links: bool,
        patch: bool,
    },
    ModAdd {
        obj: i64,
        kind: String,
        name: Option<String>,
        levels: i64,
    },
    ModSet {
        obj: i64,
        m: i64,
        show: Option<bool>,
        levels: Option<i64>,
        index: Option<i64>,
    },
    ModRemove {
        obj: i64,
        m: i64,
    },
    ModApply {
        obj: i64,
        m: Option<i64>,
    },
    ConAdd {
        obj: i64,
        kind: String,
        name: Option<String>,
        target: Option<i64>,
        influence: i64,
    },
    ConSet {
        obj: i64,
        c: i64,
        influence: Option<i64>,
        mute: Option<bool>,
        target: Option<i64>,
    },
    ConRemove {
        obj: i64,
        c: i64,
    },
    Controls {
        obj: i64,
        name: String,
        default: i64,
    },
    Drive {
        obj: i64,
        index: i64,
        target: i64,
        k: i64,
    },
    Undrive {
        obj: i64,
        index: Option<i64>,
    },
    /// Keys color[index] at `frames` (value 0.5), through the bpy binding's bulk path;
    /// `stepped` adds the channel's STEPPED F-modifier.
    Key {
        obj: i64,
        index: i64,
        frames: Vec<i64>,
        stepped: bool,
    },
    /// Adds an F-modifier to every F-curve of the object's action.
    FMod {
        obj: i64,
        kind: String,
    },
}

pub struct App {
    d: Daemon,
    c: Client,
    planted: Option<PathBuf>,
}

fn tenth(v: i64) -> f64 {
    v as f64 / 10.0
}

fn v3(v: [i64; 3]) -> [f64; 3] {
    [tenth(v[0]), tenth(v[1]), tenth(v[2])]
}

fn idx() -> GenDesc {
    g::int(0, MAX_OBJECTS as i64 - 1)
}

fn name_gen() -> GenDesc {
    g::alphanumeric().min_len(1).max_len(5)
}

fn tup(lo: i64, hi: i64) -> GenDesc {
    g::tuple([g::int(lo, hi), g::int(lo, hi), g::int(lo, hi)])
}

fn op(tag: &str, fields: Vec<(&str, GenDesc)>) -> GenDesc {
    g::object([(tag, g::object(fields))])
}

/// `script.run` params that key `name`'s color[index] the bulk way `ba guide` shows. The
/// object's action is kept (a linked copy shares it), so the channel's existing points are read
/// back with `foreach_get` and written again together with `add` in one `foreach_set`, then the
/// curve is updated once. `stepped` adds the channel's STEPPED modifier.
fn key_color(name: &str, index: i64, add: &[i64], stepped: bool) -> Value {
    let mut code = format!(
        "const ob = D.objects.get('{name}')\n\
         ob.animation_data_create()\n\
         if (!ob.animation_data.action) ob.animation_data.action = D.actions.new('{name}Anim')\n\
         const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'color', {{index: {index}}})"
    );
    if !add.is_empty() {
        let n = add.len();
        let co = add
            .iter()
            .map(|f| format!("{f}, 0.5"))
            .collect::<Vec<_>>()
            .join(", ");
        code.push_str(&format!(
            "\nconst have = fc.keyframe_points.length\n\
             const co = new Float32Array((have + {n}) * 2)\n\
             if (have) fc.keyframe_points.foreach_get('co', co.subarray(0, have * 2))\n\
             co.set([{co}], have * 2)\n\
             fc.keyframe_points.add({n})\n\
             fc.keyframe_points.foreach_set('co', co)\n\
             fc.update()"
        ));
    }
    if stepped {
        code.push_str("\nfc.modifiers.new('STEPPED')");
    }
    json!({ "code": code })
}

/// `script.run` params that add `times` F-modifiers of `kind` to every F-curve of `name`'s action.
fn fmod_all(name: &str, kind: &str, times: usize) -> Value {
    json!({"code": format!(
        "const ob = D.objects.get('{name}')\n\
         const ad = ob.animation_data\n\
         const act = ad ? ad.action : null\n\
         if (act) {{\n\
         for (const fc of act.fcurves) for (let i = 0; i < {times}; i++) fc.modifiers.new('{kind}')\n\
         }}"
    )})
}

fn strs(v: &[&str]) -> GenDesc {
    g::element(v.iter().map(|s| s.to_string()).collect::<Vec<_>>())
}

/// Blender's unique naming: base itself when free, else stem.001, stem.002, ...
fn unique(base: &str, taken: &dyn Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_string();
    }
    let stem = match base.rsplit_once('.') {
        Some((s, n)) if n.len() == 3 && n.chars().all(|c| c.is_ascii_digit()) => s,
        _ => base,
    };
    (1..)
        .map(|i| format!("{stem}.{i:03}"))
        .find(|n| !taken(n))
        .unwrap()
}

fn object_type(kind: &str) -> &'static str {
    match kind {
        "empty" => "EMPTY",
        "camera" => "CAMERA",
        "light" => "LIGHT",
        "curve" => "CURVE",
        "text" => "FONT",
        _ => "MESH",
    }
}

fn default_name(kind: &str) -> &'static str {
    match kind {
        "cube" => "Cube",
        "plane" => "Plane",
        "ico_sphere" => "Icosphere",
        "monkey" => "Monkey",
        "empty" => "Empty",
        "camera" => "Camera",
        "light" => "Light",
        "curve" => "Curve",
        _ => "Text",
    }
}

/// Counts of the primitives this test creates (ico_sphere with subdivisions=1 is the
/// icosahedron; monkey is Blender's Suzanne: 507 verts, 1005 edges, 500 faces of which 32 tris).
fn primitive(kind: &str) -> Option<MeshCounts> {
    Some(match kind {
        "cube" => MeshCounts {
            v: 8,
            e: 12,
            f: 6,
            l: 24,
        },
        "plane" => MeshCounts {
            v: 4,
            e: 4,
            f: 1,
            l: 4,
        },
        "ico_sphere" => MeshCounts {
            v: 12,
            e: 30,
            f: 20,
            l: 60,
        },
        "monkey" => MeshCounts {
            v: 507,
            e: 1005,
            f: 500,
            l: 1968,
        },
        _ => return None,
    })
}

fn supports_materials(kind: &str) -> bool {
    matches!(kind, "MESH" | "CURVE" | "FONT")
}

fn con_default(kind: &str) -> &'static str {
    match kind {
        "COPY_LOCATION" => "Copy Location",
        "LIMIT_LOCATION" => "Limit Location",
        "TRACK_TO" => "Track To",
        _ => "Copy Scale",
    }
}

fn con_has_target(kind: &str) -> bool {
    kind != "LIMIT_LOCATION"
}

fn mod_default(kind: &str) -> &'static str {
    match kind {
        "SUBSURF" => "Subsurf",
        "SMOOTH" => "Smooth",
        _ => "Displace",
    }
}

type Shape = (Vec<[f64; 3]>, Vec<Vec<u32>>, Vec<[u32; 2]>);

/// Explicit geometry for mesh.from_data: (vertices, faces, wire edges).
fn shape(i: i64) -> Shape {
    let quad = vec![
        [-1.0, -1.0, 0.0],
        [1.0, -1.0, 0.0],
        [1.0, 1.0, 0.0],
        [-1.0, 1.0, 0.0],
    ];
    match i.rem_euclid(5) {
        0 => (quad, vec![vec![0, 1, 2, 3]], vec![]),
        1 => (quad[..3].to_vec(), vec![vec![0, 1, 2]], vec![]),
        2 => {
            let mut v = quad;
            v.push([0.0, 0.0, 1.5]);
            (
                v,
                vec![
                    vec![0, 1, 2, 3],
                    vec![0, 1, 4],
                    vec![1, 2, 4],
                    vec![2, 3, 4],
                    vec![3, 0, 4],
                ],
                vec![],
            )
        }
        3 => (quad, vec![vec![0, 1, 2]], vec![[2, 3]]),
        // Wire-only: edges and no faces.
        _ => (quad, vec![], vec![[0, 1], [1, 2], [2, 3]]),
    }
}

fn prop_json(p: &PropVal) -> Value {
    match p.kind.rem_euclid(4) {
        0 => json!(tenth(p.v)),
        1 => json!([tenth(p.v), tenth(p.v + 1), tenth(p.v + 2)]),
        2 => json!({"default": tenth(p.v), "min": -100.0, "max": 100.0}),
        _ => Value::Null,
    }
}

/// What a custom prop holds after object.set with p (None: deleted).
fn prop_value(p: &PropVal) -> Option<Value> {
    match p.kind.rem_euclid(4) {
        2 => Some(json!(tenth(p.v))),
        3 => None,
        _ => Some(prop_json(p)),
    }
}

fn names_of(s: &Scene) -> Vec<String> {
    s.objects.keys().cloned().collect()
}

fn at(names: &[String], i: i64) -> String {
    names[i.rem_euclid(names.len().max(1) as i64) as usize].clone()
}

fn dedup(names: &[String], v: &[i64]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for i in v {
        let n = at(names, *i);
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// Gives the object its own copy of a shared data-block.
fn unshare(s: &mut Scene, n: &str) {
    if s.sharers(n).is_empty() {
        return;
    }
    let d = s.objects[n].data.unwrap();
    let copy = s.datas[&d].clone();
    s.next_data += 1;
    let id = s.next_data;
    s.datas.insert(id, copy);
    s.objects.get_mut(n).unwrap().data = Some(id);
}

/// Copies `name`'s F-curves to every object sharing its action.
fn share_action(s: &mut Scene, name: &str) {
    let (act, fc) = (s.objects[name].action, s.objects[name].fcurves.clone());
    for o in s.objects.values_mut() {
        if act.is_some() && o.action == act {
            o.fcurves = fc.clone();
        }
    }
}

/// True when `name` or one of its ancestors has a constraint that changes its evaluated world
/// matrix (unmuted, influence > 0, and a target for the types that need one).
fn constrained(s: &Scene, name: &str) -> bool {
    let mut cur = Some(name.to_string());
    while let Some(c) = cur {
        let Some(o) = s.objects.get(&c) else {
            return false;
        };
        if o.constraints.iter().any(|k| {
            !k.mute && k.influence > 0.0 && (k.target.is_some() || !con_has_target(&k.kind))
        }) {
            return true;
        }
        cur = o.parent.clone();
    }
    false
}

fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn axis(a: &str) -> (usize, f64) {
    let sign = if a.starts_with('-') { -1.0 } else { 1.0 };
    let i = match a.trim_start_matches('-') {
        "X" => 0,
        "Y" => 1,
        _ => 2,
    };
    (i, sign)
}

/// The local Euler rotation look_at gives `name` as documented: the local track axis points at
/// the world-space target and the up axis at world +Z projected off the aim direction (the camera
/// convention), relative to the parent's rotation. None when the case isn't modelled (target at
/// the origin or straight above/below it).
fn look_rotation(s: &Scene, name: &str, target: V3, track: &str, up: &str) -> Option<V3> {
    let w = s.world(name);
    let d = [
        target[0] - w[0][3],
        target[1] - w[1][3],
        target[2] - w[2][3],
    ];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if len < 1e-3 {
        return None;
    }
    let dn = [d[0] / len, d[1] / len, d[2] / len];
    if dn[2].abs() > 0.999 {
        return None;
    }
    let up_raw = [-dn[2] * dn[0], -dn[2] * dn[1], 1.0 - dn[2] * dn[2]];
    let ul = (up_raw[0] * up_raw[0] + up_raw[1] * up_raw[1] + up_raw[2] * up_raw[2]).sqrt();
    let upv = [up_raw[0] / ul, up_raw[1] / ul, up_raw[2] / ul];
    let (t, ts) = axis(track);
    let (u, _) = axis(up);
    let mut cols = [[0.0; 3]; 3];
    cols[t] = [ts * dn[0], ts * dn[1], ts * dn[2]];
    cols[u] = upv;
    let k = 3 - t - u;
    cols[k] = cross(cols[(k + 1) % 3], cols[(k + 2) % 3]);
    let mut rw = [[0.0; 3]; 3];
    for (i, row) in rw.iter_mut().enumerate() {
        for (j, x) in row.iter_mut().enumerate() {
            *x = cols[j][i];
        }
    }
    let o = &s.objects[name];
    let rl = match o.parent.as_deref().filter(|p| s.objects.contains_key(*p)) {
        Some(p) => {
            let base = model::mul(&s.world(p), &o.parent_inverse);
            let (_, e, _) = model::decompose(&base);
            let b = model::euler_m3(e);
            let mut m = [[0.0; 3]; 3];
            for (i, row) in m.iter_mut().enumerate() {
                for (j, x) in row.iter_mut().enumerate() {
                    *x = (0..3).map(|q| b[q][i] * rw[q][j]).sum();
                }
            }
            m
        }
        None => rw,
    };
    let mut m4 = model::ident();
    for i in 0..3 {
        m4[i][..3].copy_from_slice(&rl[i]);
    }
    Some(model::decompose(&m4).1)
}

/// The node-graph request for `nodes`/`links` and the graph it leaves, given the known graph
/// before (None: unknown). Links are requested only when both ends surely exist afterwards.
fn graph_request(
    before: Option<&Graph>,
    nodes: [bool; 3],
    links: bool,
    patch: bool,
) -> (Value, Value, Option<Graph>) {
    let picked: Vec<&str> = GNODES
        .iter()
        .zip(nodes)
        .filter(|(_, on)| *on)
        .map(|((n, _), _)| *n)
        .collect();
    let specs: Vec<Value> = GNODES
        .iter()
        .zip(nodes)
        .filter(|(_, on)| *on)
        .map(|((n, t), _)| json!({"name": n, "type": t}))
        .collect();
    let mut after = match (patch, before) {
        (false, _) => Some(Graph::default()),
        (true, Some(b)) => Some(b.clone()),
        (true, None) => None,
    };
    let exists = |n: &str, after: &Option<Graph>| {
        picked.contains(&n) || after.as_ref().is_some_and(|g| g.nodes.contains(n))
    };
    let mut req_links = Vec::new();
    if links {
        for (fnode, fs, tnode, ts) in GLINKS {
            if exists(fnode, &after) && exists(tnode, &after) {
                req_links.push((format!("{fnode}.{fs}"), format!("{tnode}.{ts}")));
            }
        }
    }
    if let Some(g) = after.as_mut() {
        g.nodes.extend(picked.iter().map(|n| n.to_string()));
        for (f, t) in &req_links {
            // An input socket takes one link: a new link replaces the old one.
            g.links.retain(|(_, to)| to != t);
            g.links.insert((f.clone(), t.clone()));
        }
    }
    let lj: Vec<Value> = req_links
        .iter()
        .map(|(f, t)| json!({"from": f, "to": t}))
        .collect();
    (json!(specs), json!(lj), after)
}

const GRAPH_PROBE: &str = r#"
const out = {};
for (const name of params.materials) {
  const m = D.materials.get(name);
  const t = m ? m.node_tree : null;
  if (!t) { out[name] = null; continue; }
  const nodes = [], links = [];
  for (const n of t.nodes) nodes.push(n.name);
  for (const l of t.links) {
    links.push(l.from_node.name + '.' + l.from_socket.identifier + '->' + l.to_node.name + '.' + l.to_socket.identifier);
  }
  out[name] = {nodes: nodes.sort(), links: links.sort()};
}
return out;
"#;

/// Compares the known node graphs: nodegraph.inspect (M-AUTH-1) and a bpy probe (M-AUTH-2).
fn verify_graphs(app: &mut App, s: &Scene, prop: Option<&str>) -> Result<(), Failure> {
    if s.graphs.is_empty() {
        return Ok(());
    }
    let names: Vec<&String> = s.graphs.keys().collect();
    let probe = app
        .c
        .call(
            "script.run",
            json!({"code": GRAPH_PROBE, "params": {"materials": names}, "full_result": true, "timeout_ms": 120_000}),
        )?
        .expect_ok("probe")?;
    for (name, g) in &s.graphs {
        let ins = app.c.ok(
            "nodegraph.inspect",
            json!({"target_type": "material", "target": name}),
        )?;
        let mut nodes: Vec<&str> = ins["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n["name"].as_str())
            .collect();
        nodes.sort();
        let mut links: Vec<String> = ins["links"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|l| {
                format!(
                    "{}.{}->{}.{}",
                    l["from_node"].as_str().unwrap_or(""),
                    l["from_identifier"].as_str().unwrap_or(""),
                    l["to_node"].as_str().unwrap_or(""),
                    l["to_identifier"].as_str().unwrap_or("")
                )
            })
            .collect();
        links.sort();
        let exp = g.view();
        let obs = json!({"nodes": nodes, "links": links});
        if exp != obs {
            return Err(Failure::mismatch(
                format!("{}@graphs", prop.unwrap_or("M-AUTH-1")),
                json!({name: exp}),
                json!({name: obs}),
            ));
        }
        let pv = &probe["result"][name];
        if *pv != exp {
            return Err(Failure::mismatch(
                format!("{}@graphs", prop.unwrap_or("M-AUTH-2")),
                json!({name: exp}),
                json!({name: pv}),
            ));
        }
    }
    Ok(())
}

/// Compares the model with both oracles; prop names the failure for each (M-AUTH-1 for inspect
/// and M-AUTH-2 for the probe, or M-AUTH-3 for both after an invalid op).
fn verify(app: &mut App, s: &Scene, prop: Option<&str>) -> Result<(), Failure> {
    let ins = app.c.ok("scene.inspect", json!({"detail": true}))?;
    let mut details = BTreeMap::new();
    for row in ins["objects"].as_array().into_iter().flatten() {
        let n = row["name"].as_str().unwrap_or_default().to_string();
        let d = app.c.ok("scene.object_inspect", json!({ "name": n }))?;
        details.insert(n, d);
    }
    let probe = harness::probe::probe(&mut app.c)?;
    for (src, mut obs, p) in [
        (
            Source::Inspect,
            model::inspect_view(&ins, &details),
            prop.unwrap_or("M-AUTH-1"),
        ),
        (
            Source::Probe,
            model::probe_view(&probe),
            prop.unwrap_or("M-AUTH-2"),
        ),
    ] {
        let exp = s.view(src);
        model::align_rotations(&exp, &mut obs);
        if let Err(m) = model::compare(&exp, &obs) {
            return Err(Failure::assert(format!("{p}@{}", m.field), m.message()));
        }
    }
    verify_graphs(app, s, prop)
}

/// Runs a call the model expects to fail (code None: any structured error) and checks M-AUTH-3.
fn expect_failure(
    app: &mut App,
    s: &Scene,
    cmd: &str,
    params: &Value,
    code: Option<ErrorCode>,
    drop_hint: bool,
) -> Result<Value, Failure> {
    let r = app.c.call(cmd, params.clone())?;
    if drop_hint && let Some(mut e) = r.raw.get("error").cloned() {
        if let Some(o) = e.as_object_mut() {
            o.remove("fix_hint");
        }
        check_error(cmd, params, &e)?;
    }
    let got = r.code();
    match code {
        Some(code) => {
            r.expect_err("M-AUTH-3", code)?;
        }
        None if r.is_ok() => {
            return Err(Failure::assert(
                format!("M-AUTH-3@{cmd}"),
                format!("{cmd} {params} succeeded: {}", r.result),
            ));
        }
        None => {}
    }
    verify(app, s, Some("M-AUTH-3"))?;
    Ok(json!({"expected_error": cmd, "params": params, "code": got.map(|c| c.as_str())}))
}

pub struct AuthoringTest;

impl AuthoringTest {
    fn invalid(&self, app: &mut App, b: &Bad, ctx: &mut Ctx<Scene>) -> Result<Value, Failure> {
        let s = ctx.state.clone();
        let names = names_of(&s);
        let gone = format!("{}_gone", b.name);
        let filt = |f: &dyn Fn(&Obj) -> bool| -> Vec<String> {
            s.objects
                .iter()
                .filter(|(_, o)| f(o))
                .map(|(k, _)| k.clone())
                .collect()
        };
        let meshes = filt(&|o| o.kind == "MESH");
        let nonmesh = filt(&|o| o.kind != "MESH");
        let with_con = filt(&|o| !o.constraints.is_empty());
        let with_mod = filt(&|o| !o.modifiers.is_empty());
        let no_slots = filt(&|o| !supports_materials(&o.kind));
        let a = (!names.is_empty()).then(|| at(&names, b.a));
        let bb = (!names.is_empty()).then(|| at(&names, b.b));
        let missing_code = if ctx.bug(BUG_CODE) {
            ErrorCode::InvalidState
        } else {
            ErrorCode::NotFound
        };
        // (cmd, params, expected code; None = some structured error, the code isn't documented)
        let (cmd, params, code): (&str, Value, Option<ErrorCode>) = match (
            b.kind.rem_euclid(18),
            &a,
            &bb,
        ) {
            (0, _, _) => (
                "object.set",
                json!({"name": gone, "hide_render": true}),
                Some(missing_code),
            ),
            (1, Some(a), _) => (
                "object.delete",
                json!({"objects": [a, gone]}),
                Some(ErrorCode::NotFound),
            ),
            (2, Some(a), _) => (
                "object.create",
                json!({"type": "empty", "name": a}),
                Some(ErrorCode::InvalidState),
            ),
            (3, Some(a), Some(b2)) if a != b2 => (
                "object.set",
                json!({"name": a, "new_name": b2}),
                Some(ErrorCode::InvalidState),
            ),
            (4, Some(a), _) => {
                let child = s.children(a).into_iter().next();
                (
                    "object.set",
                    json!({"name": a, "parent": child.unwrap_or(a.clone())}),
                    Some(ErrorCode::InvalidState),
                )
            }
            (5, _, _) if !nonmesh.is_empty() && !meshes.is_empty() => (
                "object.join",
                json!({"name": at(&nonmesh, b.a), "objects": [at(&meshes, b.b)]}),
                Some(ErrorCode::InvalidState),
            ),
            (6, _, _) if !meshes.is_empty() => {
                let t = at(&meshes, b.a);
                (
                    "object.join",
                    json!({"name": t, "objects": [t]}),
                    Some(ErrorCode::InvalidState),
                )
            }
            (7, _, _) if !with_con.is_empty() => {
                let o = at(&with_con, b.a);
                let c = s.objects[&o].constraints[0].name.clone();
                (
                    "constraint.add",
                    json!({"object": o, "type": "COPY_LOCATION", "name": c}),
                    Some(ErrorCode::InvalidState),
                )
            }
            (8, Some(a), _) => (
                "constraint.add",
                json!({"object": a, "type": "NOT_A_CONSTRAINT"}),
                Some(ErrorCode::ValidationError),
            ),
            (9, Some(a), Some(b2)) => (
                "object.duplicate",
                json!({"name": a, "new_name": b2}),
                Some(ErrorCode::InvalidState),
            ),
            (10, Some(a), _) => (
                "rig.drive",
                json!({"object": a, "data_path": "color", "index": 0, "expression": "__import__('os').getcwd()"}),
                Some(ErrorCode::DriverUnsafe),
            ),
            (13, _, _) => (
                "object.transform",
                json!({"name": a.clone().unwrap_or(gone.clone()), "location": "x"}),
                Some(ErrorCode::ValidationError),
            ),
            (14, Some(a), _) => (
                "modifier.remove",
                json!({"object": a, "name": gone}),
                Some(ErrorCode::NotFound),
            ),
            (15, _, _) if !no_slots.is_empty() && !s.materials.is_empty() => {
                let m = s.materials.iter().next().unwrap().clone();
                (
                    "material.assign",
                    json!({"object": at(&no_slots, b.a), "material": m}),
                    Some(ErrorCode::InvalidState),
                )
            }
            (16, _, _) if !with_mod.is_empty() => {
                let o = at(&with_mod, b.a);
                let m = s.objects[&o].modifiers[0].name.clone();
                (
                    "modifier.add",
                    json!({"object": o, "type": "SMOOTH", "name": m}),
                    Some(ErrorCode::InvalidState),
                )
            }
            (17, Some(a), _) => (
                "constraint.remove",
                json!({"object": a, "name": gone}),
                Some(ErrorCode::NotFound),
            ),
            _ => (
                "object.create",
                json!({"type": "empty", "bogus": b.name}),
                Some(ErrorCode::ValidationError),
            ),
        };
        expect_failure(app, &s, cmd, &params, code, ctx.bug(BUG_HINT))
    }
}

impl AppTest for AuthoringTest {
    type App = App;
    type Action = Op;
    type Reply = Value;
    type State = Scene;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "authoring".into(),
            description: Some("Scene authoring ops against the scene model, checked through scene.inspect and a bpy.data probe".into()),
            max_steps: Some(24),
            bug: Some(BUG.into()),
            ..Default::default()
        }
    }

    fn open(&self, ctx: &mut Ctx<Scene>) -> Result<App, Failure> {
        let d = Daemon::start(&ctx.host, DaemonOpts::direct("authoring"))?;
        let mut c = d.client()?;
        c.ok("session.reset", json!({}))?;
        let mut app = App {
            d,
            c,
            planted: None,
        };
        ctx.state = Scene::default();
        let s = ctx.state.clone();
        verify(&mut app, &s, None)?;
        Ok(app)
    }

    fn choices(&self, _app: &App, ctx: &Ctx<Scene>) -> Vec<Choice<Op>> {
        let n = ctx.state.objects.len();
        let mut c = vec![
            Choice::generated(
                "create",
                op(
                    "Create",
                    vec![
                        ("kind", strs(&KINDS)),
                        ("name", g::option(name_gen())),
                        ("loc", tup(-30, 30)),
                        ("parent", g::option(idx())),
                        ("collection", g::option(strs(&COLLECTIONS))),
                    ],
                ),
            )
            .weight(if n < MAX_OBJECTS { 6 } else { 1 }),
            Choice::generated(
                "from_data",
                op(
                    "FromData",
                    vec![
                        ("name", g::option(name_gen())),
                        ("shape", g::int(0, 4)),
                        ("replace", g::option(idx())),
                        ("loc", tup(-30, 30)),
                    ],
                ),
            ),
            Choice::generated(
                "mat_create",
                op("MatCreate", vec![("name", strs(&MATERIALS))]),
            ),
            Choice::exact(Op::Reset),
            Choice::exact(Op::SaveOpen),
            Choice::generated(
                "invalid",
                op(
                    "Invalid",
                    vec![
                        ("kind", g::int(0, 17)),
                        ("a", idx()),
                        ("b", idx()),
                        ("name", name_gen()),
                    ],
                ),
            )
            .weight(3),
            Choice::generated(
                "nodegraph",
                op(
                    "NodeGraph",
                    vec![
                        ("mat", strs(&MATERIALS)),
                        (
                            "nodes",
                            g::tuple([g::boolean(), g::boolean(), g::boolean()]),
                        ),
                        ("links", g::boolean()),
                        ("patch", g::boolean()),
                    ],
                ),
            )
            .weight(2),
        ];
        if n == 0 {
            return c;
        }
        c.extend([
            Choice::generated(
                "transform",
                op(
                    "Transform",
                    vec![
                        ("obj", idx()),
                        ("loc", tup(-30, 30)),
                        ("rot", g::option(tup(-31, 31))),
                        ("scale", g::option(g::int(5, 30))),
                        ("delta", g::boolean()),
                    ],
                ),
            )
            .weight(3),
            Choice::generated(
                "look_at",
                op(
                    "LookAt",
                    vec![
                        ("obj", idx()),
                        ("target", tup(-50, 50)),
                        ("axes", g::int(0, LOOK_AXES.len() as i64 - 1)),
                    ],
                ),
            ),
            Choice::generated("bake", op("Bake", vec![("obj", idx())])),
            Choice::generated(
                "rename",
                op("Rename", vec![("obj", idx()), ("new_name", name_gen())]),
            ),
            Choice::generated(
                "reparent",
                op(
                    "Reparent",
                    vec![
                        ("obj", idx()),
                        ("parent", g::option(idx())),
                        ("keep", g::boolean()),
                    ],
                ),
            )
            .weight(3),
            Choice::generated(
                "hide",
                op(
                    "Hide",
                    vec![
                        ("obj", idx()),
                        ("viewport", g::option(g::boolean())),
                        ("render", g::option(g::boolean())),
                    ],
                ),
            ),
            Choice::generated(
                "prop",
                op(
                    "Prop",
                    vec![
                        ("obj", idx()),
                        ("key", strs(&PROP_KEYS)),
                        (
                            "val",
                            g::object([("kind", g::int(0, 3)), ("v", g::int(-50, 50))]),
                        ),
                    ],
                ),
            )
            .weight(2),
            Choice::generated(
                "move_collection",
                op(
                    "MoveCollection",
                    vec![("obj", idx()), ("collection", strs(&COLLECTIONS))],
                ),
            ),
            Choice::generated(
                "delete",
                op(
                    "Delete",
                    vec![("objs", g::array(idx()).min_len(1).max_len(3))],
                ),
            )
            .weight(2),
            Choice::generated(
                "duplicate",
                op(
                    "Duplicate",
                    vec![
                        ("obj", idx()),
                        ("new_name", g::option(name_gen())),
                        ("linked", g::boolean()),
                        ("offset", tup(-20, 20)),
                    ],
                ),
            )
            .weight(2),
            Choice::generated(
                "join",
                op(
                    "Join",
                    vec![
                        ("target", idx()),
                        ("sources", g::array(idx()).min_len(1).max_len(2)),
                        ("keep", g::boolean()),
                    ],
                ),
            ),
            Choice::generated(
                "mat_assign",
                op(
                    "MatAssign",
                    vec![
                        ("obj", idx()),
                        ("mat", g::int(0, 2)),
                        ("slot", g::int(0, 2)),
                    ],
                ),
            )
            .weight(2),
            Choice::generated(
                "mod_add",
                op(
                    "ModAdd",
                    vec![
                        ("obj", idx()),
                        ("kind", strs(&MOD_KINDS)),
                        ("name", g::option(strs(&["A", "B"]))),
                        ("levels", g::int(0, 2)),
                    ],
                ),
            )
            .weight(2),
            Choice::generated(
                "mod_set",
                op(
                    "ModSet",
                    vec![
                        ("obj", idx()),
                        ("m", g::int(0, 3)),
                        ("show", g::option(g::boolean())),
                        ("levels", g::option(g::int(0, 2))),
                        ("index", g::option(g::int(0, 3))),
                    ],
                ),
            ),
            Choice::generated(
                "mod_remove",
                op("ModRemove", vec![("obj", idx()), ("m", g::int(0, 3))]),
            ),
            Choice::generated(
                "mod_apply",
                op(
                    "ModApply",
                    vec![("obj", idx()), ("m", g::option(g::int(0, 3)))],
                ),
            ),
            Choice::generated(
                "con_add",
                op(
                    "ConAdd",
                    vec![
                        ("obj", idx()),
                        ("kind", strs(&CON_KINDS)),
                        ("name", g::option(strs(&["C1", "C2"]))),
                        ("target", g::option(idx())),
                        ("influence", g::int(0, 10)),
                    ],
                ),
            )
            .weight(2),
            Choice::generated(
                "con_set",
                op(
                    "ConSet",
                    vec![
                        ("obj", idx()),
                        ("c", g::int(0, 3)),
                        ("influence", g::option(g::int(0, 10))),
                        ("mute", g::option(g::boolean())),
                        ("target", g::option(g::int(-1, MAX_OBJECTS as i64 - 1))),
                    ],
                ),
            ),
            Choice::generated(
                "con_remove",
                op("ConRemove", vec![("obj", idx()), ("c", g::int(0, 3))]),
            ),
            Choice::generated(
                "controls",
                op(
                    "Controls",
                    vec![
                        ("obj", idx()),
                        ("name", strs(&["jaw", "brow"])),
                        ("default", g::int(-10, 10)),
                    ],
                ),
            ),
            Choice::generated(
                "drive",
                op(
                    "Drive",
                    vec![
                        ("obj", idx()),
                        ("index", g::int(0, 3)),
                        ("target", idx()),
                        ("k", g::int(1, 5)),
                    ],
                ),
            ),
            Choice::generated(
                "undrive",
                op(
                    "Undrive",
                    vec![("obj", idx()), ("index", g::option(g::int(0, 3)))],
                ),
            ),
            Choice::generated(
                "key",
                op(
                    "Key",
                    vec![
                        ("obj", idx()),
                        ("index", g::int(0, 3)),
                        ("frames", g::array(g::int(1, 30)).min_len(1).max_len(4)),
                        ("stepped", g::boolean()),
                    ],
                ),
            )
            .weight(2),
            Choice::generated(
                "fmod",
                op(
                    "FMod",
                    vec![("obj", idx()), ("kind", strs(&["NOISE", "CYCLES"]))],
                ),
            ),
        ]);
        c
    }

    fn act(&self, app: &mut App, action: Op, ctx: &mut Ctx<Scene>) -> Result<Value, Failure> {
        if let Op::Invalid(b) = &action {
            return self.invalid(app, b, ctx);
        }
        let bug_rename = ctx.bug(BUG);
        let bug_linked = ctx.bug(BUG_LINKED);
        let plant_keys = ctx.bug(BUG_KEYS);
        let plant_fmod = ctx.bug(BUG_FMOD);
        let before = ctx.state.clone();
        let s = &before;
        let names = names_of(s);
        let get = |i: i64| at(&names, i);
        // The model expects the request to fail (Some(code), None = any code), or skips it
        // (undocumented behaviour), or lets the reply decide (`either`: a refusal must leave
        // the scene unchanged).
        let mut expect: Option<Option<ErrorCode>> = None;
        let mut skip: Option<&str> = None;
        let mut either = false;
        const WORLD: &str =
            "the op reads an evaluated world matrix that an active constraint changes";
        let (cmd, params): (&str, Value) = match &action {
            Op::Create {
                kind,
                name,
                loc,
                parent,
                collection,
            } => {
                let mut p = json!({"type": kind, "location": v3(*loc)});
                if kind == "ico_sphere" {
                    p["params"] = json!({"subdivisions": 1});
                }
                if let Some(nm) = name {
                    p["name"] = json!(nm);
                    if s.objects.contains_key(nm) {
                        expect = Some(Some(ErrorCode::InvalidState));
                    }
                }
                if let Some(i) = parent.filter(|_| !names.is_empty()) {
                    if constrained(s, &get(i)) {
                        skip = Some(WORLD);
                    }
                    p["parent"] = json!(get(i));
                }
                if let Some(cn) = collection {
                    p["collection"] = json!(cn);
                }
                ("object.create", p)
            }
            Op::FromData {
                name,
                shape: sh,
                replace,
                loc,
            } => {
                let (v, f, e) = shape(*sh);
                let mut p = json!({"vertices": v, "faces": f, "location": v3(*loc)});
                if !e.is_empty() {
                    p["edges"] = json!(e);
                }
                let target = replace
                    .filter(|_| !names.is_empty())
                    .map(get)
                    .filter(|t| s.objects[t].kind == "MESH");
                if let Some(t) = &target {
                    p["object"] = json!(t);
                } else {
                    let nm = name.clone().unwrap_or("Mesh".into());
                    if s.objects.get(&nm).is_some_and(|o| o.kind != "MESH") {
                        skip = Some("mesh.from_data on a non-mesh object's name is undocumented");
                    }
                    if name.is_some() {
                        p["name"] = json!(nm);
                    }
                }
                ("mesh.from_data", p)
            }
            Op::MatCreate { name } => ("material.create", json!({"name": name})),
            Op::Reset => ("session.reset", json!({})),
            Op::SaveOpen => {
                let path = app.d.dir().join("scene.blend");
                app.c.ok("session.save", json!({"path": path}))?;
                ("session.open", json!({"path": path}))
            }
            Op::Invalid(_) => unreachable!(),
            Op::Transform {
                obj,
                loc,
                rot,
                scale,
                delta,
            } => {
                let n = get(*obj);
                let mut p = json!({"name": n, "location": v3(*loc), "delta": delta});
                if let Some(r) = rot
                    && !(*delta && !s.objects[&n].rot_exact)
                {
                    p["rotation_euler"] = json!(v3(*r));
                }
                if let Some(k) = scale {
                    p["scale"] = json!(vec![tenth(*k); 3]);
                }
                ("object.transform", p)
            }
            Op::LookAt { obj, target, axes } => {
                let n = get(*obj);
                let (t, u) = LOOK_AXES[axes.rem_euclid(LOOK_AXES.len() as i64) as usize];
                if constrained(s, &n) {
                    skip = Some(WORLD);
                } else if look_rotation(s, &n, v3(*target), t, u).is_none() {
                    skip = Some("look_at at the origin or straight up/down isn't modelled");
                }
                (
                    "object.transform",
                    json!({"name": n, "look_at": v3(*target), "track_axis": t, "up_axis": u}),
                )
            }
            Op::Bake { obj } => {
                let n = get(*obj);
                if s.objects[&n].kind != "MESH" {
                    expect = Some(None);
                } else if !s.children(&n).is_empty() {
                    skip = Some("apply_transform on an object with children is undocumented");
                }
                (
                    "object.transform",
                    json!({"name": n, "apply_transform": true}),
                )
            }
            Op::Rename { obj, new_name } => {
                let n = get(*obj);
                if s.objects.contains_key(new_name) && *new_name != n {
                    expect = Some(Some(ErrorCode::InvalidState));
                }
                ("object.set", json!({"name": n, "new_name": new_name}))
            }
            Op::Reparent { obj, parent, keep } => {
                let n = get(*obj);
                let p = parent.map(get);
                if let Some(p) = &p
                    && s.is_ancestor(&n, p)
                {
                    expect = Some(Some(ErrorCode::InvalidState));
                } else if *keep
                    && (constrained(s, &n) || p.as_deref().is_some_and(|p| constrained(s, p)))
                {
                    skip = Some(WORLD);
                }
                (
                    "object.set",
                    json!({"name": n, "parent": p, "keep_transform": keep}),
                )
            }
            Op::Hide {
                obj,
                viewport,
                render,
            } => {
                let mut p = json!({"name": get(*obj)});
                if let Some(v) = viewport {
                    p["hide_viewport"] = json!(v);
                }
                if let Some(r) = render {
                    p["hide_render"] = json!(r);
                }
                ("object.set", p)
            }
            Op::Prop { obj, key, val } => (
                "object.set",
                json!({"name": get(*obj), "custom_props": {key.as_str(): prop_json(val)}}),
            ),
            Op::MoveCollection { obj, collection } => (
                "object.set",
                json!({"name": get(*obj), "collection": collection}),
            ),
            Op::Delete { objs } => {
                let v = dedup(&names, objs);
                if v.iter().any(|n| {
                    s.children(n)
                        .iter()
                        .any(|c| !v.contains(c) && constrained(s, c))
                }) {
                    skip = Some(WORLD);
                }
                ("object.delete", json!({"objects": v}))
            }
            Op::Duplicate {
                obj,
                new_name,
                linked,
                offset,
            } => {
                let n = get(*obj);
                let mut p = json!({"name": n, "linked": linked, "offset": v3(*offset)});
                if let Some(nn) = new_name {
                    p["new_name"] = json!(nn);
                    if s.objects.contains_key(nn) {
                        expect = Some(Some(ErrorCode::InvalidState));
                    }
                }
                ("object.duplicate", p)
            }
            Op::Join {
                target,
                sources,
                keep,
            } => {
                let t = get(*target);
                let src = dedup(&names, sources);
                if s.objects[&t].kind != "MESH"
                    || src.contains(&t)
                    || src.iter().any(|x| s.objects[x].kind != "MESH")
                {
                    expect = Some(Some(ErrorCode::InvalidState));
                } else if !keep
                    && src.iter().any(|x| {
                        s.children(x)
                            .iter()
                            .any(|c| !src.contains(c) && constrained(s, c))
                    })
                {
                    skip = Some(WORLD);
                }
                (
                    "object.join",
                    json!({"name": t, "objects": src, "remove_sources": !keep}),
                )
            }
            Op::MatAssign { obj, mat, slot } => {
                let n = get(*obj);
                let mats: Vec<&String> = s.materials.iter().collect();
                if mats.is_empty() {
                    skip = Some("no material yet");
                    ("material.list", json!({}))
                } else {
                    if !supports_materials(&s.objects[&n].kind) {
                        expect = Some(Some(ErrorCode::InvalidState));
                    }
                    (
                        "material.assign",
                        json!({"object": n, "material": mats[mat.rem_euclid(mats.len() as i64) as usize], "slot_index": slot}),
                    )
                }
            }
            Op::NodeGraph {
                mat,
                nodes,
                links,
                patch,
            } => {
                let (specs, lj, _) = graph_request(s.graphs.get(mat), *nodes, *links, *patch);
                (
                    "nodegraph.apply",
                    json!({"target_type": "material", "target": mat, "mode": if *patch { "patch" } else { "replace" }, "nodes": specs, "links": lj}),
                )
            }
            Op::ModAdd {
                obj,
                kind,
                name,
                levels,
            } => {
                let n = get(*obj);
                let mut p = json!({"object": n, "type": kind});
                if kind == "SUBSURF" {
                    p["props"] = json!({"levels": levels, "render_levels": levels});
                }
                match s.objects[&n].kind.as_str() {
                    "MESH" => {}
                    // Which modifier types a curve or text object takes is Blender's call.
                    "CURVE" | "FONT" => either = true,
                    _ => expect = Some(None),
                }
                if let Some(nm) = name {
                    p["name"] = json!(nm);
                    if s.objects[&n].modifiers.iter().any(|m| &m.name == nm) {
                        // "Must be unique on the object."
                        expect = Some(Some(ErrorCode::InvalidState));
                        either = false;
                    }
                }
                ("modifier.add", p)
            }
            Op::ModSet { obj, .. }
            | Op::ModRemove { obj, .. }
            | Op::ModApply { obj, m: Some(_) }
                if s.objects[&get(*obj)].modifiers.is_empty() =>
            {
                skip = Some("no modifier");
                ("scene.inspect", json!({}))
            }
            Op::ModSet {
                obj,
                m,
                show,
                levels,
                index,
            } => {
                let n = get(*obj);
                let mods = &s.objects[&n].modifiers;
                let md = &mods[m.rem_euclid(mods.len() as i64) as usize];
                let mut p = json!({"object": n, "name": md.name});
                if let Some(v) = show {
                    p["show_viewport"] = json!(v);
                }
                if let Some(l) = levels.filter(|_| md.kind == "SUBSURF") {
                    p["props"] = json!({"levels": l, "render_levels": l});
                }
                if let Some(i) = index {
                    p["index"] = json!(i.rem_euclid(mods.len() as i64));
                }
                ("modifier.set", p)
            }
            Op::ModRemove { obj, m } => {
                let n = get(*obj);
                let mods = &s.objects[&n].modifiers;
                (
                    "modifier.remove",
                    json!({"object": n, "name": mods[m.rem_euclid(mods.len() as i64) as usize].name}),
                )
            }
            Op::ModApply { obj, m } => {
                let n = get(*obj);
                let o = &s.objects[&n];
                // Applying with nothing enabled has nothing to bake; the docs don't say whether
                // that's an error (it is: INVALID_STATE "has no modifiers to apply").
                if o.kind != "MESH" || !o.modifiers.iter().any(|m| m.show_viewport) {
                    expect = Some(None);
                }
                match m {
                    Some(i) => {
                        let md = &o.modifiers[i.rem_euclid(o.modifiers.len() as i64) as usize];
                        if !md.show_viewport {
                            skip = Some("applying a disabled modifier by name is undocumented");
                        }
                        ("modifier.apply", json!({"object": n, "name": md.name}))
                    }
                    None => ("modifier.apply", json!({"object": n, "all": true})),
                }
            }
            Op::ConAdd {
                obj,
                kind,
                name,
                target,
                influence,
            } => {
                let n = get(*obj);
                let mut p = json!({"object": n, "type": kind, "influence": tenth(*influence)});
                if let Some(nm) = name {
                    p["name"] = json!(nm);
                    if s.objects[&n].constraints.iter().any(|c| &c.name == nm) {
                        expect = Some(Some(ErrorCode::InvalidState));
                    }
                }
                if con_has_target(kind)
                    && let Some(t) = target.map(get).filter(|t| *t != n)
                {
                    p["target"] = json!(t);
                }
                ("constraint.add", p)
            }
            Op::ConSet { obj, .. } | Op::ConRemove { obj, .. }
                if s.objects[&get(*obj)].constraints.is_empty() =>
            {
                skip = Some("no constraint");
                ("scene.inspect", json!({}))
            }
            Op::ConSet {
                obj,
                c,
                influence,
                mute,
                target,
            } => {
                let n = get(*obj);
                let cs = &s.objects[&n].constraints;
                let con = &cs[c.rem_euclid(cs.len() as i64) as usize];
                let mut p = json!({"object": n, "name": con.name});
                if let Some(i) = influence {
                    p["influence"] = json!(tenth(*i));
                }
                if let Some(m) = mute {
                    p["mute"] = json!(m);
                }
                if con_has_target(&con.kind)
                    && let Some(t) = target
                {
                    let tn = if *t < 0 {
                        None
                    } else {
                        Some(get(*t)).filter(|t| *t != n)
                    };
                    p["target"] = json!(tn);
                }
                ("constraint.set", p)
            }
            Op::ConRemove { obj, c } => {
                let n = get(*obj);
                let cs = &s.objects[&n].constraints;
                (
                    "constraint.remove",
                    json!({"object": n, "name": cs[c.rem_euclid(cs.len() as i64) as usize].name}),
                )
            }
            Op::Controls { obj, name, default } => (
                "rig.define_controls",
                json!({"object": get(*obj), "controls": [{"name": name, "default": tenth(*default), "min": -10.0, "max": 10.0}]}),
            ),
            Op::Drive {
                obj,
                index,
                target,
                k,
            } => (
                "rig.drive",
                json!({"object": get(*obj), "data_path": "color", "index": index, "expression": format!("var * {k}"), "variables": [{"name": "var", "type": "TRANSFORMS", "target": get(*target), "transform_type": "LOC_X"}]}),
            ),
            Op::Undrive { obj, index } => match index {
                Some(i) => (
                    "rig.undrive",
                    json!({"object": get(*obj), "data_path": "color", "index": i}),
                ),
                None => ("rig.undrive", json!({"object": get(*obj), "all": true})),
            },
            Op::Key {
                obj,
                index,
                frames,
                stepped,
            } => {
                let n = get(*obj);
                let channel = s.objects.get(&n).and_then(|o| {
                    o.fcurves
                        .iter()
                        .find(|f| f.data_path == "color" && f.index == *index)
                });
                let have = channel.map(|f| &f.frames);
                let mut add: Vec<i64> = frames
                    .iter()
                    .copied()
                    .filter(|f| !have.is_some_and(|h| h.contains(f)))
                    .collect();
                add.sort_unstable();
                add.dedup();
                if plant_keys {
                    add.pop();
                }
                let want_stepped = *stepped
                    && !channel.is_some_and(|f| f.modifiers.iter().any(|m| m == "STEPPED"));
                ("script.run", key_color(&n, *index, &add, want_stepped))
            }
            Op::FMod { obj, kind } => (
                "script.run",
                // Planted: the same modifier is added twice, which Blender allows and the model
                // does not expect.
                fmod_all(&get(*obj), kind, if plant_fmod { 2 } else { 1 }),
            ),
        };
        if let Some(why) = skip
            && expect.is_none()
        {
            return Ok(json!({"skipped": why}));
        }
        if let Some(code) = expect {
            return expect_failure(app, &before, cmd, &params, code, false);
        }
        let r = app.c.call(cmd, params.clone())?;
        if either && !r.is_ok() {
            verify(app, &before, Some("M-AUTH-3"))?;
            return Ok(json!({"refused": cmd, "code": r.code().map(|c| c.as_str())}));
        }
        let res = r.expect_ok("M-AUTH-1")?;
        let s = &mut ctx.state;
        match action {
            Op::Create {
                kind,
                name,
                loc,
                parent,
                collection,
            } => {
                let nm = name
                    .unwrap_or_else(|| unique(default_name(&kind), &|x| s.objects.contains_key(x)));
                let ty = object_type(&kind);
                let data = if ty == "EMPTY" {
                    None
                } else {
                    Some(s.new_data(primitive(&kind)))
                };
                let mut o = Obj::new(ty, data);
                o.location = v3(loc);
                if let Some(i) = parent.filter(|_| !names.is_empty()) {
                    let p = get(i);
                    o.parent_inverse = model::inv(&s.world(&p)).unwrap_or_else(model::ident);
                    o.parent = Some(p);
                }
                if let Some(cn) = collection {
                    o.collections = [cn].into();
                }
                s.objects.insert(nm, o);
            }
            Op::FromData {
                name,
                shape: sh,
                replace,
                loc,
            } => {
                let (v, f, e) = shape(sh);
                let counts = MeshCounts::of(v.len(), &f, &e);
                let target = replace
                    .filter(|_| !names.is_empty())
                    .map(get)
                    .filter(|t| s.objects[t].kind == "MESH");
                let nm = target.unwrap_or(name.unwrap_or("Mesh".into()));
                // Replacing keeps the object's transform; location only places a new object.
                if let Some(d) = s.objects.get(&nm).and_then(|o| o.data) {
                    s.datas.get_mut(&d).unwrap().mesh = Some(counts);
                } else {
                    let d = s.new_data(Some(counts));
                    let mut o = Obj::new("MESH", Some(d));
                    o.location = v3(loc);
                    s.objects.insert(nm, o);
                }
            }
            Op::MatCreate { name } => {
                // material.create drives a Principled BSDF in the tree; what that does to a custom
                // graph isn't documented, so the model stops tracking it.
                s.graphs.remove(&name);
                s.materials.insert(name);
            }
            Op::Reset => *s = Scene::default(),
            Op::SaveOpen | Op::Invalid(_) => {}
            Op::Transform {
                obj,
                loc,
                rot,
                scale,
                delta,
            } => {
                let o = s.objects.get_mut(&get(obj)).unwrap();
                let rot = rot.filter(|_| !(delta && !o.rot_exact));
                if delta {
                    for (x, d) in o.location.iter_mut().zip(v3(loc)) {
                        *x += d;
                    }
                    if let Some(r) = rot {
                        for (x, d) in o.rotation.iter_mut().zip(v3(r)) {
                            *x += d;
                        }
                    }
                    if let Some(k) = scale {
                        for x in o.scale.iter_mut() {
                            *x *= tenth(k);
                        }
                    }
                } else {
                    o.location = v3(loc);
                    if let Some(r) = rot {
                        o.rotation = v3(r);
                        o.rot_exact = true;
                    }
                    if let Some(k) = scale {
                        o.scale = [tenth(k); 3];
                    }
                }
            }
            Op::LookAt { obj, target, axes } => {
                let n = get(obj);
                let (t, u) = LOOK_AXES[axes.rem_euclid(LOOK_AXES.len() as i64) as usize];
                let r = look_rotation(s, &n, v3(target), t, u).unwrap();
                let o = s.objects.get_mut(&n).unwrap();
                o.rotation = r;
                o.rot_exact = false;
            }
            Op::Bake { obj } => {
                let n = get(obj);
                unshare(s, &n);
                let o = s.objects.get_mut(&n).unwrap();
                o.location = [0.0; 3];
                o.rotation = [0.0; 3];
                o.rot_exact = true;
                o.scale = [1.0; 3];
            }
            Op::Rename { obj, new_name } => {
                let n = get(obj);
                if !bug_rename && new_name != n {
                    let o = s.objects.remove(&n).unwrap();
                    s.objects.insert(new_name.clone(), o);
                    for o in s.objects.values_mut() {
                        if o.parent.as_deref() == Some(n.as_str()) {
                            o.parent = Some(new_name.clone());
                        }
                        for c in &mut o.constraints {
                            if c.target.as_deref() == Some(n.as_str()) {
                                c.target = Some(new_name.clone());
                            }
                        }
                    }
                }
            }
            Op::Reparent { obj, parent, keep } => {
                let n = get(obj);
                let p = parent.map(get);
                if keep {
                    s.reparent_keep(&n, p.as_deref());
                } else {
                    let o = s.objects.get_mut(&n).unwrap();
                    o.parent = p;
                    o.parent_inverse = model::ident();
                }
            }
            Op::Hide {
                obj,
                viewport,
                render,
            } => {
                let o = s.objects.get_mut(&get(obj)).unwrap();
                if let Some(v) = viewport {
                    o.hide_viewport = v;
                }
                if let Some(r) = render {
                    o.hide_render = r;
                }
            }
            Op::Prop { obj, key, val } => {
                let o = s.objects.get_mut(&get(obj)).unwrap();
                match prop_value(&val) {
                    Some(v) => o.custom_props.insert(key, v),
                    None => o.custom_props.remove(&key),
                };
            }
            Op::MoveCollection { obj, collection } => {
                s.objects.get_mut(&get(obj)).unwrap().collections = [collection].into();
            }
            Op::Delete { objs } => {
                let v = dedup(&names, &objs);
                s.delete(&v);
                for o in s.objects.values_mut() {
                    for c in &mut o.constraints {
                        if c.target.as_ref().is_some_and(|t| v.contains(t)) {
                            c.target = None;
                        }
                    }
                }
            }
            Op::Duplicate {
                obj,
                new_name,
                linked,
                offset,
            } => {
                let n = get(obj);
                let nm = new_name.unwrap_or_else(|| unique(&n, &|x| s.objects.contains_key(x)));
                // A deep copy copies the data-block of every type and the animation (its own
                // F-curves); a linked copy shares the data-block.
                // A linked copy shares the data-block and, like Blender's Alt+D, the action.
                let mut o = s.objects[&n].clone();
                if !linked || bug_linked {
                    if let Some(d) = o.data {
                        let copy = s.datas[&d].clone();
                        s.next_data += 1;
                        s.datas.insert(s.next_data, copy);
                        o.data = Some(s.next_data);
                    }
                    if o.action.is_some() {
                        s.next_data += 1;
                        o.action = Some(s.next_data);
                    }
                }
                for (x, d) in o.location.iter_mut().zip(v3(offset)) {
                    *x += d;
                }
                s.objects.insert(nm, o);
            }
            Op::Join {
                target,
                sources,
                keep,
            } => {
                let t = get(target);
                let src = dedup(&names, &sources);
                let mut counts = s.mesh(&t).unwrap();
                let mut slots = s.slots(&t);
                for x in &src {
                    counts = counts.add(s.mesh(x).unwrap());
                    for m in s.slots(x).into_iter().flatten() {
                        if !slots.contains(&Some(m.clone())) {
                            slots.push(Some(m));
                        }
                    }
                }
                let d = s.objects[&t].data.unwrap();
                let data = s.datas.get_mut(&d).unwrap();
                data.mesh = Some(counts);
                data.materials = slots;
                if !keep {
                    s.delete(&src);
                    for o in s.objects.values_mut() {
                        for c in &mut o.constraints {
                            if c.target.as_ref().is_some_and(|x| src.contains(x)) {
                                c.target = None;
                            }
                        }
                    }
                }
            }
            Op::MatAssign { obj, mat, slot } => {
                let n = get(obj);
                let mats: Vec<String> = s.materials.iter().cloned().collect();
                let m = mats[mat.rem_euclid(mats.len() as i64) as usize].clone();
                let d = s.objects[&n].data.unwrap();
                let slots = &mut s.datas.get_mut(&d).unwrap().materials;
                let slot = slot as usize;
                while slots.len() <= slot {
                    slots.push(None);
                }
                slots[slot] = Some(m);
            }
            Op::NodeGraph {
                mat,
                nodes,
                links,
                patch,
            } => {
                let (_, _, after) = graph_request(s.graphs.get(&mat), nodes, links, patch);
                match after {
                    Some(g) => s.graphs.insert(mat.clone(), g),
                    None => s.graphs.remove(&mat),
                };
                s.materials.insert(mat);
            }
            Op::ModAdd {
                obj,
                kind,
                name,
                levels,
            } => {
                let o = s.objects.get_mut(&get(obj)).unwrap();
                let nm = name.unwrap_or_else(|| {
                    unique(mod_default(&kind), &|x| {
                        o.modifiers.iter().any(|m| m.name == x)
                    })
                });
                let levels = if kind == "SUBSURF" { levels as u32 } else { 0 };
                o.modifiers.push(Modifier {
                    name: nm,
                    kind,
                    show_viewport: true,
                    show_render: true,
                    levels,
                });
            }
            Op::ModSet {
                obj,
                m,
                show,
                levels,
                index,
            } => {
                let o = s.objects.get_mut(&get(obj)).unwrap();
                let i = m.rem_euclid(o.modifiers.len() as i64) as usize;
                if let Some(v) = show {
                    o.modifiers[i].show_viewport = v;
                }
                if let Some(l) = levels.filter(|_| o.modifiers[i].kind == "SUBSURF") {
                    o.modifiers[i].levels = l as u32;
                }
                if let Some(to) = index {
                    let to = to.rem_euclid(o.modifiers.len() as i64) as usize;
                    let md = o.modifiers.remove(i);
                    o.modifiers.insert(to, md);
                }
            }
            Op::ModRemove { obj, m } => {
                let o = s.objects.get_mut(&get(obj)).unwrap();
                let i = m.rem_euclid(o.modifiers.len() as i64) as usize;
                o.modifiers.remove(i);
            }
            Op::ModApply { obj, m } => {
                let n = get(obj);
                let mods = s.objects[&n].modifiers.clone();
                let upto = match m {
                    Some(i) => i.rem_euclid(mods.len() as i64) as usize,
                    None => mods.len().saturating_sub(1),
                };
                let mut counts = s.mesh(&n).unwrap();
                let mut keep = Vec::new();
                for (i, md) in mods.into_iter().enumerate() {
                    if i <= upto && md.show_viewport {
                        for _ in 0..md.levels {
                            counts = counts.subdivided();
                        }
                    } else {
                        keep.push(md);
                    }
                }
                unshare(s, &n);
                let d = s.objects[&n].data.unwrap();
                s.datas.get_mut(&d).unwrap().mesh = Some(counts);
                s.objects.get_mut(&n).unwrap().modifiers = keep;
            }
            Op::ConAdd {
                obj,
                kind,
                name,
                target,
                influence,
            } => {
                let n = get(obj);
                let tgt = if con_has_target(&kind) {
                    target.map(get).filter(|t| *t != n)
                } else {
                    None
                };
                let o = s.objects.get_mut(&n).unwrap();
                let nm = name.unwrap_or_else(|| {
                    unique(con_default(&kind), &|x| {
                        o.constraints.iter().any(|c| c.name == x)
                    })
                });
                o.constraints.push(Constraint {
                    name: nm,
                    kind,
                    target: tgt,
                    influence: tenth(influence),
                    mute: false,
                });
            }
            Op::ConSet {
                obj,
                c,
                influence,
                mute,
                target,
            } => {
                let n = get(obj);
                let tn = target.map(|t| {
                    if t < 0 {
                        None
                    } else {
                        Some(get(t)).filter(|t| *t != n)
                    }
                });
                let o = s.objects.get_mut(&n).unwrap();
                let i = c.rem_euclid(o.constraints.len() as i64) as usize;
                let con = &mut o.constraints[i];
                if let Some(v) = influence {
                    con.influence = tenth(v);
                }
                if let Some(m) = mute {
                    con.mute = m;
                }
                if con_has_target(&con.kind)
                    && let Some(t) = tn
                {
                    con.target = t;
                }
            }
            Op::ConRemove { obj, c } => {
                let o = s.objects.get_mut(&get(obj)).unwrap();
                let i = c.rem_euclid(o.constraints.len() as i64) as usize;
                o.constraints.remove(i);
            }
            Op::Controls { obj, name, default } => {
                s.objects
                    .get_mut(&get(obj))
                    .unwrap()
                    .custom_props
                    .insert(name, json!(tenth(default)));
            }
            Op::Drive { obj, index, k, .. } => {
                s.objects.get_mut(&get(obj)).unwrap().set_driver(
                    "color",
                    index,
                    &format!("var * {k}"),
                );
            }
            Op::Undrive { obj, index } => {
                let o = s.objects.get_mut(&get(obj)).unwrap();
                o.drivers
                    .retain(|d| !(d.data_path == "color" && index.is_none_or(|x| x == d.index)));
            }
            Op::Key {
                obj,
                index,
                frames,
                stepped,
            } => {
                let n = get(obj);
                if s.objects[&n].action.is_none() {
                    s.next_data += 1;
                    let id = s.next_data;
                    s.objects.get_mut(&n).unwrap().action = Some(id);
                }
                let o = s.objects.get_mut(&n).unwrap();
                let i = match o
                    .fcurves
                    .iter()
                    .position(|f| f.data_path == "color" && f.index == index)
                {
                    Some(i) => i,
                    None => {
                        o.fcurves.push(FCurve {
                            data_path: "color".into(),
                            index,
                            frames: Default::default(),
                            modifiers: Vec::new(),
                        });
                        o.fcurves.len() - 1
                    }
                };
                o.fcurves[i].frames.extend(frames);
                // stepped configures the channel's STEPPED modifier, adding one only when the
                // channel has none.
                if stepped && !o.fcurves[i].modifiers.iter().any(|m| m == "STEPPED") {
                    o.fcurves[i].modifiers.push("STEPPED".into());
                }
                share_action(s, &n);
            }
            Op::FMod { obj, kind } => {
                let n = get(obj);
                for f in &mut s.objects.get_mut(&n).unwrap().fcurves {
                    f.modifiers.push(kind.clone());
                }
                share_action(s, &n);
            }
        }
        s.gc_datas();
        let snap = ctx.state.clone();
        verify(app, &snap, None)?;
        Ok(json!({"cmd": cmd, "params": params, "result": res}))
    }

    fn daemons<'a>(&self, app: &'a mut App) -> Vec<&'a mut Daemon> {
        vec![&mut app.d]
    }

    fn finish(&self, app: &mut App, ctx: &mut Ctx<Scene>) -> Result<(), Failure> {
        if ctx.bug(BUG_LEAK) {
            let p = ba_protocol::shm_base_dir().join(format!("mesh-teartest-{}.bin", app.d.pid()));
            std::fs::write(&p, b"planted").map_err(|e| Failure::assert("plant", e.to_string()))?;
            app.planted = Some(p);
        }
        Ok(())
    }

    fn close(&self, app: App) {
        if let Some(p) = &app.planted {
            let _ = std::fs::remove_file(p);
        }
        drop(app);
    }
}

pub fn tests() -> Vec<Box<dyn ErasedTest>> {
    vec![harness::test(AuthoringTest)]
}
