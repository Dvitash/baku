//! tear model-based tests of blender-agent (see tear/PROPERTIES.md).
//!
//! `ba-tear --count` prints how many tests this host serves; tear/run.sh uses it to skip the
//! model-based stage cleanly when none are registered.

// The harness's API is wider than the tests in this binary use yet.
#![allow(dead_code, unused_imports)]
mod frontdoors;
mod harness;
mod model;
mod snapshots;

fn tests() -> Vec<Box<dyn tear_host::ErasedTest>> {
    let mut tests: Vec<Box<dyn tear_host::ErasedTest>> = Vec::new();
    // Each test module adds itself here: tests.extend(<module>::tests());
    tests.extend(frontdoors::tests());
    tests.extend(snapshots::tests());
    tests
}

fn main() {
    let tests = tests();
    if std::env::args().nth(1).as_deref() == Some("--count") {
        println!("{}", tests.len());
        return;
    }
    harness::sanitize_env();
    if let Err(e) = tear_host::serve_tests(tests) {
        eprintln!("ba-tear: {e}");
        std::process::exit(1);
    }
}
