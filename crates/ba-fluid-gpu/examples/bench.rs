use ba_fluid_gpu::bench_scene::{run_gas_benchmark, run_liquid_benchmark};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("both");
    let res: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(128);
    let frames: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(100);
    let max_particles: u32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(300_000);

    if mode == "liquid" || mode == "both" {
        let rep = run_liquid_benchmark([res, res, res], frames, max_particles, true)
            .expect("liquid benchmark failed");
        println!("LIQUID_BENCH: {}", serde_json::to_string(&rep).unwrap());
    }
    if mode == "gas" || mode == "both" {
        let rep = run_gas_benchmark([res, res, res], frames).expect("gas benchmark failed");
        println!("GAS_BENCH: {}", serde_json::to_string(&rep).unwrap());
    }
}
