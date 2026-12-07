use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Map, Value, json};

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

fn scalar_or_vec3(description: &str) -> Value {
    json!({
        "anyOf": [
            {"type": "number"},
            {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3}
        ],
        "description": description
    })
}

/// [`scalar_or_vec3`] with a static default.
fn scalar_or_vec3_default(description: &str, default: Value) -> Value {
    let mut schema = scalar_or_vec3(description);
    schema["default"] = default;
    schema
}

fn selection() -> Value {
    json!({
        "anyOf": [
            {"type": "string", "enum": ["all"]},
            {
                "type": "object",
                "properties": {
                    "verts": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Vertex indices."},
                    "edges": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Edge indices."},
                    "faces": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Polygon/face indices."},
                    "indices": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Index list interpreted against the operation's primary element kind."}
                },
                "additionalProperties": false
            }
        ],
        "default": "all",
        "description": "Elements to affect, indexed in the bmesh order at this step; a list of another kind is adapted (faces -> their vertices)."
    })
}

/// Build one operation variant of the bmesh pipeline schema.
fn op(name: &str, description: &str, props: Value) -> Value {
    let mut properties = Map::new();
    properties.insert(
        "op".into(),
        json!({"type": "string", "enum": [name], "description": "Operation discriminator."}),
    );
    if let Value::Object(extra) = props {
        for (key, value) in extra {
            properties.insert(key, value);
        }
    }
    json!({
        "type": "object",
        "description": description,
        "properties": Value::Object(properties),
        "additionalProperties": false
    })
}

fn bbox_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "min": vec3("Minimum corner, in object-local metres."),
            "max": vec3("Maximum corner in object-local metres."),
            "center": vec3("Bounding-box centre in object-local metres."),
            "dimensions": vec3("Bounding-box size per axis in metres.")
        },
        "required": ["min", "max", "center", "dimensions"]
    })
}

fn ops_schema() -> Value {
    json!({
        "type": "array",
        "minItems": 1,
        "maxItems": 128,
        "description": "Operations applied sequentially; each entry names one operation via 'op' or 'type' plus that operation's parameters, and sees the geometry produced by earlier entries.",
        "items": {
            "oneOf": [
                op(
                    "subdivide",
                    "Subdivide selected edges with optional smoothing and fractal displacement. Increases edge and face counts; use before noise_displace for a denser displacement mesh.",
                    json!({
                        "cuts": {"type": "integer", "minimum": 1, "maximum": 64, "default": 1, "description": "Cuts per selected edge."},
                        "smoothness": {"type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0, "description": "Subdivision surface smoothing, linear to fully smoothed."},
                        "fractal": {"type": "number", "minimum": 0.0, "default": 0, "description": "Random fractal displacement added to new vertices."},
                        "seed": {"type": "integer", "description": "Deterministic fractal random seed."},
                        "use_grid_fill": {"type": "boolean", "description": "Fill subdivided regions with a grid instead of fans where possible."},
                        "selection": selection()
                    })
                ),
                op(
                    "extrude",
                    "Extrude selected faces (or edges) and move/scale the new geometry. Adds side walls along the old boundary.",
                    json!({
                        "offset": vec3_default("Translation applied to the extruded region, in metres.", json!([0, 0, 0])),
                        "scale": {"type": "number", "minimum": 0.0, "default": 1, "description": "Scale of the extruded region about its centre."},
                        "selection": selection()
                    })
                ),
                op(
                    "bevel",
                    "Bevel selected edges or vertices, replacing sharp corners with rounded strips.",
                    json!({
                        "offset": {"type": "number", "minimum": 0.0, "default": 0.05, "description": "Bevel width in metres."},
                        "segments": {"type": "integer", "minimum": 1, "maximum": 32, "default": 2, "description": "Bevel segments; more segments give a rounder result."},
                        "affect": {"type": "string", "enum": ["EDGES", "VERTICES"], "default": "EDGES", "description": "Bevel edges or vertices."},
                        "profile": {"type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.5, "description": "Bevel profile, concave to convex."},
                        "clamp_overlap": {"type": "boolean", "default": true, "description": "Clamp the offset so bevels do not overlap neighbouring geometry."},
                        "selection": selection()
                    })
                ),
                op(
                    "smooth",
                    "Relax vertex positions with iterative Laplacian-style smoothing. Shrinks fine detail; use small factors to preserve shape.",
                    json!({
                        "factor": {"type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.5, "description": "Smoothing amount per iteration."},
                        "iterations": {"type": "integer", "minimum": 1, "maximum": 64, "default": 1, "description": "Smoothing passes."},
                        "selection": selection()
                    })
                ),
                op(
                    "triangulate",
                    "Triangulate selected (or all) polygons, useful before export or collision work.",
                    json!({
                        "quad_method": {"type": "string", "enum": ["BEAUTY", "FIXED", "ALTERNATE", "SHORT_EDGE", "LONG_EDGE"], "default": "BEAUTY", "description": "Algorithm used to split quads."},
                        "ngon_method": {"type": "string", "enum": ["BEAUTY", "EAR_CLIP"], "default": "BEAUTY", "description": "Algorithm used to split ngons."},
                        "selection": selection()
                    })
                ),
                op(
                    "recalc_normals",
                    "Recalculate face normals so they point consistently outward. Run after extrude/join if shading looks inverted.",
                    json!({
                        "selection": selection()
                    })
                ),
                op(
                    "scale_verts",
                    "Scale vertices about a centre, optionally restricted to axes. Positions, not the object transform, are changed.",
                    json!({
                        "scale": scalar_or_vec3_default("Uniform scale factor, or per-axis factors [x, y, z].", json!(1)),
                        "center": vec3_default("Scale centre in object-local metres.", json!([0, 0, 0])),
                        "axis_mask": {"type": "string", "enum": ["x", "y", "z", "xy", "xz", "yz", "xyz"], "default": "xyz", "description": "Axes that receive the scale; other axes stay unchanged."},
                        "selection": selection()
                    })
                ),
                op(
                    "transform",
                    "Translate, rotate (XYZ Euler degrees) and uniformly scale vertices about the object origin, baking the transform into geometry.",
                    json!({
                        "translate": vec3_default("Translation in metres.", json!([0, 0, 0])),
                        "rotate_degrees": vec3_default("XYZ Euler rotation in degrees.", json!([0, 0, 0])),
                        "scale": scalar_or_vec3_default("Uniform scale factor, or per-axis factors.", json!(1)),
                        "selection": selection()
                    })
                ),
                op(
                    "noise_displace",
                    "Displace vertices along their normals with deterministic multi-fractal procedural noise. Useful for terrain, bark or any organic surface variation.",
                    json!({
                        "strength": {"type": "number", "default": 0.1, "description": "Peak displacement in metres."},
                        "scale": {"type": "number", "exclusiveMinimum": 0.0, "default": 1, "description": "Noise frequency in cycles per metre; larger values give finer detail."},
                        "seed": {"type": "integer", "description": "Deterministic noise seed."},
                        "octaves": {"type": "integer", "minimum": 1, "maximum": 12, "default": 4, "description": "Fractal octaves."},
                        "along_normal": {"type": "boolean", "default": true, "description": "Displace along vertex normals instead of along direction."},
                        "direction": vec3_default("Fixed displacement direction, used when along_normal is false.", json!([0, 0, 1])),
                        "selection": selection()
                    })
                ),
                op(
                    "gaussian_deform",
                    "Apply a smooth Gaussian-weighted bump or dent, for cheeks, brows, jowls and other soft sculpt-like shaping.",
                    json!({
                        "center": vec3("Bump/dent centre in object-local metres."),
                        "radius": {"type": "number", "exclusiveMinimum": 0.0, "description": "Gaussian falloff radius in metres; vertices beyond roughly 3x this distance barely move."},
                        "offset": vec3_default("Directional offset in metres, scaled by the Gaussian weight.", json!([0, 0, 0])),
                        "delta": {"type": "number", "default": 0, "description": "Scalar offset along the normal, in metres."},
                        "along_normal": {"type": "boolean", "default": true, "description": "Apply delta along each vertex normal instead of using offset."},
                        "selection": selection()
                    })
                ),
                op(
                    "merge_by_distance",
                    "Merge vertices closer together than a distance threshold, welding duplicate seams after joins.",
                    json!({
                        "distance": {"type": "number", "exclusiveMinimum": 0.0, "description": "Merge radius in metres."},
                        "selection": selection()
                    })
                ),
                op(
                    "inset",
                    "Inset selected faces (individually or as one region) with optional depth, creating a border ring.",
                    json!({
                        "thickness": {"type": "number", "minimum": 0.0, "default": 0.05, "description": "Inset width in metres."},
                        "depth": {"type": "number", "default": 0, "description": "Inset depth along the face normal, in metres."},
                        "individual": {"type": "boolean", "default": false, "description": "Inset each face separately instead of the region as a whole."},
                        "use_even_offset": {"type": "boolean", "default": true, "description": "Keep the inset width even on non-flat corners."},
                        "selection": selection()
                    })
                ),
                op(
                    "set_smooth_shading",
                    "Toggle smooth or flat face shading for selected (or all) faces. Changes shading flags only, never geometry.",
                    json!({
                        "smooth": {"type": "boolean", "default": true, "description": "Smooth shading when true, flat shading when false."},
                        "selection": selection()
                    })
                )
            ]
        }
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "mesh.bmesh_ops".into(),
            category: "mesh".into(),
            summary: "Runs ordered destructive bmesh operations (subdivide, extrude, bevel, inset, smooth, noise_displace, merge_by_distance, ...) on an existing mesh. Use modifier.add for non-destructive edits.".into(),
            description: "Transactional: if any operation fails, the mesh is left unchanged.\nUse mesh.from_data to build exact topology from scratch.".into(),
            side_effects: "Rewrites the object's mesh vertices/edges/faces and shading flags; modifiers, materials and the object transform are untouched.".into(),
            cost_hint: "Grows with vertex count times number of operations.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Mesh object to edit."},
                    "ops": ops_schema()
                },
                "required": ["object", "ops"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "vertices": {"type": "integer", "minimum": 0, "description": "Vertex count after the pipeline."},
                    "edges": {"type": "integer", "minimum": 0, "description": "Edge count after the pipeline."},
                    "polygons": {"type": "integer", "minimum": 0, "description": "Face count after the pipeline."},
                    "bbox": bbox_schema(),
                    "ops_applied": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Operation names in applied order."
                    }
                },
                "required": ["object", "vertices", "edges", "polygons", "bbox"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "object": "Cube",
                        "ops": [
                            {"op": "subdivide", "cuts": 2},
                            {"op": "noise_displace", "strength": 0.05, "scale": 1.5, "seed": 3},
                            {"op": "gaussian_deform", "center": [0, 0, 1], "radius": 0.8, "delta": 0.2},
                            {"op": "smooth", "factor": 0.5, "iterations": 2},
                            {"op": "bevel", "offset": 0.02, "segments": 2, "affect": "EDGES"},
                            {"op": "recalc_normals"}
                        ]
                    }),
                    note: "Sculpt a bumpy, rounded cube from a primitive".into()
                },
                CommandExample {
                    params: json!({
                        "object": "Head",
                        "ops": [
                            {"op": "extrude", "offset": [0, 0, 0.1], "selection": {"faces": [0]}},
                            {"op": "triangulate"},
                            {"op": "set_smooth_shading", "smooth": true}
                        ]
                    }),
                    note: "Extrude one face, triangulate and smooth-shade".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "mesh.from_data".into(),
            category: "mesh".into(),
            summary: "Create a mesh object, or replace an existing mesh's geometry, from explicit vertices, edges, faces and UVs. Use object.create for standard primitives.".into(),
            description: "Replacement is in place: materials, modifier stack and object transform are kept; shape keys are lost.\nNew objects are linked into the scene collection.\nUses no operators.\nUse mesh.bmesh_ops to edit existing topology, object.join to combine meshes.".into(),
            side_effects: "Creates a new mesh object, or overwrites the geometry and drops the shape keys of an existing one.".into(),
            cost_hint: "Grows with vertices, faces and UVs.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "default": "Mesh", "description": "Object name for a new mesh object; an existing mesh object with this name is replaced instead."
                    },
                    "object": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Existing mesh object whose geometry is replaced; takes precedence over 'name'."
                    },
                    "vertices": {
                        "type": "array",
                        "minItems": 1,
                        "items": vec3("Vertex position in object-local metres."),
                        "description": "Vertex coordinates as [x, y, z] triplets in metres."
                    },
                    "edges": {
                        "type": "array",
                        "items": {
                            "type": "array",
                            "items": {"type": "integer", "minimum": 0},
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "description": "Wire edges as [a, b] vertex-index pairs; faces generate their own edges."
                    },
                    "faces": {
                        "type": "array",
                        "items": {
                            "type": "array",
                            "items": {"type": "integer", "minimum": 0},
                            "minItems": 3
                        },
                        "description": "Faces as ordered lists of 3 or more vertex indices; winding sets the normal direction."
                    },
                    "uvs": {
                        "type": "array",
                        "items": {
                            "type": "array",
                            "items": {"type": "number"},
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "description": "UV coordinates as [u, v] pairs, one per vertex or one per mesh loop; length must match the vertex count or the total loop count exactly."
                    },
                    "uv_name": {
                        "type": "string",
                        "minLength": 1,
                        "default": "UVMap", "description": "UV layer name."
                    },
                    "smooth": {
                        "type": "boolean",
                        "default": false, "description": "Smooth-shade every face instead of flat."
                    },
                    "location": vec3_default("Object location in metres for a newly created object; ignored when replacing geometry.", json!([0, 0, 0]))
                },
                "required": ["vertices"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "vertices": {"type": "integer", "minimum": 0},
                    "edges": {"type": "integer", "minimum": 0},
                    "polygons": {"type": "integer", "minimum": 0, "description": "Face count."},
                    "uvs": {"type": "integer", "description": "UV loop pairs written."},
                    "created": {"type": "boolean", "description": "True for a new object, false when existing geometry was replaced."},
                    "bbox": bbox_schema()
                },
                "required": ["object", "vertices", "edges", "polygons", "created", "bbox"]
            }),
            examples: vec![
                CommandExample {
                    params: json!({
                        "name": "Pyramid",
                        "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0], [0, 0, 1.5]],
                        "faces": [[0, 1, 2, 3], [0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]]
                    }),
                    note: "Square pyramid with a quad base and four triangle sides".into()
                },
                CommandExample {
                    params: json!({
                        "name": "Quad",
                        "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0]],
                        "faces": [[0, 1, 2, 3]],
                        "uvs": [[0, 0], [1, 0], [1, 1], [0, 1]],
                        "smooth": false
                    }),
                    note: "Single quad with per-vertex UVs".into()
                }
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene
        },
        CommandSpec {
            name: "mesh.vertex_groups".into(),
            category: "mesh".into(),
            summary: "Creates vertex groups and sets their weights in bulk, and removes or clears groups on a mesh object. Pair with modifier.add ARMATURE to skin a mesh.".into(),
            description: "Sparse: indices plus weights of equal length, or indices plus one number for all.\nDense: weights alone, one per vertex; 0 leaves the vertex unassigned and unassigns an assigned one.\nWeights are clamped to 0..1.\nIn script.run, bulk.vertex_groups writes typed arrays and bulk.vertex_group_weights reads weights.".into(),
            side_effects: "Mesh vertex groups and their weights; marks the scene dirty.".into(),
            cost_hint: "Cheap; grows with the number of weights.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Mesh object."},
                    "groups": {
                        "type": "array",
                        "description": "Vertex groups to create or update with weights; a named group is created when missing.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string", "minLength": 1, "description": "Vertex group name; an ARMATURE modifier matches it to a bone name."},
                                "indices": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Vertex indices to weight; omit to give one weight per vertex."},
                                "weights": {"type": ["array", "number"], "items": {"type": "number"}, "description": "One weight per index (or per vertex when indices is omitted), or a single number applied to all."},
                                "mode": {"type": "string", "enum": ["REPLACE", "ADD", "SUBTRACT"], "default": "REPLACE", "description": "SUBTRACT drops vertices whose weight reaches 0."}
                            },
                            "required": ["name", "weights"],
                            "additionalProperties": false
                        }
                    },
                    "remove": {"type": "array", "items": {"type": "string"}, "description": "Vertex group names to delete."},
                    "clear": {"type": "boolean", "description": "Delete every existing vertex group first."}
                },
                "required": ["object"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string"},
                    "vertices": {"type": "integer", "minimum": 0},
                    "groups": {
                        "type": "array",
                        "description": "Every vertex group of the mesh afterwards.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "index": {"type": "integer", "minimum": 0},
                                "assigned": {"type": "integer", "minimum": 0, "description": "Vertices holding a weight in the group."}
                            },
                            "required": ["name", "index", "assigned"],
                            "additionalProperties": false
                        }
                    },
                    "removed": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["object", "vertices", "groups", "removed"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"object": "Body", "groups": [{"name": "thigh.L", "indices": [0, 1, 2, 3], "weights": [1, 1, 0.5, 0.25]}, {"name": "spine", "indices": [4, 5], "weights": 1}]}),
                    note: "Sparse weights for two bones' groups".into(),
                },
                CommandExample {
                    params: json!({"object": "Body", "remove": ["old"]}),
                    note: "Delete a vertex group".into(),
                },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        }
    ]
}
