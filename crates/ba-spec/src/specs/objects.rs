use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// Object kinds accepted by object.create.
/// What a compact object summary leaves out (object.create, object.set).
const COMPACT_SUMMARY: &str = "the requested primitive, unset fields (parent, parent bone, visibility flags, data, smooth shading, empty material and custom property lists), a zero location and rotation, unit scale, rotation mode XYZ, the Scene Collection, and collections that repeat collection.";

const OBJECT_TYPES: [&str; 16] = [
    "cube",
    "ico_sphere",
    "uv_sphere",
    "cylinder",
    "cone",
    "torus",
    "plane",
    "grid",
    "monkey",
    "empty",
    "camera",
    "light",
    "curve",
    "text",
    "mesh",
    "armature",
];

fn vec3(description: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "number"},
        "minItems": 3,
        "maxItems": 3,
        "description": description
    })
}

/// [`vec3`] with a static default.
fn vec3_default(description: &str, default: Value) -> Value {
    let mut schema = vec3(description);
    schema["default"] = default;
    schema
}

fn summary_props() -> Value {
    json!({
        "name": {"type": "string", "description": "Object name after Blender's automatic .001-style suffixing."},
        "type": {"type": "string", "description": "Blender object type: MESH, EMPTY, CAMERA, LIGHT, CURVE or FONT."},
        "data": {"type": ["string", "null"], "description": "Object data-block name; null for empties."},
        "location": vec3("Local location in metres."),
        "rotation_euler": vec3("Local Euler rotation in radians, XYZ order."),
        "rotation_degrees": vec3("Local Euler rotation in degrees, XYZ order."),
        "rotation_mode": {"type": "string", "description": "Active rotation mode."},
        "scale": vec3("Local per-axis scale multipliers."),
        "parent": {"type": ["string", "null"]},
        "collections": {
            "type": "array",
            "items": {"type": "string"},
            "description": "Every collection the object is linked into."
        },
        "collection": {"type": "string", "description": "Primary (last-linked) collection."},
        "hide_viewport": {"type": "boolean", "description": "True when the object is hidden in the viewport/depsgraph."},
        "hide_render": {"type": "boolean", "description": "True when the object is excluded from renders."},
        "custom_props": {"type": "object"},
        "vertices": {"type": "integer", "minimum": 0, "description": "0 for non-mesh objects."},
        "edges": {"type": "integer", "minimum": 0, "description": "0 for non-mesh objects."},
        "polygons": {"type": "integer", "minimum": 0, "description": "0 for non-mesh objects."},
        "materials": {
            "type": "array",
            "items": {"type": "string"},
            "description": "Material names in the object's data-block slots, in slot order."
        },
        "smooth": {"type": "boolean", "description": "True when every mesh polygon is smooth-shaded."}
    })
}

fn primitive_params() -> Value {
    json!({
        "type": "object",
        "description": "Primitive-specific parameters; keys not relevant to 'type' are rejected.",
        "properties": {
            "size": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Cube/plane edge length or grid overall width in metres, monkey uniform scale, or text font size. Defaults to 2.0 for cube/plane/grid, 1.0 for monkey and text."
            },
            "radius": {
                "type": "number",
                "minimum": 0,
                "default": 1, "description": "Sphere/cylinder/cone/curve radius in metres."
            },
            "radius2": {
                "type": "number",
                "minimum": 0,
                "default": 0, "description": "Cone top radius in metres; 0 produces a pointed cone."
            },
            "major_radius": {
                "type": "number",
                "minimum": 0,
                "default": 1, "description": "Torus distance in metres from the origin to the ring centre."
            },
            "minor_radius": {
                "type": "number",
                "minimum": 0,
                "default": 0.25, "description": "Torus ring radius in metres."
            },
            "subdivisions": {
                "type": "integer",
                "minimum": 1,
                "maximum": 6,
                "default": 2, "description": "Icosphere subdivision level."
            },
            "segments": {
                "type": "integer",
                "minimum": 3,
                "maximum": 512,
                "description": "Radial segments for sphere/cylinder/cone/torus, or grid X segments. Defaults to 32 for sphere/cylinder/cone, 48 for torus, 10 for grid."
            },
            "rings": {
                "type": "integer",
                "minimum": 3,
                "maximum": 512,
                "description": "UV-sphere latitude rings, torus minor segments, or grid Y segments. Defaults to 16 for uv_sphere, 12 for torus, and to 'segments' for grid."
            },
            "depth": {
                "type": "number",
                "exclusiveMinimum": 0,
                "default": 2, "description": "Cylinder/cone height in metres."
            },
            "vertices": {
                "type": "array",
                "items": vec3("Vertex position in metres."),
                "description": "Explicit mesh vertices; type='mesh' only."
            },
            "edges": {
                "type": "array",
                "items": {
                    "type": "array",
                    "items": {"type": "integer", "minimum": 0},
                    "minItems": 2,
                    "maxItems": 2
                },
                "description": "Explicit mesh edges as [a, b] vertex-index pairs; type='mesh' only."
            },
            "faces": {
                "type": "array",
                "items": {
                    "type": "array",
                    "items": {"type": "integer", "minimum": 0},
                    "minItems": 3
                },
                "description": "Explicit mesh faces as lists of 3+ vertex indices; type='mesh' only."
            },
            "lens": {
                "type": "number",
                "exclusiveMinimum": 0,
                "default": 50, "description": "Camera focal length in millimetres."
            },
            "sensor_width": {
                "type": "number",
                "exclusiveMinimum": 0,
                "default": 36,
                "description": "Camera sensor width in millimetres."
            },
            "camera_type": {
                "type": "string",
                "enum": ["PERSP", "ORTHO", "PANO"],
                "default": "PERSP",
                "description": "Camera projection type."
            },
            "clip_start": {
                "type": "number",
                "exclusiveMinimum": 0,
                "default": 0.1, "description": "Camera near clip distance in metres."
            },
            "clip_end": {
                "type": "number",
                "exclusiveMinimum": 0,
                "default": 1000, "description": "Camera far clip distance in metres."
            },
            "ortho_scale": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Orthographic camera view width in metres."
            },
            "light_type": {
                "type": "string",
                "enum": ["POINT", "SUN", "SPOT", "AREA"],
                "default": "POINT", "description": "Light kind."
            },
            "energy": {
                "type": "number",
                "minimum": 0,
                "description": "Light power in watts, or irradiance in W/m^2 for SUN. Defaults to 1000, or 3 for SUN."
            },
            "color": {
                "type": "array",
                "items": {"type": "number", "minimum": 0, "maximum": 1},
                "minItems": 3,
                "maxItems": 4,
                "description": "Linear RGB (or RGBA) light colour, per channel 0..1. Defaults to white."
            },
            "shadow_soft_size": {
                "type": "number",
                "minimum": 0,
                "default": 0.25, "description": "Point/spot shadow softness radius in metres."
            },
            "size_y": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Area-light Y size in metres for rectangular shapes."
            },
            "spot_size_degrees": {
                "type": "number",
                "minimum": 1,
                "maximum": 180,
                "default": 45, "description": "Spot cone angle in degrees."
            },
            "spot_blend": {
                "type": "number",
                "minimum": 0,
                "maximum": 1,
                "default": 0.15, "description": "Spot cone edge softness; 0 is a hard edge, 1 fully blended."
            },
            "text": {
                "type": "string",
                "default": "Text", "description": "Text body for type='text'."
            },
            "points": {
                "type": "array",
                "items": vec3("Curve control point in metres."),
                "minItems": 2,
                "description": "Poly-spline control points for type='curve'."
            },
            "cyclic": {
                "type": "boolean",
                "default": false, "description": "Close the curve spline."
            },
            "extrude": {
                "type": "number",
                "minimum": 0,
                "default": 0, "description": "Text extrude depth or curve bevel depth in metres."
            },
            "align_x": {
                "type": "string",
                "enum": ["LEFT", "CENTER", "RIGHT"],
                "default": "LEFT", "description": "Text horizontal alignment."
            },
            "empty_display_type": {
                "type": "string",
                "enum": ["PLAIN_AXES", "ARROWS", "SINGLE_ARROW", "CIRCLE", "CUBE", "SPHERE", "CONE", "IMAGE"],
                "default": "PLAIN_AXES", "description": "Empty viewport display shape."
            },
            "empty_display_size": {
                "type": "number",
                "exclusiveMinimum": 0,
                "default": 1, "description": "Empty viewport display size in metres."
            }
        },
        "additionalProperties": false
    })
}

fn summary_result(extra: Value, required: &[&str]) -> Value {
    let summary = summary_props();
    let mut props = summary.as_object().cloned().unwrap_or_default();
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            props.insert(key, value);
        }
    }
    json!({
        "type": "object",
        "description": "Compact summary of the object after the command.",
        "properties": Value::Object(props),
        "required": required
    })
}

fn custom_props_schema() -> Value {
    json!({
        "type": "object",
        "description": "Properties to create or update: a plain JSON value sets the property directly, or {default|value, min?, max?, soft_min?, soft_max?, description?, subtype?, step?, precision?, type?} also publishes UI metadata on the IDProperty group that rig controls and drivers read; a new property takes its type from the value, so a whole number makes an INT unless a bound is fractional or type is \"FLOAT\", INT bounds must be whole, an array becomes a vector property, an existing FLOAT stays FLOAT, and a null value deletes the property.",
        "additionalProperties": {
            "type": ["number", "boolean", "string", "array", "object", "null"]
        }
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "object.create".into(),
            category: "object".into(),
            summary: "Create a primitive mesh, empty, camera, light, curve, text, armature or explicit-mesh object. Use object.duplicate to copy an existing object, mesh.from_data for custom topology.".into(),
            description: "Mesh primitives and type='mesh' are built with bmesh, not operators.\nlocation/rotation/scale set the local transform; with 'parent' the parent-inverse is compensated so 'location' stays the world location.\nDoes not select, activate or frame the new object.\nUse object.transform afterwards for precise aiming or baking transforms.".into(),
            side_effects: "Adds an object (plus its camera/light/curve/text/armature datablock) to the file and creates the target collection when missing.".into(),
            cost_hint: "Cheap; grows with primitive resolution.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "type": {
                        "type": "string",
                        "enum": OBJECT_TYPES,
                        "description": "Object kind to create. 'mesh' reads explicit geometry from params.vertices/edges/faces; 'armature' is created empty — add bones with armature.bones."
                    },
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Explicit object name; a name already in use raises INVALID_STATE. Omitted names are auto-suffixed (Cube, Cube.001)."
                    },
                    "location": vec3_default("World-space location in metres.", json!([0, 0, 0])),
                    "rotation_euler": vec3("Local Euler rotation in radians. Mutually exclusive with rotation_degrees."),
                    "rotation_degrees": vec3("Local Euler rotation in degrees. Mutually exclusive with rotation_euler."),
                    "scale": vec3_default("Local per-axis scale multipliers.", json!([1, 1, 1])),
                    "smooth": {
                        "type": "boolean",
                        "default": false, "description": "Smooth-shade every mesh polygon instead of flat."
                    },
                    "parent": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Existing object to parent the new object to."
                    },
                    "collection": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Collection to link the object into; created under the scene collection when missing. Defaults to the view layer's active collection."
                    },
                    "params": primitive_params(),
                    "props": {
                        "type": "object",
                        "description": "RNA properties of the new object's data-block by name, e.g. {display_type: 'BBONE'}; datablock pointers take a name."
                    },
                    "detail": crate::detail_param(COMPACT_SUMMARY)
                },
                "required": ["type"],
                "additionalProperties": false
            }),
            result_schema: summary_result(
                json!({
                    "primitive": {"type": "string", "description": "Requested primitive kind."}
                }),
                &["name", "type"]
            ),
            examples: vec![
                CommandExample {
                    params: json!({
                        "type": "uv_sphere",
                        "name": "HeroHead",
                        "params": {"segments": 48, "rings": 24},
                        "smooth": true
                    }),
                    note: "Smooth UV sphere at the origin".into()
                },
                CommandExample {
                    params: json!({
                        "type": "cube",
                        "name": "Pedestal",
                        "location": [0, 0, 0.5],
                        "scale": [1, 1, 0.5]
                    }),
                    note: "Flat scaled cube half a metre tall".into()
                },
                CommandExample {
                    params: json!({
                        "type": "light",
                        "name": "KeyLight",
                        "location": [3, -3, 4],
                        "params": {"light_type": "AREA", "energy": 500, "size": 2}
                    }),
                    note: "2 m area key light at 500 W".into()
                },
                CommandExample {
                    params: json!({
                        "type": "mesh",
                        "name": "Pyramid",
                        "params": {
                            "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0], [0, 0, 1]],
                            "faces": [[0, 1, 2, 3], [0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]]
                        }
                    }),
                    note: "Explicit square pyramid from vertices and faces".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "object.transform".into(),
            category: "object".into(),
            summary: "Set or offset an object's location, rotation and scale, aim it with look_at, or bake its transform into the mesh. Use object.set for other object properties.".into(),
            description: "Pass only one of rotation_euler, rotation_degrees.\nUse object.drop to rest an object on the surface below, camera.fit to frame objects with a camera.\nUse camera.configure or light.configure for lens/light settings.".into(),
            side_effects: "Rewrites the object's local transform and world matrix, and therefore its children and any drivers that read it; apply_transform also rewrites mesh vertex positions and may unshare mesh data.".into(),
            cost_hint: "Cheap; grows with vertex count when apply_transform is set.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Object to transform."
                    },
                    "location": vec3("Location in metres, or an offset when delta=true."),
                    "rotation_euler": vec3("Euler rotation in radians, or a delta when delta=true."),
                    "rotation_degrees": vec3("Euler rotation in degrees, or a delta when delta=true."),
                    "scale": vec3("Per-axis scale, or a multiplier when delta=true."),
                    "delta": {
                        "type": "boolean",
                        "default": false, "description": "Add location and rotation and multiply scale instead of replacing them."
                    },
                    "look_at": vec3("World-space point in metres to aim track_axis at; overwrites rotation_euler and rotation_degrees."),
                    "track_axis": {
                        "type": "string",
                        "enum": ["-Z", "Z", "-Y", "Y", "-X", "X"],
                        "default": "-Z", "description": "Local axis pointed at look_at; -Z is the camera forward axis."
                    },
                    "up_axis": {
                        "type": "string",
                        "enum": ["Y", "Z", "X"],
                        "default": "Y", "description": "Up-axis constraint for look_at."
                    },
                    "apply_transform": {
                        "type": "boolean",
                        "default": false, "description": "Bake the full local matrix into mesh vertices and reset the local transform to identity, unsharing the mesh data first when another object links it; errors on non-MESH objects."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "type": {"type": "string"},
                    "location": vec3("Final local location in metres."),
                    "rotation_euler": vec3("Final local Euler rotation in radians."),
                    "rotation_degrees": vec3(""),
                    "rotation_mode": {"type": "string", "description": "Active rotation mode."},
                    "scale": vec3(""),
                    "matrix_world": {
                        "type": "array",
                        "items": {"type": "array", "items": {"type": "number"}},
                        "description": "Final 4x4 world matrix as four row-major rows."
                    },
                    "applied": {"type": "boolean", "description": "True when the local transform was baked into mesh vertices."}
                },
                "required": ["name", "type", "location", "rotation_euler", "scale", "applied"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"name": "HeroHead", "location": [0, 0, 1.6]}),
                    note: "Move an object to eye height".into()
                },
                CommandExample {
                    params: json!({"name": "Cube", "location": [1, 0, 0], "delta": true}),
                    note: "Offset the cube one metre along +X".into()
                },
                CommandExample {
                    params: json!({"name": "Camera", "look_at": [0, 0, 1]}),
                    note: "Aim a camera at a target point".into()
                },
                CommandExample {
                    params: json!({"name": "Statue", "rotation_degrees": [0, 0, 90], "apply_transform": true}),
                    note: "Bake a 90 degree Z rotation into the mesh".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "object.set".into(),
            category: "object".into(),
            summary: "Rename, reparent, move between collections, hide, smooth-shade or set custom properties on an object. Use object.transform for location, rotation and scale.".into(),
            description: "All requested edits apply in one atomic call.\nParent cycles are rejected.\nA missing object or parent raises NOT_FOUND; a duplicate new_name raises INVALID_STATE.\nUse rig.drive to bind a custom property to a target, material.assign for materials.".into(),
            side_effects: "Changes the object's name, parent (and children's world transforms), collection linkage (which can change collection visibility and render inclusion), visibility, shading and custom properties; custom property changes can alter driver-driven animation on the next depsgraph update.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Object to edit."},
                    "new_name": {"type": "string", "minLength": 1, "description": "New object name; Blender updates references to it."},
                    "parent": {
                        "type": ["string", "null"],
                        "description": "Parent object name, or null to unparent."
                    },
                    "parent_bone": {
                        "type": ["string", "null"],
                        "description": "With an armature parent, parents to this bone (parent_type BONE) instead of the object, or null to parent to the object; keep_transform preserves the world transform against the rest pose."
                    },
                    "keep_transform": {
                        "type": "boolean",
                        "default": true, "description": "Preserve the object's world transform when reparenting by setting the parent inverse to the inverted parent world matrix."
                    },
                    "collection": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Collection to move the object into; created under the scene collection if missing."
                    },
                    "hide_viewport": {"type": "boolean", "description": "Hide the object from the viewport and depsgraph."},
                    "hide_render": {"type": "boolean", "description": "Exclude the object from renders."},
                    "smooth": {
                        "type": "boolean",
                        "description": "Smooth- or flat-shade every polygon; mesh objects only."
                    },
                    "custom_props": custom_props_schema(),
                    "detail": crate::detail_param(COMPACT_SUMMARY)
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: summary_result(json!({"parent_bone": {"type": ["string", "null"], "description": "Bone the object is parented to (parent_type BONE)."}}), &["name", "type"]),
            examples: vec![
                CommandExample {
                    params: json!({"name": "Cube", "parent": "Empty"}),
                    note: "Parent while preserving the world transform".into()
                },
                CommandExample {
                    params: json!({"name": "Cube", "hide_render": true}),
                    note: "Exclude the cube from renders".into()
                },
                CommandExample {
                    params: json!({
                        "name": "Empty",
                        "custom_props": {"jaw_open": {"default": 0.0, "min": -1.0, "max": 1.0, "description": "Jaw control"}}
                    }),
                    note: "Add a ranged jaw control property for drivers".into()
                },
                CommandExample {
                    params: json!({"name": "Cube", "new_name": "HeroHead"}),
                    note: "Rename an object".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "object.delete".into(),
            category: "object".into(),
            summary: "Delete objects by name, optionally purging orphaned datablocks. Use modifier.remove or constraint.remove to strip part of an object; session.reset to clear the whole scene.".into(),
            description: "Pass either `name` or `objects`.\nAll names are validated first: one missing name raises NOT_FOUND and deletes nothing.\nChildren of a deleted object are left unparented and in place.\nNot undoable; call snapshot.save beforehand to keep a way back.".into(),
            side_effects: "Unlinks and frees the named objects, and with purge_orphans any zero-user datablock in the file.".into(),
            cost_hint: "Cheap; purge_orphans sweeps all datablocks.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Single object name to delete; mutually exclusive with objects."},
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "minItems": 1,
                        "description": "Object names to delete; mutually exclusive with name."
                    },
                    "purge_orphans": {
                        "type": "boolean",
                        "default": false, "description": "Purge every zero-user datablock (meshes, materials, textures, images, node groups, ...) after deletion, file-wide, including orphans left by earlier commands."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "deleted": {"type": "array", "items": {"type": "string"}, "description": "Names actually removed, in request order."},
                    "count": {"type": "integer", "minimum": 0, "description": "Number of objects removed."},
                    "purged": {"type": "integer", "minimum": 0, "description": "Orphan datablocks purged."}
                },
                "required": ["deleted", "count", "purged"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"name": "OldCube"}),
                    note: "Delete one object".into()
                },
                CommandExample {
                    params: json!({"objects": ["Cube", "Light"], "purge_orphans": true}),
                    note: "Delete several objects and free their unused data".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "object.duplicate".into(),
            category: "object".into(),
            summary: "Duplicate an object as a deep copy or as a linked duplicate sharing its data. Use object.create for a fresh object.".into(),
            description: "Copies modifiers, constraints, custom properties and animation data into the source's collection(s).\nlinked=false deep-copies the object data-block (mesh, curve, light, camera, ...); linked=true shares it (Alt+D).\nThe copy is not selected or made active.\nUse object.join to merge geometry, object.transform to move the copy afterwards.".into(),
            side_effects: "Adds a new object, plus a copied data-block when linked is false.".into(),
            cost_hint: "Cheap; deep copies grow with mesh size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Source object name."},
                    "new_name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Name for the copy; raises INVALID_STATE if it already exists. Omit for Blender's auto-suffix."
                    },
                    "linked": {
                        "type": "boolean",
                        "default": false, "description": "Share the source data-block instead of copying it."
                    },
                    "location": vec3("Absolute location in metres for the copy. Defaults to the source location."),
                    "offset": vec3("Offset in metres added to the copy's location after 'location'."),
                    "detail": crate::detail_param("what repeats the request (source, linked: false), unset data and mesh counts, and a zero location.")
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "source": {"type": "string"},
                    "type": {"type": "string"},
                    "linked": {"type": "boolean"},
                    "data": {"type": ["string", "null"], "description": "Data-block name shared with or copied from the source."},
                    "location": vec3("Final local location of the copy in metres."),
                    "vertices": {"type": "integer", "minimum": 0},
                    "polygons": {"type": "integer", "minimum": 0}
                },
                "required": ["name"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"name": "Cube", "new_name": "Cube.Deep"}),
                    note: "Independent deep copy".into()
                },
                CommandExample {
                    params: json!({"name": "Cube", "new_name": "Cube.Linked", "linked": true, "offset": [2, 0, 0]}),
                    note: "Linked duplicate two metres along +X".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "object.join".into(),
            category: "object".into(),
            summary: "Merges mesh objects into a target mesh with bmesh, remapping materials and UVs. Use object.duplicate to copy instead.".into(),
            description: "Each source's geometry is transformed by its world matrix into the target's local space; UV layers are preserved, source materials are appended to the target's slots and face material indices are remapped.\nModifiers are not applied, base mesh data is merged; use modifier.add with a BOOLEAN workflow to keep parts editable.\nThe target's mesh data is replaced in place, so existing references to the target stay valid.\nINVALID_STATE: non-mesh target or source, joining an object into itself, meshes with shape keys.".into(),
            side_effects: "Rewrites the target mesh and deletes the source objects.".into(),
            cost_hint: "Grows with total vertices and faces.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Target mesh object to join into."},
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "minItems": 1,
                        "description": "Mesh objects to merge into the target."
                    },
                    "remove_sources": {
                        "type": "boolean",
                        "default": true, "description": "Delete source objects after joining; their children are left unparented but in place."
                    }
                },
                "required": ["name", "objects"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "objects": {"type": "array", "items": {"type": "string"}, "description": "Source names merged into the target."},
                    "removed_sources": {"type": "boolean"},
                    "vertices": {"type": "integer", "minimum": 0},
                    "edges": {"type": "integer", "minimum": 0},
                    "polygons": {"type": "integer", "minimum": 0},
                    "materials": {"type": "array", "items": {"type": "string"}, "description": "Material slot names on the merged target."}
                },
                "required": ["name", "objects", "vertices", "polygons"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({"name": "Body", "objects": ["ArmL", "ArmR"]}),
                    note: "Merge both arms into the body".into()
                },
                CommandExample {
                    params: json!({"name": "Body", "objects": ["ArmL"], "remove_sources": false}),
                    note: "Merge but keep the source object".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        }
    ]
}
