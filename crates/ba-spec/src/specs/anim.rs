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
                    "frame": {"type": "number", "description": "Frame number; subframes are allowed."},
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
            "description": "Default interpolation for keys that do not specify one."
        },
        "frame_step": {
            "type": "number",
            "minimum": 1,
            "description": "Hold each evaluated pose for this many frames by attaching (or updating) a STEPPED F-curve modifier on every touched channel. Omit for no stepping."
        },
        "frame_offset": {
            "type": "number",
            "description": "STEPPED modifier frame offset, the frame the holds are aligned to (default 1). Only used with frame_step."
        },
        "stepped_on_2s": {
            "type": "boolean",
            "deprecated": true,
            "description": "Deprecated alias for frame_step: 2 (kept for old callers; the result carries a warning). Use frame_step."
        },
        "include_all_fcurves": {
            "type": "boolean",
            "default": false,
            "description": "When false (default), each object's fcurves list includes only the F-curves touched by this call; set true to return every F-curve on the object's action."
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
                    "description": "Animatable RNA path relative to the object, for example 'location', 'rotation_euler', 'scale' or a custom property path like '[\"jaw_open\"]'."
                },
                "index": {
                    "type": "integer",
                    "description": "Array component index for scalar keys on vector paths (-1 = scalar/auto)."
                },
                "keys": {"type": "array", "minItems": 1, "items": key_item_schema()},
                "interpolation": timing_props()["interpolation"].clone(),
                "frame_step": timing_props()["frame_step"].clone(),
                "frame_offset": timing_props()["frame_offset"].clone(),
                "stepped_on_2s": timing_props()["stepped_on_2s"].clone(),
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
                    "description": "Declarative multi-object keyframing: {object_name: {data_path: keys}}. Each data path maps to a key list or to {keys, index, interpolation}.",
                    "additionalProperties": {
                        "type": "object",
                        "additionalProperties": batch_keys_schema()
                    }
                },
                "interpolation": timing_props()["interpolation"].clone(),
                "frame_step": timing_props()["frame_step"].clone(),
                "frame_offset": timing_props()["frame_offset"].clone(),
                "stepped_on_2s": timing_props()["stepped_on_2s"].clone(),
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
            summary: "Insert keyframes on one or many objects, with per-key interpolation, easing and optional stepped timing. Use object.transform or rna.set for a static pose and rig.drive for procedural motion.".into(),
            description: "Inserts keyframes for a single object/path or declaratively for many objects in one call. Supports vector paths (location, rotation_euler, scale) with either a scalar value plus 'index' or a full 2/3/4-element value list, scalar RNA paths, and custom-property paths such as '[\"jaw_open\"]'. Keys are written through Blender 5.x layered actions/channelbags, so the result reports only the F-curves touched by this call (set include_all_fcurves=true to return every F-curve on the object's action), each with its keyframe count and modifiers. Per-key interpolation and easing may be supplied; a default interpolation applies otherwise. Set frame_step=N (and optionally frame_offset) to attach a STEPPED F-curve modifier so poses hold for N frames; omit it for continuous motion. The scene's current frame is re-evaluated after insertion so no stale property values are left behind.".into(),
            when_to_use: "Use to author motion over time, including stepped (held) timing. Use rna.set or object.transform to pose the scene at a single moment with no animation; use rig.drive for a continuous procedural relationship instead of baked keys.".into(),
            side_effects: "Creates or extends an action on each object, inserts keyframes, may attach a STEPPED F-curve modifier, and re-evaluates the dependency graph. Marks the scene dirty; does not change the scene frame.".into(),
            cost_hint: "Cheap; grows with objects and keys.".into(),
            params_schema: json!({ "type": "object", "anyOf": keyframe_variants() }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "keys_inserted": {"type": "integer", "description": "Total keyframes written (vector components counted individually)."},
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
                    "frame_range": {
                        "type": ["array", "null"],
                        "items": {"type": "number"},
                        "description": "Inclusive [first, last] keyed frame, or null when nothing was keyed."
                    },
                    "stepped": {"type": "boolean", "description": "True when a STEPPED modifier was applied (frame_step given)."},
                    "frame_step": {"type": ["number", "null"], "description": "STEPPED frame step applied, or null without stepping."},
                    "frame_offset": {"type": ["number", "null"], "description": "STEPPED frame offset applied, or null without stepping."},
                    "previous_frame": {"type": "number"},
                    "warnings": {"type": "array", "items": {"type": "string"}, "description": "Non-fatal notes, for example use of a deprecated parameter."}
                },
                "required": ["keys_inserted", "objects", "frame_range", "stepped", "previous_frame"],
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
            summary: "Add, list or clear F-curve modifiers (STEPPED, NOISE, CYCLES, LIMITS, GENERATOR) on an object's existing animation channels. Use anim.keyframe to create the keys first.".into(),
            description: "Manages procedural modifiers on an object's F-curves. action='add' attaches one modifier of the requested type (STEPPED, NOISE, CYCLES, LIMITS or GENERATOR) to every matching fcurve and sets the supplied RNA properties; action='list' reports the modifiers on matching fcurves; action='clear' removes modifiers matching the optional name/type, or every modifier on matching fcurves when neither is supplied. Filtering by data_path and index narrows which fcurves are touched. The object must already be animated for add; no matching fcurve raises NOT_FOUND. Use anim.keyframe to create the underlying keys first.".into(),
            when_to_use: "Use to layer procedural variation or hold timing on already-keyed channels (for example a NOISE wobble or a STEPPED hold). Use anim.keyframe with frame_step for stepped timing at authoring time, and rig.drive for transform relationships.".into(),
            side_effects: "Adds or removes F-curve modifiers and re-evaluates the dependency graph. Marks the scene dirty.".into(),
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
                        "description": "Modifier type; required for action='add'."
                    },
                    "data_path": {
                        "type": "string",
                        "description": "Only affect fcurves with this exact data path."
                    },
                    "index": {
                        "type": "integer",
                        "description": "Only affect this array index (-1 or omitted = all)."
                    },
                    "name": {
                        "type": "string",
                        "description": "Modifier name to target for add/list/clear."
                    },
                    "props": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "F-curve modifier RNA properties to set, for example {'frame_step': 2, 'frame_offset': 1} for STEPPED or {'strength': 0.4, 'scale': 12.0, 'phase': 3.0} for NOISE."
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
                    "count": {"type": "integer", "description": "Matching fcurves (add/list) or modifiers removed (clear)."},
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
        CommandSpec {
            name: "anim.pose_eval".into(),
            category: "animation".into(),
            summary: "Evaluate the scene at a frame and return world transform, bounds and custom properties for many objects at once. Use scene.object_inspect for one object's full detail (mesh stats, drivers, F-curves).".into(),
            description: "Temporarily sets the scene frame (default: the current frame), evaluates the dependency graph, and returns for the requested objects (or every scene object when 'objects' is omitted): evaluated world location, world rotation as Euler XYZ (radians), world scale, local transform, world-space bounding box, and custom properties. The previous frame is restored unless keep_frame=true, so this is safe for inspecting animation without disturbing the session. Use it to verify stepped timing, driver or constraint effects, physics results, or procedural deformation at any frame. It does not write keyframes or change any property other than the transient frame.".into(),
            when_to_use: "Use to sample evaluated transforms and bounds at a specific frame. Use scene.inspect for a frame-independent object map, scene.object_inspect for static mesh/modifier detail, and render.preview when you need pixels rather than numbers.".into(),
            side_effects: "Sets the scene frame during evaluation, then restores the previous frame unless keep_frame=true. Re-evaluates the dependency graph. No persistent scene data is changed.".into(),
            cost_hint: "One scene evaluation; grows with the number of objects.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "frame": {"type": "number", "description": "Frame to evaluate (subframes allowed; defaults to scene.frame_current)."},
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": "Object names to evaluate; omit for every object in the scene."
                    },
                    "keep_frame": {
                        "type": "boolean",
                        "default": false,
                        "description": "Leave the scene on 'frame' instead of restoring the previous frame."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "frame": {"type": "number", "description": "Frame evaluated."},
                    "previous_frame": {"type": "number"},
                    "restored_frame": {"type": ["number", "null"]},
                    "keep_frame": {"type": "boolean"},
                    "count": {"type": "integer"},
                    "objects": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "object",
                            "properties": {
                                "type": {"type": "string"},
                                "location": {"type": "array", "items": {"type": "number"}, "description": "World-space translation in meters."},
                                "rotation_euler": {"type": "array", "items": {"type": "number"}, "description": "World-space rotation as Euler XYZ in radians."},
                                "scale": {"type": "array", "items": {"type": "number"}, "description": "World-space scale."},
                                "local_location": {"type": "array", "items": {"type": "number"}},
                                "local_rotation_euler": {"type": "array", "items": {"type": "number"}},
                                "local_scale": {"type": "array", "items": {"type": "number"}},
                                "matrix_world": {"type": "array", "items": {"type": "array"}},
                                "world_bbox": {
                                    "type": ["object", "null"],
                                    "properties": {
                                        "min": {"type": "array", "items": {"type": "number"}},
                                        "max": {"type": "array", "items": {"type": "number"}},
                                        "center": {"type": "array", "items": {"type": "number"}},
                                        "dimensions": {"type": "array", "items": {"type": "number"}}
                                    },
                                    "required": ["min", "max", "center", "dimensions"],
                                    "additionalProperties": false
                                },
                                "custom_props": {"type": "object"}
                            },
                            "required": ["type", "location", "rotation_euler", "scale", "custom_props"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["frame", "previous_frame", "count", "objects"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"frame": 12}),
                    note: "Evaluate every object at frame 12 and restore the frame".into()
                },
                CommandExample {
                    params: json!({"frame": 7, "objects": ["HeroHead"], "keep_frame": true}),
                    note: "Inspect one object and stay on frame 7".into()
                }
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
