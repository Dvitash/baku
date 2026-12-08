//! scene.inspect's overview: what a call that selects no objects reports about a scene it did
//! not build — the collection tree, object counts and parenting, a rig's control bones and
//! their custom properties, the empties marked as anchors, every action's frame range and
//! users, cameras, lights, markers and the shots they bind, materials, and the render and
//! output settings. Empty classes are left out; a thousand objects stay grouped instead of
//! becoming rows; detail: true adds the rows back. GPU-free, on the shared engine.
//!
//! The scene is built through script.run, the only way left to create objects, so this needs
//! the crate's `script` feature.
#![cfg(feature = "script")]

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

/// The scene the overview reads: two cameras, a sun, a rig with a bone-parented hero, a
/// material, a control panel, an anchor, two actions and two marker-bound shots — built the
/// only way left, through script.run's bpy binding.
const BUILD: &str = r#"const scene = C.scene;
for (const name of ["CamA", "CamB"]) {
  const cam = D.cameras.new(name);
  const ob = D.objects.new(name, cam);
  scene.collection.objects.link(ob);
}
D.objects.get("CamB").location = [1, 0, 0];

const light = D.lights.new("Key", "SUN");
scene.collection.objects.link(D.objects.new("Key", light));

const armature = D.armatures.new("Rig");
const rig = D.objects.new("Rig", armature);
scene.collection.objects.link(rig);
C.view_layer.objects.active = rig;
rig.select_set(true);
await bpy.ops.object.mode_set({mode: "EDIT"}, {object: rig});
const root = armature.edit_bones.new("root");
root.head = [0, 0, 0];
root.tail = [0, 0, 1];
const arm = armature.edit_bones.new("arm");
arm.head = [0, 0, 1];
arm.tail = [0, 0, 2];
arm.parent = root;
await bpy.ops.object.mode_set({mode: "OBJECT"}, {object: rig});

const mesh = D.meshes.new("Hero");
mesh.from_pydata([[0, 0, 0], [0, 0, 1], [0, 0, 2]], [], [[0, 1, 2]]);
const hero = D.objects.new("Hero", mesh);
scene.collection.objects.link(hero);
hero.parent = rig;
hero.parent_type = "BONE";
hero.parent_bone = "arm";

const clay = D.materials.new("Clay");
hero.data.materials.append(clay);

// A control panel object with a ranged property, and a rig control on a pose bone.
const ctrl = D.objects.new("CTRL", null);
scene.collection.objects.link(ctrl);
ctrl["spin"] = 0.25;
ctrl.id_properties_ui("spin").update({min: 0.0, max: 1.0, description: "turn"});
rig.pose.bones.get("arm")["twist"] = 0.5;

// An empty whose only property is an anchor, and one with a property next to its anchor.
const top = D.objects.new("AnchorTop", null);
scene.collection.objects.link(top);
top["anchor"] = "top";
const side = D.objects.new("AnchorSide", null);
scene.collection.objects.link(side);
side["anchor"] = 0.75;
side["layer"] = 2;

// Two actions over different frame ranges.
for (const [name, first, last] of [["CamA", 2, 10], ["CamB", 20, 30]]) {
  const ob = D.objects.get(name);
  ob.animation_data_create();
  ob.animation_data.action = D.actions.new(name + "Act");
  const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, "location", {index: 0});
  fc.keyframe_points.add(2);
  fc.keyframe_points.foreach_set("co", new Float32Array([first, 0, last, 1]));
  fc.update();
}

scene.timeline_markers.new("s010", {frame: 2}).camera = D.objects.get("CamA");
scene.timeline_markers.new("s020", {frame: 20}).camera = D.objects.get("CamB");

// Render and output settings, as render.frame reads them.
scene.render.engine = "CYCLES";
scene.cycles.device = "CPU";
scene.render.resolution_x = 640;
scene.render.resolution_y = 360;
scene.cycles.samples = 7;
scene.render.fps = 30;
scene.frame_start = 2;
scene.frame_end = 30;
scene.render.image_settings.file_format = "OPEN_EXR";
scene.render.filepath = "/tmp/ba-overview/";

// A two-deep collection tree; Hero lives in the inner collection only.
const outer = D.collections.new("Outer");
scene.collection.children.link(outer);
const inner = D.collections.new("Inner");
outer.children.link(inner);
inner.objects.link(hero);
scene.collection.objects.unlink(hero);
return "built";"#;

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
        ok("script.run", json!({"code": BUILD}));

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
        assert_eq!(overview["objects_total"], 8, "{overview}");

        // The collection tree, two deep, with each collection's own objects by type.
        let tree = &overview["collections"];
        let root = node(tree, "Scene Collection").expect("master collection");
        assert!(names(&root["names"]["CAMERA"]).contains(&"CamA"), "{root}");
        let outer = node(tree, "Outer").unwrap_or_else(|| panic!("Outer in {tree}"));
        let inner = node(&outer["children"], "Inner")
            .unwrap_or_else(|| panic!("Inner under Outer in {outer}"));
        assert_eq!(names(&inner["names"]["MESH"]), vec!["Hero"], "{inner}");
        assert_eq!(inner["objects"], 1, "{inner}");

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
        let control = by_name(&rig["controls"], "bone", "arm");
        assert_eq!(control["props"]["twist"]["value"], 0.5, "{control}");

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

        // Anchors: the empties carrying an "anchor", compact (value and type); an empty whose
        // only property is its anchor is listed here once, not in custom_props too.
        let top = by_name(&overview["anchors"], "name", "AnchorTop");
        assert_eq!(top["value"], "top", "{top}");
        assert_eq!(top["type"], "STRING", "{top}");
        assert!(top.get("description").is_none(), "no UI metadata: {top}");
        let side = by_name(&overview["anchors"], "name", "AnchorSide");
        assert_eq!(side["value"], 0.75, "{side}");
        let panels = overview["custom_props"].as_array().expect("custom_props");
        assert!(
            panels.iter().all(|panel| panel["object"] != "AnchorTop"),
            "an anchor-only empty must not be repeated in custom_props: {panels:?}"
        );
        // One that carries another property keeps its whole panel.
        let side_panel = by_name(&overview["custom_props"], "object", "AnchorSide");
        assert_eq!(side_panel["props"]["layer"]["value"], 2, "{side_panel}");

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
        assert!(
            rows.get("collections").is_none(),
            "a row result has no overview sections: {rows}"
        );
        let hero = ok("scene.object_inspect", json!({"name": "Hero"}));
        assert_eq!(hero["parent"], "Rig", "{hero}");
        assert!(hero["transform"]["location"].is_array(), "{hero}");

        // detail: true is everything: the rows and the overview's sections together.
        let full = ok("scene.inspect", json!({"detail": true}));
        assert!(
            full["objects"]
                .as_array()
                .is_some_and(|rows| rows.len() == 8),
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
fn long_overview_sections_are_capped_and_counted() {
    shared_engine(false, |eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-scene-overview-caps");
        let mut cfg = BaConfig::default();
        let mut ok = |cmd: &str, params: Value| -> Value {
            handlers
                .dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
                .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
        };
        ok("session.reset", json!({}));
        ok(
            "script.run",
            json!({"code": "for (let i = 0; i < 50; i++) {
                 D.actions.new('Take' + i);
                 D.materials.new('Mat' + i);
                 C.scene.timeline_markers.new('m' + i, {frame: 1 + i});
               }
               return [D.actions.length, D.materials.length];"}),
        );

        let overview = ok("scene.inspect", json!({}));
        for (section, omitted_key) in [
            ("actions", "actions_omitted"),
            ("materials", "materials_omitted"),
            ("markers", "markers_omitted"),
        ] {
            let rows = overview[section]
                .as_array()
                .unwrap_or_else(|| panic!("{section} missing: {overview}"));
            assert_eq!(rows.len(), 48, "{section}: {overview}");
            assert_eq!(overview[omitted_key], 2, "{omitted_key}: {overview}");
            let more = overview["more"]["omitted"].as_str().expect("more");
            assert!(
                more.contains(&format!("2 {section} past the first 48")),
                "{omitted_key} must reach the more hint: {more}"
            );
        }
        assert_eq!(overview["more"]["params"], json!({"detail": true}));

        // detail: true is the whole file: every entry, no omission counts.
        let full = ok("scene.inspect", json!({"detail": true}));
        for (section, omitted_key) in [
            ("actions", "actions_omitted"),
            ("materials", "materials_omitted"),
            ("markers", "markers_omitted"),
        ] {
            assert_eq!(
                full[section].as_array().map(Vec::len),
                Some(50),
                "{section}: {full}"
            );
            assert!(full.get(omitted_key).is_none(), "{omitted_key}: {full}");
        }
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
        ok(
            "script.run",
            json!({"code": "for (let i = 0; i < 2100; i++) {
                 const ob = D.objects.new('E' + i, null);
                 C.scene.collection.objects.link(ob);
               }
               return D.objects.length;"}),
        );
        let overview = ok("scene.inspect", json!({}));
        assert!(
            overview.get("objects").is_none(),
            "no rows for 2100 objects"
        );
        assert_eq!(overview["counts"]["EMPTY"], 2100);
        assert_eq!(overview["objects_total"], 2100);
        // The listing is capped at OVERVIEW_NAMES and says how many names it left out.
        let listed = node(&overview["collections"], "Scene Collection").expect("master collection")
            ["names"]["EMPTY"]
            .as_array()
            .expect("names")
            .len();
        assert_eq!(listed, 24, "{listed}");
        assert_eq!(overview["names_omitted"], 2076);
        // The cap's call to action lists the names.
        assert_eq!(
            overview["more"]["params"],
            json!({"detail": true}),
            "{overview}"
        );
    });
}
