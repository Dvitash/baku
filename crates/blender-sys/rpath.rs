// The runtime search path for libbaku. Shared by the build scripts of
// blender-sys and of every package that links it into an executable (binaries, tests, examples):
// Cargo applies a build script's link arguments only to its own package, so blender-sys cannot set
// the search path for its dependents.
//
// An install is one prefix: <prefix>/bin holds ba and ba-daemon, <prefix>/lib the library tree
// (libbaku with Blender's lib/ and its data dir beside it). Every executable finds the
// library relative to itself, in ../lib, and the library finds its own lib/ the same way (its
// RUNPATH is $ORIGIN:$ORIGIN/lib), so a prefix works wherever it is copied. No absolute path is
// recorded in a binary.

/// Embeds the runtime search path ../lib relative to the executable: $ORIGIN/../lib on Linux,
/// @loader_path/../lib on macOS (the dylib's install name is @rpath-relative). Windows has no
/// rpath: the loader looks in the executable's own directory and on PATH.
fn embed_lib_rpath() {
    let origin = match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => return,
        Ok("macos") => "@loader_path",
        _ => "$ORIGIN",
    };
    println!("cargo:rustc-link-arg=-Wl,-rpath,{origin}/../lib");
}
