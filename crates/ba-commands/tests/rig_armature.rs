//! Rigs without operators: object.create armature, armature.bones / armature.inspect,
//! pose-bone constraints (IK with pole, damped track, copy location), mesh.vertex_groups and the
//! ARMATURE modifier, and script.run's bulk vertex groups. GPU-free, on the shared engine.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

#[cfg(feature = "script")]
mod support;
#[cfg(feature = "script")]
use support::key_two;

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut s = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("teartest-rig"),
            cfg: BaConfig::default(),
        };
        s.ok("session.reset", json!({}));
        s
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn get(&mut self, path: &str) -> Value {
        self.ok("rna.get", json!({"path": path}))["value"].clone()
    }
}

fn near(a: &Value, b: &[f64]) -> bool {
    a.as_array().is_some_and(|v| {
        v.len() == b.len()
            && v.iter()
                .zip(b)
                .all(|(x, y)| (x.as_f64().unwrap() - y).abs() < 1e-4)
    })
}

fn bone<'v>(inspect: &'v Value, name: &str) -> &'v Value {
    inspect["bones"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == json!(name))
        .unwrap_or_else(|| panic!("no bone {name}: {inspect}"))
}

/// A small leg rig: listed child-first to check that order does not matter.
fn leg(s: &mut Session) {
    s.ok(
        "object.create",
        json!({"type": "armature", "name": "Rig", "props": {"display_type": "BBONE"}}),
    );
    let out = s.ok(
        "armature.bones",
        json!({"object": "Rig", "bones": [
            {"name": "shin.L", "head": [0.1, 0, 0.5], "tail": [0.1, 0, 0.1], "parent": "thigh.L", "connect": true},
            {"name": "thigh.L", "head": [0.1, 0, 1.0], "tail": [0.1, 0.02, 0.52], "parent": "hips"},
            {"name": "hips", "head": [0, 0, 1.0], "tail": [0, 0.12, 1.0], "parent": "root", "deform": false},
            {"name": "root", "head": [0, 0, 0], "tail": [0, 0.4, 0], "deform": false, "rotation_mode": "XYZ"},
            {"name": "foot.L", "head": [0.1, 0, 0.1], "tail": [0.1, -0.15, 0], "parent": "shin.L", "connect": true, "inherit_scale": "NONE"},
            {"name": "spine", "head": [0, 0, 1.0], "tail": [0, 0, 1.4], "parent": "hips", "bbone_segments": 6,
             "bbone_handle_type_start": "AUTO", "bbone_handle_type_end": "ABSOLUTE",
             "props": {"bbone_easein": 0.5, "bbone_custom_handle_end": "chest"}},
            {"name": "chest", "head": [0, 0, 1.4], "tail": [0, 0, 1.7], "parent": "spine", "connect": true},
            {"name": "ankle_ik.L", "head": [0.1, 0, 0.1], "tail": [0.1, 0.1, 0.1], "parent": "root", "deform": false, "rotation_mode": "XYZ"},
            {"name": "knee_pole.L", "head": [0.1, -0.6, 0.5], "tail": [0.1, -0.5, 0.5], "parent": "root", "deform": false}
        ]}),
    );
    assert_eq!(out["created"].as_array().unwrap().len(), 9, "{out}");
    assert_eq!(out["bones"], json!(9), "{out}");
}

#[test]
fn armature_bones_in_one_pass() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        leg(&mut s);
        assert_eq!(s.get("objects[\"Rig\"].data.display_type"), json!("BBONE"));
        let rig = s.ok("armature.inspect", json!({"object": "Rig"}));
        // connect snaps the head to the parent's tail, as bpy.
        assert!(
            near(&bone(&rig, "shin.L")["head"], &[0.1, 0.02, 0.52]),
            "{rig}"
        );
        assert_eq!(bone(&rig, "shin.L")["parent"], json!("thigh.L"));
        assert_eq!(bone(&rig, "shin.L")["connect"], json!(true));
        assert_eq!(bone(&rig, "hips")["deform"], json!(false));
        assert_eq!(bone(&rig, "spine")["bbone_segments"], json!(6));
        // rotation_mode reaches non-deforming control bones' pose bones too.
        assert_eq!(bone(&rig, "ankle_ik.L")["rotation_mode"], json!("XYZ"));
        assert_eq!(
            bone(&rig, "knee_pole.L")["rotation_mode"],
            json!("QUATERNION")
        );
        assert_eq!(
            s.get("objects[\"Rig\"].data.bones[\"foot.L\"].inherit_scale"),
            json!("NONE")
        );
        assert_eq!(
            s.get("objects[\"Rig\"].data.bones[\"spine\"].bbone_handle_type_end"),
            json!("ABSOLUTE")
        );
        assert_eq!(
            s.get("objects[\"Rig\"].data.bones[\"spine\"].bbone_custom_handle_end.name"),
            json!("chest")
        );
        let ease = s.get("objects[\"Rig\"].data.bones[\"spine\"].bbone_easein");
        assert!((ease.as_f64().unwrap() - 0.5).abs() < 1e-6, "{ease}");

        // An update changes only what it names; an error changes nothing.
        s.ok("armature.bones", json!({"object": "Rig", "bones": [{"name": "chest", "roll": 0.25, "pose_props": {"ik_stretch": 0.1}}]}));
        let chest = s.ok(
            "armature.inspect",
            json!({"object": "Rig", "bones": ["chest"]}),
        );
        assert!(
            (chest["bones"][0]["roll"].as_f64().unwrap() - 0.25).abs() < 1e-4,
            "{chest}"
        );
        assert!(
            near(&chest["bones"][0]["tail"], &[0.0, 0.0, 1.7]),
            "{chest}"
        );
        for (bones, code) in [
            (
                json!([{"name": "x", "head": [0, 0, 0], "tail": [0, 0, 1], "parent": "nope"}]),
                ErrorCode::NotFound,
            ),
            (
                json!([{"name": "root", "parent": "shin.L"}]),
                ErrorCode::ValidationError,
            ),
            (
                json!([{"name": "y", "head": [0, 0, 0], "tail": [0, 0, 1], "props": {"no_such": 1}}]),
                ErrorCode::ValidationError,
            ),
            (json!([{"name": "z"}]), ErrorCode::ValidationError),
        ] {
            let err = s
                .call("armature.bones", json!({"object": "Rig", "bones": bones}))
                .unwrap_err();
            assert_eq!(err.code, code, "{bones}: {err:?}");
        }
        assert_eq!(
            s.ok("armature.inspect", json!({"object": "Rig"}))["bones"]
                .as_array()
                .unwrap()
                .len(),
            9
        );

        // remove reparents children to the removed bone's parent.
        let out = s.ok(
            "armature.bones",
            json!({"object": "Rig", "remove": ["knee_pole.L"]}),
        );
        assert_eq!(out["removed"], json!(["knee_pole.L"]));
        assert_eq!(out["bones"], json!(8));
        // rig.drive reaches a pose bone's IK stretch.
        s.ok("object.create", json!({"type": "empty", "name": "CTRL"}));
        s.ok("rig.define_controls", json!({"object": "CTRL", "controls": [{"name": "leg_stretch", "default": 0.25, "min": 0, "max": 1}]}));
        let drv = s.ok("rig.drive", json!({"object": "Rig", "data_path": "pose.bones[\"shin.L\"].ik_stretch", "expression": "leg_stretch",
            "variables": [{"name": "leg_stretch", "type": "SINGLE_PROP", "target": "CTRL", "data_path": "[\"leg_stretch\"]"}]}));
        assert_eq!(drv["is_valid"], json!(true), "{drv}");
    });
}

/// scene.object_inspect bones:true: every pose bone in world space at each frame, following the
/// animated armature object; objects that are no armature carry no bones. The keys come from
/// the bpy binding, so this needs script.run.
#[cfg(feature = "script")]
#[test]
fn pose_bones_in_world_space_over_frames() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        leg(&mut s);
        s.ok("object.create", json!({"type": "empty", "name": "E"}));
        s.ok(
            "script.run",
            key_two("Rig", "location", 0, [(1.0, 0.0), (11.0, 10.0)]),
        );
        let rows = s.ok(
            "scene.object_inspect",
            json!({"objects": ["Rig", "E"], "frames": [1, 11], "bones": true}),
        );
        let frames = rows["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 2, "{rows}");
        for (frame, x) in frames.iter().zip([0.0, 10.0]) {
            let objects = frame["objects"].as_array().unwrap();
            let rig = objects.iter().find(|o| o["name"] == "Rig").unwrap();
            let spine = bone(rig, "spine");
            assert!(near(&spine["head"], &[x, 0.0, 1.0]), "{spine}");
            assert!(near(&spine["tail"], &[x, 0.0, 1.4]), "{spine}");
            let m = &spine["matrix_world"];
            assert!(
                near(&json!([m[0][3], m[1][3], m[2][3]]), &[x, 0.0, 1.0]),
                "{m}"
            );
            assert_eq!(rig["bones"].as_array().unwrap().len(), 9);
            let empty = objects.iter().find(|o| o["name"] == "E").unwrap();
            assert!(empty.get("bones").is_none(), "{empty}");
        }
        assert_eq!(s.get("scene.frame_current"), json!(1), "frame restored");
    });
}

#[test]
fn pose_bone_constraints() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        leg(&mut s);
        let ik = s.ok("constraint.add", json!({"object": "Rig", "bone": "shin.L", "type": "IK", "name": "IK",
            "target": "Rig", "subtarget": "ankle_ik.L", "pole_target": "Rig", "pole_subtarget": "knee_pole.L",
            "props": {"chain_count": 2, "pole_angle": -std::f64::consts::FRAC_PI_2, "use_stretch": true}}));
        assert_eq!(ik["bone"], json!("shin.L"), "{ik}");
        assert_eq!(ik["name"], json!("IK"));
        assert_eq!(ik["pole_target"], json!("Rig"));
        assert_eq!(ik["pole_subtarget"], json!("knee_pole.L"));
        let path = "objects[\"Rig\"].pose.bones[\"shin.L\"].constraints[\"IK\"]";
        assert_eq!(s.get(&format!("{path}.chain_count")), json!(2));
        // An explicit name is kept exactly, so drivers can address it.
        let dt = s.ok("constraint.add", json!({"object": "Rig", "bone": "chest", "type": "DAMPED_TRACK", "name": "Damped Track", "target": "Rig", "subtarget": "spine", "props": {"track_axis": "TRACK_Z"}}));
        assert_eq!(dt["name"], json!("Damped Track"));
        s.ok("object.create", json!({"type": "empty", "name": "Reach"}));
        let cl = s.ok("constraint.add", json!({"object": "Rig", "bone": "ankle_ik.L", "type": "COPY_LOCATION", "props": {"target": "Reach"}}));
        assert_eq!(cl["target"], json!("Reach"), "{cl}");
        // The object's own stack stays empty; set and remove reach the bone's stack.
        assert!(
            s.ok(
                "constraint.add",
                json!({"object": "Rig", "type": "COPY_SCALE"})
            )["count"]
                == json!(1)
        );
        s.ok(
            "constraint.set",
            json!({"object": "Rig", "bone": "shin.L", "name": "IK", "influence": 0.5}),
        );
        let inf = s.get(&format!("{path}.influence")).as_f64().unwrap();
        assert!((inf - 0.5).abs() < 1e-6);
        let out = s.ok(
            "constraint.remove",
            json!({"object": "Rig", "bone": "chest", "name": "Damped Track"}),
        );
        assert_eq!(out["remaining"], json!(0), "{out}");
        let err = s
            .call(
                "constraint.add",
                json!({"object": "Rig", "bone": "nope", "type": "IK"}),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
        s.ok("object.create", json!({"type": "cube", "name": "Box"}));
        let err = s
            .call(
                "constraint.add",
                json!({"object": "Box", "bone": "x", "type": "IK"}),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState);
        let err = s
            .call(
                "constraint.add",
                json!({"object": "Box", "type": "COPY_LOCATION", "pole_target": "Rig"}),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
    });
}

#[test]
fn vertex_groups_and_armature_modifier() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        leg(&mut s);
        s.ok(
            "object.create",
            json!({"type": "grid", "name": "Skin", "params": {"subdivisions": 3}}),
        );
        let vertices = s.ok("scene.object_inspect", json!({"name": "Skin"}))["mesh"]["vertices"]
            .as_u64()
            .unwrap() as usize;
        let mut dense = vec![0.0; vertices];
        dense[0] = 1.0;
        dense[1] = 0.5;
        let out = s.ok(
            "mesh.vertex_groups",
            json!({"object": "Skin", "groups": [
                {"name": "thigh.L", "indices": [0, 1, 2], "weights": [1, 0.5, 0.25]},
                {"name": "shin.L", "indices": [3, 4], "weights": 1},
                {"name": "spine", "weights": dense}
            ]}),
        );
        let groups = out["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 3, "{out}");
        assert_eq!(groups[0]["assigned"], json!(3));
        assert_eq!(groups[1]["assigned"], json!(2));
        assert_eq!(groups[2]["assigned"], json!(2));
        let out = s.ok("mesh.vertex_groups", json!({"object": "Skin", "groups": [{"name": "thigh.L", "indices": [1], "weights": [0.5], "mode": "SUBTRACT"}]}));
        assert_eq!(out["groups"][0]["assigned"], json!(2), "{out}");
        let out = s.ok(
            "mesh.vertex_groups",
            json!({"object": "Skin", "remove": ["spine"]}),
        );
        assert_eq!(out["groups"].as_array().unwrap().len(), 2);
        let err = s.call("mesh.vertex_groups", json!({"object": "Skin", "groups": [{"name": "a", "indices": [99999], "weights": 1}]})).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
        let err = s
            .call("mesh.vertex_groups", json!({"object": "Rig", "groups": []}))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState);

        // ARMATURE first, ahead of an existing WEIGHTED_NORMAL, its rig given by name.
        s.ok(
            "modifier.add",
            json!({"object": "Skin", "type": "WEIGHTED_NORMAL"}),
        );
        let m = s.ok("modifier.add", json!({"object": "Skin", "type": "ARMATURE", "index": 0, "props": {"object": "Rig", "use_vertex_groups": true, "use_bone_envelopes": false}}));
        assert_eq!(m["index"], json!(0), "{m}");
        assert_eq!(s.get("objects[\"Skin\"].modifiers[0].object"), json!("Rig"));
        s.ok("object.set", json!({"name": "Skin", "parent": "Rig"}));
    });
}

#[cfg(feature = "script")]
#[test]
fn bulk_vertex_groups_round_trip() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng);
        s.ok(
            "object.create",
            json!({"type": "grid", "name": "Skin", "params": {"subdivisions": 6}}),
        );
        let code = "const n = (await ba.scene.object_inspect({name: 'Skin'})).mesh.vertices;\n\
            const w = new Float32Array(n);\n\
            for (let i = 0; i < n; i++) w[i] = (i % 7) / 6;\n\
            const idx = new Int32Array([0, 1, 2]);\n\
            const set = await bulk.vertex_groups({object: 'Skin', groups: [{name: 'dense', weights: w}, {name: 'sparse', indices: idx, weights: 0.75}]});\n\
            const got = await bulk.vertex_group_weights({object: 'Skin'});\n\
            const dense = got.groups.find(g => g.name === 'dense').weights;\n\
            let maxErr = 0; for (let i = 0; i < n; i++) maxErr = Math.max(maxErr, Math.abs(dense[i] - w[i]));\n\
            const sparse = got.groups.find(g => g.name === 'sparse').weights;\n\
            return {n, vertices: got.vertices, maxErr, sparse: [sparse[0], sparse[2], sparse[3]], isTyped: dense instanceof Float32Array, set: set.groups.map(g => [g.name, g.assigned])};";
        let out = s.ok("script.run", json!({"code": code}));
        let r = &out["result"];
        assert_eq!(r["n"], r["vertices"], "{out}");
        assert!(r["maxErr"].as_f64().unwrap() < 1e-6, "{out}");
        assert_eq!(r["sparse"], json!([0.75, 0.75, 0]), "{out}");
        assert_eq!(r["isTyped"], json!(true));
        // Zero weights leave the vertex unassigned: 1 in 7 weights is 0.
        let n = r["n"].as_u64().unwrap();
        assert_eq!(r["set"][0], json!(["dense", n - n.div_ceil(7)]), "{out}");
        let err = s.call("script.run", json!({"code": "await bulk.vertex_groups({object: 'Skin', groups: [{name: 'x', weights: [1, 2]}]})"})).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
    });
}
