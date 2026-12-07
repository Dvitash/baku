use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn marker() -> Value {
    json!({
        "type": "object",
        "properties": {
            "index": {"type": "integer", "description": "Position in scene.timeline_markers; decides ties between markers on the same frame."},
            "name": {"type": "string"},
            "frame": {"type": "integer"},
            "camera": {"type": ["string", "null"], "description": "Bound object (TimelineMarker.camera), or null."}
        },
        "required": ["index", "name", "frame", "camera"],
        "additionalProperties": false
    })
}

fn selector(action: &str) -> Value {
    json!({
        "name": {"type": "string", "description": format!("Name of the marker to {action}.")},
        "index": {"type": "integer", "minimum": 0, "description": "Index from marker.list; needed only when several markers share the name."}
    })
}

fn with(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        b.extend(e.clone());
    }
    base
}

fn shot() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Name of the marker that starts the shot."},
            "index": {"type": "integer", "description": "Marker's index in scene.timeline_markers."},
            "marker_frame": {"type": "integer", "description": "Marker's frame; may lie before frame_start."},
            "frame_start": {"type": "integer", "description": "First frame of the shot inside the range."},
            "frame_end": {"type": "integer", "description": "Last frame of the shot inside the range."},
            "frame_count": {"type": "integer"},
            "camera": {"type": "string", "description": "Camera object these frames render from."}
        },
        "required": ["name", "index", "marker_frame", "frame_start", "frame_end", "frame_count", "camera"],
        "additionalProperties": false
    })
}

pub fn shot_schema() -> Value {
    shot()
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "marker.list".into(),
            category: "marker".into(),
            summary: "Lists the scene's timeline markers with their frames and bound cameras. Use marker.shots for the shot list they define.".into(),
            description: "Ordered by scene.timeline_markers. Duplicate names and duplicate frames are allowed.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "markers": {"type": "array", "items": marker()},
                    "count": {"type": "integer"}
                },
                "required": ["markers", "count"],
                "additionalProperties": false
            }),
            examples: vec![CommandExample {
                params: json!({}),
                note: "All markers of the scene".into(),
            }],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "marker.add".into(),
            category: "marker".into(),
            summary: "Adds a timeline marker at a frame, optionally bound to a camera for a shot cut. Use marker.bind_camera to change an existing marker's camera.".into(),
            description: "Marker names need not be unique.\nUse marker.move to retime an existing marker.".into(),
            side_effects: "Adds one marker to scene.timeline_markers; with a camera, changes which camera renders from this frame to the next camera-bound marker.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "maxLength": 63, "description": "Marker name."},
                    "frame": {"type": "integer", "minimum": -1048574, "maximum": 1048574, "description": "Marker frame. Defaults to scene.frame_current."},
                    "camera": {"type": "string", "minLength": 1, "description": "Object to bind as TimelineMarker.camera, usually a camera."}
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "marker": marker(),
                    "count": {"type": "integer", "description": "Markers in the scene afterwards."}
                },
                "required": ["marker", "count"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"name": "wide", "frame": 1, "camera": "CamWide"}),
                    note: "Start a shot on CamWide at frame 1".into(),
                },
                CommandExample {
                    params: json!({"name": "beat", "frame": 36}),
                    note: "A plain timing marker".into(),
                },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "marker.move".into(),
            category: "marker".into(),
            summary: "Moves a timeline marker to an absolute frame or by a frame offset. Use marker.bind_camera to change which camera a marker switches to.".into(),
            description: "Exactly one of frame or offset. Moving a camera-bound marker moves the cut between the shots it bounds.".into(),
            side_effects: "Changes the marker's frame, and the frame range of the shots it bounds.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": with(selector("move"), json!({
                    "frame": {"type": "integer", "minimum": -1048574, "maximum": 1048574, "description": "Target frame."},
                    "offset": {"type": "integer", "description": "Shift in frames; negative moves the marker earlier."}
                })),
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "marker": marker(),
                    "previous_frame": {"type": "integer"}
                },
                "required": ["marker", "previous_frame"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"name": "close", "frame": 48}),
                    note: "Cut to the close-up at frame 48".into(),
                },
                CommandExample {
                    params: json!({"name": "close", "offset": -6}),
                    note: "Cut six frames earlier".into(),
                },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "marker.remove".into(),
            category: "marker".into(),
            summary: "Removes a timeline marker by name. Use marker.bind_camera with camera null to keep the marker but stop it switching cameras.".into(),
            description: "Removing a camera-bound marker merges its frames into the previous shot, or the next one when it was the first.".into(),
            side_effects: "Deletes the marker; later markers' indices shift down by one.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": selector("remove"),
                "required": ["name"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "removed": marker(),
                    "count": {"type": "integer", "description": "Markers left in the scene."}
                },
                "required": ["removed", "count"],
                "additionalProperties": false
            }),
            examples: vec![CommandExample {
                params: json!({"name": "close"}),
                note: "Remove the marker named close".into(),
            }],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "marker.bind_camera".into(),
            category: "marker".into(),
            summary: "Sets TimelineMarker.camera on an existing marker, or unbinds with null. Use marker.add to create the marker.".into(),
            description: "Renders switch scene.camera to the bound object from the marker's frame on; see marker.shots for the resolution rules. An unbound marker does not switch cameras. Use camera.configure to author the camera object.".into(),
            side_effects: "Changes which camera renders the marker's shot.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": with(selector("bind"), json!({
                    "camera": {"type": ["string", "null"], "description": "Object to bind, or null to unbind."}
                })),
                "required": ["name", "camera"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "marker": marker(),
                    "previous_camera": {"type": ["string", "null"]}
                },
                "required": ["marker", "previous_camera"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"name": "close", "camera": "CamClose"}),
                    note: "Shoot the close shot from CamClose".into(),
                },
                CommandExample {
                    params: json!({"name": "close", "camera": null}),
                    note: "Stop the marker switching cameras".into(),
                },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "marker.shots".into(),
            category: "marker".into(),
            summary: "Lists the shots defined by camera-bound markers: marker, frame range and camera of each, matching Blender's camera switching in playback and render. Use marker.list for every marker.".into(),
            description: "Groups consecutive frames of the range by the marker selecting the camera (BKE_scene_camera_switch_find).\nRules: only markers with a bound camera not hidden for render switch cameras; at a frame the marker with the highest frame at or before it wins; on a tied frame the first in scene.timeline_markers order wins.\nThe first shot starts at frame_start, using the camera of the last camera-bound marker at or before it, including a marker before frame_start, or of the first camera-bound marker when it lies after frame_start.\nMarkers after frame_end start no shot. Marker frames compare against scene time, so frame_map_old/frame_map_new remapping applies.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "frame_start": {"type": "integer", "description": "First frame of the range to break into shots. Defaults to scene.frame_start."},
                    "frame_end": {"type": "integer", "description": "Last frame of the range to break into shots. Defaults to scene.frame_end."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "shots": {"type": "array", "items": shot(), "description": "Shots in frame order; empty when no marker has a renderable camera."},
                    "skipped": {
                        "type": "array",
                        "description": "Markers that start no shot.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "index": {"type": "integer"},
                                "name": {"type": "string"},
                                "frame": {"type": "integer"},
                                "camera": {"type": ["string", "null"]},
                                "reason": {"type": "string", "enum": [
                                    "no camera bound",
                                    "camera hidden for render",
                                    "an earlier marker in timeline_markers order has the same frame",
                                    "never active inside the frame range"
                                ]}
                            },
                            "required": ["index", "name", "frame", "camera", "reason"],
                            "additionalProperties": false
                        }
                    },
                    "frame_start": {"type": "integer"},
                    "frame_end": {"type": "integer"}
                },
                "required": ["shots", "skipped", "frame_start", "frame_end"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({}),
                    note: "Shot list over the scene range".into(),
                },
                CommandExample {
                    params: json!({"frame_start": 1, "frame_end": 120}),
                    note: "Shot list of the first 120 frames".into(),
                },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
