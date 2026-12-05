//! End-to-end in-process Rust proof binary linking libblender_agent.so directly.
//!
//! Opens the real clay.blend (122 objects, 58 materials, 78 drivers, haze),
//! mutates CTRL_worker["jaw_open"], evaluates depsgraph, renders:
//! - 1080p EEVEE frame (Vulkan, RTX 5090)
//! - 320x180 fast previews (EEVEE simplify=0 & Workbench simplify=0)
//! - 16-frame EEVEE animation range via ONE RE_RenderAnim call
//! - Cycles OptiX & CUDA frames on RTX 5090
//! - Embedded Python capability check (ba_python_exec)

use blender_sys::BlenderEngine;
use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

unsafe extern "C" fn on_progress(
    _frame: i32,
    _frames_done: i32,
    _total_frames: i32,
    _progress: f32,
    user_data: *mut libc::c_void,
) {
    let counter = unsafe { &*(user_data as *const AtomicUsize) };
    counter.fetch_add(1, Ordering::Relaxed);
}

fn check_png_stats(path: &std::path::Path) -> (u32, u32, f32, bool) {
    let img = image::open(path)
        .expect("failed to decode rendered PNG")
        .to_rgb8();
    let (w, h) = img.dimensions();
    let mut sum = 0.0f64;
    let mut max_l = 0.0f32;
    for px in img.pixels() {
        let l = (0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32) / 255.0;
        sum += l as f64;
        if l > max_l {
            max_l = l;
        }
    }
    let mean = (sum / (w as f64 * h as f64)) as f32;
    (w, h, (mean * 10000.0).round() / 10000.0, max_l < 0.005)
}

fn main() {
    let home = env::var("HOME").expect("HOME not set");
    let lib_dir = env::var("BLENDER_AGENT_LIB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(&home).join("opt").join("blender-agent-lib"));
    let clay_path = env::var("CLAY_BLEND")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(&home).join("workspace/creator-blender/blender-kit/out/clay/clay.blend")
        });
    let out_dir = env::var("PROOF_OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(&home).join("workspace/blender-agent/proof_out"));
    std::fs::create_dir_all(&out_dir).expect("mkdir proof_out");

    // 1. In-process init
    let t_init = Instant::now();
    let eng =
        BlenderEngine::init(lib_dir.join("libblender_agent.so"), true).expect("ba_init failed");
    let init_ms = t_init.elapsed().as_secs_f64() * 1000.0;

    let gpu_info: serde_json::Value = serde_json::from_str(&eng.gpu_info_json().unwrap()).unwrap();

    // 2. Open real clay.blend
    let t_open = Instant::now();
    let obj_count = eng
        .file_open(&clay_path, false)
        .expect("file_open clay.blend failed");
    let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;

    // 3. Measure CTRL_worker["jaw_open"] property set latency (median of 100)
    let jaw_before = eng
        .custom_prop_get_f64("CTRL_worker", "jaw_open")
        .expect("get jaw_open");
    let mut set_us = Vec::with_capacity(100);
    for i in 0..100 {
        let v = (i as f64) / 100.0;
        let t0 = Instant::now();
        eng.custom_prop_set_f64("CTRL_worker", "jaw_open", v)
            .expect("set jaw_open");
        set_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    set_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let prop_set_median_us = set_us[50];

    eng.custom_prop_set_f64("CTRL_worker", "jaw_open", 0.92)
        .unwrap();
    let t_dg = Instant::now();
    eng.depsgraph_update().unwrap();
    let dg_update_ms = t_dg.elapsed().as_secs_f64() * 1000.0;
    let jaw_after = eng.custom_prop_get_f64("CTRL_worker", "jaw_open").unwrap();

    // 4. Compact scene inspect latency
    let t_insp = Instant::now();
    let insp_str = eng.scene_inspect_json().unwrap();
    let inspect_ms = t_insp.elapsed().as_secs_f64() * 1000.0;
    let inspect_bytes = insp_str.len();

    // 5. Render 1080p EEVEE frame (Vulkan) — 1st compile + 2nd warm
    let f1080_1 = out_dir.join("clay_1080p_1st.png");
    let r1080_1 = eng
        .render_frame(
            f1080_1.to_str().unwrap(),
            Some("BLENDER_EEVEE"),
            Some(15),
            1920,
            1080,
            12,
            -1,
        )
        .expect("render 1080p 1st failed");
    let (w1, h1, luma1, blank1) = check_png_stats(&f1080_1);

    let f1080_2 = out_dir.join("clay_1080p_warm.png");
    let r1080_2 = eng
        .render_frame(
            f1080_2.to_str().unwrap(),
            Some("BLENDER_EEVEE"),
            Some(17),
            1920,
            1080,
            12,
            -1,
        )
        .expect("render 1080p warm failed");

    // 6. Fast 320x180 previews: EEVEE full vs EEVEE simplify=0 vs Workbench simplify=0
    let p_full = eng
        .render_frame(
            out_dir.join("prev_eevee_full.png").to_str().unwrap(),
            Some("BLENDER_EEVEE"),
            Some(15),
            320,
            180,
            4,
            -1,
        )
        .unwrap();
    let p_simp0 = eng
        .render_frame(
            out_dir.join("prev_eevee_simp0.png").to_str().unwrap(),
            Some("BLENDER_EEVEE"),
            Some(15),
            320,
            180,
            4,
            0,
        )
        .unwrap();
    let p_wb1 = eng
        .render_frame(
            out_dir.join("prev_wb_1.png").to_str().unwrap(),
            Some("BLENDER_WORKBENCH"),
            Some(15),
            320,
            180,
            4,
            0,
        )
        .unwrap();
    let p_wb2 = eng
        .render_frame(
            out_dir.join("prev_wb_2.png").to_str().unwrap(),
            Some("BLENDER_WORKBENCH"),
            Some(17),
            320,
            180,
            4,
            0,
        )
        .unwrap();

    // 7. 16-frame animation range via ONE RE_RenderAnim call (frames 1..31 step 2 = 16 frames, 320x180 4spp)
    let anim_dir = out_dir.join("anim16");
    std::fs::create_dir_all(&anim_dir).unwrap();
    let progress_ticks = AtomicUsize::new(0);
    let anim16_full = unsafe {
        eng.render_anim(
            anim_dir.join("f_####").to_str().unwrap(),
            Some("BLENDER_EEVEE"),
            1,
            31,
            2,
            320,
            180,
            4,
            -1,
            Some(on_progress),
            (&progress_ticks as *const AtomicUsize) as *mut libc::c_void,
        )
    }
    .expect("render_anim 16 frames failed");

    // 8. 16-frame animation at 1080p 12spp (matching clay.blend production settings!)
    let anim1080_dir = out_dir.join("anim16_1080p");
    std::fs::create_dir_all(&anim1080_dir).unwrap();
    let anim16_1080 = unsafe {
        eng.render_anim(
            anim1080_dir.join("f_####").to_str().unwrap(),
            Some("BLENDER_EEVEE"),
            1,
            31,
            2,
            1920,
            1080,
            12,
            -1,
            None,
            std::ptr::null_mut(),
        )
    }
    .expect("render_anim 16 frames 1080p failed");

    // 9. Prove Cycles OptiX & CUDA in-process on RTX 5090 (tiny 320x180 8spp)
    let optix_dev = eng
        .cycles_set_device("OPTIX")
        .unwrap_or_else(|e| format!(r#"{{"err":"{}"}}"#, e));
    let f_optix = out_dir.join("clay_cycles_optix.png");
    let r_optix = eng.render_frame(
        f_optix.to_str().unwrap(),
        Some("CYCLES"),
        Some(15),
        320,
        180,
        8,
        -1,
    );

    let cuda_dev = eng
        .cycles_set_device("CUDA")
        .unwrap_or_else(|e| format!(r#"{{"err":"{}"}}"#, e));
    let f_cuda = out_dir.join("clay_cycles_cuda.png");
    let r_cuda = eng.render_frame(
        f_cuda.to_str().unwrap(),
        Some("CYCLES"),
        Some(15),
        320,
        180,
        8,
        -1,
    );

    // 10. Prove embedded Python agent capability (ba_python_exec)
    let py_res = eng.python_exec("import bpy; print('hello from embedded python'); result = {'objects': len(bpy.data.objects)}").unwrap();

    let report = serde_json::json!({
        "blender_version": eng.version(),
        "gpu": gpu_info,
        "init_ms": (init_ms * 100.0).round() / 100.0,
        "open_clay_ms": (open_ms * 100.0).round() / 100.0,
        "clay_objects": obj_count,
        "jaw_open_before": jaw_before,
        "jaw_open_after": jaw_after,
        "prop_set_median_us": (prop_set_median_us * 100.0).round() / 100.0,
        "depsgraph_update_ms": (dg_update_ms * 100.0).round() / 100.0,
        "scene_inspect_ms": (inspect_ms * 100.0).round() / 100.0,
        "scene_inspect_bytes": inspect_bytes,
        "eevee_1080p_1st_ms": (r1080_1.render_ms * 100.0).round() / 100.0,
        "eevee_1080p_1st_stats": {"w": w1, "h": h1, "mean_luma": luma1, "is_blank": blank1, "bytes": r1080_1.bytes},
        "eevee_1080p_warm_ms": (r1080_2.render_ms * 100.0).round() / 100.0,
        "preview_320_eevee_full_ms": (p_full.render_ms * 100.0).round() / 100.0,
        "preview_320_eevee_simp0_ms": (p_simp0.render_ms * 100.0).round() / 100.0,
        "preview_320_workbench_1st_ms": (p_wb1.render_ms * 100.0).round() / 100.0,
        "preview_320_workbench_warm_ms": (p_wb2.render_ms * 100.0).round() / 100.0,
        "anim16_320p": {
            "frames": anim16_full.frames_rendered,
            "total_ms": (anim16_full.total_ms * 100.0).round() / 100.0,
            "per_frame_ms": ((anim16_full.total_ms / anim16_full.frames_rendered as f64) * 100.0).round() / 100.0,
            "progress_ticks": progress_ticks.load(Ordering::Relaxed),
        },
        "anim16_1080p": {
            "frames": anim16_1080.frames_rendered,
            "total_ms": (anim16_1080.total_ms * 100.0).round() / 100.0,
            "per_frame_ms": ((anim16_1080.total_ms / anim16_1080.frames_rendered as f64) * 100.0).round() / 100.0,
        },
        "cycles_optix": {
            "devices": serde_json::from_str::<serde_json::Value>(&optix_dev).unwrap_or(serde_json::Value::String(optix_dev)),
            "render": match r_optix {
                Ok(r) => {
                    let (w, h, luma, blank) = check_png_stats(&f_optix);
                    serde_json::json!({"ok": true, "ms": (r.render_ms * 100.0).round() / 100.0, "w": w, "h": h, "mean_luma": luma, "is_blank": blank})
                }
                Err(e) => serde_json::json!({"ok": false, "err": e.to_string()}),
            }
        },
        "cycles_cuda": {
            "devices": serde_json::from_str::<serde_json::Value>(&cuda_dev).unwrap_or(serde_json::Value::String(cuda_dev)),
            "render": match r_cuda {
                Ok(r) => {
                    let (w, h, luma, blank) = check_png_stats(&f_cuda);
                    serde_json::json!({"ok": true, "ms": (r.render_ms * 100.0).round() / 100.0, "w": w, "h": h, "mean_luma": luma, "is_blank": blank})
                }
                Err(e) => serde_json::json!({"ok": false, "err": e.to_string()}),
            }
        },
        "python_exec": serde_json::from_str::<serde_json::Value>(&py_res).unwrap_or(serde_json::Value::String(py_res)),
    });

    println!("PROOF_JSON_START");
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    println!("PROOF_JSON_END");
}
