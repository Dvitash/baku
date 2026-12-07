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
    /// Number multiplied by this factor and rounded to an integer (unit change).
    Scale(f64),
    /// The old key never had an effect: it is dropped and the warning points at the
    /// canonical key that does what callers wanted.
    Ignored,
}

#[derive(Clone, Copy, Debug)]
pub struct DeprecatedParam {
    /// Command name, or "*" for a job-submission key every job-capable command takes.
    pub command: &'static str,
    /// Array parameter whose items carry the old key, or None for a top-level key.
    pub items_of: Option<&'static str>,
    /// Object parameter that carries the old key while the canonical key is top-level
    /// (the object is dropped once empty), or None.
    pub in_object: Option<&'static str>,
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
        in_object: None,
        old,
        canonical,
        convert: Convert::Rename,
    }
}

/// An old key inside the `job` object of the job options (`job: {name}` is now `job_name`).
const fn job_object(old: &'static str, canonical: &'static str) -> DeprecatedParam {
    DeprecatedParam {
        command: "*",
        items_of: None,
        in_object: Some("job"),
        old,
        canonical,
        convert: Convert::Rename,
    }
}

const fn convert(
    command: &'static str,
    old: &'static str,
    canonical: &'static str,
    convert: Convert,
) -> DeprecatedParam {
    DeprecatedParam {
        command,
        items_of: None,
        in_object: None,
        old,
        canonical,
        convert,
    }
}

pub const DEPRECATED_PARAMS: &[DeprecatedParam] = &[
    rename("*", "async", "background"),
    job_object("background", "background"),
    // Jobs run in submission order; priority no longer exists.
    DeprecatedParam {
        command: "*",
        items_of: None,
        in_object: Some("job"),
        old: "priority",
        canonical: "background",
        convert: Convert::Ignored,
    },
    convert("*", "priority", "background", Convert::Ignored),
    job_object("name", "job_name"),
    rename("object.delete", "names", "objects"),
    rename("render.sequence", "step", "frame_step"),
    rename("render.frame", "out", "path"),
    rename("render.frame", "preview_mode", "preset"),
    rename("render.contact_sheet", "out", "path"),
    rename("render.contact_sheet", "preview_mode", "preset"),
    rename("bake.physics", "step", "frame_step"),
    rename("object.join", "target", "name"),
    rename("object.join", "sources", "objects"),
    rename("material.create", "assign_to", "objects"),
    rename("snapshot.branch", "branch", "name"),
    rename("job.list", "status", "state"),
    convert(
        "scene.object_inspect",
        "keep_frame",
        "frame",
        Convert::Ignored,
    ),
    rename("pool.prewarm", "preview_mode", "mode"),
    convert("pool.prewarm", "timeout_s", "background", Convert::Ignored),
    rename("pool.scale", "pool_size", "size"),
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
        in_object: None,
        old: "type",
        canonical: "op",
        convert: Convert::Rename,
    },
    convert(
        "job.wait",
        "timeout_s",
        "timeout_ms",
        Convert::Scale(1000.0),
    ),
    convert(
        "anim.keyframe",
        "stepped_on_2s",
        "frame_step",
        Convert::IfTrue(2),
    ),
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

/// A result key that was renamed so each concept has one name. Results carry only the
/// canonical key (nothing rewrites them); the table exists so specs and docs can be checked
/// for the old name.
#[derive(Clone, Copy, Debug)]
pub struct RenamedResultKey {
    /// Commands whose results used the old key ("*" for every command).
    pub commands: &'static [&'static str],
    /// The old key, dotted below the result root for nested rows (e.g. "chunks[].ms").
    pub old: &'static str,
    pub canonical: &'static str,
}

const RENDER_IMAGES: &[&str] = &["render.frame", "render.contact_sheet"];
const JOB_RECORDS: &[&str] = &["job.status", "job.wait"];
const PYTHON: &[&str] = &["python.exec", "python.run_file"];

const fn renamed(
    commands: &'static [&'static str],
    old: &'static str,
    canonical: &'static str,
) -> RenamedResultKey {
    RenamedResultKey {
        commands,
        old,
        canonical,
    }
}

pub const RENAMED_RESULT_KEYS: &[RenamedResultKey] = &[
    // Wall time of a whole call (or row) is elapsed_ms; named phases keep <phase>_ms.
    renamed(RENDER_IMAGES, "total_ms", "elapsed_ms"),
    renamed(&["render.sequence"], "total_ms", "elapsed_ms"),
    renamed(&["render.sequence"], "chunks[].ms", "chunks[].elapsed_ms"),
    renamed(&["bake.physics"], "total_ms", "elapsed_ms"),
    renamed(&["bake.physics"], "baked[].ms", "baked[].elapsed_ms"),
    renamed(&["pool.prewarm"], "total_ms", "elapsed_ms"),
    renamed(
        &["pool.prewarm"],
        "workers[].total_ms",
        "workers[].elapsed_ms",
    ),
    renamed(&["snapshot.save"], "ms", "elapsed_ms"),
    renamed(&["snapshot.restore"], "restore_ms", "elapsed_ms"),
    renamed(&["ops.call"], "ms", "elapsed_ms"),
    renamed(PYTHON, "exec_ms", "elapsed_ms"),
    renamed(PYTHON, "health.ms", "health.elapsed_ms"),
    renamed(JOB_RECORDS, "duration_ms", "elapsed_ms"),
    renamed(&["job.list"], "jobs[].duration_ms", "jobs[].elapsed_ms"),
    renamed(&["pool.status", "pool.scale"], "pool_size", "size"),
    // Earlier renames (one name per concept).
    renamed(RENDER_IMAGES, "thumbnail_base64", "inline_thumbnail"),
    renamed(&["render.contact_sheet"], "preview_mode", "preset"),
    renamed(&["render.sequence"], "frame_files", "frames"),
    renamed(&["render.sequence"], "frame_stats", "frames"),
    renamed(&["asset.import"], "imported_objects", "objects"),
    renamed(&["asset.import"], "imported_count", "objects"),
    renamed(&["asset.export"], "exported_objects", "objects"),
    renamed(&["asset.export"], "objects_exported", "objects"),
    renamed(
        &["anim.keyframe", "bake.physics"],
        "frame_range",
        "frame_start",
    ),
    renamed(&["material.create"], "assigned_to", "objects"),
    renamed(&["compositor.configure"], "use_compositing", "enabled"),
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
    for_command(command)
        .find(|entry| entry.items_of.is_none() && entry.in_object.is_none() && entry.old == old)
}

/// The deprecated entry for key `old` inside object parameter `object` of `command`.
pub fn lookup_in_object(
    command: &str,
    object: &str,
    old: &str,
) -> Option<&'static DeprecatedParam> {
    for_command(command).find(|entry| entry.in_object == Some(object) && entry.old == old)
}

/// The schema the old key's value takes when it differs from the canonical key's.
pub fn old_value_schema(entry: &DeprecatedParam) -> Option<&'static Value> {
    static BOOLEAN: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    static NUMBER: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    static ANY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    match entry.convert {
        Convert::Rename => None,
        // Dropped whatever it holds.
        Convert::Ignored => Some(ANY.get_or_init(|| json!({}))),
        Convert::IfTrue(_) => Some(BOOLEAN.get_or_init(|| json!({"type": "boolean"}))),
        Convert::Scale(_) => Some(NUMBER.get_or_init(|| json!({"type": "number"}))),
    }
}

impl DeprecatedParam {
    fn warning(&self) -> String {
        let old = match (self.items_of, self.in_object) {
            (Some(list), _) => format!("{list}[].{}", self.old),
            (None, Some(object)) => format!("{object}.{}", self.old),
            (None, None) => self.old.to_string(),
        };
        if self.convert == Convert::Ignored {
            return format!(
                "'{old}' is deprecated and was ignored; pass '{}' instead.",
                self.canonical
            );
        }
        let note = match self.convert {
            Convert::Rename | Convert::Ignored => String::new(),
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
        self.insert(object, value)
    }

    /// Move the old key out of the `in_object` object to the top-level canonical key.
    fn apply_in_object(
        &self,
        container: &str,
        object: &mut Map<String, Value>,
    ) -> Result<Option<String>, String> {
        let Some(Value::Object(inner)) = object.get_mut(container) else {
            return Ok(None);
        };
        let Some(value) = inner.remove(self.old) else {
            return Ok(None);
        };
        if inner.is_empty() {
            object.remove(container);
        }
        self.insert(object, value)
    }

    fn insert(
        &self,
        object: &mut Map<String, Value>,
        value: Value,
    ) -> Result<Option<String>, String> {
        if self.convert != Convert::Ignored && object.contains_key(self.canonical) {
            let old = match self.in_object {
                Some(container) => format!("{container}.{}", self.old),
                None => self.old.to_string(),
            };
            return Err(format!(
                "'{old}' is a deprecated name for '{}'; pass only '{}'",
                self.canonical, self.canonical
            ));
        }
        let converted = match self.convert {
            Convert::Rename => Some(value),
            Convert::Ignored => None,
            Convert::IfTrue(number) => match value {
                Value::Bool(true) => Some(json!(number)),
                Value::Bool(false) => None,
                other => Some(other),
            },
            Convert::Scale(factor) => match value.as_f64() {
                Some(number) => Some(json!((number * factor).round() as i64)),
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
        if let Some(container) = entry.in_object {
            warnings.extend(entry.apply_in_object(container, object)?);
            continue;
        }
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
    fn job_object_moves_to_top_level_keys() {
        let mut params = json!({"x": 1, "job": {"name": "shot03", "priority": 10}});
        let warnings = canonicalize("render.frame", &mut params).unwrap();
        assert_eq!(params, json!({"x": 1, "job_name": "shot03"}));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        // priority is accepted and dropped (jobs run in submission order), with a warning.
        let mut params = json!({"background": true, "priority": "high"});
        let warnings = canonicalize("render.frame", &mut params).unwrap();
        assert_eq!(params, json!({"background": true}));
        assert!(warnings[0].contains("'priority'"), "{warnings:?}");
        // Unknown fields stay under job, which the schema then rejects.
        let mut params = json!({"job": {"background": true, "when": "now"}});
        canonicalize("render.frame", &mut params).unwrap();
        assert_eq!(params, json!({"job": {"when": "now"}, "background": true}));
        let mut both = json!({"job": {"name": "a"}, "job_name": "b"});
        let error = canonicalize("render.frame", &mut both).unwrap_err();
        assert!(error.contains("'job.name'"), "{error}");
        // job.* commands take no job options.
        let mut params = json!({"job": {"name": "a"}});
        assert!(canonicalize("job.list", &mut params).unwrap().is_empty());
    }

    #[test]
    fn unit_and_ignored_conversions() {
        let mut params = json!({"job_id": "j", "timeout_s": 0.25});
        let warnings = canonicalize("job.wait", &mut params).unwrap();
        assert_eq!(params, json!({"job_id": "j", "timeout_ms": 250}));
        assert!(
            warnings[0].contains("timeout_ms = timeout_s x 1000"),
            "{warnings:?}"
        );
        let mut params = json!({"timeout_s": 30, "background": true});
        let warnings = canonicalize("pool.prewarm", &mut params).unwrap();
        assert_eq!(params, json!({"background": true}));
        assert_eq!(
            warnings,
            vec![
                "'timeout_s' is deprecated and was ignored; pass 'background' instead.".to_string()
            ]
        );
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
