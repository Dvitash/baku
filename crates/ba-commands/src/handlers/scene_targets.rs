//! scene.validate `targets`: geometric support and light → subject evidence from evaluated meshes.
//!
//! Read-only by construction: the evaluated geometry comes from RNA property reads and
//! foreach_get (`view_layer.depsgraph.objects[name]`: `matrix_world`, `data.vertices.co`,
//! `data.loop_triangles.vertices`), never an RNA function call, which the shim counts as a scene
//! change (it would fence the headless renderer's reuse). Rays are cast in Rust against one
//! object at a time, so coincident faces of two objects (a box resting on a floor) are both seen:
//! each ray takes the object's local space through the inverse of its evaluated `matrix_world`,
//! and returns every intersection along it in one BVH traversal (no re-casting past a hit, no
//! epsilon); a hit's normal goes back to world space by the inverse-transpose. Line-of-sight
//! blockers come from the shim's `spatial_raycast` (what the camera sees in a render).
//!
//! Sampling is deterministic: fixed 9×9 grids, no randomness.

use super::scene::shim_err;
use crate::CommandContext;
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::rna;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::ffi::CStr;

type V3 = [f64; 3];

const GRID: usize = 9;
/// Rays cast down from the subject's lowest geometry (vertices within the band of its minimum
/// world z, and the centres of triangles wholly inside it), sampled evenly beyond this count.
const LOW_RAYS: usize = 256;
/// Triangles read per object per call. A read costs about 80 bytes per triangle while the call
/// runs (vertices, indices, BVH order and nodes, and the foreach buffers), so 4M is about 320 MB
/// for one object, released when the call returns; a larger mesh is `unknown` (too_many_triangles)
/// rather than an unbounded allocation inside the daemon.
const MAX_TRIANGLES: usize = 4_000_000;
/// Geometry-nodes node types whose output can hold instances made from geometry that held none:
/// in Blender 5.3's source (`source/blender/nodes/geometry/nodes`), every node that builds an
/// `bke::Instances` (from_instances, make_unique<bke::Instances>, an InstancesComponent it
/// writes), less the ones that only reorder, transform or duplicate instances already in their
/// input (Sort Elements, Set Instance Transform, Duplicate Elements: a producer upstream is
/// found), plus Bake and simulation output, which replay stored geometry that may hold them.
/// Convex Hull, Fill Curve, Curve to Mesh and Curve to Points emit one instance per Grease Pencil
/// layer. A tree holding one (nested groups included) makes its object an instancer here even if
/// a later node realizes them: unknown, never partial.
const INSTANCE_NODES: [&str; 14] = [
    "GeometryNodeCollectionInfo",
    "GeometryNodeConvexHull",
    "GeometryNodeFillCurve",
    "GeometryNodeCurveToMesh",
    "GeometryNodeCurveToPoints",
    "GeometryNodeGeometryToInstance",
    "GeometryNodeGreasePencilToCurves",
    "GeometryNodeImportOBJ",
    "GeometryNodeInstanceOnPoints",
    "GeometryNodeObjectInfo",
    "GeometryNodeSplitToInstances",
    "GeometryNodeStringToCurves",
    "GeometryNodeBake",
    "GeometryNodeSimulationOutput",
];
/// Lowest geometry: the bottom 5% of the height of each connected part and of the whole subject.
const LOW_FRACTION: f64 = 0.05;
const RAW_INT: i32 = 0;
const RAW_FLOAT: i32 = 5;
/// Light-linking, transmission and indirect light are never evaluated; see the result schema.
const DEFAULT_TOLERANCE: f64 = 0.001;

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn mul(a: V3, s: f64) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn len(a: V3) -> f64 {
    dot(a, a).sqrt()
}
fn unit(a: V3) -> V3 {
    let l = len(a);
    if l > 0.0 { mul(a, 1.0 / l) } else { a }
}
fn angle_deg(a: V3, b: V3) -> f64 {
    let d = dot(unit(a), unit(b)).clamp(-1.0, 1.0);
    d.acos().to_degrees()
}
fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}
fn ratio(n: usize, of: usize) -> f64 {
    if of == 0 {
        0.0
    } else {
        round6(n as f64 / of as f64)
    }
}
/// Two unit vectors at right angles to `w` (and to each other).
fn basis(w: V3) -> (V3, V3) {
    let helper = if w[2].abs() < 0.9 {
        [0.0, 0.0, 1.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let u = unit(cross(helper, w));
    (u, cross(w, u))
}

/// An affine object matrix: `m[row][col]`, the linear part and translation, with its inverse.
#[derive(Clone, Copy)]
struct Affine {
    m: [[f64; 4]; 4],
    inv: [[f64; 3]; 3],
}

impl Affine {
    /// From RNA's `matrix_world` array, stored column by column (index = col * 4 + row).
    fn from_rna(a: &[f64]) -> Option<Self> {
        if a.len() != 16 {
            return None;
        }
        let mut m = [[0.0; 4]; 4];
        for (c, col) in a.chunks(4).enumerate() {
            for (r, v) in col.iter().enumerate() {
                m[r][c] = *v;
            }
        }
        let l = |r: usize, c: usize| m[r][c];
        let det = l(0, 0) * (l(1, 1) * l(2, 2) - l(1, 2) * l(2, 1))
            - l(0, 1) * (l(1, 0) * l(2, 2) - l(1, 2) * l(2, 0))
            + l(0, 2) * (l(1, 0) * l(2, 1) - l(1, 1) * l(2, 0));
        if det.abs() < 1e-300 {
            return None;
        }
        // The adjugate over the determinant: entry (r, c) is the cofactor of (c, r).
        let inv: [[f64; 3]; 3] = std::array::from_fn(|r| {
            std::array::from_fn(|c| {
                let (r1, r2) = ((c + 1) % 3, (c + 2) % 3);
                let (c1, c2) = ((r + 1) % 3, (r + 2) % 3);
                (l(r1, c1) * l(r2, c2) - l(r1, c2) * l(r2, c1)) / det
            })
        });
        Some(Self { m, inv })
    }
    fn point(&self, p: V3) -> V3 {
        let m = &self.m;
        [
            m[0][0] * p[0] + m[0][1] * p[1] + m[0][2] * p[2] + m[0][3],
            m[1][0] * p[0] + m[1][1] * p[1] + m[1][2] * p[2] + m[1][3],
            m[2][0] * p[0] + m[2][1] * p[1] + m[2][2] * p[2] + m[2][3],
        ]
    }
    fn translation(&self) -> V3 {
        [self.m[0][3], self.m[1][3], self.m[2][3]]
    }
    /// The world direction of a local axis column (not normalized).
    fn axis(&self, c: usize) -> V3 {
        [self.m[0][c], self.m[1][c], self.m[2][c]]
    }
    fn inv_dir(&self, d: V3) -> V3 {
        let i = &self.inv;
        [
            i[0][0] * d[0] + i[0][1] * d[1] + i[0][2] * d[2],
            i[1][0] * d[0] + i[1][1] * d[1] + i[1][2] * d[2],
            i[2][0] * d[0] + i[2][1] * d[1] + i[2][2] * d[2],
        ]
    }
    fn inv_point(&self, p: V3) -> V3 {
        self.inv_dir(sub(p, self.translation()))
    }
    /// A local normal in world space: by the inverse-transpose of the linear part.
    fn normal(&self, n: V3) -> V3 {
        let i = &self.inv;
        unit([
            i[0][0] * n[0] + i[1][0] * n[1] + i[2][0] * n[2],
            i[0][1] * n[0] + i[1][1] * n[1] + i[2][1] * n[2],
            i[0][2] * n[0] + i[1][2] * n[1] + i[2][2] * n[2],
        ])
    }
}

/// One evaluated mesh object: local triangles with a BVH, and its world matrix.
struct Mesh {
    world: Affine,
    verts: Vec<[f32; 3]>,
    tris: Vec<[u32; 3]>,
    nodes: Vec<Node>,
    order: Vec<u32>,
    /// World-space bounds of the evaluated vertices.
    lo: V3,
    hi: V3,
}

struct Node {
    lo: V3,
    hi: V3,
    /// Leaf: first index into `order` and count; inner: left child (right = left + 1), count 0.
    first: u32,
    count: u32,
}

const LEAF: usize = 4;

/// One intersection: the world ray parameter (the direction's length is kept), the triangle, and
/// whether the ray enters the solid there (it meets the face's front: the winding normal faces
/// against the ray).
#[derive(Clone, Copy)]
struct Hit {
    t: f64,
    tri: u32,
    entering: bool,
}

/// Whether a ray's hits on one object can be read as entries and exits of a closed solid: an even
/// count, alternating enter, exit, enter, ... Open or non-manifold geometry along the ray, or
/// inverted normals, fail it.
fn closed(hits: &[Hit]) -> bool {
    hits.len().is_multiple_of(2)
        && hits
            .iter()
            .enumerate()
            .all(|(i, h)| h.entering == i.is_multiple_of(2))
}

impl Mesh {
    fn build(world: Affine, verts: Vec<[f32; 3]>, tris: Vec<[u32; 3]>) -> Self {
        // Bounds of the triangles only: loose vertices and edges are no surface.
        let mut used = vec![false; verts.len()];
        for t in &tris {
            for v in t {
                used[*v as usize] = true;
            }
        }
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for v in verts.iter().zip(&used).filter(|(_, u)| **u).map(|(v, _)| v) {
            let w = world.point([v[0] as f64, v[1] as f64, v[2] as f64]);
            for a in 0..3 {
                lo[a] = lo[a].min(w[a]);
                hi[a] = hi[a].max(w[a]);
            }
        }
        let mut mesh = Self {
            world,
            verts,
            order: (0..tris.len() as u32).collect(),
            tris,
            nodes: Vec::new(),
            lo,
            hi,
        };
        if !mesh.tris.is_empty() {
            let centroids: Vec<V3> = (0..mesh.tris.len()).map(|i| mesh.centroid(i)).collect();
            mesh.nodes.push(Node {
                lo: [0.0; 3],
                hi: [0.0; 3],
                first: 0,
                count: 0,
            });
            mesh.split(0, 0, mesh.tris.len(), &centroids);
        }
        mesh
    }
    fn vert(&self, i: u32) -> V3 {
        let v = self.verts[i as usize];
        [v[0] as f64, v[1] as f64, v[2] as f64]
    }
    fn corners(&self, tri: usize) -> [V3; 3] {
        let t = self.tris[tri];
        [self.vert(t[0]), self.vert(t[1]), self.vert(t[2])]
    }
    fn centroid(&self, tri: usize) -> V3 {
        let [a, b, c] = self.corners(tri);
        mul(add(add(a, b), c), 1.0 / 3.0)
    }
    /// Node `at` covers `order[first..end]`: its bounds, then a median split on its longest axis.
    fn split(&mut self, at: usize, first: usize, end: usize, centroids: &[V3]) {
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for &tri in &self.order[first..end] {
            for p in self.corners(tri as usize) {
                for a in 0..3 {
                    lo[a] = lo[a].min(p[a]);
                    hi[a] = hi[a].max(p[a]);
                }
            }
        }
        self.nodes[at].lo = lo;
        self.nodes[at].hi = hi;
        if end - first <= LEAF {
            self.nodes[at].first = first as u32;
            self.nodes[at].count = (end - first) as u32;
            return;
        }
        let ext = sub(hi, lo);
        let axis = (0..3)
            .max_by(|&a, &b| ext[a].total_cmp(&ext[b]))
            .unwrap_or(0);
        let mid = (first + end) / 2;
        self.order[first..end].select_nth_unstable_by(mid - first, |a, b| {
            centroids[*a as usize][axis].total_cmp(&centroids[*b as usize][axis])
        });
        let left = self.nodes.len();
        self.nodes.push(Node {
            lo: [0.0; 3],
            hi: [0.0; 3],
            first: 0,
            count: 0,
        });
        self.nodes.push(Node {
            lo: [0.0; 3],
            hi: [0.0; 3],
            first: 0,
            count: 0,
        });
        self.nodes[at].first = left as u32;
        self.nodes[at].count = 0;
        self.split(left, first, mid, centroids);
        self.split(left + 1, mid, end, centroids);
    }

    /// Every intersection of the world ray `o + t·d` (0 ≤ t ≤ t_max) with this object, sorted by
    /// t. Both faces count. Hits at one t facing the same way are one (a ray along an edge or
    /// through a vertex meets several triangles there).
    fn hits(&self, o: V3, d: V3, t_max: f64) -> Vec<Hit> {
        let mut out = Vec::new();
        if self.nodes.is_empty() {
            return out;
        }
        let (lo, ld) = (self.world.inv_point(o), self.world.inv_dir(d));
        let inv = [1.0 / ld[0], 1.0 / ld[1], 1.0 / ld[2]];
        let mut stack = vec![0usize];
        while let Some(at) = stack.pop() {
            let n = &self.nodes[at];
            if !slab(lo, inv, n.lo, n.hi, t_max) {
                continue;
            }
            if n.count == 0 {
                stack.push(n.first as usize);
                stack.push(n.first as usize + 1);
                continue;
            }
            for &tri in &self.order[n.first as usize..(n.first + n.count) as usize] {
                let corners = self.corners(tri as usize);
                if let Some(t) = intersect(lo, ld, corners)
                    && t <= t_max
                {
                    // In local space: n_w · d_w = (M⁻ᵀ n) · (M d_l) = n · d_l.
                    let [a, b, c] = corners;
                    let entering = dot(cross(sub(b, a), sub(c, a)), ld) < 0.0;
                    out.push(Hit { t, tri, entering });
                }
            }
        }
        out.sort_by(|a, b| a.t.total_cmp(&b.t));
        let eps = 1e-9 * t_max.max(1.0);
        out.dedup_by(|b, a| b.entering == a.entering && (b.t - a.t).abs() <= eps);
        out
    }

    /// A hit's world normal (the triangle's, by winding, through the inverse-transpose).
    fn normal(&self, tri: u32) -> V3 {
        let [a, b, c] = self.corners(tri as usize);
        self.world.normal(cross(sub(b, a), sub(c, a)))
    }

    /// XY of the subject's lowest geometry, from its triangles only (loose vertices and edges
    /// are no surface): in the whole subject and in each connected part, every triangle vertex
    /// within the bottom LOW_FRACTION of that part's height (at least `min_band`) and the centre
    /// of every triangle wholly inside it. Each group gets an even share of the LOW_RAYS, sampled
    /// evenly within it, so one low feature never crowds out another.
    fn low_points(&self, min_band: f64) -> Vec<[f64; 2]> {
        let world: Vec<V3> = (0..self.verts.len() as u32)
            .map(|i| self.world.point(self.vert(i)))
            .collect();
        // Connected parts: union-find over the triangles' vertices.
        let mut parent: Vec<u32> = (0..self.verts.len() as u32).collect();
        fn find(parent: &mut [u32], mut v: u32) -> u32 {
            while parent[v as usize] != v {
                parent[v as usize] = parent[parent[v as usize] as usize];
                v = parent[v as usize];
            }
            v
        }
        for t in &self.tris {
            for e in [(t[0], t[1]), (t[1], t[2])] {
                let (a, b) = (find(&mut parent, e.0), find(&mut parent, e.1));
                parent[a.max(b) as usize] = a.min(b);
            }
        }
        let part_of: Vec<u32> = self.tris.iter().map(|t| find(&mut parent, t[0])).collect();
        let mut ranges: BTreeMap<u32, (f64, f64)> = BTreeMap::new();
        for (t, part) in self.tris.iter().zip(&part_of) {
            let r = ranges
                .entry(*part)
                .or_insert((f64::INFINITY, f64::NEG_INFINITY));
            for v in t {
                r.0 = r.0.min(world[*v as usize][2]);
                r.1 = r.1.max(world[*v as usize][2]);
            }
        }
        let band = |(lo, hi): (f64, f64)| lo + min_band.max(LOW_FRACTION * (hi - lo));
        let whole = band((self.lo[2], self.hi[2]));
        // Group 0 is the whole subject; then one per connected part, in vertex order.
        let index: BTreeMap<u32, usize> = ranges
            .keys()
            .enumerate()
            .map(|(i, p)| (*p, i + 1))
            .collect();
        let mut groups: Vec<Vec<[f64; 2]>> = vec![Vec::new(); ranges.len() + 1];
        for (t, part) in self.tris.iter().zip(&part_of) {
            let c = t.map(|i| world[i as usize]);
            for (g, limit) in [(0, whole), (index[part], band(ranges[part]))] {
                let low = |p: &V3| p[2] <= limit;
                groups[g].extend(c.iter().filter(|p| low(p)).map(|p| [p[0], p[1]]));
                if c.iter().all(low) {
                    let m = mul(add(add(c[0], c[1]), c[2]), 1.0 / 3.0);
                    groups[g].push([m[0], m[1]]);
                }
            }
        }
        let key = |p: &[f64; 2]| (p[0].to_bits(), p[1].to_bits());
        let quota = (LOW_RAYS / groups.len()).max(1);
        let mut taken = std::collections::BTreeSet::new();
        let mut points = Vec::new();
        for mut group in groups {
            let mut own = std::collections::BTreeSet::new();
            group.retain(|p| own.insert(key(p)));
            let n = group.len();
            let share = (0..n.min(quota)).map(|k| group[k * n / n.min(quota)]);
            points.extend(share.filter(|p| taken.insert(key(p))));
        }
        if points.len() > LOW_RAYS {
            let n = points.len();
            points = (0..LOW_RAYS).map(|k| points[k * n / LOW_RAYS]).collect();
        }
        points
    }

    fn corners_world(&self) -> [V3; 8] {
        let (l, h) = (self.lo, self.hi);
        let mut out = [[0.0; 3]; 8];
        for (i, c) in out.iter_mut().enumerate() {
            *c = [
                if i & 1 == 0 { l[0] } else { h[0] },
                if i & 2 == 0 { l[1] } else { h[1] },
                if i & 4 == 0 { l[2] } else { h[2] },
            ];
        }
        out
    }
    fn center(&self) -> V3 {
        mul(add(self.lo, self.hi), 0.5)
    }
    fn diag(&self) -> f64 {
        len(sub(self.hi, self.lo))
    }
}

fn slab(o: V3, inv: V3, lo: V3, hi: V3, t_max: f64) -> bool {
    let (mut t0, mut t1) = (0.0f64, t_max);
    for a in 0..3 {
        let (mut ta, mut tb) = ((lo[a] - o[a]) * inv[a], (hi[a] - o[a]) * inv[a]);
        if ta > tb {
            std::mem::swap(&mut ta, &mut tb);
        }
        // NaN (a zero direction component on the box face) keeps the interval as it is.
        if ta > t0 {
            t0 = ta;
        }
        if tb < t1 {
            t1 = tb;
        }
        if t0 > t1 {
            return false;
        }
    }
    true
}

/// Möller–Trumbore, two-sided, edges inclusive.
fn intersect(o: V3, d: V3, [a, b, c]: [V3; 3]) -> Option<f64> {
    let (e1, e2) = (sub(b, a), sub(c, a));
    let p = cross(d, e2);
    let det = dot(e1, p);
    if det.abs() <= 1e-15 * len(e1) * len(e2) * len(d) {
        return None;
    }
    let inv = 1.0 / det;
    let s = sub(o, a);
    let u = dot(s, p) * inv;
    const SLACK: f64 = 1e-9;
    if !(-SLACK..=1.0 + SLACK).contains(&u) {
        return None;
    }
    let q = cross(s, e1);
    let v = dot(d, q) * inv;
    if v < -SLACK || u + v > 1.0 + SLACK {
        return None;
    }
    let t = dot(e2, q) * inv;
    (t >= 0.0).then_some(t)
}

// ---- RNA reads (properties and foreach_get only) ----

fn prop(h: f64, name: &str) -> Option<rna::Value> {
    rna::get(h, crate::mirror::prop(h, name)?).ok()
}
fn handle(h: f64, name: &str) -> Option<f64> {
    prop(h, name)
        .filter(|v| v.tag == rna::HANDLE)
        .map(|v| v.num)
}
fn text(h: f64, name: &str) -> Option<String> {
    let v = prop(h, name)?;
    if v.tag != rna::STRING || v.str_.is_null() {
        return None;
    }
    // SAFETY: the shim keeps the string until the next rna call; copied at once.
    Some(
        unsafe { CStr::from_ptr(v.str_) }
            .to_string_lossy()
            .into_owned(),
    )
}
fn number(h: f64, name: &str) -> Option<f64> {
    prop(h, name)
        .filter(|v| v.tag == rna::NUMBER || v.tag == rna::BOOL)
        .map(|v| v.num)
}
fn numbers(h: f64, name: &str) -> Option<Vec<f64>> {
    let v = prop(h, name)?;
    if v.tag != rna::ARRAY || v.arr.is_null() || v.len <= 0 {
        return None;
    }
    // SAFETY: the shim keeps len doubles at arr until the next rna call; copied at once.
    Some(unsafe { std::slice::from_raw_parts(v.arr, v.len as usize) }.to_vec())
}
fn item(coll: f64, name: &str) -> Option<f64> {
    rna::coll_get(coll, 0, Some(name)).ok().flatten()
}
fn foreach(coll: f64, attr: &str, raw: i32, count: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; count * 4];
    rna::foreach(coll, attr, false, &mut buf, raw, u32::try_from(count).ok()?).ok()?;
    Some(buf)
}

/// What one named object is, for the targets.
enum Eval {
    Mesh(Box<Mesh>),
    Light { world: Affine, data: f64 },
    Other(&'static str),
}

struct Reader {
    originals: f64,
    evaluated: f64,
    /// Geometry objects that render (render-enabled base, hide_render off): the objects
    /// spatial_raycast's blockers come from too.
    renderable: std::collections::BTreeSet<String>,
    cache: BTreeMap<String, std::rc::Rc<Eval>>,
}

impl Reader {
    fn new(renderable: std::collections::BTreeSet<String>) -> Result<Self, CommandError> {
        let internal = |what: &str| {
            CommandError::new(
                ErrorCode::InternalError,
                format!("scene.validate targets: {what}"),
            )
        };
        let originals = rna::root(0)
            .ok()
            .and_then(|data| handle(data, "objects"))
            .ok_or_else(|| internal("no bpy.data.objects"))?;
        let evaluated = rna::root(1)
            .ok()
            .and_then(|c| handle(c, "view_layer"))
            .and_then(|vl| handle(vl, "depsgraph"))
            .and_then(|dg| handle(dg, "objects"))
            .ok_or_else(|| internal("no view layer depsgraph"))?;
        Ok(Self {
            originals,
            evaluated,
            renderable,
            cache: BTreeMap::new(),
        })
    }

    fn original(&self, name: &str) -> Option<f64> {
        item(self.originals, name)
    }

    fn get(&mut self, name: &str) -> std::rc::Rc<Eval> {
        if let Some(hit) = self.cache.get(name) {
            return hit.clone();
        }
        let eval = std::rc::Rc::new(self.read(name));
        self.cache.insert(name.to_string(), eval.clone());
        eval
    }

    fn read(&self, name: &str) -> Eval {
        let Some(original) = self.original(name) else {
            return Eval::Other("not_evaluated");
        };
        // What does not render takes no part: as subject, support or light it is unknown, and
        // spatial_raycast never names it a blocker.
        match text(original, "type").as_deref() {
            Some("LIGHT") if number(original, "hide_render") == Some(1.0) => {
                return Eval::Other("not_rendered");
            }
            Some("LIGHT") => {}
            Some("MESH") if !self.renderable.contains(name) => {
                return Eval::Other("not_rendered");
            }
            Some("MESH") => {}
            _ => return Eval::Other("not_a_mesh"),
        }
        // Objects hidden in the viewport or excluded are not in the view layer's depsgraph.
        let Some(ob) = item(self.evaluated, name) else {
            return Eval::Other("not_evaluated");
        };
        let Some(world) = numbers(ob, "matrix_world")
            .as_deref()
            .and_then(Affine::from_rna)
        else {
            return Eval::Other("not_evaluated");
        };
        let kind = text(ob, "type").unwrap_or_default();
        let Some(data) = handle(ob, "data") else {
            return Eval::Other("not_a_mesh");
        };
        match kind.as_str() {
            "LIGHT" => Eval::Light { world, data },
            // Its own mesh is not all of it: never a partial measurement.
            "MESH" if number(ob, "is_instancer") == Some(1.0) || nodes_instance(original) => {
                Eval::Other("instances")
            }
            "MESH" => read_mesh(world, data).map_or_else(Eval::Other, |m| Eval::Mesh(Box::new(m))),
            _ => Eval::Other("not_a_mesh"),
        }
    }
}

fn items(coll: f64) -> Vec<f64> {
    rna::coll_items(coll, <[f64]>::to_vec).unwrap_or_default()
}

/// Whether an enabled (viewport) geometry-nodes modifier's tree holds an INSTANCE_NODES node.
fn nodes_instance(original: f64) -> bool {
    fn tree_instances(tree: f64, depth: u32) -> bool {
        let Some(nodes) = handle(tree, "nodes") else {
            return false;
        };
        items(nodes).into_iter().any(|node| {
            let id = text(node, "bl_idname").unwrap_or_default();
            INSTANCE_NODES.contains(&id.as_str())
                || (id == "GeometryNodeGroup"
                    && depth < 8
                    && handle(node, "node_tree").is_some_and(|t| tree_instances(t, depth + 1)))
        })
    }
    let Some(modifiers) = handle(original, "modifiers") else {
        return false;
    };
    items(modifiers).into_iter().any(|m| {
        text(m, "type").as_deref() == Some("NODES")
            && number(m, "show_viewport") == Some(1.0)
            && handle(m, "node_group").is_some_and(|t| tree_instances(t, 0))
    })
}

fn read_mesh(world: Affine, data: f64) -> Result<Mesh, &'static str> {
    const NONE: &str = "no_triangles";
    let verts_coll = handle(data, "vertices").ok_or(NONE)?;
    let tris_coll = handle(data, "loop_triangles").ok_or(NONE)?;
    let len = |c: f64| rna::coll_len(c).ok().and_then(|n| usize::try_from(n).ok());
    let (nv, nt) = (len(verts_coll).ok_or(NONE)?, len(tris_coll).ok_or(NONE)?);
    if nv == 0 || nt == 0 {
        return Err(NONE);
    }
    if nt > MAX_TRIANGLES {
        return Err("too_many_triangles");
    }
    let co = foreach(verts_coll, "co", RAW_FLOAT, nv * 3).ok_or(NONE)?;
    let idx = foreach(tris_coll, "vertices", RAW_INT, nt * 3).ok_or(NONE)?;
    let f = |b: &[u8]| f32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
    let i = |b: &[u8]| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
    let verts: Vec<[f32; 3]> = co
        .as_chunks::<12>()
        .0
        .iter()
        .map(|c| [f(&c[0..4]), f(&c[4..8]), f(&c[8..12])])
        .collect();
    let tris: Vec<[u32; 3]> = idx
        .as_chunks::<12>()
        .0
        .iter()
        .map(|c| [i(&c[0..4]), i(&c[4..8]), i(&c[8..12])])
        .filter(|t| t.iter().all(|v| (*v as usize) < nv))
        .collect();
    Ok(Mesh::build(world, verts, tris))
}

// ---- the targets ----

/// One parsed `targets` item.
struct Target {
    subject: String,
    kind: Kind,
}
enum Kind {
    Support { support: String, tolerance: f64 },
    Light(String),
}

fn invalid(index: usize, message: &str) -> CommandError {
    CommandError::new(
        ErrorCode::ValidationError,
        format!("params.targets[{index}]: {message}"),
    )
    .with_hint("Each target is {subject, support[, tolerance]} or {subject, light}.")
}

fn parse(params: &Value) -> Result<Vec<Target>, CommandError> {
    let Some(items) = params.get("targets").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for (index, t) in items.iter().enumerate() {
        let s = |k: &str| t.get(k).and_then(Value::as_str).map(str::to_string);
        let subject = s("subject").ok_or_else(|| invalid(index, "subject is required"))?;
        let kind = match (s("support"), s("light")) {
            (Some(support), None) => Kind::Support {
                support,
                tolerance: t
                    .get("tolerance")
                    .and_then(Value::as_f64)
                    .unwrap_or(DEFAULT_TOLERANCE),
            },
            (None, Some(light)) if t.get("tolerance").is_none() => Kind::Light(light),
            (None, Some(_)) => return Err(invalid(index, "tolerance applies to support only")),
            _ => return Err(invalid(index, "give exactly one of support or light")),
        };
        out.push(Target { subject, kind });
    }
    Ok(out)
}

/// The evidence for every target, in order, and the issues it raises. No targets, no work.
pub(crate) fn evaluate(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<(Vec<Value>, Vec<Value>), CommandError> {
    let targets = parse(params)?;
    if targets.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    // Every renderable geometry object (without "objects", spatial_gather lists them, as the
    // blockers' spatial_raycast sees them), with the view layer's depsgraph evaluated.
    let raw = ctx
        .engine
        .inspect_op_json("spatial_gather", "{}")
        .map_err(shim_err)?;
    let gathered: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("spatial_gather JSON: {e}"),
        )
    })?;
    let renderable = gathered["frames"][0]["objects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["name"].as_str().map(str::to_string))
        .collect();
    crate::mirror::with_scope(|| {
        let mut reader = Reader::new(renderable)?;
        for (index, t) in targets.iter().enumerate() {
            let names = match &t.kind {
                Kind::Support { support, .. } => [&t.subject, support],
                Kind::Light(light) => [&t.subject, light],
            };
            for name in names {
                if reader.original(name).is_none() {
                    return Err(CommandError::new(
                        ErrorCode::NotFound,
                        format!("params.targets[{index}]: no object named '{name}'"),
                    ));
                }
            }
            if let Kind::Light(light) = &t.kind {
                let ob = reader.original(light).unwrap_or_default();
                if text(ob, "type").as_deref() != Some("LIGHT") {
                    return Err(invalid(index, &format!("'{light}' is not a LIGHT object")));
                }
            }
        }
        let mut entries = Vec::new();
        let mut issues = Vec::new();
        for t in &targets {
            let entry = match &t.kind {
                Kind::Support { support, tolerance } => {
                    support_entry(&mut reader, &t.subject, support, *tolerance)
                }
                Kind::Light(light) => light_entry(ctx, &mut reader, &t.subject, light)?,
            };
            raise(&entry, &mut issues);
            entries.push(entry);
        }
        Ok((entries, issues))
    })
}

fn unknown(mut entry: Map<String, Value>, reasons: Vec<String>) -> Value {
    entry.insert("state".into(), json!("unknown"));
    entry.insert("reasons".into(), json!(reasons));
    Value::Object(entry)
}

fn support_entry(reader: &mut Reader, subject: &str, support: &str, tolerance: f64) -> Value {
    let mut entry = Map::new();
    entry.insert("subject".into(), json!(subject));
    entry.insert("support".into(), json!(support));
    entry.insert("tolerance".into(), json!(tolerance));
    let (s, b) = (reader.get(subject), reader.get(support));
    let mut reasons = Vec::new();
    for (role, eval) in [("subject", &s), ("support", &b)] {
        match eval.as_ref() {
            Eval::Mesh(_) => {}
            Eval::Light { .. } => reasons.push(format!("{role}:not_a_mesh")),
            Eval::Other(why) => reasons.push(format!("{role}:{why}")),
        }
    }
    let (Eval::Mesh(s), Eval::Mesh(b)) = (s.as_ref(), b.as_ref()) else {
        return unknown(entry, reasons);
    };
    // Rays straight down (world −Z): a 9×9 grid of cell centres over the subject's world XY
    // bounds, and one from each point of its lowest geometry, which thin legs and pins are.
    let top = s.hi[2].max(b.hi[2]) + 1.0 + 0.01 * s.diag();
    let t_max = top - (s.lo[2].min(b.lo[2]) - 1.0);
    let (cx, cy) = (
        (s.hi[0] - s.lo[0]) / GRID as f64,
        (s.hi[1] - s.lo[1]) / GRID as f64,
    );
    let mut rays: Vec<[f64; 2]> = (0..GRID * GRID)
        .map(|k| {
            let (i, j) = (k / GRID, k % GRID);
            [
                s.lo[0] + (i as f64 + 0.5) * cx,
                s.lo[1] + (j as f64 + 0.5) * cy,
            ]
        })
        .collect();
    let band = tolerance.max(1e-3 * s.diag());
    rays.extend(s.low_points(band));
    let down = [0.0, 0.0, -1.0];
    let mut clearances = Vec::new();
    let (mut samples, mut low_samples) = (0usize, 0usize);
    let (mut open_subject, mut open_support, mut inside_support) = (0usize, 0usize, 0usize);
    for (k, [x, y]) in rays.into_iter().enumerate() {
        let o = [x, y, top];
        let subject_hits = s.hits(o, down, t_max);
        // The subject's top and bottom surfaces on this ray: its first and last intersections.
        let (Some(first), Some(last)) = (subject_hits.first(), subject_hits.last()) else {
            continue;
        };
        let (t_top, t_bottom) = (first.t, last.t);
        samples += 1;
        if k >= GRID * GRID {
            low_samples += 1;
        }
        // An odd count (a cup's bottom with no lid, an open tube) has no exit to pair with.
        if !subject_hits.len().is_multiple_of(2) {
            open_subject += 1;
            continue;
        }
        let support_hits = b.hits(o, down, t_max);
        let above = support_hits.iter().filter(|h| h.t < t_top).count();
        if above > 0 {
            // Support above the subject's top: inside it when an odd number of its surfaces lie
            // above, which reads only on a closed, outward-facing support along this ray.
            if !closed(&support_hits) {
                open_support += 1;
                continue;
            }
            if !above.is_multiple_of(2) {
                // The subject's top is inside the support. A support surface between its top and
                // bottom crosses it: a penetration from there. With none, a hollow shell (a room
                // made of an outward-facing box, standing on its floor's inner face) and a solid
                // block around the subject look the same along the ray: no measurement.
                match support_hits.iter().find(|h| h.t >= t_top && h.t < t_bottom) {
                    Some(h) => clearances.push(h.t - t_bottom),
                    None => inside_support += 1,
                }
                continue;
            }
        }
        // A support surface between the subject's top and bottom is inside it (depth from the
        // highest such surface); otherwise the nearest one at or below its bottom. A closed
        // support wholly above the subject (a ceiling, a shelf) takes no part.
        let support_hits = distances(support_hits);
        let inside = support_hits.iter().find(|t| **t >= t_top && **t < t_bottom);
        let below = support_hits.iter().find(|t| **t >= t_bottom);
        if let Some(t) = inside.or(below) {
            clearances.push(t - t_bottom);
        }
    }
    let unpaired = open_subject + open_support;
    entry.insert("unpaired".into(), json!(unpaired));
    entry.insert("inside_support".into(), json!(inside_support));
    if inside_support > 0 && clearances.is_empty() {
        if open_subject > 0 {
            reasons.push("subject:open_mesh".into());
        }
        if open_support > 0 {
            reasons.push("support:open_mesh".into());
        }
        reasons.push("support:inside_support".into());
        entry.insert("samples".into(), json!(samples));
        entry.insert("low_samples".into(), json!(low_samples));
        return unknown(entry, reasons);
    }
    if samples > 0 && unpaired == samples {
        if open_subject > 0 {
            reasons.push("subject:open_mesh".into());
        }
        if open_support > 0 {
            reasons.push("support:open_mesh".into());
        }
        entry.insert("samples".into(), json!(samples));
        entry.insert("low_samples".into(), json!(low_samples));
        return unknown(entry, reasons);
    }
    entry.insert("samples".into(), json!(samples));
    entry.insert("low_samples".into(), json!(low_samples));
    entry.insert("support_hits".into(), json!(clearances.len()));
    entry.insert(
        "support_hit_ratio".into(),
        json!(ratio(clearances.len(), samples - unpaired - inside_support)),
    );
    entry.insert("cell".into(), json!(round6(cx.max(cy))));
    if samples == 0 {
        reasons.push("subject:no_rays_hit".into());
        return unknown(entry, reasons);
    }
    let Some(min) = clearances.iter().copied().reduce(f64::min) else {
        reasons.push("support_not_below".into());
        return unknown(entry, reasons);
    };
    let contact = clearances.iter().filter(|d| d.abs() <= tolerance).count();
    let state = if min.abs() <= tolerance {
        "resting"
    } else if min > 0.0 {
        "floating"
    } else {
        "penetrating"
    };
    entry.insert("state".into(), json!(state));
    entry.insert("clearance".into(), json!(round6(min)));
    entry.insert("penetration".into(), json!(round6((-min).max(0.0))));
    entry.insert(
        "contact_ratio".into(),
        json!(ratio(contact, clearances.len())),
    );
    Value::Object(entry)
}

/// The ray parameters of hits, in order.
fn distances(hits: Vec<Hit>) -> Vec<f64> {
    hits.into_iter().map(|h| h.t).collect()
}

/// A subject sample: a point on its light-facing surface and the world normal there.
struct Sample {
    p: V3,
    n: V3,
}

fn light_entry(
    ctx: &mut CommandContext<'_>,
    reader: &mut Reader,
    subject: &str,
    light: &str,
) -> Result<Value, CommandError> {
    let mut entry = Map::new();
    entry.insert("subject".into(), json!(subject));
    entry.insert("light".into(), json!(light));
    let mut reasons = Vec::new();
    // Light linking is not evaluated: a linked light gets the reason, whatever else it shows.
    if let Some(ob) = reader.original(light)
        && let Some(ll) = handle(ob, "light_linking")
        && (handle(ll, "receiver_collection").is_some()
            || handle(ll, "blocker_collection").is_some())
    {
        reasons.push("light_linking".to_string());
    }
    let (s, l) = (reader.get(subject), reader.get(light));
    let s = match s.as_ref() {
        Eval::Mesh(m) => Some(m),
        Eval::Light { .. } => {
            reasons.push("subject:not_a_mesh".into());
            None
        }
        Eval::Other(why) => {
            reasons.push(format!("subject:{why}"));
            None
        }
    };
    let lw = match l.as_ref() {
        Eval::Light { world, data } => Some((*world, *data)),
        Eval::Other(why) => {
            reasons.push(format!("light:{why}"));
            None
        }
        Eval::Mesh(_) => None,
    };
    let (Some(s), Some((lw, data))) = (s, lw) else {
        return Ok(unknown(entry, reasons));
    };
    let kind = text(data, "type").unwrap_or_default();
    entry.insert("type".into(), json!(kind));
    // Blender lights emit along their local −Z.
    let emit = unit(mul(lw.axis(2), -1.0));
    let pos = lw.translation();
    let corners = s.corners_world();
    let center = s.center();
    let reach = s.diag() + 1.0;
    let mut samples: Vec<Sample> = Vec::new();
    let sun = kind == "SUN";
    let from_point = |dir: V3, origin: V3, t_max: f64, samples: &mut Vec<Sample>| {
        if let Some(h) = s.hits(origin, dir, t_max).first() {
            samples.push(Sample {
                p: add(origin, mul(dir, h.t)),
                n: s.normal(h.tri),
            });
        }
    };
    let grid = |w: V3| {
        let (u, v) = basis(w);
        let (mut a0, mut a1, mut b0, mut b1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        for c in corners {
            let q = sub(c, center);
            (a0, a1) = (a0.min(dot(q, u)), a1.max(dot(q, u)));
            (b0, b1) = (b0.min(dot(q, v)), b1.max(dot(q, v)));
        }
        let mut points = Vec::with_capacity(GRID * GRID);
        for i in 0..GRID {
            for j in 0..GRID {
                let a = a0 + (i as f64 + 0.5) * (a1 - a0) / GRID as f64;
                let b = b0 + (j as f64 + 0.5) * (b1 - b0) / GRID as f64;
                points.push(add(center, add(mul(u, a), mul(v, b))));
            }
        }
        points
    };
    if sun {
        // Parallel rays along the sun's direction: its location never matters.
        for target in grid(emit) {
            from_point(
                emit,
                sub(target, mul(emit, reach)),
                2.0 * reach,
                &mut samples,
            );
        }
    } else {
        let inside = (0..3).all(|a| pos[a] >= s.lo[a] && pos[a] <= s.hi[a]);
        if inside {
            reasons.push("light_inside_subject".into());
            return Ok(unknown(entry, reasons));
        }
        for target in grid(unit(sub(center, pos))) {
            let to = sub(target, pos);
            from_point(unit(to), pos, len(to) + reach, &mut samples);
        }
    }
    entry.insert("samples".into(), json!(samples.len()));
    if samples.is_empty() {
        reasons.push("subject:no_rays_hit".into());
        return Ok(unknown(entry, reasons));
    }
    // Line of sight, from each sample back toward the light: the first render-visible surface.
    let eps = 1e-5 * reach.max(1.0);
    let rays: Vec<[f64; 6]> = samples
        .iter()
        .map(|p| {
            let back = if sun {
                mul(emit, -1.0)
            } else {
                unit(sub(pos, p.p))
            };
            let o = add(p.p, mul(back, eps));
            [o[0], o[1], o[2], back[0], back[1], back[2]]
        })
        .collect();
    let raw = ctx
        .engine
        .inspect_op_json("spatial_raycast", &json!({"rays": rays}).to_string())
        .map_err(shim_err)?;
    let hits: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("spatial_raycast JSON: {e}"),
        )
    })?;
    let mut blocked: BTreeMap<String, usize> = BTreeMap::new();
    for (p, h) in samples
        .iter()
        .zip(hits["hits"].as_array().into_iter().flatten())
    {
        let Some(name) = h.get("object").and_then(Value::as_str) else {
            continue;
        };
        let distance = h
            .get("distance")
            .and_then(Value::as_f64)
            .unwrap_or(f64::MAX);
        let before_light = sun || distance < len(sub(pos, p.p)) - 2.0 * eps;
        if name != subject && before_light {
            *blocked.entry(name.to_string()).or_default() += 1;
        }
    }
    let n = samples.len();
    let blocked_count: usize = blocked.values().sum();
    entry.insert("unblocked_ratio".into(), json!(ratio(n - blocked_count, n)));
    let mut blockers: Vec<(String, usize)> = blocked.into_iter().collect();
    blockers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let blockers: Vec<Value> = blockers
        .into_iter()
        .map(|(name, count)| {
            let mut b = json!({"name": name, "ratio": ratio(count, n)});
            if let Some(ob) = reader.original(&name)
                && number(ob, "visible_shadow") == Some(0.0)
            {
                b["visible_shadow"] = json!(false);
            }
            b
        })
        .collect();
    entry.insert("blockers".into(), json!(blockers));
    match kind.as_str() {
        "SPOT" => {
            // A spot scaled unevenly across its axis has an elliptical cone, which this round
            // cone model does not measure: the evidence stands, the state is unknown.
            let (sx, sy) = (len(lw.axis(0)), len(lw.axis(1)));
            if (sx - sy).abs() > 1e-6 * sx.max(sy) {
                reasons.push("spot_non_uniform_scale".into());
            }
            let half = number(data, "spot_size").unwrap_or(0.0) / 2.0;
            let blend = number(data, "spot_blend").unwrap_or(0.0);
            let cos_half = half.cos();
            // Blender's spot falloff: full inside cos ≥ cos_half + (1 − cos_half)·blend.
            let full_cos = cos_half + (1.0 - cos_half) * blend;
            let cos_of = |p: &Sample| dot(emit, unit(sub(p.p, pos)));
            let inside = samples.iter().filter(|p| cos_of(p) >= cos_half).count();
            let full = samples.iter().filter(|p| cos_of(p) >= full_cos).count();
            let to_center = sub(center, pos);
            let radius = corners
                .iter()
                .map(|c| angle_deg(sub(*c, pos), to_center))
                .fold(0.0, f64::max);
            entry.insert(
                "cone_half_angle_deg".into(),
                json!(round6(half.to_degrees())),
            );
            entry.insert("blend".into(), json!(round6(blend)));
            entry.insert(
                "axis_to_subject_deg".into(),
                json!(round6(angle_deg(emit, to_center))),
            );
            entry.insert("subject_angular_radius_deg".into(), json!(round6(radius)));
            entry.insert("in_cone_ratio".into(), json!(ratio(inside, n)));
            entry.insert("full_ratio".into(), json!(ratio(full, n)));
        }
        "AREA" => {
            let facing = samples
                .iter()
                .filter(|p| dot(emit, sub(p.p, pos)) > 0.0)
                .count();
            let spread = number(data, "spread").unwrap_or(std::f64::consts::PI);
            let in_spread = samples
                .iter()
                .filter(|p| angle_deg(emit, sub(p.p, pos)) <= spread.to_degrees() / 2.0)
                .count();
            let side = match facing {
                0 => "back",
                f if f == n => "front",
                _ => "mixed",
            };
            entry.insert("emitting_side".into(), json!(side));
            entry.insert("facing_ratio".into(), json!(ratio(facing, n)));
            entry.insert(
                "angle_to_subject_deg".into(),
                json!(round6(angle_deg(emit, sub(center, pos)))),
            );
            entry.insert("spread_deg".into(), json!(round6(spread.to_degrees())));
            entry.insert("in_spread_ratio".into(), json!(ratio(in_spread, n)));
        }
        "SUN" => {
            let toward = mul(emit, -1.0);
            let facing = samples.iter().filter(|p| dot(p.n, toward) > 0.0).count();
            let incidence: Vec<f64> = samples.iter().map(|p| angle_deg(p.n, toward)).collect();
            let mean = incidence.iter().sum::<f64>() / n as f64;
            entry.insert("direction".into(), json!(emit.map(round6)));
            entry.insert(
                "elevation_deg".into(),
                json!(round6(toward[2].clamp(-1.0, 1.0).asin().to_degrees())),
            );
            entry.insert("facing_ratio".into(), json!(ratio(facing, n)));
            entry.insert(
                "incidence_deg".into(),
                json!({
                    "min": round6(incidence.iter().copied().fold(f64::MAX, f64::min)),
                    "mean": round6(mean),
                    "max": round6(incidence.iter().copied().fold(f64::MIN, f64::max)),
                }),
            );
        }
        _ => {}
    }
    if reasons.is_empty() {
        entry.insert("state".into(), json!("measured"));
    } else {
        entry.insert("state".into(), json!("unknown"));
        entry.insert("reasons".into(), json!(reasons));
    }
    Ok(Value::Object(entry))
}

/// Warnings for clear geometric contradictions only; an unknown target is an info issue.
fn raise(entry: &Value, issues: &mut Vec<Value>) {
    let subject = entry["subject"].as_str().unwrap_or_default();
    let mut push = |severity: &str, code: &str, message: String| {
        issues.push(
            json!({"severity": severity, "code": code, "object": subject, "message": message}),
        );
    };
    let state = entry["state"].as_str().unwrap_or_default();
    if state == "unknown" {
        let reasons: Vec<&str> = entry["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        push(
            "info",
            "target_unknown",
            format!("Target on '{subject}' is unknown: {}", reasons.join(", ")),
        );
    }
    if let Some(support) = entry["support"].as_str() {
        match state {
            "floating" => push(
                "warning",
                "support_gap",
                format!(
                    "'{subject}' floats {} above '{support}'",
                    entry["clearance"]
                ),
            ),
            "penetrating" => push(
                "warning",
                "support_penetration",
                format!(
                    "'{subject}' sinks {} into '{support}'",
                    entry["penetration"]
                ),
            ),
            _ => {}
        }
        return;
    }
    let light = entry["light"].as_str().unwrap_or_default();
    if entry["in_cone_ratio"] == json!(0.0) {
        push(
            "warning",
            "light_misses_subject",
            format!("Spot '{light}' cone covers none of '{subject}'"),
        );
    }
    if entry["emitting_side"] == "back" {
        push(
            "warning",
            "light_faces_away",
            format!("Area light '{light}' faces away from '{subject}'"),
        );
    }
    if entry["unblocked_ratio"] == json!(0.0) {
        push(
            "warning",
            "light_blocked",
            format!("Every sampled line from '{light}' to '{subject}' is blocked"),
        );
    }
}
