//! Regression guard: no command handler outside `handlers/python.rs` and
//! `handlers/addon.rs` may invoke embedded Python (`python_exec` or `ba_python_exec`).

use std::fs;
use std::path::Path;

#[test]
fn non_python_handlers_never_call_python_exec() {
    let handlers_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers");
    assert!(
        handlers_dir.is_dir(),
        "expected handlers dir at {}",
        handlers_dir.display()
    );

    let mut offenders = Vec::new();
    let mut checked = 0usize;

    for entry in fs::read_dir(&handlers_dir).expect("read_dir handlers") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(fname, "python.rs" | "addon.rs") {
            continue;
        }
        checked += 1;
        let src = fs::read_to_string(&path).expect("read handler file");
        for (idx, line) in src.lines().enumerate() {
            if line.contains("python_exec") || line.contains("ba_python_exec") {
                offenders.push(format!("{}:{}: {}", fname, idx + 1, line.trim()));
            }
        }
    }

    assert!(
        checked >= 20,
        "expected to audit at least 20 handler files, checked {checked}"
    );
    assert!(
        offenders.is_empty(),
        "Non-python command handlers must use pure C++ C ABI primitives, never python_exec / ba_python_exec:
{}",
        offenders.join("
")
    );
}
