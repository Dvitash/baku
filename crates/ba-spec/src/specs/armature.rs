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
            "roll": {"type": "number", "description": "Roll in radians."},
            "parent": {"type": ["string", "null"]},
            "connect": {"type": "boolean"},
            "deform": {"type": "boolean"},
            "bbone_segments": {"type": "integer"},
            "rotation_mode": {"type": "string", "description": "The pose bone's rotation mode."}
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
            summary: "Create, update or remove many bones of an armature in one edit pass: head, tail, roll, parent, connect, deform, inherit scale, B-Bone settings and any other bone or pose-bone property. Use object.create type armature first; constraint.add with bone for IK and tracking.".into(),
            description: "Edits the armature object's bones without operators, selection or mode switches, in one pass, so ~40 bones cost one call. Each entry names a bone: an existing one is updated (only the fields given), a new one is created (Blender's defaults: deform on, connect off, roll 0). head and tail are in armature space. Bones are created before any is parented, so the list may be in any order and may parent to bones that already exist. parent null unparents. connect true snaps the head to the parent's tail, as in Blender. inherit_scale, bbone_segments, bbone_handle_type_start and bbone_handle_type_end are the EditBone properties of the same names; props sets any other EditBone property by its RNA name (bbone_easein, bbone_custom_handle_start / bbone_custom_handle_end take a bone name, envelope_distance, use_inherit_rotation, ...), and pose_props any PoseBone property (ik_stretch, lock_ik_x, custom_shape by object name, ...). rotation_mode sets the pose bone's rotation mode, deforming or not. remove deletes bones first (their children are reparented to their parent). Any error (an unknown parent, a cycle, an unknown property) leaves the armature unchanged. Drivers on pose bones and their constraints go through rig.drive on the armature object (pose.bones[\"thigh.L\"].ik_stretch).".into(),
            when_to_use: "Use to build or edit a rig's bones. Use armature.inspect to read them back, constraint.add with bone for pose-bone constraints, object.set parent_bone to parent an object to a bone, and modifier.add ARMATURE with mesh.vertex_groups to skin a mesh.".into(),
            side_effects: "Changes the armature's rest bones and rebuilds its pose; pose-bone transforms and constraints of kept bones stay. The scene is marked dirty.".into(),
            cost_hint: "Cheap: one edit pass for the whole list.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Armature object."},
                    "bones": {
                        "type": "array",
                        "description": "Bones to create or update.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string", "minLength": 1},
                                "head": vec3("Head in armature space (required for a new bone)."),
                                "tail": vec3("Tail in armature space (required for a new bone)."),
                                "roll": {"type": "number", "description": "Roll in radians (new bones: 0)."},
                                "parent": {"type": ["string", "null"], "description": "Parent bone, or null for none."},
                                "connect": {"type": "boolean", "description": "Connect to the parent: the head snaps to the parent's tail."},
                                "deform": {"type": "boolean", "description": "Deform meshes through the ARMATURE modifier (new bones: true)."},
                                "inherit_scale": {"type": "string", "enum": ["FULL", "FIX_SHEAR", "ALIGNED", "AVERAGE", "NONE", "NONE_LEGACY"], "description": "How the bone inherits its parent's scale."},
                                "bbone_segments": {"type": "integer", "minimum": 1, "maximum": 32},
                                "bbone_handle_type_start": {"type": "string", "enum": ["AUTO", "ABSOLUTE", "RELATIVE", "TANGENT"]},
                                "bbone_handle_type_end": {"type": "string", "enum": ["AUTO", "ABSOLUTE", "RELATIVE", "TANGENT"]},
                                "rotation_mode": {"type": "string", "enum": ["QUATERNION", "XYZ", "XZY", "YXZ", "YZX", "ZXY", "ZYX", "AXIS_ANGLE"], "description": "The pose bone's rotation mode."},
                                "props": {"type": "object", "description": "Other EditBone properties by RNA name; bone pointers take a bone name."},
                                "pose_props": {"type": "object", "description": "PoseBone properties by RNA name; datablock pointers take a name."}
                            },
                            "required": ["name"],
                            "additionalProperties": false
                        }
                    },
                    "remove": {"type": "array", "items": {"type": "string"}, "description": "Bones to delete before the others are applied."}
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
                    "bones": {"type": "integer", "minimum": 0, "description": "Bones in the armature afterwards."}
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
            summary: "List an armature's bones with rest head, tail, roll, parent, connect, deform, B-Bone segments and pose rotation mode. Use armature.bones to change them; scene.object_inspect for the object.".into(),
            description: "Reads the armature's rest bones (armature space) in hierarchy order, optionally only the named ones, and each pose bone's rotation mode. Read-only.".into(),
            when_to_use: "Use to check a rig after armature.bones or to find bone names for constraints, drivers and parent_bone.".into(),
            side_effects: "None.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Armature object."},
                    "bones": {"type": "array", "items": {"type": "string"}, "description": "Only these bones (default all)."}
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
