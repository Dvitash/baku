//! modifier.apply bakes what Blender's own Apply bakes: the reference applies the same stack on
//! a deep duplicate with bpy.ops.object.modifier_apply, in stack order up to the target, and the
//! meshes (counts and vertex positions) and the remaining modifiers must match. Covers a trailing
//! SUBSURF (evaluated as a deferred subdivision wrapper, viewport 'levels' not 'render_levels'),
//! SUBSURF in the middle, other generators, and a named target with later modifiers. Also checks
//! geonodes.inspect's evaluated counts with a trailing SUBSURF. GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

const STATS: &str = r#"
import bpy
def stats(name):
    o = bpy.data.objects[name]
    me = o.data
    pts = sorted((round(v.co.x, 4), round(v.co.y, 4), round(v.co.z, 4)) for v in me.vertices)
    return {"verts": len(me.vertices), "edges": len(me.edges), "polys": len(me.polygons),
            "points": [list(p) for p in pts], "modifiers": [m.name for m in o.modifiers]}
"#;

#[test]
fn modifier_apply_matches_blender_apply() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("teartest-fix-shim-subsurf-apply");
    let mut cfg = BaConfig::default();
    let mut ok = |cmd: &str, params: Value| -> Value {
        handlers
            .dispatch(cmd, &params, &eng, &mut state, &mut cfg, &specs)
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    };
    let py = |ok: &mut dyn FnMut(&str, Value) -> Value, code: String| -> Value {
        let out = ok("python.exec", json!({"code": code}));
        assert!(!out["result"].is_null(), "python failed: {out}");
        out["result"].clone()
    };
    ok("session.reset", json!({}));

    type Stack = Vec<(&'static str, Value)>;
    let cases: Vec<(&str, Stack, Option<&str>)> = vec![
        (
            "subsurf_last",
            vec![("SUBSURF", json!({"levels": 1, "render_levels": 3}))],
            None,
        ),
        (
            "subsurf_middle",
            vec![
                ("SUBSURF", json!({"levels": 1, "render_levels": 2})),
                ("BEVEL", json!({"width": 0.05, "segments": 2})),
            ],
            None,
        ),
        (
            "mirror_array_subsurf",
            vec![
                ("MIRROR", json!({})),
                ("ARRAY", json!({"count": 2})),
                ("SUBSURF", json!({"levels": 2, "render_levels": 1})),
            ],
            None,
        ),
        (
            "solidify_last",
            vec![
                ("BEVEL", json!({"width": 0.1, "segments": 1})),
                ("SOLIDIFY", json!({"thickness": 0.1})),
            ],
            None,
        ),
        (
            "named_target_with_later",
            vec![
                ("ARRAY", json!({"count": 3})),
                ("SUBSURF", json!({"levels": 1})),
                ("BEVEL", json!({"width": 0.02})),
            ],
            Some("M1"),
        ),
    ];

    for (label, stack, target) in cases {
        let ours = format!("{label}_ours");
        let reference = format!("{label}_ref");
        ok("object.create", json!({"type": "cube", "name": ours}));
        for (i, (kind, props)) in stack.iter().enumerate() {
            ok(
                "modifier.add",
                json!({"object": ours, "type": kind, "name": format!("M{i}"), "props": props}),
            );
        }
        ok(
            "object.duplicate",
            json!({"name": ours, "new_name": reference}),
        );
        let last = match target {
            Some(t) => t.trim_start_matches('M').parse::<usize>().unwrap(),
            None => stack.len() - 1,
        };
        let applied = match target {
            Some(t) => ok("modifier.apply", json!({"object": ours, "name": t})),
            None => ok("modifier.apply", json!({"object": ours, "all": true})),
        };
        let names: Vec<String> = (0..=last).map(|i| format!("M{i}")).collect();
        let code = format!(
            "{STATS}\no = bpy.data.objects['{reference}']\nfor n in {names:?}:\n    with bpy.context.temp_override(object=o, active_object=o, selected_objects=[o]):\n        bpy.ops.object.modifier_apply(modifier=n)\nresult = [stats('{ours}'), stats('{reference}')]"
        );
        let result = py(&mut ok, code);
        let (a, b) = (&result[0], &result[1]);
        for key in ["verts", "edges", "polys", "modifiers"] {
            assert_eq!(
                a[key], b[key],
                "{label}: {key} differs from Blender's apply"
            );
        }
        assert_eq!(a["points"], b["points"], "{label}: vertex positions differ");
        assert_eq!(applied["vertices"], a["verts"], "{label}: reply {applied}");
        assert_eq!(applied["polygons"], a["polys"], "{label}: reply {applied}");
    }
    // The trailing SUBSURF case bakes viewport levels=1 on a cube: 26/48/24.
    let s = py(
        &mut ok,
        format!("{STATS}\nresult = stats('subsurf_last_ours')"),
    );
    assert_eq!(
        (s["verts"].clone(), s["edges"].clone(), s["polys"].clone()),
        (json!(26), json!(48), json!(24))
    );

    // geonodes.inspect's evaluated counts include a trailing SUBSURF.
    ok("object.create", json!({"type": "cube", "name": "G"}));
    ok(
        "modifier.add",
        json!({"object": "G", "type": "NODES", "name": "GN"}),
    );
    py(
        &mut ok,
        r#"
import bpy
nt = bpy.data.node_groups.new('PassThrough', 'GeometryNodeTree')
nt.interface.new_socket('Geometry', in_out='INPUT', socket_type='NodeSocketGeometry')
nt.interface.new_socket('Geometry', in_out='OUTPUT', socket_type='NodeSocketGeometry')
i = nt.nodes.new('NodeGroupInput')
o = nt.nodes.new('NodeGroupOutput')
nt.links.new(i.outputs[0], o.inputs[0])
bpy.data.objects['G'].modifiers['GN'].node_group = nt
result = True
"#
        .to_string(),
    );
    ok(
        "modifier.add",
        json!({"object": "G", "type": "SUBSURF", "name": "S", "props": {"levels": 1}}),
    );
    let gn = ok("geonodes.inspect", json!({"object": "G", "modifier": "GN"}));
    assert_eq!(gn["evaluated"]["vertices"], json!(26), "{gn}");
    assert_eq!(gn["evaluated"]["polygons"], json!(24), "{gn}");
}
