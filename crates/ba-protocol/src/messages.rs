//! Request, response and progress envelopes used by the v2 wire protocol.

use crate::error::ErrorBody;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: &str = "2.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Option<String>,
    pub cmd: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub token: Option<String>,
}

impl Request {
    pub fn new(cmd: impl Into<String>, params: Value) -> Self {
        Self {
            id: None,
            cmd: cmd.into(),
            params,
            token: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub ok: bool,
    pub ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl Response {
    pub fn ok(id: Option<String>, result: Value, ms: f64) -> Self {
        Self {
            id,
            ok: true,
            ms: round_ms(ms),
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<String>, error: ErrorBody, ms: f64) -> Self {
        Self {
            id,
            ok: false,
            ms: round_ms(ms),
            result: None,
            error: Some(error),
        }
    }

    /// True for a successful response.
    pub fn is_ok(&self) -> bool {
        self.ok && self.error.is_none()
    }

    /// Error code if this response is an error.
    pub fn error_code(&self) -> Option<crate::error::ErrorCode> {
        self.error.as_ref().map(|e| e.code)
    }
}

fn round_ms(ms: f64) -> f64 {
    if ms.is_finite() {
        (ms * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

/// Lifecycle of a daemon background job.
///
/// Serialized as lowercase snake_case: queued, running, succeeded, failed,
/// cancelled, timed_out. Completed is accepted as an alias for succeeded when
/// deserializing older records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    #[default]
    Queued,
    Running,
    #[serde(alias = "completed", alias = "done")]
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }

    /// True when the job will not change state again.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::TimedOut
        )
    }

    /// True while the job is queued or actively running.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Live per-frame progress for a long-running job.
///
/// progress is a 0.0..=1.0 fraction; frames_done/total_frames are authoritative
/// counters and frame is the Blender frame currently being rendered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub job_id: String,
    pub frame: i32,
    pub frames_done: i32,
    pub total_frames: i32,
    pub progress: f32,
    pub stage: String,
}

impl ProgressEvent {
    /// Build an event, deriving and clamping progress from the frame counters.
    pub fn new(
        job_id: impl Into<String>,
        frame: i32,
        frames_done: i32,
        total_frames: i32,
        stage: impl Into<String>,
    ) -> Self {
        let progress = if total_frames > 0 {
            (frames_done as f32 / total_frames as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            job_id: job_id.into(),
            frame,
            frames_done,
            total_frames,
            progress,
            stage: stage.into(),
        }
    }

    /// Progress as a percentage in 0.0..=100.0.
    pub fn percent(&self) -> f32 {
        (self.progress * 100.0).clamp(0.0, 100.0)
    }

    /// True once every frame in the range has been processed.
    pub fn is_complete(&self) -> bool {
        self.total_frames > 0 && self.frames_done >= self.total_frames
    }
}
