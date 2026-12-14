//! Stock Blender RNA that Baku's ports store in the .blend file, registered at startup.
//!
//! These are the PropertyGroups Blender's own startup scripts and bundled add-ons define and
//! that the ports of their operators read and write. Registering them here, natively, gives a
//! file Baku saves the same stored layout a stock Blender file has (so a stock Blender re-opens
//! it with the same data), instead of the private JSON or ID-property stand-ins the ports used
//! before.
//!
//! Transcribed with their exact names, types and flags from:
//! - scripts/startup/bl_operators/bone_selection_sets.py (SelectionEntry, SelectionSet,
//!   Object.selection_sets, Object.active_selection_set)
//! - scripts/addons_core/io_scene_gltf2/blender/com/gltf2_blender_ui.py (the
//!   KHR_materials_variants groups and the Scene/Mesh properties they hang from);
//!   blender/imp/blender_gltf.py and blender/imp/mesh.py fill them.

use std::ffi::{CStr, c_void};
use std::ptr;

use crate::cycles::ffi;

/// PropertyOverrideFlag (makesrna/RNA_types.hh): overridable by a local override of a linked
/// data-block, and (collections) insertion.
const PROPOVERRIDE_OVERRIDABLE_LIBRARY: u32 = 1 << 0;
const PROPOVERRIDE_LIBRARY_INSERTION: u32 = 1 << 10;

const OVERRIDABLE: u32 = PROPOVERRIDE_OVERRIDABLE_LIBRARY;
const OVERRIDABLE_INSERTION: u32 =
    PROPOVERRIDE_OVERRIDABLE_LIBRARY | PROPOVERRIDE_LIBRARY_INSERTION;

/// Register every stock group. Called from the startup hook next to the Cycles registration.
pub(crate) fn register() {
    selection_sets();
    gltf_material_variants();
}

fn find(identifier: &CStr) -> *mut c_void {
    unsafe { ffi::ba_rna_find_struct(identifier.as_ptr()) }
}

/// A PropertyGroup struct, based on RNA's PropertyGroup.
fn def_group(identifier: &CStr) -> *mut c_void {
    let base = find(c"PropertyGroup");
    unsafe { ffi::ba_rna_def_struct(identifier.as_ptr(), base, identifier.as_ptr(), c"".as_ptr()) }
}

fn def_string(srna: *mut c_void, id: &CStr, name: &CStr) -> *mut c_void {
    let prop = unsafe {
        ffi::ba_rna_def_string(
            srna,
            id.as_ptr(),
            ptr::null(),
            0,
            name.as_ptr(),
            c"".as_ptr(),
            0,
        )
    };
    unsafe { ffi::ba_rna_prop_finalize(srna, prop) };
    prop
}

fn def_int(srna: *mut c_void, id: &CStr, name: &CStr, default: i32) -> *mut c_void {
    let prop = unsafe {
        ffi::ba_rna_def_int(
            srna,
            id.as_ptr(),
            default,
            i32::MIN,
            i32::MAX,
            i32::MIN,
            i32::MAX,
            1,
            name.as_ptr(),
            c"".as_ptr(),
            0,
        )
    };
    unsafe { ffi::ba_rna_prop_finalize(srna, prop) };
    prop
}

fn def_bool(srna: *mut c_void, id: &CStr, name: &CStr, default: bool) -> *mut c_void {
    let prop = unsafe {
        ffi::ba_rna_def_bool(
            srna,
            id.as_ptr(),
            i32::from(default),
            name.as_ptr(),
            c"".as_ptr(),
            0,
        )
    };
    unsafe { ffi::ba_rna_prop_finalize(srna, prop) };
    prop
}

fn def_collection(
    srna: *mut c_void,
    id: &CStr,
    item: *mut c_void,
    name: &CStr,
    desc: &CStr,
) -> *mut c_void {
    let prop = unsafe {
        ffi::ba_rna_def_collection(srna, id.as_ptr(), item, name.as_ptr(), desc.as_ptr())
    };
    unsafe { ffi::ba_rna_prop_finalize(srna, prop) };
    prop
}

fn def_pointer(
    srna: *mut c_void,
    id: &CStr,
    item: *mut c_void,
    name: &CStr,
    desc: &CStr,
) -> *mut c_void {
    let prop =
        unsafe { ffi::ba_rna_def_pointer(srna, id.as_ptr(), item, name.as_ptr(), desc.as_ptr()) };
    unsafe { ffi::ba_rna_prop_finalize(srna, prop) };
    prop
}

fn set_override(prop: *mut c_void, flags: u32) {
    unsafe { ffi::ba_rna_prop_set_flags(prop, 0, 0, flags, 0) };
}

/// bone_selection_sets.py: saved selection sets are a real Object collection of real
/// PropertyGroups, so a stock Blender opens them as its own.
fn selection_sets() {
    let entry = def_group(c"SelectionEntry");
    def_string(entry, c"name", c"Bone Name");

    let set = def_group(c"SelectionSet");
    def_string(set, c"name", c"Set Name");
    let bone_ids = def_collection(set, c"bone_ids", entry, c"", c"");
    set_override(bone_ids, OVERRIDABLE_INSERTION);
    let is_selected = def_bool(
        set,
        c"is_selected",
        c"Include this selection set when copying to the clipboard. If none are specified, all sets will be copied.",
        false,
    );
    set_override(is_selected, OVERRIDABLE);

    let object = find(c"Object");
    let sets = def_collection(
        object,
        c"selection_sets",
        set,
        c"Selection Sets",
        c"List of groups of bones for easy selection",
    );
    set_override(sets, OVERRIDABLE_INSERTION);
    let active = def_int(object, c"active_selection_set", c"Active Selection Set", 0);
    set_override(active, OVERRIDABLE);
}

/// gltf2_blender_ui.py: the KHR_materials_variants groups, with the properties the glTF importer
/// fills (blender_gltf.py creates the Scene variants, mesh.py the per-primitive mappings).
fn gltf_material_variants() {
    let variant = def_group(c"gltf2_KHR_materials_variants_variant");
    def_int(variant, c"variant_idx", c"", 0);
    def_string(variant, c"name", c"Variant Name");

    let variant_pointer = def_group(c"gltf2_KHR_materials_variant_pointer");
    def_pointer(
        variant_pointer,
        c"variant",
        variant,
        c"Variant",
        c"Material variant this entry points at",
    );

    let default_material = def_group(c"gltf2_KHR_materials_variants_default_material");
    def_int(
        default_material,
        c"material_slot_index",
        c"Material Slot Index",
        0,
    );
    def_pointer(
        default_material,
        c"default_material",
        find(c"Material"),
        c"Default Material",
        c"Material used when no variant is active",
    );

    let primitive = def_group(c"gltf2_KHR_materials_variants_primitive");
    def_int(primitive, c"material_slot_index", c"Material Slot Index", 0);
    def_pointer(
        primitive,
        c"material",
        find(c"Material"),
        c"Material",
        c"Material a variant selects for this primitive",
    );
    def_collection(
        primitive,
        c"variants",
        variant_pointer,
        c"Variants",
        c"Variants that select a material for this primitive",
    );
    def_int(primitive, c"active_variant_idx", c"", 0);

    let scene = find(c"Scene");
    def_collection(
        scene,
        c"gltf2_KHR_materials_variants_variants",
        variant,
        c"Material Variants",
        c"glTF material variants of this scene",
    );
    def_int(scene, c"gltf2_active_variant", c"", 0);

    let mesh = find(c"Mesh");
    def_collection(
        mesh,
        c"gltf2_variant_mesh_data",
        primitive,
        c"Material Variant Primitives",
        c"Per-slot materials of the material variants",
    );
    def_collection(
        mesh,
        c"gltf2_variant_default_materials",
        default_material,
        c"Material Variant Default Materials",
        c"Materials used when no variant is active",
    );
    def_string(mesh, c"gltf2_variant_pointer", c"Variant Pointer");
}
