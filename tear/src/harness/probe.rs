//! The independent oracle: a small python.exec script that reads bpy.data directly (not through
//! any blender-agent handler) and returns the scene in the same shape as
//! [`crate::model::Scene::view`]: objects by name with type, parent, local transform, visibility,
//! collections, material slots, modifiers, constraints, custom properties, drivers and F-curve
//! key counts, plus mesh counts, material names and scene settings.

use super::client::Client;
use serde_json::{Value, json};
use tear_host::Failure;

pub const SCRIPT: &str = r#"
import bpy
def plain(v):
    if hasattr(v, 'to_dict'): return {k: plain(x) for k, x in v.to_dict().items()}
    if hasattr(v, 'to_list'): return [plain(x) for x in v.to_list()]
    if isinstance(v, (list, tuple)): return [plain(x) for x in v]
    if isinstance(v, dict): return {k: plain(x) for k, x in v.items()}
    return v
def fcurves(ad):
    if ad is None or ad.action is None: return []
    act = ad.action
    out = []
    slot = getattr(ad, 'action_slot', None)
    layers = getattr(act, 'layers', None)
    if layers:
        for layer in layers:
            for strip in layer.strips:
                bag = strip.channelbag(slot) if slot is not None else None
                if bag is not None: out.extend(bag.fcurves)
    elif hasattr(act, 'fcurves'):
        out.extend(act.fcurves)
    return out
objs = {}
for o in bpy.context.scene.objects:
    ad = o.animation_data
    me = o.data if o.type == 'MESH' else None
    objs[o.name] = {
        'type': o.type,
        'parent': o.parent.name if o.parent else None,
        'location': list(o.location), 'rotation_euler': list(o.rotation_euler), 'scale': list(o.scale),
        'hide_viewport': o.hide_viewport, 'hide_render': o.hide_render,
        'collections': sorted(c.name for c in o.users_collection),
        'materials': [s.material.name if s.material else None for s in o.material_slots],
        'modifiers': [{'name': m.name, 'type': m.type, 'show_viewport': m.show_viewport, 'show_render': m.show_render} for m in o.modifiers],
        'constraints': [{'name': c.name, 'type': c.type, 'target': (c.target.name if getattr(c, 'target', None) else None), 'influence': c.influence, 'mute': c.mute} for c in o.constraints],
        'custom_props': {k: plain(o[k]) for k in o.keys() if not k.startswith('_')},
        'drivers': sorted(([d.data_path, d.array_index, d.driver.expression] for d in (ad.drivers if ad else [])), key=lambda x: (x[0], x[1])),
        'fcurves': sorted(([f.data_path, f.array_index, len(f.keyframe_points), sorted(m.type for m in f.modifiers)] for f in fcurves(ad)), key=lambda x: (x[0], x[1])),
        'data': o.data.name if o.data else None,
        'mesh': [len(me.vertices), len(me.edges), len(me.polygons)] if me else None,
    }
s = bpy.context.scene
result = {'objects': objs, 'materials': sorted(m.name for m in bpy.data.materials),
          'scene': {'frame_start': s.frame_start, 'frame_end': s.frame_end, 'fps': s.render.fps,
                    'resolution': [s.render.resolution_x, s.render.resolution_y], 'engine': s.render.engine}}
"#;

/// Runs [`SCRIPT`] and returns its `result`. A failure here is `probe`, not a property.
pub fn probe(c: &mut Client) -> Result<Value, Failure> {
    let r = c
        .call("python.exec", json!({ "code": SCRIPT }))?
        .expect_ok("probe")?;
    if r.get("serializable").and_then(Value::as_bool) != Some(true) {
        return Err(Failure::assert(
            "probe",
            format!("probe result isn't JSON: {r}"),
        ));
    }
    Ok(r.get("result").cloned().unwrap_or(Value::Null))
}
