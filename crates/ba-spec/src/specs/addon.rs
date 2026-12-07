//! Add-on and extension management specs.
//!
//! Handler contract (RS-13): `addon.list` reports legacy add-ons and Blender 5.x
//! extensions in one list with their module id, source and enabled state. Install from a
//! file path or by extension package id; enable/disable are idempotent and must not fail
//! when the requested state already holds.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn warnings_schema() -> Value {
    json!({
        "type": "array",
        "items": {"type": "string"},
        "description": "Human-readable warnings: missing dependencies, version incompatibility."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "addon.list".into(),
            category: "addon".into(),
            summary: "Lists installed add-ons and Blender 5.x extensions with module id, enabled state and source. Use addon.enable/addon.disable to change state.".into(),
            description: "Loads and registers nothing.\nSource for exact module ids before addon.enable/addon.disable/addon.install, and for confirming registration after install.\nUse schema.search for the operators and node types an add-on provides.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "enabled_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Restrict rows to currently enabled modules."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "count": {"type": "integer", "minimum": 0, "description": "Rows in addons after enabled_only."},
                    "enabled_count": {"type": "integer", "minimum": 0},
                    "disabled_count": {"type": "integer", "minimum": 0},
                    "addons": {
                        "type": "array",
                        "description": "One row per add-on or extension, sorted by module.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "module": {"type": "string", "description": "Module or extension package id; pass as module to addon.enable/addon.disable."},
                                "name": {"type": "string", "description": "Human name from bl_info/manifest, falling back to the module id."},
                                "version": {"type": ["string", "null"]},
                                "enabled": {"type": "boolean"},
                                "loaded": {"type": "boolean", "description": "True when the module is imported in this session."},
                                "source": {"type": "string", "enum": ["BUILTIN", "USER", "EXTENSION", "SYSTEM"], "description": "BUILTIN ships with Blender, USER is in the user scripts directory, EXTENSION is a Blender 5.x extension package, SYSTEM is any other scripts directory."},
                                "description": {"type": "string"},
                                "author": {"type": "string"},
                                "category": {"type": "string"},
                                "location": {"type": "string"},
                                "support": {"type": "string"},
                                "filepath": {"type": ["string", "null"], "description": "Module file on disk."}
                            },
                            "required": ["module", "name", "version", "enabled", "loaded", "source", "description", "author", "category", "location", "support", "filepath"],
                            "additionalProperties": false
                        }
                    },
                    "addon_paths": {"type": "array", "items": {"type": "string"}, "description": "Directories Blender scans for add-ons."},
                    "refresh": {"type": "boolean", "description": "True when the module list was rescanned from disk."}
                },
                "required": ["count", "enabled_count", "disabled_count", "addons", "addon_paths", "refresh"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({}),
                    note: "List every installed add-on and extension".into()
                },
                CommandExample {
                    params: json!({"enabled_only": true}),
                    note: "List only active modules".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "addon.enable".into(),
            category: "addon".into(),
            summary: "Enables an installed legacy add-on module or extension package, registering its operators, panels, node types and importers/exporters. Use addon.install to add one first.".into(),
            description: "Idempotent: enabling an already-enabled module succeeds.\nUnknown module returns NOT_FOUND with close matches; dependency or version failure returns BLENDER_ERROR with warnings.\nAffects the running session only unless save_userpref=true.\nUse addon.disable for the reverse, ops.call, schema.search, asset.import and asset.export for the add-on's operators and importers/exporters once enabled.".into(),
            side_effects: "Imports and runs the add-on's Python registration code, adding operators/panels/node types and handlers to the session; writes the user preferences file when save_userpref=true; marks the scene dirty.".into(),
            cost_hint: "Cheap; grows with the add-on's registration work.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "module": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Legacy add-on module name or extension package id, as reported by addon.list."
                    },
                    "save_userpref": {
                        "type": "boolean",
                        "default": false,
                        "description": "Persist the enabled state to the user preferences file, which is shared with the user's Blender and other daemons."
                    }
                },
                "required": ["module"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "module": {"type": "string"},
                    "name": {"type": ["string", "null"], "description": "Human name from bl_info/manifest, null when it has none."},
                    "version": {"type": ["string", "null"]},
                    "enabled": {"type": "boolean", "description": "Always true on success."},
                    "changed": {"type": "boolean", "description": "False when the module was already enabled."},
                    "userpref_saved": {"type": "boolean", "description": "True only when save_userpref=true wrote the user preferences file."},
                    "warnings": warnings_schema()
                },
                "required": ["module", "name", "version", "enabled", "changed", "userpref_saved", "warnings"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"module": "io_scene_gltf2"}),
                    note: "Enable the bundled glTF importer/exporter".into()
                },
                CommandExample {
                    params: json!({"module": "cycles", "save_userpref": true}),
                    note: "Enable an add-on and persist the preference".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "addon.disable".into(),
            category: "addon".into(),
            summary: "Disable an enabled add-on or extension by module id. Use addon.enable to re-enable, addon.install to install or update files.".into(),
            description: "Unregisters the module: its operators, panels, node types and importers/exporters leave the session. Idempotent; disabling an already-disabled module succeeds. Never uninstalls files. Data the add-on created stays in the scene. Use addon.list for ids.".into(),
            side_effects: "Runs the add-on's unregister code, removing its UI, operators and node types from the session; writes the user preferences file when save_userpref=true.".into(),
            cost_hint: "Cheap; grows with the add-on's unregister work.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "module": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Legacy add-on module name or extension package id, as reported by addon.list."
                    },
                    "save_userpref": {
                        "type": "boolean",
                        "default": false,
                        "description": "Persist the disabled state to the user preferences file."
                    }
                },
                "required": ["module"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "module": {"type": "string"},
                    "name": {"type": ["string", "null"], "description": "Human name from bl_info/manifest, null when it has none."},
                    "enabled": {"type": "boolean", "description": "Always false on success."},
                    "changed": {"type": "boolean", "description": "False when the module was already disabled."},
                    "userpref_saved": {"type": "boolean", "description": "True only when save_userpref=true wrote the user preferences file."},
                    "warnings": warnings_schema()
                },
                "required": ["module", "name", "enabled", "changed", "userpref_saved", "warnings"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"module": "io_scene_gltf2"}),
                    note: "Disable the glTF add-on for this session".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "addon.install".into(),
            category: "addon".into(),
            summary: "Installs an add-on or extension from a local .py file or .zip bundle, optionally enabling it. Use addon.enable for modules that are already installed.".into(),
            description: "Download repository packages to disk first; no URLs.\nUse addon.list to confirm, asset.import for plain asset files.".into(),
            side_effects: "Writes files into Blender's add-on/extension directories, persisting across sessions; with enable=true runs the module's registration code.".into(),
            cost_hint: "Cheap; grows with archive size and the module's registration work.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Local .py add-on file or .zip extension bundle to install."
                    },
                    "enable": {
                        "type": "boolean",
                        "default": true,
                        "description": "Enable the module immediately after installation, making its operators and importers usable in this session."
                    },
                    "overwrite": {
                        "type": "boolean",
                        "default": false,
                        "description": "Replace an existing installation of the same module."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "module": {"type": "string"},
                    "name": {"type": ["string", "null"]},
                    "version": {"type": ["string", "null"]},
                    "installed": {"type": "boolean"},
                    "enabled": {"type": "boolean"},
                    "source": {"type": "string"},
                    "path": {"type": ["string", "null"]},
                    "warnings": warnings_schema()
                },
                "required": ["module", "installed", "enabled", "source", "warnings"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"path": "/tmp/addons/my_tools.zip", "enable": true}),
                    note: "Install and enable a local extension bundle".into()
                },
                CommandExample {
                    params: json!({"path": "/tmp/addons/gltf_io.zip", "overwrite": true}),
                    note: "Install an extension bundle and replace any old copy".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
