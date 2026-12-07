use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Map, Value, json};

fn evaluated_schema() -> Value {
    json!({
        "type": "object",
        "description": "Depsgraph-evaluated world transform after the change.",
        "properties": {
            "location": {
                "type": "array",
                "items": {"type": "number"},
                "description": "World-space translation [x, y, z] in metres."
            },
            "rotation_euler": {
                "type": "array",
                "items": {"type": "number"},
                "description": "World-space XYZ Euler rotation in radians."
            },
            "matrix_world": {
                "type": "array",
                "items": {"type": "array", "items": {"type": "number"}},
                "description": "4x4 world matrix as nested rows."
            }
        },
        "required": ["location", "rotation_euler", "matrix_world"]
    })
}

fn constraint_result_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "object": {"type": "string"},
            "bone": {"type": ["string", "null"], "description": "Pose bone that owns the constraint, or null for the object."},
            "pole_target": {"type": ["string", "null"], "description": "IK pole target object; null for non-IK constraints."},
            "pole_subtarget": {"type": "string", "description": "Empty when unused."},
            "name": {"type": "string"},
            "type": {"type": "string", "description": "Constraint type identifier, e.g. TRACK_TO."},
            "target": {"type": ["string", "null"], "description": "Null when the constraint has no target."},
            "subtarget": {"type": "string", "description": "Target bone or sub-data name; empty when unused."},
            "influence": {"type": "number"},
            "mute": {"type": "boolean"},
            "index": {"type": "integer", "minimum": 0, "description": "Position in the object's constraint stack."},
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
            "description": "Pose bone of the armature object that owns the constraint; omit for the object's own stack."
        },
        "pole_target": {
            "type": ["string", "null"],
            "description": "IK only: pole target object; an armature for a pole bone. null clears."
        },
        "pole_subtarget": {
            "type": "string",
            "description": "IK only: pole target bone."
        },
        "target": {
            "type": ["string", "null"],
            "description": "Target object name; null or empty string clears the target."
        },
        "subtarget": {
            "type": "string",
            "description": "Target bone or sub-data name (armatures, curves). Empty string clears it."
        },
        "influence": {
            "type": "number",
            "minimum": 0,
            "maximum": 1,
            "description": "Blend factor: 0 = unconstrained result, 1 = full constraint."
        },
        "mute": {
            "type": "boolean",
            "description": "Disable the constraint without removing it."
        },
        "props": {
            "type": "object",
            "description": "Constraint RNA properties keyed by name, e.g. {track_axis: 'TRACK_NEGATIVE_Z', up_axis: 'UP_Y'} for TRACK_TO, {use_min_x: true, min_x: 1.5} for LIMIT_LOCATION. Datablock-valued properties (objects, actions, ...) take a name."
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
            summary: "Adds an object or pose-bone constraint, optionally targeted, for a live relationship (track, copy, limit). Use object.transform look_at for a one-off aim.".into(),
            description: "Resolves target/subtarget names, sets influence/mute, then applies props.\nErrors: unknown type or prop name -> VALIDATION_ERROR listing valid choices; missing object or target -> NOT_FOUND; duplicate name -> INVALID_STATE with the stack untouched.\nUse constraint.set to change an existing constraint, rig.drive for driver control, and keys written in script.run to bake the relationship.".into(),
            side_effects: "Appends a constraint to the object's or bone's stack, changing the evaluated world transform of it and its children; local transforms unchanged.".into(),
            cost_hint: "Cheap, plus one scene evaluation.".into(),
            params_schema: params_schema(
                json!({
                    "object": {"type": "string", "minLength": 1, "description": "Object that receives the constraint."},
                    "type": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Constraint type identifier, e.g. TRACK_TO, DAMPED_TRACK, COPY_TRANSFORMS, STRETCH_TO, LIMIT_ROTATION, CHILD_OF, FOLLOW_PATH, SHRINKWRAP, FLOOR, PIVOT."
                    },
                    "name": {"type": "string", "minLength": 1, "description": "Constraint name; must be unique on the object. Defaults to Blender's generated type name with a .001-style suffix."}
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
            summary: "Updates target, influence, mute or type-specific properties of an existing constraint. Use constraint.add to create one, constraint.remove to delete it.".into(),
            description: "Only supplied keys change.\nMissing object, target or constraint name raises NOT_FOUND; unknown or invalid property raises VALIDATION_ERROR.\nUse rna.set for properties this command does not expose.".into(),
            side_effects: "Mutates the constraint and the evaluated transform of the object and every dependent child and downstream constraint.".into(),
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
            summary: "Removes a named constraint from an object or pose bone stack. Use constraint.set with mute:true to disable it reversibly.".into(),
            description: "Remaining constraints keep their order. Missing object or constraint name raises NOT_FOUND.".into(),
            side_effects: "Changes the object's evaluated transform after the next depsgraph update; local transform and other constraints are untouched.".into(),
            cost_hint: "Cheap, plus one scene evaluation.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Object that owns the constraint."},
                    "bone": {"type": "string", "minLength": 1, "description": "Pose bone that owns the constraint; omit for the object's own stack."},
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
                    "remaining": {"type": "integer", "minimum": 0, "description": "Constraints left on the stack."}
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
