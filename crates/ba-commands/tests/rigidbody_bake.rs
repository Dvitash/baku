//! Rigid-body bake behaviour: the scene-level cache bakes once and matches a stepped
//! reference simulation, a second bake is identical, overwrite=false skips it, and
//! to_keyframes writes keys and removes the bodies.
//!
//! Blender is initialized once for this binary; sub-cases reset the file. No GPU, no render.
//! Run with --test-threads=1.

use ba_commands::handlers::{bake, escape, scene};
use ba_commands::{CommandContext, HandlerFn, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

const FRAME_END: i64 = 48;
const CHECK_FRAMES: [i64; 5] = [1, 12, 24, 36, 48];
const BOXES: [&str; 3] = ["Box0", "Box1", "Box2"];

struct Fixture {
    eng: BlenderEngine,
    specs: SpecRegistry,
    cfg: BaConfig,
    state: SessionState,
    names: Vec<String>,
}

impl Fixture {
    fn call(&mut self, handler: HandlerFn, params: Value) -> Result<Value, CommandError> {
        let mut ctx = CommandContext {
            engine: &self.eng,
            state: &mut self.state,
            config: &mut self.cfg,
            registry: &self.specs,
            registered_commands: &self.names,
        };
        handler(&mut ctx, &params)
    }

    /// Fail unless `result` matches `cmd`'s result schema.
    fn assert_schema(&self, cmd: &str, result: &Value) {
        let errors = ba_spec::validate_params(result, &self.specs.get(cmd).unwrap().result_schema);
        assert!(
            errors.is_empty(),
            "{cmd} result does not match its schema: {errors:?}\n{result}"
        );
    }
}

// Rigid-body world/object creation has no C ABI primitive yet, as in RS-12:
// SHIM_TODO(ba_rigidbody_world_add: int32_t ba_rigidbody_world_add(char **out_json))
// TEMP_PY_ADAPTER(test fixture): scene setup and independent probes for this test only.
fn py_value(eng: &BlenderEngine, code: &str) -> Value {
    let raw = eng
        .python_exec(&format!("import bpy\n{code}"))
        .expect("python fixture failed to run");
    let wrapper: Value = serde_json::from_str(&raw).expect("python wrapper json");
    assert_eq!(wrapper["ok"], true, "python fixture failed: {wrapper}");
    wrapper["result"].clone()
}

/// A floor plane keyframed to tip over the range, as a PASSIVE animated body, with
/// `BOXES` stacked above it as ACTIVE bodies, and the world cache over 1..FRAME_END.
fn build_scene(eng: &BlenderEngine) {
    eng.file_reset(320, 180, 4, 24).unwrap();
    py_value(
        eng,
        &format!(
            r#"
scene = bpy.context.scene
scene.frame_start, scene.frame_end = 1, {end}
mesh = bpy.data.meshes.new('FloorMesh')
mesh.from_pydata([(-5, -5, 0), (5, -5, 0), (5, 5, 0), (-5, 5, 0)], [], [(0, 1, 2, 3)])
mesh.update()
floor = bpy.data.objects.new('Floor', mesh)
scene.collection.objects.link(floor)
floor.rotation_euler = (0.0, 0.0, 0.0)
floor.keyframe_insert('rotation_euler', frame=1)
floor.rotation_euler = (0.0, 0.6, 0.0)
floor.keyframe_insert('rotation_euler', frame={end})
s = 0.25
box_mesh = bpy.data.meshes.new('BoxMesh')
box_mesh.from_pydata(
    [(-s, -s, -s), (s, -s, -s), (s, s, -s), (-s, s, -s),
     (-s, -s, s), (s, -s, s), (s, s, s), (-s, s, s)],
    [],
    [(0, 1, 2, 3), (4, 7, 6, 5), (0, 4, 5, 1), (1, 5, 6, 2), (2, 6, 7, 3), (3, 7, 4, 0)])
box_mesh.update()
boxes = []
for i, name in enumerate({boxes}):
    ob = bpy.data.objects.new(name, box_mesh.copy())
    ob.location = (i * 0.7 - 1.4, 0.0, 1.0 + i * 0.6)
    scene.collection.objects.link(ob)
    boxes.append(ob)
bpy.ops.rigidbody.world_add()
for ob, kind in [(floor, 'PASSIVE')] + [(b, 'ACTIVE') for b in boxes]:
    for other in bpy.data.objects:
        other.select_set(False)
    ob.select_set(True)
    bpy.context.view_layer.objects.active = ob
    bpy.ops.rigidbody.object_add(type=kind)
floor.rigid_body.kinematic = True
cache = scene.rigidbody_world.point_cache
cache.frame_start, cache.frame_end = 1, {end}
result = [ob.name for ob in scene.rigidbody_world.collection.objects]
"#,
            end = FRAME_END,
            boxes = json!(BOXES),
        ),
    );
}

/// Evaluated world locations of the boxes at `frames`, as {frame: [[x, y, z], ...]}.
fn locations(fixture: &mut Fixture, frames: &[i64]) -> Vec<Vec<[f64; 3]>> {
    let result = fixture
        .call(
            scene::handle_object_inspect,
            json!({"objects": BOXES, "frames": frames, "detail": true}),
        )
        .expect("object_inspect frames");
    let rows = result["frames"].as_array().expect("frames rows").clone();
    assert_eq!(rows.len(), frames.len(), "frames rows: {result}");
    rows.iter()
        .map(|frame| {
            BOXES
                .iter()
                .map(|name| {
                    let row = frame["objects"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|row| row["name"] == *name)
                        .unwrap_or_else(|| panic!("no row for {name} in {frame}"));
                    let location = row["location"].as_array().expect("location");
                    [
                        location[0].as_f64().unwrap(),
                        location[1].as_f64().unwrap(),
                        location[2].as_f64().unwrap(),
                    ]
                })
                .collect()
        })
        .collect()
}

fn current_frame(fixture: &mut Fixture) -> i64 {
    fixture
        .call(scene::handle_inspect, json!({"detail": true}))
        .expect("scene.inspect")["frame_current"]
        .as_i64()
        .expect("frame_current")
}

fn max_difference(a: &[Vec<[f64; 3]>], b: &[Vec<[f64; 3]>]) -> f64 {
    assert_eq!(a.len(), b.len());
    let mut worst = 0.0f64;
    for (frame_a, frame_b) in a.iter().zip(b) {
        for (row_a, row_b) in frame_a.iter().zip(frame_b) {
            for axis in 0..3 {
                worst = worst.max((row_a[axis] - row_b[axis]).abs());
            }
        }
    }
    worst
}

fn bake_rigidbody(fixture: &mut Fixture, extra: Value) -> Value {
    let mut params = json!({"kind": "RIGIDBODY", "frame_start": 1, "frame_end": FRAME_END});
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        params[key] = value;
    }
    let result = fixture
        .call(bake::handle_physics, params.clone())
        .unwrap_or_else(|e| panic!("bake.physics {params}: {e:?}"));
    fixture.assert_schema("bake.physics", &result);
    result
}

#[test]
fn rigidbody_bake_behaviour() {
    let mut fixture = Fixture {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        specs: SpecRegistry::load_all(),
        cfg: BaConfig::default(),
        state: SessionState::new("test-rigidbody-bake"),
        names: HandlerRegistry::new().names(),
    };

    // ---------------------------------------------------------------- reference
    // Stepping every frame in order runs the simulation live: the ground truth a bake
    // of the same scene has to reproduce.
    build_scene(&fixture.eng);
    let all_frames: Vec<i64> = (1..=FRAME_END).collect();
    let swept = locations(&mut fixture, &all_frames);
    let reference: Vec<Vec<[f64; 3]>> = CHECK_FRAMES
        .iter()
        .map(|frame| swept[(*frame - 1) as usize].clone())
        .collect();
    // The boxes fall and are pushed along: the frames must differ.
    assert!(
        max_difference(&reference[..1], &reference[4..]) > 0.1,
        "boxes did not move in the reference simulation: {reference:?}"
    );

    // ---------------------------------------------------------------- one bake
    build_scene(&fixture.eng);
    let baked = bake_rigidbody(&mut fixture, json!({}));
    // The rigid-body world is one cache shared by every body in it.
    assert_eq!(baked["count"], 1, "rigid-body bake: {baked}");
    let row = &baked["baked"][0];
    assert_eq!(row["kind"], "RIGIDBODY");
    assert_eq!(row["frame_count"], FRAME_END);
    let owners: Vec<&str> = row["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o.as_str().unwrap())
        .collect();
    for name in ["Floor"].iter().chain(BOXES.iter()) {
        assert!(owners.contains(name), "{name} missing from {row}");
    }
    assert_eq!(current_frame(&mut fixture), 1, "bake moved the scene frame");
    let first = locations(&mut fixture, &CHECK_FRAMES);
    assert!(
        max_difference(&first, &reference) < 1e-3,
        "baked motion differs from the stepped reference by {}\nbaked={first:?}\nreference={reference:?}",
        max_difference(&first, &reference)
    );

    // --------------------------------------------------- deterministic rebake
    build_scene(&fixture.eng);
    bake_rigidbody(&mut fixture, json!({}));
    let second = locations(&mut fixture, &CHECK_FRAMES);
    assert_eq!(
        max_difference(&first, &second),
        0.0,
        "two bakes of the same scene differ: {first:?} vs {second:?}"
    );

    // ------------------------------------------------------- overwrite = false
    let skipped = bake_rigidbody(&mut fixture, json!({"overwrite": false}));
    assert_eq!(skipped["count"], 0, "second bake rebaked: {skipped}");
    assert_eq!(skipped["skipped"].as_array().unwrap().len(), 1, "{skipped}");
    assert_eq!(skipped["skipped"][0]["reason"], "already_baked");
    assert_eq!(
        max_difference(&locations(&mut fixture, &CHECK_FRAMES), &second),
        0.0,
        "overwrite:false changed the cached motion"
    );

    // ------------------------------------------------------------ to_keyframes
    build_scene(&fixture.eng);
    let keyed = bake_rigidbody(&mut fixture, json!({"to_keyframes": true}));
    assert_eq!(
        keyed["keyed"].as_array().unwrap().len(),
        BOXES.len(),
        "PASSIVE bodies must not be keyed: {keyed}"
    );
    // 3 location + 3 rotation_euler channels per object, one key per frame.
    assert_eq!(keyed["keyed_frames"], FRAME_END);
    for row in keyed["keyed"].as_array().unwrap() {
        assert_eq!(row["channels"], 6, "{row}");
        assert_eq!(row["keys"], 6 * FRAME_END, "{row}");
    }
    assert_eq!(keyed["keys_inserted"], 6 * FRAME_END * BOXES.len() as i64);
    assert_eq!(
        current_frame(&mut fixture),
        1,
        "to_keyframes moved the scene frame"
    );
    // The keys, not a simulation, now drive the boxes: the bodies are gone and the curves
    // carry one key per frame on each channel.
    let probe = py_value(
        &fixture.eng,
        "from bpy_extras import anim_utils\n\
         res = {}\n\
         for ob in bpy.data.objects:\n\
         \x20   if ob.animation_data and ob.animation_data.action:\n\
         \x20       bag = anim_utils.action_get_channelbag_for_slot(ob.animation_data.action, ob.animation_data.action_slot)\n\
         \x20       if bag:\n\
         \x20           res[ob.name] = {'%s[%d]' % (fc.data_path, fc.array_index): len(fc.keyframe_points) for fc in bag.fcurves}\n\
         result = {'keys': res, 'bodies': [ob.name for ob in bpy.data.objects if ob.rigid_body]}",
    );
    assert_eq!(
        probe["bodies"],
        json!(["Floor"]),
        "keyed bodies were not removed: {probe}"
    );
    for name in BOXES {
        let curves = probe["keys"][name].as_object().unwrap_or_else(|| {
            panic!("no F-curves on {name}: {probe}");
        });
        assert_eq!(curves.len(), 6, "{name}: {probe}");
        for (channel, count) in curves {
            assert_eq!(count, &json!(FRAME_END), "{name}.{channel}: {probe}");
        }
    }
    // Keyed motion equals the simulation it was baked from.
    let from_keys = locations(&mut fixture, &CHECK_FRAMES);
    assert!(
        max_difference(&from_keys, &reference) < 1e-3,
        "keyed motion differs from the simulation by {}\nkeys={from_keys:?}\nreference={reference:?}",
        max_difference(&from_keys, &reference)
    );

    // ------------------------------------------------------- to_keyframes errors
    build_scene(&fixture.eng);
    let wrong_kind = fixture
        .call(
            bake::handle_physics,
            json!({"kind": "CLOTH", "to_keyframes": true, "frame_start": 1, "frame_end": 2}),
        )
        .expect_err("to_keyframes with kind CLOTH");
    assert_eq!(
        wrong_kind.code,
        ErrorCode::ValidationError,
        "{wrong_kind:?}"
    );
    assert!(wrong_kind.fix_hint.is_some());
    let not_a_body = fixture
        .call(
            bake::handle_physics,
            json!({"kind": "RIGIDBODY", "objects": ["Floor"], "to_keyframes": true,
                   "frame_start": 1, "frame_end": 2}),
        )
        .expect_err("to_keyframes on a PASSIVE body");
    assert_eq!(not_a_body.code, ErrorCode::InvalidState, "{not_a_body:?}");

    // ----------------------------------------- ops.call context_override selection
    // The override selects exactly the named objects for the call, then restores what
    // was selected before: the documented contract of context_override.selected_objects.
    build_scene(&fixture.eng);
    py_value(
        &fixture.eng,
        "for ob in bpy.data.objects:\n\
         \x20   ob.select_set(ob.name == 'Box2')\n\
         bpy.context.view_layer.objects.active = bpy.data.objects['Box2']\n\
         result = [ob.name for ob in bpy.context.selected_objects]",
    );
    let removed = fixture
        .call(
            escape::handle_ops_call,
            json!({"op": "rigidbody.objects_remove",
                   "context_override": {"active_object": "Box0", "selected_objects": ["Box0"]}}),
        )
        .expect("rigidbody.objects_remove with a selection override");
    assert_eq!(removed["status"], json!(["FINISHED"]), "{removed}");
    let after = py_value(
        &fixture.eng,
        "result = {'bodies': sorted(ob.name for ob in bpy.data.objects if ob.rigid_body),\n\
         \x20         'selected': [ob.name for ob in bpy.context.selected_objects],\n\
         \x20         'active': bpy.context.view_layer.objects.active.name}",
    );
    assert_eq!(
        after["bodies"],
        json!(["Box1", "Box2", "Floor"]),
        "the override must remove only Box0's body: {after}"
    );
    assert_eq!(
        after["selected"],
        json!(["Box2"]),
        "the previous selection must be restored: {after}"
    );
    assert_eq!(after["active"], "Box2", "{after}");

    fixture.eng.file_reset(320, 180, 4, 24).unwrap();
}
