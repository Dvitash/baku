pub mod addon;
pub mod anim;
pub mod asset;
pub mod bake;
pub mod camera_light_world;
pub mod compositor;
pub mod config;
pub mod constraint;
pub mod escape;
pub mod geonodes;
pub mod jobs;
pub mod material;
pub mod mesh;
pub mod modifier;
pub mod nodegraph;
pub mod objects;
pub mod pool;
pub mod python;
pub mod render;
pub mod rig;
pub mod scene;
pub mod schema;
pub mod session;
pub mod snapshot;

use crate::schema::CommandSpec;

pub fn all_specs() -> Vec<CommandSpec> {
    let mut out = Vec::new();
    out.extend(session::specs());
    out.extend(snapshot::specs());
    out.extend(scene::specs());
    out.extend(config::specs());
    out.extend(jobs::specs());
    out.extend(pool::specs());
    out.extend(objects::specs());
    out.extend(mesh::specs());
    out.extend(material::specs());
    out.extend(nodegraph::specs());
    out.extend(modifier::specs());
    out.extend(geonodes::specs());
    out.extend(constraint::specs());
    out.extend(camera_light_world::specs());
    out.extend(rig::specs());
    out.extend(anim::specs());
    out.extend(render::specs());
    out.extend(bake::specs());
    out.extend(compositor::specs());
    out.extend(asset::specs());
    out.extend(schema::specs());
    out.extend(python::specs());
    out.extend(addon::specs());
    out.extend(escape::specs());
    out
}
