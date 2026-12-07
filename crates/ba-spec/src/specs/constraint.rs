use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Map, Value, json};

fn evaluated_schema() -> Value {
    json!({
        "type": "object",
        "description": "Depsgraph-evaluated world transform of the constrained object after the change.",
        "properties": {
            "location": {
                "type": "array",
                "items": {"type": "number"},
                "description": "Evaluated world-space translation [x, y, z] in metres."
            },
            "rotation_euler": {
                "type": "array",
                "items": {"type": "number"},
                "description": "Evaluated world-space rotation as XYZ Euler radians."
            },
            "matrix_world": {
                "type": "array",
                "items": {"type": "array", "items": {"type": "number"}},
                "description": "Evaluated 4x4 world matrix as nested rows."
            }
        },
        "required": ["location", "rotation_euler", "matrix_world"]
    })
}

fn constraint_result_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "object": {"type": "string", "description": "Constrained object name."},
            "bone": {"type": ["string", "null"], "description": "Pose bone that owns the constraint, or null for the object."},
            "pole_target": {"type": ["string", "null"], "description": "IK pole target object (IK only), else null."},
            "pole_subtarget": {"type": "string", "description": "IK pole target bone (empty when unused)."},
            "name": {"type": "string", "description": "Constraint name after creation or update."},
            "type": {"type": "string", "description": "Constraint type identifier, e.g. TRACK_TO."},
            "target": {"type": ["string", "null"], "description": "Target object name, or null when the constraint has no target."},
            "subtarget": {"type": "string", "description": "Target bone or sub-data name (empty when unused)."},
            "influence": {"type": "number", "description": "Constraint influence in 0..1."},
            "mute": {"type": "boolean", "description": "Whether the constraint is muted."},
            "index": {"type": "integer", "minimum": 0, "description": "Position of the constraint in the object's stack."},
            "count": {"type": "integer", "minimum": 0, "description": "Total number of constraints on the object."},
            "evaluated": evaluated_schema()
        },
        "required": ["object", "bone", "name", "type", "target", "subtarget", "influence", "mute", "index", "count", "evaluated"]
    })
}

fn common_properties() -> Value {
    json!({
        "bone": {
            "type": "string",
            "minLength": 1,
            "description": "Pose bone of the armature object that owns the constraint (IK, DAMPED_TRACK, COPY_ROTATION, ... on a bone); omit for the object's own stack."
        },
        "pole_target": {
            "type": ["string", "null"],
            "description": "IK only: pole target object (an armature for a pole bone); null clears."
        },
        "pole_subtarget": {
            "type": "string",
            "description": "IK only: pole target bone."
        },
        "target": {
            "type": ["string", "null"],
            "description": "Target object name. Pass null or an empty string to clear the target."
        },
        "subtarget": {
            "type": "string",
            "description": "Target bone or sub-data name (armatures, curves). Empty string clears it."
        },
        "influence": {
            "type": "number",
            "minimum": 0,
            "maximum": 1,
            "description": "Blend factor between the unconstrained result (0) and the full constraint (1)."
        },
        "mute": {
            "type": "boolean",
            "description": "Temporarily disable the constraint without removing it."
        },
        "props": {
            "type": "object",
            "description": (
                "Arbitrary constraint RNA properties keyed by name, e.g. {track_axis: 'TRACK_NEGATIVE_Z', \
                 up_axis: 'UP_Y'} for TRACK_TO or {use_min_x: true, min_x: 1.5} for LIMIT_LOCATION. \
                 Datablock-valued properties take a name (objects, actions, ...)."
            )
        }
    })
}

fn params_schema(extra: Value, required: &[&str]) -> Value {
    let mut props = Map::new();
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            props.insert(key, value);
        }
    }
    if let Value::Object(common) = common_properties() {
        for (key, value) in common {
            props.insert(key, value);
        }
    }
    json!({
        "type": "object",
        "properties": Value::Object(props),
        "required": required,
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "constraint.add".into(),
            category: "constraint".into(),
            summary: "Add a constraint to an object, optionally with a target, for a live relationship (track, copy, limit). Use object.transform look_at for a one-off aim.".into(),
            description: (
                "Creates any Blender object constraint (TRACK_TO, DAMPED_TRACK, LOCKED_TRACK, COPY_LOCATION, \
                 COPY_ROTATION, COPY_SCALE, COPY_TRANSFORMS, STRETCH_TO, LIMIT_LOCATION, LIMIT_ROTATION, \
                 LIMIT_DISTANCE, CHILD_OF, FLOOR, SHRINKWRAP, ...) on an object, resolving target and \
                 subtarget names, setting influence/mute, and applying arbitrary type-specific RNA \
                 properties from props. Returns the constraint metadata plus the depsgraph-evaluated world \
                 transform so the caller can verify the effect immediately. Invalid constraint types and \
                 property names raise VALIDATION_ERROR listing the available choices; missing objects or \
                 targets raise NOT_FOUND. A name collision leaves the stack untouched and raises \
                 INVALID_STATE (use constraint.set to update instead)."
            ).into(),
            when_to_use: (
                "Use for live, non-destructive relationships (aiming, copying transforms, limits) that should \
                 survive edits to either object. Use object.transform look_at for a one-off static aim, \
                 rig.drive for value-level driver control, and anim.keyframe when the relationship must be \
                 baked into animation."
            ).into(),
            side_effects: (
                "Appends a constraint to the object's stack and changes its evaluated world transform on the \
                 next depsgraph update (and therefore renders). Child objects and downstream constraints see \
                 the new result. Does not modify either object's local transform."
            ).into(),
            cost_hint: "Cheap, plus one scene evaluation.".into(),
            params_schema: params_schema(
                json!({
                    "object": {"type": "string", "minLength": 1, "description": "Object that receives the constraint."},
                    "type": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Constraint type identifier such as TRACK_TO, DAMPED_TRACK, COPY_LOCATION, COPY_ROTATION, COPY_SCALE, COPY_TRANSFORMS, STRETCH_TO, LIMIT_LOCATION, LIMIT_ROTATION, CHILD_OF, FOLLOW_PATH, SHRINKWRAP, FLOOR or PIVOT."
                    },
                    "name": {"type": "string", "minLength": 1, "description": "Optional constraint name; defaults to Blender's generated type name, made unique with a .001-style suffix. An explicit name must be unique on the object: a duplicate is rejected with INVALID_STATE (use constraint.set to update the existing constraint)."}
                }),
                &["object", "type"]
            ),
            result_schema: constraint_result_schema(),
            examples: vec![CommandExample {
                params: json!({
                    "object": "CameraRig",
                    "type": "TRACK_TO",
                    "name": "AimAtHero",
                    "target": "HeroHead",
                    "influence": 1.0,
                    "props": {"track_axis": "TRACK_NEGATIVE_Z", "up_axis": "UP_Y"}
                }),
                note: "Aim the rig at the hero's head with a full-strength Track To constraint".into()
            }],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "constraint.set".into(),
            category: "constraint".into(),
            summary: "Change an existing constraint's target, influence, mute or type-specific properties. Use constraint.add for a new constraint.".into(),
            description: (
                "Updates a named constraint already on an object. 'target' resolves an object name and can be \
                 null or empty to clear the target; 'subtarget' sets the target bone; influence and mute \
                 control blending; props applies arbitrary constraint RNA properties (enums, numbers, \
                 booleans, object references). Only supplied keys change. Returns the updated constraint \
                 metadata plus the depsgraph-evaluated world transform of the constrained object. Missing \
                 objects, targets or constraint names raise NOT_FOUND; unknown or invalid properties raise \
                 VALIDATION_ERROR."
            ).into(),
            when_to_use: (
                "Use to retarget, soften or re-tune an existing constraint. Use constraint.add for a new one and \
                 constraint.remove to delete it; use rna.set only for properties this command does not \
                 expose."
            ).into(),
            side_effects: (
                "Mutates the constraint and the object's evaluated transform. Changing a target or influence \
                 affects every dependent child and downstream constraint."
            ).into(),
            cost_hint: "Cheap, plus one scene evaluation.".into(),
            params_schema: params_schema(
                json!({
                    "object": {"type": "string", "minLength": 1, "description": "Object that owns the constraint."},
                    "name": {"type": "string", "minLength": 1, "description": "Name of the existing constraint to update."}
                }),
                &["object", "name"]
            ),
            result_schema: constraint_result_schema(),
            examples: vec![CommandExample {
                params: json!({
                    "object": "CameraRig",
                    "name": "AimAtHero",
                    "target": "HeroBody",
                    "influence": 0.5,
                    "mute": false
                }),
                note: "Retarget the constraint and soften it to 50% influence".into()
            }],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "constraint.remove".into(),
            category: "constraint".into(),
            summary: "Remove a named constraint from an object. Use constraint.set with mute:true to disable it reversibly.".into(),
            description: (
                "Removes a constraint by name from an object. The remaining constraints keep their order and \
                 the object returns to its unconstrained transform for that slot. Returns the object name, \
                 the removed constraint name, removed=true and the number of constraints left. A missing \
                 object or constraint name raises NOT_FOUND."
            ).into(),
            when_to_use: (
                "Use to delete a constraint permanently. Use constraint.set with mute=true to disable it \
                 reversibly, or toggling influence to 0 when the stack should stay intact."
            ).into(),
            side_effects: (
                "Changes the object's evaluated transform after the next depsgraph update. Does not change the \
                 object's local transform or any other constraint."
            ).into(),
            cost_hint: "Cheap, plus one scene evaluation.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Object that owns the constraint."},
                    "bone": {"type": "string", "minLength": 1, "description": "Pose bone that owns the constraint; omit for the object's stack."},
                    "name": {"type": "string", "minLength": 1, "description": "Name of the constraint to remove."}
                },
                "required": ["object", "name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "bone": {"type": ["string", "null"]},
                    "name": {"type": "string"},
                    "removed": {"type": "boolean"},
                    "remaining": {"type": "integer", "minimum": 0, "description": "Constraints left on the object."}
                },
                "required": ["object", "name", "removed", "remaining"]
            }),
            examples: vec![CommandExample {
                params: json!({"object": "CameraRig", "name": "AimAtHero"}),
                note: "Remove the aiming constraint".into()
            }],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        }
    ]
}
