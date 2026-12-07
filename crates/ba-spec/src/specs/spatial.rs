use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn vec3(description: &str) -> Value {
    json!({"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3, "description": description})
}

fn nullable_vec3(description: &str) -> Value {
    json!({"anyOf": [vec3(description), {"type": "null"}], "description": description})
}

fn names(description: &str) -> Value {
    json!({"type": "array", "items": {"type": "string", "minLength": 1}, "description": description})
}

fn rect(description: &str) -> Value {
    json!({
        "anyOf": [
            {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4},
            {"type": "null"}
        ],
        "description": description
    })
}

fn depth_pair(description: &str) -> Value {
    json!({
        "anyOf": [
            {"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2},
            {"type": "null"}
        ],
        "description": description
    })
}

fn number_or_range(description: &str) -> Value {
    json!({
        "anyOf": [
            {"type": "number"},
            {
                "type": "object",
                "properties": {"min": {"type": "number"}, "max": {"type": "number"}},
                "required": ["min", "max"]
            },
            {"type": "null"}
        ],
        "description": description
    })
}

fn edges(description: &str) -> Value {
    json!({"type": "array", "items": {"type": "string", "enum": ["left", "right", "bottom", "top"]}, "description": description})
}

fn camera_param() -> Value {
    json!({"type": "string", "minLength": 1, "description": "Camera object name. Defaults to the camera Blender renders each frame with: the timeline marker's bound camera (as marker.shots resolves it), else the scene's active camera."})
}

fn exact_param() -> Value {
    json!({"type": "boolean", "default": false, "description": "Project every evaluated mesh vertex instead of the eight world bounding-box corners. Tighter for rotated or irregular meshes; costs a pass over the vertices. Objects without a mesh fall back to their bounds."})
}

fn include_children_param(what: &str) -> Value {
    json!({"type": "boolean", "default": false, "description": format!("Treat each listed object as itself plus its descendants: {what}. Members are those with geometry (descendants hidden from render skipped), so an armature or empty stands for its meshes.")})
}

fn occlusion_param() -> Value {
    json!({"type": "boolean", "default": false, "description": "Also report what hides each object (row field occlusion): the scene's renderable geometry goes into a small CPU depth buffer (no GPU), giving the share of the object's in-frame pixels not hidden by other objects and the objects hiding it. Geometric occlusion: transparency is ignored (glass occludes), but faces whose material is volume-only (Volume linked, Surface not, e.g. haze) do not occlude; hide_render and camera-invisible objects do not occlude; instances occlude under their instancer's name."})
}

fn occlusion_resolution_param() -> Value {
    json!({"type": "integer", "minimum": 16, "maximum": 4096, "default": 512, "description": "Long side of the occlusion buffer in pixels (the frame's aspect is kept). Raise it for subjects only a few pixels across (occlusion.pixels)."})
}

fn occluded(parts: bool) -> Value {
    let mut props = json!({
        "unoccluded_fraction": number_or_range("Share of the object's in-frame pixels not hidden by other objects (1 = nothing in front); null when no pixel is in frame. Over a range {min, max} of the frames it is in frame."),
        "pixels": number_or_range("Pixels the object covers in the occlusion buffer (occlusion_buffer); few pixels mean a coarse fraction."),
        "min_frame": {"type": ["integer", "null"], "description": "Range rows: the frame with the smallest unoccluded_fraction."},
        "occluders": {
            "type": "array",
            "description": "Objects in front of it, most hiding first (at most five).",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "fraction": {"type": "number", "description": "Share of the object's in-frame pixels this one hides (range rows: its largest share)."},
                    "peak_frame": {"type": "integer", "description": "Range rows: frame of that largest share."},
                    "frames": {"type": "integer", "description": "Range rows: frames in which it hides any pixel."},
                    "frame_start": {"type": "integer", "description": "Range rows: first frame it hides any pixel."},
                    "frame_end": {"type": "integer", "description": "Range rows: last frame it hides any pixel."}
                },
                "required": ["name", "fraction"]
            }
        }
    });
    if parts {
        props["parts"] = json!({
            "type": "array",
            "description": "include_children: members partly hidden by anything, own group included (a lens over an eye), least visible first.",
            "items": occluded(false)
        });
    } else {
        props["name"] = json!({"type": "string"});
    }
    json!({"type": "object", "properties": props, "required": ["unoccluded_fraction", "pixels", "occluders"]})
}

fn projection_row() -> Value {
    json!({
        "type": "object",
        "description": "Where one object lands in the frame. Frame coordinates run 0..1 with (0, 0) at the bottom-left, like bpy_extras.object_utils.world_to_camera_view; values outside 0..1 are off-frame. Over a frame range the numeric fields become {min, max} and bounds/pixels/cropped/clipped are unions.",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string"},
            "in_frame": {"type": "boolean", "description": "Some of the object is inside the frame (in any frame of a range)."},
            "visible_fraction": number_or_range("Share of the object's projected extent that lies inside the frame (1 = fully in frame, 0 = out or behind). For an object crossing a perspective camera's near plane (clipped has near) the share is taken over view angles, since its projected extent grows without bound near the camera."),
            "frame_coverage": number_or_range("Share of the frame area covered by the object's projected extent (clipped to the frame)."),
            "bounds": rect("Projected extent [u_min, v_min, u_max, v_max] in frame coordinates; null when the object is entirely behind the camera."),
            "pixels": rect("The same extent in render pixels [x_min, y_min, x_max, y_max] with the image's top-left origin (resolution times percentage)."),
            "cropped": edges("Frame edges that cut the object (only when it is partly in frame)."),
            "distance": number_or_range("Distance from the camera to the centre of the object's world bounding box."),
            "depth": depth_pair("[nearest, farthest] depth along the camera's view axis of the projected points; null when behind."),
            "behind_camera": {"type": "boolean", "description": "Every point is behind the camera's near clip plane. Single-frame rows only."},
            "frames_in_frame": {"type": "integer", "description": "Frames in which the object is in frame. Range rows only."},
            "frames_behind": {"type": "integer", "description": "Frames in which the object is entirely behind the camera. Range rows only."},
            "clipped": {"type": "array", "items": {"type": "string", "enum": ["near", "far"]}, "description": "The object crosses the near clip plane (part is behind the camera) or extends past clip_end."},
            "source": {"type": "string", "enum": ["bounds", "mesh", "origin", "hierarchy_bounds", "hierarchy_exact"], "description": "What was projected: bounding-box corners, evaluated mesh vertices (exact), the origin of an object without bounds, or (include_children) the union of the members' bounds or exact extents."},
            "included_count": {"type": "integer", "description": "include_children: objects projected as this one unit."},
            "note": {"type": "string", "description": "Present when the object crosses a perspective camera's near plane (in any frame of a range): its bounds and pixels extend past the frame, so read visible_fraction and frame_coverage."},
            "occlusion": {"anyOf": [occluded(true), {"type": "null"}], "description": "occlusion=true: how much of the object other objects hide, and which."}
        },
        "required": ["name", "type", "in_frame", "visible_fraction", "frame_coverage", "bounds", "pixels", "cropped", "distance", "depth", "clipped", "source"]
    })
}

fn hit_result() -> Value {
    json!({
        "type": "object",
        "properties": {
            "hit": {"type": "boolean"},
            "object": {"type": ["string", "null"], "description": "Object whose surface was hit."},
            "location": nullable_vec3("World-space hit point."),
            "normal": nullable_vec3("World-space unit face normal at the hit (geometric, not smoothed)."),
            "face_index": {"type": ["integer", "null"], "description": "Polygon index in the evaluated mesh."},
            "distance": {"type": ["number", "null"], "description": "Distance from the ray origin to the hit."}
        },
        "required": ["hit", "object", "location", "normal", "face_index", "distance"]
    })
}

fn fit_state() -> Value {
    json!({
        "type": "object",
        "properties": {
            "location": vec3("Camera world location."),
            "lens": {"type": "number"},
            "ortho_scale": {"type": "number"},
            "fill": {"type": ["number", "null"], "description": "The group's share of the frame along fill_axis (max: the larger of its width share and height share)."},
            "bounds": rect("Group extent [u_min, v_min, u_max, v_max] in frame coordinates."),
            "cropped": edges("Frame edges cutting the group."),
            "near_clipped": {"type": "boolean", "description": "Part of the group is behind the camera."}
        },
        "required": ["location", "lens", "ortho_scale", "fill", "bounds", "cropped", "near_clipped"]
    })
}

fn surface_filter_props() -> serde_json::Map<String, Value> {
    let v = json!({
        "objects": names("Only these objects are hit-tested. Defaults to every renderable object of the view layer."),
        "exclude": names("Objects never hit.")
    });
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

pub fn specs() -> Vec<CommandSpec> {
    let mut raycast_props = surface_filter_props();
    raycast_props.insert("origin".into(), vec3("World-space ray origin."));
    raycast_props.insert(
        "direction".into(),
        vec3("World-space ray direction (any non-zero length)."),
    );
    raycast_props.insert("max_distance".into(), json!({"type": "number", "exclusiveMinimum": 0.0, "description": "Ignore hits farther than this (default unlimited)."}));

    let mut drop_props = surface_filter_props();
    drop_props.insert(
        "name".into(),
        json!({"type": "string", "minLength": 1, "description": "Object to drop."}),
    );
    drop_props.insert("align_to_normal".into(), json!({"type": "boolean", "default": false, "description": "Also rotate the object so its local +Z follows the surface normal at the nearest hit, pivoting on the contact point."}));
    drop_props.insert("offset".into(), json!({"type": "number", "default": 0.0, "description": "Gap to leave above the surface (negative sinks the object in)."}));
    drop_props.insert("max_distance".into(), json!({"type": "number", "exclusiveMinimum": 0.0, "description": "Only land on surfaces at most this far below the object's lowest point."}));

    vec![
        CommandSpec {
            name: "camera.project".into(),
            category: "camera".into(),
            summary: "Report where given objects land in a camera's frame (screen bounds, coverage, cropping, behind the camera; with occlusion:true what hides them) at one frame or across a range, without rendering. Use camera.visible to list everything in shot.".into(),
            description: "Projects objects through a camera using Blender's view plane (resolution and pixel aspect, sensor fit, lens shift, perspective or orthographic) and reports per object the frame-space and pixel bounds, the share of its projected extent inside the frame, the share of the frame it covers, which frame edges crop it, its distance and depth, and whether it is behind the camera or crosses the clip range. Frame coordinates follow bpy_extras.object_utils.world_to_camera_view (0..1, bottom-left origin); pixels use the image's top-left origin. By default the eight world bounding-box corners are projected (parts behind the camera are clipped at the near plane); exact=true projects every evaluated mesh vertex, plus where mesh edges cross the near plane. frame evaluates one frame; include_children=true projects each listed object together with its descendants as one unit (the evaluated geometry of the object and every descendant with geometry, so an armature reads as the meshes it deforms rather than its bones), reported under the listed name with source hierarchy_bounds or hierarchy_exact and included_count. frame_start/frame_end/frame_step evaluate a range and return one min/max summary row per object, plus per-frame rows with per_frame=true. Without camera, each frame goes through the camera Blender renders it with, so ranges follow marker camera switches (cameras lists them). Geometry is evaluated with viewport settings. occlusion=true adds per row how much of the object other objects hide and which (faces behind props, one figure in front of another); with include_children, parts lists members hidden by anything, their own group included; over a range the fractions become {min, max} with min_frame, and each occluder says when it is in front.".into(),
            when_to_use: "Use to check framing without rendering: is the subject in shot, cropped, too small, or behind the camera across a shot. Use camera.visible to list what a camera sees, camera.fit to compute a framing, and scene.object_inspect for raw world bounds.".into(),
            side_effects: "None. A frame or range temporarily changes the scene frame for evaluation and restores it.".into(),
            cost_hint: "Cheap per frame; each extra frame is one scene evaluation; exact:true walks mesh vertices; occlusion:true rasterizes the scene's triangles per frame.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "camera": camera_param(),
                    "objects": names("Objects to project. Defaults to every renderable geometry object of the view layer."),
                    "frame": {"type": "integer", "description": "Evaluate at this frame (default: the current frame)."},
                    "frame_start": {"type": "integer", "description": "First frame of a range (defaults to the scene start when only frame_end is given)."},
                    "frame_end": {"type": "integer", "description": "Last frame of a range (defaults to the scene end when only frame_start is given)."},
                    "frame_step": {"type": "integer", "minimum": 1, "default": 1, "description": "Step through the range."},
                    "per_frame": {"type": "boolean", "default": false, "description": "With a range, also return one row per object per frame."},
                    "exact": exact_param(),
                    "include_children": include_children_param("one row per listed object for the union of its members (needs objects)"),
                    "occlusion": occlusion_param(),
                    "occlusion_resolution": occlusion_resolution_param()
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "camera": {"type": "string", "description": "Camera projected through (the first frame's when markers switch cameras)."},
                    "resolution": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2, "description": "Render size in pixels [width, height] (resolution times percentage)."},
                    "frame_start": {"type": "integer"},
                    "frame_end": {"type": "integer"},
                    "frame_count": {"type": "integer"},
                    "objects": {"type": "array", "items": projection_row(), "description": "One row per object: values at the frame, or min/max summaries over a range."},
                    "cameras": {
                        "type": "array",
                        "description": "Present when timeline markers switch cameras inside the range: consecutive evaluated frames per camera.",
                        "items": {
                            "type": "object",
                            "properties": {"camera": {"type": "string"}, "frame_start": {"type": "integer"}, "frame_end": {"type": "integer"}},
                            "required": ["camera", "frame_start", "frame_end"]
                        }
                    },
                    "per_frame": {
                        "type": "array",
                        "description": "Present with per_frame=true.",
                        "items": {
                            "type": "object",
                            "properties": {"frame": {"type": "integer"}, "camera": {"type": "string"}, "objects": {"type": "array", "items": projection_row()}},
                            "required": ["frame", "camera", "objects"]
                        }
                    },
                    "occlusion_buffer": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2, "description": "occlusion=true: size of the occlusion buffer [width, height]."},
                    "hint": {"type": "string", "description": "Present without exact=true: bounding-box corners were projected."}
                },
                "required": ["camera", "resolution", "frame_start", "frame_end", "frame_count", "objects"]
            }),
            examples: vec![
                CommandExample { params: json!({"objects": ["Cube"]}), note: "Where the cube sits in the active camera's frame now.".into() },
                CommandExample { params: json!({"camera": "Camera", "objects": ["Cube"], "frame_start": 1, "frame_end": 48, "exact": true}), note: "Min/max framing of the cube's mesh over frames 1-48.".into() },
                CommandExample { params: json!({"objects": ["Rig"], "include_children": true, "exact": true}), note: "Framing of a rigged figure: the deformed meshes under the armature as one unit.".into() },
                CommandExample { params: json!({"objects": ["Hero", "Villain"], "include_children": true, "occlusion": true, "frame_start": 1, "frame_end": 120, "frame_step": 4}), note: "How much of each figure is hidden over the shot, by what and when; parts names hidden faces or eyes.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "camera.visible".into(),
            category: "camera".into(),
            summary: "List the renderable objects inside a camera's frame, largest coverage first. Use camera.project for specific objects or frame ranges and render.preview to see pixels.".into(),
            description: "Projects every renderable geometry object of the view layer (render-enabled collection and object) through the camera, keeps those with some part inside the frame and in front of the camera, and orders them by the share of the frame they cover (ties: nearest first). Rows have the same fields as camera.project. min_coverage drops small objects and limit caps the list. Uses bounding-box corners unless exact=true. Each renderable object is its own row (there is no include_children here: an armature or empty is not renderable, its meshes are listed); use camera.project with include_children to treat a hierarchy as one subject. In frame ignores occlusion (an object behind a wall still counts); occlusion=true adds what hides each listed row.".into(),
            when_to_use: "Use to learn what a shot contains, find stray objects in frame, or pick the dominant subject. Use camera.project for specific objects or frame ranges, and render.preview to see the actual image.".into(),
            side_effects: "None. frame temporarily changes the scene frame and restores it.".into(),
            cost_hint: "Cheap; exact:true walks every mesh's vertices; occlusion:true rasterizes the scene's triangles.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "camera": camera_param(),
                    "frame": {"type": "integer", "description": "Evaluate at this frame (default: the current frame)."},
                    "min_coverage": {"type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.0, "description": "Only list objects covering at least this share of the frame."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Return at most this many rows (visible_count still counts all)."},
                    "exact": exact_param(),
                    "occlusion": occlusion_param(),
                    "occlusion_resolution": occlusion_resolution_param()
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "camera": {"type": "string"},
                    "frame": {"type": "integer"},
                    "resolution": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                    "candidates": {"type": "integer", "description": "Renderable geometry objects tested."},
                    "visible_count": {"type": "integer", "description": "Objects in frame (before limit)."},
                    "occlusion_buffer": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2, "description": "occlusion=true: size of the occlusion buffer [width, height]."},
                    "objects": {"type": "array", "items": projection_row()}
                },
                "required": ["camera", "frame", "resolution", "candidates", "visible_count", "objects"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Everything the active camera sees now.".into() },
                CommandExample { params: json!({"camera": "Camera", "frame": 24, "min_coverage": 0.01, "limit": 10}), note: "The ten largest objects in frame at frame 24.".into() },
                CommandExample { params: json!({"occlusion": true}), note: "Everything in frame now and how much of each is actually seen.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "camera.fit".into(),
            category: "camera".into(),
            summary: "Compute the camera distance or focal length that frames given objects at a target fill, at one frame or across a frame range; writes it only with apply:true. Use camera.project to check a framing without changing anything.".into(),
            description: "Frames the objects' combined bounding boxes (exact=true: evaluated mesh vertices, as camera.project measures them) so they span fill of the frame along fill_axis: max (default) = whichever of the width share (group width / frame width) and height share binds, width or height = that share only (fill 0.6 with fill_axis width = 60% of the frame width). Keeps the camera's direction. mode distance (default, perspective only) moves the camera along its own axes: sideways to centre the group in the frame (center=true, default) and along the view axis to reach the fill; center=false only dollies along the current view axis. mode lens keeps the camera where it is and scales the focal length (or ortho_scale for orthographic cameras), which zooms around the principal point and needs the group entirely in front of the camera. frame_start/frame_end/frame_step fit one camera to the union of the objects over those frames (each frame through that frame's camera), so the fill applies to the union and every frame lies inside it (fill_mode min_frame instead makes every frame reach at least fill, keeping the union in frame); per_frame reports each frame's fill, visible share and cropped edges. Without camera the frames' marker camera is used, and a range spanning several marker cameras is refused. Dry run by default: the result reports the framing before and after; apply=true writes the new camera world matrix (distance) or lens/ortho_scale (lens). Animated camera properties are overwritten by their F-curves on the next frame change: when an F-curve or driver sets a fitted channel (location for distance, lens or ortho_scale for lens), warnings names it, on a dry run too.".into(),
            when_to_use: "Use to set up or correct a shot around a subject instead of guessing camera values and re-rendering. Use camera.project to check an existing framing, camera.configure to set explicit camera values or aim with look_at, and object.transform to move the camera freely.".into(),
            side_effects: "None unless apply=true; then the camera object's world transform (distance) or its camera data's lens/ortho_scale (lens) changes.".into(),
            cost_hint: "Cheap; one scene evaluation per frame; exact:true in distance mode re-evaluates a few times.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "camera": camera_param(),
                    "objects": names("Objects to frame (their world bounding boxes together)."),
                    "include_children": include_children_param("the group is every member's bounds"),
                    "fill": {"type": "number", "exclusiveMinimum": 0.0, "maximum": 10.0, "default": 0.8, "description": "Target share of the frame along fill_axis."},
                    "fill_axis": {"type": "string", "enum": ["max", "width", "height"], "default": "max", "description": "What fill measures: width share, height share, or the larger of the two."},
                    "fill_mode": {"type": "string", "enum": ["union", "min_frame"], "default": "union", "description": "Over a frame range: union fits the union of all frames to fill; min_frame makes every frame reach at least fill while the union stays in frame (binding_frame names the smallest)."},
                    "mode": {"type": "string", "enum": ["distance", "lens"], "default": "distance", "description": "distance moves the camera (perspective only); lens changes the focal length, or ortho_scale for orthographic cameras."},
                    "center": {"type": "boolean", "default": true, "description": "distance mode: also move sideways so the group is centred in the frame. false dollies along the current view axis only."},
                    "frame": {"type": "integer", "description": "Evaluate objects and camera at this frame (default: the current frame)."},
                    "frame_start": {"type": "integer", "description": "First frame of a range to fit across (defaults to the scene start when only frame_end is given)."},
                    "frame_end": {"type": "integer", "description": "Last frame of the range (defaults to the scene end when only frame_start is given)."},
                    "frame_step": {"type": "integer", "minimum": 1, "default": 1, "description": "Step through the range."},
                    "exact": {"type": "boolean", "default": false, "description": "Measure evaluated mesh vertices instead of bounding boxes (objects without a mesh use their bounds). distance mode re-measures from each candidate position."},
                    "apply": {"type": "boolean", "default": false, "description": "Write the result to the camera. Default false: report only."}
                },
                "required": ["objects"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "camera": {"type": "string"},
                    "mode": {"type": "string", "enum": ["distance", "lens"]},
                    "frame": {"type": "integer", "description": "First evaluated frame."},
                    "frame_count": {"type": "integer"},
                    "source": {"type": "string", "enum": ["bounds", "mesh"], "description": "What was measured: bounding-box corners, or evaluated mesh vertices (exact)."},
                    "fill_target": {"type": "number"},
                    "fill_axis": {"type": "string", "enum": ["max", "width", "height"]},
                    "fill_mode": {"type": "string", "enum": ["union", "min_frame"]},
                    "binding_frame": {"type": "integer", "description": "min_frame over several frames: the frame with the smallest fill after the fit."},
                    "applied": {"type": "boolean"},
                    "converged": {"type": "boolean", "description": "The fit reached the target fill (and centring): false when the distance solve did not converge or, for min_frame, when reaching fill would push the group out of the frame (warnings says so)."},
                    "before": fit_state(),
                    "after": fit_state(),
                    "warnings": {"type": "array", "items": {"type": "string"}, "description": "Present when F-curves or drivers set a fitted channel, naming them (the next frame change replaces the fit with the animated value), or when min_frame falls short of fill."},
                    "per_frame": {
                        "type": "array",
                        "description": "Present for several frames: the framing after the fit at each frame.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "frame": {"type": "integer"},
                                "fill": {"type": ["number", "null"], "description": "Share of the frame along fill_axis."},
                                "visible_fraction": {"type": "number", "description": "Share of the group inside the frame (1 = fully in frame)."},
                                "cropped": edges("Frame edges cutting the group.")
                            },
                            "required": ["frame", "fill", "visible_fraction", "cropped"]
                        }
                    }
                },
                "required": ["camera", "mode", "frame", "frame_count", "source", "fill_target", "fill_axis", "applied", "converged", "before", "after"]
            }),
            examples: vec![
                CommandExample { params: json!({"objects": ["Cube"]}), note: "Dry run: where the active camera would move to frame the cube at 80%.".into() },
                CommandExample { params: json!({"camera": "Camera", "objects": ["Cube", "Statue"], "fill": 0.6, "mode": "lens", "apply": true}), note: "Zoom the camera so both objects fill 60% of the frame.".into() },
                CommandExample { params: json!({"camera": "CamA", "objects": ["Ball"], "frame_start": 1, "frame_end": 48, "frame_step": 47, "fill": 0.4, "fill_axis": "height", "exact": true}), note: "One position from which the ball's mesh spans 40% of the frame height over its first and last frame together.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "scene.raycast".into(),
            category: "scene".into(),
            summary: "Cast a ray against evaluated mesh surfaces and return the first hit (object, point, normal, face, distance). Use object.drop to rest an object on the surface below it.".into(),
            description: "Casts one world-space ray against the evaluated (modifiers applied, viewport settings) meshes of the renderable objects of the view layer, or of the objects listed in objects, skipping those in exclude, and returns the nearest hit: object name, world location, world face normal, polygon index and distance. hit=false with null fields when nothing is hit within max_distance. Curves, text and other objects that evaluate to a mesh are included; instances (collection instances, geometry-node instances) are not.".into(),
            when_to_use: "Use for placement and line-of-sight checks: find the floor under a point, the surface in front of a camera, or whether something blocks a view. Use object.drop to move an object down onto a surface, and scene.overlaps for intersections between objects.".into(),
            side_effects: "None; read-only.".into(),
            cost_hint: "Cheap; the first query on a changed mesh builds its BVH.".into(),
            params_schema: json!({
                "type": "object",
                "properties": raycast_props,
                "required": ["origin", "direction"],
                "additionalProperties": false
            }),
            result_schema: hit_result(),
            examples: vec![
                CommandExample { params: json!({"origin": [0.0, 0.0, 10.0], "direction": [0.0, 0.0, -1.0]}), note: "What is straight below (0, 0, 10)?".into() },
                CommandExample { params: json!({"origin": [0.0, -5.0, 1.0], "direction": [0.0, 1.0, 0.0], "max_distance": 20.0, "exclude": ["Cube"]}), note: "First surface along +Y, ignoring the cube.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "object.drop".into(),
            category: "object".into(),
            summary: "Move an object straight down until it rests on the surface below (optionally only the given surface objects). Use scene.raycast to only query a surface and object.transform for explicit moves.".into(),
            description: "Casts five rays straight down (world -Z) from just above the object's lowest world bounding-box point (bottom-face centre and corners) against evaluated meshes, excluding the object and its children, and moves the object down (or up, with a negative distance from offset) by the nearest hit distance so its bounding box touches the highest surface under its footprint. offset leaves a gap. align_to_normal=true additionally rotates the object so its local +Z follows the hit surface normal, pivoting on the contact point (off by default). objects/exclude restrict which surfaces count. When nothing is below, or the object already rests there, it is not moved and moved=false is returned with the reason. The move is written as a world matrix, so parented objects keep their parent.".into(),
            when_to_use: "Use to place props on floors, tables or terrain without computing heights. Use scene.raycast to only query a surface, and object.transform for explicit moves.".into(),
            side_effects: "Changes the object's transform (location; rotation too with align_to_normal) when a surface is found. Children move with it.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": drop_props,
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "moved": {"type": "boolean"},
                    "reason": {"type": ["string", "null"], "description": "Why the object was not moved."},
                    "hit": hit_result(),
                    "delta": vec3("World-space change of the object's origin."),
                    "location_before": vec3("World-space origin before."),
                    "location_after": vec3("World-space origin after."),
                    "aligned": {"type": "boolean"}
                },
                "required": ["name", "moved", "reason", "hit", "delta", "location_before", "location_after", "aligned"]
            }),
            examples: vec![
                CommandExample { params: json!({"name": "Cube"}), note: "Rest the cube on whatever is below it.".into() },
                CommandExample { params: json!({"name": "Statue", "objects": ["Terrain"], "align_to_normal": true}), note: "Place the statue on the terrain, tilted to the slope.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "scene.overlaps".into(),
            category: "scene".into(),
            summary: "Find pairs of objects that overlap, by world bounding boxes or, with exact:true, by mesh intersection. Use scene.raycast for point and line-of-sight queries.".into(),
            description: "Tests pairs of objects for overlap. Without against, every pair within objects (default: every renderable geometry object of the view layer) is tested; with against, only pairs between objects and against. The default mode compares world axis-aligned bounding boxes and reports the overlap box, its volume and its share of the smaller box. exact=true then tests the evaluated mesh triangles of each box-overlapping pair (BVH overlap plus triangle-triangle intersection) and keeps only pairs whose surfaces intersect or where one mesh lies entirely inside the other (contained, by ray parity; meshes should be closed), reporting the intersecting triangle count and the bounds of the intersection. Surfaces that only touch (an object resting on a floor, faces meeting along an edge) are not counted, and neither are overlaps confined to coplanar faces. include_children=true replaces each name in objects and against by its members (itself when it has geometry plus every descendant with geometry, render-hidden descendants skipped), so objects [figure rig] against [desk] tests the figure's meshes against the desk. ignore_same_hierarchy=true skips pairs from one hierarchy: with include_children, objects that came from the same listed object (the nearest listed ancestor-or-self); otherwise objects with the same top-level ancestor (one is the other's ancestor, or they share one), so a scene parented under one set empty counts as a single hierarchy unless include_children lists its parts. gap=true also lists the checked pairs that do not overlap with the distance between their bounding boxes (not the nearest-surface distance, which can be larger). frame evaluates another frame.".into(),
            when_to_use: "Use to find interpenetrating props, characters clipping through sets, or objects stacked by mistake. Use scene.raycast for placement queries and object.drop to rest an object on a surface.".into(),
            side_effects: "None. frame temporarily changes the scene frame and restores it.".into(),
            cost_hint: "Cheap with bounding boxes; exact:true grows with triangle counts.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "objects": names("Objects to test. Defaults to every renderable geometry object of the view layer."),
                    "against": names("Test objects only against these (pairs between the two sets)."),
                    "exact": {"type": "boolean", "default": false, "description": "Confirm bounding-box overlaps with evaluated mesh triangle intersection and containment."},
                    "include_children": include_children_param("objects and against expand to their members"),
                    "ignore_same_hierarchy": {"type": "boolean", "default": false, "description": "Skip pairs within one hierarchy. With include_children: from the same listed object; otherwise: the same top-level ancestor."},
                    "frame": {"type": "integer", "description": "Evaluate at this frame (default: the current frame)."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Return at most this many pairs (overlap_count still counts all), and gaps."},
                    "gap": {"type": "boolean", "default": false, "description": "Also list each checked pair that does not overlap, with the distance between their bounding boxes (gaps)."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "mode": {"type": "string", "enum": ["aabb", "exact"]},
                    "frame": {"type": "integer"},
                    "objects_checked": {"type": "integer"},
                    "aabb_candidates": {"type": "integer", "description": "Pairs whose world bounding boxes overlap."},
                    "overlap_count": {"type": "integer", "description": "Pairs reported (before limit)."},
                    "skipped_same_hierarchy": {"type": "integer", "description": "ignore_same_hierarchy: bounding-box-overlapping pairs skipped."},
                    "gaps": {
                        "type": "array",
                        "description": "gap: checked pairs that do not overlap, nearest first.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "a": {"type": "string"},
                                "b": {"type": "string"},
                                "distance": {"type": "number", "description": "Distance between the world bounding boxes: a lower bound on the surface clearance, 0 when the boxes overlap but the meshes do not (exact)."}
                            },
                            "required": ["a", "b", "distance"]
                        }
                    },
                    "pairs": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "a": {"type": "string"},
                                "b": {"type": "string"},
                                "aabb_overlap": {
                                    "type": "object",
                                    "properties": {"min": vec3("Overlap box minimum."), "max": vec3("Overlap box maximum.")},
                                    "required": ["min", "max"]
                                },
                                "aabb_overlap_volume": {"type": "number"},
                                "aabb_overlap_fraction": {"type": "number", "description": "Overlap box volume over the smaller bounding-box volume."},
                                "intersecting_tris": {"type": "integer", "description": "exact: triangle pairs whose surfaces cross (touching pairs are not counted)."},
                                "intersection": {
                                    "anyOf": [
                                        {
                                            "type": "object",
                                            "properties": {"min": vec3("Minimum of the intersection segments."), "max": vec3("Maximum of the intersection segments.")},
                                            "required": ["min", "max"]
                                        },
                                        {"type": "null"}
                                    ],
                                    "description": "exact: bounds of where the surfaces intersect; null when only contained."
                                },
                                "contained": {"type": ["string", "null"], "enum": ["a_in_b", "b_in_a", null], "description": "exact: one mesh lies entirely inside the other without surface intersection."}
                            },
                            "required": ["a", "b", "aabb_overlap", "aabb_overlap_volume", "aabb_overlap_fraction"]
                        }
                    }
                },
                "required": ["mode", "frame", "objects_checked", "aabb_candidates", "overlap_count", "pairs"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "All bounding-box overlaps among renderable objects.".into() },
                CommandExample { params: json!({"objects": ["Cube"], "against": ["Statue", "Terrain"], "exact": true}), note: "Does the cube's mesh actually intersect the statue or the terrain?".into() },
                CommandExample { params: json!({"objects": ["Rig"], "against": ["Desk"], "include_children": true, "exact": true}), note: "Does the rigged figure's mesh intersect the desk?".into() },
                CommandExample { params: json!({"exact": true, "ignore_same_hierarchy": true}), note: "Intersections between separate hierarchies only (a figure's own parts are not reported).".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
