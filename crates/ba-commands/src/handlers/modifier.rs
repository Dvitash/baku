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
    fn rna_name(name: &str) -> String {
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

    pub(crate) fn constraint_ref(object: &str, constraint: &str) -> Ref {
        object_ref(object).coll("constraints", constraint)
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
    // TEMP_PY_ADAPTER runner: only the isolated adapters below may use it.
    // ---------------------------------------------------------------------
    const TEMP_PRELUDE: &str = r#"import bpy, json, math
from mathutils import Vector, Matrix, Euler, Color

def _ser(v, d=5):
    if v is None or isinstance(v, (bool, int, str)):
        return v
    if isinstance(v, float):
        return None if (math.isnan(v) or math.isinf(v)) else round(v, d)
    if isinstance(v, (Vector, Euler, Color)):
        return [round(float(x), d) for x in v]
    if isinstance(v, Matrix):
        return [[round(float(c), d) for c in row] for row in v]
    if isinstance(v, bpy.types.ID):
        return v.name
    if hasattr(v, "__iter__") and not isinstance(v, (bytes, bytearray)):
        try:
            return [_ser(x, d) for x in v]
        except Exception:
            return str(v)
    return str(v)
"#;

    /// TEMP_PY_ADAPTER helper used only by the isolated adapters below.
    fn temp_run(eng: &BlenderEngine, body: &str, args: &Value) -> Result<Value, CommandError> {
        let literal =
            serde_json::to_string(&args.to_string()).map_err(|e| internal(e.to_string()))?;
        let code = format!("{}\n_a = json.loads({})\n{}\n", TEMP_PRELUDE, literal, body);
        let raw = eng.python_exec(&code).map_err(map_shim_err)?;
        let payload: Value = serde_json::from_str(&raw)
            .map_err(|e| internal(format!("temporary adapter returned non-JSON: {e}")))?;
        if payload.get("ok").and_then(Value::as_bool) != Some(true) {
            let traceback = payload
                .get("traceback")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let last = traceback
                .trim()
                .lines()
                .last()
                .unwrap_or("unknown adapter error")
                .trim()
                .to_string();
            return Err(CommandError::new(
                ErrorCode::BlenderError,
                format!("missing Blender primitive failed: {last}"),
            )
            .with_hint("This operation still runs through a temporary adapter; report the failure with its parameters.")
            .with_details(json!({"traceback": traceback})));
        }
        Ok(payload.get("result").cloned().unwrap_or(Value::Null))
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

    /// TEMP_PY_ADAPTER (read-only introspection).
    ///
    /// SHIM_TODO(ba_rna_prop_info: int32_t ba_rna_prop_info(const char *rna_path, char **out_json);)
    /// Returns `{type,is_array,array_length,readonly,enum,fixed_type}` for an RNA property.
    pub(crate) fn prop_info(
        eng: &BlenderEngine,
        owner_py: &str,
        keys: &[&str],
    ) -> Result<BTreeMap<String, Option<PropMeta>>, CommandError> {
        let body = r#"_t = eval(_a["owner"], {"bpy": bpy})
_r = {}
for _k in _a["keys"]:
    _p = _t.bl_rna.properties.get(_k)
    if _p is None:
        _r[_k] = None
    else:
        _r[_k] = {
            "type": _p.type,
            "is_array": bool(getattr(_p, "is_array", False)),
            "array_length": int(getattr(_p, "array_length", 0) or 0),
            "readonly": bool(getattr(_p, "is_readonly", False)),
            "enum": [e.identifier for e in _p.enum_items] if _p.type == "ENUM" else [],
            "fixed_type": (_p.fixed_type.identifier if _p.type == "POINTER" and _p.fixed_type else ""),
        }
result = _r"#;
        let out = temp_run(eng, body, &json!({"owner": owner_py, "keys": keys}))?;
        let obj = out
            .as_object()
            .ok_or_else(|| internal("property info adapter returned a non-object"))?;
        let mut metas = BTreeMap::new();
        for (key, value) in obj {
            let meta = if value.is_null() {
                None
            } else {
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
                })
            };
            metas.insert(key.clone(), meta);
        }
        Ok(metas)
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_rna_set_pointer_id: int32_t ba_rna_set_pointer_id(const char *rna_path, const char *id_kind, const char *id_name, int32_t clear);)
    pub(crate) fn set_pointer(
        eng: &BlenderEngine,
        owner_py: &str,
        key: &str,
        kind: &str,
        name: Option<&str>,
    ) -> Result<(), CommandError> {
        let body = r#"_t = eval(_a["owner"], {"bpy": bpy})
_n = _a["name"]
if _n is None:
    _v = None
elif _a["kind"] == "texture":
    _v = bpy.data.textures[_n]
elif _a["kind"] == "image":
    _v = bpy.data.images[_n]
else:
    _v = bpy.data.objects[_n]
setattr(_t, _a["key"], _v)
result = True"#;
        temp_run(
            eng,
            body,
            &json!({"owner": owner_py, "key": key, "kind": kind, "name": name}),
        )?;
        Ok(())
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_modifier_types: int32_t ba_modifier_types(char **out_json);)
    pub(crate) fn modifier_types(
        eng: &BlenderEngine,
    ) -> Result<&'static Vec<String>, CommandError> {
        static TYPES: OnceLock<Vec<String>> = OnceLock::new();
        if let Some(types) = TYPES.get() {
            return Ok(types);
        }
        let body = r#"result = sorted(e.identifier for e in bpy.types.Modifier.bl_rna.properties["type"].enum_items)"#;
        let out = temp_run(eng, body, &json!({}))?;
        let types: Vec<String> = out
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if types.is_empty() {
            return Err(internal("could not enumerate Blender modifier types"));
        }
        let _ = TYPES.set(types);
        Ok(TYPES.get().expect("modifier types cached"))
    }

    /// Modifier stack names, in evaluation order, from the existing C digest.
    pub(crate) fn modifier_names(
        eng: &BlenderEngine,
        object: &str,
    ) -> Result<Vec<String>, CommandError> {
        let raw = eng.scene_state_digest_json().map_err(map_shim_err)?;
        let digest: Value = serde_json::from_str(&raw)
            .map_err(|e| internal(format!("state digest returned invalid JSON: {e}")))?;
        Ok(digest
            .get("objects")
            .and_then(|o| o.get(object))
            .and_then(|o| o.get("modifiers"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_modifier_add: int32_t ba_modifier_add(const char *obj_name, const char *type, const char *name, char **out_name);)
    pub(crate) fn modifier_add(
        eng: &BlenderEngine,
        object: &str,
        type_id: &str,
        name: &str,
    ) -> Result<Option<String>, CommandError> {
        let body = r#"_ob = bpy.data.objects[_a["object"]]
_m = _ob.modifiers.new(name=_a["name"], type=_a["type"])
result = None if _m is None else _m.name"#;
        let out = temp_run(
            eng,
            body,
            &json!({"object": object, "type": type_id, "name": name}),
        )?;
        Ok(out.as_str().map(str::to_string))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_modifier_remove: int32_t ba_modifier_remove(const char *obj_name, const char *mod_name);)
    pub(crate) fn modifier_remove(
        eng: &BlenderEngine,
        object: &str,
        name: &str,
    ) -> Result<bool, CommandError> {
        let body = r#"_m = bpy.data.objects[_a["object"]].modifiers.get(_a["name"])
if _m is None:
    result = False
else:
    bpy.data.objects[_a["object"]].modifiers.remove(_m)
    result = True"#;
        let out = temp_run(eng, body, &json!({"object": object, "name": name}))?;
        Ok(out.as_bool().unwrap_or(false))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_modifier_move: int32_t ba_modifier_move(const char *obj_name, int32_t from_index, int32_t to_index);)
    pub(crate) fn modifier_move(
        eng: &BlenderEngine,
        object: &str,
        from: usize,
        to: usize,
    ) -> Result<(), CommandError> {
        let body = r#"_ob = bpy.data.objects[_a["object"]]
_ob.modifiers.move(int(_a["from"]), int(_a["to"]))
result = True"#;
        temp_run(
            eng,
            body,
            &json!({"object": object, "from": from, "to": to}),
        )?;
        Ok(())
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_modifier_apply:
    ///   int32_t ba_modifier_apply(const char *obj_name, const char *mod_name, int32_t all, char **out_json);)
    pub(crate) fn modifier_apply(
        eng: &BlenderEngine,
        object: &str,
        name: Option<&str>,
        all: bool,
    ) -> Result<Value, CommandError> {
        let body = r#"_ob = bpy.data.objects[_a["object"]]
_mods = _ob.modifiers
if _a["all"]:
    _target = len(_mods) - 1
else:
    _target = _mods.find(_a["name"])
_applied = [m for m in list(_mods)[:_target + 1] if m.show_viewport]
_later = list(_mods)[_target + 1:]
_saved = [(m, m.show_viewport) for m in _later]
for _m, _f in _saved:
    _m.show_viewport = False
try:
    bpy.context.view_layer.update()
    _dg = bpy.context.evaluated_depsgraph_get()
    _dg.update()
    _ev = _ob.evaluated_get(_dg)
    _nm = bpy.data.meshes.new_from_object(_ev, preserve_all_data_layers=True, depsgraph=_dg)
finally:
    for _m, _f in _saved:
        _m.show_viewport = _f
_old = _ob.data
_oldname = _old.name
_nm.name = _oldname + "_applied"
_ob.data = _nm
_nm.update()
_applied_names = [m.name for m in _applied]
for _m in _applied:
    _mods.remove(_m)
if _old.users == 0:
    bpy.data.meshes.remove(_old)
    _nm.name = _oldname
bpy.context.view_layer.update()
result = {"applied": _applied_names, "remaining": [m.name for m in _mods],
          "verts": len(_nm.vertices), "edges": len(_nm.edges), "polys": len(_nm.polygons)}"#;
        temp_run(
            eng,
            body,
            &json!({"object": object, "name": name, "all": all}),
        )
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_texture_create: int32_t ba_texture_create(const char *name, const char *type, char **out_name);)
    pub(crate) fn texture_create(
        eng: &BlenderEngine,
        name: &str,
        type_id: &str,
    ) -> Result<Option<String>, CommandError> {
        let body = r#"_t = bpy.data.textures.new(name=_a["name"], type=_a["type"])
result = None if _t is None else _t.name"#;
        let out = temp_run(eng, body, &json!({"name": name, "type": type_id}))?;
        Ok(out.as_str().map(str::to_string))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_texture_remove: int32_t ba_texture_remove(const char *name);)
    pub(crate) fn texture_remove(eng: &BlenderEngine, name: &str) -> Result<bool, CommandError> {
        let body = r#"_t = bpy.data.textures.get(_a["name"])
if _t is None:
    result = False
else:
    bpy.data.textures.remove(_t)
    result = True"#;
        let out = temp_run(eng, body, &json!({"name": name}))?;
        Ok(out.as_bool().unwrap_or(false))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_constraint_types: int32_t ba_constraint_types(char **out_json);)
    pub(crate) fn constraint_types(
        eng: &BlenderEngine,
    ) -> Result<&'static Vec<String>, CommandError> {
        static TYPES: OnceLock<Vec<String>> = OnceLock::new();
        if let Some(types) = TYPES.get() {
            return Ok(types);
        }
        let body = r#"result = [e.identifier for e in bpy.types.Constraint.bl_rna.properties["type"].enum_items]"#;
        let out = temp_run(eng, body, &json!({}))?;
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

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_constraint_list: int32_t ba_constraint_list(const char *obj_name, char **out_json);)
    pub(crate) fn constraint_names(
        eng: &BlenderEngine,
        object: &str,
    ) -> Result<Vec<String>, CommandError> {
        let body = r#"result = [c.name for c in bpy.data.objects[_a["object"]].constraints]"#;
        let out = temp_run(eng, body, &json!({"object": object}))?;
        Ok(out
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_constraint_add: int32_t ba_constraint_add(const char *obj_name, const char *type, char **out_name);)
    pub(crate) fn constraint_add(
        eng: &BlenderEngine,
        object: &str,
        type_id: &str,
    ) -> Result<Option<String>, CommandError> {
        let body = r#"_c = bpy.data.objects[_a["object"]].constraints.new(type=_a["type"])
result = None if _c is None else _c.name"#;
        let out = temp_run(eng, body, &json!({"object": object, "type": type_id}))?;
        Ok(out.as_str().map(str::to_string))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_constraint_remove: int32_t ba_constraint_remove(const char *obj_name, const char *con_name);)
    pub(crate) fn constraint_remove(
        eng: &BlenderEngine,
        object: &str,
        name: &str,
    ) -> Result<bool, CommandError> {
        let body = r#"_ob = bpy.data.objects[_a["object"]]
_c = _ob.constraints.get(_a["name"])
if _c is None:
    result = False
else:
    _ob.constraints.remove(_c)
    result = True"#;
        let out = temp_run(eng, body, &json!({"object": object, "name": name}))?;
        Ok(out.as_bool().unwrap_or(false))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_object_evaluated_transform:
    ///   int32_t ba_object_evaluated_transform(const char *obj_name, char **out_json);)
    pub(crate) fn evaluated_transform(
        eng: &BlenderEngine,
        object: &str,
    ) -> Result<Value, CommandError> {
        let body = r#"bpy.context.view_layer.update()
_dg = bpy.context.evaluated_depsgraph_get()
_dg.update()
_m = bpy.data.objects[_a["object"]].evaluated_get(_dg).matrix_world
_loc, _rot, _scl = _m.decompose()
result = {"location": list(_loc), "rotation_euler": list(_m.to_euler()), "matrix_world": [list(r) for r in _m]}"#;
        temp_run(eng, body, &json!({"object": object}))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_world_ensure: int32_t ba_world_ensure(char **out_json);)
    pub(crate) fn world_ensure(eng: &BlenderEngine) -> Result<Value, CommandError> {
        let body = r#"_s = bpy.context.scene
_w = _s.world
_created = False
if _w is None:
    _w = bpy.data.worlds.new("World")
    _s.world = _w
    _created = True
if getattr(_w, "node_tree", None) is None and hasattr(_w, "use_nodes"):
    _w.use_nodes = True
_nt = _w.node_tree
_bg = next((n for n in _nt.nodes if n.bl_idname == "ShaderNodeBackground"), None)
if _bg is None:
    _bg = _nt.nodes.new("ShaderNodeBackground")
    _bg.name = "Background"
    _bg.label = "Background"
    _bg.location = (-200.0, 300.0)
_out = next((n for n in _nt.nodes if n.bl_idname == "ShaderNodeOutputWorld"), None)
if _out is None:
    _out = _nt.nodes.new("ShaderNodeOutputWorld")
    _out.name = "World Output"
    _out.location = (0.0, 300.0)
for _l in list(_nt.links):
    if _l.to_socket == _out.inputs["Surface"]:
        _nt.links.remove(_l)
_nt.links.new(_bg.outputs["Background"], _out.inputs["Surface"])
result = {"world": _w.name, "created": _created, "background": _bg.name, "output": _out.name}"#;
        temp_run(eng, body, &json!({}))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_world_ensure_env: int32_t ba_world_ensure_env(const char *world_name, char **out_json);)
    pub(crate) fn world_ensure_env(
        eng: &BlenderEngine,
        world: &str,
    ) -> Result<Value, CommandError> {
        let body = r#"_w = bpy.data.worlds[_a["world"]]
_nt = _w.node_tree

def _ensure(_name, _idname, _loc, _reuse):
    _n = _nt.nodes.get(_name)
    if _n is not None and _n.bl_idname == _idname:
        return _n
    if _reuse:
        for _c in _nt.nodes:
            if _c.bl_idname == _idname:
                return _c
    _n = _nt.nodes.new(_idname)
    _n.name = _name
    _n.label = _name
    _n.location = _loc
    return _n

def _set(_to, _from):
    for _l in list(_nt.links):
        if _l.to_socket == _to:
            _nt.links.remove(_l)
    _nt.links.new(_from, _to)

_tc = _ensure("BA HDRI Coordinates", "ShaderNodeTexCoord", (-900.0, 300.0), False)
_mp = _ensure("BA HDRI Mapping", "ShaderNodeMapping", (-700.0, 300.0), False)
_ev = _ensure("BA HDRI Environment", "ShaderNodeTexEnvironment", (-450.0, 300.0), True)
_set(_mp.inputs["Vector"], _tc.outputs["Generated"])
_set(_ev.inputs["Vector"], _mp.outputs["Vector"])
_bg = next((n for n in _nt.nodes if n.bl_idname == "ShaderNodeBackground"), None)
if _bg is not None:
    _set(_bg.inputs["Color"], _ev.outputs["Color"])
result = {"environment": _ev.name, "mapping": _mp.name, "texcoord": _tc.name,
          "background": None if _bg is None else _bg.name}"#;
        temp_run(eng, body, &json!({"world": world}))
    }

    /// TEMP_PY_ADAPTER (read-only enumeration).
    ///
    /// SHIM_TODO(ba_world_env_state: int32_t ba_world_env_state(const char *world_name, char **out_json);)
    pub(crate) fn world_env_state(
        eng: &BlenderEngine,
        world: &str,
    ) -> Result<(Option<String>, Option<String>), CommandError> {
        let body = r#"_nt = bpy.data.worlds[_a["world"]].node_tree
_ev = next((n for n in _nt.nodes if n.bl_idname == "ShaderNodeTexEnvironment"), None)
_mp = None
if _ev is not None:
    for _l in _nt.links:
        if _l.to_socket == _ev.inputs["Vector"] and _l.from_node.bl_idname == "ShaderNodeMapping":
            _mp = _l.from_node
            break
result = {"environment": None if _ev is None else _ev.name,
          "mapping": None if _mp is None else _mp.name}"#;
        let out = temp_run(eng, body, &json!({"world": world}))?;
        Ok((
            out.get("environment")
                .and_then(Value::as_str)
                .map(str::to_string),
            out.get("mapping")
                .and_then(Value::as_str)
                .map(str::to_string),
        ))
    }

    /// TEMP_PY_ADAPTER.
    ///
    /// SHIM_TODO(ba_image_load: int32_t ba_image_load(const char *path, char **out_name);)
    pub(crate) fn image_load(eng: &BlenderEngine, path: &str) -> Result<String, CommandError> {
        let body = r#"_img = bpy.data.images.load(_a["path"], check_existing=True)
result = _img.name"#;
        let out = temp_run(eng, body, &json!({"path": path}))?;
        out.as_str()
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

use shim::{missing_param, number_f64, number_i64};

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
}

/// Validate and coerce one JSON value against the live RNA metadata.
fn coerce_prop(
    view: &shim::SceneView,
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
            if meta.fixed_type != "Object" {
                return Err(CommandError::new(
                    ErrorCode::ValidationError,
                    format!(
                        "{label}: only Object references are supported, got a {} reference",
                        meta.fixed_type
                    ),
                )
                .with_hint("Set object-valued RNA properties with an object name or null.")
                .with_details(json!({"property": key, "fixed_type": meta.fixed_type})));
            }
            let name = match value {
                Value::Null => None,
                Value::String(name) => Some(name.as_str()),
                Value::Object(map) => map
                    .get("object")
                    .or_else(|| map.get("name"))
                    .and_then(Value::as_str),
                _ => {
                    return Err(bad_type(
                        "an object name string, an {\"object\": name} map, or null",
                    ));
                }
            };
            let target = match name {
                None | Some("") => None,
                Some(name) => {
                    view.require(name)?;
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
    }
}

/// Validate `props` against `owner` and assign them; returns the number written.
pub(crate) fn apply_props(
    eng: &BlenderEngine,
    view: &shim::SceneView,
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
    let view = shim::scene_view(eng)?;
    let object = params
        .get("object")
        .and_then(Value::as_str)
        .ok_or_else(|| missing_param("object", "Name of the target object."))?;
    let obj = view.require(object)?;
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

    let requested_name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| humanize(type_id));
    let before = shim::modifier_names(eng, object)?;

    let created = shim::modifier_add(eng, object, type_id, &requested_name)?;
    let mod_name = match created {
        Some(name) => name,
        None => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "Could not add modifier type '{type_id}' to {} object '{object}'",
                    obj.ty.to_lowercase()
                ),
            )
            .with_hint("Modifiers only apply to geometry objects (mesh, curve, lattice, ...), not cameras/lights/empties.")
            .with_details(json!({"object": object, "object_type": obj.ty, "modifier_type": type_id})));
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

fn configure_added(
    eng: &BlenderEngine,
    view: &shim::SceneView,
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
        "modifier": mod_name,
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
        "modifier": name,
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
        "removed": name,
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
        "remaining": names("remaining"),
        "verts": count("verts"),
        "edges": count("edges"),
        "polys": count("polys"),
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("modifier.add", handle_add);
    reg.register("modifier.set", handle_set);
    reg.register("modifier.remove", handle_remove);
    reg.register("modifier.apply", handle_apply);
}
