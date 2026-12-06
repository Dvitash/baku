//! Deprecated parameter names: one shared table for the daemon, the CLI and MCP.
//!
//! Every concept has one canonical parameter name, and only that name appears in the specs,
//! MCP schemas, examples and docs. Old names stay accepted for a while: the daemon rewrites
//! them to the canonical key before validation and the result carries a warning naming it.
//! The CLI accepts them with the same rewrite for its local validation and sends them on
//! unchanged, so CLI, MCP and direct daemon calls answer identically.

use serde_json::{Map, Value, json};

/// How an old value becomes the canonical one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Convert {
    /// Same value under the canonical key.
    Rename,
    /// `true` sets the canonical key to this number; `false` drops the old key.
    IfTrue(i64),
    /// Number multiplied by this factor (unit change).
    Scale(f64),
}

#[derive(Clone, Copy, Debug)]
pub struct DeprecatedParam {
    /// Command name, or "*" for a job-submission key every job-capable command takes.
    pub command: &'static str,
    /// Array parameter whose items carry the old key, or None for a top-level key.
    pub items_of: Option<&'static str>,
    pub old: &'static str,
    pub canonical: &'static str,
    pub convert: Convert,
}

const fn rename(
    command: &'static str,
    old: &'static str,
    canonical: &'static str,
) -> DeprecatedParam {
    DeprecatedParam {
        command,
        items_of: None,
        old,
        canonical,
        convert: Convert::Rename,
    }
}

pub const DEPRECATED_PARAMS: &[DeprecatedParam] = &[
    rename("*", "async", "background"),
    rename("object.delete", "names", "objects"),
    rename("render.sequence", "step", "frame_step"),
    rename("render.preview", "out", "path"),
    rename("render.frame", "out", "path"),
    rename("render.contact_sheet", "out", "path"),
    rename("bake.physics", "step", "frame_step"),
    rename("object.join", "target", "name"),
    rename("object.join", "sources", "objects"),
    rename("material.create", "assign_to", "objects"),
    rename("snapshot.branch", "branch", "name"),
    rename("job.list", "status", "state"),
    rename("pool.prewarm", "preview_mode", "mode"),
    rename("compositor.configure", "use_compositing", "enabled"),
    rename("compositor.configure", "use_nodes", "create"),
    rename(
        "compositor.configure",
        "use_transparent_film",
        "film_transparent",
    ),
    rename("compositor.configure", "compositor_device", "device"),
    rename("compositor.configure", "compositor_precision", "precision"),
    rename("compositor.configure", "group_name", "node_group"),
    rename("compositor.apply", "group_name", "target"),
    rename("geonodes.apply", "group_name", "node_group"),
    DeprecatedParam {
        command: "mesh.bmesh_ops",
        items_of: Some("ops"),
        old: "type",
        canonical: "op",
        convert: Convert::Rename,
    },
    DeprecatedParam {
        command: "job.wait",
        items_of: None,
        old: "timeout_ms",
        canonical: "timeout_s",
        convert: Convert::Scale(0.001),
    },
    DeprecatedParam {
        command: "anim.keyframe",
        items_of: None,
        old: "stepped_on_2s",
        canonical: "frame_step",
        convert: Convert::IfTrue(2),
    },
];

/// The deprecated names of `command`.
pub fn for_command(command: &str) -> impl Iterator<Item = &'static DeprecatedParam> + '_ {
    DEPRECATED_PARAMS.iter().filter(move |entry| {
        entry.command == command
            || (entry.command == "*" && crate::job_options::accepts_job_options(command))
    })
}

/// The top-level deprecated entry `old` of `command`, if any.
pub fn lookup(command: &str, old: &str) -> Option<&'static DeprecatedParam> {
    for_command(command).find(|entry| entry.items_of.is_none() && entry.old == old)
}

/// The schema the old key's value takes when it differs from the canonical key's.
pub fn old_value_schema(entry: &DeprecatedParam) -> Option<&'static Value> {
    static BOOLEAN: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    static NUMBER: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    match entry.convert {
        Convert::Rename => None,
        Convert::IfTrue(_) => Some(BOOLEAN.get_or_init(|| json!({"type": "boolean"}))),
        Convert::Scale(_) => Some(NUMBER.get_or_init(|| json!({"type": "number"}))),
    }
}

impl DeprecatedParam {
    fn warning(&self) -> String {
        let old = match self.items_of {
            Some(list) => format!("{list}[].{}", self.old),
            None => self.old.to_string(),
        };
        let note = match self.convert {
            Convert::Rename => String::new(),
            Convert::IfTrue(value) => {
                format!(" ({}: true = {}: {value})", self.old, self.canonical)
            }
            Convert::Scale(factor) => format!(" ({} = {} x {factor})", self.canonical, self.old),
        };
        format!(
            "'{old}' is deprecated; pass '{}' instead{note}.",
            self.canonical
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
        let converted = match self.convert {
            Convert::Rename => Some(value),
            Convert::IfTrue(number) => match value {
                Value::Bool(true) => Some(json!(number)),
                Value::Bool(false) => None,
                other => Some(other),
            },
            Convert::Scale(factor) => match value.as_f64() {
                Some(number) => Some(json!(number * factor)),
                None => Some(value),
            },
        };
        if let Some(converted) = converted {
            object.insert(self.canonical.to_string(), converted);
        }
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
        let Some(list) = entry.items_of else {
            warnings.extend(entry.apply(object)?);
            continue;
        };
        let items = object.get_mut(list).and_then(Value::as_array_mut);
        let mut warning = None;
        for item in items.into_iter().flatten() {
            if let Some(item) = item.as_object_mut() {
                warning = entry.apply(item)?.or(warning);
            }
        }
        warnings.extend(warning);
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
        let mut params = json!({"names": ["A", "B"]});
        let warnings = canonicalize("object.delete", &mut params).unwrap();
        assert_eq!(params, json!({"objects": ["A", "B"]}));
        assert_eq!(
            warnings,
            vec!["'names' is deprecated; pass 'objects' instead.".to_string()]
        );
    }

    #[test]
    fn both_names_is_an_error() {
        let mut params = json!({"names": ["A"], "objects": ["B"]});
        let error = canonicalize("object.delete", &mut params).unwrap_err();
        assert!(error.contains("pass only 'objects'"), "{error}");
    }

    #[test]
    fn canonical_names_pass_untouched() {
        let mut params = json!({"objects": ["A"]});
        assert!(
            canonicalize("object.delete", &mut params)
                .unwrap()
                .is_empty()
        );
        assert_eq!(params, json!({"objects": ["A"]}));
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
