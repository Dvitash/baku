//! P-CMP: result compaction (`detail`/`more`) invariants.
//!
//! - **P-CMP-1**: `ba_commands::compact::compact` with `detail: true` never alters or drops
//!   any field; without `detail` (or with `detail: false`), every surviving field equals its
//!   value in the full result, every non-default field is preserved, and `more.params` for
//!   `nodegraph.apply` on `geometry_nodes` preserves `modifier`.

use ba_commands::compact::{compact, wants_detail};
use serde_json::{Value, json};
use tear_pbt::prelude::*;

fn dispatch_compact(cmd: &str, params: &Value, out: &mut Value) {
    if !wants_detail(params) {
        compact(cmd, params, out);
    }
}

#[tear_pbt::test]
fn p_cmp_1_compaction_preserves_values_and_detail_roundtrips() {
    let lens_gen = r#gen::constant_from(vec![24.0, 35.0, 50.0, 85.0]);
    let clip_start_gen = r#gen::constant_from(vec![0.01, 0.1, 0.5]);
    let energy_gen = r#gen::constant_from(vec![10.0, 100.0, 500.0]);
    let mod_name_gen = r#gen::constant_from(vec!["GeoA", "GeoB", "Scatter"]);
    let loc_gen = r#gen::constant_from(vec![
        json!([0.0, 0.0, 0.0]),
        json!([1.5, -2.0, 3.0]),
        json!([0.0, 5.0, 0.0]),
    ]);

    property(
        r#gen::tuple((lens_gen, clip_start_gen, energy_gen, mod_name_gen, loc_gen)),
        |_cx, (lens, clip_start, energy, modifier, loc)| {
            // 1. camera.configure
            let cam_full = json!({
                "name": "Cam",
                "type": "PERSP",
                "lens": lens,
                "sensor_width": 36.0,
                "clip_start": clip_start,
                "clip_end": 1000.0,
                "dof": {"use_dof": false, "focus_distance": 10.0, "aperture_fstop": 2.8},
                "active": true,
                "location": loc,
                "rotation_euler": [0.0, 0.0, 0.0],
            });
            let mut cam_detail = cam_full.clone();
            dispatch_compact(
                "camera.configure",
                &json!({"detail": true}),
                &mut cam_detail,
            );
            prop_assert!(
                cam_detail == cam_full,
                "P-CMP-1: detail:true altered result"
            );

            let mut cam_compact = cam_full.clone();
            dispatch_compact("camera.configure", &json!({}), &mut cam_compact);
            let mut cam_false = cam_full.clone();
            dispatch_compact(
                "camera.configure",
                &json!({"detail": false}),
                &mut cam_false,
            );
            prop_assert!(
                cam_compact == cam_false,
                "P-CMP-1: omitted detail != detail:false"
            );

            // Every surviving key (except 'more') matches the full result exactly.
            for (k, v) in cam_compact.as_object().unwrap() {
                if k != "more" {
                    prop_assert!(cam_full.get(k) == Some(v), "P-CMP-1: key {k} changed");
                }
            }
            // Non-default lens / clip_start / location must survive compaction.
            if lens != 50.0 {
                prop_assert_eq!(cam_compact.get("lens"), Some(&json!(lens)));
            }
            if (clip_start - 0.1_f64).abs() > 1e-9 {
                prop_assert_eq!(cam_compact.get("clip_start"), Some(&json!(clip_start)));
            }
            if loc != json!([0.0, 0.0, 0.0]) {
                prop_assert_eq!(cam_compact.get("location"), Some(&loc));
            }

            // 2. light.configure
            let light_full = json!({
                "name": "Key",
                "type": "AREA",
                "energy": energy,
                "color": [1.0, 1.0, 1.0],
                "use_shadow": true,
                "location": loc,
            });
            let mut light_detail = light_full.clone();
            dispatch_compact(
                "light.configure",
                &json!({"detail": true}),
                &mut light_detail,
            );
            prop_assert_eq!(&light_detail, &light_full);
            let mut light_compact = light_full.clone();
            dispatch_compact("light.configure", &json!({}), &mut light_compact);
            for (k, v) in light_compact.as_object().unwrap() {
                if k != "more" {
                    prop_assert_eq!(light_full.get(k), Some(v));
                }
            }
            prop_assert_eq!(light_compact.get("energy"), Some(&json!(energy)));

            // 3. nodegraph.apply (geometry_nodes): compact keeps modifier in more.params.
            let ng_params = json!({
                "target_type": "geometry_nodes",
                "target": "Cube",
                "modifier": modifier,
            });
            let ng_full = json!({
                "node_tree": format!("Cube_{modifier}"),
                "object": "Cube",
                "modifier": modifier,
                "node_count": 3,
                "link_count": 1,
                "nodes": [{"name": "In"}],
                "links": [],
                "created_nodes": ["In"],
                "updated_nodes": [],
                "removed_nodes": 0,
            });
            let mut ng_detail = ng_full.clone();
            let mut ng_detail_params = ng_params.clone();
            ng_detail_params["detail"] = json!(true);
            dispatch_compact("nodegraph.apply", &ng_detail_params, &mut ng_detail);
            prop_assert_eq!(&ng_detail, &ng_full);

            let mut ng_compact = ng_full.clone();
            dispatch_compact("nodegraph.apply", &ng_params, &mut ng_compact);
            prop_assert!(
                ng_compact["more"]["command"] == json!("nodegraph.inspect"),
                "P-CMP-1: missing more.command"
            );
            prop_assert!(
                ng_compact["more"]["params"]["modifier"] == json!(modifier),
                "P-CMP-1: more.params dropped modifier"
            );
        },
    )
    .check();
}
