//! Single source of truth for all blender-agent commands, schemas, docs, and validation.

pub mod deprecated;
pub mod job_options;
pub mod registry;
pub mod schema;
pub mod specs;
pub mod validator;

pub use registry::SpecRegistry;
pub use schema::{CommandExample, CommandPlane, CommandSpec};
pub use validator::{edit_distance, similar_params, validate_params};
