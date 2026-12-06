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
        "description": "Human-readable warnings (missing dependencies, version incompatibility)."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "addon.list".into(),
            category: "addon".into(),
            summary: "List installed add-ons and extensions with module id, enabled state and source. Use it to find exact ids for addon.enable and addon.disable.".into(),
            description: "Enumerates the add-ons and Blender 5.x extensions known to the running Blender build: module id (the identifier accepted by addon.enable/disable), human name, version, enabled state, source (BUILTIN, USER, EXTENSION or SYSTEM) and a short description. enabled_only=true restricts the list to active modules. Use it to discover the exact module id before enabling or disabling, or to verify that an add-on install took effect.".into(),
            when_to_use: "Use before addon.enable/disable/install to find exact module ids, and after install to confirm registration. Use schema.search for operators and node types that add-ons provide; addon.list itself does not load anything.".into(),
            side_effects: "None; reads Blender's add-on/extension registry.".into(),
            cost_hint: "Cheap; loads nothing.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "enabled_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Return only add-ons that are currently enabled."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "count": {"type": "integer", "minimum": 0, "description": "Rows in addons (after enabled_only)."},
                    "enabled_count": {"type": "integer", "minimum": 0},
                    "disabled_count": {"type": "integer", "minimum": 0},
                    "addons": {
                        "type": "array",
                        "description": "One row per add-on or extension, sorted by module.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "module": {"type": "string", "description": "Add-on module or extension package id: pass it as module to addon.enable/disable."},
                                "name": {"type": "string", "description": "Human name from bl_info/manifest (the module id when it has none)."},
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
            summary: "Enable an installed add-on or extension by module id so its operators and importers become available. Use addon.install first when it is not installed.".into(),
            description: "Enables a legacy add-on module (for example 'io_scene_gltf2') or a Blender 5.x extension package id. Enabling registers the add-on's operators, panels, node types and importers/exporters in-process, so subsequent schema.search, ops.call, asset.import and asset.export calls can use them. The call is idempotent: enabling an already-enabled module succeeds and reports enabled=true. Missing modules return NOT_FOUND with close matches; dependency or version failures return BLENDER_ERROR plus warnings. It changes the running session only: the user preferences file (shared with the user's Blender and other daemons) is written only when save_userpref=true, and result.userpref_saved says whether it was. Use addon.disable for the reverse and addon.install to add a new module.".into(),
            when_to_use: "Use to activate a bundled or previously installed add-on/extension needed by later commands (for example a glTF or FBX importer or a Python-implemented operator). Use ops.call for add-on operators once enabled, and addon.install when the module is not installed yet.".into(),
            side_effects: "Imports and executes the add-on's Python registration code, adds operators/panels/node types to the running session, and may run its handlers. With save_userpref=true it writes the user preferences file. Marks the scene dirty only because add-on handlers may touch scene data.".into(),
            cost_hint: "Cheap; depends on the add-on's registration work.".into(),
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
                        "description": "Persist the enabled state to the user preferences file."
                    }
                },
                "required": ["module"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "module": {"type": "string", "description": "Module id that was enabled."},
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
            summary: "Disable an enabled add-on or extension by module id. Use addon.list to find ids and confirm the result.".into(),
            description: "Unregisters a legacy add-on module or Blender 5.x extension package id from the running session: its operators, panels, node types and importers/exporters stop being available. The call is idempotent: disabling an already-disabled module succeeds and reports enabled=false. It never uninstalls files; use addon.install to reinstall or update. It changes the running session only: the user preferences file is written only when save_userpref=true, and result.userpref_saved says whether it was.".into(),
            when_to_use: "Use to free memory, avoid operator name collisions, or reproduce a clean factory state before testing. Use addon.list to confirm the resulting state; addon.enable to re-enable.".into(),
            side_effects: "Runs the add-on's unregister code, removing its UI, operators and node types from the session. With save_userpref=true it writes the user preferences file. Data created by the add-on remains in the scene.".into(),
            cost_hint: "Cheap; depends on the add-on's unregister work.".into(),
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
                    "module": {"type": "string", "description": "Module id that was disabled."},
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
            summary: "Install an add-on or extension from a local file or an extension repository, optionally enabling it. Use addon.enable for modules that are already installed.".into(),
            description: "Installs a Blender add-on or extension into the running build. Supply exactly one source: 'path' installs a legacy .py add-on or .zip extension bundle from disk, while 'package' installs an extension package id from the configured extension repository (repo, defaulting to the user repository). With enable=true (the default) the module is also enabled immediately, so its operators and importers become usable in this session. overwrite=true replaces an existing installation of the same module. Returns the module id, name, version and installation path; dependency warnings are surfaced. Use addon.list afterwards to confirm and addon.enable if you installed with enable=false.".into(),
            when_to_use: "Use when a needed importer, exporter or Python-implemented operator is not installed yet. Use addon.enable for modules that are already installed, and asset.import for plain asset files that should not be installed as code.".into(),
            side_effects: "Writes new files into Blender's add-on/extension directories (or the configured repo), may download from a remote repository for package installs, and with enable=true imports/executes the module's registration code. Persists across sessions once installed.".into(),
            cost_hint: "Fast for a local file; downloading an extension package is network-bound.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Local .py add-on file or .zip extension bundle to install."
                    },
                    "package": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Extension package id to install from a repository."
                    },
                    "repo": {
                        "type": "string",
                        "description": "Extension repository id; defaults to the user repository. Ignored for path installs."
                    },
                    "enable": {
                        "type": "boolean",
                        "default": true,
                        "description": "Enable the module immediately after installation."
                    },
                    "overwrite": {
                        "type": "boolean",
                        "default": false,
                        "description": "Replace an existing installation of the same module."
                    }
                },
                "anyOf": [
                    {"required": ["path"]},
                    {"required": ["package"]}
                ],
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
                    params: json!({"package": "gltf_io", "repo": "user_default", "overwrite": true}),
                    note: "Install an extension from a repository and replace any old copy".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
