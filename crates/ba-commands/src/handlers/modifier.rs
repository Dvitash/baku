//! Modifier command handlers: `modifier.{add,set,remove,apply}`.
//!
//! Everything that Blender already exposes through the C ABI is called directly
//! through `blender-sys`: property reads/writes use `ba_rna_get_json` /
//! `ba_rna_set_*`, scene snapshots use `ba_scene_inspect_json`, modifier stack
//! listings use `ba_scene_state_digest_json`, and object transforms use
//! `ba_object_transform`. Validation, coercion, name resolution, error messages
//! and result shaping are pure Rust.
//!
//! Blender has no C primitive for *creating* modifiers, constraints, textures or
//! world node trees yet. Each such operation is isolated behind one small
//! function in `shim` with its target C signature in a `// SHIM_TODO` comment;
//! those functions currently carry a `// TEMP_PY_ADAPTER` marker and are the only
//! place embedded Python is touched, so the lead can swap them one by one.
//!
//! `shim` is shared by all three RS-08 handler modules (`modifier`,
//! `constraint`, `camera_light_world`), which the same work package owns.

use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// RNA paths, scene snapshots and the isolated missing-primitive adapters.
pub(crate) mod shim {
    use super::*;

    pub(crate) fn internal(message: impl Into<String>) -> CommandError {
        CommandError::new(ErrorCode::InternalError, message).with_hint(
            "This is an internal blender-agent error; report it with the command parameters.",
        )
    }

    pub(crate) fn missing_param(param: &str, description: &str) -> CommandError {
        CommandError::new(
            ErrorCode::ValidationError,
            format!("Missing required parameter '{param}'"),
        )
        .with_hint(format!(
            "{description} Run `ba describe` on this command for the full schema."
        ))
        .with_details(json!({"parameter": param}))
    }

    pub(crate) fn py_str(s: &str) -> String {
        serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
    }

    /// Quote a datablock name for an RNA path: `data.objects["Name"]`.
    pub(crate) fn rna_name(name: &str) -> String {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("[\"{escaped}\"]")
    }

    /// Quote a datablock name for a Python expression.
    fn py_name(name: &str) -> String {
        format!("[{}]", py_str(name))
    }

    /// A datablock address in both flavours the adapters need: an RNA path for
    /// the `ba_rna_*` C primitives and an equivalent Python expression that the
    /// temporary adapters evaluate.
    #[derive(Debug, Clone)]
    pub(crate) struct Ref {
        pub rna: String,
        pub py: String,
    }

    impl Ref {
        pub(crate) fn prop(&self, key: &str) -> String {
            format!("{}.{}", self.rna, key)
        }

        pub(crate) fn coll(&self, key: &str, name: &str) -> Ref {
            Ref {
                rna: format!("{}.{}{}", self.rna, key, rna_name(name)),
                py: format!("{}.{}{}", self.py, key, py_name(name)),
            }
        }

        pub(crate) fn field(&self, key: &str) -> Ref {
            Ref {
                rna: format!("{}.{}", self.rna, key),
                py: format!("{}.{}", self.py, key),
            }
        }
    }

    pub(crate) fn object_ref(name: &str) -> Ref {
        Ref {
            rna: format!("data.objects{}", rna_name(name)),
            py: format!("bpy.data.objects{}", py_name(name)),
        }
    }

    pub(crate) fn texture_ref(name: &str) -> Ref {
        Ref {
            rna: format!("data.textures{}", rna_name(name)),
            py: format!("bpy.data.textures{}", py_name(name)),
        }
    }

    pub(crate) fn world_ref(name: &str) -> Ref {
        Ref {
            rna: format!("data.worlds{}", rna_name(name)),
            py: format!("bpy.data.worlds{}", py_name(name)),
        }
    }

    pub(crate) fn node_ref(world: &str, node: &str) -> Ref {
        world_ref(world).field("node_tree").coll("nodes", node)
    }

    pub(crate) fn modifier_ref(object: &str, modifier: &str) -> Ref {
        object_ref(object).coll("modifiers", modifier)
    }

    /// A constraint of the object's stack, or of its pose bone `bone`.
    pub(crate) fn constraint_ref(object: &str, bone: Option<&str>, constraint: &str) -> Ref {
        match bone {
            Some(bone) => object_ref(object)
                .field("pose")
                .coll("bones", bone)
                .coll("constraints", constraint),
            None => object_ref(object).coll("constraints", constraint),
        }
    }

    fn stack_payload(object: &str, bone: Option<&str>) -> Value {
        match bone {
            Some(bone) => json!({"object": object, "bone": bone}),
            None => json!({"object": object}),
        }
    }

    fn rna_error(err: blender_sys::ShimError, path: &str) -> CommandError {
        let mapped = map_shim_err(err);
        mapped
            .with_hint("The datablock or RNA property does not exist (or is read-only); check names with scene.inspect.")
            .with_details(json!({"rna_path": path}))
    }

    /// `ba_rna_get_json` with command-friendly errors.
    pub(crate) fn get(eng: &BlenderEngine, path: &str) -> Result<Value, CommandError> {
        let raw = eng.rna_get_json(path).map_err(|e| rna_error(e, path))?;
        serde_json::from_str(&raw)
            .map_err(|e| internal(format!("invalid RNA JSON for {path}: {e}")))
    }

    /// `ba_rna_get_json` returning `None` when the path does not resolve.
    pub(crate) fn get_opt(eng: &BlenderEngine, path: &str) -> Result<Option<Value>, CommandError> {
        match eng.rna_get_json(path) {
            Ok(raw) => serde_json::from_str(&raw)
                .map(Some)
                .map_err(|e| internal(format!("invalid RNA JSON for {path}: {e}"))),
            Err(err) if err.code == blender_sys::BA_ERR_NOT_FOUND => Ok(None),
            Err(err) => Err(rna_error(err, path)),
        }
    }

    pub(crate) fn num(eng: &BlenderEngine, path: &str) -> Result<f64, CommandError> {
        Ok(get(eng, path)?.as_f64().unwrap_or(0.0))
    }

    pub(crate) fn opt_num(eng: &BlenderEngine, path: &str) -> Result<Option<f64>, CommandError> {
        Ok(get_opt(eng, path)?.and_then(|v| v.as_f64()))
    }

    pub(crate) fn flag(eng: &BlenderEngine, path: &str) -> Result<bool, CommandError> {
        Ok(get(eng, path)?.as_bool().unwrap_or(false))
    }

    pub(crate) fn text(eng: &BlenderEngine, path: &str) -> Result<String, CommandError> {
        Ok(get(eng, path)?.as_str().unwrap_or_default().to_string())
    }

    pub(crate) fn opt_text(
        eng: &BlenderEngine,
        path: &str,
    ) -> Result<Option<String>, CommandError> {
        Ok(get_opt(eng, path)?.and_then(|v| v.as_str().map(str::to_string)))
    }

    pub(crate) fn vec(eng: &BlenderEngine, path: &str) -> Result<Vec<f64>, CommandError> {
        Ok(get(eng, path)?
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default())
    }

    pub(crate) fn set_f64(eng: &BlenderEngine, path: &str, value: f64) -> Result<(), CommandError> {
        eng.rna_set_f64(path, value).map_err(|e| rna_error(e, path))
    }

    pub(crate) fn set_i32(eng: &BlenderEngine, path: &str, value: i32) -> Result<(), CommandError> {
        eng.rna_set_i32(path, value).map_err(|e| rna_error(e, path))
    }

    pub(crate) fn set_bool(
        eng: &BlenderEngine,
        path: &str,
        value: bool,
    ) -> Result<(), CommandError> {
        eng.rna_set_bool(path, value)
            .map_err(|e| rna_error(e, path))
    }

    pub(crate) fn set_str(
        eng: &BlenderEngine,
        path: &str,
        value: &str,
    ) -> Result<(), CommandError> {
        eng.rna_set_str(path, value).map_err(|e| rna_error(e, path))
    }

    pub(crate) fn set_f32_array(
        eng: &BlenderEngine,
        path: &str,
        values: &[f32],
    ) -> Result<(), CommandError> {
        eng.rna_set_f32_array(path, values)
            .map_err(|e| rna_error(e, path))
    }

    // ---------------------------------------------------------------------
    fn owner_to_rna_prefix(owner_py: &str) -> String {
        owner_py
            .strip_prefix("bpy.context.")
            .or_else(|| owner_py.strip_prefix("bpy."))
            .unwrap_or(owner_py)
            .to_string()
    }

    #[derive(Debug, Clone)]
    pub(crate) struct PropMeta {
        pub ty: String,
        pub is_array: bool,
        pub array_length: usize,
        pub readonly: bool,
        pub enum_items: Vec<String>,
        pub fixed_type: String,
    }

    pub(crate) fn prop_info(
        eng: &BlenderEngine,
        owner_py: &str,
        keys: &[&str],
    ) -> Result<BTreeMap<String, Option<PropMeta>>, CommandError> {
        let base = owner_to_rna_prefix(owner_py);
        let mut metas = BTreeMap::new();
        for &key in keys {
            let path = format!("{base}.{key}");
            match eng.rna_prop_info_json(&path) {
                Ok(raw) => {
                    let value: Value = serde_json::from_str(&raw)
                        .map_err(|e| internal(format!("invalid rna_prop_info JSON: {e}")))?;
                    metas.insert(
                        key.to_string(),
                        Some(PropMeta {
                            ty: value
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            is_array: value
                                .get("is_array")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            array_length: value
                                .get("array_length")
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as usize,
                            readonly: value
                                .get("readonly")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            enum_items: value
                                .get("enum")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(str::to_string))
                                        .collect()
                                })
                                .unwrap_or_default(),
                            fixed_type: value
                                .get("fixed_type")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        }),
                    );
                }
                Err(err) if err.code == blender_sys::BA_ERR_NOT_FOUND => {
                    metas.insert(key.to_string(), None);
                }
                Err(err) => return Err(map_shim_err(err)),
            }
        }
        Ok(metas)
    }

    pub(crate) fn set_pointer(
        eng: &BlenderEngine,
        owner_py: &str,
        key: &str,
        kind: &str,
        name: Option<&str>,
    ) -> Result<(), CommandError> {
        let base = owner_to_rna_prefix(owner_py);
        let path = format!("{base}.{key}");
        let val = match name {
            None => Value::Null,
            Some(n) => {
                let id_kind = match kind {
                    "texture" => "Texture",
                    "image" => "Image",
                    _ => "Object",
                };
                json!({"id_kind": id_kind, "name": n})
            }
        };
        eng.rna_set_any_json(&path, &val.to_string())
            .map_err(|e| rna_error(e, &path))?;
        Ok(())
    }

    pub(crate) fn modifier_types(
        eng: &BlenderEngine,
    ) -> Result<&'static Vec<String>, CommandError> {
        static TYPES: OnceLock<Vec<String>> = OnceLock::new();
        if let Some(types) = TYPES.get() {
            return Ok(types);
        }
        let raw = eng.modifier_op_json("types", "{}").map_err(map_shim_err)?;
        let out: Value = serde_json::from_str(&raw)
            .map_err(|e| internal(format!("invalid modifier types JSON: {e}")))?;
        let mut types: Vec<String> = out
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        types.sort();
        if types.is_empty() {
            return Err(internal("could not enumerate Blender modifier types"));
        }
        let _ = TYPES.set(types);
        Ok(TYPES.get().expect("modifier types cached"))
    }

    /// Modifier stack names, in evaluation order, from the existing C digest.
    /// The object's modifier names in stack order, read one index at a time.
    pub(crate) fn modifier_names(
        eng: &BlenderEngine,
        object: &str,
    ) -> Result<Vec<String>, CommandError> {
        let owner = object_ref(object);
        let mut names = Vec::new();
        while let Ok(raw) =
            eng.rna_get_json(&format!("{}.modifiers[{}].name", owner.rna, names.len()))
        {
            match serde_json::from_str::<Value>(&raw) {
                Ok(Value::String(name)) => names.push(name),
                _ => break,
            }
        }
        Ok(names)
    }

    pub(crate) fn modifier_add(
        eng: &BlenderEngine,
        object: &str,
        type_id: &str,
        name: &str,
    ) -> Result<Option<String>, CommandError> {
        let raw = eng
            .modifier_op_json(
                "add",
                &json!({"object": object, "type": type_id, "name": name}).to_string(),
            )
            .map_err(map_shim_err)?;
        let out: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        Ok(out.get("name").and_then(Value::as_str).map(str::to_string))
    }

    pub(crate) fn modifier_remove(
        eng: &BlenderEngine,
        object: &str,
        name: &str,
    ) -> Result<bool, CommandError> {
        match eng.modifier_op_json(
            "remove",
            &json!({"object": object, "name": name}).to_string(),
        ) {
            Ok(_) => Ok(true),
            Err(e) if e.code == blender_sys::BA_ERR_NOT_FOUND => Ok(false),
            Err(e) => Err(map_shim_err(e)),
        }
    }

    pub(crate) fn modifier_move(
        eng: &BlenderEngine,
        object: &str,
        from: usize,
        to: usize,
    ) -> Result<(), CommandError> {
        eng.modifier_op_json(
            "move",
            &json!({"object": object, "from_index": from, "to_index": to}).to_string(),
        )
        .map_err(map_shim_err)?;
        Ok(())
    }

    pub(crate) fn modifier_apply(
        eng: &BlenderEngine,
        object: &str,
        name: Option<&str>,
        all: bool,
    ) -> Result<Value, CommandError> {
        let raw = eng
            .modifier_op_json(
                "apply",
                &json!({"object": object, "name": name.unwrap_or(""), "all": all}).to_string(),
            )
            .map_err(map_shim_err)?;
        serde_json::from_str(&raw)
            .map_err(|e| internal(format!("invalid modifier apply JSON: {e}")))
    }

    pub(crate) fn texture_create(
        eng: &BlenderEngine,
        name: &str,
        type_id: &str,
    ) -> Result<Option<String>, CommandError> {
        let raw = eng
            .datablock_op_json(
                "texture_create",
                &json!({"name": name, "type": type_id}).to_string(),
            )
            .map_err(map_shim_err)?;
        let out: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        Ok(out.get("name").and_then(Value::as_str).map(str::to_string))
    }

    pub(crate) fn texture_remove(eng: &BlenderEngine, name: &str) -> Result<bool, CommandError> {
        match eng.datablock_op_json("texture_remove", &json!({"name": name}).to_string()) {
            Ok(_) => Ok(true),
            Err(e) if e.code == blender_sys::BA_ERR_NOT_FOUND => Ok(false),
            Err(e) => Err(map_shim_err(e)),
        }
    }

    pub(crate) fn constraint_types(
        eng: &BlenderEngine,
    ) -> Result<&'static Vec<String>, CommandError> {
        static TYPES: OnceLock<Vec<String>> = OnceLock::new();
        if let Some(types) = TYPES.get() {
            return Ok(types);
        }
        let raw = eng
            .constraint_op_json("types", "{}")
            .map_err(map_shim_err)?;
        let out: Value = serde_json::from_str(&raw)
            .map_err(|e| internal(format!("invalid constraint types JSON: {e}")))?;
        let types: Vec<String> = out
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if types.is_empty() {
            return Err(internal("could not enumerate Blender constraint types"));
        }
        let _ = TYPES.set(types);
        Ok(TYPES.get().expect("constraint types cached"))
    }

    pub(crate) fn constraint_names(
        eng: &BlenderEngine,
        object: &str,
        bone: Option<&str>,
    ) -> Result<Vec<String>, CommandError> {
        let raw = eng
            .constraint_op_json("list", &stack_payload(object, bone).to_string())
            .map_err(map_shim_err)?;
        let out: Value = serde_json::from_str(&raw).unwrap_or(json!([]));
        Ok(out
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub(crate) fn constraint_add(
        eng: &BlenderEngine,
        object: &str,
        bone: Option<&str>,
        type_id: &str,
        name: Option<&str>,
    ) -> Result<Option<String>, CommandError> {
        let mut payload = stack_payload(object, bone);
        payload["type"] = json!(type_id);
        if let Some(name) = name {
            payload["name"] = json!(name);
        }
        let raw = eng
            .constraint_op_json("add", &payload.to_string())
            .map_err(map_shim_err)?;
        let out: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        Ok(out.get("name").and_then(Value::as_str).map(str::to_string))
    }

    pub(crate) fn constraint_remove(
        eng: &BlenderEngine,
        object: &str,
        bone: Option<&str>,
        name: &str,
    ) -> Result<bool, CommandError> {
        let mut payload = stack_payload(object, bone);
        payload["name"] = json!(name);
        match eng.constraint_op_json("remove", &payload.to_string()) {
            Ok(_) => Ok(true),
            Err(e) if e.code == blender_sys::BA_ERR_NOT_FOUND => Ok(false),
            Err(e) => Err(map_shim_err(e)),
        }
    }

    pub(crate) fn evaluated_transform(
        eng: &BlenderEngine,
        object: &str,
    ) -> Result<Value, CommandError> {
        let raw = eng
            .object_op_json("evaluated_transform", &json!({"name": object}).to_string())
            .map_err(map_shim_err)?;
        serde_json::from_str(&raw)
            .map_err(|e| internal(format!("invalid evaluated_transform JSON: {e}")))
    }

    pub(crate) fn world_ensure(eng: &BlenderEngine) -> Result<Value, CommandError> {
        let raw = eng
            .datablock_op_json("world_ensure", "{}")
            .map_err(map_shim_err)?;
        serde_json::from_str(&raw).map_err(|e| internal(format!("invalid world_ensure JSON: {e}")))
    }

    pub(crate) fn world_ensure_env(
        eng: &BlenderEngine,
        world: &str,
    ) -> Result<Value, CommandError> {
        let raw = eng
            .datablock_op_json("world_ensure_env", &json!({"world": world}).to_string())
            .map_err(map_shim_err)?;
        serde_json::from_str(&raw)
            .map_err(|e| internal(format!("invalid world_ensure_env JSON: {e}")))
    }

    pub(crate) fn world_env_state(
        eng: &BlenderEngine,
        world: &str,
    ) -> Result<(Option<String>, Option<String>), CommandError> {
        let raw = eng
            .datablock_op_json("world_env_state", &json!({"world": world}).to_string())
            .map_err(map_shim_err)?;
        let out: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        Ok((
            out.get("environment")
                .and_then(Value::as_str)
                .map(str::to_string),
            out.get("mapping")
                .and_then(Value::as_str)
                .map(str::to_string),
        ))
    }

    pub(crate) fn image_load(eng: &BlenderEngine, path: &str) -> Result<String, CommandError> {
        let raw = eng
            .datablock_op_json("image_load", &json!({"path": path}).to_string())
            .map_err(map_shim_err)?;
        let out: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        out.get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| internal("image load returned no name"))
    }

    #[derive(Debug, Clone)]
    pub(crate) struct SceneObject {
        pub name: String,
        pub ty: String,
        pub location: [f64; 3],
    }

    /// Snapshot of the objects in the active scene, from `ba_scene_inspect_json`.
    #[derive(Debug, Clone)]
    pub(crate) struct SceneView {
        pub camera: Option<String>,
        pub objects: Vec<SceneObject>,
    }

    impl SceneView {
        pub(crate) fn get(&self, name: &str) -> Option<&SceneObject> {
            self.objects.iter().find(|o| o.name == name)
        }

        pub(crate) fn of_type(&self, ty: &str) -> Vec<&SceneObject> {
            self.objects.iter().filter(|o| o.ty == ty).collect()
        }

        pub(crate) fn available(&self) -> Vec<String> {
            let mut names: Vec<String> = self.objects.iter().map(|o| o.name.clone()).collect();
            names.sort();
            names.truncate(50);
            names
        }

        pub(crate) fn require(&self, name: &str) -> Result<&SceneObject, CommandError> {
            self.get(name).ok_or_else(|| {
                CommandError::new(ErrorCode::NotFound, format!("Object '{name}' not found"))
                    .with_hint(
                        "Use scene.inspect to list object names, or object.create to add one.",
                    )
                    .with_details(json!({"object": name, "available": self.available()}))
            })
        }
    }

    /// Resolves object names for property validation.
    pub(crate) trait Objects {
        /// The object's type, or NOT_FOUND with the scene's object names.
        fn require_type(&self, name: &str) -> Result<String, CommandError>;
    }

    impl Objects for SceneView {
        fn require_type(&self, name: &str) -> Result<String, CommandError> {
            self.require(name).map(|obj| obj.ty.clone())
        }
    }

    /// Looks each name up in Blender instead of listing the scene first.
    pub(crate) struct LiveObjects<'e>(pub &'e BlenderEngine);

    impl Objects for LiveObjects<'_> {
        fn require_type(&self, name: &str) -> Result<String, CommandError> {
            match crate::handlers::scene::object_type(self.0, name) {
                Some(ty) => Ok(ty),
                None => scene_view(self.0)?.require_type(name),
            }
        }
    }

    pub(crate) fn scene_view(eng: &BlenderEngine) -> Result<SceneView, CommandError> {
        let raw = eng.scene_inspect_json().map_err(map_shim_err)?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| internal(format!("scene.inspect returned invalid JSON: {e}")))?;
        let camera = parsed
            .get("camera")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut objects = Vec::new();
        if let Some(list) = parsed.get("objects").and_then(Value::as_array) {
            for item in list {
                objects.push(SceneObject {
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    ty: item
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    location: vec3_of(item.get("location")),
                });
            }
        }
        Ok(SceneView { camera, objects })
    }

    pub(crate) fn str_of(value: &Value, key: &str) -> Option<String> {
        value.get(key).and_then(Value::as_str).map(str::to_string)
    }

    pub(crate) fn vec3_of(value: Option<&Value>) -> [f64; 3] {
        let mut out = [0.0; 3];
        if let Some(items) = value.and_then(Value::as_array) {
            for (slot, item) in out.iter_mut().zip(items) {
                *slot = item.as_f64().map(round5).unwrap_or(0.0);
            }
        }
        out
    }

    pub(crate) fn round5(value: f64) -> f64 {
        if !value.is_finite() {
            return 0.0;
        }
        let rounded = (value * 1e5).round() / 1e5;
        if rounded == 0.0 { 0.0 } else { rounded }
    }

    pub(crate) fn number_f64(value: &Value) -> Option<f64> {
        match value {
            Value::Number(n) => n.as_f64(),
            _ => None,
        }
    }

    pub(crate) fn number_i64(value: &Value) -> Option<i64> {
        match value {
            Value::Number(n) => n.as_i64(),
            _ => None,
        }
    }
}

use shim::{Objects, missing_param, number_f64, number_i64};

/// Blender property names that must go through dedicated parameters.
const FORBIDDEN_PROPS: [&str; 3] = ["name", "type", "rna_type"];

/// Axis shorthand properties that accept `XY` / `["X", "Z"]` forms.
const AXIS_PROPS: [&str; 3] = ["use_axis", "use_bisect_axis", "use_bisect_flip_axis"];

/// Procedural texture types accepted by the `texture` parameter.
const TEXTURE_TYPES: [&str; 5] = ["CLOUDS", "VORONOI", "MARBLE", "STUCCI", "WOOD"];

/// Keys accepted inside the `texture` parameter (mirrors the command schema).
const TEXTURE_KEYS: [&str; 8] = [
    "name",
    "type",
    "noise_scale",
    "noise_depth",
    "noise_basis",
    "noise_type",
    "intensity",
    "contrast",
];

fn humanize(type_id: &str) -> String {
    type_id
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    let mut out = first.to_uppercase().collect::<String>();
                    out.push_str(&chars.as_str().to_lowercase());
                    out
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn props_of(params: &Value) -> Result<Map<String, Value>, CommandError> {
    match params.get("props") {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(other) => Err(CommandError::new(
            ErrorCode::ValidationError,
            "'props' must be a JSON object of RNA property names to values",
        )
        .with_hint("Example: {\"levels\": 2, \"render_levels\": 2} for SUBSURF.")
        .with_details(json!({"props": other}))),
    }
}

/// Convert axis shorthand (`"X"`, `"XY"`, `["X","Z"]`) into `[bool; 3]`.
fn axis_shorthand(value: &Value) -> Option<[bool; 3]> {
    let text = match value {
        Value::String(s) => s.to_lowercase(),
        Value::Array(items) if !items.is_empty() && items.iter().all(Value::is_string) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("")
            .to_lowercase(),
        _ => return None,
    };
    Some([text.contains('x'), text.contains('y'), text.contains('z')])
}

enum Assign {
    Float(f64),
    Int(i32),
    Boolean(bool),
    Text(String),
    FloatArray(Vec<f32>),
    IntArray(Vec<i32>),
    BoolArray(Vec<bool>),
    Object(Option<String>),
    /// Any other datablock pointer: its RNA type, bpy.data collection and name (None clears).
    Id {
        fixed_type: String,
        collection: &'static str,
        name: Option<String>,
    },
}

/// bpy.data collection holding datablocks of an RNA pointer type, for pointers set by name.
fn id_collection(fixed_type: &str) -> Option<&'static str> {
    Some(match fixed_type {
        "Mesh" => "meshes",
        "Material" => "materials",
        "Texture"
        | "ImageTexture"
        | "CloudsTexture"
        | "NoiseTexture"
        | "VoronoiTexture"
        | "MarbleTexture"
        | "WoodTexture"
        | "MusgraveTexture"
        | "StucciTexture"
        | "BlendTexture"
        | "MagicTexture"
        | "DistortedNoiseTexture" => "textures",
        "Image" => "images",
        "World" => "worlds",
        "Camera" => "cameras",
        "Light" | "PointLight" | "SunLight" | "SpotLight" | "AreaLight" => "lights",
        "Collection" => "collections",
        "NodeTree" | "ShaderNodeTree" | "GeometryNodeTree" | "CompositorNodeTree"
        | "TextureNodeTree" => "node_groups",
        "Action" => "actions",
        "Armature" => "armatures",
        "Curve" | "TextCurve" | "SurfaceCurve" => "curves",
        "Scene" => "scenes",
        "Text" => "texts",
        "VectorFont" => "fonts",
        "MovieClip" => "movieclips",
        "Sound" => "sounds",
        "ParticleSettings" => "particles",
        "Key" => "shape_keys",
        "Lattice" => "lattices",
        "Speaker" => "speakers",
        "CacheFile" => "cache_files",
        "Palette" => "palettes",
        "Mask" => "masks",
        "LightProbe" => "lightprobes",
        "GreasePencil" => "grease_pencils",
        "PointCloud" => "pointclouds",
        "Volume" => "volumes",
        "Curves" => "hair_curves",
        _ => return None,
    })
}

/// Collections searched to name the actual type of a datablock passed to the wrong pointer.
const ID_COLLECTIONS: [(&str, &str); 16] = [
    ("objects", "Object"),
    ("meshes", "Mesh"),
    ("materials", "Material"),
    ("textures", "Texture"),
    ("images", "Image"),
    ("node_groups", "NodeTree"),
    ("collections", "Collection"),
    ("actions", "Action"),
    ("worlds", "World"),
    ("cameras", "Camera"),
    ("lights", "Light"),
    ("armatures", "Armature"),
    ("curves", "Curve"),
    ("texts", "Text"),
    ("fonts", "VectorFont"),
    ("scenes", "Scene"),
];

/// Validate and coerce one JSON value against the live RNA metadata.
fn coerce_prop(
    view: &dyn shim::Objects,
    meta: &shim::PropMeta,
    value: &Value,
    label: &str,
    key: &str,
) -> Result<Assign, CommandError> {
    let bad_type = |expected: &str| {
        CommandError::new(
            ErrorCode::ValidationError,
            format!("{label}: expected {expected}"),
        )
        .with_hint(format!(
            "The RNA property '{key}' on this datablock has type {}.",
            meta.ty
        ))
        .with_details(json!({"property": key, "value": value, "rna_type": meta.ty}))
    };

    if meta.is_array {
        let items = match value {
            Value::Array(items) => items,
            _ => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("{label}: expected an array of {} values", meta.array_length),
                )
                .with_hint("Pass a JSON array, e.g. [1.0, 0.0, 0.0].")
                .with_details(json!({"property": key, "value": value})));
            }
        };
        if meta.array_length > 0 && items.len() != meta.array_length {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "{label}: expected an array of exactly {} values, got {}",
                    meta.array_length,
                    items.len()
                ),
            )
            .with_hint("Check the array length in `ba describe` for this command.")
            .with_details(json!({"property": key, "array_length": meta.array_length})));
        }
        return match meta.ty.as_str() {
            "FLOAT" => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(
                        number_f64(item).ok_or_else(|| bad_type("an array of numbers"))? as f32,
                    );
                }
                Ok(Assign::FloatArray(out))
            }
            "INT" => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(
                        number_i64(item).ok_or_else(|| bad_type("an array of integers"))? as i32,
                    );
                }
                Ok(Assign::IntArray(out))
            }
            "BOOLEAN" => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(
                        item.as_bool()
                            .ok_or_else(|| bad_type("an array of booleans"))?,
                    );
                }
                Ok(Assign::BoolArray(out))
            }
            _ => Err(bad_type("an array of float, int or boolean values")),
        };
    }

    match meta.ty.as_str() {
        "POINTER" => {
            let collection = if meta.fixed_type == "Object" {
                None
            } else {
                Some(id_collection(&meta.fixed_type).ok_or_else(|| {
                    CommandError::new(
                        ErrorCode::ValidationError,
                        format!(
                            "{label}: a {} reference is not a datablock and cannot be set by name",
                            meta.fixed_type
                        ),
                    )
                    .with_hint("Pointer properties take datablock names (objects, materials, images, node groups, actions, ...).")
                    .with_details(json!({"property": key, "fixed_type": meta.fixed_type}))
                })?)
            };
            let name = match value {
                Value::Null => None,
                Value::String(name) => Some(name.as_str()),
                Value::Object(map) => map
                    .get("object")
                    .or_else(|| map.get("name"))
                    .and_then(Value::as_str),
                _ => {
                    return Err(bad_type(&format!(
                        "a {} name string, a {{\"name\": name}} map, or null",
                        meta.fixed_type
                    )));
                }
            };
            if let Some(collection) = collection {
                return Ok(Assign::Id {
                    fixed_type: meta.fixed_type.clone(),
                    collection,
                    name: name.filter(|n| !n.is_empty()).map(str::to_string),
                });
            }
            let target = match name {
                None | Some("") => None,
                Some(name) => {
                    view.require_type(name)?;
                    Some(name.to_string())
                }
            };
            Ok(Assign::Object(target))
        }
        "ENUM" => {
            let text = value.as_str().ok_or_else(|| bad_type("an enum string"))?;
            if !meta.enum_items.iter().any(|item| item == text) {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("{label}: invalid enum value '{text}'"),
                )
                .with_hint(format!("Expected one of: {}", meta.enum_items.join(", ")))
                .with_details(json!({"property": key, "value": text, "allowed": meta.enum_items})));
            }
            Ok(Assign::Text(text.to_string()))
        }
        "BOOLEAN" => Ok(Assign::Boolean(
            value.as_bool().ok_or_else(|| bad_type("a boolean"))?,
        )),
        "INT" => Ok(Assign::Int(
            number_i64(value).ok_or_else(|| bad_type("a 32-bit integer"))? as i32,
        )),
        "FLOAT" => Ok(Assign::Float(
            number_f64(value).ok_or_else(|| bad_type("a number"))?,
        )),
        "STRING" => Ok(Assign::Text(
            value
                .as_str()
                .ok_or_else(|| bad_type("a string"))?
                .to_string(),
        )),
        other => Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("{label}: RNA type {other} cannot be set through props"),
        )
        .with_hint(
            "Only numeric, boolean, string, enum, array and Object-reference properties are supported.",
        )
        .with_details(json!({"property": key, "rna_type": other}))),
    }
}

fn assign_prop(
    eng: &BlenderEngine,
    owner: &shim::Ref,
    key: &str,
    assign: Assign,
) -> Result<(), CommandError> {
    let path = owner.prop(key);
    let context = |err: CommandError| err.with_details(json!({"property": key, "rna_path": path}));
    match assign {
        Assign::Float(value) => shim::set_f64(eng, &path, value).map_err(context),
        Assign::Int(value) => shim::set_i32(eng, &path, value).map_err(context),
        Assign::Boolean(value) => shim::set_bool(eng, &path, value).map_err(context),
        Assign::Text(value) => shim::set_str(eng, &path, &value).map_err(context),
        Assign::FloatArray(values) => shim::set_f32_array(eng, &path, &values).map_err(context),
        Assign::IntArray(values) => {
            for (index, value) in values.iter().enumerate() {
                shim::set_i32(eng, &format!("{path}[{index}]"), *value).map_err(context)?;
            }
            Ok(())
        }
        Assign::BoolArray(values) => {
            for (index, value) in values.iter().enumerate() {
                shim::set_bool(eng, &format!("{path}[{index}]"), *value).map_err(context)?;
            }
            Ok(())
        }
        Assign::Object(name) => {
            shim::set_pointer(eng, &owner.py, key, "object", name.as_deref()).map_err(context)
        }
        Assign::Id {
            fixed_type,
            collection,
            name,
        } => {
            if let Some(name) = &name {
                require_id(eng, &fixed_type, collection, name).map_err(context)?;
            }
            let value = match &name {
                None => Value::Null,
                Some(name) => json!({"id_kind": fixed_type, "name": name}),
            };
            eng.rna_set_any_json(&path, &value.to_string())
                .map_err(|e| context(crate::handlers::scene::shim_err(e)))?;
            // Blender ignores a pointer of the wrong type; read it back so that never passes silently.
            let now = shim::opt_text(eng, &path).ok().flatten();
            if now.as_deref() != name.as_deref() {
                return Err(context(
                    CommandError::new(
                        ErrorCode::BlenderError,
                        format!("Blender did not accept {fixed_type} '{}' for '{key}'", name.as_deref().unwrap_or("")),
                    )
                    .with_hint("The property refused this datablock (Blender's poll or type check); pick another datablock of the right kind."),
                ));
            }
            Ok(())
        }
    }
}

/// NOT_FOUND for a datablock name that does not exist, naming its actual type when the name
/// belongs to another kind of datablock.
fn require_id(
    eng: &BlenderEngine,
    fixed_type: &str,
    collection: &str,
    name: &str,
) -> Result<(), CommandError> {
    let exists = |coll: &str| {
        eng.rna_get_json(&format!("data.{coll}{}", shim::rna_name(name)))
            .is_ok()
    };
    if exists(collection) {
        return Ok(());
    }
    let actual: Vec<&str> = ID_COLLECTIONS
        .iter()
        .filter(|(coll, _)| *coll != collection && exists(coll))
        .map(|(_, ty)| *ty)
        .collect();
    let error = if actual.is_empty() {
        CommandError::new(
            ErrorCode::NotFound,
            format!("{fixed_type} '{name}' not found"),
        )
        .with_hint(format!(
            "Create it first, or check the name in bpy.data.{collection}."
        ))
    } else {
        CommandError::new(
            ErrorCode::ValidationError,
            format!("'{name}' is a {}, not a {fixed_type}", actual.join(" / ")),
        )
        .with_hint(format!(
            "This property takes a {fixed_type} (bpy.data.{collection})."
        ))
    };
    Err(error.with_details(json!({"name": name, "expected": fixed_type, "found": actual})))
}

/// Validate `props` against `owner` and assign them; returns the number written.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_props(
    eng: &BlenderEngine,
    view: &dyn shim::Objects,
    owner: &shim::Ref,
    props: &Map<String, Value>,
    kind: &str,
) -> Result<usize, CommandError> {
    if props.is_empty() {
        return Ok(0);
    }
    for key in props.keys() {
        if FORBIDDEN_PROPS.contains(&key.as_str()) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("Cannot set {kind} property '{key}' through props"),
            )
            .with_hint("Use the dedicated 'name' / 'type' parameters instead.")
            .with_details(json!({"property": key, "forbidden": FORBIDDEN_PROPS})));
        }
    }
    let keys: Vec<&str> = props.keys().map(String::as_str).collect();
    let metas = shim::prop_info(eng, &owner.py, &keys)?;
    for (key, value) in props {
        let meta = match metas.get(key).and_then(|m| m.as_ref()) {
            Some(meta) => meta,
            None => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Unknown {kind} property '{key}'"),
                )
                .with_hint("Property names come from Blender's RNA; check the datablock's live properties.")
                .with_details(json!({"property": key})));
            }
        };
        if meta.readonly {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("{kind} property '{key}' is read-only"),
            )
            .with_hint("Pick a writable property instead; read-only values cannot be authored.")
            .with_details(json!({"property": key})));
        }
        let label = format!("{kind} property '{key}'");
        let value = if AXIS_PROPS.contains(&key.as_str()) {
            match axis_shorthand(value) {
                Some(axes) => json!(axes),
                None => value.clone(),
            }
        } else {
            value.clone()
        };
        let assign = coerce_prop(view, meta, &value, &label, key)?;
        assign_prop(eng, owner, key, assign)?;
    }
    Ok(props.len())
}

fn require_modifier(object: &str, modifiers: &[String], name: &str) -> Result<usize, CommandError> {
    modifiers.iter().position(|m| m == name).ok_or_else(|| {
        CommandError::new(
            ErrorCode::NotFound,
            format!("Modifier '{name}' not found on object '{object}'"),
        )
        .with_hint("Use modifier.add to create it, or check the object's modifier stack.")
        .with_details(json!({"object": object, "modifier": name, "available": modifiers}))
    })
}

/// `modifier.add`: append a modifier and configure it from `props` + `texture`.
pub fn handle_add(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::LiveObjects(eng);
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("object", "Name of the target object."))?;
    let obj_ty = view.require_type(object)?;
    crate::eval::flush_if_animated(eng, ctx.state, &[object.to_string()])?;
    let type_id = params
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("type", "Blender modifier type identifier, e.g. SUBSURF."))?;

    let types = shim::modifier_types(eng)?;
    if !types.iter().any(|t| t == type_id) {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!("Unknown modifier type '{type_id}'"),
        )
        .with_hint("Pick a type from the available list in the error details.")
        .with_details(json!({"modifier_type": type_id, "available": types})));
    }

    let before = shim::modifier_names(eng, object)?;
    let explicit_name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(name) = explicit_name
        && before.iter().any(|m| m == name)
    {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!("Modifier '{name}' already exists on object '{object}'"),
        )
        .with_hint("Pick another name or use modifier.set to update the existing modifier.")
        .with_details(json!({"object": object, "modifier": name, "available": &before})));
    }
    let requested_name = explicit_name
        .map(str::to_string)
        .unwrap_or_else(|| humanize(type_id));

    let created = shim::modifier_add(eng, object, type_id, &requested_name)?;
    let mod_name = match created {
        Some(name) => name,
        None => {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!(
                    "Cannot add modifier type '{type_id}' to {} object '{object}'",
                    obj_ty.to_lowercase()
                ),
            )
            .with_hint(
                "The object type or its existing stack does not accept this modifier. Modifiers need a geometry object: MESH, CURVE, SURFACE, FONT, LATTICE, POINTCLOUD, VOLUME, CURVES or GREASEPENCIL; Empties accept only NODES (Geometry Nodes), while cameras, lights and armatures accept none. CLOTH, COLLISION, DYNAMIC_PAINT, FLUID and SOFTBODY allow only one per object.",
            )
            .with_details(json!({"object": object, "object_type": obj_ty, "modifier_type": type_id})));
        }
    };
    let owner = shim::modifier_ref(object, &mod_name);

    let index = before.len();
    let mut created_texture: Option<String> = None;
    let outcome = configure_added(
        eng,
        &view,
        object,
        &mod_name,
        &owner,
        index,
        params,
        &mut created_texture,
    );
    match outcome {
        Ok(result) => Ok(result),
        Err(err) => {
            if let Some(texture) = created_texture {
                let _ = shim::texture_remove(eng, &texture);
            }
            let _ = shim::modifier_remove(eng, object, &mod_name);
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn configure_added(
    eng: &BlenderEngine,
    view: &dyn shim::Objects,
    object: &str,
    mod_name: &str,
    owner: &shim::Ref,
    index: usize,
    params: &Value,
    created_texture: &mut Option<String>,
) -> Result<Value, CommandError> {
    let props = props_of(params)?;
    apply_props(eng, view, owner, &props, "modifier")?;

    if let Some(spec) = params.get("texture").filter(|v| !v.is_null()) {
        let spec = spec.as_object().ok_or_else(|| {
            CommandError::new(
                ErrorCode::ValidationError,
                "'texture' must be a JSON object",
            )
            .with_hint("Example: {\"type\": \"CLOUDS\", \"noise_scale\": 0.3}.")
            .with_details(json!({"texture": spec}))
        })?;
        for key in spec.keys() {
            if !TEXTURE_KEYS.contains(&key.as_str()) {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Unknown texture property '{key}'"),
                )
                .with_hint("Supported texture keys are name, type, noise_scale, noise_depth, noise_basis, noise_type, intensity and contrast.")
                .with_details(json!({"property": key, "allowed": TEXTURE_KEYS})));
            }
        }
        let tex_type = spec.get("type").and_then(Value::as_str).unwrap_or("CLOUDS");
        if !TEXTURE_TYPES.contains(&tex_type) {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!("Invalid texture type '{tex_type}'"),
            )
            .with_hint("Use one of the procedural texture types listed in the details.")
            .with_details(json!({"texture_type": tex_type, "allowed": TEXTURE_TYPES})));
        }
        let metas = shim::prop_info(eng, &owner.py, &["texture"])?;
        match metas.get("texture").and_then(|m| m.as_ref()) {
            Some(meta) if meta.ty == "POINTER" => {}
            _ => {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!("Modifier '{mod_name}' has no texture slot"),
                )
                .with_hint("Only texture-based modifiers such as DISPLACE accept a 'texture'.")
                .with_details(json!({"object": object, "modifier": mod_name})));
            }
        }

        let tex_name = spec
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{mod_name}_tex"));
        let actual = shim::texture_create(eng, &tex_name, tex_type)?.ok_or_else(|| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("Could not create texture '{tex_name}' of type '{tex_type}'"),
            )
            .with_hint("Pick a different texture name or one of the supported procedural types.")
        })?;
        *created_texture = Some(actual.clone());

        let mut tex_props = spec.clone();
        tex_props.remove("name");
        tex_props.remove("type");
        apply_props(
            eng,
            view,
            &shim::texture_ref(&actual),
            &tex_props,
            "texture",
        )?;
        shim::set_pointer(eng, &owner.py, "texture", "texture", Some(&actual))?;
    }

    if let Some(value) = params.get("show_viewport") {
        let value = value.as_bool().unwrap_or(true);
        shim::set_bool(eng, &owner.prop("show_viewport"), value)?;
    }
    if let Some(value) = params.get("show_render") {
        let value = value.as_bool().unwrap_or(true);
        shim::set_bool(eng, &owner.prop("show_render"), value)?;
    }

    let mut index = index;
    if let Some(raw) = params.get("index").filter(|v| !v.is_null()) {
        let wanted = raw.as_u64().filter(|i| *i as usize <= index).ok_or_else(|| {
            CommandError::new(
                ErrorCode::ValidationError,
                format!("'index' must be an integer from 0 to {index} (the stack has {index} other modifier(s))"),
            )
            .with_hint("0 puts the modifier first; leave index out to append it.")
            .with_details(json!({"index": raw, "count": index}))
        })? as usize;
        if wanted != index {
            shim::modifier_move(eng, object, index, wanted)?;
            index = wanted;
        }
    }
    modifier_result(eng, object, mod_name, index, created_texture.as_deref())
}

fn modifier_result(
    eng: &BlenderEngine,
    object: &str,
    mod_name: &str,
    index: usize,
    texture: Option<&str>,
) -> Result<Value, CommandError> {
    let owner = shim::modifier_ref(object, mod_name);
    Ok(json!({
        "object": object,
        "name": mod_name,
        "type": shim::text(eng, &owner.prop("type"))?,
        "index": index,
        "show_viewport": shim::flag(eng, &owner.prop("show_viewport"))?,
        "show_render": shim::flag(eng, &owner.prop("show_render"))?,
        "texture": shim::opt_text(eng, &owner.prop("texture"))?
            .or_else(|| texture.map(str::to_string)),
    }))
}

/// `modifier.set`: update properties, toggle flags, or reorder a modifier.
pub fn handle_set(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::scene_view(eng)?;
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("object", "Name of the target object."))?;
    view.require(object)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("name", "Existing modifier name."))?;

    let existing = shim::modifier_names(eng, object)?;
    let previous_index = require_modifier(object, &existing, name)?;
    let owner = shim::modifier_ref(object, name);

    let props = props_of(params)?;
    apply_props(eng, &view, &owner, &props, "modifier")?;

    if let Some(value) = params.get("show_viewport") {
        let value = value.as_bool().unwrap_or(true);
        shim::set_bool(eng, &owner.prop("show_viewport"), value)?;
    }
    if let Some(value) = params.get("show_render") {
        let value = value.as_bool().unwrap_or(true);
        shim::set_bool(eng, &owner.prop("show_render"), value)?;
    }

    let raw_index = params.get("index").filter(|v| !v.is_null());
    if let Some(raw_index) = raw_index {
        let new_index = raw_index.as_u64().ok_or_else(|| {
            CommandError::new(
                ErrorCode::ValidationError,
                "'index' must be a non-negative integer",
            )
            .with_hint("0 is the first modifier evaluated in the stack.")
            .with_details(json!({"index": raw_index}))
        })? as usize;
        if new_index >= existing.len() {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "index {new_index} is out of range for {} modifier(s)",
                    existing.len()
                ),
            )
            .with_hint("Use an index smaller than the modifier count listed in the details.")
            .with_details(json!({"index": new_index, "count": existing.len()})));
        }
        if new_index != previous_index {
            shim::modifier_move(eng, object, previous_index, new_index)?;
            let _ = eng.depsgraph_update();
        }
    }

    let index = shim::modifier_names(eng, object)?
        .iter()
        .position(|m| m == name)
        .unwrap_or(previous_index);
    Ok(json!({
        "object": object,
        "name": name,
        "index": index,
        "previous_index": previous_index,
        "show_viewport": shim::flag(eng, &owner.prop("show_viewport"))?,
        "show_render": shim::flag(eng, &owner.prop("show_render"))?,
    }))
}

/// `modifier.remove`: drop one modifier from the stack.
pub fn handle_remove(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::scene_view(eng)?;
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("object", "Name of the target object."))?;
    view.require(object)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("name", "Modifier name to remove."))?;

    require_modifier(object, &shim::modifier_names(eng, object)?, name)?;
    if !shim::modifier_remove(eng, object, name)? {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Modifier '{name}' not found on object '{object}'"),
        )
        .with_hint("Use scene.inspect or modifier.add before removing."));
    }
    let remaining = shim::modifier_names(eng, object)?;
    Ok(json!({
        "object": object,
        "name": name,
        "removed": true,
        "remaining": remaining.len(),
        "modifiers": remaining,
    }))
}

/// `modifier.apply`: bake the evaluated mesh headlessly (depsgraph, no bpy.ops).
pub fn handle_apply(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let eng = ctx.engine;
    let view = shim::scene_view(eng)?;
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("object", "Name of the target object."))?;
    let obj = view.require(object)?;
    if obj.ty != "MESH" {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!(
                "modifier.apply requires a MESH object; '{object}' is {}",
                obj.ty
            ),
        )
        .with_hint(
            "Convert the object to a mesh first (object.create + mesh.from_data), then apply.",
        )
        .with_details(json!({"object": object, "type": obj.ty})));
    }

    let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
    let name = params.get("name").and_then(Value::as_str);
    let existing = shim::modifier_names(eng, object)?;

    if all {
        if existing.is_empty() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("Object '{object}' has no modifiers to apply"),
            )
            .with_hint("Add one with modifier.add before applying.")
            .with_details(json!({"object": object})));
        }
    } else {
        let name = name.ok_or_else(|| {
            CommandError::new(
                ErrorCode::ValidationError,
                "Provide 'name' (apply one modifier) or 'all': true (apply the whole stack)",
            )
            .with_hint("Use {\"all\": true} to bake the whole enabled stack.")
            .with_details(json!({"object": object}))
        })?;
        require_modifier(object, &existing, name)?;
        let visible = shim::flag(eng, &shim::modifier_ref(object, name).prop("show_viewport"))?;
        if !visible {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!("Modifier '{name}' is disabled (show_viewport=false)"),
            )
            .with_hint("Enable it with modifier.set {\"show_viewport\": true}, then apply.")
            .with_details(json!({"object": object, "modifier": name})));
        }
    }

    let result = shim::modifier_apply(eng, object, name, all)?;
    let names = |key: &str| -> Vec<String> {
        result
            .get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let count = |key: &str| result.get(key).and_then(Value::as_u64).unwrap_or(0);
    Ok(json!({
        "object": object,
        "applied": names("applied"),
        "modifiers": names("remaining"),
        "vertices": count("verts"),
        "edges": count("edges"),
        "polygons": count("polys"),
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("modifier.add", handle_add);
    reg.register("modifier.set", handle_set);
    reg.register("modifier.remove", handle_remove);
    reg.register("modifier.apply", handle_apply);
}
