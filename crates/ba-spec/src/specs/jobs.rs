use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

const JOB_STATUSES: [&str; 5] = ["queued", "running", "succeeded", "failed", "cancelled"];

const JOB_REQUIRED: [&str; 21] = [
    "job_id",
    "id",
    "name",
    "cmd",
    "kind",
    "state",
    "priority",
    "priority_label",
    "queue_position",
    "progress",
    "frames_done",
    "total_frames",
    "frame",
    "stage",
    "cancel_requested",
    "session_id",
    "created_at",
    "started_at",
    "finished_at",
    "duration_ms",
    "queued_ms",
];

fn job_fields() -> serde_json::Map<String, Value> {
    match json!({
        "job_id": {"type": "string", "minLength": 1, "description": "Opaque job id returned by the command that enqueued it."},
        "id": {"type": "string", "description": "Alias of job_id (same value); the daemon's internal record id."},
        "name": {"type": "string", "description": "Caller-supplied job name from \"job\": {\"name\": ...} on submit, or \"\" when unnamed."},
        "cmd": {"type": "string", "description": "Command name that the job runs, for example render.sequence."},
        "kind": {"type": "string", "enum": ["command", "prewarm", "selftest"], "description": "Job flavour: a normal command, pool.prewarm, or daemon.selftest."},
        "state": {"type": "string", "enum": JOB_STATUSES, "description": "Job state: queued -> running -> succeeded | failed | cancelled. Terminal states are sticky."},
        "priority": {"type": "integer", "description": "Queue priority; higher runs first (critical 20, high 10, normal 5, low 0). Ties run in submission order."},
        "priority_label": {"type": "string", "enum": ["critical", "high", "normal", "low"], "description": "Agent-facing label for priority."},
        "queue_position": {"type": ["integer", "null"], "minimum": 0, "description": "0 when the job is next to run, or null once it is running or finished."},
        "progress": {"type": "number", "minimum": 0, "maximum": 1, "description": "Fraction complete, 0..1 (frame- or step-based)."},
        "frames_done": {"type": "integer", "minimum": 0, "description": "Frames (or steps for non-render jobs) completed so far."},
        "total_frames": {"type": "integer", "minimum": 0, "description": "0 when the job is not frame-based."},
        "frame": {"type": "integer", "description": "Last frame (or step) recorded in progress, 0 before the first event."},
        "stage": {"type": "string", "description": "Current stage label: queued, running, step, render, cancelling, succeeded, failed, cancelled."},
        "cancel_requested": {"type": "boolean", "description": "True once a cancel request was accepted (a running job may still be finishing it)."},
        "session_id": {"type": "string", "description": "Daemon session that owns the job."},
        "created_at": {"type": "number", "description": "Unix epoch seconds when the job was enqueued."},
        "started_at": {"type": ["number", "null"], "description": "Unix epoch seconds when execution began, or null while queued."},
        "finished_at": {"type": ["number", "null"], "description": "Unix epoch seconds when the job reached a terminal state, or null."},
        "duration_ms": {"type": "number", "minimum": 0, "description": "Execution time in milliseconds (elapsed so far while running)."},
        "queued_ms": {"type": "number", "minimum": 0, "description": "Time spent queued before starting, in milliseconds."}
    }) {
        Value::Object(map) => map,
        _ => unreachable!("job_fields always builds an object"),
    }
}

fn required_fields(extra: &[&str]) -> Vec<Value> {
    JOB_REQUIRED
        .iter()
        .chain(extra.iter())
        .map(|key| Value::String((*key).to_string()))
        .collect()
}

fn job_summary_schema() -> Value {
    json!({
        "type": "object",
        "description": "One queued/running/finished job.",
        "properties": Value::Object(job_fields()),
        "required": required_fields(&[])
    })
}

fn job_error_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "code": {"type": "string", "description": "Stable error code such as BLENDER_ERROR or TIMEOUT."},
            "message": {"type": "string"},
            "fix_hint": {"type": ["string", "null"], "description": "Actionable recovery hint when one is known."},
            "details": {"type": "object", "description": "Optional structured details."}
        },
        "required": ["code", "message"]
    })
}

fn job_detail_schema() -> Value {
    let mut props = job_fields();
    props.insert(
        "params".into(),
        json!({"description": "The params the job was submitted with (job-control keys such as background and priority are stripped)."}),
    );
    props.insert(
        "result".into(),
        json!({"description": "Command result on success (any JSON value); null otherwise."}),
    );
    props.insert(
        "error".into(),
        json!({"anyOf": [job_error_schema(), {"type": "null"}], "description": "Error body when status is failed or cancelled."}),
    );
    let required = required_fields(&["params", "result", "error"]);
    json!({
        "type": "object",
        "description": "Full job record including result or error.",
        "properties": Value::Object(props),
        "required": required
    })
}

fn status_filter_schema() -> Value {
    let statuses: Vec<Value> = JOB_STATUSES
        .iter()
        .map(|status| Value::String((*status).to_string()))
        .collect();
    json!({
        "anyOf": [
            {"type": "string", "enum": statuses.clone()},
            {"type": "array", "items": {"type": "string", "enum": statuses}, "minItems": 1}
        ],
        "description": "Only return jobs in these states; accepts one status or a list."
    })
}

pub fn specs() -> Vec<CommandSpec> {
    let mut state_filter = status_filter_schema();
    state_filter["description"] = json!(
        "Alias of `status`; accepts one status or a list. When both `status` and `state` are given, a job must match both."
    );
    vec![
        CommandSpec {
            name: "job.list".into(),
            category: "job".into(),
            summary: "List background jobs with state, progress, priority and timing. Use job.status for one job's result and job.wait to block until a job finishes.".into(),
            description: "Returns the daemon's job queue newest-submitted first: each job's id, command name and kind, state (queued/running/succeeded/failed/cancelled), priority (higher runs first: critical 20, high 10, normal 5, low 0; ties FIFO), created/started/finished times, 0..1 progress, frame counters and stage label. Optional status filtering and a result limit keep lists small. Long renders, bakes, contact sheets and scripts run as jobs so the daemon keeps serving other clients while they run. Ordering: a synchronous scene-plane command (anything that reads or writes Blender or scene state) runs only after every job queued before it, so a read sent after a background write sees that write. Control-plane commands (job.list/status/wait/cancel, session.ping, session.shutdown, config.get, pool.status) are answered at once, even while a job runs or others are queued. `ba describe <cmd>` shows each command's plane.".into(),
            when_to_use: "Use to discover job ids, check what is queued or running before submitting more work, or see why a previous job ended. Use job.status for one job including its result/error; job.wait to block until it finishes; job.cancel to stop it. Use pool.status for warm worker health rather than job state.".into(),
            side_effects: "None; read-only. Terminal jobs stay listed until the daemon restarts or its job history is trimmed.".into(),
            cost_hint: "Cheap; answered while jobs run.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "status": status_filter_schema(),
                    "state": state_filter,
                    "cmd": {"type": "string", "minLength": 1, "description": "Only return jobs submitted for this command name, e.g. render.final."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 50, "description": "Maximum jobs to return (newest first)."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "jobs": {"type": "array", "items": job_summary_schema()},
                    "count": {"type": "integer", "minimum": 0, "description": "Number of jobs returned (after filtering and limit)."},
                    "matched": {"type": "integer", "minimum": 0, "description": "Jobs matching the filter before limit was applied."},
                    "total": {"type": "integer", "minimum": 0, "description": "Jobs retained by the daemon."},
                    "queued": {"type": "integer", "minimum": 0, "description": "Jobs currently queued."},
                    "running": {"type": "integer", "minimum": 0, "description": "Jobs currently running."},
                    "backend": {"type": "string", "description": "Job backend: \"ba-daemon\", or \"none\" outside a daemon."}
                },
                "required": ["jobs", "count"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "List the newest 50 jobs.".into() },
                CommandExample { params: json!({"status": "running", "limit": 10}), note: "Show only currently running jobs.".into() },
                CommandExample { params: json!({"status": ["queued", "failed"]}), note: "Find queued work and recent failures.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Control,
        },
        CommandSpec {
            name: "job.status".into(),
            category: "job".into(),
            summary: "Return one job's record, including its result or error, without waiting. Use job.wait instead of polling this in a loop.".into(),
            description: "Looks up a job by id and returns its state, progress, frame counters, stage, priority and timing, plus the command's result JSON when it completed or the structured error when it failed or was cancelled. Raises NOT_FOUND for an unknown job id (for example after a daemon restart).".into(),
            when_to_use: "Use when you already know the job id and want its result/error or detailed progress. Use job.list to find ids; job.wait to block for completion and avoid polling; job.cancel to stop it.".into(),
            side_effects: "None; read-only.".into(),
            cost_hint: "Cheap; answered while jobs run.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "minLength": 1, "description": "Job id to inspect."}
                },
                "required": ["job_id"],
                "additionalProperties": false
            }),
            result_schema: job_detail_schema(),
            examples: vec![
                CommandExample { params: json!({"job_id": "job-0007"}), note: "Read a job's progress or final result.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Control,
        },
        CommandSpec {
            name: "job.wait".into(),
            category: "job".into(),
            summary: "Block until a job finishes, or timeout_s passes, and return its record with the result or error. Use this instead of sleep loops or polling job.status.".into(),
            description: "Waits for a job to finish and then returns the same full record as job.status plus timed_out. The daemon keeps serving other clients while this connection blocks. timeout_s is in seconds (default 600; sub-second values such as 0.2 are allowed) and takes precedence over the timeout_ms alias; 0 returns immediately. If the job is still queued/running at the deadline, the call returns the current record with timed_out=true and does not cancel the job; when the job finished, timed_out is false. Call job.wait again or job.status later. Raises NOT_FOUND for an unknown job id.".into(),
            when_to_use: "Use instead of polling job.status after submitting a long render, bake, or script when you need the result before continuing. Use job.status for a non-blocking check; use job.cancel to stop long work. Keep timeout_s just above the expected duration and retry on timeout.".into(),
            side_effects: "None on the job; blocks this client connection and its thread until completion or timeout. Other clients are unaffected.".into(),
            cost_hint: "No CPU while waiting; returns as soon as the job ends or the timeout passes.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "minLength": 1, "description": "Job id to wait for."},
                    "timeout_s": {"type": "number", "minimum": 0, "maximum": 86400, "default": 600, "description": "Maximum seconds to wait (0 returns immediately; takes precedence over timeout_ms)."},
                    "timeout_ms": {"type": "integer", "minimum": 0, "maximum": 86400000, "description": "Maximum milliseconds to wait (alias for timeout_s; ignored when timeout_s is present)."},
                    "stream_progress": {"type": "boolean", "default": false, "description": "Stream ProgressEvent frames while waiting."}
                },
                "required": ["job_id"],
                "additionalProperties": false
            }),
            result_schema: {
                let mut schema = job_detail_schema();
                if let Value::Object(map) = &mut schema {
                    if let Some(Value::Object(props)) = map.get_mut("properties") {
                        props.insert(
                            "timed_out".into(),
                            json!({"type": "boolean", "description": "True when the deadline passed before the job reached a terminal state."}),
                        );
                    }
                    map.insert("required".into(), Value::Array(required_fields(&["result", "error", "timed_out"])));
                }
                schema
            },
            examples: vec![
                CommandExample { params: json!({"job_id": "job-0007", "timeout_s": 120}), note: "Wait up to two minutes for a render job.".into() },
                CommandExample { params: json!({"job_id": "job-0007", "timeout_s": 0}), note: "Non-blocking poll equivalent to job.status plus timed_out.".into() },
            ],
            mutating: false,
            returns_image: false,
            plane: CommandPlane::Control,
        },
        CommandSpec {
            name: "job.cancel".into(),
            category: "job".into(),
            summary: "Request cancellation of a queued or running background job; a running render stops after its current frame. Use job.list to find job ids.".into(),
            description: "Marks a queued job cancelled immediately, or asks a running job to stop at its next safe point (the in-flight frame/finish callback, or Blender's render cancel for renders). Cancellation is cooperative: renders, sequences and other frame/step loops check at their checkpoints, but a running python.exec, object.* or other command with no checkpoint has no safe point and runs to completion (reporting succeeded). Returns {job_id, cancelled, status}: whether a stop was newly requested and the job's status immediately after the request. Terminal jobs are left untouched: cancelled=false and the existing status is returned. Cancelling never rolls back scene edits already applied by the job.".into(),
            when_to_use: "Use to stop a long render, bake, or script that is no longer needed, or to clear queued work before a higher-priority task. Use job.wait when you want the result; job.list to find the id. For a hung daemon rather than a job, use session.shutdown.".into(),
            side_effects: "Changes job state; a running job may still write partial output files before stopping. Does not undo scene changes the job already made. Does not kill worker daemons.".into(),
            cost_hint: "Cheap to request.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string", "minLength": 1, "description": "Job id to cancel."}
                },
                "required": ["job_id"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "job_id": {"type": "string"},
                    "cancelled": {"type": "boolean", "description": "True when cancellation was newly requested (false for already-terminal jobs)."},
                    "status": {"type": "string", "enum": JOB_STATUSES, "description": "Job status immediately after the request (a running job stays running until it reaches its safe point)."}
                },
                "required": ["job_id", "cancelled", "status"]
            }),
            examples: vec![
                CommandExample { params: json!({"job_id": "job-0007"}), note: "Stop an unneeded render.".into() },
            ],
            mutating: true,
            returns_image: false,
            plane: CommandPlane::Control,
        },
    ]
}
