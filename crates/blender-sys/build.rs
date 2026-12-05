use std::env;
use std::path::PathBuf;

fn main() {
    let lib_dir = env::var("BLENDER_AGENT_LIB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = env::var("HOME").expect("HOME not set");
            PathBuf::from(home).join("opt").join("blender-agent-lib")
        });

    println!("cargo:rerun-if-env-changed=BLENDER_AGENT_LIB_DIR");
    println!(
        "cargo:rerun-if-changed={}",
        lib_dir.join("include/ba_shim.h").display()
    );

    let so_path = lib_dir.join("libblender_agent.so");
    if !so_path.exists() {
        panic!(
            "libblender_agent.so not found at {}. Run tools/build-blender.sh or set BLENDER_AGENT_LIB_DIR.",
            so_path.display()
        );
    }

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!(
        "cargo:rustc-link-search=native={}",
        lib_dir.join("lib").display()
    );
    println!("cargo:rustc-link-lib=dylib=blender_agent");
    // Embed runtime rpath so compiled Rust binaries find libblender_agent.so and Blender's bundled libs cleanly.
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
    println!(
        "cargo:rustc-link-arg=-Wl,-rpath,{}",
        lib_dir.join("lib").display()
    );
}
