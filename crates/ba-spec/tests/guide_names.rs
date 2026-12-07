//! Every command the guide names exists: a dotted name whose first part is a command group
//! (render.frame, ba.render.frame) must be a registered command and not a deprecated one, and
//! every config key it names (after "config ") must be one config.get returns.

use ba_spec::SpecRegistry;
use ba_spec::guide::{config_keys, guide};

#[test]
fn every_command_the_guide_names_exists() {
    let registry = SpecRegistry::load_all();
    let groups: Vec<&str> = registry
        .all()
        .iter()
        .filter_map(|spec| spec.name.split('.').next())
        .collect();
    let text = guide();
    let mut missing = Vec::new();
    let words = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'));
    for word in words {
        let word = word.trim_matches('.');
        let name = word.strip_prefix("ba.").unwrap_or(word);
        let Some((group, _)) = name.split_once('.') else {
            continue;
        };
        let deprecated = ba_spec::deprecated::deprecated_command(name).is_some();
        if (groups.contains(&group) || deprecated) && (registry.get(name).is_none() || deprecated) {
            missing.push(name.to_string());
        }
    }
    assert!(
        missing.is_empty(),
        "the guide names unknown commands: {missing:?}"
    );
}

#[test]
fn every_config_key_the_guide_names_exists() {
    let keys = config_keys(&SpecRegistry::load_all());
    let text = guide();
    for (at, _) in text.match_indices("config ") {
        let key: String = text[at + "config ".len()..]
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || *c == '_')
            .collect();
        if key.contains('_') {
            assert!(keys.contains(&key), "unknown config key {key}");
        }
    }
}
