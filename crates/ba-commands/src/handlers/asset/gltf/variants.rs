//! Variant assignments are material references, not copies of the material.
//! Read Blender's dynamic property groups when available. In installations
//! without those UI properties, store named references on the mesh instead.
use super::{Doc, R, Result, material};
use blender_sys::rna;
use serde_json::{Value, json};

const EXT: &str = "KHR_materials_variants";
const NAMES: &str = "gltf_variant_names";
/// The stock importer's scene-level variant list and mesh-level assignment groups.
const STOCK_VARIANTS: &str = "gltf2_KHR_materials_variants_variants";
const STOCK_ASSIGNMENTS: &str = "gltf2_material_variants";
fn assignment(slot: usize, variant: usize) -> String {
    format!("gltf_variant_{slot}_{variant}")
}

/// One primitive's validated variant mappings, ready to apply.
struct Mapping {
    slot: usize,
    material: R,
    /// Variant indices in the file's own `variants` order.
    variants: Vec<usize>,
}

pub(super) fn import(root: &Value, mesh: &Value, data: R, materials: &[R]) -> Result<()> {
    let Some(variants) = root["extensions"][EXT]["variants"].as_array() else {
        return Ok(());
    };
    let names = variants
        .iter()
        .map(|v| v["name"].as_str().ok_or("variant name missing"))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // Validate every mapping before appending anything to the scene: a bad material or variant
    // index must not leave entries behind that the importer's rollback does not know about.
    let mut planned: Vec<Mapping> = Vec::new();
    let mut defaults: Vec<(usize, R)> = Vec::new();
    for (slot, primitive) in mesh["primitives"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if let Some(default_mat) = primitive["material"]
            .as_u64()
            .and_then(|i| materials.get(i as usize))
            .copied()
        {
            defaults.push((slot, default_mat));
        }
        for mapping in primitive["extensions"][EXT]["mappings"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let material = mapping["material"]
                .as_u64()
                .and_then(|i| materials.get(i as usize))
                .copied()
                .ok_or("invalid variant material")?;
            let mut indices = Vec::new();
            for variant in mapping["variants"].as_array().into_iter().flatten() {
                indices.push(
                    variant
                        .as_u64()
                        .filter(|&i| i < names.len() as u64)
                        .ok_or("variant index out of range")? as usize,
                );
            }
            planned.push(Mapping {
                slot,
                material,
                variants: indices,
            });
        }
    }
    // Populate the real stock Blender 5.3 RNA PropertyGroups registered by blender-sys::rna_reg
    // so saved .blend files expose KHR_materials_variants directly in stock Blender. The scene
    // collection snapshot taken by the import transaction removes these again on a later
    // failure.
    let scene = R::context()?.ptr("scene")?;
    let scene_variants = scene.ptr(STOCK_VARIANTS)?;
    let mut scene_indices: Vec<usize> = Vec::with_capacity(names.len());
    for name in &names {
        let existing = scene_variants.items()?;
        if let Some(found) = existing
            .iter()
            .position(|item| item.string("name").ok().as_deref() == Some(*name))
        {
            scene_indices.push(found);
        } else {
            let idx = scene_variants.len()?;
            let entry = scene_variants.coll_add()?;
            entry.set_int("variant_idx", idx as i32)?;
            entry.set_str("name", name)?;
            scene_indices.push(idx);
        }
    }
    let mesh_data = data.ptr("gltf2_variant_mesh_data")?;
    let mesh_defaults = data.ptr("gltf2_variant_default_materials")?;
    for (slot, default_mat) in defaults {
        let def_entry = mesh_defaults.coll_add()?;
        def_entry.set_int("material_slot_index", slot as i32)?;
        def_entry.set_ptr("default_material", Some(default_mat))?;
    }
    for mapping in planned {
        let prim_entry = mesh_data.coll_add()?;
        prim_entry.set_int("material_slot_index", mapping.slot as i32)?;
        prim_entry.set_ptr("material", Some(mapping.material))?;
        let prim_variants = prim_entry.ptr("variants")?;
        for i in mapping.variants {
            let ptr_entry = prim_variants.coll_add()?;
            let inner = ptr_entry.ptr("variant")?;
            inner.set_int("variant_idx", scene_indices[i] as i32)?;
        }
    }
    Ok(())
}
fn group(id: R, key: &str) -> Option<R> {
    if let Ok(Some(r)) = id.opt(key) {
        return Some(r);
    }
    let v = rna::path_resolve(id.0, &format!("[\"{key}\"]"), true).ok()?;
    (v.tag == rna::HANDLE).then_some(R(v.num))
}
fn prop(id: R, key: &str) -> Option<rna::Value> {
    rna::idprop_get(id.0, key)
        .ok()
        .filter(|v| !matches!(v.tag, rna::UNSET | rna::NONE))
}

pub(super) fn export(doc: &mut Doc, data: R, slot: usize, prim: &mut Value) -> Result<()> {
    let names = variant_names()?;
    let mut entries = Vec::new();
    if let Some(records) = group(data, "gltf2_variant_mesh_data") {
        entries.extend(stock_entries(records, slot)?);
    }
    if entries.is_empty()
        && let Some(saved) = prop(data, STOCK_ASSIGNMENTS).filter(|v| v.tag == rna::STRING)
    {
        let records: Value = serde_json::from_str(&saved.text()).map_err(|e| e.to_string())?;
        let materials = materials_by_name()?;
        for record in records.as_array().into_iter().flatten() {
            if record["material_slot_index"].as_u64() != Some(slot as u64) {
                continue;
            }
            let Some(material_name) = record["material"].as_str() else {
                continue;
            };
            let Some(&material) = materials.get(material_name) else {
                continue;
            };
            for variant in record["variants"].as_array().into_iter().flatten() {
                let index = variant["variant_idx"].as_u64().unwrap_or(0) as usize;
                let name = names
                    .as_ref()
                    .and_then(|names| names.get(index).cloned())
                    .unwrap_or_else(|| material_name.to_owned());
                entries.push((material, name));
            }
        }
    }
    if entries.is_empty()
        && let Some(saved) = prop(data, NAMES).filter(|v| v.tag == rna::STRING)
    {
        let names: Vec<String> = serde_json::from_str(&saved.text()).map_err(|e| e.to_string())?;
        for (i, name) in names.into_iter().enumerate() {
            if let Some(v) = prop(data, &assignment(slot, i)).filter(|v| v.tag == rna::HANDLE) {
                entries.push((R(v.num), name));
            }
        }
    }
    let mut mappings: Vec<Value> = vec![];
    for (mat, name) in entries {
        doc.extension(EXT);
        let list = &mut doc.root["extensions"][EXT]["variants"];
        if list.is_null() {
            // Start from the file's own variant order so indices and names survive.
            *list = match &names {
                Some(names) => json!(
                    names
                        .iter()
                        .map(|name| json!({"name": name}))
                        .collect::<Vec<_>>()
                ),
                None => json!([]),
            };
        }
        let variants = list.as_array_mut().unwrap();
        let idx = variants
            .iter()
            .position(|v| v["name"] == name)
            .unwrap_or_else(|| {
                variants.push(json!({"name":name}));
                variants.len() - 1
            });
        let material = material::write(doc, mat)?;
        if let Some(item) = mappings.iter_mut().find(|m| m["material"] == material) {
            item["variants"].as_array_mut().unwrap().push(json!(idx));
        } else {
            mappings.push(json!({"material":material,"variants":[idx]}));
        }
    }
    if !mappings.is_empty() {
        prim["extensions"][EXT] = json!({"mappings":mappings});
    }
    Ok(())
}

/// The assignments a stock `gltf2_variant_mesh_data` group holds for `slot`.
fn stock_entries(records: R, slot: usize) -> Result<Vec<(R, String)>> {
    let scene = R::context()?.ptr("scene")?;
    let Some(variants) = group(scene, STOCK_VARIANTS) else {
        return Ok(vec![]);
    };
    let mut entries = Vec::new();
    for record in records.items()? {
        let record_slot = record
            .int("material_slot_index")
            .ok()
            .map(|n| n as usize)
            .or_else(|| prop(record, "material_slot_index").map(|v| v.num as usize))
            .unwrap_or(0);
        if record_slot != slot {
            continue;
        }
        let mat = record.opt("material").ok().flatten().or_else(|| {
            prop(record, "material")
                .filter(|v| v.tag == rna::HANDLE)
                .map(|v| R(v.num))
        });
        let Some(mat) = mat else {
            continue;
        };
        let Some(groups) = group(record, "variants") else {
            continue;
        };
        for item in groups.items()? {
            let Some(variant) = group(item, "variant") else {
                continue;
            };
            let index = variant
                .int("variant_idx")
                .ok()
                .map(|n| n as usize)
                .or_else(|| prop(variant, "variant_idx").map(|v| v.num as usize))
                .unwrap_or(0);
            let target = variants.at(index)?;
            let name = target
                .string("name")
                .ok()
                .or_else(|| prop(target, "name").map(|v| v.text().into_owned()));
            if let Some(name) = name {
                entries.push((mat, name));
            }
        }
    }
    Ok(entries)
}

/// The variant names, from the stock scene property in group or JSON form.
fn variant_names() -> Result<Option<Vec<String>>> {
    let scene = R::context()?.ptr("scene")?;
    if let Some(list) = group(scene, STOCK_VARIANTS) {
        let mut names = Vec::new();
        for item in list.items()? {
            let name = item
                .string("name")
                .ok()
                .or_else(|| prop(item, "name").map(|v| v.text().into_owned()));
            if let Some(name) = name {
                names.push(name);
            }
        }
        if !names.is_empty() {
            return Ok(Some(names));
        }
    }
    if let Some(saved) = prop(scene, STOCK_VARIANTS).filter(|v| v.tag == rna::STRING) {
        let list: Value = serde_json::from_str(&saved.text()).map_err(|e| e.to_string())?;
        let names = list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        if !names.is_empty() {
            return Ok(Some(names));
        }
    }
    Ok(None)
}

/// Every material in the file, by name, for stock records that store names.
fn materials_by_name() -> Result<std::collections::HashMap<String, R>> {
    let mut out = std::collections::HashMap::new();
    for material in R::data()?.ptr("materials")?.items()? {
        if let Ok(name) = material.string("name") {
            out.insert(name, material);
        }
    }
    Ok(out)
}
