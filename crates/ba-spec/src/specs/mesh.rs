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

fn scalar_or_vec3(description: &str) -> Value {
    json!({
        "anyOf": [
            {"type": "number"},
            {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3}
        ],
        "description": description
    })
}

fn selection() -> Value {
    json!({
        "anyOf": [
            {"type": "string", "enum": ["all"]},
            {
                "type": "object",
                "properties": {
                    "verts": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Vertex indices to affect."},
                    "edges": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Edge indices to affect."},
                    "faces": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Polygon/face indices to affect."},
                    "indices": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Generic index list, interpreted against the operation's primary element kind."}
                },
                "additionalProperties": false
            }
        ],
        "description": (
            "Elements to affect: \"all\" (default) or index lists such as {\"faces\": [0, 1]} or \
             {\"verts\": [0, 2, 3]}, in the current bmesh order (earlier operations may change it). \
             A list of another kind is adapted (faces -> their vertices)."
        )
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
            "min": vec3("Minimum corner in object-local metres."),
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
        "description": (
            "Ordered bmesh operations applied sequentially to the object's mesh. Each entry uses \
             either an 'op' or 'type' discriminator naming exactly one operation, plus that \
             operation's parameters. Later operations see the geometry produced by earlier ones. \
             The whole pipeline is transactional: if any operation fails, the mesh is left untouched."
        ),
        "items": {
            "oneOf": [
                op(
                    "subdivide",
                    "Subdivide selected edges with optional smoothing and fractal displacement. Increases edge and face counts; use before noise_displace for a denser displacement mesh.",
                    json!({
                        "cuts": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Number of cuts per selected edge (default 1)."},
                        "smoothness": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Subdivision surface smoothing factor, 0 = linear and 1 = fully smoothed (default 0)."},
                        "fractal": {"type": "number", "minimum": 0.0, "description": "Random fractal displacement amount added to new vertices (default 0)."},
                        "seed": {"type": "integer", "description": "Deterministic fractal random seed."},
                        "use_grid_fill": {"type": "boolean", "description": "Fill subdivided regions with a grid instead of fans where possible."},
                        "selection": selection()
                    })
                ),
                op(
                    "extrude",
                    "Extrude selected faces (or edges) and move/scale the new geometry. Adds side walls along the old boundary.",
                    json!({
                        "offset": vec3("Translation applied to the extruded region in metres (default [0, 0, 0])."),
                        "scale": {"type": "number", "minimum": 0.0, "description": "Scale applied to the extruded region about its centre (default 1)."},
                        "selection": selection()
                    })
                ),
                op(
                    "bevel",
                    "Bevel selected edges or vertices, replacing sharp corners with rounded strips.",
                    json!({
                        "offset": {"type": "number", "minimum": 0.0, "description": "Bevel width in metres (default 0.05)."},
                        "segments": {"type": "integer", "minimum": 1, "maximum": 32, "description": "Number of bevel segments; more segments give a rounder result (default 2)."},
                        "affect": {"type": "string", "enum": ["EDGES", "VERTICES"], "description": "Whether to bevel edges or vertices (default EDGES)."},
                        "profile": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Bevel profile, 0 = concave and 1 = convex (default 0.5)."},
                        "clamp_overlap": {"type": "boolean", "description": "Clamp the offset so bevels do not overlap neighbouring geometry (default true)."},
                        "selection": selection()
                    })
                ),
                op(
                    "smooth",
                    "Relax vertex positions with iterative Laplacian-style smoothing. Shrinks fine detail; use small factors to preserve shape.",
                    json!({
                        "factor": {"type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Smoothing amount per iteration, 0..1 (default 0.5)."},
                        "iterations": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Number of smoothing passes (default 1)."},
                        "selection": selection()
                    })
                ),
                op(
                    "triangulate",
                    "Triangulate selected (or all) polygons, useful before export or collision work.",
                    json!({
                        "quad_method": {"type": "string", "enum": ["BEAUTY", "FIXED", "ALTERNATE", "SHORT_EDGE", "LONG_EDGE"], "description": "Algorithm used to split quads (default BEAUTY)."},
                        "ngon_method": {"type": "string", "enum": ["BEAUTY", "EAR_CLIP"], "description": "Algorithm used to split ngons (default BEAUTY)."},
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
                        "scale": scalar_or_vec3("Uniform scale factor, or per-axis factors [x, y, z] (default 1)."),
                        "center": vec3("Scale centre in object-local metres (default [0, 0, 0])."),
                        "axis_mask": {"type": "string", "enum": ["x", "y", "z", "xy", "xz", "yz", "xyz"], "description": "Axes that receive the scale; unscaled axes stay unchanged (default xyz)."},
                        "selection": selection()
                    })
                ),
                op(
                    "transform",
                    "Translate, rotate (XYZ Euler degrees) and uniformly scale vertices about the object origin, baking the transform into geometry.",
                    json!({
                        "translate": vec3("Translation in metres (default [0, 0, 0])."),
                        "rotate_degrees": vec3("XYZ Euler rotation in degrees (default [0, 0, 0])."),
                        "scale": scalar_or_vec3("Uniform scale factor, or per-axis factors (default 1)."),
                        "selection": selection()
                    })
                ),
                op(
                    "noise_displace",
                    "Displace vertices along their normals with deterministic multi-fractal procedural noise. Useful for terrain, bark or any organic surface variation.",
                    json!({
                        "strength": {"type": "number", "description": "Peak displacement in metres (default 0.1)."},
                        "scale": {"type": "number", "exclusiveMinimum": 0.0, "description": "Noise frequency in cycles per metre; larger values give finer detail (default 1)."},
                        "seed": {"type": "integer", "description": "Deterministic noise seed."},
                        "octaves": {"type": "integer", "minimum": 1, "maximum": 12, "description": "Number of fractal octaves; cost grows linearly with octaves (default 4)."},
                        "along_normal": {"type": "boolean", "description": "Displace along vertex normals when true; otherwise along 'direction' (default true)."},
                        "direction": vec3("Fixed displacement direction when along_normal=false (default [0, 0, 1])."),
                        "selection": selection()
                    })
                ),
                op(
                    "gaussian_deform",
                    "Apply a smooth Gaussian-weighted bump or dent, for cheeks, brows, jowls and other soft sculpt-like shaping.",
                    json!({
                        "center": vec3("Bump/dent centre in object-local metres."),
                        "radius": {"type": "number", "exclusiveMinimum": 0.0, "description": "Gaussian falloff radius in metres; vertices outside roughly 3x this distance barely move."},
                        "offset": vec3("Directional offset in metres, scaled by the Gaussian weight (default [0, 0, 0])."),
                        "delta": {"type": "number", "description": "Scalar offset in metres applied along the normal (default 0)."},
                        "along_normal": {"type": "boolean", "description": "Apply 'delta' along each vertex normal instead of using 'offset' (default true)."},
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
                        "thickness": {"type": "number", "minimum": 0.0, "description": "Inset width in metres (default 0.05)."},
                        "depth": {"type": "number", "description": "Inset depth in metres along the face normal (default 0)."},
                        "individual": {"type": "boolean", "description": "Inset each face separately instead of the region as a whole (default false)."},
                        "use_even_offset": {"type": "boolean", "description": "Keep the inset width even on non-flat corners (default true)."},
                        "selection": selection()
                    })
                ),
                op(
                    "set_smooth_shading",
                    "Toggle smooth or flat face shading for selected (or all) faces. Changes shading flags only, never geometry.",
                    json!({
                        "smooth": {"type": "boolean", "description": "True sets smooth shading, false sets flat shading (default true)."},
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
            summary: "Run an ordered list of destructive bmesh operations (subdivide, extrude, bevel, inset, smooth, noise displace, merge by distance, ...) on an existing mesh. Use modifier.add for non-destructive edits.".into(),
            description: (
                "Applies a sequential list of procedural bmesh edits to an existing mesh object without any \
                 operator calls, so it is fully headless-safe. Supported operations: subdivide, extrude, \
                 bevel, smooth, triangulate, recalc_normals, scale_verts, transform, noise_displace \
                 (multi-fractal noise along normals), gaussian_deform (smooth sculpt bump/dent), \
                 merge_by_distance, inset and set_smooth_shading. Every operation takes an optional \
                 selection of vertex/edge/face indices; the default affects all geometry. Geometry is \
                 written back atomically, so a failing operation leaves the mesh untouched. Returns the \
                 updated element counts and the object-local bounding box."
            ).into(),
            when_to_use: (
                "Use for procedural sculpting and topology cleanup on an existing mesh. Prefer mesh.from_data \
                 when constructing exact topology from scratch, and modifier.add (SUBSURF, DISPLACE, BEVEL, \
                 ...) when the edit must stay non-destructive and adjustable."
            ).into(),
            side_effects: (
                "Permanently rewrites the object's mesh vertices/edges/faces and shading flags. Selection \
                 indices refer to the bmesh order at that pipeline step, so verify counts with the returned \
                 result when chaining several operations. Does not touch modifiers, materials or the transform."
            ).into(),
            cost_hint: "Grows with vertices times operations.".into(),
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
                    "polygons": {"type": "integer", "minimum": 0, "description": "Face (polygon) count after the pipeline."},
                    "bbox": bbox_schema(),
                    "ops_applied": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Operation names in the order they were applied."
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
            summary: "Create a mesh object, or replace a mesh's geometry, from explicit vertices, edges, faces and UVs. Use object.create for standard primitives.".into(),
            description: (
                "Builds polygon geometry directly from explicit vertex coordinates, optional edge index \
                 pairs and face index lists. If 'object' (or 'name') matches an existing mesh object, its \
                 geometry is replaced in place while materials, modifiers and the object transform are \
                 preserved; otherwise a new object is linked into the scene collection. Optional UVs are \
                 written per vertex or per mesh loop, and smooth shading can be enabled. No operators are \
                 used, so the command is headless-safe. Returned bbox values are in object-local space."
            ).into(),
            when_to_use: (
                "Use when the topology is known exactly (procedural generators, imported point clouds, simple \
                 parametric shapes). Use object.create for standard primitives, object.join to combine \
                 existing meshes, and mesh.bmesh_ops to edit a mesh that already exists."
            ).into(),
            side_effects: (
                "Creates a new object or replaces the geometry of an existing mesh object. Replacing drops \
                 any previous shape keys on that mesh; material slots and the transform are kept. Snapshot \
                 first when overwriting an authored mesh."
            ).into(),
            cost_hint: "Grows with vertices, faces and UVs.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Object name for a new mesh object (default 'Mesh'); an existing mesh with this name is replaced."
                    },
                    "object": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Existing mesh object whose geometry should be replaced. Takes precedence over 'name'."
                    },
                    "vertices": {
                        "type": "array",
                        "minItems": 1,
                        "items": vec3("Vertex position in object-local metres."),
                        "description": "Vertex coordinates as [x, y, z] triplets."
                    },
                    "edges": {
                        "type": "array",
                        "items": {
                            "type": "array",
                            "items": {"type": "integer", "minimum": 0},
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "description": "Explicit edges as [a, b] vertex-index pairs. Faces create their own edges, so this is only needed for wire edges."
                    },
                    "faces": {
                        "type": "array",
                        "items": {
                            "type": "array",
                            "items": {"type": "integer", "minimum": 0},
                            "minItems": 3
                        },
                        "description": "Faces as ordered lists of 3+ vertex indices; winding determines the normal."
                    },
                    "uvs": {
                        "type": "array",
                        "items": {
                            "type": "array",
                            "items": {"type": "number"},
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "description": (
                            "UV coordinates as [u, v] pairs: either one pair per vertex or one pair per mesh loop. \
                             The length must match the vertex count or the total loop count exactly."
                        )
                    },
                    "uv_name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "UV layer name (default 'UVMap')."
                    },
                    "smooth": {
                        "type": "boolean",
                        "description": "Smooth-shade every face (default false = flat)."
                    },
                    "location": vec3("Object location in metres for a newly created object (default [0, 0, 0]). Ignored when replacing an existing mesh's geometry, which keeps the object transform.")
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
                    "polygons": {"type": "integer", "minimum": 0, "description": "Face (polygon) count."},
                    "uvs": {"type": "integer", "description": "Number of written UV loop pairs (0 when uvs is omitted)."},
                    "created": {"type": "boolean", "description": "True when a new object was created, false when existing geometry was replaced."},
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
            summary: "Create vertex groups and set their weights in bulk (sparse indices + weights, or one weight per vertex), remove or clear groups. Use with modifier.add ARMATURE to skin a mesh; in script.run, bulk.vertex_groups takes typed arrays.".into(),
            description: "Each group entry names a vertex group, created when missing. Sparse: indices (vertex indices) with weights of the same length, or one number for all of them. Dense: weights alone, one per vertex; 0 leaves (or makes) the vertex unassigned. mode REPLACE (default) sets the weights, ADD adds to them, SUBTRACT subtracts and drops vertices that reach 0; weights are clamped to 0..1. remove deletes groups, clear deletes every group first. No operators or selection.".into(),
            when_to_use: "Use for skin weights (an ARMATURE modifier with use_vertex_groups deforms by groups named like the bones) or any per-vertex mask (modifier and geometry-node vertex-group inputs). In script.run use bulk.vertex_groups for thousands of weights and bulk.vertex_group_weights to read them.".into(),
            side_effects: "Changes the mesh's vertex groups and weights; the scene is marked dirty.".into(),
            cost_hint: "Cheap; linear in the number of weights.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "object": {"type": "string", "minLength": 1, "description": "Mesh object."},
                    "groups": {
                        "type": "array",
                        "description": "Vertex groups to create or update, each with its weights.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string", "minLength": 1, "description": "Vertex group name (an ARMATURE modifier matches it to a bone)."},
                                "indices": {"type": "array", "items": {"type": "integer", "minimum": 0}, "description": "Vertex indices; omit for one weight per vertex."},
                                "weights": {"type": ["array", "number"], "items": {"type": "number"}, "description": "One weight per index (or per vertex without indices), or one number for every index."},
                                "mode": {"type": "string", "enum": ["REPLACE", "ADD", "SUBTRACT"], "default": "REPLACE"}
                            },
                            "required": ["name", "weights"],
                            "additionalProperties": false
                        }
                    },
                    "remove": {"type": "array", "items": {"type": "string"}, "description": "Vertex groups to delete."},
                    "clear": {"type": "boolean", "description": "Delete every vertex group first."}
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
                                "assigned": {"type": "integer", "minimum": 0, "description": "Vertices in the group."}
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
