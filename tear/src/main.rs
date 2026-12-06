//! tear model-based tests of blender-agent (skeleton; see tear/PROPERTIES.md).

fn main() {
    let tests: Vec<Box<dyn tear_host::ErasedTest>> = Vec::new();
    if let Err(e) = tear_host::serve_tests(tests) {
        eprintln!("ba-tear: {e}");
        std::process::exit(1);
    }
}
