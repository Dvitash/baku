//! `bpy`'s data model over the shim's encoded handles, without a Python object.
//!
//! A handle is `handle * 65536 + type id` ([blender_sys::rna]); the type id selects a struct
//! whose property and function tables map names to the indices the shim calls take. Those tables
//! come from `ba_rna_type_json`, are parsed once per type and cached, so an accessor costs one
//! shim call rather than a JSON parse. Strings, arrays and collection items the shim returns
//! live until its next call: every accessor copies what it hands out.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use blender_sys::rna::{self, Value};
use glam::Mat4;

use super::Result;

/// RNA's `RawPropertyType` for the typed buffers `ints` and `floats` read through.
const RAW_INT: i32 = 0;
const RAW_FLOAT: i32 = 5;

/// An encoded RNA handle: a 64-bit handle and its accessor type in one `f64`.
#[derive(Clone, Copy, Debug)]
pub struct R(pub f64);

/// `ba_rna_type_json`'s shape: `{"name", "props": [[name, ...], ...], "funcs": [[name, ...], ...]}`.
#[derive(serde::Deserialize)]
struct RawType {
    #[serde(default)]
    name: String,
    #[serde(default)]
    props: Vec<Vec<serde_json::Value>>,
    #[serde(default)]
    funcs: Vec<Vec<serde_json::Value>>,
}

/// One RNA struct's accessor tables, by name.
struct Type {
    name: String,
    props: HashMap<String, u32>,
    funcs: HashMap<String, u32>,
}

thread_local! {
    /// Parsed type metadata by type id; ids are stable for the process, so this never expires.
    static TYPES: RefCell<HashMap<u32, Rc<Type>>> = RefCell::new(HashMap::new());
}

impl Type {
    fn parse(json: &str) -> Result<Self> {
        let raw: RawType =
            serde_json::from_str(json).map_err(|e| format!("malformed RNA type metadata: {e}"))?;
        let name = if raw.name.is_empty() {
            "collection".to_owned()
        } else {
            raw.name
        };
        fn indices(table: Vec<Vec<serde_json::Value>>) -> Result<HashMap<String, u32>> {
            table
                .into_iter()
                .enumerate()
                .map(|(index, row)| {
                    let key = row
                        .first()
                        .and_then(|v| v.as_str())
                        .ok_or("malformed RNA member name")?;
                    Ok((key.to_owned(), index as u32))
                })
                .collect()
        }
        Ok(Self {
            name,
            props: indices(raw.props)?,
            funcs: indices(raw.funcs)?,
        })
    }
}

impl R {
    /// `bpy.context`.
    pub fn context() -> Result<Self> {
        rna::root(1).map(Self).map_err(shim)
    }

    /// `bpy.data`.
    pub fn data() -> Result<Self> {
        rna::root(0).map(Self).map_err(shim)
    }

    /// The struct or collection a pointer property names; a null pointer is an error here.
    pub fn ptr(self, key: &str) -> Result<Self> {
        let value = self.read(key)?;
        match value.tag {
            rna::HANDLE => Ok(Self(value.num)),
            tag => Err(type_error(key, "a pointer", tag)),
        }
    }

    /// The struct or collection a pointer property names; `None` for a null pointer.
    pub fn opt(self, key: &str) -> Result<Option<Self>> {
        let value = self.read(key)?;
        match value.tag {
            rna::HANDLE => Ok(Some(Self(value.num))),
            rna::NONE => Ok(None),
            tag => Err(type_error(key, "a pointer or null", tag)),
        }
    }

    /// A string property, or an enum's identifier (a flag enum's comma-separated identifiers).
    pub fn string(self, key: &str) -> Result<String> {
        let value = self.read(key)?;
        match value.tag {
            rna::STRING | rna::FLAGS => Ok(value.text().into_owned()),
            tag => Err(type_error(key, "a string", tag)),
        }
    }

    /// A float property, or an integer's value as a float.
    pub fn num(self, key: &str) -> Result<f32> {
        let value = self.read(key)?;
        match value.tag {
            rna::NUMBER => Ok(value.num as f32),
            tag => Err(type_error(key, "a number", tag)),
        }
    }

    /// An integer property.
    pub fn int(self, key: &str) -> Result<i32> {
        let value = self.read(key)?;
        match value.tag {
            rna::NUMBER => Ok(value.num as i32),
            tag => Err(type_error(key, "a number", tag)),
        }
    }

    /// A boolean property.
    pub fn boolean(self, key: &str) -> Result<bool> {
        let value = self.read(key)?;
        match value.tag {
            rna::BOOL => Ok(value.num != 0.0),
            tag => Err(type_error(key, "a boolean", tag)),
        }
    }

    /// A fixed-size numeric array property, as floats.
    pub fn array(self, key: &str) -> Result<Vec<f32>> {
        let value = self.read(key)?;
        match value.tag {
            rna::ARRAY | rna::BOOL_ARRAY => Ok(value
                .numbers()
                .iter()
                .map(|&number| number as f32)
                .collect()),
            tag => Err(type_error(key, "an array", tag)),
        }
    }

    /// A 4x4 matrix property, column-major as Blender and glTF both store it.
    pub fn matrix(self, key: &str) -> Result<Mat4> {
        let values = self.array(key)?;
        let cols: [f32; 16] = values.try_into().map_err(|values: Vec<f32>| {
            format!("{key}: expected a 4x4 matrix, got {} numbers", values.len())
        })?;
        Ok(Mat4::from_cols_array(&cols))
    }

    /// Every item of a collection, as handles.
    pub fn items(self) -> Result<Vec<Self>> {
        let handles = rna::coll_items(self.0, |items| items.to_vec()).map_err(shim)?;
        Ok(handles.into_iter().map(Self).collect())
    }

    /// The number of items in a collection.
    pub fn len(self) -> Result<usize> {
        let len = rna::coll_len(self.0).map_err(shim)?;
        usize::try_from(len).map_err(|_| format!("collection length {len} is negative"))
    }

    /// The collection's item at `index`.
    pub fn at(self, index: usize) -> Result<Self> {
        let index = i32::try_from(index).map_err(|_| format!("index {index} is too large"))?;
        match rna::coll_get(self.0, index, None).map_err(shim)? {
            Some(handle) => Ok(Self(handle)),
            None => Err(format!("the collection has no item at index {index}")),
        }
    }

    /// The collection's item called `name`, when it has one.
    pub fn named(self, name: &str) -> Result<Option<Self>> {
        Ok(rna::coll_get(self.0, 0, Some(name))
            .map_err(shim)?
            .map(Self))
    }

    /// A float attribute of every item of a collection in one `foreach_get`, `width` numbers per
    /// item (vertex coordinates, UVs, loop normals, ...).
    pub fn floats(self, attr: &str, width: usize) -> Result<Vec<f32>> {
        let count = self.bulk_len(attr, width)?;
        let mut values = vec![0.0; count];
        if count > 0 {
            let bytes = std::mem::size_of::<f32>() * count;
            // SAFETY: the shim writes exactly `count` floats into the buffer, which nothing else
            // aliases for the call.
            let buffer =
                unsafe { std::slice::from_raw_parts_mut(values.as_mut_ptr().cast::<u8>(), bytes) };
            rna::foreach(self.0, attr, false, buffer, RAW_FLOAT, count as u32)
                .map_err(|e| format!("foreach_get('{attr}'): {}", e.message))?;
        }
        Ok(values)
    }

    /// An integer attribute of every item of a collection in one `foreach_get`, `width` numbers
    /// per item (loop vertex indices, triangle corners, ...).
    pub fn ints(self, attr: &str, width: usize) -> Result<Vec<i32>> {
        let count = self.bulk_len(attr, width)?;
        let mut values = vec![0; count];
        if count > 0 {
            let bytes = std::mem::size_of::<i32>() * count;
            // SAFETY: as in `floats`.
            let buffer =
                unsafe { std::slice::from_raw_parts_mut(values.as_mut_ptr().cast::<u8>(), bytes) };
            rna::foreach(self.0, attr, false, buffer, RAW_INT, count as u32)
                .map_err(|e| format!("foreach_get('{attr}'): {}", e.message))?;
        }
        Ok(values)
    }

    /// An image's pixels as RGBA floats (`Image.pixels`), read in one `foreach_get`.
    pub fn pixels(self) -> Result<Vec<f32>> {
        let (ty, prop) = self.prop("pixels")?;
        let len = rna::prop_len(self.0, prop).map_err(shim)?;
        let mut pixels = vec![0.0; len as usize];
        if len > 0 {
            let bytes = std::mem::size_of::<f32>() * len as usize;
            // SAFETY: the shim writes exactly `len` floats into the buffer, which nothing else
            // aliases for the call.
            let buffer =
                unsafe { std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), bytes) };
            rna::prop_foreach(self.0, prop, false, buffer, RAW_FLOAT, len)
                .map_err(|e| format!("{}.pixels: {}", ty.name, e.message))?;
        }
        Ok(pixels)
    }

    /// A node socket's links (`socket.links`); an input's come in multi-input order, as bpy's.
    pub fn links(self) -> Result<Vec<Self>> {
        let value = rna::socket_links(self.0).map_err(shim)?;
        let items = match value.tag {
            rna::TUPLE => rna::tuple_data(),
            rna::NONE => return Ok(Vec::new()),
            rna::HANDLE => return Ok(vec![Self(value.num)]),
            tag => return Err(type_error("links", "node links", tag)),
        };
        items
            .into_iter()
            .map(|item| match item.tag {
                rna::HANDLE => Ok(Self(item.num)),
                tag => Err(type_error("links", "node links", tag)),
            })
            .collect()
    }

    fn run(self, name: &str, args: &[Value]) -> Result<Value> {
        let ty = self.ty()?;
        let index = *ty
            .funcs
            .get(name)
            .ok_or_else(|| format!("{} has no function '{name}'", ty.name))?;
        rna::call(self.0, index, args).map_err(|e| format!("{}.{name}(): {}", ty.name, e.message))
    }

    pub fn call(self, name: &str, args: &[Self]) -> Result<Self> {
        let args: Vec<_> = args
            .iter()
            .map(|a| Value::number(rna::HANDLE, a.0))
            .collect();
        let value = self.run(name, &args)?;
        Self::pointer(name, value)
    }

    fn pointer(name: &str, value: Value) -> Result<Self> {
        match value.tag {
            rna::HANDLE => Ok(Self(value.num)),
            tag => Err(type_error(name, "a pointer result", tag)),
        }
    }

    pub fn evaluated_mesh(self, graph: Self) -> Result<Self> {
        let mesh = self.run(
            "to_mesh",
            &[
                Value::number(rna::BOOL, 1.),
                Value::number(rna::HANDLE, graph.0),
            ],
        )?;
        Self::pointer("to_mesh", mesh)
    }

    pub fn frame_set(self, frame: i32, subframe: f32) -> Result<()> {
        self.run(
            "frame_set",
            &[
                Value::number(rna::NUMBER, frame.into()),
                Value::number(rna::NUMBER, subframe.into()),
            ],
        )?;
        Ok(())
    }

    pub fn split_normals(self) -> Result<Vec<f32>> {
        let value = self.run("normals_split_get", &[])?;
        if value.tag != rna::ARRAY {
            return Err(type_error("normals_split_get", "an array", value.tag));
        }
        Ok(value.numbers().iter().map(|&x| x as f32).collect())
    }

    pub fn invoke(self, name: &str) -> Result<()> {
        self.run(name, &[])?;
        Ok(())
    }

    pub fn call_bool(self, name: &str) -> Result<bool> {
        let value = self.run(name, &[])?;
        match value.tag {
            rna::BOOL => Ok(value.num != 0.),
            tag => Err(type_error(name, "a boolean result", tag)),
        }
    }

    /// Write a boolean property.
    pub fn set_bool(self, key: &str, value: bool) -> Result<()> {
        let (ty, prop) = self.prop(key)?;
        rna::set(
            self.0,
            prop,
            -1,
            &Value::number(rna::BOOL, if value { 1.0 } else { 0.0 }),
        )
        .map_err(|e| format!("{}.{key}: {}", ty.name, e.message))
    }

    /// Point a pointer property at a struct, or with `None` clear it.
    pub fn set_ptr(self, key: &str, value: Option<Self>) -> Result<()> {
        let (ty, prop) = self.prop(key)?;
        let value = match value {
            Some(struct_) => Value::number(rna::HANDLE, struct_.0),
            None => Value::default(),
        };
        rna::set(self.0, prop, -1, &value).map_err(|e| format!("{}.{key}: {}", ty.name, e.message))
    }

    /// The parsed metadata of this handle's type.
    fn ty(self) -> Result<Rc<Type>> {
        let id = (self.0 as u64 % 65536) as u32;
        if let Some(ty) = TYPES.with(|types| types.borrow().get(&id).cloned()) {
            return Ok(ty);
        }
        let json = rna::type_json(id).map_err(|e| format!("RNA type {id}: {}", e.message))?;
        let ty = Rc::new(Type::parse(&json).map_err(|e| format!("RNA type {id}: {e}"))?);
        TYPES.with(|types| types.borrow_mut().insert(id, Rc::clone(&ty)));
        Ok(ty)
    }

    /// The type's property index of `key`, with the type for error messages.
    fn prop(self, key: &str) -> Result<(Rc<Type>, u32)> {
        let ty = self.ty()?;
        let prop = ty
            .props
            .get(key)
            .copied()
            .ok_or_else(|| format!("{} has no property '{key}'", ty.name))?;
        Ok((ty, prop))
    }

    /// Read a property's value; the shim's next call may overwrite what it points into.
    fn read(self, key: &str) -> Result<Value> {
        let (ty, prop) = self.prop(key)?;
        rna::get(self.0, prop).map_err(|e| format!("{}.{key}: {}", ty.name, e.message))
    }

    /// The number of typed values `width` per item covers, checked against the shim's `u32`
    /// count.
    fn bulk_len(self, attr: &str, width: usize) -> Result<usize> {
        let len = self.len()?;
        let count = len
            .checked_mul(width)
            .ok_or_else(|| format!("{attr}: {len} items of {width} values each is too many"))?;
        u32::try_from(count)
            .map_err(|_| format!("{attr}: {count} values do not fit the shim's count"))?;
        Ok(count)
    }
}

/// The shim's message alone, as every failure here reads as part of a larger export error.
fn shim(error: blender_sys::ShimError) -> String {
    error.message
}

/// The error for a property whose value is not the kind an accessor needs.
fn type_error(key: &str, want: &str, tag: i32) -> String {
    format!("{key}: expected {want}, got {}", kind(tag))
}

fn kind(tag: i32) -> &'static str {
    match tag {
        rna::UNSET => "nothing",
        rna::NONE => "null",
        rna::BOOL => "a boolean",
        rna::NUMBER => "a number",
        rna::STRING => "a string",
        rna::FLAGS => "a flag set",
        rna::HANDLE => "a pointer",
        rna::ARRAY => "an array",
        rna::BOOL_ARRAY => "a boolean array",
        rna::TUPLE => "a tuple",
        _ => "an unknown value",
    }
}
