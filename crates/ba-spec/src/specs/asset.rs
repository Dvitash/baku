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
        "description": "Exchange format. AUTO picks from the file extension. GLTF covers .gltf and .glb; USD covers .usd/.usda/.usdc/.usdz; ALEMBIC .abc; OBJ .obj; STL .stl; FBX .fbx; BLEND .blend (append/link on import, save-copy on export)."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "asset.import".into(),
            category: "asset".into(),
            summary: "Import glTF/GLB, USD, Alembic, OBJ, STL, FBX or .blend data into the current scene. Use session.open to replace the whole scene with a .blend instead.".into(),
            description: "Loads geometry (and, where the format supports it, materials, cameras and animation) from an exchange file into the current scene through the corresponding Blender importer. format defaults to AUTO and is inferred from the extension, so '.glb' and '.gltf' both use the glTF importer, '.usdz' uses USD, and so on. scale applies a uniform scale to the imported root(s). For .blend files the data blocks named in objects are appended by default, or linked (kept as a live reference to the source file) with link=true; omitting objects appends every object. Imported objects are linked into the active collection. Returns the created object names so a later command can move, material or render them.".into(),
            when_to_use: "Use to bring external models, props, HDRI geometry or previously saved .blend assets into the working scene. Use session.open to replace the whole scene with a .blend, and asset.export to write content back out.".into(),
            side_effects: "Reads the source file and adds objects, meshes, materials, images and optionally actions to the scene; may create a new collection for .blend appends. Marks the scene dirty. A missing path returns NotFound; an unsupported extension returns ValidationError naming the supported formats.".into(),
            cost_hint: "Grows with file size; large USD or Alembic files are slow.".into(),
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
                        "description": "Uniform scale applied to imported roots (1.0 = source units in meters)."
                    },
                    "link": {
                        "type": "boolean",
                        "default": false,
                        "description": ".blend only: link data blocks as external references instead of appending editable copies."
                    },
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": ".blend only: object names to append/link. Omit for every object in the source file."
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
            description: "Writes selected or all exportable objects to an exchange file through the corresponding Blender exporter. format defaults to AUTO and is inferred from the extension (use .glb for a binary glTF, .gltf for text + .bin). By default every object in the scene is exported; pass objects to export exactly those (they are selected for the export and the previous selection is restored), or selected_only=true to export the current selection. apply_modifiers writes modifier results (glTF, FBX, OBJ, STL; USD and Alembic always do, so false is rejected for them). export_animations turns the exporter's animation on or off (omitted: the exporter's default, on for glTF, FBX and Alembic, off for USD and OBJ, where OBJ writes one file per frame); frame_start/frame_end limit it to that range (each defaults to the scene's) and imply export_animations. STL and .blend reject the animation parameters. For .blend, the whole evaluated scene is written as a copy so the session keeps its current file path. Returns the path, byte size and exported object count; exporter warnings (unsupported nodes, missing images) are surfaced instead of silently dropped.".into(),
            when_to_use: "Use to deliver geometry to other tools/pipelines or to archive a .blend copy. Use session.save to persist the working .blend itself, and asset.import for the reverse direction.".into(),
            side_effects: "Writes or overwrites a file on disk and may write sidecar files (.bin, textures directory, .mtl for OBJ). Does not modify scene data. Marks nothing dirty.".into(),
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
                        "description": "Object names to export. Omit for every renderable object in the scene."
                    },
                    "selected_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Export the current object selection instead of all objects (not with objects)."
                    },
                    "compress": {
                        "type": "boolean",
                        "default": false,
                        "description": ".blend only: write a compressed file."
                    },
                    "apply_modifiers": {
                        "type": "boolean",
                        "default": true,
                        "description": "Write modifier results instead of the base meshes (glTF, FBX, OBJ, STL; USD and Alembic always write them)."
                    },
                    "export_animations": {
                        "type": "boolean",
                        "description": "Include animation (omitted: the exporter's default). Not for STL or .blend."
                    },
                    "frame_start": {"type": "integer", "description": "First frame of the exported animation (defaults to the scene's when only frame_end is given)."},
                    "frame_end": {"type": "integer", "description": "Last frame of the exported animation (defaults to the scene's when only frame_start is given)."}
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
                    "compress": {"type": "boolean", "description": ".blend only."},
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
