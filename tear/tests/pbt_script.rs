//! P-SCR: script layer confinement, module resolution and safety invariants.
//!
//! - **P-SCR-1**: `script_modules::Roots::confine` accepts every regular file inside any
//!   configured root and refuses every path outside all roots (including symlinks pointing out,
//!   `..` escapes, prefix-colliding sibling dirs and missing files) as well as any path when no
//!   roots are configured.

use ba_commands::handlers::script_modules::Roots;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tear_pbt::prelude::*;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nonce = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ba-tear-pbt-scr-{tag}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seg_gen() -> Gen<&'static str> {
    r#gen::constant_from(vec!["alpha", "mod.v2", "sub_1", "a-b"])
}

#[tear_pbt::test]
fn p_scr_1_import_confine_enforces_roots() {
    let dir = TempDir::new("confine");
    let root = dir.path().join("mods");
    let sibling = dir.path().join("mods-evil");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&sibling).unwrap();

    let outside_file = sibling.join("secret.js");
    fs::write(&outside_file, "export const s = 1;\n").unwrap();

    let escape_link = root.join("link_out.js");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_file, &escape_link).unwrap();

    let roots = Roots::new(&[root.clone()]).unwrap();
    let empty_roots = Roots::default();

    property(r#gen::tuple((seg_gen(), seg_gen())), |_cx, (sub, stem)| {
        let inside_dir = root.join(sub);
        fs::create_dir_all(&inside_dir).unwrap();
        let inside_file = inside_dir.join(format!("{stem}.js"));
        fs::write(&inside_file, "export const ok = true;\n").unwrap();

        let got = roots.confine(&inside_file);
        prop_assert!(got.is_ok(), "P-SCR-1: inside file refused: {got:?}");
        prop_assert_eq!(got.unwrap(), fs::canonicalize(&inside_file).unwrap());

        prop_assert!(
            empty_roots.confine(&inside_file).is_err(),
            "P-SCR-1: empty roots accepted {:?}",
            inside_file
        );

        let sibling_file = sibling.join(format!("{stem}.js"));
        fs::write(&sibling_file, "export const no = 1;\n").unwrap();
        prop_assert!(
            roots.confine(&sibling_file).is_err(),
            "P-SCR-1: prefix-colliding sibling accepted {:?}",
            sibling_file
        );

        let traversal = root
            .join(sub)
            .join("..")
            .join("..")
            .join("mods-evil")
            .join(format!("{stem}.js"));
        prop_assert!(
            roots.confine(&traversal).is_err(),
            "P-SCR-1: '..' escape accepted {:?}",
            traversal
        );

        #[cfg(unix)]
        prop_assert!(
            roots.confine(&escape_link).is_err(),
            "P-SCR-1: escape symlink accepted {:?}",
            escape_link
        );
    })
    .check();
}
