//! Library half of the `ba` CLI: argv parsing, typed flag coercion and the CLI error type, so
//! tests can drive them in-process. The binary (`src/main.rs`) uses these modules from here.

pub mod args;
pub mod error;
pub mod params;
