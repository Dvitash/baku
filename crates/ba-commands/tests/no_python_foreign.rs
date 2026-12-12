//! A Python operator that is not Blender's own is refused, whatever it does: here one registered
//! by a startup module of a script directory BLENDER_SYSTEM_SCRIPTS adds (environment-controlled,
//! outside the bundled scripts). Its own binary: the variable must be set before Blender starts.
//! GPU-free.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};

#[test]
fn a_python_operator_that_is_not_blenders_own_is_refused() {
    let dir = std::env::temp_dir().join(format!("ba-no-python-foreign-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("startup")).unwrap();
    let marker = dir.join("ran.txt");
    std::fs::write(
        dir.join("startup/foreign_op.py"),
        format!(
            "import bpy\n\n\nclass OBJECT_OT_foreign_marker(bpy.types.Operator):\n    bl_idname = \"object.foreign_marker\"\n    bl_label = \"Foreign Marker\"\n\n    def execute(self, context):\n        open({:?}, 'w').write('ran')\n        return {{'FINISHED'}}\n\n\ndef register():\n    bpy.utils.register_class(OBJECT_OT_foreign_marker)\n\n\ndef unregister():\n    bpy.utils.unregister_class(OBJECT_OT_foreign_marker)\n",
            marker.to_string_lossy()
        ),
    )
    .unwrap();
    // SAFETY: set before any other thread starts and before Blender reads it.
    unsafe { std::env::set_var("BLENDER_SYSTEM_SCRIPTS", &dir) };
    let eng = BlenderEngine::init_default(false).expect("ba_init failed");

    let refused: Value = serde_json::from_str(&eng.op_refused_json().unwrap()).unwrap();
    assert_eq!(
        refused["foreign"],
        json!(["object.foreign_marker"]),
        "{refused}"
    );

    let handlers = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("test-no-python-foreign");
    let mut cfg = BaConfig::default();
    let err = handlers
        .dispatch(
            "script.run",
            &json!({"code": "await bpy.ops.object.foreign_marker({});"}),
            &eng,
            &mut state,
            &mut cfg,
            &specs,
        )
        .unwrap_err();
    assert!(
        err.message
            .contains("is a Python operator that is not Blender's own, so Baku refuses it"),
        "{err:?}"
    );
    // Blender's own Python operators still work beside it.
    let out = handlers
        .dispatch(
            "script.run",
            &json!({"code": "return await bpy.ops.mesh.primitive_torus_add({});"}),
            &eng,
            &mut state,
            &mut cfg,
            &specs,
        )
        .unwrap();
    assert_eq!(out["result"], json!(["FINISHED"]), "{out}");
    assert!(!marker.exists(), "the foreign operator ran");
    let _ = std::fs::remove_dir_all(&dir);
}
