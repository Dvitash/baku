//! The version a build reports comes from BAKU_VERSION when it is set at build time (CI stamps a
//! build without editing Cargo.toml), else from the package (build.rs's build_version).

#[allow(dead_code)]
#[path = "../build.rs"]
mod build_script;

#[test]
fn baku_version_overrides_the_package_version_when_set() {
    let set = |value: &str| build_script::build_version(Some(value.to_string()), "0.4.29");
    assert_eq!(set("0.5.0-ci.42+g1a2b3c4"), "0.5.0-ci.42+g1a2b3c4");
    assert_eq!(set(" 0.5.0 \n"), "0.5.0");
    // Unset or blank: the package's own.
    assert_eq!(set(""), "0.4.29");
    assert_eq!(set("  "), "0.4.29");
    assert_eq!(build_script::build_version(None, "0.4.29"), "0.4.29");
}
