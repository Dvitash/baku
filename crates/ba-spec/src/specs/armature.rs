//! Armature specs: edit bones in bulk and their readout.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn vec3(description: &str) -> Value {
    json!({"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3, "description": description})
}

fn bone_row() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "head": vec3("Rest head in armature space."),
            "tail": vec3("Rest tail in armature space."),
            "roll": {"type": "number", "description": "Rest roll in radians."},
            "parent": {"type": ["string", "null"]},
            "connect": {"type": "boolean"},
            "deform": {"type": "boolean"},
            "bbone_segments": {"type": "integer"},
            "rotation_mode": {"type": "string", "description": "Pose bone rotation mode."}
        },
        "required": ["name", "head", "tail", "roll", "parent", "connect", "deform", "bbone_segments", "rotation_mode"],
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "armature.bones".into(),
            category: "armature".into(),
            summary: "Create, update or remove bones of an armature in one edit pass, including any EditBone or PoseBone property. Use armature.inspect to read bones back and object.set parent_bone to parent an object to a bone.".into(),
            description: "Existing bones update only the fields given; pose transforms and constraints of kept bones survive.\nAll bones are created before any parenting: list order is free, parents may be new or pre-existing.\nAny error (unknown parent, cycle, unknown property) leaves the armature unchanged.\nArmature object: object.create type armature first. Pose-bone constraints: constraint.add with bone. Pose-bone drivers: rig.drive on the armature object. Skinning: modifier.add ARMATURE plus mesh.vertex_groups.".into(),
            side_effects: "Replaces the armature's rest bones, rebuilds its pose and marks the scene dirty.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Armature object."},
                    "bones": {
                        "type": "array",
                        "description": "Bone entries to create or update.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string", "minLength": 1},
                                "head": vec3("Head position in armature space; required for a new bone."),
                                "tail": vec3("Tail position in armature space; required for a new bone."),
                                "roll": {"type": "number", "default": 0, "description": "Rest roll in radians."},
                                "parent": {"type": ["string", "null"], "description": "Parent bone name; null unparents."},
                                "connect": {"type": "boolean", "description": "Snap the head to the parent's tail and connect to it (new bones: false)."},
                                "deform": {"type": "boolean", "default": true, "description": "Whether the bone deforms meshes through the ARMATURE modifier."},
                                "inherit_scale": {"type": "string", "enum": ["FULL", "FIX_SHEAR", "ALIGNED", "AVERAGE", "NONE", "NONE_LEGACY"], "description": "How the bone inherits the parent's scale."},
                                "bbone_segments": {"type": "integer", "minimum": 1, "maximum": 32},
                                "bbone_handle_type_start": {"type": "string", "enum": ["AUTO", "ABSOLUTE", "RELATIVE", "TANGENT"]},
                                "bbone_handle_type_end": {"type": "string", "enum": ["AUTO", "ABSOLUTE", "RELATIVE", "TANGENT"]},
                                "rotation_mode": {"type": "string", "enum": ["QUATERNION", "XYZ", "XZY", "YXZ", "YZX", "ZXY", "ZYX", "AXIS_ANGLE"], "description": "Pose bone rotation mode."},
                                "props": {"type": "object", "description": "Any other EditBone property by RNA name (bbone_easein, envelope_distance, use_inherit_rotation); bone pointers such as bbone_custom_handle_start and bbone_custom_handle_end take a bone name."},
                                "pose_props": {"type": "object", "description": "Any PoseBone property by RNA name (ik_stretch, lock_ik_x); datablock pointers such as custom_shape take an object name."}
                            },
                            "required": ["name"],
                            "additionalProperties": false
                        }
                    },
                    "remove": {"type": "array", "items": {"type": "string"}, "description": "Bone names deleted before the rest of the pass; their children are reparented to their parent."}
                },
                "required": ["object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "created": {"type": "array", "items": {"type": "string"}},
                    "updated": {"type": "array", "items": {"type": "string"}},
                    "removed": {"type": "array", "items": {"type": "string"}},
                    "bones": {"type": "integer", "minimum": 0, "description": "Bone count in the armature afterwards."}
                },
                "required": ["object", "created", "updated", "removed", "bones"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"object": "Rig", "bones": [
                        {"name": "root", "head": [0, 0, 0], "tail": [0, 0.4, 0], "deform": false},
                        {"name": "spine", "head": [0, 0, 1], "tail": [0, 0, 1.4], "parent": "root", "bbone_segments": 6},
                        {"name": "chest", "head": [0, 0, 1.4], "tail": [0, 0, 1.7], "parent": "spine", "connect": true, "rotation_mode": "XYZ"},
                        {"name": "foot.L", "head": [0.1, 0, 0.1], "tail": [0.1, -0.15, 0], "parent": "root", "inherit_scale": "NONE"}
                    ]}),
                    note: "Four bones in one call: a deform-free root, a B-Bone spine and a connected chest".into(),
                },
                CommandExample {
                    params: json!({"object": "Rig", "bones": [
                        {"name": "neck", "head": [0, 0, 1.7], "tail": [0, 0, 1.85]},
                        {"name": "spine", "head": [0, 0, 1.0], "tail": [0, 0, 1.4], "bbone_segments": 4, "props": {"bbone_easein": 0.5, "bbone_handle_type_end": "ABSOLUTE", "bbone_custom_handle_end": "neck"}}
                    ]}),
                    note: "Point a B-Bone handle at another bone".into(),
                },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "armature.inspect".into(),
            category: "armature".into(),
            summary: "Lists an armature's bones with rest head, tail, roll, parent, connect, deform, B-Bone segments and pose rotation mode. Use armature.bones to change them.".into(),
            description: "Rest bone data is read in armature space, in hierarchy order.\nUse scene.object_inspect for the armature object itself.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Armature object."},
                    "bones": {"type": "array", "items": {"type": "string"}, "description": "Restrict output to these bone names. Defaults to all bones."}
                },
                "required": ["object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "bones": {"type": "array", "items": bone_row()}
                },
                "required": ["object", "bones"],
                "additionalProperties": false
            }),
            examples: vec![CommandExample {
                params: json!({"object": "Rig"}),
                note: "Every bone of the rig".into(),
            }],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
