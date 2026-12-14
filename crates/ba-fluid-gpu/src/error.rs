//! Error types for `ba-fluid-gpu`.

use thiserror::Error;

/// Unified error type returned by every public `ba-fluid-gpu` operation.
#[derive(Debug, Error)]
pub enum FluidError {
    /// Invalid user/API configuration (NaN, Inf, zero domain, out-of-range parameters, etc.).
    #[error("invalid fluid configuration: {0}")]
    InvalidConfig(String),

    /// Invalid state machine transition (e.g. stepping before domain init, or stepping a cancelled session).
    #[error("invalid solver state: {0}")]
    InvalidState(String),

    /// Requested GPU buffers would exceed the configured VRAM budget or adapter limits.
    #[error(
        "memory budget exceeded: requested {requested_bytes} bytes, budget {budget_bytes} bytes ({context})"
    )]
    MemoryBudgetExceeded {
        requested_bytes: u64,
        budget_bytes: u64,
        context: String,
    },

    /// No compatible `wgpu` GPU adapter / device could be acquired.
    #[error("GPU device unavailable: {0}")]
    GpuUnavailable(String),

    /// WGSL shader compilation, pipeline creation, or GPU execution failure.
    #[error("GPU execution error: {0}")]
    GpuExecution(String),

    /// Output buffer capacity (particles, bricks, Marching Cubes vertices/triangles) overflowed safely.
    #[error("GPU buffer capacity exceeded ({kind}): needed {needed}, capacity {capacity}")]
    BufferOverflow {
        kind: &'static str,
        needed: u64,
        capacity: u64,
    },

    /// Malformed or unsupported obstacle/emitter mesh geometry.
    #[error("invalid geometry: {0}")]
    InvalidGeometry(String),

    /// Simulation was cancelled via the session's cancellation flag.
    #[error("fluid simulation cancelled")]
    Cancelled,

    /// File or stream I/O failure during `.bfluid`, `.vdb`, `.ply`, or `.obj` export/import.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type FluidResult<T> = Result<T, FluidError>;
