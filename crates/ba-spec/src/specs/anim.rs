//! Animation command specs: keyframes (Blender 5.x layered actions), F-curve modifiers,
//! and dependency-graph pose evaluation.
//!
//! Handler contract (RS-09): keyframes are written into layered actions/channelbags,
//! not the removed legacy `action.fcurves` API; every returned fcurve reports
//! `data_path`, `index`, `keyframe_count` and any modifiers.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// Interpolation identifiers accepted per keyframe in Blender 5.x.
const INTERPOLATIONS: &[&str] = &[
    "CONSTANT", "LINEAR", "BEZIER", "SINE", "QUAD", "CUBIC", "QUART", "QUINT", "EXPO", "CIRC",
    "BACK", "BOUNCE", "ELASTIC",
];

/// Easing identifiers accepted per keyframe.
const EASINGS: &[&str] = &["AUTO", "EASE_IN", "EASE_OUT", "EASE_IN_OUT"];

/// One keyframe: [frame, value, interpolation?, easing?] or an equivalent object.
fn key_item_schema() -> Value {
    json!({
        "description": "Keyframe tuple [frame, value, interpolation?, easing?] or an object {frame, value, interpolation, easing}. 'value' is a number for a scalar path/component or a list (for example 3 floats) for vector paths such as location, rotation_euler and scale.",
        "anyOf": [
            {
                "type": "array",
                "minItems": 2,
                "maxItems": 4
            },
            {
                "type": "object",
                "properties": {
                    "frame": {"type": "number", "description": "Frame number; subframes allowed."},
                    "value": {
                        "description": "Scalar or vector value at this frame."
                    },
                    "interpolation": {"type": "string", "enum": INTERPOLATIONS},
                    "easing": {"type": "string", "enum": EASINGS}
                },
                "required": ["frame", "value"],
                "additionalProperties": false
            }
        ]
    })
}

/// One data path's key list, optionally with its own index and interpolation.
fn batch_keys_schema() -> Value {
    json!({
        "anyOf": [
            {"type": "array", "minItems": 1, "items": key_item_schema()},
            {
                "type": "object",
                "properties": {
                    "keys": {"type": "array", "minItems": 1, "items": key_item_schema()},
                    "index": {"type": "integer"},
                    "interpolation": {"type": "string", "enum": INTERPOLATIONS}
                },
                "required": ["keys"],
                "additionalProperties": false
            }
        ]
    })
}

/// Shared timing options for both keyframe variants.
fn timing_props() -> Value {
    json!({
        "interpolation": {
            "type": "string",
            "enum": INTERPOLATIONS,
            "default": "BEZIER",
            "description": "Interpolation for keys that do not specify their own."
        },
        "frame_step": {
            "type": "number",
            "minimum": 1,
            "description": "Hold duration of each evaluated pose, in frames, by attaching or updating a STEPPED F-curve modifier on every touched channel."
        },
        "frame_offset": {
            "type": "number",
            "default": 1, "description": "Frame the STEPPED holds are aligned to; only used with frame_step."
        },
        "include_all_fcurves": {
            "type": "boolean",
            "default": false,
            "description": "true: each object's fcurves list includes every F-curve on the object's action. false: only the F-curves touched by this call."
        }
    })
}

fn keyframe_variants() -> Value {
    json!([
        {
            "type": "object",
            "properties": {
                "object": {"type": "string", "minLength": 1, "description": "Target object name."},
                "data_path": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Animatable RNA path relative to the object."
                },
                "index": {
                    "type": "integer",
                    "description": "Array component index for scalar keys on vector paths; -1 means scalar/auto."
                },
                "keys": {"type": "array", "minItems": 1, "items": key_item_schema()},
                "interpolation": timing_props()["interpolation"].clone(),
                "frame_step": timing_props()["frame_step"].clone(),
                "frame_offset": timing_props()["frame_offset"].clone(),
                "include_all_fcurves": timing_props()["include_all_fcurves"].clone()
            },
            "required": ["object", "data_path", "keys"],
            "additionalProperties": false
        },
        {
            "type": "object",
            "properties": {
                "batch": {
                    "type": "object",
                    "description": "Multi-object keyframing as {object_name: {data_path: keys}}, where each data path maps to a key list or to {keys, index, interpolation}.",
                    "additionalProperties": {
                        "type": "object",
                        "additionalProperties": batch_keys_schema()
                    }
                },
                "interpolation": timing_props()["interpolation"].clone(),
                "frame_step": timing_props()["frame_step"].clone(),
                "frame_offset": timing_props()["frame_offset"].clone(),
                "include_all_fcurves": timing_props()["include_all_fcurves"].clone()
            },
            "required": ["batch"],
            "additionalProperties": false
        }
    ])
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "anim.keyframe".into(),
            category: "animation".into(),
            summary: "Insert keyframes on one or many objects with per-key interpolation, easing and optional stepped timing. Use rna.set or object.transform for a static pose, rig.drive for procedural motion.".into(),
            description: "Accepts object+data_path+keys, or batch; not both.\nVector paths (location, rotation_euler, scale) take a scalar value plus index, or a full 2/3/4-element value list.\nCustom-property paths take the form [\"jaw_open\"].\nKeys are written through layered actions/channelbags.".into(),
            side_effects: "Creates or extends an action on each object, inserts keyframes, may attach a STEPPED F-curve modifier, re-evaluates the dependency graph, marks the scene dirty; the scene frame is unchanged.".into(),
            cost_hint: "Grows with objects and keys.".into(),
            params_schema: json!({ "type": "object", "anyOf": keyframe_variants() }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "keys_inserted": {"type": "integer", "description": "Vector components counted individually."},
                    "objects": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "keys_inserted": {"type": "integer"},
                                "layered_action": {"type": "boolean"},
                                "fcurves": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "data_path": {"type": "string"},
                                            "index": {"type": "integer"},
                                            "keyframe_count": {"type": "integer"},
                                            "modifiers": {
                                                "type": "array",
                                                "items": {
                                                    "type": "object",
                                                    "properties": {
                                                        "name": {"type": "string"},
                                                        "type": {"type": "string"},
                                                        "mute": {"type": "boolean"},
                                                        "influence": {"type": "number"},
                                                        "props": {"type": "object"}
                                                    },
                                                    "required": ["name", "type"],
                                                    "additionalProperties": false
                                                }
                                            }
                                        },
                                        "required": ["data_path", "index", "keyframe_count"],
                                        "additionalProperties": false
                                    }
                                }
                            },
                            "required": ["name", "fcurves"],
                            "additionalProperties": false
                        }
                    },
                    "frame_start": {"type": ["number", "null"], "description": "First keyed frame; null when nothing was keyed."},
                    "frame_end": {"type": ["number", "null"], "description": "Last keyed frame; null when nothing was keyed."},
                    "stepped": {"type": "boolean", "description": "True when a STEPPED modifier was applied."},
                    "frame_step": {"type": ["number", "null"], "description": "STEPPED step applied; null without stepping."},
                    "frame_offset": {"type": ["number", "null"], "description": "STEPPED offset applied; null without stepping."},
                    "previous_frame": {"type": "number"},
                },
                "required": ["keys_inserted", "objects", "frame_start", "frame_end", "stepped", "previous_frame"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "object": "HeroHead",
                        "data_path": "rotation_euler",
                        "index": 0,
                        "keys": [[1, 0.0], [12, 0.35, "BEZIER"], [24, 0.0]],
                        "frame_step": 2
                    }),
                    note: "Nod an object across 24 frames, holding each pose for 2 frames".into()
                },
                CommandExample {
                    params: json!({
                        "object": "HeroHead",
                        "data_path": "[\"jaw_open\"]",
                        "keys": [[1, 0.0, "LINEAR"], [9, 0.8], [17, 0.1]]
                    }),
                    note: "Animate a custom-property control".into()
                },
                CommandExample {
                    params: json!({
                        "batch": {
                            "HeroHead": {
                                "location": [[1, [0, 0, 0]], [24, [0, 0, 0.5]]],
                                "rotation_euler": [[1, [0, 0, 0]], [24, [0, 0, 0.5]]],
                                "[\"jaw_open\"]": [[1, 0.0], [24, 1.0]]
                            },
                            "Camera": {"location": [[1, [0, -5, 1.5]], [24, [0, -4, 1.5]]]}
                        },
                        "interpolation": "LINEAR"
                    }),
                    note: "Batch-key several objects in one call".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "anim.fmodifier".into(),
            category: "animation".into(),
            summary: "Adds, lists or clears F-curve modifiers on an object's existing animation channels. Use anim.keyframe to create the keys first.".into(),
            description: "add: attaches one modifier to every matching fcurve and sets props.\nclear: removes modifiers matching name/type, or all modifiers on matching fcurves when neither is given.\nObject must already be animated for add; no matching fcurve raises NOT_FOUND.\nUse rig.drive for transform relationships.".into(),
            side_effects: "Adds or removes F-curve modifiers, re-evaluates the dependency graph and marks the scene dirty.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Object whose F-curves are modified."},
                    "action": {
                        "type": "string",
                        "enum": ["add", "list", "clear"],
                        "default": "list",
                        "description": "Operation to perform."
                    },
                    "type": {
                        "type": "string",
                        "enum": ["STEPPED", "NOISE", "CYCLES", "LIMITS", "GENERATOR"],
                        "description": "Modifier type; required for action='add', optional filter for clear."
                    },
                    "data_path": {
                        "type": "string",
                        "description": "Only affect fcurves with this exact data path."
                    },
                    "index": {
                        "type": "integer",
                        "description": "Only affect this array index; -1 or omitted affects all indices."
                    },
                    "name": {
                        "type": "string",
                        "description": "Modifier name to target."
                    },
                    "props": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "F-curve modifier RNA properties to set, e.g. {'frame_step': 2, 'frame_offset': 1} for STEPPED, {'strength': 0.4, 'scale': 12.0, 'phase': 3.0} for NOISE."
                    }
                },
                "required": ["object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "action": {"type": "string"},
                    "count": {"type": "integer", "description": "Matching fcurves for add/list, modifiers removed for clear."},
                    "removed": {"type": "integer"},
                    "fcurves": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "data_path": {"type": "string"},
                                "index": {"type": "integer"},
                                "keyframe_count": {"type": "integer"},
                                "modifiers": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "name": {"type": "string"},
                                            "type": {"type": "string"},
                                            "mute": {"type": "boolean"},
                                            "influence": {"type": "number"},
                                            "props": {"type": "object"}
                                        },
                                        "required": ["name", "type"],
                                        "additionalProperties": false
                                    }
                                }
                            },
                            "required": ["data_path", "index", "keyframe_count", "modifiers"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["object", "action", "count", "fcurves"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "object": "HeroHead",
                        "action": "add",
                        "type": "STEPPED",
                        "props": {"frame_step": 2, "frame_offset": 1}
                    }),
                    note: "Force every channel onto twos".into()
                },
                CommandExample {
                    params: json!({
                        "object": "HeroHead",
                        "action": "add",
                        "type": "NOISE",
                        "data_path": "location",
                        "index": 2,
                        "props": {"strength": 0.15, "scale": 8.0}
                    }),
                    note: "Add subtle vertical noise to the Z-location fcurve".into()
                },
                CommandExample {
                    params: json!({"object": "HeroHead", "action": "clear", "type": "NOISE"}),
                    note: "Remove every NOISE modifier".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
