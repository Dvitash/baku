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
            ms: (ms * 1000.0).round() / 1000.0,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<String>, error: ErrorBody, ms: f64) -> Self {
        Self {
            id,
            ok: false,
            ms: (ms * 1000.0).round() / 1000.0,
            result: None,
            error: Some(error),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub job_id: String,
    pub frame: i32,
    pub frames_done: i32,
    pub total_frames: i32,
    pub progress: f32,
    pub stage: String,
}
