//! Windows containment: intentionally fail closed.
//!
//! A render child is only acceptable in a per-job AppContainer with no network
//! capability, explicit read-only runtime/input ACLs, a private output ACL, an
//! inherited Job Object with kill-on-close and memory/CPU caps, and no ambient
//! handles. None of that is implemented or tested here yet, so this host
//! advertises no lane and refuses to build a render command.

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
        "no verified Windows AppContainer sandbox (needs per-job isolation, Job Object \
         limits and tested driver support, {} MiB scratch); refusing to render",
        SCRATCH_BYTES >> 20
    )
}
