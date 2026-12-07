use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// Object kinds accepted by object.create.
/// What a compact object summary leaves out (object.create, object.set).
const COMPACT_SUMMARY: &str = "the summary leaves out the requested primitive, unset fields (parent, parent bone, visibility flags, data, smooth shading, empty material and custom property lists), a zero location and rotation, unit scale, rotation mode XYZ, the Scene Collection, and collections when it only repeats collection.";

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

fn summary_props() -> Value {
    json!({
        "name": {"type": "string", "description": "Object name after Blender's automatic .001-style suffixing."},
        "type": {"type": "string", "description": "Blender object type: MESH, EMPTY, CAMERA, LIGHT, CURVE or FONT."},
        "data": {"type": ["string", "null"], "description": "Name of the object's data-block, or null for empties."},
        "location": vec3("Local object location in metres (Blender units)."),
        "rotation_euler": vec3("Local Euler rotation in radians (XYZ order)."),
        "rotation_degrees": vec3("Local Euler rotation in degrees (XYZ order)."),
        "rotation_mode": {"type": "string", "description": "Active rotation mode, normally XYZ."},
        "scale": vec3("Local per-axis scale multipliers."),
        "parent": {"type": ["string", "null"], "description": "Parent object name, or null when unparented."},
        "collections": {
            "type": "array",
            "items": {"type": "string"},
            "description": "Every collection the object is linked into."
        },
        "collection": {"type": "string", "description": "Primary (last-linked) collection name."},
        "hide_viewport": {"type": "boolean", "description": "True when the object is hidden in the viewport/depsgraph."},
        "hide_render": {"type": "boolean", "description": "True when the object is excluded from renders."},
        "custom_props": {"type": "object", "description": "Custom properties as a plain JSON object."},
        "vertices": {"type": "integer", "minimum": 0, "description": "Mesh vertex count (0 for non-mesh objects)."},
        "edges": {"type": "integer", "minimum": 0, "description": "Mesh edge count (0 for non-mesh objects)."},
        "polygons": {"type": "integer", "minimum": 0, "description": "Mesh polygon count (0 for non-mesh objects)."},
        "materials": {
            "type": "array",
            "items": {"type": "string"},
            "description": "Material names in the object's data-block slots, in slot order."
        },
        "smooth": {"type": "boolean", "description": "True when every mesh polygon uses smooth shading."}
    })
}

fn primitive_params() -> Value {
    json!({
        "type": "object",
        "description": (
            "Primitive-specific parameters. Only keys relevant to the chosen 'type' are read; \
             unrelated keys are rejected. Mesh primitives are generated with bmesh (never operators), \
             so they work headless. All lengths are metres."
        ),
        "properties": {
            "size": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Cube/plane edge length or grid overall width (default 2.0); monkey uniform scale (default 1.0); text font size (default 1.0)."
            },
            "radius": {
                "type": "number",
                "minimum": 0,
                "description": "Sphere/cylinder/cone/curve radius in metres (default 1.0)."
            },
            "radius2": {
                "type": "number",
                "minimum": 0,
                "description": "Cone top radius in metres; 0 produces a pointed cone (default 0)."
            },
            "major_radius": {
                "type": "number",
                "minimum": 0,
                "description": "Torus distance in metres from the origin to the ring centre (default 1.0)."
            },
            "minor_radius": {
                "type": "number",
                "minimum": 0,
                "description": "Torus ring radius in metres (default 0.25)."
            },
            "subdivisions": {
                "type": "integer",
                "minimum": 1,
                "maximum": 6,
                "description": "Icosphere subdivision level (default 2); each level quadruples the triangle count."
            },
            "segments": {
                "type": "integer",
                "minimum": 3,
                "maximum": 512,
                "description": "Radial segments for spheres/cylinder/cone/torus, or grid X segments (defaults: sphere 32, cylinder/cone 32, torus 48, grid 10)."
            },
            "rings": {
                "type": "integer",
                "minimum": 3,
                "maximum": 512,
                "description": "UV-sphere latitude rings (default 16), torus minor segments (default 12), or grid Y segments (defaults to 'segments')."
            },
            "depth": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Cylinder/cone height in metres (default 2.0)."
            },
            "vertices": {
                "type": "array",
                "items": vec3("Vertex position in metres."),
                "description": "Explicit mesh vertices (type='mesh' only)."
            },
            "edges": {
                "type": "array",
                "items": {
                    "type": "array",
                    "items": {"type": "integer", "minimum": 0},
                    "minItems": 2,
                    "maxItems": 2
                },
                "description": "Explicit mesh edges as [a, b] vertex-index pairs (type='mesh' only, optional)."
            },
            "faces": {
                "type": "array",
                "items": {
                    "type": "array",
                    "items": {"type": "integer", "minimum": 0},
                    "minItems": 3
                },
                "description": "Explicit mesh faces as lists of 3+ vertex indices (type='mesh' only)."
            },
            "lens": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Camera focal length in millimetres (default 50)."
            },
            "sensor_width": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Camera sensor width in millimetres (default 36)."
            },
            "camera_type": {
                "type": "string",
                "enum": ["PERSP", "ORTHO", "PANO"],
                "description": "Camera projection type (default PERSP)."
            },
            "clip_start": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Camera near clip distance in metres (default 0.1)."
            },
            "clip_end": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Camera far clip distance in metres (default 1000)."
            },
            "ortho_scale": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Orthographic camera view width in metres."
            },
            "light_type": {
                "type": "string",
                "enum": ["POINT", "SUN", "SPOT", "AREA"],
                "description": "Light kind (default POINT)."
            },
            "energy": {
                "type": "number",
                "minimum": 0,
                "description": "Light power in watts (SUN uses irradiance W/m^2; defaults 1000, SUN 3)."
            },
            "color": {
                "type": "array",
                "items": {"type": "number", "minimum": 0, "maximum": 1},
                "minItems": 3,
                "maxItems": 4,
                "description": "Linear RGB (or RGBA) light colour, each channel 0..1 (default white)."
            },
            "shadow_soft_size": {
                "type": "number",
                "minimum": 0,
                "description": "Point/spot shadow softness radius in metres (default 0.25)."
            },
            "size_y": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Area-light Y size in metres when the shape is rectangular."
            },
            "spot_size_degrees": {
                "type": "number",
                "minimum": 1,
                "maximum": 180,
                "description": "Spot cone angle in degrees (default 45)."
            },
            "spot_blend": {
                "type": "number",
                "minimum": 0,
                "maximum": 1,
                "description": "Spot cone edge softness, 0 = hard edge and 1 = fully blended (default 0.15)."
            },
            "text": {
                "type": "string",
                "description": "Text body for type='text' (default 'Text')."
            },
            "points": {
                "type": "array",
                "items": vec3("Curve control point in metres."),
                "minItems": 2,
                "description": "Poly-spline control points for type='curve'."
            },
            "cyclic": {
                "type": "boolean",
                "description": "Close the curve spline (default false)."
            },
            "extrude": {
                "type": "number",
                "minimum": 0,
                "description": "Text extrude depth or curve bevel depth in metres (default 0)."
            },
            "align_x": {
                "type": "string",
                "enum": ["LEFT", "CENTER", "RIGHT"],
                "description": "Text horizontal alignment (default LEFT)."
            },
            "empty_display_type": {
                "type": "string",
                "enum": ["PLAIN_AXES", "ARROWS", "SINGLE_ARROW", "CIRCLE", "CUBE", "SPHERE", "CONE", "IMAGE"],
                "description": "Empty viewport display shape (default PLAIN_AXES)."
            },
            "empty_display_size": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "Empty viewport display size in metres (default 1.0)."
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
        "description": (
            "Custom properties to create or update. A plain JSON value sets the property directly. \
             To also publish UI metadata, supply an object {default|value, min?, max?, soft_min?, \
             soft_max?, description?, subtype?, step?, precision?, type?}; it is stored on an IDProperty \
             group so rig controls and drivers can read it. A new property takes its type from the \
             value, so a whole number such as 2 makes an INT unless a bound is fractional; type \
             \"FLOAT\" (or \"INT\") sets it explicitly, e.g. {\"lift\": {\"value\": 2, \"type\": \
             \"FLOAT\"}}; INT bounds must be whole. An existing FLOAT property stays FLOAT. A null \
             value deletes the property."
        ),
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
            summary: "Create a primitive mesh, empty, camera, light, curve, text or explicit-mesh object. Use object.duplicate to copy an existing object and mesh.from_data for custom topology.".into(),
            description: (
                "Creates one new object and links it into the scene (or the named collection). Mesh \
                 primitives (cube, ico_sphere, uv_sphere, cylinder, cone, torus, plane, grid, monkey) \
                 and explicit 'mesh' geometry are generated with bmesh, never operators, so the command \
                 is fully headless-safe. Camera, light, empty, curve and text datablocks are created \
                 directly. location/rotation/scale become the object's local transform; when 'parent' \
                 is given the parent-inverse is compensated so 'location' stays the object's world \
                 location. An explicit 'name' that already exists raises INVALID_STATE; omit it to let \
                 Blender auto-suffix. Use object.transform afterwards for precise aiming or baking."
            ).into(),
            when_to_use: (
                "Use as the first step when authoring geometry, lights, cameras or rigs. Prefer it over \
                 mesh.from_data when a standard primitive or non-mesh object is enough; use mesh.from_data \
                 for explicit vertex/face topology and object.duplicate to copy existing objects."
            ).into(),
            side_effects: (
                "Adds an object (and for cameras/lights a camera/light datablock) to the current file. \
                 With 'collection', creates that collection under the scene collection when missing. \
                 Does not select, activate or frame the new object. Snapshot first if you may need to roll back."
            ).into(),
            cost_hint: "Cheap; mesh primitives grow with their resolution.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "type": {
                        "type": "string",
                        "enum": OBJECT_TYPES,
                        "description": "Primitive/object kind to create. 'mesh' reads explicit geometry from params.vertices/edges/faces."
                    },
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Explicit unique object name. Omit to let Blender auto-suffix (Cube, Cube.001, ...)."
                    },
                    "location": vec3("World-space location in metres (default [0, 0, 0])."),
                    "rotation_euler": vec3("Local Euler rotation in radians. Mutually exclusive with rotation_degrees."),
                    "rotation_degrees": vec3("Local Euler rotation in degrees (converted to radians). Mutually exclusive with rotation_euler."),
                    "scale": vec3("Local per-axis scale multipliers (default [1, 1, 1])."),
                    "smooth": {
                        "type": "boolean",
                        "description": "Apply smooth shading to every mesh polygon (default false = flat)."
                    },
                    "parent": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Existing object to parent to while keeping the requested world location."
                    },
                    "collection": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Target collection name; created under the scene collection if missing. Defaults to the view layer's active collection, which is the scene collection after session.reset (Blender's factory startup scene makes 'Collection' active)."
                    },
                    "params": primitive_params(),
                    "props": {
                        "type": "object",
                        "description": "RNA properties of the new object's data (mesh, camera, light, curve, text, armature) by name, e.g. {display_type: 'BBONE'} on an armature; datablock pointers take a name. 'armature' creates an empty armature: add bones with armature.bones."
                    },
                    "detail": crate::detail_param(COMPACT_SUMMARY)
                },
                "required": ["type"],
                "additionalProperties": false
            }),
            result_schema: summary_result(
                json!({
                    "primitive": {"type": "string", "description": "The requested primitive kind from params.type."}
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
            summary: "Set or offset an object's location, rotation and scale, aim it with look_at, or apply its transform to the mesh. Use object.set for other object properties.".into(),
            description: (
                "Updates an object's local transform in place. Values are absolute by default; with \
                 delta=true location and rotation are added and scale is multiplied. rotation_degrees is \
                 a degrees convenience for rotation_euler (pass only one). look_at rotates the object's \
                 track_axis (default '-Z') towards a world-space point using up_axis (default 'Y'), the \
                 same convention cameras use; it overwrites rotation_euler/rotation_degrees. \
                 apply_transform=true bakes the full local matrix into mesh vertices and resets the \
                 object transform to identity, first un-sharing the mesh data when another object \
                 links it. Only MESH objects can be baked. Returns the final local transform and \
                 4x4 row-major world matrix."
            ).into(),
            when_to_use: (
                "Use for position/rotation/scale edits on an existing object. To rest an object on the \
                 surface below use object.drop, and to frame objects with a camera use camera.fit, \
                 instead of computing the values by hand. Use object.set for rename, \
                 parenting, collections, visibility, shading or custom properties; use camera.configure \
                 or light.configure when the object also needs lens/light settings."
            ).into(),
            side_effects: (
                "Mutates the object's local transform and therefore its world matrix, children and any \
                 drivers that read it. apply_transform rewrites mesh vertex positions, can unshare mesh \
                 data, and permanently removes the transform from the object."
            ).into(),
            cost_hint: "Cheap; apply_transform grows with vertices.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Object to transform."
                    },
                    "location": vec3("Absolute location in metres, or an offset when delta=true."),
                    "rotation_euler": vec3("Absolute Euler rotation in radians, or a delta when delta=true."),
                    "rotation_degrees": vec3("Absolute Euler rotation in degrees, or a delta when delta=true."),
                    "scale": vec3("Absolute per-axis scale, or a multiplier when delta=true."),
                    "delta": {
                        "type": "boolean",
                        "description": "Add location/rotation and multiply scale instead of replacing them (default false)."
                    },
                    "look_at": vec3("World-space point in metres to aim the object's track axis at."),
                    "track_axis": {
                        "type": "string",
                        "enum": ["-Z", "Z", "-Y", "Y", "-X", "X"],
                        "description": "Local axis pointed at look_at (default '-Z', the camera forward axis)."
                    },
                    "up_axis": {
                        "type": "string",
                        "enum": ["Y", "Z", "X"],
                        "description": "Up-axis constraint for look_at (default 'Y')."
                    },
                    "apply_transform": {
                        "type": "boolean",
                        "description": "Bake the local transform into mesh vertices and reset the object transform to identity (default false)."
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
                    "rotation_degrees": vec3("Final local Euler rotation in degrees."),
                    "rotation_mode": {"type": "string", "description": "Active rotation mode, normally XYZ."},
                    "scale": vec3("Final local scale."),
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
            description: (
                "Non-transform object edits applied in one atomic call: rename to a unique new_name, \
                 parent/unparent (preserving the world transform by default via the parent-inverse), move \
                 the object into one collection, toggle viewport/render visibility, toggle smooth/flat \
                 shading on meshes, and create/update/delete custom properties with optional UI metadata. \
                 Custom properties are the mechanism for rig controls and drivers, so their types matter: \
                 numbers become floats/ints, arrays become vectors, and metadata objects define min/max. \
                 Parent cycles are rejected. A missing object or parent raises NOT_FOUND; a duplicate \
                 new_name raises INVALID_STATE."
            ).into(),
            when_to_use: (
                "Use for metadata and scene-organisation edits. Use object.transform for location/rotation/\
                 scale, rig.drive to bind a custom property to a target, and material.assign for shading."
            ).into(),
            side_effects: (
                "Renaming changes the name other commands must use. Reparenting changes the world transform \
                 of children unless keep_transform=true. Moving collections can change collection visibility \
                 and render inclusion. Setting custom properties can alter driver-driven animation and thus \
                 evaluated geometry on the next depsgraph update."
            ).into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Object to edit."},
                    "new_name": {"type": "string", "minLength": 1, "description": "New unique object name (Blender updates references)."},
                    "parent": {
                        "type": ["string", "null"],
                        "description": "Parent object name, or null to unparent."
                    },
                    "parent_bone": {
                        "type": ["string", "null"],
                        "description": "With parent (an armature): parent to this bone instead of the object (parent_type BONE); null parents to the object. With keep_transform the world transform is kept against the rest pose, so the object follows the bone from where it stands."
                    },
                    "keep_transform": {
                        "type": "boolean",
                        "description": "Preserve the object's world transform when reparenting (default true): the parent inverse becomes the inverted parent world matrix, as bpy's keep-transform parenting."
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
                        "description": "Smooth (true) or flat (false) shade every polygon; mesh objects only."
                    },
                    "custom_props": custom_props_schema(),
                    "detail": crate::detail_param(COMPACT_SUMMARY)
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: summary_result(json!({"parent_bone": {"type": ["string", "null"], "description": "Bone the object is parented to (parent_type BONE), else null."}}), &["name", "type"]),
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
            summary: "Delete objects by name, optionally purging orphaned data. Run snapshot.save first if you may want them back.".into(),
            description: (
                "Removes objects by name, via a single 'name' or an 'objects' list. Every name is validated \
                 before anything is deleted: one missing name raises NOT_FOUND and leaves the scene \
                 untouched. With purge_orphans=true, datablocks left with zero users (meshes, materials, \
                 textures, images, node groups, ...) are purged afterwards and the purged count is \
                 returned. Deleting an object with children leaves them unparented but in place."
            ).into(),
            when_to_use: (
                "Use to remove objects you created or no longer need. Use modifier.remove / constraint.remove \
                 to remove just part of an object; use session.reset to clear the whole scene; snapshot \
                 first because deletion cannot be undone."
            ).into(),
            side_effects: (
                "Unlinks and frees the objects. purge_orphans is file-wide: it can also free orphans created \
                 by earlier commands, not only by this deletion, so use it deliberately."
            ).into(),
            cost_hint: "Cheap; purge_orphans sweeps all datablocks.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Single object name to delete."},
                    "objects": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "minItems": 1,
                        "description": "List of object names to delete (alternative to 'name')."
                    },
                    "purge_orphans": {
                        "type": "boolean",
                        "description": "After deletion, purge every datablock with zero users (default false)."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "deleted": {"type": "array", "items": {"type": "string"}, "description": "Names actually removed, in request order."},
                    "count": {"type": "integer", "minimum": 0, "description": "Number of objects removed."},
                    "purged": {"type": "integer", "minimum": 0, "description": "Number of orphan datablocks purged."}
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
            summary: "Duplicate an object as a deep copy or as a linked duplicate that shares its data. Use object.create for a fresh object.".into(),
            description: (
                "Copies an object together with its modifiers, constraints, custom properties and animation \
                 data into the same collection(s). linked=false (default) deep-copies the object data-block \
                 (mesh, curve, light, camera, ...); linked=true shares it, matching Blender's Alt+D so edits \
                 to data affect both. Optionally give the copy a new_name, an absolute 'location', and/or an \
                 'offset' added to the source location. Explicit names that already exist raise \
                 INVALID_STATE. The copy is not selected or made active."
            ).into(),
            when_to_use: (
                "Use for repeated props or instancing. Use object.create for a fresh primitive, object.join \
                 to merge geometry, or object.transform to move the copy afterwards."
            ).into(),
            side_effects: (
                "Adds a new object. Deep copies duplicate mesh data on the next evaluation (memory grows with \
                 geometry); linked copies share data, so later mesh edits affect every linked object."
            ).into(),
            cost_hint: "Cheap; deep copies grow with mesh size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Source object name."},
                    "new_name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Name for the copy; must not exist. Omit for Blender's auto-suffix."
                    },
                    "linked": {
                        "type": "boolean",
                        "description": "Share the source data-block instead of copying it (default false)."
                    },
                    "location": vec3("Absolute location in metres for the copy (defaults to the source location)."),
                    "offset": vec3("Offset in metres added to the copy's location after 'location'."),
                    "detail": crate::detail_param("the result leaves out what repeats the request (source, linked: false), unset data and mesh counts, and a zero location.")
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
            summary: "Merge mesh objects into a target mesh, remapping materials and UVs. Use object.duplicate to copy instead.".into(),
            description: (
                "Merges one or more mesh objects ('objects') into the target 'name' in the target's local space, implemented \
                 with bmesh rather than operators so it is headless-safe. Each source's geometry is \
                 transformed by its world matrix relative to the target. UV layers are preserved, source \
                 materials are appended to the target's slots and face material indices are remapped. \
                 Sources are deleted afterwards unless remove_sources=false; like object.delete, their \
                 children are left unparented but in place. Modifiers are NOT applied: \
                 base mesh data is merged. Non-mesh targets/sources, joining an object into itself, and \
                 meshes with shape keys raise INVALID_STATE. Returns the merged counts and material slots."
            ).into(),
            when_to_use: (
                "Use to consolidate several mesh parts into one object before export or modifier work. Use \
                 object.duplicate for copies, or modifier.add with a BOOLEAN/join-style workflow when the \
                 parts must stay editable."
            ).into(),
            side_effects: (
                "Rewrites the target mesh and, by default, deletes the source objects. The target's active \
                 object data is replaced in place, so existing references to the target remain valid while \
                 source objects disappear."
            ).into(),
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
                        "description": "Delete source objects after joining (default true)."
                    }
                },
                "required": ["name", "objects"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The target object that now holds the merged mesh."},
                    "objects": {"type": "array", "items": {"type": "string"}, "description": "Source names merged into the target."},
                    "removed_sources": {"type": "boolean", "description": "True when the sources were deleted."},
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
