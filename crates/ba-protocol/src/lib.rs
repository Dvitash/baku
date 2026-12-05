//! Wire protocol, error codes, config, and Unix-socket framing for blender-agent.

pub mod config;
pub mod error;
pub mod framing;
pub mod messages;
pub mod shm;

pub use config::BaConfig;
pub use error::{CommandError, ErrorCode};
pub use framing::{MAX_FRAME_BYTES, read_frame, write_frame};
pub use messages::{ProgressEvent, Request, Response};
