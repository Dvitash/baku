//! tear model-based tests of blender-agent (see tear/PROPERTIES.md): each test opens real
//! ba-daemon processes per trial (tear/src/harness) and checks them against a model after every
//! step. Run with tear/run.sh:
//!   tear/run.sh --test authoring --runs 100 --time 8m
//!   tear/run.sh --test authoring --plant-bug
//!   tear/run.sh --test authoring --replay tpbt1_…

// The harness's API is wider than the tests in this binary use yet.
#![allow(dead_code, unused_imports)]

mod authoring;
mod harness;
mod model;

fn main() {
    harness::sanitize_env();
    let tests = [authoring::tests()].into_iter().flatten().collect();
    if let Err(e) = tear_host::serve_tests(tests) {
        eprintln!("ba-tear: {e}");
        std::process::exit(1);
    }
}
