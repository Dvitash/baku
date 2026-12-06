//! tear model-based tests of blender-agent (see tear/PROPERTIES.md).
//!
//! `ba-tear --count` prints how many tests this host serves; tear/run.sh uses it to skip the
//! model-based stage cleanly when none are registered.

fn tests() -> Vec<Box<dyn tear_host::ErasedTest>> {
    Vec::new()
}

fn main() {
    let tests = tests();
    if std::env::args().nth(1).as_deref() == Some("--count") {
        println!("{}", tests.len());
        return;
    }
    if let Err(e) = tear_host::serve_tests(tests) {
        eprintln!("ba-tear: {e}");
        std::process::exit(1);
    }
}
