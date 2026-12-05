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

/// Fast single-command lookup that constructs only the matching module's specs
/// instead of allocating all 77 command schemas on every CLI invocation.
pub fn find_spec(name: &str) -> Option<CommandSpec> {
    let prefix = name.split('.').next()?;
    let candidates: Vec<CommandSpec> = match prefix {
        "session" => session::specs(),
        "snapshot" => snapshot::specs(),
        "scene" => scene::specs(),
        "config" => config::specs(),
        "job" => jobs::specs(),
        "pool" => pool::specs(),
        "object" => objects::specs(),
        "mesh" => mesh::specs(),
        "material" => material::specs(),
        "nodegraph" => nodegraph::specs(),
        "modifier" => modifier::specs(),
        "geonodes" => geonodes::specs(),
        "constraint" => constraint::specs(),
        "camera" | "light" | "world" => camera_light_world::specs(),
        "rig" => rig::specs(),
        "anim" => anim::specs(),
        "render" => render::specs(),
        "bake" => bake::specs(),
        "compositor" => compositor::specs(),
        "asset" => asset::specs(),
        "schema" => schema::specs(),
        "python" => python::specs(),
        "addon" => addon::specs(),
        "rna" | "ops" => escape::specs(),
        _ => return None,
    };
    candidates.into_iter().find(|s| s.name == name)
}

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
