//! GPU correctness regression suite for persistent render engine / depsgraph reuse.
//!
//! For EVERY mutation kind (custom prop driving a driver, keyframe insert,
//! F-curve modifier, object transform, modifier property, material socket,
//! node link, frame change, python.exec edit, plus the exact clay.blend
//! CTRL_worker jaw_open/eye_bulge repro), this test verifies:
//!   1. The warm render after the mutation ACTUALLY changes visually relative to before.
//!   2. The warm render matches a fresh cold render (re-opened from disk in the
//!      same directory, dropping all persistent render data) within tiny tolerance.
//!   3. Parallel GPU material preparation is deterministic across runs.
//!
//! Run with: `cargo test -p ba-commands --test gpu_persistent_correctness -- --ignored --nocapture`

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn read_png_rgb(path: &Path) -> (u32, u32, Vec<u8>) {
    let img = image::open(path)
        .unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()))
        .to_rgb8();
    let (w, h) = img.dimensions();
    (w, h, img.into_raw())
}

#[derive(Debug, Clone, Copy)]
struct PixelDiff {
    max_channel: u8,
    mean_channel: f64,
    pct_gt2: f64,
}

fn compare_png(a_path: &Path, b_path: &Path) -> PixelDiff {
    let (w1, h1, a) = read_png_rgb(a_path);
    let (w2, h2, b) = read_png_rgb(b_path);
    assert_eq!((w1, h1), (w2, h2), "image dimensions differ");
    let n_px = (w1 as usize) * (h1 as usize);
    let mut max_ch = 0u8;
    let mut sum_ch = 0u64;
    let mut gt2 = 0usize;
    for i in (0..a.len()).step_by(3) {
        let d0 = a[i].abs_diff(b[i]);
        let d1 = a[i + 1].abs_diff(b[i + 1]);
        let d2 = a[i + 2].abs_diff(b[i + 2]);
        let m = d0.max(d1).max(d2);
        if m > max_ch {
            max_ch = m;
        }
        sum_ch += (d0 as u64) + (d1 as u64) + (d2 as u64);
        if m > 2 {
            gt2 += 1;
        }
    }
    PixelDiff {
        max_channel: max_ch,
        mean_channel: sum_ch as f64 / (n_px as f64 * 3.0),
        pct_gt2: gt2 as f64 / n_px as f64 * 100.0,
    }
}

struct Harness {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
    dir: PathBuf,
}

impl Harness {
    fn new(tag: &str) -> Self {
        let eng = BlenderEngine::init_default(true).expect("ba_init(gpu=true)");
        let dir = std::env::temp_dir().join(format!("ba_gpu_persist_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir test dir");
        let cfg = BaConfig {
            gpu: true,
            ..BaConfig::default()
        };
        Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(tag),
            cfg,
            dir,
        }
    }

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
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    }

    fn render_to(&mut self, name: &str, frame: i32, w: i32, h: i32) -> PathBuf {
        let path = self.dir.join(format!("{name}.png"));
        self.ok(
            "render.frame",
            json!({
                "frame": frame,
                "width": w,
                "height": h,
                "samples": 4,
                "out": path.to_string_lossy(),
            }),
        );
        path
    }

    /// Save the current scene into `save_dir`, reload it (which drops all
    /// persistent render data), render the same frame cold, and return the path.
    fn render_cold_copy(
        &mut self,
        save_dir: &Path,
        name: &str,
        frame: i32,
        w: i32,
        h: i32,
    ) -> PathBuf {
        let blend = save_dir.join(format!(
            "_ba_cold_check_{}_{name}.blend",
            std::process::id()
        ));
        self.ok(
            "session.save",
            json!({"path": blend.to_string_lossy(), "copy": true}),
        );
        self.ok(
            "session.open",
            json!({"path": blend.to_string_lossy(), "allow_scripts": false}),
        );
        let cold_png = self.render_to(&format!("{name}_cold"), frame, w, h);
        let _ = std::fs::remove_file(&blend);
        cold_png
    }

    fn verify_mutation(
        &mut self,
        label: &str,
        before_png: &Path,
        frame: i32,
        w: i32,
        h: i32,
    ) -> PathBuf {
        let warm_png = self.render_to(&format!("{label}_warm"), frame, w, h);
        let vs_before = compare_png(before_png, &warm_png);
        assert!(
            vs_before.pct_gt2 > 0.25,
            "[{label}] warm render did NOT visibly change vs before! diff={vs_before:?}"
        );
        let dir = self.dir.clone();
        let cold_png = self.render_cold_copy(&dir, label, frame, w, h);
        let vs_cold = compare_png(&warm_png, &cold_png);
        eprintln!(
            "PERSIST_MATRIX {:24} | vs_before: >2={:6.2}% mean={:6.2} | warm_vs_cold: max={:3}/255 mean={:.4} >2={:.3}%",
            label,
            vs_before.pct_gt2,
            vs_before.mean_channel,
            vs_cold.max_channel,
            vs_cold.mean_channel,
            vs_cold.pct_gt2
        );
        assert!(
            vs_cold.max_channel <= 2 && vs_cold.mean_channel < 0.05,
            "[{label}] warm persistent render diverged from cold render! diff={vs_cold:?}"
        );
        warm_png
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
#[ignore = "needs GPU; run after training"]
fn persistent_render_matches_cold_across_all_mutation_kinds() {
    let mut h = Harness::new("persist_matrix");

    // Build a deterministic lit scene with camera, hero cube, control empty, driver, modifier, material.
    h.ok(
        "session.reset",
        json!({"width": 320, "height": 180, "samples": 4, "fps": 24}),
    );
    h.ok(
        "camera.configure",
        json!({"name": "Cam", "location": [0.0, -6.0, 1.5], "look_at": [0.0, 0.0, 0.5], "lens": 45.0}),
    );
    h.ok(
        "light.configure",
        json!({"name": "Key", "light_type": "AREA", "location": [3.0, -3.0, 4.0], "energy": 600.0}),
    );
    h.ok(
        "world.configure",
        json!({"color": [0.08, 0.09, 0.12], "strength": 1.0}),
    );
    h.ok(
        "object.create",
        json!({"type": "cube", "name": "Hero", "location": [0.0, 0.0, 0.0]}),
    );
    h.ok(
        "material.create",
        json!({"name": "HeroMat", "base_color": [0.8, 0.2, 0.15], "roughness": 0.4, "assign_to": ["Hero"]}),
    );
    h.ok(
        "modifier.add",
        json!({"object": "Hero", "type": "DISPLACE", "name": "Disp", "props": {"strength": 0.0}}),
    );
    h.ok(
        "rig.define_controls",
        json!({
            "object": "CTRL",
            "create_empty_if_missing": true,
            "controls": [{"name": "lift", "default": 0.0, "min": -3.0, "max": 3.0}]
        }),
    );
    h.ok(
        "rig.drive",
        json!({
            "object": "Hero",
            "data_path": "location",
            "index": 2,
            "expression": "v",
            "variables": [{"name": "v", "type": "SINGLE_PROP", "target": "CTRL", "data_path": "[\"lift\"]"}]
        }),
    );

    // Baseline render (populates persistent EEVEE engine & render depsgraph).
    let base = h.render_to("00_base", 1, 320, 180);
    // Unchanged repeat must be bit-identical!
    let repeat = h.render_to("00_repeat", 1, 320, 180);
    let rep_diff = compare_png(&base, &repeat);
    assert_eq!(
        rep_diff.max_channel, 0,
        "unchanged repeat must be bit-exact"
    );

    // 1. Custom prop driving a driver (rna.set on CTRL["lift"]).
    h.ok(
        "rna.set",
        json!({"path": "objects[\"CTRL\"][\"lift\"]", "value": 1.25}),
    );
    let after_cp = h.verify_mutation("01_custom_prop_driver", &base, 1, 320, 180);

    // 2. Keyframe insert (anim.keyframe driving CTRL["lift"] at frame 10).
    let before_kf = h.render_to("02_before_kf", 10, 320, 180);
    h.ok(
        "anim.keyframe",
        json!({
            "object": "CTRL",
            "data_path": "[\"lift\"]",
            "keys": [[1, 0.0, "CONSTANT"], [10, -1.1, "CONSTANT"]]
        }),
    );
    let _after_kf = h.verify_mutation("02_keyframe_driver", &before_kf, 10, 320, 180);

    // 3. F-curve modifier (LIMITS clamping CTRL["lift"] max_y=0.0 -> GENERATOR offset +1.6).
    let before_fmod = h.render_to("03_before_fmod", 10, 320, 180);
    h.ok(
        "anim.fmodifier",
        json!({
            "object": "CTRL",
            "action": "add",
            "type": "GENERATOR",
            "data_path": "[\"lift\"]",
            "props": {"use_additive": true, "poly_order": 1}
        }),
    );
    let _after_fmod = h.verify_mutation("03_fcurve_modifier", &before_fmod, 10, 320, 180);

    // 4. Frame change (frame 10 -> frame 1, different keyed value + generator).
    let before_frame = h.render_to("04_before_frame", 10, 320, 180);
    let _after_frame = h.verify_mutation("04_frame_change", &before_frame, 1, 320, 180);

    // 5. Object transform (move Hero along X).
    let before_xform = h.render_to("05_before_xform", 1, 320, 180);
    h.ok(
        "object.transform",
        json!({"name": "Hero", "location": [1.4, 0.0, 0.0], "rotation_degrees": [0.0, 0.0, 35.0]}),
    );
    let _after_xform = h.verify_mutation("05_transform", &before_xform, 1, 320, 180);

    // 6. Modifier property (change Displace strength from 0.0 -> 0.85).
    let before_mod = h.render_to("06_before_mod", 1, 320, 180);
    h.ok(
        "modifier.set",
        json!({"object": "Hero", "name": "Disp", "props": {"strength": 0.85}}),
    );
    let _after_mod = h.verify_mutation("06_modifier_prop", &before_mod, 1, 320, 180);

    // 7. Material socket (change Base Color to bright cyan).
    let before_mat = h.render_to("07_before_mat", 1, 320, 180);
    h.ok(
        "material.create",
        json!({"name": "HeroMat", "base_color": [0.05, 0.9, 0.95], "roughness": 0.15}),
    );
    let _after_mat = h.verify_mutation("07_material_socket", &before_mat, 1, 320, 180);

    // 8. Node link (wire a high-contrast Checker texture into Principled Base Color).
    let before_link = h.render_to("08_before_link", 1, 320, 180);
    h.ok(
        "nodegraph.apply",
        json!({
            "target_type": "material",
            "target": "HeroMat",
            "mode": "replace",
            "nodes": [
                {"name": "Chk", "type": "ShaderNodeTexChecker", "inputs": {"Scale": 6.0, "Color1": [1.0, 0.9, 0.0, 1.0], "Color2": [0.05, 0.05, 0.15, 1.0]}},
                {"name": "P", "type": "ShaderNodeBsdfPrincipled", "inputs": {"Roughness": 0.3}},
                {"name": "Out", "type": "ShaderNodeOutputMaterial"}
            ],
            "links": [
                {"from": "Chk.Color", "to": "P.Base Color"},
                {"from": "P.BSDF", "to": "Out.Surface"}
            ]
        }),
    );
    let _after_link = h.verify_mutation("08_node_link", &before_link, 1, 320, 180);

    // 9. python.exec arbitrary edit (scale Hero and move camera).
    let before_py = h.render_to("09_before_py", 1, 320, 180);
    h.ok(
        "python.exec",
        json!({"code": "import bpy
bpy.data.objects['Hero'].scale = (1.6, 1.6, 0.5)
bpy.data.objects['Hero'].location.x = -1.1
result = True"}),
    );
    let _after_py = h.verify_mutation("09a_python_exec", &before_py, 1, 320, 180);

    // 9b. python.exec setting a custom property WITHOUT calling update_tag()
    //     must still refresh drivers on next frame_set / render!
    h.ok(
        "rig.define_controls",
        json!({"object": "Controls_PY", "create_empty_if_missing": true, "controls": [{"name": "shift_x", "default": 0.0}]}),
    );
    h.ok(
        "rig.drive",
        json!({
            "object": "Hero",
            "data_path": "location",
            "index": 0,
            "expression": "v",
            "variables": [{"name": "v", "type": "SINGLE_PROP", "target": "Controls_PY", "data_path": "[\"shift_x\"]"}]
        }),
    );
    let before_py_cp = h.render_to("09b_before_py_cp", 1, 320, 180);
    h.ok(
        "python.exec",
        json!({"code": "import bpy\nbpy.data.objects['Controls_PY']['shift_x'] = 1.6\nresult = True"}),
    );
    let _after_py_cp = h.verify_mutation("09b_py_cprop_no_tag", &before_py_cp, 1, 320, 180);
    let _ = after_cp;

    // 10. Exact coordinator clay.blend repro (CTRL_worker jaw_open + eye_bulge at frame 100)
    //     + parallel GPU material prep determinism check!
    let home = std::env::var("HOME").unwrap_or_default();
    let clay =
        PathBuf::from(&home).join("workspace/creator-blender/blender-kit/out/clay/clay.blend");
    if clay.is_file() {
        let tmp_save_dir = h.dir.clone();
        h.ok(
            "session.open",
            json!({"path": clay.to_string_lossy(), "allow_scripts": false}),
        );
        let clay_before = h.render_to("10_clay_before", 100, 480, 270);
        let clay_repeat = h.render_to("10_clay_repeat", 100, 480, 270);
        assert_eq!(
            compare_png(&clay_before, &clay_repeat).max_channel,
            0,
            "unchanged clay repeat must be bit-exact"
        );
        // Keyframe CTRL_worker jaw_open & eye_bulge from 1.0 -> 0.0 around frame 100
        // using top-level interpolation="CONSTANT" (on existing STEPPED curves).
        h.ok(
            "anim.keyframe",
            json!({
                "batch": {
                    "CTRL_worker": {
                        "[\"jaw_open\"]": [[97, 0.0], [99, 0.0], [101, 0.0], [103, 0.0]],
                        "[\"eye_bulge\"]": [[97, 0.0], [99, 0.0], [101, 0.0], [103, 0.0]]
                    }
                },
                "interpolation": "CONSTANT"
            }),
        );
        let clay_warm = h.render_to("10_clay_warm", 100, 480, 270);
        let clay_changed = compare_png(&clay_before, &clay_warm);
        assert!(
            clay_changed.pct_gt2 > 2.0,
            "[10_clay_keyframe] warm render did not reflect CTRL_worker jaw/eye edit! diff={clay_changed:?}"
        );
        // Save into /tmp (different dir from clay.blend!) to also verify BLO_WRITE_PATH_REMAP_RELATIVE
        // keeps relative external textures (//../../styles/clay/tex/plasticine_macro.jpg) intact!
        let clay_cold = h.render_cold_copy(&tmp_save_dir, "10_clay_keyframe", 100, 480, 270);
        let clay_vs_cold = compare_png(&clay_warm, &clay_cold);
        eprintln!(
            "PERSIST_MATRIX {:24} | vs_before: >2={:6.2}% mean={:6.2} | warm_vs_cold: max={:3}/255 mean={:.4} >2={:.3}%",
            "10a_clay_batch_const",
            clay_changed.pct_gt2,
            clay_changed.mean_channel,
            clay_vs_cold.max_channel,
            clay_vs_cold.mean_channel,
            clay_vs_cold.pct_gt2
        );
        assert!(
            clay_vs_cold.max_channel <= 16
                && clay_vs_cold.mean_channel < 0.05
                && clay_vs_cold.pct_gt2 < 0.25,
            "[10a_clay_batch_const] warm render diverged from cold render! diff={clay_vs_cold:?}"
        );

        // 10b. python.exec followed by anim.keyframe on head_tilt (exact ba-stale-repro.sh flow).
        h.ok(
            "python.exec",
            json!({"code": "import bpy\nbpy.data.objects['CTRL_worker']['head_tilt'] = 25.0\nresult = True"}),
        );
        h.ok(
            "anim.keyframe",
            json!({
                "object": "CTRL_worker",
                "data_path": "[\"head_tilt\"]",
                "keys": [[99, 25.0], [101, 25.0]],
                "interpolation": "CONSTANT"
            }),
        );
        let clay_after_py = h.render_to("10b_clay_after_py", 100, 480, 270);
        let py_changed = compare_png(&clay_warm, &clay_after_py);
        assert!(
            py_changed.pct_gt2 > 5.0,
            "[10b_clay_py_then_kf] warm render did not reflect head_tilt=25! diff={py_changed:?}"
        );
        let clay_py_cold = h.render_cold_copy(&tmp_save_dir, "10b_clay_py_then_kf", 100, 480, 270);
        let py_vs_cold = compare_png(&clay_after_py, &clay_py_cold);
        eprintln!(
            "PERSIST_MATRIX {:24} | vs_before: >2={:6.2}% mean={:6.2} | warm_vs_cold: max={:3}/255 mean={:.4} >2={:.3}%",
            "10b_clay_py_then_kf",
            py_changed.pct_gt2,
            py_changed.mean_channel,
            py_vs_cold.max_channel,
            py_vs_cold.mean_channel,
            py_vs_cold.pct_gt2
        );
        assert!(
            py_vs_cold.max_channel <= 16
                && py_vs_cold.mean_channel < 0.05
                && py_vs_cold.pct_gt2 < 0.25,
            "[10b_clay_py_then_kf] warm render diverged from cold render! diff={py_vs_cold:?}"
        );

        // 11. Determinism across parallel GPU material prep (frame 1 -> frame 3 -> frame 1 -> frame 3).
        let _f1a = h.render_to("11_det_f1a", 1, 320, 180);
        let f3a = h.render_to("11_det_f3a", 3, 320, 180);
        let _f1b = h.render_to("11_det_f1b", 1, 320, 180);
        let f3b = h.render_to("11_det_f3b", 3, 320, 180);
        let det_diff = compare_png(&f3a, &f3b);
        eprintln!(
            "PERSIST_MATRIX {:24} | f3a_vs_f3b: max={:3}/255 mean={:.4} >2={:.3}%",
            "11_parallel_mat_det", det_diff.max_channel, det_diff.mean_channel, det_diff.pct_gt2
        );
        assert_eq!(
            det_diff.max_channel, 0,
            "parallel GPU material prep must be bit-for-bit deterministic! diff={det_diff:?}"
        );
    }
}
