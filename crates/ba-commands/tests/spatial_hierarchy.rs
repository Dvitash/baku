//! Hierarchy options of the spatial queries on a small rigged figure: camera.project and
//! camera.fit with include_children (an armature stands for the meshes it deforms) and
//! scene.overlaps with include_children / ignore_same_hierarchy. Expected values are analytic.
//! GPU-free. The rig is built through python.run_file in this test only (no armature command).

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

fn close(a: &Value, b: f64, tol: f64, what: &str) {
    let v = a
        .as_f64()
        .unwrap_or_else(|| panic!("{what}: not a number: {a}"));
    assert!((v - b).abs() <= tol, "{what}: {v} != {b}");
}

/// Set (empty) > Rig (armature: Lower 0..2 and Upper 2..4 along +Z) > Body and Head (2 m cubes
/// at z 1 and 2.5, each fully weighted to one bone, Armature modifier) and Gizmo (render-hidden
/// cube far away); Set > Desk (6 x 6 x 1.2 slab, top at z 0.1, crossing Body's bottom).
/// Upper is posed 1 m along +X, so the evaluated Head spans x 0..2.
const RIG: &str = r#"
import bpy, mathutils
sc = bpy.context.scene
vl = bpy.context.view_layer
def child(name, parent):
    ob = bpy.data.objects[name]
    ob.parent = parent
    ob.matrix_parent_inverse = mathutils.Matrix.Identity(4)
    return ob
arm = bpy.data.armatures.new("RigData")
rig = bpy.data.objects.new("Rig", arm)
sc.collection.objects.link(rig)
vl.objects.active = rig
bpy.ops.object.mode_set(mode='EDIT')
for name, z0, z1 in (("Lower", 0.0, 2.0), ("Upper", 2.0, 4.0)):
    b = arm.edit_bones.new(name)
    b.head = (0.0, 0.0, z0)
    b.tail = (0.0, 0.0, z1)
bpy.ops.object.mode_set(mode='OBJECT')
for name, bone in (("Body", "Lower"), ("Head", "Upper")):
    ob = child(name, rig)
    vg = ob.vertex_groups.new(name=bone)
    vg.add(list(range(len(ob.data.vertices))), 1.0, 'REPLACE')
    ob.modifiers.new("Armature", 'ARMATURE').object = rig
child("Gizmo", rig).hide_render = True
s = bpy.data.objects.new("Set", None)
sc.collection.objects.link(s)
child("Rig", s)
child("Desk", s)
pb = rig.pose.bones["Upper"]
pb.matrix = mathutils.Matrix.Translation((1.0, 0.0, 0.0)) @ rig.data.bones["Upper"].matrix_local
vl.update()
"#;

struct T {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl T {
    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, ba_protocol::CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            &self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }
    /// Python setup through python.run_file: these fixtures use Python-only machinery
    /// (edit-mode bones and mathutils) that the RNA binding does not expose.
    fn py(&mut self, code: &str) -> Value {
        let path = std::env::temp_dir().join(format!("ba-rig-{}.py", std::process::id()));
        std::fs::write(&path, code).expect("write the setup script");
        self.ok(
            "python.run_file",
            json!({"path": path.to_string_lossy(), "health": false}),
        )
    }
}

fn pairs(o: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = o["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let (a, b) = (p["a"].as_str().unwrap(), p["b"].as_str().unwrap());
            (a.min(b).to_string(), a.max(b).to_string())
        })
        .collect();
    out.sort();
    out
}

fn pair(a: &str, b: &str) -> (String, String) {
    (a.to_string(), b.to_string())
}

#[test]
fn hierarchy_options_on_a_rigged_figure() {
    let mut t = T {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-spatial-hierarchy"),
        cfg: BaConfig::default(),
    };
    t.ok("session.reset", json!({}));
    t.ok(
        "render.configure",
        json!({"width": 1920, "height": 1080, "percentage": 100}),
    );
    // Camera at y=-20 looking along +Y: camera x = world x, camera y = world z, depth = y + 20;
    // half view 0.36 x 0.2025 at depth 1.
    t.ok(
        "camera.configure",
        json!({"name": "Cam", "location": [0.0, -20.0, 0.0], "look_at": [0.0, 0.0, 0.0], "lens": 50.0, "set_active": true}),
    );
    for (name, loc, scale) in [
        ("Body", [0.0, 0.0, 1.0], [1.0, 1.0, 1.0]),
        ("Head", [0.0, 0.0, 2.5], [1.0, 1.0, 1.0]),
        ("Gizmo", [50.0, 0.0, 0.0], [1.0, 1.0, 1.0]),
        ("Desk", [0.0, 0.0, -0.5], [3.0, 3.0, 0.6]),
    ] {
        t.ok(
            "object.create",
            json!({"type": "cube", "name": name, "location": loc, "scale": scale}),
        );
    }
    t.py(RIG);

    // The evaluated figure: Body x -1..1, z 0..2; Head (posed) x 0..2, z 1.5..3.5; y -1..1.
    // Its union is x -1..2, z 0..3.5, nearest depth 19.
    let u = |x: f64, d: f64| 0.5 + x / d / 0.72;
    let v = |z: f64, d: f64| 0.5 + z / d / 0.405;
    let want = [u(-1.0, 19.0), v(0.0, 19.0), u(2.0, 19.0), v(3.5, 19.0)];
    for exact in [false, true] {
        let p = t.ok(
            "camera.project",
            json!({"objects": ["Rig"], "include_children": true, "exact": exact}),
        );
        let row = &p["objects"][0];
        assert_eq!(row["name"], "Rig");
        assert_eq!(row["type"], "ARMATURE");
        assert_eq!(
            row["source"],
            if exact {
                "hierarchy_exact"
            } else {
                "hierarchy_bounds"
            }
        );
        assert_eq!(row["included_count"], 2, "Gizmo is render-hidden: {row}");
        for (i, w) in want.iter().enumerate() {
            close(
                &row["bounds"][i],
                *w,
                1e-4,
                &format!("exact={exact} bounds[{i}]"),
            );
        }
        close(&row["visible_fraction"], 1.0, 1e-9, "visible_fraction");
        assert_eq!(row["cropped"], json!([]));
        close(&row["depth"][0], 19.0, 1e-4, "near depth");
        close(&row["depth"][1], 21.0, 1e-4, "far depth");
        let d = (0.5f64 * 0.5 + 400.0 + 1.75 * 1.75).sqrt();
        close(&row["distance"], d, 1e-4, "distance to the union centre");
    }
    // Without the option the armature's own bounds are projected.
    let own = t.ok("camera.project", json!({"objects": ["Rig"]}));
    assert_eq!(own["objects"][0]["source"], "bounds");
    assert!(own["objects"][0].get("included_count").is_none());
    // A range keeps the hierarchy source and count in its summary row.
    let r = t.ok(
        "camera.project",
        json!({"objects": ["Rig", "Desk"], "include_children": true, "frame_start": 1, "frame_end": 3}),
    );
    assert_eq!(r["objects"][0]["source"], "hierarchy_bounds");
    assert_eq!(r["objects"][0]["included_count"], 2);
    assert_eq!(r["objects"][1]["name"], "Desk");
    assert_eq!(r["objects"][1]["included_count"], 1);
    let e = t
        .call("camera.project", json!({"include_children": true}))
        .unwrap_err();
    assert!(e.message.contains("objects"), "{}", e.message);

    // camera.fit frames the same union.
    let f = t.ok(
        "camera.fit",
        json!({"objects": ["Rig"], "include_children": true}),
    );
    for (i, w) in want.iter().enumerate() {
        close(
            &f["before"]["bounds"][i],
            *w,
            1e-4,
            &format!("fit before bounds[{i}]"),
        );
    }

    // --- scene.overlaps: Body crosses Desk and Head; Head and Desk do not meet.
    let parts = json!(["Body", "Head", "Desk"]);
    let o = t.ok("scene.overlaps", json!({"objects": parts, "exact": true}));
    assert_eq!(pairs(&o), vec![pair("Body", "Desk"), pair("Body", "Head")]);
    assert!(o.get("skipped_same_hierarchy").is_none());
    // Top-level roots: everything sits under Set, so every pair is one hierarchy.
    let o = t.ok(
        "scene.overlaps",
        json!({"objects": parts, "exact": true, "ignore_same_hierarchy": true}),
    );
    assert_eq!(pairs(&o), vec![]);
    assert_eq!(o["skipped_same_hierarchy"], 2);
    // The figure against the desk in one call.
    let o = t.ok(
        "scene.overlaps",
        json!({"objects": ["Rig"], "against": ["Desk"], "include_children": true, "exact": true}),
    );
    assert_eq!(pairs(&o), vec![pair("Body", "Desk")]);
    assert!(o["pairs"][0]["intersecting_tris"].as_u64().unwrap() > 0);
    assert_eq!(o["objects_checked"], 3);
    // Listed objects split the Set hierarchy: the figure's own parts are skipped, the desk is not.
    let o = t.ok(
        "scene.overlaps",
        json!({"objects": ["Rig", "Desk"], "include_children": true, "ignore_same_hierarchy": true, "exact": true}),
    );
    assert_eq!(pairs(&o), vec![pair("Body", "Desk")]);
    assert_eq!(o["skipped_same_hierarchy"], 1);
    // Bounding boxes alone: the same split.
    let o = t.ok(
        "scene.overlaps",
        json!({"objects": ["Rig", "Desk"], "include_children": true, "ignore_same_hierarchy": true}),
    );
    assert_eq!(pairs(&o), vec![pair("Body", "Desk")]);
}
