//! tear model-based tests of blender-agent (see tear/PROPERTIES.md).

// The harness's API is wider than the tests in this binary use yet.
#![allow(dead_code, unused_imports)]
mod harness;
mod model;

fn main() {
    harness::sanitize_env();
    let tests: Vec<Box<dyn tear_host::ErasedTest>> = Vec::new();
    if let Err(e) = tear_host::serve_tests(tests) {
        eprintln!("ba-tear: {e}");
        std::process::exit(1);
    }
}
