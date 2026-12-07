pub mod addon;
pub mod anim;
pub mod armature;
pub mod asset;
pub mod asset_library;
pub mod bake;
pub mod camera_light_world;
pub mod compositor;
pub mod config;
pub mod constraint;
pub mod escape;
pub mod geonodes;
pub mod gpu;
pub(crate) mod health;
pub mod jobs;
pub mod marker;
pub mod material;
pub mod mesh;
pub mod modifier;
pub mod nodegraph;
pub mod objects;
pub mod pool;
pub mod python;
pub mod render;
pub mod render_console;
pub mod rig;
pub mod scene;
pub mod schema;
pub mod script;
#[cfg(feature = "script")]
pub mod script_fs;
#[cfg(feature = "script")]
pub mod script_modules;
pub mod session;
pub mod snapshot;
pub mod spatial;
#[cfg(test)]
mod spec_defaults;

use crate::HandlerRegistry;
use serde_json::Value;

/// Rename the mesh counts a shim op reports (verts, faces/polys, vertex_count/face_count) to
/// the canonical result keys vertices, edges and polygons.
pub(crate) fn canonical_mesh_counts(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    for (old, canonical) in [
        ("verts", "vertices"),
        ("faces", "polygons"),
        ("polys", "polygons"),
        ("vertex_count", "vertices"),
        ("face_count", "polygons"),
    ] {
        if let Some(count) = object.remove(old) {
            object.insert(canonical.to_string(), count);
        }
    }
}

pub fn register_all(reg: &mut HandlerRegistry) {
    session::register(reg);
    snapshot::register(reg);
    scene::register(reg);
    objects::register(reg);
    mesh::register(reg);
    material::register(reg);
    nodegraph::register(reg);
    geonodes::register(reg);
    compositor::register(reg);
    modifier::register(reg);
    constraint::register(reg);
    camera_light_world::register(reg);
    rig::register(reg);
    armature::register(reg);
    marker::register(reg);
    render::register(reg);
    bake::register(reg);
    asset::register(reg);
    asset_library::register(reg);
    schema::register(reg);
    python::register(reg);
    script::register(reg);
    addon::register(reg);
    escape::register(reg);
    config::register(reg);
    jobs::register(reg);
    pool::register(reg);
    spatial::register(reg);
}
