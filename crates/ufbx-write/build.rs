fn main() {
    println!("cargo:rerun-if-changed=vendor/ufbx_write.c");
    println!("cargo:rerun-if-changed=vendor/ufbx_write.h");
    println!("cargo:rerun-if-changed=src/shim.c");

    // The vendored implementation is third-party C: its warnings are suppressed so a newer
    // compiler cannot turn its diagnostics into our build failures. Our own shim keeps them.
    let mut vendor = cc::Build::new();
    vendor
        .file("vendor/ufbx_write.c")
        .include("vendor")
        .opt_level(2)
        .warnings(false);
    if !cfg!(target_env = "msvc") {
        vendor.flag("-std=c99");
    }
    vendor.compile("ufbx_write_vendor");

    let mut shim = cc::Build::new();
    shim.file("src/shim.c").include("vendor").opt_level(2);
    if !cfg!(target_env = "msvc") {
        shim.flag("-std=c99");
    }
    shim.compile("ufbx_write_shim");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        println!("cargo:rustc-link-lib=m");
    }
}
