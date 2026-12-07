//! Physics and simulation bake specs.
//!
//! Handler contract: bake each distinct point cache the request selects once, scoped to the
//! requested frame range, and report its owners and timings. Orchestration and validation
//! stay in Rust; the bake itself runs through the shim's `ba_bake_op_json`.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// Simulation families that own a bakeable cache.
const BAKE_KINDS: &[&str] = &[
    "AUTO",
    "POINT_CACHE",
    "RIGIDBODY",
    "CLOTH",
    "FLUID",
    "PARTICLE",
    "GEONODES",
];

fn kind_schema() -> Value {
    json!({
        "type": "string",
        "enum": BAKE_KINDS,
        "default": "AUTO",
        "description": "Simulation family. AUTO: every simulation the objects own. POINT_CACHE: any bakeable point cache. RIGIDBODY: the scene rigid-body world. CLOTH, PARTICLE: per-object simulations. FLUID: fluid domains (flow and effector objects bake through their domain; INVALID_STATE without one). GEONODES: geometry-nodes simulation zones."
    })
}

fn baked_item_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "object": {"type": "string", "description": "First owner of the cache."},
            "objects": {"type": "array", "items": {"type": "string"}, "description": "Every object this cache belongs to: the rigid-body world is one scene-level cache shared by all its bodies."},
            "kind": {"type": "string", "enum": BAKE_KINDS},
            "frame_start": {"type": "integer"},
            "frame_end": {"type": "integer"},
            "frame_count": {"type": "integer", "description": "Cached frames: (frame_end - frame_start) / frame_step + 1 for point caches; FLUID and GEONODES simulations cache every frame of the range (frame_step does not apply)."},
            "elapsed_ms": {"type": "number", "description": "Bake wall time for this object/cache in milliseconds."}
        },
        "required": ["object", "objects", "kind", "frame_start", "frame_end", "frame_count", "elapsed_ms"],
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "bake.physics".into(),
            category: "bake".into(),
            summary: "Bake rigid-body, cloth, fluid, particle and geometry-nodes simulations over a frame range so playback and renders are deterministic. Use bake.clear to free the caches.".into(),
            description: "Runs Blender's simulation bake for the requested objects and frame range: rigid-body world, cloth, fluid, particle systems, generic point caches and geometry-nodes simulation zones. The baked state is stored in Blender's point cache so playback, evaluation and rendering are deterministic and fast afterwards. With kind=AUTO each selected object is baked through every simulation it actually owns; specify a kind to bake only that family. Frame start/end default to the scene frame range, and frame_step controls cache sampling (1 = every frame). Existing caches for the same object and kind are cleared first when overwrite=true, which is the safe default because stale caches otherwise shadow the new bake. The rigid-body world is one scene-level cache shared by every body in it: it is baked once and the baked row lists its owners in objects. to_keyframes additionally turns the baked rigid-body motion into location/rotation keys and removes those bodies. Baking can take seconds to minutes; it is the expensive precursor to stable physics renders.".into(),
            when_to_use: "Use before rendering any scene that depends on simulation (rigid bodies, cloth, fluid, particles, geonodes sim zones) so every frame is deterministic. Use bake.clear to free caches, and scene.object_inspect with objects/frames to inspect results without rendering.".into(),
            side_effects: "Runs the simulation and writes point-cache files (usually next to the .blend or under the Blender cache directory), may clear prior caches, evaluates the dependency graph, and marks the scene dirty. The session blocks for the duration of the bake.".into(),
            cost_hint: "Expensive: grows with frame count, substeps and simulation complexity; consider background:true.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": "Object names to bake. Omit or pass an empty array to bake every simulation-bearing object in the scene."
                    },
                    "kind": kind_schema(),
                    "frame_start": {"type": "integer", "description": "First baked frame (defaults to scene.frame_start)."},
                    "frame_end": {"type": "integer", "description": "Last baked frame (defaults to scene.frame_end)."},
                    "frame_step": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 1, "description": "Cache sampling step in frames."},
                    "overwrite": {
                        "type": "boolean",
                        "default": true,
                        "description": "Clear an existing cache for the same object/kind before baking."
                    },
                    "to_keyframes": {
                        "type": "boolean",
                        "default": false,
                        "description": "kind=RIGIDBODY only: after baking, write the motion of the ACTIVE bodies as LINEAR location/rotation keys (one key per sampled frame, in each object's rotation mode and parent space) and remove those rigid bodies, so the keys drive the objects. PASSIVE bodies keep their own animation. VALIDATION_ERROR with another kind, INVALID_STATE without an ACTIVE body."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "count": {"type": "integer", "minimum": 0, "description": "Caches baked by this call (rows in baked)."},
                    "baked": {"type": "array", "items": baked_item_schema(), "description": "One row per baked point cache, fluid domain or geometry-nodes simulation, each over the requested frame range."},
                    "skipped": {
                        "type": "array",
                        "description": "Caches left as they were: already baked and overwrite=false.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "object": {"type": "string"},
                                "kind": {"type": "string", "enum": BAKE_KINDS},
                                "reason": {"type": "string", "enum": ["already_baked"]}
                            },
                            "required": ["object", "kind", "reason"],
                            "additionalProperties": false
                        }
                    },
                    "errors": {"type": "array", "items": {"type": "string"}, "description": "Caches that matched but did not bake. When nothing baked or was skipped and this is non-empty, the call fails with BLENDER_ERROR instead."},
                    "frame_start": {"type": "integer", "description": "First frame of the requested range."},
                    "frame_end": {"type": "integer", "description": "Last frame of the requested range (inclusive)."},
                    "frame_step": {"type": "integer", "minimum": 1, "description": "Cache sampling step that was used."},
                    "total_frames": {"type": "integer", "minimum": 0, "description": "Sum of frame_count over baked rows."},
                    "elapsed_ms": {"type": "number", "minimum": 0},
                    "types": {"type": "array", "items": {"type": "string"}, "description": "Simulation families the kind selected (lowercase internal names)."},
                    "requested_objects": {"type": "array", "items": {"type": "string"}, "description": "Object filter from the request; empty means every object."},
                    "keys_inserted": {"type": "integer", "minimum": 0, "description": "Keys written by to_keyframes."},
                    "keyed_frames": {"type": "integer", "minimum": 0, "description": "Frames sampled by to_keyframes."},
                    "keyed": {
                        "type": "array",
                        "description": "One row per object keyed by to_keyframes.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "object": {"type": "string"},
                                "rotation_mode": {"type": "string"},
                                "channels": {"type": "integer", "minimum": 0, "description": "F-curves written: 3 location + 3 or 4 rotation components."},
                                "keys": {"type": "integer", "minimum": 0}
                            },
                            "required": ["object", "rotation_mode", "channels", "keys"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["count", "baked", "skipped", "errors", "frame_start", "frame_end", "frame_step", "total_frames", "elapsed_ms", "types", "requested_objects"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"objects": ["HeroCloth"], "kind": "CLOTH", "frame_start": 1, "frame_end": 48}),
                    note: "Bake 48 frames of cloth on one garment".into()
                },
                CommandExample {
                    params: json!({"kind": "RIGIDBODY"}),
                    note: "Bake the whole rigid-body world across the scene range".into()
                },
                CommandExample {
                    params: json!({"objects": ["Debris"], "kind": "GEONODES", "frame_start": 1, "frame_end": 96, "frame_step": 2}),
                    note: "Bake a geometry-nodes simulation every other frame".into()
                },
                CommandExample {
                    params: json!({"kind": "RIGIDBODY", "frame_start": 1, "frame_end": 48, "to_keyframes": true}),
                    note: "Bake the rigid-body world to location/rotation keys and remove the bodies".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "bake.clear".into(),
            category: "bake".into(),
            summary: "Free baked simulation caches for given objects or the whole scene. Use it before re-baking with bake.physics after changing simulation settings.".into(),
            description: "Frees Blender point caches previously written by bake.physics: rigid-body world, cloth, fluid, particle systems, generic point caches and geometry-nodes simulation zones. Filter by object names and/or simulation kind, or pass all=true to free every bakeable cache in the scene. Clearing is idempotent: objects without a cache are reported as skipped and do not fail the call. Use this to reclaim disk space, force a clean rebake, or avoid a stale simulation after editing physics settings.".into(),
            when_to_use: "Use to discard baked simulation data after changing physics parameters or before a fresh bake.physics, and to reclaim disk space in a long session. Use snapshot.save if you may need the baked state again.".into(),
            side_effects: "Deletes point-cache files/state and sets the affected simulations to unbaked; they will re-evaluate live (slow) until baked again. Marks the scene dirty.".into(),
            cost_hint: "Cheap, plus deleting cache files.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "description": "Object names whose caches are freed. Omit to match every object."
                    },
                    "kind": kind_schema(),
                    "all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Free every bakeable cache in the scene, ignoring objects and kind."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "caches": {
                        "type": "array",
                        "description": "One row per point cache that was cleared.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "object": {"type": "string", "description": "First owner of the cache."},
                                "objects": {"type": "array", "items": {"type": "string"}, "description": "Every object this cache belongs to."},
                                "type": {"type": "integer", "description": "Blender PTCacheID type id."},
                                "cleared": {"type": "boolean"}
                            },
                            "required": ["object", "type", "cleared"],
                            "additionalProperties": false
                        }
                    },
                    "cleared_count": {"type": "integer", "minimum": 0, "description": "Point caches cleared, including fluid domain and geometry-nodes simulation caches."},
                    "remaining_baked_point_caches": {"type": "integer", "minimum": 0, "description": "Baked point caches left after the call (0 for a complete clear)."},
                    "error_count": {"type": "integer", "minimum": 0},
                    "errors": {"type": "array", "items": {"type": "string"}},
                    "types": {"type": "array", "items": {"type": "string"}, "description": "Simulation families that were cleared."},
                    "requested_objects": {"type": "array", "items": {"type": "string"}, "description": "Object filter from the request; empty means every object."},
                    "elapsed_ms": {"type": "number", "minimum": 0}
                },
                "required": ["caches", "cleared_count", "remaining_baked_point_caches", "error_count", "errors", "types", "requested_objects", "elapsed_ms"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"objects": ["HeroCloth"], "kind": "CLOTH"}),
                    note: "Free one cloth cache before rebaking".into()
                },
                CommandExample {
                    params: json!({"all": true}),
                    note: "Free every simulation cache in the scene".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
