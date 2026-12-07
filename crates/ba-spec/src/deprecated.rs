//! Deprecated parameter names: one shared table for the daemon, the CLI and MCP.
//!
//! Every concept has one canonical parameter name, and only that name appears in the specs,
//! MCP schemas, examples and docs. An old name still accepted is rewritten to the canonical
//! key before validation and the result carries a warning naming it. The CLI accepts it with
//! the same rewrite for its local validation and sends it on unchanged, so CLI, MCP and
//! direct daemon calls answer identically.

use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug)]
pub struct DeprecatedParam {
    pub command: &'static str,
    pub old: &'static str,
    pub canonical: &'static str,
}

const fn rename(
    command: &'static str,
    old: &'static str,
    canonical: &'static str,
) -> DeprecatedParam {
    DeprecatedParam {
        command,
        old,
        canonical,
    }
}

/// Still accepted because the kit calls them; nothing else is.
pub const DEPRECATED_PARAMS: &[DeprecatedParam] = &[
    rename("render.frame", "preview_mode", "preset"),
    rename("render.contact_sheet", "preview_mode", "preset"),
];

/// Whole commands replaced by another: (old, replacement). Only the replacement is listed
/// (`ba commands`, `ba search`, MCP tools/list, the specs); the old name stays callable as a
/// hidden alias that runs the replacement with the old parameters mapped
/// ([`resolve_command`]), and the result carries a warning naming the replacement. The
/// daemon counts each use by name (session.info).
pub const DEPRECATED_COMMANDS: &[(&str, &str)] = &[
    ("camera.visible", "camera.project"),
    ("render.preview", "render.frame"),
    ("anim.pose_eval", "scene.object_inspect"),
];

/// The command that replaces deprecated command `command` (dotted, or its MCP tool name).
pub fn replacement(command: &str) -> Option<&'static str> {
    deprecated_command(command).map(|(_, new)| new)
}

/// The (old, replacement) entry of deprecated command `name` (dotted, or its MCP tool name).
pub fn deprecated_command(name: &str) -> Option<(&'static str, &'static str)> {
    DEPRECATED_COMMANDS
        .iter()
        .find(|(old, _)| *old == name || old.replace('.', "_") == name)
        .copied()
}

/// What `ba describe` and the MCP describe tool say for a deprecated command name.
pub fn describe_deprecated(name: &str) -> Option<Value> {
    let (old, new) = deprecated_command(name)?;
    Some(json!({
        "command": old,
        "deprecated": true,
        "replacement": new,
        "message": command_warning(old, new),
    }))
}

/// The old command's parameters as its replacement takes them (renamed keys are in
/// [`DEPRECATED_PARAMS`] of the replacement).
fn alias_params(old: &str, params: &mut Map<String, Value>) {
    // render.preview always rendered a preview preset; without one, eevee_fast (the daemon
    // passes config.preview_mode instead, see ba_commands::resolve_deprecated).
    if old == "render.preview"
        && !params.contains_key("preset")
        && !params.contains_key("preview_mode")
    {
        params.insert("preset".into(), json!("eevee_fast"));
    }
    // anim.pose_eval took one (sub)frame and always returned rows.
    if old == "anim.pose_eval" {
        let frame = params.remove("frame");
        params.insert(
            "frames".into(),
            frame.map_or_else(|| json!([]), |f| json!([f])),
        );
        params.entry("objects").or_insert_with(|| json!([]));
    }
}

/// The warning for a call of deprecated command `old`.
pub fn command_warning(old: &str, replacement: &str) -> String {
    format!("'{old}' is deprecated; call '{replacement}' instead.")
}

/// When `command` is a deprecated alias: rewrite `params` for its replacement and return
/// (replacement, warning). Callers dispatch the replacement and attach the warning.
pub fn resolve_command(command: &str, params: &mut Value) -> Option<(&'static str, String)> {
    let (old, new) = DEPRECATED_COMMANDS
        .iter()
        .find(|(old, _)| *old == command)
        .copied()?;
    if params.is_null() {
        *params = json!({});
    }
    if let Some(object) = params.as_object_mut() {
        alias_params(old, object);
    }
    Some((new, command_warning(old, new)))
}

/// The deprecated names of `command`.
pub fn for_command(command: &str) -> impl Iterator<Item = &'static DeprecatedParam> + '_ {
    DEPRECATED_PARAMS
        .iter()
        .filter(move |entry| entry.command == command)
}

/// The deprecated entry `old` of `command`, if any.
pub fn lookup(command: &str, old: &str) -> Option<&'static DeprecatedParam> {
    for_command(command).find(|entry| entry.old == old)
}

impl DeprecatedParam {
    fn warning(&self) -> String {
        format!(
            "'{}' is deprecated; pass '{}' instead.",
            self.old, self.canonical
        )
    }

    fn apply(&self, object: &mut Map<String, Value>) -> Result<Option<String>, String> {
        let Some(value) = object.remove(self.old) else {
            return Ok(None);
        };
        if object.contains_key(self.canonical) {
            return Err(format!(
                "'{}' is a deprecated name for '{}'; pass only '{}'",
                self.old, self.canonical, self.canonical
            ));
        }
        object.insert(self.canonical.to_string(), value);
        Ok(Some(self.warning()))
    }
}

/// Rewrite the deprecated keys of `params` to their canonical names in place and return
/// one warning per rewritten key. Err when an old key and its canonical key are both given.
pub fn canonicalize(command: &str, params: &mut Value) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    let Some(object) = params.as_object_mut() else {
        return Ok(warnings);
    };
    for entry in for_command(command) {
        warnings.extend(entry.apply(object)?);
    }
    Ok(warnings)
}

/// Append `warnings` to the result's `warnings` array (created when missing).
pub fn attach_warnings(result: &mut Value, warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    let Some(object) = result.as_object_mut() else {
        return;
    };
    let list = object.entry("warnings").or_insert_with(|| json!([]));
    if let Some(list) = list.as_array_mut() {
        list.extend(warnings.iter().cloned().map(Value::String));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_and_warns() {
        let mut params = json!({"preview_mode": "eevee_fast"});
        let warnings = canonicalize("render.frame", &mut params).unwrap();
        assert_eq!(params, json!({"preset": "eevee_fast"}));
        assert_eq!(
            warnings,
            vec!["'preview_mode' is deprecated; pass 'preset' instead.".to_string()]
        );
    }

    #[test]
    fn both_names_is_an_error() {
        let mut params = json!({"preview_mode": "eevee_fast", "preset": "workbench"});
        let error = canonicalize("render.frame", &mut params).unwrap_err();
        assert!(error.contains("pass only 'preset'"), "{error}");
    }

    #[test]
    fn canonical_names_pass_untouched() {
        let mut params = json!({"preset": "workbench"});
        assert!(
            canonicalize("render.frame", &mut params)
                .unwrap()
                .is_empty()
        );
        assert_eq!(params, json!({"preset": "workbench"}));
        // Another command's old name is not rewritten here.
        let mut other = json!({"preview_mode": "workbench"});
        assert!(
            canonicalize("render.sequence", &mut other)
                .unwrap()
                .is_empty()
        );
        assert_eq!(other, json!({"preview_mode": "workbench"}));
    }

    #[test]
    fn attach_appends_to_existing_warnings() {
        let mut result = json!({"warnings": ["x"]});
        attach_warnings(&mut result, &["y".to_string()]);
        assert_eq!(result, json!({"warnings": ["x", "y"]}));
        let mut bare = json!({"ok": true});
        attach_warnings(&mut bare, &["y".to_string()]);
        assert_eq!(bare["warnings"], json!(["y"]));
    }
}
