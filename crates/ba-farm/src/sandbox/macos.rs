//! macOS containment: intentionally fail closed.
//!
//! A render child is only acceptable as a separately signed helper under the
//! App Sandbox with no network entitlement, scoped read-only access to the
//! verified scene, a private writable container per trust boundary and
//! broker-mediated output. None of that exists here yet; a plain child process
//! (or a broad desktop-user fallback) is explicitly not acceptable, so this
//! host advertises no lane and refuses to build a render command.

use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};

use super::{Device, SCRATCH_BYTES};

pub(super) fn available(_device: Device) -> bool {
    false
}

pub(super) fn command(
    _exe: &Path,
    _lib: &Path,
    _scene: &Path,
    _output: &Path,
    _device: Device,
) -> Result<Command> {
    bail!(
        "no verified macOS sandbox (needs a signed App Sandbox helper with no network \
         entitlement and tested per-job isolation, {} MiB scratch); refusing to render",
        SCRATCH_BYTES >> 20
    )
}
