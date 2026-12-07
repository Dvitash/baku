//! The `snapshots` test: **M-SNAP-1..5** (tear/PROPERTIES.md) against one real daemon per trial.
//!
//! Random sequences interleave cheap scene edits (object.create, object.transform, object.set
//! custom props (any value type per key, array values, null deletes) and hide_viewport /
//! hide_render, rna.set of the render-visibility properties (visible_shadow, is_holdout, ...)
//! and of a material's Principled Roughness socket, object.delete, material.create +
//! material.assign, two keys on rotation_euler written through the bpy binding
//! on rotation_euler, rig.drive on `color`, mesh.from_data replacing a mesh's geometry) with the
//! snapshot commands (snapshot.save named, auto-named and re-saved, snapshot.restore by name, by
//! undo alias `-1`/`undo`/`previous`/`prev`, by `steps` and the current snapshot,
//! snapshot.branch create/switch/delete and single-snapshot delete, snapshot.diff, snapshot.list)
//! and session.save → session.open of a .blend in the daemon's scratch dir.
//!
//! The model is a snapshot tree written from the command specs (`ba describe snapshot.save`,
//! `snapshot.restore`, `snapshot.branch`, `snapshot.diff`, `snapshot.list`) and
//! crates/ba-commands/src/handlers/snapshot.rs: every snapshot holds the model scene it saved,
//! its parent and branch; branch heads, the current branch and snapshot, creation order and the
//! auto-name counter sit beside it. Undo walks parents, then creation order, as documented.
//!
//! After every step:
//! - the live scene equals the model through the bpy probe (after a restore that's **M-SNAP-1**,
//!   after session.open **M-SNAP-5**, otherwise the model's own tracking);
//! - `snapshot.list` agrees with the model's tree: current branch and snapshot, branch heads,
//!   snapshots in creation order with branch, parent, object count and sorted object names, the
//!   path of each file (**M-SNAP-4**); the parents it reports never form a cycle, so undo always
//!   reaches a root (**M-SNAP-3**);
//! - the session's shm dir holds exactly one .blend per snapshot the model has: deleted snapshots'
//!   files are gone (**M-SNAP-4@files**);
//! - `snapshot.diff` against the current snapshot equals the diff the model computes between that
//!   snapshot's scene and the live one (**M-SNAP-2**; right after a restore it must be empty,
//!   **M-SNAP-1**).
//!
//! Every restore by alias or steps lands where the model's history says, or fails NOT_FOUND at
//! the root (**M-SNAP-3**).
//!
//! Known gaps the test does not flag (handlers/snapshot.rs SHIM_TODO): a node's `storage`
//! struct (colour-ramp stops, curve widgets), object data, modifier settings and drivers on
//! shape keys / node trees; none of the generated edits touch them. Everything else the docs
//! list (render visibility, material node socket values, mesh vertex/polygon counts, array
//! custom props, zero-user materials kept by snapshot.save / session.save) is enforced.

use crate::harness::probe::probe;
use crate::harness::{AppTest, Choice, Client, Ctx, Daemon, DaemonOpts, Reply, test};
use crate::model::{self, FCurve, MeshCounts, Obj, Scene, Source};
use ba_protocol::ErrorCode;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tear_host::{ErasedTest, Failure, GenDesc, TestInfo, g};

const OBJ_NAMES: [&str; 4] = ["A", "B", "C", "D"];
const MATS: [&str; 3] = ["M0", "M1", "M2"];
/// "x y" and "x_y" map to the same file (a VALIDATION_ERROR); "snap-0002" collides with an
/// auto name, which then skips it.
const SNAP_NAMES: [&str; 6] = ["s1", "s2", "base", "snap-0002", "x y", "x_y"];
const BRANCHES: [&str; 3] = ["main", "b1", "b2"];
const ALIASES: [&str; 4] = ["-1", "undo", "previous", "prev"];
const PROP_KEYS: [&str; 2] = ["p", "q"];
/// A fresh material's Principled BSDF Roughness, in tenths.
const ROUGH_DEFAULT: i64 = 5;
/// Render-visibility properties the digest reports under `visibility`, with the value that is
/// away from their default (set means away, cleared means back to the default).
const VIS_PROPS: [(&str, bool); 4] = [
    ("visible_shadow", false),
    ("visible_camera", false),
    ("is_holdout", true),
    ("is_shadow_catcher", true),
];
const EXPRS: [&str; 4] = ["0.5", "1 + 1", "0.25 * 2", "2 - 1"];
const ROT: &str = "rotation_euler";
const DRIVEN: &str = "color";

/// The planted bug `--plant-bug` selects: the model's undo walks creation order only.
const BUG: &str = "undo-ignores-parents";
// Further plants, one per property (`--bug-name <name>`), to see each check fail.
const BUG_RESTORE: &str = "restore-keeps-live";
const BUG_DIFF: &str = "diff-ignores-custom-props";
const BUG_LIST: &str = "resave-takes-head-parent";
const BUG_OPEN: &str = "open-keeps-live";
const BUG_FILES: &str = "delete-keeps-file";
/// Planted: only the first of the two keys is written, so the channel is missing f2.
const BUG_KEYS: &str = "keys-one-frame";

// Known bugs (masked unless --masks run); each is in ~/work/ba-tear-bugs/mbt-snapshots.md.

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum PropVal {
    Int(i64),
    /// (2n+1)/20: never integral, so a float never digests like an int.
    Float(i64),
    Str(String),
    /// Tenths.
    Vec([i64; 3]),
}

impl PropVal {
    fn json(&self) -> Value {
        match self {
            PropVal::Int(i) => json!(i),
            PropVal::Float(n) => json!((2 * n + 1) as f64 / 20.0),
            PropVal::Str(s) => json!(s),
            PropVal::Vec(v) => json!(v.map(|x| x as f64 / 10.0)),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Restore {
    Name(String),
    Alias(String),
    Steps(i64),
    /// Neither name nor steps: reload the current snapshot.
    Current,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Op {
    /// Location in tenths.
    Create {
        name: String,
        kind: String,
        loc: [i64; 3],
    },
    /// Tenths; scale 1..=30.
    Transform {
        name: String,
        loc: [i64; 3],
        rot: [i64; 3],
        scale: [i64; 3],
    },
    /// object.set custom_props {key: val}; None sends null, which deletes the property. Keys
    /// are shared across value types: the JSON type decides the property's type.
    Prop {
        name: String,
        key: String,
        val: Option<PropVal>,
    },
    /// object.set hide_viewport (viewport) or hide_render.
    Hide {
        name: String,
        viewport: bool,
        on: bool,
    },
    /// rna.set of one render-visibility property (VIS_PROPS index), to its away-from-default
    /// value or back to its default.
    Vis {
        name: String,
        prop: usize,
        away: bool,
    },
    /// rna.set of a material's Principled BSDF Roughness socket, in tenths: a node value with
    /// no node added or removed.
    MatRough {
        mat: String,
        value: i64,
    },
    Delete {
        name: String,
    },
    Material {
        name: String,
        mat: String,
        slot: u32,
    },
    /// Keys rotation_euler[index] at frame 1 (v1) and f2 (v2), tenths of a radian, through the
    /// bpy binding's bulk path.
    Keyframe {
        name: String,
        index: i64,
        v1: i64,
        f2: i64,
        v2: i64,
    },
    Drive {
        name: String,
        index: i64,
        expr: String,
    },
    /// Replaces a mesh's geometry: a triangle or a square pyramid.
    Remesh {
        name: String,
        tri: bool,
    },
    Save {
        name: Option<String>,
    },
    Restore {
        by: Restore,
    },
    Branch {
        action: Option<String>,
        name: Option<String>,
        from: Option<String>,
        snapshot: Option<String>,
    },
    Diff {
        name: Option<String>,
    },
    List,
    FileSave {
        slot: u32,
    },
    FileOpen {
        slot: u32,
    },
}

impl Op {
    fn is_snapshot_op(&self) -> bool {
        matches!(
            self,
            Op::Save { .. }
                | Op::Restore { .. }
                | Op::Branch { .. }
                | Op::Diff { .. }
                | Op::List
                | Op::FileSave { .. }
                | Op::FileOpen { .. }
        )
    }
}

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

/// A scene as the model knows it, plus the rotation keys the model wrote (the F-curves'
/// values, which the digest hashes).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Live {
    pub scene: Scene,
    /// object -> rotation_euler index -> frame -> value in tenths.
    pub keys: BTreeMap<String, BTreeMap<i64, BTreeMap<i64, i64>>>,
    /// object -> the render-visibility properties away from their default, as the digest's
    /// `visibility` map holds them.
    pub vis: BTreeMap<String, BTreeMap<String, bool>>,
    /// material -> its Principled Roughness socket in tenths, where it was written.
    pub rough: BTreeMap<String, i64>,
    /// data-block id -> the mesh's name, as the digest's `data` field reports it. Blender keeps
    /// a deleted object's mesh as an orphan until a purge (object.delete purges nothing), so the
    /// name stays taken and the next object of that name gets a suffixed mesh (D -> D.001);
    /// entries are therefore never removed, and a restore brings back the names the snapshot had.
    pub data_names: BTreeMap<u32, String>,
}

impl Live {
    fn is_mesh(&self, name: &str) -> bool {
        self.scene.obj(name).is_some_and(|o| o.kind == "MESH")
    }

    fn rot_keyed(&self, name: &str) -> bool {
        self.keys.get(name).is_some_and(|k| !k.is_empty())
    }

    fn sync_fcurves(&mut self, name: &str) {
        let keys = self.keys.get(name).cloned().unwrap_or_default();
        if let Some(o) = self.scene.objects.get_mut(name) {
            o.fcurves = keys
                .iter()
                .map(|(i, k)| FCurve {
                    data_path: ROT.into(),
                    index: *i,
                    frames: k.keys().copied().collect(),
                    modifiers: Vec::new(),
                })
                .collect();
        }
    }
}

#[derive(Clone, Debug)]
pub struct Snap {
    pub live: Live,
    pub parent: Option<String>,
    pub branch: String,
}

/// The snapshot tree and the live scene.
#[derive(Clone, Debug)]
pub struct Model {
    pub live: Live,
    pub snaps: BTreeMap<String, Snap>,
    /// Creation order (a re-save keeps its place; a delete drops it).
    pub order: Vec<String>,
    pub branches: BTreeMap<String, Option<String>>,
    pub branch: String,
    pub current: Option<String>,
    pub seq: u64,
    /// session.save slots.
    pub files: BTreeMap<u32, Live>,
    /// Planted bug only: snapshots deleted whose files the model still expects.
    pub kept_files: BTreeSet<String>,
    pub bug: Option<String>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            live: Live::default(),
            snaps: BTreeMap::new(),
            order: Vec::new(),
            branches: [("main".to_string(), None)].into(),
            branch: "main".into(),
            current: None,
            seq: 0,
            files: BTreeMap::new(),
            kept_files: BTreeSet::new(),
            bug: None,
        }
    }
}

/// The trial's state as tear shows it with each step.
#[derive(Default)]
pub struct St(pub Model);

impl Serialize for St {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let m = &self.0;
        json!({
            "live": m.live.scene.view(Source::Probe),
            "snapshots": m.order.iter().map(|n| json!([n, m.snaps[n].parent, m.snaps[n].branch])).collect::<Vec<_>>(),
            "branches": m.branches,
            "branch": m.branch,
            "current": m.current,
            "files": m.files.keys().collect::<Vec<_>>(),
        })
        .serialize(s)
    }
}

/// handlers/snapshot.rs `safe_filename`: the file stem of a snapshot name.
pub fn safe_filename(name: &str) -> String {
    let mut out = String::new();
    let mut last_sep = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
            last_sep = false;
        } else if !last_sep {
            out.push('_');
            last_sep = true;
        }
    }
    let t = out.trim_matches(|c| c == '.' || c == '_');
    if t.is_empty() {
        "snap".into()
    } else {
        t.into()
    }
}

/// What a branch call leaves: the reply's `branch`, `snapshot` and `restored`.
#[derive(Debug, PartialEq)]
pub struct BranchOut {
    branch: String,
    snapshot: Option<String>,
    restored: bool,
}

impl Model {
    fn bug(&self, name: &str) -> bool {
        self.bug.as_deref() == Some(name)
    }

    fn snapshot_path(dir: &Path, name: &str) -> String {
        dir.join(format!("{}.blend", safe_filename(name)))
            .to_string_lossy()
            .into_owned()
    }

    /// One step back from `current`: its parent when that still exists, else the newest
    /// snapshot created before it ("along parents then creation order").
    fn find_previous(&self, current: Option<&str>) -> Option<String> {
        if !self.bug(BUG)
            && let Some(c) = current
            && let Some(p) = self.snaps.get(c).and_then(|s| s.parent.as_deref())
            && self.snaps.contains_key(p)
        {
            return Some(p.to_string());
        }
        let start = current.and_then(|c| self.order.iter().position(|n| n == c));
        let before: Vec<&String> = match start {
            Some(i) => self.order[..i].iter().rev().collect(),
            None => self.order.iter().rev().collect(),
        };
        before
            .into_iter()
            .find(|n| Some(n.as_str()) != current && self.snaps.contains_key(*n))
            .cloned()
    }

    fn walk_back(&self, steps: i64) -> Result<String, ErrorCode> {
        let steps = steps.max(1);
        let mut cursor = match &self.current {
            Some(c) => c.clone(),
            None => {
                let newest = self.order.last().cloned().ok_or(ErrorCode::NotFound)?;
                if steps == 1 {
                    return Ok(newest);
                }
                newest
            }
        };
        let remaining = if self.current.is_some() {
            steps
        } else {
            steps - 1
        };
        for _ in 0..remaining {
            cursor = self
                .find_previous(Some(&cursor))
                .ok_or(ErrorCode::NotFound)?;
        }
        Ok(cursor)
    }

    /// snapshot.save: (name, parent).
    fn save(&mut self, requested: Option<&str>) -> Result<(String, Option<String>), ErrorCode> {
        let name = match requested {
            Some(n) => n.to_string(),
            None => loop {
                self.seq += 1;
                let c = format!("snap-{:04}", self.seq);
                if !self.snaps.contains_key(&c) {
                    break c;
                }
            },
        };
        let stem = safe_filename(&name);
        if self
            .snaps
            .keys()
            .any(|o| *o != name && safe_filename(o) == stem)
        {
            return Err(ErrorCode::ValidationError);
        }
        let head = self
            .branches
            .get(&self.branch)
            .cloned()
            .flatten()
            .or_else(|| self.current.clone());
        let parent = match self.snaps.get(&name) {
            Some(s) if !self.bug(BUG_LIST) => s.parent.clone(),
            _ => head,
        };
        self.snaps.insert(
            name.clone(),
            Snap {
                live: self.live.clone(),
                parent: parent.clone(),
                branch: self.branch.clone(),
            },
        );
        if !self.order.contains(&name) {
            self.order.push(name.clone());
        }
        self.branches
            .insert(self.branch.clone(), Some(name.clone()));
        self.current = Some(name.clone());
        Ok((name, parent))
    }

    fn restore_to(&mut self, name: &str) {
        if !self.bug(BUG_RESTORE) {
            self.live = self.snaps[name].live.clone();
        }
        self.branches.insert(self.branch.clone(), Some(name.into()));
        self.current = Some(name.into());
    }

    /// snapshot.restore: the restored name.
    fn restore(&mut self, by: &Restore) -> Result<String, ErrorCode> {
        let target = match by {
            Restore::Alias(_) => self.walk_back(1)?,
            Restore::Name(n) if self.snaps.contains_key(n) => n.clone(),
            Restore::Name(_) => return Err(ErrorCode::NotFound),
            Restore::Steps(s) => self.walk_back(-s)?,
            Restore::Current => self.current.clone().ok_or(ErrorCode::InvalidState)?,
        };
        self.restore_to(&target);
        Ok(target)
    }

    fn switch(&mut self, b: &str) -> Result<bool, ErrorCode> {
        let head = self.branches.get(b).ok_or(ErrorCode::NotFound)?.clone();
        if let Some(h) = &head
            && !self.snaps.contains_key(h)
        {
            return Err(ErrorCode::InvalidState);
        }
        self.branch = b.into();
        match head {
            Some(h) if self.current.as_deref() != Some(h.as_str()) => {
                self.restore_to(&h);
                Ok(true)
            }
            Some(h) => {
                self.current = Some(h);
                Ok(false)
            }
            None => {
                self.current = None;
                Ok(false)
            }
        }
    }

    fn branch_op(
        &mut self,
        action: Option<&str>,
        name: Option<&str>,
        from: Option<&str>,
        snapshot: Option<&str>,
    ) -> Result<BranchOut, ErrorCode> {
        if name.is_none() && snapshot.is_none() {
            return Err(ErrorCode::ValidationError);
        }
        let action = action.unwrap_or(
            if name.is_some_and(|n| !self.branches.contains_key(n)) || from.is_some() {
                "create"
            } else {
                "switch"
            },
        );
        let out = |m: &Self, restored| BranchOut {
            branch: m.branch.clone(),
            snapshot: m.current.clone(),
            restored,
        };
        match action {
            "delete" => {
                if let Some(s) = snapshot {
                    let snap = self.snaps.get(s).ok_or(ErrorCode::NotFound)?.clone();
                    let was_current = self.current.as_deref() == Some(s);
                    if self.bug(BUG_FILES) {
                        self.kept_files.insert(s.into());
                    }
                    self.snaps.remove(s);
                    self.order.retain(|n| n != s);
                    let parent = snap.parent.filter(|p| self.snaps.contains_key(p));
                    // Children move up to the deleted snapshot's parent.
                    for child in self.snaps.values_mut() {
                        if child.parent.as_deref() == Some(s) {
                            child.parent = parent.clone();
                        }
                    }
                    for head in self.branches.values_mut() {
                        if head.as_deref() == Some(s) {
                            *head = parent.clone();
                        }
                    }
                    let mut restored = false;
                    if was_current {
                        self.current = self.branches.get(&self.branch).cloned().flatten();
                        if let Some(h) = self.current.clone()
                            && self.snaps.contains_key(&h)
                        {
                            self.restore_to(&h);
                            restored = true;
                        }
                    }
                    return Ok(BranchOut {
                        branch: self.branch.clone(),
                        snapshot: Some(s.into()),
                        restored,
                    });
                }
                let b = name.ok_or(ErrorCode::ValidationError)?;
                if !self.branches.contains_key(b) {
                    return Err(ErrorCode::NotFound);
                }
                if b == self.branch || b == "main" {
                    return Err(ErrorCode::InvalidState);
                }
                self.branches.remove(b);
                Ok(BranchOut {
                    branch: b.into(),
                    snapshot: None,
                    restored: false,
                })
            }
            "create" => {
                let b = name.ok_or(ErrorCode::ValidationError)?;
                if let Some(f) = from {
                    if !self.snaps.contains_key(f) {
                        return Err(ErrorCode::NotFound);
                    }
                } else if self.branches.contains_key(b) {
                    let r = self.switch(b)?;
                    return Ok(out(self, r));
                }
                let head = from
                    .map(str::to_string)
                    .or_else(|| self.current.clone())
                    .or_else(|| self.branches.get(&self.branch).cloned().flatten());
                self.branches.insert(b.into(), head.clone());
                if head.is_none() {
                    self.branch = b.into();
                    self.current = None;
                    return Ok(out(self, false));
                }
                let r = self.switch(b)?;
                Ok(out(self, r))
            }
            "switch" => {
                let b = name.ok_or(ErrorCode::ValidationError)?;
                let r = self.switch(b)?;
                Ok(out(self, r))
            }
            _ => Err(ErrorCode::ValidationError),
        }
    }

    /// The snapshot snapshot.diff compares against.
    fn diff_target(&self, name: Option<&str>) -> Result<String, ErrorCode> {
        let n = name
            .map(str::to_string)
            .or_else(|| self.current.clone())
            .ok_or(ErrorCode::InvalidState)?;
        if self.snaps.contains_key(&n) {
            Ok(n)
        } else {
            Err(ErrorCode::NotFound)
        }
    }
}

// ---------------------------------------------------------------------------
// The model's diff (M-SNAP-2)
// ---------------------------------------------------------------------------

/// Expected field changes of one object: field -> (before, after) in the digest's terms.
type Fields = BTreeMap<String, (Value, Value)>;

#[derive(Debug, Default)]
pub struct ModelDiff {
    added: Vec<String>,
    removed: Vec<String>,
    modified: BTreeMap<String, Fields>,
    unchanged: usize,
    mats_added: Vec<String>,
    mats_removed: Vec<String>,
    /// Materials whose content changed: the diff must report their `digest`.
    mats_modified: Vec<String>,
}

fn opt<T: Serialize>(v: Option<T>) -> Value {
    v.map(|x| json!(x)).unwrap_or(Value::Null)
}

/// `name`, or the first free `name.001`, `name.002`, ... as Blender suffixes a data-block
/// whose name is taken (an orphan mesh of a deleted object still holds its name).
fn free_data_name(taken: &BTreeMap<u32, String>, name: &str) -> String {
    let used: BTreeSet<&String> = taken.values().collect();
    let mut candidate = name.to_string();
    let mut n = 1;
    while used.contains(&candidate) {
        candidate = format!("{name}.{n:03}");
        n += 1;
    }
    candidate
}

/// What the docs say snapshot.diff reports between two scenes: added/removed objects, per object
/// location, rotation, scale, parent, visibility, materials, modifier list, mesh counts, custom
/// properties, drivers and F-curves, and added/removed materials.
pub fn model_diff(before: &Live, after: &Live, bug: Option<&str>) -> ModelDiff {
    let (b, a) = (&before.scene, &after.scene);
    let bn: BTreeSet<&String> = b.objects.keys().collect();
    let an: BTreeSet<&String> = a.objects.keys().collect();
    let mut d = ModelDiff {
        added: an.difference(&bn).map(|s| s.to_string()).collect(),
        removed: bn.difference(&an).map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    for name in bn.intersection(&an) {
        let (ob, oa) = (&b.objects[*name], &a.objects[*name]);
        let mut f = Fields::new();
        let mut put = |k: &str, x: Value, y: Value| {
            if x != y {
                f.insert(k.to_string(), (x, y));
            }
        };
        put("type", json!(ob.kind), json!(oa.kind));
        put("location", json!(ob.location), json!(oa.location));
        put(ROT, json!(ob.rotation), json!(oa.rotation));
        put("scale", json!(ob.scale), json!(oa.scale));
        put("parent", json!(ob.parent), json!(oa.parent));
        put(
            "modifiers",
            json!(ob.modifiers.iter().map(|m| &m.name).collect::<Vec<_>>()),
            json!(oa.modifiers.iter().map(|m| &m.name).collect::<Vec<_>>()),
        );
        put(
            "constraints",
            json!(ob.constraints.iter().map(|c| &c.name).collect::<Vec<_>>()),
            json!(oa.constraints.iter().map(|c| &c.name).collect::<Vec<_>>()),
        );
        put("materials", json!(b.slots(name)), json!(a.slots(name)));
        put(
            "hide_viewport",
            json!(ob.hide_viewport),
            json!(oa.hide_viewport),
        );
        put("hide_render", json!(ob.hide_render), json!(oa.hide_render));
        let vis = |l: &Live| json!(l.vis.get(*name).cloned().unwrap_or_default());
        put("visibility", vis(before), vis(after));
        let data = |l: &Live, o: &model::Obj| opt(o.data.and_then(|d| l.data_names.get(&d)));
        put("data", data(before, ob), data(after, oa));
        // Meshes only; a missing field and null compare equal in the diff.
        put(
            "vertex_count",
            opt(b.mesh(name).map(|m| m.v)),
            opt(a.mesh(name).map(|m| m.v)),
        );
        put(
            "polygon_count",
            opt(b.mesh(name).map(|m| m.f)),
            opt(a.mesh(name).map(|m| m.f)),
        );
        if bug != Some(BUG_DIFF) {
            let keys: BTreeSet<&String> = ob
                .custom_props
                .keys()
                .chain(oa.custom_props.keys())
                .collect();
            for k in keys {
                put(
                    &format!("custom_props.{k}"),
                    opt(ob.custom_props.get(k)),
                    opt(oa.custom_props.get(k)),
                );
            }
        }
        let expr = |o: &model::Obj, k: &(String, i64)| {
            o.drivers
                .iter()
                .find(|d| d.data_path == k.0 && d.index == k.1)
                .map(|d| d.expression.clone())
        };
        let dk: BTreeSet<(String, i64)> = ob
            .drivers
            .iter()
            .chain(oa.drivers.iter())
            .map(|d| (d.data_path.clone(), d.index))
            .collect();
        for k in &dk {
            put(
                &format!("drivers.{}[{}]", k.0, k.1),
                opt(expr(ob, k).as_ref()),
                opt(expr(oa, k).as_ref()),
            );
        }
        let none = BTreeMap::new();
        let kb = before.keys.get(*name).unwrap_or(&none);
        let ka = after.keys.get(*name).unwrap_or(&none);
        let idx: BTreeSet<&i64> = kb.keys().chain(ka.keys()).collect();
        for i in idx {
            if kb.get(i) != ka.get(i) {
                f.insert(
                    format!("fcurves.{ROT}[{i}]"),
                    (
                        opt(kb.get(i).map(|k| k.len())),
                        opt(ka.get(i).map(|k| k.len())),
                    ),
                );
            }
        }
        if f.is_empty() {
            d.unchanged += 1;
        } else {
            d.modified.insert(name.to_string(), f);
        }
    }
    d.mats_added = a.materials.difference(&b.materials).cloned().collect();
    d.mats_removed = b.materials.difference(&a.materials).cloned().collect();
    let rough = |l: &Live, m: &String| l.rough.get(m).copied().unwrap_or(ROUGH_DEFAULT);
    d.mats_modified = a
        .materials
        .intersection(&b.materials)
        .filter(|m| rough(before, m) != rough(after, m))
        .cloned()
        .collect();
    d
}

fn strings(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(str::to_string))
        .collect();
    out.sort();
    out
}

/// Numbers within the model epsilon, everything else exactly.
fn same(e: &Value, o: &Value) -> bool {
    model::compare(e, o).is_ok()
}

fn kind_of(field: &str) -> &str {
    field.split('.').next().unwrap_or(field)
}

/// Checks snapshot.diff's result against the model's diff. `prop` names the property.
/// The model's branches as snapshot.list / snapshot.branch report them: [{name, head}].
fn branch_rows(branches: &BTreeMap<String, Option<String>>) -> Value {
    branches
        .iter()
        .map(|(name, head)| json!({"name": name, "head": head}))
        .collect()
}

pub fn check_diff(prop: &str, obs: &Value, exp: &ModelDiff) -> Result<(), Failure> {
    let mm = |what: &str, e: Value, o: Value| Failure::mismatch(format!("{prop}@{what}"), e, o);
    if strings(&obs["added"]) != exp.added {
        return Err(mm("added", json!(exp.added), obs["added"].clone()));
    }
    if strings(&obs["removed"]) != exp.removed {
        return Err(mm("removed", json!(exp.removed), obs["removed"].clone()));
    }
    let empty = Map::new();
    let rows = obs["modified"].as_array().into_iter().flatten();
    let om: Map<String, Value> = rows
        .filter_map(|row| Some((row["name"].as_str()?.to_string(), row["changes"].clone())))
        .collect();
    let om = &om;
    let names: BTreeSet<&String> = exp.modified.keys().chain(om.keys()).collect();
    for name in names {
        let ef = exp.modified.get(name).cloned().unwrap_or_default();
        let of = om.get(name).and_then(Value::as_object).unwrap_or(&empty);
        for (field, (eb, ea)) in &ef {
            let Some(o) = of.get(field) else {
                return Err(Failure::assert(
                    format!("{prop}@missing.{}", kind_of(field)),
                    format!(
                        "snapshot.diff misses {name}.{field} ({eb} -> {ea}); reported {}",
                        Value::Object(of.clone())
                    ),
                ));
            };
            let (ob, oa) = if field.starts_with("drivers.") {
                (
                    o["before"]["expression"].clone(),
                    o["after"]["expression"].clone(),
                )
            } else if field.starts_with("fcurves.") {
                (o["before"]["keys"].clone(), o["after"]["keys"].clone())
            } else {
                (o["before"].clone(), o["after"].clone())
            };
            if !same(eb, &ob) || !same(ea, &oa) {
                return Err(mm(
                    &format!("value.{}", kind_of(field)),
                    json!({"object": name, "field": field, "before": eb, "after": ea}),
                    json!({"object": name, "field": field, "before": ob, "after": oa}),
                ));
            }
        }
        for field in of.keys() {
            if !ef.contains_key(field) {
                return Err(Failure::assert(
                    format!("{prop}@extra.{}", kind_of(field)),
                    format!(
                        "snapshot.diff reports {name}.{field} = {} that the model didn't change",
                        of[field]
                    ),
                ));
            }
        }
    }
    let mats = &obs["materials"];
    if strings(&mats["added"]) != exp.mats_added || strings(&mats["removed"]) != exp.mats_removed {
        return Err(mm(
            "materials",
            json!({"added": exp.mats_added, "removed": exp.mats_removed}),
            json!({"added": mats["added"], "removed": mats["removed"]}),
        ));
    }
    let mat_rows = mats["modified"].as_array().into_iter().flatten();
    let mut mats_modified: Vec<String> = Vec::new();
    for row in mat_rows {
        let name = row["name"].as_str().unwrap_or_default().to_string();
        // Only the node-tree/settings fingerprint changes: no node was added or removed.
        let fields: Vec<&String> = row["changes"]
            .as_object()
            .map(|m| m.keys().collect())
            .unwrap_or_default();
        if fields != ["digest"] {
            return Err(mm(
                "materials.modified.fields",
                json!({"name": name, "changes": ["digest"]}),
                row.clone(),
            ));
        }
        mats_modified.push(name);
    }
    mats_modified.sort();
    if mats_modified != exp.mats_modified {
        return Err(mm(
            "materials.modified",
            json!(exp.mats_modified),
            mats["modified"].clone(),
        ));
    }
    if let Some(s) = obs.get("scene") {
        return Err(mm("scene", Value::Null, s.clone()));
    }
    if obs["unchanged"].as_u64() != Some(exp.unchanged as u64) {
        return Err(mm(
            "unchanged",
            json!(exp.unchanged),
            obs["unchanged"].clone(),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

pub struct SnapshotsTest;

pub struct App {
    d: Daemon,
    c: Client,
}

fn tenths(v: [i64; 3]) -> [f64; 3] {
    v.map(|x| x as f64 / 10.0)
}

/// Ok, or the error codes the reply may carry.
type Expect = Result<(), Vec<ErrorCode>>;

fn codes<T>(r: &Result<T, ErrorCode>) -> Expect {
    match r {
        Ok(_) => Ok(()),
        Err(c) => Err(vec![*c]),
    }
}

/// The reply must be ok when `exp` is, or fail with one of `exp`'s codes.
fn expect(prop: &str, r: Reply, exp: &Expect) -> Result<Value, Failure> {
    match exp {
        Ok(()) => r.expect_ok(prop),
        Err(codes) => match r.code() {
            Some(c) if codes.contains(&c) => Ok(Value::Null),
            _ => r.expect_err(prop, codes[0]).map(|_| Value::Null),
        },
    }
}

fn check_eq(prop: &str, what: &str, e: Value, o: &Value) -> Result<(), Failure> {
    if same(&e, o) {
        Ok(())
    } else {
        Err(Failure::mismatch(format!("{prop}@{what}"), e, o.clone()))
    }
}

fn names_gen(live: &Live) -> GenDesc {
    let existing: Vec<&String> = live.scene.objects.keys().collect();
    if existing.is_empty() {
        g::element(OBJ_NAMES)
    } else {
        g::frequency([(9, g::element(existing)), (1, g::element(OBJ_NAMES))])
    }
}

/// `script.run` params that key `name`'s rotation_euler[index], the bulk way `ba guide` writes
/// keys: a fresh action per call (so the channel holds exactly these keys),
/// `fcurve_ensure_for_datablock`, `keyframe_points.add`, one `foreach_set('co')`, one `update()`.
fn key_rotation(name: &str, index: i64, keys: &[(i64, f64)]) -> Value {
    let n = keys.len();
    let co = keys
        .iter()
        .map(|(f, v)| format!("{f}, {v}"))
        .collect::<Vec<_>>()
        .join(", ");
    json!({"code": format!(
        "const ob = D.objects.get('{name}')\n\
         ob.animation_data_create()\n\
         ob.animation_data.action = D.actions.new('{name}Anim')\n\
         const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, '{ROT}', {{index: {index}}})\n\
         fc.keyframe_points.add({n})\n\
         fc.keyframe_points.foreach_set('co', new Float32Array([{co}]))\n\
         fc.update()"
    )})
}

fn vec3(min: i64, max: i64) -> GenDesc {
    g::tuple([g::int(min, max), g::int(min, max), g::int(min, max)])
}

fn op(tag: &str, fields: Vec<(&str, GenDesc)>) -> GenDesc {
    g::object([(tag, g::object(fields))])
}

impl SnapshotsTest {
    fn snap_pool(m: &Model) -> Vec<String> {
        let mut p: BTreeSet<String> = SNAP_NAMES.iter().map(|s| s.to_string()).collect();
        p.extend(m.snaps.keys().cloned());
        p.into_iter().collect()
    }

    /// Applies a scene edit to the daemon and the model. Returns the reply.
    fn scene_op(
        &self,
        app: &mut App,
        m: &mut Model,
        op: &Op,
        plant_keys: bool,
    ) -> Result<Value, Failure> {
        let live = &mut m.live;
        let exists = live.scene.objects.contains_key(match op {
            Op::Create { name, .. }
            | Op::Transform { name, .. }
            | Op::Prop { name, .. }
            | Op::Hide { name, .. }
            | Op::Vis { name, .. }
            | Op::Delete { name }
            | Op::Material { name, .. }
            | Op::Keyframe { name, .. }
            | Op::Drive { name, .. }
            | Op::Remesh { name, .. } => name.as_str(),
            // Addresses a material, not an object.
            Op::MatRough { .. } => "",
            _ => unreachable!("not a scene edit"),
        });
        let found: Expect = if exists {
            Ok(())
        } else {
            Err(vec![ErrorCode::NotFound])
        };
        match op {
            Op::Create { name, kind, loc } => {
                let exp = if exists {
                    Err(vec![ErrorCode::InvalidState])
                } else {
                    Ok(())
                };
                let r = app.c.call(
                    "object.create",
                    json!({"type": kind, "name": name, "location": tenths(*loc)}),
                )?;
                let v = expect("model", r, &exp)?;
                if exp.is_ok() {
                    let (t, mesh) = match kind.as_str() {
                        "cube" => (
                            "MESH",
                            Some(MeshCounts {
                                v: 8,
                                e: 12,
                                f: 6,
                                l: 24,
                            }),
                        ),
                        "plane" => (
                            "MESH",
                            Some(MeshCounts {
                                v: 4,
                                e: 4,
                                f: 1,
                                l: 4,
                            }),
                        ),
                        _ => ("EMPTY", None),
                    };
                    let data = mesh.map(|c| live.scene.new_data(Some(c)));
                    if let Some(id) = data {
                        live.data_names
                            .insert(id, free_data_name(&live.data_names, name));
                    }
                    let mut o = Obj::new(t, data);
                    o.location = tenths(*loc);
                    live.scene.objects.insert(name.clone(), o);
                }
                Ok(v)
            }
            Op::Transform {
                name,
                loc,
                rot,
                scale,
            } => {
                // A keyed channel follows its F-curve, so rotations of keyed objects stay put.
                let keyed = live.rot_keyed(name);
                let mut p =
                    json!({"name": name, "location": tenths(*loc), "scale": tenths(*scale)});
                if !keyed {
                    p["rotation_euler"] = json!(tenths(*rot));
                }
                let v = expect("model", app.c.call("object.transform", p)?, &found)?;
                if exists {
                    let o = live.scene.objects.get_mut(name).unwrap();
                    o.location = tenths(*loc);
                    o.scale = tenths(*scale);
                    if !keyed {
                        o.rotation = tenths(*rot);
                    }
                }
                Ok(v)
            }
            Op::Prop { name, key, val } => {
                let value = val.as_ref().map(PropVal::json).unwrap_or(Value::Null);
                let r = app.c.call(
                    "object.set",
                    json!({"name": name, "custom_props": {key.as_str(): value}}),
                )?;
                let v = expect("model", r, &found)?;
                if exists {
                    let o = live.scene.objects.get_mut(name).unwrap();
                    match val {
                        Some(_) => o.custom_props.insert(key.clone(), value),
                        None => o.custom_props.remove(key),
                    };
                }
                Ok(v)
            }
            Op::Hide { name, viewport, on } => {
                let field = if *viewport {
                    "hide_viewport"
                } else {
                    "hide_render"
                };
                let r = app.c.call("object.set", json!({"name": name, field: on}))?;
                let v = expect("model", r, &found)?;
                if exists {
                    let o = live.scene.objects.get_mut(name).unwrap();
                    if *viewport {
                        o.hide_viewport = *on;
                    } else {
                        o.hide_render = *on;
                    }
                }
                Ok(v)
            }
            Op::MatRough { mat, value } => {
                let exp: Expect = if live.scene.materials.contains(mat) {
                    Ok(())
                } else {
                    Err(vec![ErrorCode::NotFound])
                };
                let path = format!(
                    "materials[\"{mat}\"].node_tree.nodes[\"Principled BSDF\"].inputs[\"Roughness\"].default_value"
                );
                let r = app.c.call(
                    "rna.set",
                    json!({"path": path, "value": (*value as f64) / 10.0}),
                )?;
                let v = expect("model", r, &exp)?;
                if exp.is_ok() {
                    live.rough.insert(mat.clone(), *value);
                }
                Ok(v)
            }
            Op::Vis { name, prop, away } => {
                let (field, default_away) = VIS_PROPS[*prop % VIS_PROPS.len()];
                // Away from the default means writing default_away; back means its opposite.
                let value = if *away { default_away } else { !default_away };
                let r = app.c.call(
                    "rna.set",
                    json!({"path": format!("objects[\"{name}\"].{field}"), "value": value}),
                )?;
                let v = expect("model", r, &found)?;
                if exists {
                    let props = live.vis.entry(name.clone()).or_default();
                    if *away {
                        props.insert(field.to_string(), default_away);
                    } else {
                        props.remove(field);
                    }
                    if props.is_empty() {
                        live.vis.remove(name);
                    }
                }
                Ok(v)
            }
            Op::Delete { name } => {
                let v = expect(
                    "model",
                    app.c.call("object.delete", json!({"name": name}))?,
                    &found,
                )?;
                if exists {
                    live.scene.delete(std::slice::from_ref(name));
                    live.keys.remove(name);
                    live.vis.remove(name);
                }
                Ok(v)
            }
            Op::Material { name, mat, slot } => {
                let exp = if !exists {
                    found
                } else if !live.is_mesh(name) {
                    Err(vec![ErrorCode::InvalidState])
                } else {
                    Ok(())
                };
                // The material is created even when the assignment fails: zero-user materials
                // must survive snapshot.save / session.save too.
                if !live.scene.materials.contains(mat) {
                    app.c
                        .call("material.create", json!({"name": mat}))?
                        .expect_ok("model")?;
                    live.scene.materials.insert(mat.clone());
                }
                let r = app.c.call(
                    "material.assign",
                    json!({"object": name, "material": mat, "slot_index": slot}),
                )?;
                let v = expect("model", r, &exp)?;
                if exp.is_ok() {
                    let d = live.scene.objects[name].data.unwrap();
                    let slots = &mut live.scene.datas.get_mut(&d).unwrap().materials;
                    let s = *slot as usize;
                    if slots.len() <= s {
                        slots.resize(s + 1, None);
                    }
                    slots[s] = Some(mat.clone());
                }
                Ok(v)
            }
            Op::Keyframe {
                name,
                index,
                v1,
                f2,
                v2,
            } => {
                let (a, b) = (*v1 as f64 / 10.0, *v2 as f64 / 10.0);
                let keys: Vec<(i64, f64)> = if plant_keys {
                    vec![(1, a)]
                } else {
                    vec![(1, a), (*f2, b)]
                };
                let r = app
                    .c
                    .call("script.run", key_rotation(name, *index, &keys))?;
                let v = expect("model", r, &found)?;
                if exists {
                    // A fresh action per call: the object's keys are exactly this channel's two.
                    let per_object = live.keys.entry(name.clone()).or_default();
                    per_object.clear();
                    let k = per_object.entry(*index).or_default();
                    k.insert(1, *v1);
                    k.insert(*f2, *v2);
                    live.sync_fcurves(name);
                    // The scene stays on frame 1, where the first key puts the rotation. A
                    // viewport-hidden object keeps its own value instead: script.run only tags
                    // the depsgraph and a tagged update skips objects disabled in viewports, so
                    // only the evaluated read (scene.object_inspect) sees the key there
                    // (~/work/ba-r2-keys-hidden-objects.md).
                    if !live.scene.objects[name].hide_viewport {
                        live.scene.objects.get_mut(name).unwrap().rotation[*index as usize] = a;
                    }
                }
                Ok(v)
            }
            Op::Drive { name, index, expr } => {
                let r = app.c.call(
                    "rig.drive",
                    json!({"object": name, "data_path": DRIVEN, "index": index, "expression": expr}),
                )?;
                let v = expect("model", r, &found)?;
                if exists {
                    live.scene
                        .objects
                        .get_mut(name)
                        .unwrap()
                        .set_driver(DRIVEN, *index, expr);
                }
                Ok(v)
            }
            Op::Remesh { name, tri } => {
                let (verts, faces): (Vec<[f64; 3]>, Vec<Vec<u32>>) = if *tri {
                    (
                        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                        vec![vec![0, 1, 2]],
                    )
                } else {
                    (
                        vec![
                            [-1.0, -1.0, 0.0],
                            [1.0, -1.0, 0.0],
                            [1.0, 1.0, 0.0],
                            [-1.0, 1.0, 0.0],
                            [0.0, 0.0, 1.0],
                        ],
                        vec![
                            vec![0, 1, 2, 3],
                            vec![0, 1, 4],
                            vec![1, 2, 4],
                            vec![2, 3, 4],
                            vec![3, 0, 4],
                        ],
                    )
                };
                let r = app.c.call(
                    "mesh.from_data",
                    json!({"object": name, "vertices": verts, "faces": faces}),
                )?;
                let v = r.expect_ok("model")?;
                let d = live.scene.objects[name].data.unwrap();
                live.scene.datas.get_mut(&d).unwrap().mesh =
                    Some(MeshCounts::of(verts.len(), &faces, &[]));
                Ok(v)
            }
            _ => unreachable!("not a scene edit"),
        }
    }

    /// The live scene equals the model through the bpy probe (zero-user materials included:
    /// snapshot.save and session.save keep them).
    fn check_live(&self, app: &mut App, m: &Model, prop: &str) -> Result<(), Failure> {
        let expected = m.live.scene.view(Source::Probe);
        let mut observed = model::probe_view(&probe(&mut app.c)?);
        model::align_rotations(&expected, &mut observed);
        if let Err(mm) = model::compare(&expected, &observed) {
            return Err(Failure::assert(
                format!("{prop}@{}", mm.field),
                mm.message(),
            ));
        }
        Ok(())
    }

    /// snapshot.list against the model's tree (M-SNAP-4), its parents acyclic (M-SNAP-3).
    fn check_list(&self, app: &mut App, m: &Model) -> Result<(), Failure> {
        let p = "M-SNAP-4";
        let l = app.c.call("snapshot.list", json!({}))?.expect_ok(p)?;
        check_eq(
            p,
            "list.current_branch",
            json!(m.branch),
            &l["current_branch"],
        )?;
        check_eq(
            p,
            "list.current_snapshot",
            json!(m.current),
            &l["current_snapshot"],
        )?;
        check_eq(p, "list.branches", branch_rows(&m.branches), &l["branches"])?;
        check_eq(
            p,
            "list.object_count",
            json!(m.live.scene.objects.len()),
            &l["object_count"],
        )?;
        let snaps = l["snapshots"].as_array().cloned().unwrap_or_default();
        let names: Vec<&str> = snaps.iter().filter_map(|s| s["name"].as_str()).collect();
        check_eq(p, "list.order", json!(m.order), &json!(names))?;
        let dir = app.d.shm_dir();
        for s in &snaps {
            let n = s["name"].as_str().unwrap_or_default();
            let ms = &m.snaps[n];
            let objs: Vec<&String> = ms.live.scene.objects.keys().collect();
            let exp = json!({"name": n, "branch": ms.branch, "parent": ms.parent, "object_count": objs.len(),
                             "objects": objs, "path": Model::snapshot_path(&dir, n)});
            let obs = json!({"name": n, "branch": s["branch"], "parent": s["parent"], "object_count": s["object_count"],
                             "objects": s["objects"], "path": s["path"]});
            if let Err(mm) = model::compare(&exp, &obs) {
                return Err(Failure::assert(
                    format!("{p}@list.snapshot.{}", mm.path),
                    format!("snapshot {n}: {}", mm.message()),
                ));
            }
        }
        // Undo must be able to reach a root: following parents never loops.
        let parent: BTreeMap<&str, &str> = snaps
            .iter()
            .filter_map(|s| Some((s["name"].as_str()?, s["parent"].as_str()?)))
            .collect();
        for start in parent.keys() {
            let mut seen = BTreeSet::new();
            let mut cur = Some(*start);
            while let Some(c) = cur {
                if !seen.insert(c) {
                    return Err(Failure::assert(
                        "M-SNAP-3@acyclic",
                        format!("snapshot parents loop from {start}: {parent:?}"),
                    ));
                }
                cur = parent.get(c).copied();
            }
        }
        Ok(())
    }

    /// One .blend per model snapshot in the session's shm dir, nothing else (M-SNAP-4@files).
    fn check_files(&self, app: &App, m: &Model) -> Result<(), Failure> {
        let mut obs: BTreeSet<String> = BTreeSet::new();
        if let Ok(rd) = std::fs::read_dir(app.d.shm_dir()) {
            for e in rd.flatten() {
                obs.insert(e.file_name().to_string_lossy().into_owned());
            }
        }
        let exp: BTreeSet<String> = m
            .snaps
            .keys()
            .chain(&m.kept_files)
            .map(|n| format!("{}.blend", safe_filename(n)))
            .collect();
        if exp != obs {
            return Err(Failure::mismatch("M-SNAP-4@files", exp, obs));
        }
        Ok(())
    }

    fn check_current_diff(&self, app: &mut App, m: &Model, prop: &str) -> Result<(), Failure> {
        let Some(cur) = m.current.clone() else {
            return Ok(());
        };
        let obs = app
            .c
            .call("snapshot.diff", json!({"name": cur}))?
            .expect_ok(prop)?;
        check_diff(
            prop,
            &obs,
            &model_diff(&m.snaps[&cur].live, &m.live, m.bug.as_deref()),
        )
    }

    fn verify(&self, app: &mut App, m: &Model, live_prop: &str) -> Result<(), Failure> {
        self.check_live(app, m, live_prop)?;
        self.check_list(app, m)?;
        self.check_files(app, m)?;
        let diff_prop = if live_prop == "M-SNAP-1" {
            "M-SNAP-1"
        } else {
            "M-SNAP-2"
        };
        self.check_current_diff(app, m, diff_prop)
    }

    /// Applies a snapshot or file command; returns the reply and the property the live-scene
    /// check after it belongs to.
    fn snapshot_op(
        &self,
        app: &mut App,
        m: &mut Model,
        op: &Op,
    ) -> Result<(Value, &'static str), Failure> {
        match op {
            Op::Save { name } => {
                let p = "M-SNAP-4";
                let mut next = m.clone();
                let res = next.save(name.as_deref());
                let params = match name {
                    Some(n) => json!({"name": n}),
                    None => json!({}),
                };
                let v = expect(p, app.c.call("snapshot.save", params)?, &codes(&res))?;
                if let Ok((n, parent)) = res {
                    check_eq(p, "save.name", json!(n), &v["name"])?;
                    check_eq(p, "save.parent", json!(parent), &v["parent"])?;
                    check_eq(p, "save.branch", json!(next.branch), &v["branch"])?;
                    let objects = next.live.scene.objects.len();
                    check_eq(p, "save.object_count", json!(objects), &v["object_count"])?;
                    let path = Model::snapshot_path(&app.d.shm_dir(), &n);
                    check_eq(p, "save.path", json!(path), &v["path"])?;
                    *m = next;
                }
                Ok((v, "model"))
            }
            Op::Restore { by } => {
                let p = match by {
                    Restore::Alias(_) | Restore::Steps(_) => "M-SNAP-3",
                    _ => "M-SNAP-1",
                };
                let mut next = m.clone();
                let res = next.restore(by);
                let exp = codes(&res);
                let params = match by {
                    Restore::Name(n) | Restore::Alias(n) => json!({"name": n}),
                    Restore::Steps(s) => json!({"steps": s}),
                    Restore::Current => json!({}),
                };
                let r = app.c.call("snapshot.restore", params)?;
                let v = expect(p, r, &exp)?;
                if let Ok(n) = res {
                    check_eq(p, "restore.name", json!(n), &v["name"])?;
                    check_eq(p, "restore.branch", json!(next.branch), &v["branch"])?;
                    let objects = next.live.scene.objects.len();
                    check_eq(
                        p,
                        "restore.object_count",
                        json!(objects),
                        &v["object_count"],
                    )?;
                    *m = next;
                    return Ok((v, "M-SNAP-1"));
                }
                Ok((v, "model"))
            }
            Op::Branch {
                action,
                name,
                from,
                snapshot,
            } => {
                let p = "M-SNAP-4";
                let mut next = m.clone();
                let res = next.branch_op(
                    action.as_deref(),
                    name.as_deref(),
                    from.as_deref(),
                    snapshot.as_deref(),
                );
                let mut params = Map::new();
                for (k, v) in [
                    ("action", action),
                    ("name", name),
                    ("from_snapshot", from),
                    ("snapshot", snapshot),
                ] {
                    if let Some(v) = v {
                        params.insert(k.into(), json!(v));
                    }
                }
                let r = app.c.call("snapshot.branch", Value::Object(params))?;
                let v = expect(p, r, &codes(&res))?;
                if let Ok(out) = res {
                    check_eq(p, "branch.branch", json!(out.branch), &v["branch"])?;
                    check_eq(p, "branch.snapshot", json!(out.snapshot), &v["snapshot"])?;
                    check_eq(p, "branch.restored", json!(out.restored), &v["restored"])?;
                    check_eq(
                        p,
                        "branch.branches",
                        branch_rows(&next.branches),
                        &v["branches"],
                    )?;
                    let objects = next.live.scene.objects.len();
                    check_eq(p, "branch.object_count", json!(objects), &v["object_count"])?;
                    *m = next;
                    return Ok((v, if out.restored { "M-SNAP-1" } else { "model" }));
                }
                Ok((v, "model"))
            }
            Op::Diff { name } => {
                let p = "M-SNAP-2";
                let res = m.diff_target(name.as_deref());
                let exp = codes(&res);
                let params = match name {
                    Some(n) => json!({"name": n}),
                    None => json!({}),
                };
                let r = app.c.call("snapshot.diff", params)?;
                let v = expect(p, r, &exp)?;
                if let Ok(n) = res {
                    let s = &m.snaps[&n];
                    check_eq(p, "diff.snapshot", json!(n), &v["snapshot"])?;
                    check_eq(p, "diff.branch", json!(s.branch), &v["branch"])?;
                    check_diff(p, &v, &model_diff(&s.live, &m.live, m.bug.as_deref()))?;
                }
                Ok((v, "model"))
            }
            Op::List => Ok((Value::Null, "model")),
            Op::FileSave { slot } => {
                let path = app.d.dir().join(format!("f{slot}.blend"));
                let v = app
                    .c
                    .call("session.save", json!({"path": path.to_string_lossy()}))?
                    .expect_ok("M-SNAP-5")?;
                m.files.insert(*slot, m.live.clone());
                Ok((v, "model"))
            }
            Op::FileOpen { slot } => {
                let path = app.d.dir().join(format!("f{slot}.blend"));
                let v = app
                    .c
                    .call("session.open", json!({"path": path.to_string_lossy()}))?
                    .expect_ok("M-SNAP-5")?;
                if !m.bug(BUG_OPEN) {
                    m.live = m.files[slot].clone();
                }
                let objects = m.live.scene.objects.len();
                check_eq(
                    "M-SNAP-5",
                    "open.object_count",
                    json!(objects),
                    &v["object_count"],
                )?;
                Ok((v, "M-SNAP-5"))
            }
            _ => unreachable!("not a snapshot op"),
        }
    }
}

impl AppTest for SnapshotsTest {
    type App = App;
    type Action = Op;
    type Reply = Value;
    type State = St;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "snapshots".into(),
            description: Some(
                "Snapshot save/restore/undo/branch/diff/list and session.save/open over scene edits (M-SNAP-1..5)"
                    .into(),
            ),
            max_steps: Some(30),
            bug: Some(BUG.into()),
            ..Default::default()
        }
    }

    fn open(&self, ctx: &mut Ctx<St>) -> Result<App, Failure> {
        let d = Daemon::start(&ctx.host, DaemonOpts::direct("snapshots"))?;
        let mut c = d.client()?;
        c.call("session.reset", json!({"clear_snapshots": true}))?
            .expect_ok("open")?;
        ctx.state.0.bug = ctx.bug.clone();
        let mut app = App { d, c };
        self.verify(&mut app, &ctx.state.0, "model")?;
        Ok(app)
    }

    fn daemons<'a>(&self, app: &'a mut App) -> Vec<&'a mut Daemon> {
        vec![&mut app.d]
    }

    fn choices(&self, _app: &App, ctx: &Ctx<St>) -> Vec<Choice<Op>> {
        let m = &ctx.state.0;
        let pool = Self::snap_pool(m);
        let names = names_gen(&m.live);
        let none = || g::constant(Value::Null);
        let branch = |w: u32, action: GenDesc, name: GenDesc, from: GenDesc, snap: GenDesc| {
            (
                w,
                g::object([
                    ("action", action),
                    ("name", name),
                    ("from", from),
                    ("snapshot", snap),
                ]),
            )
        };
        let mut out = vec![
            Choice::generated(
                "save",
                op("Save", vec![("name", g::option(g::element(SNAP_NAMES)))]),
            )
            .weight(5),
            Choice::exact(Op::List),
            Choice::generated(
                "restore",
                op(
                    "Restore",
                    vec![(
                        "by",
                        g::frequency([
                            (9, g::object([("Name", g::element(pool.clone()))])),
                            (9, g::object([("Alias", g::element(ALIASES))])),
                            (9, g::object([("Steps", g::int(-4, -1))])),
                            (1, g::constant("Current")),
                        ]),
                    )],
                ),
            )
            .weight(5),
            Choice::generated(
                "branch",
                g::object([(
                    "Branch",
                    g::frequency([
                        branch(
                            3,
                            g::option(g::constant("create")),
                            g::element(BRANCHES),
                            g::option(g::element(pool.clone())),
                            none(),
                        ),
                        branch(
                            3,
                            g::option(g::constant("switch")),
                            g::element(BRANCHES),
                            none(),
                            none(),
                        ),
                        branch(
                            1,
                            g::constant("delete"),
                            g::element(BRANCHES),
                            none(),
                            none(),
                        ),
                        branch(
                            2,
                            g::constant("delete"),
                            none(),
                            none(),
                            g::element(pool.clone()),
                        ),
                    ]),
                )]),
            )
            .weight(4),
            Choice::generated(
                "diff",
                op(
                    "Diff",
                    vec![("name", g::frequency([(1, none()), (9, g::element(pool))]))],
                ),
            )
            .weight(2),
            Choice::generated("file_save", op("FileSave", vec![("slot", g::int(0, 1))])),
            Choice::generated(
                "create",
                op(
                    "Create",
                    vec![
                        ("name", g::element(OBJ_NAMES)),
                        ("kind", g::element(["cube", "plane", "empty"])),
                        ("loc", vec3(-30, 30)),
                    ],
                ),
            )
            .weight(4),
        ];
        if !m.files.is_empty() {
            let slots: Vec<u32> = m.files.keys().copied().collect();
            out.push(Choice::generated(
                "file_open",
                op("FileOpen", vec![("slot", g::element(slots))]),
            ));
        }
        if !m.live.scene.materials.is_empty() {
            let mats: Vec<&String> = m.live.scene.materials.iter().collect();
            out.push(
                Choice::generated(
                    "mat_rough",
                    op(
                        "MatRough",
                        vec![("mat", g::element(mats)), ("value", g::int(0, 10))],
                    ),
                )
                .weight(3),
            );
        }
        if !m.live.scene.objects.is_empty() {
            out.extend([
                Choice::generated(
                    "transform",
                    op(
                        "Transform",
                        vec![
                            ("name", names.clone()),
                            ("loc", vec3(-30, 30)),
                            ("rot", vec3(-30, 30)),
                            ("scale", vec3(1, 30)),
                        ],
                    ),
                )
                .weight(4),
                Choice::generated(
                    "prop",
                    op(
                        "Prop",
                        vec![
                            ("name", names.clone()),
                            ("key", g::element(PROP_KEYS)),
                            (
                                "val",
                                g::frequency([
                                    (3, g::object([("Int", g::int(-5, 5))])),
                                    (3, g::object([("Float", g::int(-20, 20))])),
                                    (2, g::object([("Str", g::element(["x", "y"]))])),
                                    (2, g::object([("Vec", vec3(-10, 10))])),
                                    (2, none()),
                                ]),
                            ),
                        ],
                    ),
                )
                .weight(3),
                Choice::generated(
                    "vis",
                    op(
                        "Vis",
                        vec![
                            ("name", names.clone()),
                            ("prop", g::int(0, VIS_PROPS.len() as i64 - 1)),
                            ("away", g::boolean()),
                        ],
                    ),
                )
                .weight(3),
                Choice::generated(
                    "hide",
                    op(
                        "Hide",
                        vec![
                            ("name", names.clone()),
                            ("viewport", g::boolean()),
                            ("on", g::boolean()),
                        ],
                    ),
                )
                .weight(2),
                Choice::generated("delete", op("Delete", vec![("name", names.clone())])).weight(2),
                Choice::generated(
                    "material",
                    op(
                        "Material",
                        vec![
                            ("name", names.clone()),
                            ("mat", g::element(MATS)),
                            ("slot", g::int(0, 2)),
                        ],
                    ),
                )
                .weight(2),
                Choice::generated(
                    "keyframe",
                    op(
                        "Keyframe",
                        vec![
                            ("name", names.clone()),
                            ("index", g::int(0, 2)),
                            ("v1", g::int(-30, 30)),
                            ("f2", g::int(2, 20)),
                            ("v2", g::int(-30, 30)),
                        ],
                    ),
                )
                .weight(2),
                Choice::generated(
                    "drive",
                    op(
                        "Drive",
                        vec![
                            ("name", names),
                            ("index", g::int(0, 3)),
                            ("expr", g::element(EXPRS)),
                        ],
                    ),
                )
                .weight(2),
            ]);
        }
        let meshes: Vec<&String> = m
            .live
            .scene
            .objects
            .keys()
            .filter(|n| m.live.is_mesh(n))
            .collect();
        if !meshes.is_empty() {
            out.push(Choice::generated(
                "remesh",
                op(
                    "Remesh",
                    vec![("name", g::element(meshes)), ("tri", g::boolean())],
                ),
            ));
        }
        out
    }

    fn act(&self, app: &mut App, op: Op, ctx: &mut Ctx<St>) -> Result<Value, Failure> {
        let plant_keys = ctx.bug(BUG_KEYS);
        let m = &mut ctx.state.0;
        let (v, live_prop) = if op.is_snapshot_op() {
            self.snapshot_op(app, m, &op)?
        } else {
            (self.scene_op(app, m, &op, plant_keys)?, "model")
        };
        self.verify(app, m, live_prop)?;
        Ok(v)
    }
}

pub fn tests() -> Vec<Box<dyn ErasedTest>> {
    vec![test(SnapshotsTest)]
}
