//! RS-08 integration test: modifier / constraint / camera / light / world handlers.
//!
//! Blender is initialised ONCE per process (Shared Rules) without the GPU, and
//! no rendering is performed, so this test never touches the RTX 5090.

use ba_commands::handlers::{camera_light_world, constraint, modifier};
use ba_commands::{CommandContext, HandlerFn, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

struct Harness<'a> {
    eng: &'a BlenderEngine,
    state: SessionState,
    cfg: BaConfig,
    specs: SpecRegistry,
    names: Vec<String>,
}

impl<'a> Harness<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut state = SessionState::new("rs08-test");
        state.dirty = false;
        Self {
            eng,
            state,
            cfg: BaConfig::default(),
            specs: SpecRegistry::load_all(),
            names: Vec::new(),
        }
    }

    fn call(&mut self, handler: HandlerFn, params: Value) -> Result<Value, CommandError> {
        let mut ctx = CommandContext {
            engine: self.eng,
            state: &mut self.state,
            config: &mut self.cfg,
            registry: &self.specs,
            registered_commands: &self.names,
        };
        handler(&mut ctx, &params)
    }
}

fn rna_json(eng: &BlenderEngine, path: &str) -> Value {
    serde_json::from_str(
        &eng.rna_get_json(path)
            .unwrap_or_else(|e| panic!("{path}: {e}")),
    )
    .unwrap()
}

fn rna_num(eng: &BlenderEngine, path: &str) -> f64 {
    rna_json(eng, path)
        .as_f64()
        .unwrap_or_else(|| panic!("{path} is not numeric"))
}

fn approx(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-4,
        "expected {expected}, got {actual}"
    );
}

/// Degree values round-trip through Blender's f32 radians, so allow 0.01 deg.
fn approx_deg(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-2,
        "expected {expected} deg, got {actual} deg"
    );
}

fn field_f64(value: &Value, key: &str) -> f64 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("missing number '{key}' in {value}"))
}

fn expect_err(result: Result<Value, CommandError>, code: ErrorCode) -> CommandError {
    match result {
        Ok(value) => panic!("expected {code:?}, got Ok({value})"),
        Err(err) => {
            assert_eq!(err.code, code, "unexpected error: {}", err.message);
            assert!(
                err.fix_hint.is_some(),
                "every CommandError must carry a hint: {}",
                err.message
            );
            err
        }
    }
}

/// Blender XYZ Euler -> rotation matrix (Rz * Ry * Rx).
fn euler_xyz_matrix(euler: &[f64; 3]) -> [[f64; 3]; 3] {
    let (sx, cx) = euler[0].sin_cos();
    let (sy, cy) = euler[1].sin_cos();
    let (sz, cz) = euler[2].sin_cos();
    [
        [cz * cy, cz * sy * sx - sz * cx, cz * sy * cx + sz * sx],
        [sz * cy, sz * sy * sx + cz * cx, sz * sy * cx - cz * sx],
        [-sy, cy * sx, cy * cx],
    ]
}

fn euler_of(value: &Value) -> [f64; 3] {
    let arr = value.as_array().expect("euler array");
    [
        arr[0].as_f64().unwrap(),
        arr[1].as_f64().unwrap(),
        arr[2].as_f64().unwrap(),
    ]
}

fn vec_of(value: &Value) -> [f64; 3] {
    let arr = value.as_array().expect("vector array");
    [
        arr[0].as_f64().unwrap(),
        arr[1].as_f64().unwrap(),
        arr[2].as_f64().unwrap(),
    ]
}

/// Verify that a configured camera/light rotation aims local -Z at `target`.
fn assert_aims_at(rotation: &Value, location: [f64; 3], target: [f64; 3], label: &str) {
    let m = euler_xyz_matrix(&euler_of(rotation));
    let d = [
        target[0] - location[0],
        target[1] - location[1],
        target[2] - location[2],
    ];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    let forward = [d[0] / len, d[1] / len, d[2] / len];
    let minus_z = [-m[0][2], -m[1][2], -m[2][2]];
    for axis in 0..3 {
        assert!(
            (minus_z[axis] - forward[axis]).abs() < 1e-4,
            "{label}: -Z axis {minus_z:?} does not point at {forward:?}"
        );
    }
    let up = [m[0][1], m[1][1], m[2][1]];
    let dot = up[0] * forward[0] + up[1] * forward[1] + up[2] * forward[2];
    assert!(
        dot.abs() < 1e-4,
        "{label}: up axis is not perpendicular ({dot})"
    );
}

#[test]
fn rs08_modifiers_constraints_cameras_lights_world() {
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");
    eng.file_reset(320, 180, 4, 24).expect("file_reset");
    let mut h = Harness::new(&eng);

    // ---- scene fixtures -------------------------------------------------
    eng.object_create("MESH", "Plane").expect("mesh object");
    let verts = [
        0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0,
    ];
    eng.mesh_upload("Plane", &verts, &[0, 1, 2, 0, 2, 3], &[3, 3], true)
        .expect("mesh upload");
    eng.object_create("EMPTY", "Anchor").expect("anchor");
    eng.object_transform("Anchor", Some([4.0, 5.0, 6.0]), None, None, false)
        .expect("anchor transform");
    eng.object_create("EMPTY", "Follower").expect("follower");
    eng.object_create("CAMERA", "CamForMod")
        .expect("camera fixture");
    eng.object_create("MESH", "Bare").expect("bare mesh");

    // ===================== modifiers =====================================
    let added = h
        .call(
            modifier::handle_add,
            json!({"object": "Plane", "type": "SUBSURF", "props": {"levels": 2, "render_levels": 2}}),
        )
        .expect("modifier.add SUBSURF");
    assert_eq!(added["type"], "SUBSURF");
    assert_eq!(added["modifier"], "Subsurf");
    assert_eq!(added["index"], 0);
    assert_eq!(added["show_viewport"], true);
    assert_eq!(added["show_render"], true);
    assert_eq!(added["texture"], Value::Null);
    approx(
        rna_num(
            &eng,
            "data.objects[\"Plane\"].modifiers[\"Subsurf\"].levels",
        ),
        2.0,
    );

    let displace = h
        .call(
            modifier::handle_add,
            json!({
                "object": "Plane",
                "type": "DISPLACE",
                "name": "Rocky",
                "props": {"strength": 0.35, "mid_level": 0.4, "texture_coords": "LOCAL"},
                "texture": {
                    "type": "CLOUDS",
                    "noise_scale": 0.3,
                    "noise_depth": 2,
                    "noise_basis": "BLENDER_ORIGINAL"
                }
            }),
        )
        .expect("modifier.add DISPLACE + texture");
    assert_eq!(displace["type"], "DISPLACE");
    assert_eq!(displace["index"], 1);
    assert_eq!(displace["texture"], "Rocky_tex");
    approx(
        rna_num(
            &eng,
            "data.objects[\"Plane\"].modifiers[\"Rocky\"].strength",
        ),
        0.35,
    );
    approx(
        rna_num(&eng, "data.textures[\"Rocky_tex\"].noise_scale"),
        0.3,
    );
    assert_eq!(
        rna_json(&eng, "data.textures[\"Rocky_tex\"].noise_basis"),
        json!("BLENDER_ORIGINAL")
    );
    assert_eq!(
        rna_json(&eng, "data.objects[\"Plane\"].modifiers[\"Rocky\"].texture"),
        json!("Rocky_tex")
    );

    // Axis shorthand + boolean array write.
    let mirror = h
        .call(
            modifier::handle_add,
            json!({"object": "Plane", "type": "MIRROR", "props": {"use_axis": "X", "use_clip": true}}),
        )
        .expect("modifier.add MIRROR");
    assert_eq!(mirror["modifier"], "Mirror");
    assert_eq!(mirror["index"], 2);
    assert_eq!(
        rna_json(
            &eng,
            "data.objects[\"Plane\"].modifiers[\"Mirror\"].use_axis"
        ),
        json!([true, false, false])
    );
    assert_eq!(
        rna_json(
            &eng,
            "data.objects[\"Plane\"].modifiers[\"Mirror\"].use_clip"
        ),
        json!(true)
    );

    let set = h
        .call(
            modifier::handle_set,
            json!({"object": "Plane", "name": "Subsurf", "props": {"levels": 3}, "show_render": false}),
        )
        .expect("modifier.set");
    assert_eq!(set["index"], 0);
    assert_eq!(set["previous_index"], 0);
    assert_eq!(set["show_render"], false);
    approx(
        rna_num(
            &eng,
            "data.objects[\"Plane\"].modifiers[\"Subsurf\"].levels",
        ),
        3.0,
    );

    let moved = h
        .call(
            modifier::handle_set,
            json!({"object": "Plane", "name": "Mirror", "props": {"use_axis": ["Y", "Z"]}, "index": 0}),
        )
        .expect("modifier.set reorder");
    assert_eq!(moved["index"], 0);
    assert_eq!(moved["previous_index"], 2);
    assert_eq!(
        rna_json(
            &eng,
            "data.objects[\"Plane\"].modifiers[\"Mirror\"].use_axis"
        ),
        json!([false, true, true])
    );
    let digest: Value = serde_json::from_str(&eng.scene_state_digest_json().unwrap()).unwrap();
    assert_eq!(
        digest["objects"]["Plane"]["modifiers"],
        json!(["Mirror", "Subsurf", "Rocky"])
    );

    // Bake Mirror + Subsurf, leaving Rocky (DISPLACE) untouched.
    let baked = h
        .call(
            modifier::handle_apply,
            json!({"object": "Plane", "name": "Subsurf"}),
        )
        .expect("modifier.apply name");
    assert_eq!(baked["applied"], json!(["Mirror", "Subsurf"]));
    assert_eq!(baked["remaining"], json!(["Rocky"]));
    assert!(baked["verts"].as_u64().unwrap() > 4);
    assert!(baked["polys"].as_u64().unwrap() > 1);

    let baked_all = h
        .call(
            modifier::handle_apply,
            json!({"object": "Plane", "all": true}),
        )
        .expect("modifier.apply all");
    assert_eq!(baked_all["applied"], json!(["Rocky"]));
    assert_eq!(baked_all["remaining"], json!([]));

    // Modifier error paths.
    expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "Plane", "type": "NOT_A_MODIFIER"}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "Ghost", "type": "BEVEL"}),
        ),
        ErrorCode::NotFound,
    );
    let unknown_prop = expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "Plane", "type": "BEVEL", "props": {"not_a_prop": 1}}),
        ),
        ErrorCode::ValidationError,
    );
    assert!(unknown_prop.message.contains("Unknown modifier property"));
    expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "Plane", "type": "BEVEL", "props": {"name": "X"}}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "CamForMod", "type": "BEVEL"}),
        ),
        ErrorCode::ValidationError,
    );
    let no_slot = expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "Plane", "type": "BEVEL", "texture": {"type": "CLOUDS"}}),
        ),
        ErrorCode::ValidationError,
    );
    assert!(no_slot.message.contains("no texture slot"));
    assert!(
        !shim_modifier_names(&eng, "Plane").contains(&"Bevel".to_string()),
        "failed modifier.add must not leave a modifier behind"
    );
    expect_err(
        h.call(
            modifier::handle_add,
            json!({"object": "Plane", "type": "DISPLACE", "texture": {"type": "NOISE"}}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            modifier::handle_apply,
            json!({"object": "CamForMod", "all": true}),
        ),
        ErrorCode::InvalidState,
    );
    expect_err(
        h.call(
            modifier::handle_apply,
            json!({"object": "Bare", "all": true}),
        ),
        ErrorCode::InvalidState,
    );
    expect_err(
        h.call(modifier::handle_apply, json!({"object": "Plane"})),
        ErrorCode::ValidationError,
    );
    h.call(
        modifier::handle_add,
        json!({"object": "Plane", "type": "BEVEL", "show_viewport": false}),
    )
    .expect("add disabled bevel");
    expect_err(
        h.call(
            modifier::handle_apply,
            json!({"object": "Plane", "name": "Bevel"}),
        ),
        ErrorCode::InvalidState,
    );
    h.call(
        modifier::handle_remove,
        json!({"object": "Plane", "name": "Bevel"}),
    )
    .expect("remove disabled bevel");
    expect_err(
        h.call(
            modifier::handle_remove,
            json!({"object": "Plane", "name": "Bevel"}),
        ),
        ErrorCode::NotFound,
    );
    expect_err(
        h.call(
            modifier::handle_set,
            json!({"object": "Plane", "name": "Nope", "props": {"levels": 1}}),
        ),
        ErrorCode::NotFound,
    );
    h.call(
        modifier::handle_add,
        json!({"object": "Plane", "type": "BEVEL", "name": "Range"}),
    )
    .expect("add range bevel");
    expect_err(
        h.call(
            modifier::handle_set,
            json!({"object": "Plane", "name": "Range", "index": 9}),
        ),
        ErrorCode::ValidationError,
    );
    h.call(
        modifier::handle_remove,
        json!({"object": "Plane", "name": "Range"}),
    )
    .expect("remove range bevel");

    // ===================== constraints ===================================
    let follow = h
        .call(
            constraint::handle_add,
            json!({"object": "Follower", "type": "COPY_LOCATION", "name": "Follow", "target": "Anchor"}),
        )
        .expect("constraint.add COPY_LOCATION");
    assert_eq!(follow["type"], "COPY_LOCATION");
    assert_eq!(follow["target"], "Anchor");
    assert_eq!(follow["index"], 0);
    assert_eq!(follow["count"], 1);
    assert_eq!(follow["influence"], 1.0);
    assert_eq!(follow["mute"], false);
    assert_eq!(vec_of(&follow["evaluated"]["location"]), [4.0, 5.0, 6.0]);
    assert_eq!(
        follow["evaluated"]["matrix_world"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    let aim = h
        .call(
            constraint::handle_add,
            json!({
                "object": "CamForMod",
                "type": "TRACK_TO",
                "name": "Aim",
                "target": "Anchor",
                "props": {"track_axis": "TRACK_NEGATIVE_Z", "up_axis": "UP_Y"}
            }),
        )
        .expect("constraint.add TRACK_TO");
    assert_eq!(aim["type"], "TRACK_TO");
    assert_eq!(aim["count"], 1);
    assert_eq!(
        rna_json(
            &eng,
            "data.objects[\"CamForMod\"].constraints[\"Aim\"].track_axis"
        ),
        json!("TRACK_NEGATIVE_Z")
    );

    let softened = h
        .call(
            constraint::handle_set,
            json!({"object": "Follower", "name": "Follow", "influence": 0.5}),
        )
        .expect("constraint.set influence");
    let softened_location = vec_of(&softened["evaluated"]["location"]);
    approx(softened_location[0], 2.0);
    approx(softened_location[1], 2.5);
    approx(softened_location[2], 3.0);

    let muted = h
        .call(
            constraint::handle_set,
            json!({"object": "Follower", "name": "Follow", "mute": true}),
        )
        .expect("constraint.set mute");
    assert_eq!(muted["mute"], true);
    assert_eq!(vec_of(&muted["evaluated"]["location"]), [0.0, 0.0, 0.0]);

    let restored = h
        .call(
            constraint::handle_set,
            json!({"object": "Follower", "name": "Follow", "mute": false, "influence": 1.0, "target": "Anchor"}),
        )
        .expect("constraint.set restore");
    assert_eq!(restored["influence"], 1.0);
    assert_eq!(vec_of(&restored["evaluated"]["location"]), [4.0, 5.0, 6.0]);

    // Constraint error paths.
    expect_err(
        h.call(
            constraint::handle_add,
            json!({"object": "Follower", "type": "COPY_LOCATION", "name": "Follow"}),
        ),
        ErrorCode::InvalidState,
    );
    expect_err(
        h.call(
            constraint::handle_add,
            json!({"object": "Follower", "type": "NOPE"}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            constraint::handle_add,
            json!({"object": "Follower", "type": "COPY_LOCATION", "target": "Ghost"}),
        ),
        ErrorCode::NotFound,
    );
    let no_target = expect_err(
        h.call(
            constraint::handle_add,
            json!({"object": "Follower", "type": "LIMIT_LOCATION", "target": "Anchor"}),
        ),
        ErrorCode::ValidationError,
    );
    assert!(no_target.message.contains("no 'target' property"));
    // The failed add must not leave a constraint behind.
    assert_eq!(
        rna_json(&eng, "data.objects[\"Follower\"].constraints[0].name"),
        json!("Follow")
    );
    expect_err(
        h.call(
            constraint::handle_set,
            json!({"object": "Follower", "name": "Follow", "props": {"not_a_prop": 1}}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            constraint::handle_set,
            json!({"object": "Follower", "name": "Follow", "influence": 1.5}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            constraint::handle_remove,
            json!({"object": "Follower", "name": "Nope"}),
        ),
        ErrorCode::NotFound,
    );
    let removed = h
        .call(
            constraint::handle_remove,
            json!({"object": "Follower", "name": "Follow"}),
        )
        .expect("constraint.remove");
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["remaining"], 0);

    // ===================== cameras =======================================
    let hero = h
        .call(
            camera_light_world::handle_camera_configure,
            json!({
                "name": "HeroCam",
                "set_active": true,
                "location": [7.0, -7.0, 5.0],
                "look_at": [0.0, 0.0, 1.0],
                "lens": 50.0,
                "clip_start": 0.1,
                "clip_end": 250.0,
                "shift_x": 0.1,
                "dof": {"enabled": true, "focus_distance": 8.0, "aperture_fstop": 2.8}
            }),
        )
        .expect("camera.configure create");
    assert_eq!(hero["created"], true);
    assert_eq!(hero["type"], "PERSP");
    assert_eq!(hero["active"], true);
    approx(field_f64(&hero, "lens"), 50.0);
    approx(field_f64(&hero, "clip_end"), 250.0);
    approx(field_f64(&hero, "shift_x"), 0.1);
    assert_eq!(hero["dof"]["enabled"], true);
    assert_eq!(hero["dof"]["focus_object"], Value::Null);
    approx(field_f64(&hero["dof"], "focus_distance"), 8.0);
    approx(field_f64(&hero["dof"], "aperture_fstop"), 2.8);
    assert_aims_at(
        &hero["rotation_euler"],
        [7.0, -7.0, 5.0],
        [0.0, 0.0, 1.0],
        "HeroCam",
    );

    let ortho = h
        .call(
            camera_light_world::handle_camera_configure,
            json!({"name": "HeroCam", "type": "ORTHO", "ortho_scale": 12.0, "dof": {"focus_object": "Anchor"}}),
        )
        .expect("camera.configure update");
    assert_eq!(ortho["created"], false);
    assert_eq!(ortho["type"], "ORTHO");
    approx(field_f64(&ortho, "ortho_scale"), 12.0);
    approx(field_f64(&ortho, "lens"), 50.0);
    assert_eq!(ortho["dof"]["focus_object"], "Anchor");

    let second = h
        .call(
            camera_light_world::handle_camera_configure,
            json!({"name": "SecondCam", "set_active": false, "location": [0.0, -5.0, 2.0], "look_at": [0.0, 0.0, 0.0]}),
        )
        .expect("camera.configure second");
    assert_eq!(second["created"], true);
    assert_eq!(second["active"], false);
    assert_aims_at(
        &second["rotation_euler"],
        [0.0, -5.0, 2.0],
        [0.0, 0.0, 0.0],
        "SecondCam",
    );
    assert_eq!(rna_json(&eng, "scene.camera"), json!("HeroCam"));

    expect_err(
        h.call(
            camera_light_world::handle_camera_configure,
            json!({"name": "HeroCam", "dof": {"focus_object": "Ghost"}}),
        ),
        ErrorCode::NotFound,
    );
    expect_err(
        h.call(
            camera_light_world::handle_camera_configure,
            json!({"name": "Plane", "lens": 40.0}),
        ),
        ErrorCode::InvalidState,
    );
    expect_err(
        h.call(
            camera_light_world::handle_camera_configure,
            json!({"name": "BadClip", "clip_start": 10.0, "clip_end": 5.0}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            camera_light_world::handle_camera_configure,
            json!({"name": "ZeroAim", "location": [1.0, 2.0, 3.0], "look_at": [1.0, 2.0, 3.0]}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            camera_light_world::handle_camera_configure,
            json!({"name": "MissingCam", "create_if_missing": false}),
        ),
        ErrorCode::NotFound,
    );

    // ===================== lights ========================================
    let area = h
        .call(
            camera_light_world::handle_light_configure,
            json!({
                "name": "KeyArea",
                "light_type": "AREA",
                "location": [3.0, -3.0, 4.0],
                "look_at": [0.0, 0.0, 1.0],
                "energy": 500.0,
                "color": [1.0, 0.85, 0.7],
                "size": 3.0,
                "size_y": 1.5
            }),
        )
        .expect("light.configure AREA");
    assert_eq!(area["created"], true);
    assert_eq!(area["light_type"], "AREA");
    assert_eq!(area["shape"], "RECTANGLE");
    approx(field_f64(&area, "size"), 3.0);
    approx(field_f64(&area, "size_y"), 1.5);
    approx(field_f64(&area, "energy"), 500.0);
    approx(vec_of(&area["color"])[1], 0.85);
    assert_eq!(area["shadow_soft_size"], Value::Null);
    assert_eq!(area["spot_size_degrees"], Value::Null);
    assert_eq!(area["angle_degrees"], Value::Null);
    assert_aims_at(
        &area["rotation_euler"],
        [3.0, -3.0, 4.0],
        [0.0, 0.0, 1.0],
        "KeyArea",
    );

    let spot = h
        .call(
            camera_light_world::handle_light_configure,
            json!({
                "name": "RimSpot",
                "light_type": "SPOT",
                "location": [-3.0, 3.0, 4.0],
                "look_at": [0.0, 0.0, 1.0],
                "energy": 800.0,
                "spot_size_degrees": 45.0,
                "spot_blend": 0.3,
                "shadow_soft_size": 0.5
            }),
        )
        .expect("light.configure SPOT");
    assert_eq!(spot["light_type"], "SPOT");
    approx_deg(field_f64(&spot, "spot_size_degrees"), 45.0);
    approx(field_f64(&spot, "spot_blend"), 0.3);
    approx(field_f64(&spot, "shadow_soft_size"), 0.5);
    assert_eq!(spot["size"], Value::Null);
    assert_eq!(spot["angle_degrees"], Value::Null);
    assert_aims_at(
        &spot["rotation_euler"],
        [-3.0, 3.0, 4.0],
        [0.0, 0.0, 1.0],
        "RimSpot",
    );

    let sun = h
        .call(
            camera_light_world::handle_light_configure,
            json!({"name": "SunLight", "light_type": "SUN", "angle_degrees": 2.5, "energy": 3.0}),
        )
        .expect("light.configure SUN");
    assert_eq!(sun["light_type"], "SUN");
    approx_deg(field_f64(&sun, "angle_degrees"), 2.5);

    let switched = h
        .call(
            camera_light_world::handle_light_configure,
            json!({"name": "RimSpot", "light_type": "POINT", "energy": 100.0}),
        )
        .expect("light.configure switch type");
    assert_eq!(switched["light_type"], "POINT");
    assert_eq!(switched["spot_size_degrees"], Value::Null);
    approx(field_f64(&switched, "shadow_soft_size"), 0.5);

    expect_err(
        h.call(
            camera_light_world::handle_light_configure,
            json!({"name": "RimSpot", "light_type": "SPOT", "size": 2.0}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            camera_light_world::handle_light_configure,
            json!({"name": "KeyArea", "light_type": "AREA", "shadow_soft_size": 0.2}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            camera_light_world::handle_light_configure,
            json!({"name": "RimSpot", "light_type": "POINT", "angle_degrees": 2.0}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            camera_light_world::handle_light_configure,
            json!({"name": "Weird", "light_type": "LASER"}),
        ),
        ErrorCode::ValidationError,
    );
    expect_err(
        h.call(
            camera_light_world::handle_light_configure,
            json!({"name": "Plane", "energy": 5.0}),
        ),
        ErrorCode::InvalidState,
    );

    // ===================== world =========================================
    let world = h
        .call(
            camera_light_world::handle_world_configure,
            json!({"color": [0.05, 0.08, 0.12], "strength": 0.8}),
        )
        .expect("world.configure create");
    assert_eq!(world["world"], "World");
    assert_eq!(world["created"], true);
    approx(vec_of(&world["color"])[0], 0.05);
    approx(vec_of(&world["color"])[1], 0.08);
    approx(vec_of(&world["color"])[2], 0.12);
    approx(field_f64(&world, "strength"), 0.8);
    assert_eq!(world["hdri"], Value::Null);
    assert!(world["use_ambient_occlusion"].is_boolean());

    let strength_only = h
        .call(
            camera_light_world::handle_world_configure,
            json!({"strength": 1.5}),
        )
        .expect("world.configure strength");
    assert_eq!(strength_only["created"], false);
    approx(field_f64(&strength_only, "strength"), 1.5);
    approx(vec_of(&strength_only["color"])[2], 0.12);

    let ao = h
        .call(
            camera_light_world::handle_world_configure,
            json!({"use_ambient_occlusion": true}),
        )
        .expect("world.configure AO on");
    assert_eq!(ao["use_ambient_occlusion"], true);
    assert_eq!(ao["fast_gi_method"], "AMBIENT_OCCLUSION_ONLY");
    let no_ao = h
        .call(
            camera_light_world::handle_world_configure,
            json!({"use_ambient_occlusion": false}),
        )
        .expect("world.configure AO off");
    assert_eq!(no_ao["use_ambient_occlusion"], false);

    expect_err(
        h.call(
            camera_light_world::handle_world_configure,
            json!({"hdri_rotation_degrees": 90.0}),
        ),
        ErrorCode::InvalidState,
    );
    expect_err(
        h.call(
            camera_light_world::handle_world_configure,
            json!({"hdri_path": "/does/not/exist.hdr"}),
        ),
        ErrorCode::NotFound,
    );

    // Real HDRI shipped with Blender (read-only asset).
    let hdri = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join("opt/blender-agent-lib/5.3/datafiles/studiolights/world/studio.exr");
    if hdri.is_file() {
        let with_hdri = h
            .call(
                camera_light_world::handle_world_configure,
                json!({"hdri_path": hdri.to_str().unwrap(), "hdri_strength": 1.2}),
            )
            .expect("world.configure hdri");
        assert!(with_hdri["hdri"]["image"].is_string());
        assert_eq!(
            with_hdri["hdri"]["rotation_degrees"],
            json!([0.0, 0.0, 0.0])
        );
        approx(field_f64(&with_hdri, "strength"), 1.2);

        let rotated = h
            .call(
                camera_light_world::handle_world_configure,
                json!({"hdri_rotation_degrees": 90.0}),
            )
            .expect("world.configure hdri rotation");
        approx_deg(vec_of(&rotated["hdri"]["rotation_degrees"])[2], 90.0);

        let euler = h
            .call(
                camera_light_world::handle_world_configure,
                json!({"hdri_rotation_degrees": [10.0, 20.0, 30.0]}),
            )
            .expect("world.configure hdri euler rotation");
        approx_deg(vec_of(&euler["hdri"]["rotation_degrees"])[0], 10.0);
        approx_deg(vec_of(&euler["hdri"]["rotation_degrees"])[1], 20.0);
        approx_deg(vec_of(&euler["hdri"]["rotation_degrees"])[2], 30.0);
    }

    // ===================== cost measurements (reporting only) ============
    h.call(
        modifier::handle_add,
        json!({"object": "Plane", "type": "SMOOTH", "name": "PerfBase", "props": {"factor": 0.5}}),
    )
    .expect("add perf base modifier");
    let measure = |label: &str,
                   iterations: usize,
                   call: &mut dyn FnMut(u64) -> Result<Value, CommandError>| {
        let start = std::time::Instant::now();
        for i in 0..iterations {
            call(i as u64).unwrap_or_else(|e| panic!("{label}: {}", e.message));
        }
        println!(
            "PERF {label}: {:.3} ms/call ({iterations} calls)",
            start.elapsed().as_secs_f64() * 1000.0 / iterations as f64
        );
    };
    measure("modifier.set props", 20, &mut |i| {
        h.call(
                modifier::handle_set,
                json!({"object": "Plane", "name": "PerfBase", "props": {"factor": if i % 2 == 0 { 0.3 } else { 0.4 }}}),
            )
    });
    measure("camera.configure update", 20, &mut |i| {
        h.call(
            camera_light_world::handle_camera_configure,
            json!({"name": "HeroCam", "lens": 40.0 + (i % 5) as f64}),
        )
    });
    measure("constraint.set influence", 20, &mut |i| {
        h.call(
            constraint::handle_set,
            json!({"object": "CamForMod", "name": "Aim", "influence": 0.2 + (i % 5) as f64 * 0.1}),
        )
    });
    measure("world.configure strength", 20, &mut |i| {
        h.call(
            camera_light_world::handle_world_configure,
            json!({"strength": 1.0 + (i % 5) as f64 * 0.1}),
        )
    });
    measure("modifier.add + remove", 10, &mut |i| {
        h.call(
            modifier::handle_add,
            json!({"object": "Plane", "type": "SMOOTH", "name": format!("Perf{i}")}),
        )?;
        h.call(
            modifier::handle_remove,
            json!({"object": "Plane", "name": format!("Perf{i}")}),
        )
    });

    // Leave a clean modifier stack behind for inspection.
    let finals = shim_modifier_names(&eng, "Plane");
    assert!(
        finals
            .iter()
            .all(|m| m == "PerfBase" || !m.starts_with("Perf")),
        "temporary modifiers must be removed: {finals:?}"
    );
    println!("RS-08 final modifier stack: {finals:?}");
}

fn shim_modifier_names(eng: &BlenderEngine, object: &str) -> Vec<String> {
    let digest: Value = serde_json::from_str(&eng.scene_state_digest_json().unwrap()).unwrap();
    digest["objects"][object]["modifiers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}
