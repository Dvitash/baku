use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn vec3() -> Value {
    json!({"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3})
}

fn material_slots() -> Value {
    json!({
        "type": "array",
        "description": "Material name per slot (null for an empty slot), in slot order.",
        "items": {"type": ["string", "null"]}
    })
}

fn world_bbox() -> Value {
    json!({
        "type": "object",
        "description": "Evaluated world-space axis-aligned bounding box.",
        "properties": {
            "min": vec3(),
            "max": vec3(),
            "center": vec3(),
            "dimensions": vec3(),
            "corners": {
                "type": "array",
                "description": "The eight world-space bounding-box corners.",
                "items": vec3(),
                "minItems": 8,
                "maxItems": 8
            }
        },
        "required": ["min", "max", "center", "dimensions", "corners"]
    })
}

fn object_summary() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string", "description": "Blender object type: MESH, LIGHT, CAMERA, EMPTY, CURVE, ARMATURE, ..."},
            "location": vec3(),
            "rotation_euler": vec3(),
            "scale": vec3(),
            "parent": {"type": ["string", "null"]},
            "hide_render": {"type": "boolean"},
            "modifiers": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "type": {"type": "string"}
                    },
                    "required": ["name", "type"]
                }
            },
            "constraints": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "type": {"type": "string"}
                    },
                    "required": ["name", "type"]
                }
            },
            "materials": material_slots(),
            "custom_props": {
                "type": "object",
                "description": "Custom ID properties as raw JSON-serializable values.",
                "additionalProperties": true
            },
            "world_bbox": {
                "anyOf": [world_bbox(), {"type": "null"}],
                "description": "Present only when include_bounds=true; null otherwise."
            }
        },
        "required": ["name", "type", "location", "rotation_euler", "scale", "parent", "hide_render", "modifiers", "constraints", "materials", "custom_props"]
    })
}

/// Object row of scene.inspect compact=true: the C scene summary, with counts instead of
/// the render visibility, modifier, constraint and material detail of a full row.
fn compact_object_summary() -> Value {
    let full = object_summary();
    let mut props = serde_json::Map::new();
    for key in [
        "name",
        "type",
        "location",
        "rotation_euler",
        "scale",
        "parent",
        "custom_props",
        "world_bbox",
    ] {
        props.insert(key.into(), full["properties"][key].clone());
    }
    props.insert("modifiers_count".into(), json!({"type": "integer"}));
    props.insert("drivers_count".into(), json!({"type": "integer"}));
    json!({
        "type": "object",
        "properties": props,
        "required": ["name", "type", "location", "rotation_euler", "scale", "parent", "modifiers_count", "drivers_count", "custom_props"]
    })
}

/// Object row of a compact scene.inspect: a full row without its unset and default fields.
fn compact_row() -> Value {
    let mut row = object_summary();
    row["required"] = json!(["name", "type"]);
    row
}

fn custom_prop_detail() -> Value {
    json!({
        "type": "object",
        "properties": {
            "value": {"description": "Current JSON-serializable value."},
            "min": {"type": ["number", "null"]},
            "max": {"type": ["number", "null"]},
            "soft_min": {"type": ["number", "null"]},
            "soft_max": {"type": ["number", "null"]},
            "default": {"description": "UI default value when one is registered."},
            "subtype": {"type": ["string", "null"]},
            "description": {"type": ["string", "null"]},
            "step": {"type": ["number", "null"]},
            "precision": {"type": ["integer", "null"]}
        },
        "required": ["value"]
    })
}

fn driver_variable() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string", "description": "SINGLE_PROP, TRANSFORMS, LOC_DIFF, ROTATION_DIFF or CONTEXT_PROP."},
            "targets": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id_type": {"type": "string"},
                        "id": {"type": ["string", "null"]},
                        "data_path": {"type": "string", "description": "SINGLE_PROP and CONTEXT_PROP."},
                        "bone_target": {"type": "string", "description": "TRANSFORMS, LOC_DIFF and ROTATION_DIFF; empty for the object itself."},
                        "transform_type": {"type": "string", "description": "TRANSFORMS."},
                        "transform_space": {"type": "string", "description": "TRANSFORMS and LOC_DIFF."},
                        "rotation_mode": {"type": "string", "description": "TRANSFORMS rotation channels."},
                        "context_property": {"type": "string", "description": "CONTEXT_PROP."},
                        "is_valid": {"type": "boolean", "description": "False when Blender could not resolve the target on the last evaluation."}
                    },
                    "required": ["id_type", "id", "is_valid"]
                }
            },
            "is_valid": {"type": "boolean", "description": "False when the variable is set up wrongly or its name is not a valid identifier."}
        },
        "required": ["name", "type", "targets", "is_valid"]
    })
}

fn driver_summary() -> Value {
    json!({
        "type": "object",
        "properties": {
            "source": {"type": "string", "description": "object, data or shape_keys."},
            "data_path": {"type": "string"},
            "index": {"type": "integer"},
            "rna_path": {"type": "string", "description": "rna.get / rna.set path of the driver, e.g. objects[\"Crate\"].animation_data.drivers[0]; append .driver.expression or .driver.variables[0].targets[0].data_path to read or repair one setting."},
            "expression": {"type": "string", "description": "Simple expression or Python expression source."},
            "is_simple_expression": {"type": "boolean", "description": "True when the expression is evaluated natively without Python."},
            "is_valid": {"type": "boolean"},
            "variables": {"type": "array", "items": driver_variable()}
        },
        "required": ["source", "data_path", "index", "rna_path", "expression", "is_simple_expression", "is_valid", "variables"]
    })
}

fn fcurve_summary() -> Value {
    json!({
        "type": "object",
        "properties": {
            "data_path": {"type": "string"},
            "index": {"type": "integer"},
            "keyframe_count": {"type": "integer"},
            "modifiers": {
                "type": "array",
                "description": "F-curve modifiers such as STEPPED, NOISE, CYCLES or LIMITS.",
                "items": {
                    "type": "object",
                    "properties": {
                        "type": {"type": "string"},
                        "mute": {"type": "boolean"},
                        "frame_step": {"type": "number"},
                        "frame_offset": {"type": "number"},
                        "strength": {"type": "number"},
                        "scale": {"type": "number"},
                        "phase": {"type": "number"}
                    },
                    "required": ["type"]
                }
            }
        },
        "required": ["data_path", "index", "keyframe_count", "modifiers"]
    })
}

fn issue() -> Value {
    json!({
        "type": "object",
        "properties": {
            "severity": {"type": "string", "enum": ["error", "warning", "info"], "description": "error makes ok false; warning and info never do. info is a plain fact about the scene (zero_scale, no_material) that is often intentional."},
            "code": {
                "type": "string",
                "description": "Machine-readable check code: missing_camera, non_simple_driver, invalid_driver, dependency_cycle, zero_energy_light, empty_mesh, missing_image, no_material, invalid_resolution, invalid_samples, zero_scale, compositor_unbound, compositor_disabled."
            },
            "object": {"type": ["string", "null"], "description": "Offending object or datablock name; null for scene-level issues."},
            "message": {"type": "string"},
            "fix_hint": {"type": "string", "description": "The command that repairs the issue in place, when there is one (invalid_driver: rna.set on the exact driver/variable/target path)."},
            "fix": {
                "type": "object",
                "description": "fix_hint as a ready-to-send command and params object (send params as-is with --json or as the MCP tool's arguments). A value in <angle brackets> is a placeholder to replace; otherwise it is derived (e.g. the nearest property name on the driver target that resolves).",
                "properties": {
                    "command": {"type": "string"},
                    "params": {"type": "object"},
                    "cli": {"type": "string", "description": "The same call as one shell-quoted ba CLI line. CLI only: MCP results leave it out."}
                },
                "required": ["command", "params"],
                "additionalProperties": false
            }
        },
        "required": ["severity", "code", "object", "message"]
    })
}

/// One object's row of scene.object_inspect's objects/frames form.
fn evaluated_row() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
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
            "custom_props": {"type": "object"},
            "bones": {
                "type": "array",
                "description": "bones=true, armatures: every pose bone in world space.",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "head": {"type": "array", "items": {"type": "number"}},
                        "tail": {"type": "array", "items": {"type": "number"}},
                        "matrix_world": {"type": "array", "items": {"type": "array"}}
                    },
                    "required": ["name", "head", "tail", "matrix_world"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["name", "type", "location", "rotation_euler", "scale", "custom_props"],
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    let inspect_schema = json!({
        "type": "object",
        "properties": {
            "compact": {
                "type": "boolean",
                "default": false,
                "description": "Return a lightweight summary (counts instead of full modifier/constraint arrays)."
            },
            "type_filter": {
                "anyOf": [
                    {"type": "string"},
                    {"type": "array", "items": {"type": "string"}, "minItems": 1}
                ],
                "description": "Only include objects of these Blender types (MESH, LIGHT, CAMERA, EMPTY, CURVE, ...). Case-insensitive; accepts one type or a list."
            },
            "name_prefix": {"type": "string", "description": "Only include objects whose name starts with this prefix."},
            "limit": {"type": "integer", "minimum": 0, "description": "Maximum number of objects to return after filtering (0 returns none)."},
            "include_bounds": {"type": "boolean", "default": false, "description": "Evaluate the depsgraph and include each object's world_bbox (min/max/center/dimensions and eight corners)."},
            "detail": crate::detail_param("the result has no collections and materials lists and no unset camera or world, rows leave out unset and default fields (parent, render and viewport visibility, empty modifier, constraint, material and custom property lists, zero location and rotation, unit scale), and without a limit at most 100 rows are listed (objects_omitted counts the rest).")
        },
        "additionalProperties": false
    });

    vec![
        CommandSpec {
            name: "scene.inspect".into(),
            category: "scene".into(),
            summary: "Return an overview of the scene and every object (type, transform, parent, modifiers, materials; bounds optional). Use it first to find names; scene.object_inspect for one object in depth.".into(),
            description: "Reads bpy.data without changing it. Returns render settings (engine, resolution, samples, frames, FPS), active camera and world, collections, material names, and one summary row per object: type, local transform, parent, render visibility, modifiers, constraints, material slots and custom properties. By default the result is compact (see detail); detail: true gives every field of every row. Optional filters narrow the object list by type, name prefix and count. include_bounds=true adds depsgraph-evaluated world-space bounding boxes for the returned objects.".into(),
            when_to_use: "Use first when you need a map of the scene or to find object names before editing. Use scene.object_inspect for one object's deep detail (drivers, fcurves, mesh stats, exact bounds); use scene.validate to find health problems rather than to describe content; use snapshot.diff to see changes against a baseline.".into(),
            side_effects: "None. include_bounds=true forces a depsgraph evaluation but does not persist anything.".into(),
            cost_hint: "Cheap; include_bounds:true adds an evaluation.".into(),
            params_schema: inspect_schema,
            result_schema: json!({
                "type": "object",
                "properties": {
                    "scene_name": {"type": "string"},
                    "frame_current": {"type": "integer"},
                    "frame_start": {"type": "integer"},
                    "frame_end": {"type": "integer"},
                    "fps": {"type": "integer"},
                    "engine": {"type": "string"},
                    "resolution": {"type": "array", "description": "[width, height, percentage].", "items": {"type": "integer"}, "minItems": 3, "maxItems": 3},
                    "samples": {"type": "integer", "description": "Render samples of the engine in 'engine' (Cycles samples for CYCLES, EEVEE taa_render_samples otherwise), as render.configure reports them."},
                    "camera": {"type": ["string", "null"], "description": "Active camera object name."},
                    "world": {"type": ["string", "null"], "description": "Active world datablock name."},
                    "collections": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "parent": {"type": ["string", "null"]},
                                "objects": {"type": "array", "items": {"type": "string"}}
                            },
                            "required": ["name", "parent", "objects"]
                        }
                    },
                    "materials": {"type": "array", "items": {"type": "string"}},
                    "objects": {
                        "type": "array",
                        "description": "Full rows, or with compact=true compact rows (modifiers_count and drivers_count instead of hide_render, modifiers, constraints and materials).",
                        "items": {"anyOf": [object_summary(), compact_object_summary(), compact_row()]}
                    },
                    "objects_total": {"type": "integer", "description": "Object count in the scene before filters."},
                    "objects_omitted": {"type": "integer", "description": "Compact results without a limit: rows past the first 100 that were left out."},
                    "more": crate::more_schema(),
                    "compact": {"type": "boolean", "const": true, "description": "Present on compact results; collections is then empty."}
                },
                "required": ["scene_name", "frame_current", "frame_start", "frame_end", "fps", "engine", "resolution", "samples", "objects"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Whole-scene overview.".into() },
                CommandExample { params: json!({"type_filter": ["MESH"], "name_prefix": "Hero", "limit": 20}), note: "First 20 hero meshes only.".into() },
                CommandExample { params: json!({"include_bounds": true}), note: "Add evaluated world bounding boxes for layout checks.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "scene.object_inspect".into(),
            category: "scene".into(),
            summary: "Return one object's full detail at a frame (world matrix, evaluated bounds, mesh stats, custom properties, drivers, F-curves), or evaluated transforms of many objects at many frames (objects/frames, pose bones with bones:true). Use it instead of Python probe scripts.".into(),
            description: "Returns one object's raw local transform (radians and degrees), evaluated 4x4 world matrix, depsgraph world-space bounding box, mesh statistics, custom properties with their UI metadata (min/max/default/description), modifiers, constraints, material slots, drivers and fcurves. frame=N evaluates the object at that frame and restores the scene's current frame before returning. With objects, frames or bones (or without name) it returns evaluated rows instead: for each frame in frames (subframes allowed; default the current frame) and each object in objects (or name; default every object), the evaluated world location, rotation (Euler XYZ radians) and scale, local transform, world matrix, world bounding box and custom properties; bones=true adds every pose bone of an armature in world space (head, tail, matrix_world). The frame is restored afterwards. Use it to verify timing, driver, constraint or physics results, or read a rig's pose over a shot in one call.".into(),
            when_to_use: "Use when you need exact geometry, evaluated bounds, driver expressions or keyframe data for a single object, for example to debug a driver or verify a placement. Use scene.inspect for a whole-scene overview; use rna.get for arbitrary RNA properties not covered here; use objects/frames for many objects or frames at once.".into(),
            side_effects: "With frame or frames the scene frame is temporarily changed and restored; no persistent scene change. Evaluates the depsgraph to obtain world matrix and bounds.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Object name (exact, case-sensitive). Alone (with frame): its full detail."},
                    "frame": {"type": "integer", "description": "Evaluate at this frame, then restore the scene frame."},
                    "objects": {"type": "array", "items": {"type": "string", "minLength": 1}, "description": "Evaluated rows of these objects (empty or omitted, without name: every object)."},
                    "frames": {"type": "array", "items": {"type": "number"}, "minItems": 1, "description": "Evaluated rows at each of these frames (subframes allowed)."},
                    "bones": {"type": "boolean", "default": false, "description": "Evaluated rows: add every pose bone of an armature in world space (head, tail, matrix_world)."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({"type": "object", "oneOf": [{
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "type": {"type": "string"},
                    "frame": {"type": "integer", "description": "Frame the values were evaluated at."},
                    "parent": {"type": ["string", "null"]},
                    "hide_render": {"type": "boolean"},
                    "hide_viewport": {"type": "boolean"},
                    "transform": {
                        "type": "object",
                        "properties": {
                            "location": vec3(),
                            "rotation_euler": vec3(),
                            "rotation_degrees": vec3(),
                            "rotation_mode": {"type": "string"},
                            "scale": vec3()
                        },
                        "required": ["location", "rotation_euler", "rotation_degrees", "rotation_mode", "scale"]
                    },
                    "world_matrix": {
                        "type": "array",
                        "description": "4x4 evaluated world matrix, row-major.",
                        "items": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4},
                        "minItems": 4,
                        "maxItems": 4
                    },
                    "world_bbox": world_bbox(),
                    "mesh": {
                        "anyOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "vertices": {"type": "integer"},
                                    "edges": {"type": "integer"},
                                    "polygons": {"type": "integer"},
                                    "has_uv": {"type": "boolean"}
                                },
                                "required": ["vertices", "edges", "polygons", "has_uv"]
                            },
                            {"type": "null"}
                        ],
                        "description": "Mesh statistics, or null for non-mesh objects."
                    },
                    "custom_props": {
                        "type": "object",
                        "description": "Custom properties with UI metadata, keyed by property name.",
                        "additionalProperties": custom_prop_detail()
                    },
                    "modifiers": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "type": {"type": "string"},
                                "show_viewport": {"type": "boolean"},
                                "show_render": {"type": "boolean"}
                            },
                            "required": ["name", "type", "show_viewport", "show_render"]
                        }
                    },
                    "constraints": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "type": {"type": "string"},
                                "target": {"type": ["string", "null"]},
                                "subtarget": {"type": ["string", "null"]},
                                "influence": {"type": "number"},
                                "mute": {"type": "boolean"}
                            },
                            "required": ["name", "type", "target", "influence", "mute"]
                        }
                    },
                    "materials": material_slots(),
                    "drivers": {"type": "array", "items": driver_summary()},
                    "fcurves": {"type": "array", "items": fcurve_summary()}
                },
                "required": ["name", "type", "frame", "parent", "transform", "world_matrix", "world_bbox", "mesh", "custom_props", "modifiers", "constraints", "materials", "drivers", "fcurves"]
            }, {
                "type": "object",
                "description": "With objects, frames or bones (or without name): evaluated rows per frame.",
                "properties": {
                    "frames": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "frame": {"type": "number"},
                                "objects": {"type": "array", "description": "One row per object, in name order.", "items": evaluated_row()}
                            },
                            "required": ["frame", "objects"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["frames"]
            }]}),
            examples: vec![
                CommandExample { params: json!({"name": "HeroHead"}), note: "Inspect an object at the current frame.".into() },
                CommandExample { params: json!({"name": "HeroHead", "frame": 48}), note: "Inspect evaluated geometry at frame 48 without leaving the scene on that frame.".into() },
                CommandExample { params: json!({"objects": ["Ball", "Paddle"], "frames": [1, 12, 24]}), note: "World transforms and bounds of two objects at three frames.".into() },
                CommandExample { params: json!({"objects": ["Rig"], "frames": [1, 2, 3], "bones": true}), note: "A rig's pose bones in world space over three frames.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "scene.validate".into(),
            category: "scene".into(),
            summary: "Run read-only scene health checks (drivers, dependency cycles, missing images, missing materials, zero scale, ...) and return errors and warnings. Use it before long renders or hand-off.".into(),
            description: "Checks for a missing active camera, non-simple object drivers, invalid drivers on any datablock (with the reason), dependency cycles (warning), zero-energy lights, empty meshes, missing image files, invalid render resolution/samples, render-visible geometry without a material (info) and zero-scale objects. Drivers, cycles, images, missing materials and zero scale are the same facts python.exec / python.run_file report in their health block. ok is true when there are no errors; warnings and info notes do not make ok false. Zero scale is reported as severity info (it is a common way to hide an object; hide_render / hide_viewport are the alternative that keeps the transform) and counts only in info_count. Every issue carries severity, a machine-readable code, the offending object/datablock (or null), and a human-readable message; invalid_driver issues also carry a fix_hint with the exact rna.set path that repairs the driver in place.".into(),
            when_to_use: "Use before rendering or handing off a scene, and after batch edits, to catch problems that would waste a render. Use scene.inspect to read settings/objects, and scene.object_inspect to investigate one reported object. Validation is read-only, so it is safe to run repeatedly.".into(),
            side_effects: "None; read-only checks. Consulted image paths and driver validity are not modified.".into(),
            cost_hint: "Cheap; grows with drivers, F-curves and objects.".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "ok": {"type": "boolean", "description": "True when error_count is 0."},
                    "error_count": {"type": "integer", "minimum": 0},
                    "warning_count": {"type": "integer", "minimum": 0},
                    "info_count": {"type": "integer", "minimum": 0, "description": "Issues with severity info."},
                    "issues": {"type": "array", "items": issue()}
                },
                "required": ["ok", "error_count", "warning_count", "info_count", "issues"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Validate the current scene before rendering.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
