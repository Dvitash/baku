use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn marker() -> Value {
    json!({
        "type": "object",
        "properties": {
            "index": {"type": "integer", "description": "Position in scene.timeline_markers (decides ties between markers on the same frame)."},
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
        "index": {"type": "integer", "minimum": 0, "description": "Its index from marker.list; needed only when several markers share the name."}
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
            "index": {"type": "integer", "description": "That marker's index in scene.timeline_markers."},
            "marker_frame": {"type": "integer", "description": "That marker's frame (may lie before frame_start)."},
            "frame_start": {"type": "integer", "description": "First frame of the shot inside the range."},
            "frame_end": {"type": "integer", "description": "Last frame of the shot inside the range."},
            "frame_count": {"type": "integer"},
            "camera": {"type": "string", "description": "Object Blender renders these frames from."}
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
            summary: "List the scene's timeline markers with their frames and bound cameras. Use marker.shots for the shot list they define.".into(),
            description: "Returns every timeline marker in scene.timeline_markers order (index, name, frame, bound camera or null). Blender allows several markers with the same name or frame; the index tells them apart and, for markers on the same frame, decides which camera wins.".into(),
            when_to_use: "Use to see the markers before editing them. Use marker.shots for the shot list the camera-bound markers produce.".into(),
            side_effects: "None (read-only).".into(),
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
            summary: "Add a timeline marker at a frame, optionally bound to a camera (a shot cut). Use marker.bind_camera to change an existing marker's camera.".into(),
            description: "Adds a marker (like timeline_markers.new) named 'name' at 'frame' (default: the current frame) and, when 'camera' is given, binds that object to it, so renders switch to that camera from this frame on. Names need not be unique; Blender keeps at most 63 bytes of a name.".into(),
            when_to_use: "Use to mark a shot start (with a camera) or a timing beat (without). Use marker.bind_camera to change the camera of an existing marker and marker.move to retime it.".into(),
            side_effects: "Adds one marker to the scene; with a camera it changes which camera renders the frames from this marker to the next camera-bound marker.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "maxLength": 63, "description": "Marker name."},
                    "frame": {"type": "integer", "minimum": -1048574, "maximum": 1048574, "description": "Marker frame (defaults to scene.frame_current)."},
                    "camera": {"type": "string", "minLength": 1, "description": "Object to bind (TimelineMarker.camera), usually a camera."}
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
            summary: "Move a timeline marker to a frame or by an offset. Use marker.bind_camera to change its camera.".into(),
            description: "Sets the frame of the marker named 'name' to 'frame', or shifts it by 'offset' frames (exactly one of the two). Moving a camera-bound marker moves the cut between the shots around it.".into(),
            when_to_use: "Use to retime a shot cut or a beat. Use marker.bind_camera to change which camera a marker switches to.".into(),
            side_effects: "Changes the marker's frame, and with it the frame range of the shots it bounds.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": with(selector("move"), json!({
                    "frame": {"type": "integer", "minimum": -1048574, "maximum": 1048574, "description": "Target frame."},
                    "offset": {"type": "integer", "description": "Frames to shift the marker by (negative moves it earlier)."}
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
            summary: "Remove a timeline marker. Use marker.bind_camera with camera null to keep the marker but stop it switching cameras.".into(),
            description: "Removes the marker named 'name' (like timeline_markers.remove). Removing a camera-bound marker merges its frames into the previous shot (or the next one when it was the first).".into(),
            when_to_use: "Use to drop a shot cut or a beat marker. Use marker.bind_camera with camera null to keep the marker but stop it switching cameras.".into(),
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
            summary: "Bind a camera to an existing timeline marker, or unbind it with camera null. Use marker.add to create a marker.".into(),
            description: "Sets TimelineMarker.camera of the marker named 'name' to the object 'camera', or clears it with null. During renders Blender switches scene.camera to the bound object from the marker's frame on (see marker.shots for the exact rules); an unbound marker does not switch cameras.".into(),
            when_to_use: "Use to choose or change the camera of a shot. Use marker.add to create the marker and camera.configure to author the camera itself.".into(),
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
            summary: "List the shots that camera-bound markers define: marker, frame range and camera of each, exactly the camera Blender uses at each frame in playback and render. Use it before render.contact_sheet shots:true; marker.list shows every marker.".into(),
            description: "Resolves the camera Blender renders each frame of the range (default: the scene range) from, exactly as its camera switching does (BKE_scene_camera_switch_find), and groups consecutive frames by the marker that selects the camera. Rules: only markers with a bound camera that is not hidden for render switch cameras; at a frame the marker with the highest frame at or before it wins; of several markers on the same frame the first in scene.timeline_markers order wins and the others never do; before the first camera-bound marker its camera is used, so the first shot starts at frame_start; a marker before frame_start still opens the first shot when no later marker precedes frame_start; markers after frame_end are not shots; marker frames compare with the scene time, so time remapping (frame_map_old/new) applies. Markers that start no shot are listed in 'skipped' with the reason. No frame stepping is needed to check it: the shots are the cameras playback and renders use.".into(),
            when_to_use: "Use to read a sequence's shot breakdown, and before render.contact_sheet with shots=true. Use marker.list for every marker regardless of cameras.".into(),
            side_effects: "None (read-only).".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "frame_start": {"type": "integer", "description": "Range start (defaults to scene.frame_start)."},
                    "frame_end": {"type": "integer", "description": "Range end (defaults to scene.frame_end)."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "shots": {"type": "array", "items": shot(), "description": "Shots in frame order; empty when no marker has a renderable camera."},
                    "skipped": {
                        "type": "array",
                        "description": "Markers that start no shot, with the reason.",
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
