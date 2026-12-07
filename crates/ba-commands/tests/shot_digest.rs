//! The shot-cache scene digest (blend_digest) changes with everything a render can see and
//! stays put otherwise; isolated shot cameras get their own digest. CPU only, no render.

use ba_commands::blend_digest::{SceneDigest, digest_blend};
use blender_sys::BlenderEngine;

const SCENE: &str = r#"
import bpy
sc = bpy.context.scene
for o in list(bpy.data.objects):
    bpy.data.objects.remove(o, do_unlink=True)
me = bpy.data.meshes.new("Plane")
me.from_pydata([(-1, -1, 0), (1, -1, 0), (1, 1, 0), (-1, 1, 0)], [], [(0, 1, 2, 3)])
ob = bpy.data.objects.new("Plane", me)
sc.collection.objects.link(ob)
mat = bpy.data.materials.new("Mat")
me.materials.append(mat)
ob.keyframe_insert("location", frame=1)
ob.location.x = 2
ob.keyframe_insert("location", frame=10)
ob.location.x = 0
fc = ob.driver_add("scale", 2)
fc.driver.expression = "1.0"
ob["k"] = 1
sc.world = sc.world or bpy.data.worlds.new("World")
for n, x in [("CamA", 0), ("CamB", 10), ("CamC", 20)]:
    c = bpy.data.objects.new(n, bpy.data.cameras.new(n))
    sc.collection.objects.link(c)
    c.location = (x, 0, 10)
cb = bpy.data.objects["CamB"]
cb.keyframe_insert("location", frame=1)
sc.timeline_markers.new("s1", frame=1).camera = bpy.data.objects["CamA"]
sc.timeline_markers.new("s2", frame=10).camera = cb
sc.timeline_markers.new("s3", frame=20).camera = bpy.data.objects["CamC"]
sc.camera = bpy.data.objects["CamA"]
sc.frame_start, sc.frame_end = 1, 30
"#;

fn cams() -> Vec<String> {
    ["CamA", "CamB", "CamC"].map(String::from).to_vec()
}

fn digest(eng: &BlenderEngine) -> SceneDigest {
    // Under the cargo state dir (target/test-state), not the temp directory, so the .blend
    // copies these tests save go with target/.
    let dir =
        ba_protocol::platform::state_dir().join(format!("ba-shot-digest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("scene.blend");
    eng.file_save(&path, true, false).expect("save copy");
    let bytes = std::fs::read(&path).unwrap();
    digest_blend(&bytes, &cams()).expect("digest")
}

fn py(eng: &BlenderEngine, code: &str) {
    let out = eng
        .python_exec(&format!(
            "import bpy\nsc = bpy.context.scene\nD = bpy.data\n{code}"
        ))
        .expect(code);
    let out: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(
        out["error"].is_null() && out["stderr"].as_str().unwrap_or("").is_empty(),
        "{code}: {out}"
    );
}

fn local(d: &SceneDigest, cam: &str) -> u64 {
    assert!(d.cameras[cam].isolated, "{cam} should be isolated: {d:?}");
    d.cameras[cam].local
}

#[test]
fn digest_tracks_render_inputs_and_isolates_shot_cameras() {
    let eng = BlenderEngine::init_default(false).expect("ba_init");
    eng.file_reset(64, 36, 1, 24).expect("file_reset");
    py(&eng, SCENE);

    // The first save after creating datablocks may still order their IDProperties
    // differently (a one-off cache miss, never a false hit).
    digest(&eng);
    let base = digest(&eng);
    assert_eq!(base.uncacheable, None);
    assert_eq!(
        digest(&eng),
        base,
        "saving twice without edits must not change the digest"
    );
    for cam in ["CamA", "CamB", "CamC"] {
        local(&base, cam);
    }

    // Active camera, markers and the frame number are carried by the shot key, not the
    // digest. (Animated values the current frame wrote back into the scene are part of it.)
    py(
        &eng,
        "sc.camera = D.objects['CamC']\nsc.timeline_markers[1].frame = 12",
    );
    let moved = digest(&eng);
    assert_eq!(moved.global, base.global, "camera/marker edits");
    assert_eq!(moved.cameras, base.cameras);
    eng.scene_set_frame(5).unwrap();
    assert_ne!(
        digest(&eng).global,
        base.global,
        "animated values at frame 5"
    );
    eng.scene_set_frame(1).unwrap();
    digest(&eng);
    assert_eq!(digest(&eng), base, "back at frame 1");

    // Editing one isolated camera changes only its own digest.
    let before = digest(&eng);
    py(&eng, "D.objects['CamA'].location.z = 11");
    let after = digest(&eng);
    assert_eq!(after.global, before.global);
    assert_ne!(local(&after, "CamA"), local(&before, "CamA"));
    assert_eq!(local(&after, "CamB"), local(&before, "CamB"));
    py(&eng, "D.cameras['CamC'].lens = 35");
    let lens = digest(&eng);
    assert_eq!(lens.global, after.global);
    assert_ne!(local(&lens, "CamC"), local(&after, "CamC"));
    // A camera's own action is local to it.
    py(
        &eng,
        "cb = D.objects['CamB']\ncb.location.y = 3\ncb.keyframe_insert('location', frame=15)",
    );
    let anim = digest(&eng);
    assert_eq!(anim.global, lens.global);
    assert_ne!(local(&anim, "CamB"), local(&lens, "CamB"));

    // Everything else a render sees changes the global digest.
    let edits = [
        "D.materials['Mat'].diffuse_color = (1, 0, 0, 1)",
        "D.materials['Mat'].use_nodes = True\nD.materials['Mat'].node_tree.nodes['Principled BSDF'].inputs['Roughness'].default_value = 0.123",
        "sc.world.color = (0.2, 0.3, 0.4)",
        "sc.render.resolution_x = 77",
        "sc.view_settings.exposure = 0.5",
        "sc.eevee.taa_render_samples = 3",
        "ad = D.objects['Plane'].animation_data\nad.action.layers[0].strips[0].channelbag(ad.action_slot).fcurves[0].keyframe_points[1].co.y = 3",
        "D.objects['Plane'].animation_data.drivers[0].driver.expression = '1.5'",
        "D.meshes['Plane'].vertices[0].co.z = 0.25",
        "D.objects['Plane'].hide_render = True",
        "sc.frame_end = 40",
        "D.objects['Plane']['k'] = 2",
        "m = D.meshes['Plane']\nm.use_auto_texspace = False\nm.texspace_location = (1, 2, 3)",
    ];
    for edit in edits {
        let before = digest(&eng);
        py(&eng, edit);
        let after = digest(&eng);
        assert_ne!(after.global, before.global, "edit not detected: {edit}");
        assert_eq!(
            after.cameras, before.cameras,
            "camera digests moved on: {edit}"
        );
    }

    // Anything else pointing at a camera, or a scripted driver naming it, ends its isolation.
    py(
        &eng,
        "c = D.objects.new('Child', None)\nsc.collection.objects.link(c)\nc.parent = D.objects['CamA']",
    );
    py(
        &eng,
        "con = D.objects['Plane'].constraints.new('COPY_LOCATION')\ncon.target = D.objects['CamB']",
    );
    py(
        &eng,
        "fc = D.objects['Plane'].driver_add('scale', 0)\nfc.driver.expression = \"bpy.data.objects['CamC'].location.x\"",
    );
    let shared = digest(&eng);
    for cam in ["CamA", "CamB", "CamC"] {
        assert!(
            !shared.cameras[cam].isolated,
            "{cam} should not be isolated"
        );
    }
    // ID properties pointing at a camera (as geometry-node inputs do) count as references.
    py(
        &eng,
        "c = D.objects.new('CamE', D.cameras.new('CamE'))\nsc.collection.objects.link(c)",
    );
    let cam_e = |eng: &BlenderEngine| {
        digest_blend(&std::fs::read(save(eng)).unwrap(), &["CamE".into()]).unwrap()
    };
    assert!(cam_e(&eng).cameras["CamE"].isolated);
    py(&eng, "D.objects['Plane']['target'] = D.objects['CamE']");
    assert!(!cam_e(&eng).cameras["CamE"].isolated);
    let before = digest(&eng);
    py(&eng, "D.objects['CamA'].location.z = 12");
    assert_ne!(digest(&eng).global, before.global);

    // A camera in an instanced collection is not isolated either.
    py(
        &eng,
        "c = D.objects.new('CamD', D.cameras.new('CamD'))\ncol = D.collections.new('Rig')\nsc.collection.children.link(col)\ncol.objects.link(c)",
    );
    let rig = digest_blend(&std::fs::read(save(&eng)).unwrap(), &["CamD".into()]).unwrap();
    assert!(rig.cameras["CamD"].isolated);
    py(
        &eng,
        "e = D.objects.new('Inst', None)\nsc.collection.objects.link(e)\ne.instance_type = 'COLLECTION'\ne.instance_collection = D.collections['Rig']",
    );
    let inst = digest_blend(&std::fs::read(save(&eng)).unwrap(), &["CamD".into()]).unwrap();
    assert!(!inst.cameras["CamD"].isolated);

    // Physics caches make the scene uncacheable.
    py(&eng, "D.objects['Plane'].modifiers.new('Cloth', 'CLOTH')");
    assert!(digest(&eng).uncacheable.is_some());
}

fn save(eng: &BlenderEngine) -> std::path::PathBuf {
    let dir = ba_protocol::platform::state_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("ba-shot-digest-{}-x.blend", std::process::id()));
    eng.file_save(&path, true, false).expect("save copy");
    path
}
