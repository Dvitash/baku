//! Every command the guide names exists: a dotted name whose first part is a command group
//! (render.frame, ba.render.frame) must be a registered command, and every config key it names
//! (after "config ") must be one config.get returns.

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
        if groups.contains(&group) && registry.get(name).is_none() {
            missing.push(name.to_string());
        }
    }
    assert!(
        missing.is_empty(),
        "the guide names unknown commands: {missing:?}"
    );
}

/// The guide's generated parts come from the registry and ba-protocol, not from the page:
/// every placeholder is filled, and the exit statuses and key-command signatures are the ones
/// the code defines.
#[test]
fn the_guide_generates_its_signatures_exit_codes_and_groups() {
    let registry = SpecRegistry::load_all();
    let text = guide();
    for placeholder in [
        "{signatures}",
        "{commands}",
        "{config_keys}",
        "{exit_codes}",
    ] {
        assert!(
            !text.contains(placeholder),
            "{placeholder} was left unfilled"
        );
    }
    for (code, meaning) in ba_protocol::error::EXIT_CODES {
        assert!(
            text.contains(&format!("{code} {meaning}")),
            "the guide does not print exit status {code}"
        );
    }
    for name in ba_spec::guide::KEY_COMMANDS {
        let spec = registry.get(name).expect(name);
        assert!(
            text.contains(&ba_spec::describe::signature(
                spec,
                ba_spec::guide::SIGNATURE_BYTES
            )),
            "the guide does not print {name}'s generated signature"
        );
    }
    let groups = ba_spec::guide::commands(&registry);
    assert!(text.contains(groups.trim_end()), "command groups missing");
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
