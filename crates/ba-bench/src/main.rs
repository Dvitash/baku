//! Benchmark harness skeleton for toy + real clay.blend scenes (expanded by RS-18).

use blender_sys::BlenderEngine;
use std::time::Instant;

fn main() {
    let t0 = Instant::now();
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let init_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "{}",
        serde_json::json!({
            "blender_version": eng.version(),
            "init_no_gpu_ms": (init_ms * 100.0).round() / 100.0,
        })
    );
}
