//! Asset import/export specs for exchange formats and .blend data blocks.
//!
//! Handler contract (RS-12): resolution of AUTO from the file extension happens in Rust;
//! format support errors name the extension and the supported formats. Imports must
//! report added objects by name and fail with NotFound for a missing path.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

const IMPORT_FORMATS: &[&str] = &[
    "AUTO", "GLTF", "USD", "ALEMBIC", "OBJ", "STL", "FBX", "BLEND",
];

const EXPORT_FORMATS: &[&str] = &[
    "AUTO", "GLTF", "USD", "ALEMBIC", "OBJ", "STL", "FBX", "BLEND",
];

fn format_description(role: &str) -> Value {
    json!({
        "type": "string",
        "enum": if role == "import" { IMPORT_FORMATS } else { EXPORT_FORMATS },
        "default": "AUTO",
        "description": "Exchange format. AUTO picks from the file extension: GLTF .glb (binary) or .gltf (text + .bin); USD .usd/.usda/.usdc/.usdz; ALEMBIC .abc; OBJ .obj; STL .stl; FBX .fbx; BLEND .blend (append/link on import, save-copy on export)."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "asset.import".into(),
            category: "asset".into(),
            summary: "Imports glTF/GLB, USD, Alembic, OBJ, STL, FBX or .blend data into the current scene. Use session.open to replace the whole scene with a .blend.".into(),
            description: "Loads geometry and, where the format supports it, materials, cameras and animation.\nImported objects are linked into the active collection.\nA missing path raises NotFound; an unsupported extension raises ValidationError naming the supported formats.\nUse asset.export to write content back out.".into(),
            side_effects: "Adds objects, meshes, materials, images and optionally actions to the scene, may create a collection for .blend appends, and marks the scene dirty.".into(),
            cost_hint: "Grows with file size; USD and Alembic are slowest.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Absolute or session-relative path to the asset file."
                    },
                    "format": format_description("import"),
                    "scale": {
                        "type": "number",
                        "minimum": 0.000001,
                        "maximum": 1000000.0,
                        "default": 1.0,
                        "description": "Uniform scale applied to the imported roots; 1.0 keeps source units in metres."
                    },
                    "link": {
                        "type": "boolean",
                        "default": false,
                        "description": ".blend only: link data blocks as live external references instead of appending editable copies."
                    },
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": ".blend only: data block names to append or link; omit to take every object in the source file."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "format": {"type": "string"},
                    "bytes": {"type": "integer", "description": "Size of the source file."},
                    "scale": {"type": "number"},
                    "mode": {"type": "string", "enum": ["append", "link"], "description": ".blend only: how the objects came in."},
                    "objects": {"type": "array", "items": {"type": "string"}, "description": "Objects the import added, under their final names."},
                    "object_count": {"type": "integer", "minimum": 0, "description": "Objects in the scene after the import."},
                    "elapsed_ms": {"type": "number"}
                },
                "required": ["path", "format", "objects", "object_count", "elapsed_ms"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"path": "/assets/props/chair.glb"}),
                    note: "Import a GLB and auto-detect the format".into()
                },
                CommandExample {
                    params: json!({"path": "/assets/sets/street.blend", "format": "BLEND", "objects": ["Lamp", "Bench"], "link": true}),
                    note: "Link two objects from another .blend".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "asset.export".into(),
            category: "asset".into(),
            summary: "Export objects to glTF/GLB, USD, Alembic, OBJ, STL, FBX or a .blend copy. Use session.save to save the working .blend itself.".into(),
            description: "Exporter animation default when export_animations is omitted: on for GLTF, FBX, ALEMBIC; off for USD, OBJ. OBJ writes one file per frame.\nBLEND writes the evaluated scene as a save-copy; the session keeps its current file path.\nExporter warnings (unsupported nodes, missing images) are surfaced, not dropped.\nasset.import reads these formats back.".into(),
            side_effects: "Writes or overwrites the destination file plus sidecars (.bin, textures directory, .mtl).".into(),
            cost_hint: "Grows with geometry, animation length and format.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Destination file path; parent directories must exist."
                    },
                    "format": format_description("export"),
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": "Object names to export; they are selected for the export and the previous selection is restored. Omit to export every renderable object in the scene."
                    },
                    "selected_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Export the current object selection; not usable together with objects."
                    },
                    "compress": {
                        "type": "boolean",
                        "default": false,
                        "description": "BLEND only: write a compressed file."
                    },
                    "apply_modifiers": {
                        "type": "boolean",
                        "default": true,
                        "description": "Write modifier results instead of the base meshes, for GLTF, FBX, OBJ and STL; USD and Alembic always write them and reject false."
                    },
                    "export_animations": {
                        "type": "boolean",
                        "description": "Include animation; omitted uses the exporter default. Rejected for STL and BLEND."
                    },
                    "frame_start": {"type": "integer", "description": "First frame of the exported animation; implies export_animations. Defaults to the scene range. Rejected for STL and BLEND."},
                    "frame_end": {"type": "integer", "description": "Last frame of the exported animation; implies export_animations. Defaults to the scene range. Rejected for STL and BLEND."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "format": {"type": "string"},
                    "bytes": {"type": "integer"},
                    "objects": {"type": "array", "items": {"type": "string"}, "description": "Objects written to the file."},
                    "apply_modifiers": {"type": "boolean"},
                    "compress": {"type": "boolean", "description": "BLEND only."},
                    "elapsed_ms": {"type": "number"}
                },
                "required": ["path", "format", "bytes", "objects", "elapsed_ms"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"path": "/tmp/export/hero.glb", "format": "GLTF", "objects": ["Hero"], "export_animations": true}),
                    note: "Export one animated character as binary glTF".into()
                },
                CommandExample {
                    params: json!({"path": "/tmp/export/walk.abc", "selected_only": true, "frame_start": 1, "frame_end": 24}),
                    note: "Export the selection's first 24 frames as Alembic".into()
                },
                CommandExample {
                    params: json!({"path": "/tmp/export/shot.blend", "format": "BLEND"}),
                    note: "Write a .blend copy of the whole scene".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
