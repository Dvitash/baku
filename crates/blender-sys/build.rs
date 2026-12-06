use std::env;
use std::path::PathBuf;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let lib_dir = env::var("BLENDER_AGENT_LIB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = env::var("HOME")
                .or_else(|_| env::var("USERPROFILE"))
                .expect("set BLENDER_AGENT_LIB_DIR (no HOME/USERPROFILE to derive a default)");
            PathBuf::from(home).join("opt").join("blender-agent-lib")
        });

    println!("cargo:rerun-if-env-changed=BLENDER_AGENT_LIB_DIR");
    println!(
        "cargo:rerun-if-changed={}",
        lib_dir.join("include/ba_shim.h").display()
    );
    // default_lib_path() falls back to the directory this build linked against.
    println!("cargo:rustc-env=BA_LINKED_LIB_DIR={}", lib_dir.display());

    let lib_file = match target_os.as_str() {
        "windows" => "blender_agent.dll",
        "macos" => "libblender_agent.dylib",
        _ => "libblender_agent.so",
    };
    let lib_path = lib_dir.join(lib_file);
    if !lib_path.exists() {
        panic!(
            "{lib_file} not found at {}. Run tools/build-blender.sh or set BLENDER_AGENT_LIB_DIR.",
            lib_path.display()
        );
    }

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!(
        "cargo:rustc-link-search=native={}",
        lib_dir.join("lib").display()
    );
    println!("cargo:rustc-link-lib=dylib=blender_agent");
    // Embed a runtime search path so binaries find the library and Blender's bundled libs.
    // Windows has no rpath: the DLL directory must be on PATH or next to the executable.
    if target_os != "windows" {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
        println!(
            "cargo:rustc-link-arg=-Wl,-rpath,{}",
            lib_dir.join("lib").display()
        );
    }
}
