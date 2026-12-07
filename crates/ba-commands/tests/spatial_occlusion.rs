//! camera.project occlusion=true: the shim's CPU depth + object-index pass.
//! An orthographic camera makes every expected fraction analytic (pixel edges line up with the
//! cube edges at the default 512 buffer). GPU-free.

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

struct T {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl T {
    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.handlers
            .dispatch(
                cmd,
                &params,
                &self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    /// Python setup through python.run_file: these fixtures use Python-only machinery
    /// (from_pydata with non-finite coordinates, node-type scans, operator-built instancers)
    /// that the RNA binding does not expose.
    fn py(&mut self, code: &str) -> Value {
        let path = std::env::temp_dir().join(format!("ba-occl-{}.py", std::process::id()));
        std::fs::write(&path, code).expect("write the setup script");
        self.ok(
            "python.run_file",
            json!({"path": path.to_string_lossy(), "health": false}),
        )
    }
}

fn row<'a>(out: &'a Value, name: &str) -> &'a Value {
    out["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no row {name}: {out}"))
}

fn occluders(occ: &Value) -> Vec<&str> {
    occ["occluders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect()
}

/// Mover (1 m wide, 4 m tall) slides from x=-8 at frame 1 to x=8 at frame 33, linearly.
const MOVER: &str = "import bpy\no = bpy.data.objects['Mover']\nfor x, fr in ((-8.0, 1), (8.0, 33)):\n    o.location = (x, -6.0, 0.0)\n    o.keyframe_insert('location', frame=fr)\nfor fc in o.animation_data.action.fcurves if hasattr(o.animation_data.action, 'fcurves') else []:\n    for k in fc.keyframe_points:\n        k.interpolation = 'LINEAR'\nfor layer in getattr(o.animation_data.action, 'layers', []):\n    for strip in layer.strips:\n        for bag in strip.channelbags:\n            for fc in bag.fcurves:\n                for k in fc.keyframe_points:\n                    k.interpolation = 'LINEAR'\nbpy.context.scene.frame_set(1)\nresult = True";

/// Two boxes with one material each: Haze renders only as a volume (Volume linked, Surface not),
/// Solid has a surface.
const MATERIALS: &str = "import bpy\nfor ob, socket, node in (('Haze', 'Volume', 'ShaderNodeVolumePrincipled'), ('Solid', 'Surface', 'ShaderNodeBsdfPrincipled')):\n    m = bpy.data.materials.new(ob + 'Mat')\n    if m.node_tree is None:\n        m.use_nodes = True\n    nt = m.node_tree\n    nt.nodes.clear()\n    out = nt.nodes.new('ShaderNodeOutputMaterial')\n    nt.links.new(nt.nodes.new(node).outputs[0], out.inputs[socket])\n    bpy.data.objects[ob].data.materials.append(m)\nresult = True";

#[test]
fn occlusion_fractions_and_occluders() {
    let mut t = T {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-occlusion"),
        cfg: BaConfig::default(),
    };
    t.ok("session.reset", json!({}));
    t.ok(
        "render.configure",
        json!({"width": 1920, "height": 1080, "percentage": 100}),
    );
    // Orthographic camera at y=-20 looking along +Y: the frame spans x -8..8, z -4.5..4.5,
    // 32 buffer pixels per metre (512 x 288).
    t.ok(
        "camera.configure",
        json!({"name": "Cam", "type": "ORTHO", "ortho_scale": 16.0, "location": [0.0, -20.0, 0.0], "look_at": [0.0, 0.0, 0.0], "set_active": true}),
    );
    t.ok(
        "object.create",
        json!({"type": "empty", "name": "Fig", "location": [5.0, 0.0, 3.0]}),
    );
    for (name, loc, scale) in [
        // A face fully behind a prop.
        ("Face", [-5.0, 0.0, 0.0], [1.0, 1.0, 1.0]),
        ("Prop", [-5.0, -4.0, 0.0], [1.2, 1.2, 1.2]),
        // Half of Target (x -1..1) behind Half (x 0..2).
        ("Target", [0.0, 0.0, 0.0], [1.0, 1.0, 1.0]),
        ("Half", [1.0, -4.0, 0.0], [1.0, 1.0, 1.0]),
        // Nothing in front.
        ("Lone", [5.0, 0.0, 0.0], [1.0, 1.0, 1.0]),
        ("Mover", [-8.0, -6.0, 0.0], [0.5, 0.5, 2.0]),
        // Faces behind a volume-only box and behind the same box with a surface.
        ("HazeFace", [0.0, 0.0, -3.2], [1.0, 1.0, 1.0]),
        ("Haze", [0.0, -4.0, -3.2], [1.2, 1.2, 1.2]),
        ("SolidFace", [5.0, 0.0, -3.2], [1.0, 1.0, 1.0]),
        ("Solid", [5.0, -4.0, -3.2], [1.2, 1.2, 1.2]),
        // A small figure: a lens covering a quarter of its head.
        ("FigHead", [5.0, 0.0, 3.0], [0.5, 0.5, 0.5]),
        ("FigLens", [5.0, -2.0, 3.25], [0.25, 0.25, 0.25]),
    ] {
        let mut p = json!({"type": "cube", "name": name, "location": loc, "scale": scale});
        if name.starts_with("Fig") {
            p["parent"] = json!("Fig");
        }
        t.ok("object.create", p);
    }
    t.py(MOVER);
    t.py(MATERIALS);

    let p = t.ok(
        "camera.project",
        json!({"objects": ["Face", "Target", "Lone"], "occlusion": true, "frame": 1}),
    );
    assert_eq!(p["occlusion_buffer"], json!([512, 288]));
    let face = &row(&p, "Face")["occlusion"];
    close(
        &face["unoccluded_fraction"],
        0.0,
        1e-9,
        "face behind the prop",
    );
    assert_eq!(occluders(face), ["Prop"]);
    close(
        &face["occluders"][0]["fraction"],
        1.0,
        1e-9,
        "prop hides all",
    );
    assert_eq!(face["pixels"], 64 * 64);
    let target = &row(&p, "Target")["occlusion"];
    close(&target["unoccluded_fraction"], 0.5, 1e-9, "half overlap");
    assert_eq!(occluders(target), ["Half"]);
    close(
        &target["occluders"][0]["fraction"],
        0.5,
        1e-9,
        "Half's share",
    );
    let lone = &row(&p, "Lone")["occlusion"];
    close(&lone["unoccluded_fraction"], 1.0, 1e-9, "clean shot");
    assert_eq!(occluders(lone), Vec::<&str>::new());
    assert!(p.get("hint").is_some());
    // Volume-only materials do not occlude; the same box with a surface does.
    let v = t.ok(
        "camera.project",
        json!({"objects": ["HazeFace", "SolidFace"], "occlusion": true, "frame": 1}),
    );
    let haze = &row(&v, "HazeFace")["occlusion"];
    close(&haze["unoccluded_fraction"], 1.0, 1e-9, "face behind haze");
    assert_eq!(occluders(haze), Vec::<&str>::new());
    let solid = &row(&v, "SolidFace")["occlusion"];
    close(
        &solid["unoccluded_fraction"],
        0.0,
        1e-9,
        "face behind a solid box",
    );
    assert_eq!(occluders(solid), ["Solid"]);
    let plain = t.ok("camera.project", json!({"objects": ["Face"]}));
    assert!(row(&plain, "Face").get("occlusion").is_none());
    assert!(plain.get("occlusion_buffer").is_none());

    // include_children: the lens does not hide the figure as a whole, but parts names the head.
    let fig = t.ok(
        "camera.project",
        json!({"objects": ["Fig"], "include_children": true, "occlusion": true, "frame": 1}),
    );
    let occ = &row(&fig, "Fig")["occlusion"];
    close(&occ["unoccluded_fraction"], 1.0, 1e-9, "figure as a whole");
    let parts = occ["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1, "only the hidden head: {occ}");
    assert_eq!(parts[0]["name"], "FigHead");
    close(
        &parts[0]["unoccluded_fraction"],
        0.75,
        1e-9,
        "head behind lens",
    );
    assert_eq!(occluders(&parts[0]), ["FigLens"]);

    // A frame range: Mover crosses Lone (x 4..6) around frame 27.
    let r = t.ok(
        "camera.project",
        json!({"objects": ["Lone"], "occlusion": true, "frame_start": 1, "frame_end": 33, "frame_step": 2, "per_frame": true}),
    );
    let occ = &row(&r, "Lone")["occlusion"];
    close(
        &occ["unoccluded_fraction"]["min"],
        0.5,
        1e-9,
        "min over the range",
    );
    close(
        &occ["unoccluded_fraction"]["max"],
        1.0,
        1e-9,
        "max over the range",
    );
    assert_eq!(occ["min_frame"], 27);
    let m = &occ["occluders"][0];
    assert_eq!(m["name"], "Mover");
    close(&m["fraction"], 0.5, 1e-9, "Mover's peak share");
    assert_eq!(m["peak_frame"], 27);
    assert_eq!(
        (
            m["frame_start"].as_i64(),
            m["frame_end"].as_i64(),
            m["frames"].as_i64()
        ),
        (Some(25), Some(29), Some(3))
    );
    let f25 = r["per_frame"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["frame"] == 25)
        .unwrap();
    close(
        &f25["objects"][0]["occlusion"]["unoccluded_fraction"],
        0.75,
        1e-9,
        "frame 25",
    );

    // camera.project without objects lists the hidden face as in frame and says it is not seen.
    let v = t.ok("camera.project", json!({"occlusion": true, "frame": 1}));
    close(
        &row(&v, "Face")["occlusion"]["unoccluded_fraction"],
        0.0,
        1e-9,
        "visible: face",
    );
    close(
        &row(&v, "Prop")["occlusion"]["unoccluded_fraction"],
        1.0,
        1e-9,
        "visible: prop",
    );

    // Render-hidden objects do not occlude.
    t.ok(
        "rna.set",
        json!({"path": "objects[\"Prop\"].hide_render", "value": true}),
    );
    let p = t.ok(
        "camera.project",
        json!({"objects": ["Face"], "occlusion": true, "frame": 1}),
    );
    close(
        &row(&p, "Face")["occlusion"]["unoccluded_fraction"],
        1.0,
        1e-9,
        "prop hidden from render",
    );
    t.ok(
        "rna.set",
        json!({"path": "objects[\"Prop\"].hide_render", "value": false}),
    );

    // Perspective camera from x=0: by parallax the face's right edge and its +X side (x/depth
    // -0.221..-0.1905 past the prop's side at -0.221) show beside the prop: 0.0305 / 0.1253 of
    // its width, its full height.
    t.ok(
        "camera.configure",
        json!({"name": "Cam", "type": "PERSP", "lens": 35.0}),
    );
    let p = t.ok(
        "camera.project",
        json!({"objects": ["Face", "Lone"], "occlusion": true, "frame": 1}),
    );
    close(
        &row(&p, "Face")["occlusion"]["unoccluded_fraction"],
        0.0305 / 0.1253,
        0.015,
        "persp: face",
    );
    close(
        &row(&p, "Lone")["occlusion"]["unoccluded_fraction"],
        1.0,
        1e-9,
        "persp: lone",
    );

    // --- Regression tests: huge finite coords, NaN vertices, instancers, active/muted Material Output ---
    t.ok("session.reset", json!({"width": 128, "height": 128}));
    t.ok(
        "camera.configure",
        json!({"name": "Cam2", "location": [0, -10, 0], "look_at": [0, 0, 0], "set_active": true}),
    );
    t.ok(
        "object.create",
        json!({"type": "cube", "name": "BehindBig", "location": [0, 0, 0]}),
    );
    t.py(r#"
import bpy
me = bpy.data.meshes.new("BigWall")
me.from_pydata([(-2,-4,-2), (1e10,-4,-2), (1e10,-4,2), (-2,-4,2)], [], [(0,1,2,3)])
ob = bpy.data.objects.new("BigWall", me)
bpy.context.scene.collection.objects.link(ob)

nan_me = bpy.data.meshes.new("NanObj")
nan_me.from_pydata([(-2,-4,-2), (2,-4,2), (float("nan"),-4,0)], [], [(0,1,2)])
nan_ob = bpy.data.objects.new("NanObj", nan_me)
bpy.context.scene.collection.objects.link(nan_ob)
"#);
    let p_big = t.ok(
        "camera.project",
        json!({"objects": ["BehindBig", "NanObj"], "occlusion": true}),
    );
    close(
        &row(&p_big, "BehindBig")["occlusion"]["unoccluded_fraction"],
        0.0,
        1e-9,
        "huge wall occludes target",
    );
    assert_eq!(
        row(&p_big, "BehindBig")["occlusion"]["occluders"][0]["name"],
        json!("BigWall"),
        "{p_big}"
    );
    assert_eq!(
        row(&p_big, "NanObj")["occlusion"]["pixels"],
        json!(0),
        "NaN triangle must not rasterize fake pixels: {p_big}"
    );

    // Geometry Nodes instancer must never report itself as its own occluder, and pure instancer
    // must report non-zero pixels as a target.
    t.ok("session.reset", json!({"width": 128, "height": 128}));
    t.ok(
        "camera.configure",
        json!({"name": "Cam3", "location": [0, -10, 0], "look_at": [0, 0, 0], "set_active": true}),
    );
    t.py(r#"
import bpy
def make_inst(name, join_orig, x):
    bpy.ops.mesh.primitive_cube_add(location=(x, 0, 0))
    ob = bpy.context.active_object
    ob.name = name
    mod = ob.modifiers.new("GN", "NODES")
    ng = bpy.data.node_groups.new("GN_" + name, "GeometryNodeTree")
    ng.interface.new_socket("Geometry", in_out="INPUT", socket_type="NodeSocketGeometry")
    ng.interface.new_socket("Geometry", in_out="OUTPUT", socket_type="NodeSocketGeometry")
    mod.node_group = ng
    gi = ng.nodes.new("NodeGroupInput")
    go = ng.nodes.new("NodeGroupOutput")
    cube = ng.nodes.new("GeometryNodeMeshCube")
    cube.inputs["Size"].default_value = (2.0, 2.0, 2.0)
    pt = ng.nodes.new("GeometryNodePoints")
    pt.inputs["Position"].default_value = (0.0, -3.0, 0.0)
    iop = ng.nodes.new("GeometryNodeInstanceOnPoints")
    ng.links.new(pt.outputs["Points"], iop.inputs["Points"])
    ng.links.new(cube.outputs["Mesh"], iop.inputs["Instance"])
    if join_orig:
        join = ng.nodes.new("GeometryNodeJoinGeometry")
        ng.links.new(gi.outputs["Geometry"], join.inputs["Geometry"])
        ng.links.new(iop.outputs["Instances"], join.inputs["Geometry"])
        ng.links.new(join.outputs["Geometry"], go.inputs["Geometry"])
    else:
        ng.links.new(iop.outputs["Instances"], go.inputs["Geometry"])

make_inst("SelfInst", True, -1.5)
make_inst("PureInst", False, 1.5)
"#);
    let p_inst = t.ok(
        "camera.project",
        json!({"objects": ["SelfInst", "PureInst"], "occlusion": true}),
    );
    close(
        &row(&p_inst, "SelfInst")["occlusion"]["unoccluded_fraction"],
        1.0,
        1e-9,
        "instancer must not self-occlude",
    );
    assert!(
        row(&p_inst, "PureInst")["occlusion"]["pixels"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "pure instancer target must rasterize its instances: {p_inst}"
    );

    // volume_only respects active Material Output (NODE_DO_OUTPUT) and muted outputs (NODE_MUTED).
    t.ok("session.reset", json!({"width": 128, "height": 128}));
    t.ok(
        "camera.configure",
        json!({"name": "Cam4", "type": "ORTHO", "ortho_scale": 12.0, "location": [0, -10, 0], "look_at": [0, 0, 0], "set_active": true}),
    );
    t.py(r#"
import bpy
def pair(tag, x, mode):
    bpy.ops.mesh.primitive_cube_add(size=0.8, location=(x, 2, 0))
    bpy.context.active_object.name = "T_" + tag
    bpy.ops.mesh.primitive_cube_add(size=1.2, location=(x, -2, 0))
    box = bpy.context.active_object
    box.name = "B_" + tag
    mat = bpy.data.materials.new("M_" + tag)
    mat.use_nodes = True
    nt = mat.node_tree
    out1 = [n for n in nt.nodes if n.type == "OUTPUT_MATERIAL"][0]
    bsdf = [n for n in nt.nodes if n.type == "BSDF_PRINCIPLED"][0]
    vol = nt.nodes.new("ShaderNodeVolumePrincipled")
    nt.links.clear()
    if mode == "active_vol_inactive_surf":
        out1.is_active_output = True
        nt.links.new(vol.outputs["Volume"], out1.inputs["Volume"])
        out2 = nt.nodes.new("ShaderNodeOutputMaterial")
        out2.is_active_output = False
        nt.links.new(bsdf.outputs["BSDF"], out2.inputs["Surface"])
    elif mode == "active_empty_inactive_vol":
        out1.is_active_output = True
        out2 = nt.nodes.new("ShaderNodeOutputMaterial")
        out2.is_active_output = False
        nt.links.new(vol.outputs["Volume"], out2.inputs["Volume"])
    box.data.materials.append(mat)

pair("Haze", -3.0, "active_vol_inactive_surf")
pair("Solid", 3.0, "active_empty_inactive_vol")
"#);
    let p_vol = t.ok(
        "camera.project",
        json!({"objects": ["T_Haze", "T_Solid"], "occlusion": true}),
    );
    close(
        &row(&p_vol, "T_Haze")["occlusion"]["unoccluded_fraction"],
        1.0,
        1e-9,
        "active volume output with inactive surface does not occlude",
    );
    close(
        &row(&p_vol, "T_Solid")["occlusion"]["unoccluded_fraction"],
        0.0,
        1e-9,
        "active unlinked output with inactive volume occludes",
    );
}
