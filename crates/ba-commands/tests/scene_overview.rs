//! scene.inspect's overview: what a call that selects no objects reports about a scene it did
//! not build — the collection tree, object counts and parenting, a rig's control bones and
//! their custom properties, every action's frame range and users, cameras, lights, markers and
//! the shots they bind, materials, and the render and output settings. Empty classes are left
//! out; a thousand objects stay grouped instead of becoming rows; detail: true adds the rows
//! back. GPU-free, on the shared engine.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::shared_engine;
use serde_json::{Value, json};

/// The collection node of that name, anywhere in the tree.
fn node<'a>(nodes: &'a Value, name: &str) -> Option<&'a Value> {
    for node in nodes.as_array()? {
        if node["name"] == name {
            return Some(node);
        }
        if let Some(found) = node.get("children").and_then(|kids| self::node(kids, name)) {
            return Some(found);
        }
    }
    None
}

fn names(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn by_name<'a>(list: &'a Value, key: &str, name: &str) -> &'a Value {
    list.as_array()
        .and_then(|items| items.iter().find(|item| item[key] == name))
        .unwrap_or_else(|| panic!("no {key} '{name}' in {list}"))
}

#[test]
fn overview_reports_every_class_the_scene_has() {
    shared_engine(false, |eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-scene-overview");
        let mut cfg = BaConfig::default();
        let mut ok = |cmd: &str, params: Value| -> Value {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
        };
        ok("session.reset", json!({}));
        ok(
            "render.configure",
            json!({"engine": "CYCLES", "cycles_device": "CPU", "width": 640, "height": 360,
                   "samples": 7, "fps": 30, "frame_start": 2, "frame_end": 30,
                   "file_format": "OPEN_EXR"}),
        );
        ok(
            "rna.set",
            json!({"path": "scene.render.filepath", "value": "/tmp/ba-overview/"}),
        );
        for name in ["CamA", "CamB"] {
            ok("object.create", json!({"type": "camera", "name": name}));
        }
        ok("object.create", json!({"type": "light", "name": "Key"}));
        ok("object.create", json!({"type": "armature", "name": "Rig"}));
        ok(
            "armature.bones",
            json!({"object": "Rig", "bones": [
                {"name": "root", "head": [0.0, 0.0, 0.0], "tail": [0.0, 0.0, 1.0]},
                {"name": "arm", "head": [0.0, 0.0, 1.0], "tail": [0.0, 0.0, 2.0], "parent": "root"}
            ]}),
        );
        ok("object.create", json!({"type": "cube", "name": "Hero"}));
        ok(
            "object.set",
            json!({"name": "Hero", "parent": "Rig", "parent_bone": "arm"}),
        );
        ok("material.create", json!({"name": "Clay"}));
        ok(
            "material.assign",
            json!({"object": "Hero", "material": "Clay"}),
        );
        // An object-level control panel with bounds, and a control property on a pose bone.
        ok(
            "rig.define_controls",
            json!({"object": "CTRL", "create_empty_if_missing": true, "controls": [
                {"name": "spin", "default": 0.25, "min": 0.0, "max": 1.0, "description": "turn"}
            ]}),
        );
        // Nesting collections and writing a pose bone's custom property have no command of their
        // own, so the rig control and the two-deep tree are built through the binding (and
        // only checked in a build that has it).
        let scripted = cfg!(feature = "script");
        if scripted {
            ok(
                "script.run",
                json!({"code": "D.objects['Rig'].pose.bones['arm']['twist'] = 0.5;
                   const outer = D.collections.new('Outer');
                   C.scene.collection.children.link(outer);
                   const inner = D.collections.new('Inner');
                   outer.children.link(inner);
                   inner.objects.link(D.objects['Hero']);
                   C.scene.collection.objects.unlink(D.objects['Hero']);
                   return 'built';"}),
            );
        }
        // Two actions over different frame ranges, and a marker-bound camera each.
        for (object, first, last) in [("CamA", 2, 10), ("CamB", 20, 30)] {
            ok(
                "anim.keyframe",
                json!({"object": object, "data_path": "location",
                       "keys": [[first, [0.0, 0.0, 0.0]], [last, [1.0, 0.0, 0.0]]]}),
            );
        }
        ok(
            "marker.add",
            json!({"name": "s010", "frame": 2, "camera": "CamA"}),
        );
        ok(
            "marker.add",
            json!({"name": "s020", "frame": 20, "camera": "CamB"}),
        );

        let overview = ok("scene.inspect", json!({}));
        // The overview is the structure, not the rows; more says what it left out and how.
        assert!(
            overview.get("objects").is_none(),
            "overview must not list object rows: {overview}"
        );
        assert_eq!(overview["more"]["command"], "scene.inspect", "{overview}");
        assert_eq!(overview["more"]["params"], json!({"detail": true}));

        // Render and output settings, including the non-default frame range and engine.
        assert_eq!(overview["engine"], "CYCLES");
        assert_eq!(overview["resolution"], json!([640, 360, 100]));
        assert_eq!(overview["samples"], 7);
        assert_eq!(overview["fps"], 30);
        assert_eq!(overview["frame_start"], 2);
        assert_eq!(overview["frame_end"], 30);
        assert_eq!(overview["output"]["format"], "OPEN_EXR");
        assert_eq!(overview["output"]["path"], "/tmp/ba-overview/");

        // Counts per type instead of a row per object.
        assert_eq!(overview["counts"]["CAMERA"], 2, "{}", overview["counts"]);
        assert_eq!(overview["counts"]["ARMATURE"], 1, "{}", overview["counts"]);
        assert_eq!(overview["counts"]["LIGHT"], 1, "{}", overview["counts"]);
        assert_eq!(overview["objects_total"], 6, "{overview}");

        // The collection tree, two deep, with each collection's own objects by type.
        let tree = &overview["collections"];
        let root = node(tree, "Scene Collection").expect("master collection");
        assert!(names(&root["names"]["CAMERA"]).contains(&"CamA"), "{root}");
        if scripted {
            let outer = node(tree, "Outer").unwrap_or_else(|| panic!("Outer in {tree}"));
            let inner = node(&outer["children"], "Inner")
                .unwrap_or_else(|| panic!("Inner under Outer in {outer}"));
            assert_eq!(names(&inner["names"]["MESH"]), vec!["Hero"], "{inner}");
            assert_eq!(inner["objects"], 1, "{inner}");
        }

        // Parenting: Hero follows the rig's "arm" bone.
        let rig_parent = by_name(&overview["parents"], "name", "Rig");
        assert_eq!(
            names(&rig_parent["bones"]["arm"]),
            vec!["Hero"],
            "{rig_parent}"
        );

        // The rig: its bones in pose order and the control bone's custom property.
        let rig = by_name(&overview["armatures"], "name", "Rig");
        assert_eq!(rig["bones"], 2, "{rig}");
        assert_eq!(names(&rig["bone_names"]), vec!["root", "arm"], "{rig}");
        if scripted {
            let control = by_name(&rig["controls"], "bone", "arm");
            assert_eq!(control["props"]["twist"]["value"], 0.5, "{control}");
        }

        // The object-level control panel, with the property's range and tooltip.
        let panel = by_name(&overview["custom_props"], "object", "CTRL");
        assert_eq!(panel["props"]["spin"]["value"], 0.25, "{panel}");
        assert_eq!(panel["props"]["spin"]["min"], 0.0, "{panel}");
        assert_eq!(panel["props"]["spin"]["max"], 1.0, "{panel}");
        assert_eq!(panel["props"]["spin"]["description"], "turn", "{panel}");
        // UI-only metadata is not part of the overview.
        for key in ["step", "precision", "subtype"] {
            assert!(panel["props"]["spin"].get(key).is_none(), "{key}: {panel}");
        }

        // Actions with the frame range each covers and what uses it.
        let actions = overview["actions"].as_array().expect("actions").clone();
        assert_eq!(actions.len(), 2, "{actions:?}");
        let cam_a = actions
            .iter()
            .find(|a| names(&a["users"]).contains(&"CamA"))
            .unwrap_or_else(|| panic!("an action used by CamA: {actions:?}"));
        let cam_b = actions
            .iter()
            .find(|a| names(&a["users"]).contains(&"CamB"))
            .unwrap_or_else(|| panic!("an action used by CamB: {actions:?}"));
        assert_eq!(cam_a["frame_start"], json!(2.0), "{cam_a}");
        assert_eq!(cam_a["frame_end"], json!(10.0), "{cam_a}");
        assert_eq!(cam_b["frame_start"], json!(20.0), "{cam_b}");
        assert_eq!(cam_b["frame_end"], json!(30.0), "{cam_b}");

        // Cameras, lights and materials with how many slots use them.
        assert_eq!(
            by_name(&overview["cameras"], "name", "CamA")["type"],
            "PERSP"
        );
        assert!(
            by_name(&overview["cameras"], "name", "CamB")["lens"]
                .as_f64()
                .is_some()
        );
        assert!(
            by_name(&overview["lights"], "name", "Key")["energy"]
                .as_f64()
                .is_some()
        );
        assert_eq!(by_name(&overview["materials"], "name", "Clay")["slots"], 1);

        // Markers and the shots they bind over the scene range.
        let marker = by_name(&overview["markers"], "name", "s010");
        assert_eq!(marker["camera"], "CamA", "{marker}");
        let shot = by_name(&overview["shots"], "camera", "CamB");
        assert_eq!(shot["frame_start"], json!(20), "{shot}");
        assert_eq!(shot["frame_end"], json!(30), "{shot}");

        // Classes the scene has nothing of are left out entirely.
        for empty in [
            "libraries",
            "objects_unlinked",
            "collections_unlinked",
            "names_omitted",
        ] {
            assert!(overview.get(empty).is_none(), "{empty}: {overview}");
        }

        // Drill-down: rows for a group of objects, and one object in depth.
        let rows = ok("scene.inspect", json!({"type_filter": ["CAMERA"]}));
        let listed: Vec<&str> = rows["objects"]
            .as_array()
            .expect("rows")
            .iter()
            .filter_map(|row| row["name"].as_str())
            .collect();
        assert_eq!(listed, vec!["CamA", "CamB"], "{rows}");
        let hero = ok("scene.object_inspect", json!({"name": "Hero"}));
        assert_eq!(hero["parent"], "Rig", "{hero}");
        assert!(hero["transform"]["location"].is_array(), "{hero}");

        // detail: true is everything: the rows and the overview's sections together.
        let full = ok("scene.inspect", json!({"detail": true}));
        assert!(
            full["objects"]
                .as_array()
                .is_some_and(|rows| rows.len() == 6),
            "{}",
            full["objects"]
        );
        for section in [
            "collections",
            "counts",
            "armatures",
            "actions",
            "materials",
            "markers",
        ] {
            assert!(full.get(section).is_some(), "detail {section}: {full}");
        }
        assert_eq!(by_name(&full["armatures"], "name", "Rig")["bones"], 2);
    });
}

#[test]
fn a_thousand_objects_stay_grouped() {
    shared_engine(false, |eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-scene-overview-big");
        let mut cfg = BaConfig::default();
        let mut ok = |cmd: &str, params: Value| -> Value {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
        };
        ok("session.reset", json!({}));
        if cfg!(feature = "script") {
            ok(
                "script.run",
                json!({"code": "for (let i = 0; i < 2100; i++) {
                     const ob = D.objects.new('E' + i, null);
                     C.scene.collection.objects.link(ob);
                   }
                   return D.objects.length;"}),
            );
        } else {
            for i in 0..2100 {
                ok(
                    "object.create",
                    json!({"type": "empty", "name": format!("E{i}")}),
                );
            }
        }
        let overview = ok("scene.inspect", json!({}));
        assert!(
            overview.get("objects").is_none(),
            "no rows for 2100 objects"
        );
        assert_eq!(overview["counts"]["EMPTY"], 2100);
        assert_eq!(overview["objects_total"], 2100);
        // The listing is capped, and says how many names it left out.
        let listed = node(&overview["collections"], "Scene Collection").expect("master collection")
            ["names"]["EMPTY"]
            .as_array()
            .expect("names")
            .len();
        assert_eq!(listed, 2000, "{listed}");
        assert_eq!(overview["names_omitted"], 100);
    });
}
