import bpy, json, time, gzip, os, sys
from pathlib import Path

t0 = time.perf_counter()

out_dir = Path(os.path.expanduser("~/work/blender-agent"))
out_dir.mkdir(parents=True, exist_ok=True)

# 1. Introspect all RNA structs
structs = {}
prop_count = 0
func_count = 0
enum_items_total = 0

seen_structs = {}
for name in dir(bpy.types):
    cls = getattr(bpy.types, name, None)
    rna = getattr(cls, "bl_rna", None)
    if rna is not None and rna.identifier not in seen_structs:
        seen_structs[rna.identifier] = rna

for s in seen_structs.values():
    sid = s.identifier
    base = s.base.identifier if s.base else None
    # direct props (not inherited from base)
    base_props = set(s.base.properties.keys()) if s.base else set()
    props = {}
    for p in s.properties:
        if p.identifier == "rna_type" or p.identifier in base_props:
            continue
        pinfo = {
            "type": p.type,
            "subtype": p.subtype,
            "readonly": p.is_readonly,
            "animatable": p.is_animatable,
            "desc": p.description,
        }
        if p.type in ("INT", "FLOAT"):
            if getattr(p, "is_array", False):
                pinfo["array_length"] = p.array_length
            pinfo["min"] = p.soft_min
            pinfo["max"] = p.soft_max
        elif p.type == "ENUM":
            items = [it.identifier for it in p.enum_items]
            pinfo["enum"] = items
            enum_items_total += len(items)
        elif p.type in ("POINTER", "COLLECTION"):
            if p.fixed_type:
                pinfo["fixed_type"] = p.fixed_type.identifier
        props[p.identifier] = pinfo
        prop_count += 1

    base_funcs = set(s.base.functions.keys()) if s.base else set()
    funcs = {}
    for f in s.functions:
        if f.identifier in base_funcs:
            continue
        params = []
        for fp in f.parameters:
            params.append({
                "name": fp.identifier,
                "type": fp.type,
                "required": fp.is_required,
                "output": fp.is_output,
            })
        funcs[f.identifier] = {"desc": f.description, "params": params}
        func_count += 1

    structs[sid] = {
        "name": s.name,
        "base": base,
        "desc": s.description,
        "properties": props,
        "functions": funcs,
    }

# 2. Introspect all bpy.ops operators
operators = {}
op_param_count = 0
op_categories = {}
for cat_name in dir(bpy.ops):
    if cat_name.startswith("_"):
        continue
    cat = getattr(bpy.ops, cat_name)
    cat_ops = 0
    for op_name in dir(cat):
        if op_name.startswith("_"):
            continue
        op = getattr(cat, op_name)
        try:
            rna = op.get_rna_type()
        except Exception:
            continue
        op_id = f"{cat_name}.{op_name}"
        params = {}
        for p in rna.properties:
            if p.identifier == "rna_type":
                continue
            pi = {
                "type": p.type,
                "subtype": p.subtype,
                "desc": p.description,
            }
            if p.type == "ENUM":
                pi["enum"] = [it.identifier for it in p.enum_items]
            elif p.type in ("INT", "FLOAT") and getattr(p, "is_array", False):
                pi["array_length"] = p.array_length
            params[p.identifier] = pi
            op_param_count += 1
        operators[op_id] = {
            "name": rna.name,
            "desc": rna.description,
            "params": params,
        }
        cat_ops += 1
    op_categories[cat_name] = cat_ops

# Categorize node types, modifiers, constraints, ID types
shader_nodes = [k for k, v in structs.items() if k.startswith("ShaderNode")]
geo_nodes = [k for k, v in structs.items() if k.startswith("GeometryNode")]
comp_nodes = [k for k, v in structs.items() if k.startswith("CompositorNode")]
func_nodes = [k for k, v in structs.items() if k.startswith("FunctionNode")]
modifiers = [k for k, v in structs.items() if k.endswith("Modifier") and k != "Modifier"]
constraints = [k for k, v in structs.items() if k.endswith("Constraint") and k != "Constraint"]

# Also check how many ops are UI/window/context-dependent (poll() fails in background!)
poll_ok = 0
poll_fail = 0
poll_err = 0
for op_id in operators:
    cat_name, op_name = op_id.split(".", 1)
    op = getattr(getattr(bpy.ops, cat_name), op_name)
    try:
        if op.poll():
            poll_ok += 1
        else:
            poll_fail += 1
    except Exception:
        poll_err += 1

t1 = time.perf_counter()

full_schema = {
    "blender_version": bpy.app.version_string,
    "structs": structs,
    "operators": operators,
}

full_path = out_dir / "rna_schema_full.json"
full_json = json.dumps(full_schema)
full_path.write_text(full_json)

gz_path = out_dir / "rna_schema_full.json.gz"
with gzip.open(gz_path, "wb") as f:
    f.write(full_json.encode("utf-8"))

# Compact index (names + 1-line desc, no param details — for agent search/discovery)
compact_index = {
    "operators": {k: v["desc"][:120] for k, v in operators.items()},
    "shader_nodes": shader_nodes,
    "geometry_nodes": geo_nodes,
    "compositor_nodes": comp_nodes,
    "function_nodes": func_nodes,
    "modifiers": modifiers,
    "constraints": constraints,
}
compact_json = json.dumps(compact_index)
(out_dir / "rna_index_compact.json").write_text(compact_json)

# Sample one rich struct & one operator to show schema quality
sample = {
    "operator_sample": operators.get("mesh.primitive_ico_sphere_add"),
    "modifier_sample": structs.get("SolidifyModifier"),
    "node_sample": structs.get("ShaderNodeBsdfPrincipled"),
}

summary = {
    "blender_version": bpy.app.version_string,
    "introspect_seconds": round(t1 - t0, 3),
    "struct_count": len(structs),
    "direct_property_count": prop_count,
    "direct_function_count": func_count,
    "enum_items_total": enum_items_total,
    "operator_count": len(operators),
    "operator_categories_count": len(op_categories),
    "top_operator_categories": sorted(op_categories.items(), key=lambda x: -x[1])[:15],
    "operator_param_count": op_param_count,
    "operators_poll_ok_in_headless_default": poll_ok,
    "operators_poll_false_in_headless_default": poll_fail,
    "operators_poll_error": poll_err,
    "shader_nodes_count": len(shader_nodes),
    "geometry_nodes_count": len(geo_nodes),
    "compositor_nodes_count": len(comp_nodes),
    "function_nodes_count": len(func_nodes),
    "modifiers_count": len(modifiers),
    "constraints_count": len(constraints),
    "full_json_bytes": len(full_json),
    "full_json_mb": round(len(full_json) / (1024*1024), 2),
    "full_json_gz_kb": round(gz_path.stat().st_size / 1024, 1),
    "compact_index_kb": round(len(compact_json) / 1024, 1),
    "sample": sample,
}
(out_dir / "rna_summary.json").write_text(json.dumps(summary, indent=2))
print("RNA_SUMMARY_START")
print(json.dumps(summary, indent=2))
print("RNA_SUMMARY_END")
