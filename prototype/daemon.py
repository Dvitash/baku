import bpy
import gpu
import json
import math
import os
import socket
import sys
import time
import traceback
from pathlib import Path

def get_fcurves(obj):
    ad = obj.animation_data
    if not ad or not ad.action:
        return []
    act = ad.action
    if getattr(act, "is_action_layered", False):
        slot = ad.action_slot
        if not slot:
            return []
        res = []
        for layer in act.layers:
            for strip in layer.strips:
                for bag in getattr(strip, "channelbags", ()):
                    if bag.slot_handle == slot.handle:
                        res.extend(bag.fcurves)
        return res
    return list(getattr(act, "fcurves", ()))

def ensure_eevee(scene, width=1920, height=1080, pct=100, samples=16):
    scene.render.engine = "BLENDER_EEVEE"
    scene.render.resolution_x = width
    scene.render.resolution_y = height
    scene.render.resolution_percentage = pct
    scene.render.image_settings.file_format = "PNG"
    scene.render.image_settings.color_mode = "RGB"
    scene.render.image_settings.compression = 15
    scene.eevee.taa_render_samples = samples
    scene.eevee.use_shadows = True

def handle_cmd(req):
    cmd = req.get("cmd")
    p = req.get("params") or {}
    scene = bpy.context.scene

    if cmd == "ping":
        if p.get("init_gpu") and hasattr(gpu, "init"):
            gpu.init()
        try:
            backend = gpu.platform.backend_type_get()
            renderer = gpu.platform.renderer_get()
            vendor = gpu.platform.vendor_get()
        except SystemError:
            backend = "uninitialized"
            renderer = "uninitialized"
            vendor = "uninitialized"
        return {
            "pong": True,
            "blender_version": bpy.app.version_string,
            "gpu_backend": backend,
            "gpu_renderer": renderer,
            "gpu_vendor": vendor,
        }

    elif cmd == "scene.reset":
        bpy.ops.wm.read_factory_settings(use_empty=True)
        scene = bpy.context.scene
        ensure_eevee(
            scene,
            width=p.get("width", 1920),
            height=p.get("height", 1080),
            pct=p.get("pct", 100),
            samples=p.get("samples", 16),
        )
        # Ensure world exists
        if scene.world is None:
            w = bpy.data.worlds.new("World")
            scene.world = w
        w = scene.world
        w.use_nodes = True
        bg = w.node_tree.nodes.get("Background")
        if bg:
            bg.inputs[0].default_value = (0.04, 0.04, 0.05, 1.0)
            bg.inputs[1].default_value = 0.5
        return {"objects": len(bpy.data.objects)}

    elif cmd == "scene.info":
        objs = []
        for o in bpy.data.objects:
            cprops = {k: o[k] for k in o.keys() if k != "_RNA_UI" and isinstance(o[k], (int, float, str, bool))}
            objs.append({
                "name": o.name,
                "type": o.type,
                "location": [round(x, 4) for x in o.location],
                "rotation_euler": [round(x, 4) for x in o.rotation_euler],
                "scale": [round(x, 4) for x in o.scale],
                "parent": o.parent.name if o.parent else None,
                "modifiers": [m.name for m in o.modifiers],
                "materials": [m.name for m in o.data.materials] if hasattr(o.data, "materials") and o.data else [],
                "custom_props": cprops,
            })
        return {
            "frame_current": scene.frame_current,
            "frame_start": scene.frame_start,
            "frame_end": scene.frame_end,
            "engine": scene.render.engine,
            "resolution": [scene.render.resolution_x, scene.render.resolution_y, scene.render.resolution_percentage],
            "camera": scene.camera.name if scene.camera else None,
            "objects": objs,
        }

    elif cmd == "object.create":
        kind = p["type"]
        name = p["name"]
        loc = tuple(p.get("location", (0.0, 0.0, 0.0)))
        rot = tuple(p.get("rotation_euler", (0.0, 0.0, 0.0)))
        scale = tuple(p.get("scale", (1.0, 1.0, 1.0)))

        if kind == "ico_sphere":
            bpy.ops.mesh.primitive_ico_sphere_add(
                subdivisions=p.get("subdivisions", 3),
                radius=p.get("radius", 1.0),
                location=loc,
            )
            obj = bpy.context.active_object
        elif kind == "cube":
            bpy.ops.mesh.primitive_cube_add(size=p.get("size", 2.0), location=loc)
            obj = bpy.context.active_object
        elif kind == "plane":
            bpy.ops.mesh.primitive_plane_add(size=p.get("size", 10.0), location=loc)
            obj = bpy.context.active_object
        elif kind == "empty":
            obj = bpy.data.objects.new(name, None)
            scene.collection.objects.link(obj)
            obj.location = loc
        elif kind == "camera":
            cam_data = bpy.data.cameras.new(name)
            cam_data.lens = p.get("lens", 50.0)
            obj = bpy.data.objects.new(name, cam_data)
            scene.collection.objects.link(obj)
            obj.location = loc
            if p.get("active", True):
                scene.camera = obj
        elif kind == "light":
            ldata = bpy.data.lights.new(name, type=p.get("light_type", "AREA"))
            ldata.energy = p.get("energy", 300.0)
            if "color" in p:
                ldata.color = tuple(p["color"])
            if hasattr(ldata, "size") and "size" in p:
                ldata.size = p["size"]
            obj = bpy.data.objects.new(name, ldata)
            scene.collection.objects.link(obj)
            obj.location = loc
        else:
            raise ValueError(f"Unknown object type: {kind}")

        obj.name = name
        obj.rotation_euler = rot
        obj.scale = scale
        if p.get("smooth") and obj.type == "MESH":
            for poly in obj.data.polygons:
                poly.use_smooth = True
        return {"name": obj.name, "type": obj.type}

    elif cmd == "object.set":
        obj = bpy.data.objects[p["name"]]
        if "location" in p:
            obj.location = tuple(p["location"])
        if "rotation_euler" in p:
            obj.rotation_euler = tuple(p["rotation_euler"])
        if "scale" in p:
            obj.scale = tuple(p["scale"])
        if "parent" in p:
            obj.parent = bpy.data.objects[p["parent"]] if p["parent"] else None
        if "custom_props" in p:
            for k, spec in p["custom_props"].items():
                if isinstance(spec, dict):
                    obj[k] = spec.get("default", 0.0)
                    ui = obj.id_properties_ui(k)
                    ui.update(
                        min=spec.get("min", -10.0),
                        max=spec.get("max", 10.0),
                        description=spec.get("desc", ""),
                    )
                else:
                    obj[k] = spec
        if "look_at" in p:
            from mathutils import Vector
            target = Vector(p["look_at"])
            direction = target - obj.location
            obj.rotation_euler = direction.to_track_quat("-Z", "Y").to_euler()
        bpy.context.view_layer.update()
        return {"name": obj.name}

    elif cmd == "modifier.add":
        obj = bpy.data.objects[p["object"]]
        mod = obj.modifiers.new(name=p.get("name", p["type"]), type=p["type"])
        if p["type"] == "DISPLACE" and p.get("noise_texture"):
            tex = bpy.data.textures.new(p.get("name", "NoiseTex"), type="CLOUDS")
            tex.noise_scale = p.get("noise_scale", 0.5)
            mod.texture = tex
        for k, v in (p.get("props") or {}).items():
            setattr(mod, k, v)
        return {"object": obj.name, "modifier": mod.name, "type": mod.type}

    elif cmd == "material.create_procedural":
        name = p["name"]
        mat = bpy.data.materials.get(name) or bpy.data.materials.new(name)
        mat.use_nodes = True
        nt = mat.node_tree
        nt.nodes.clear()
        out = nt.nodes.new("ShaderNodeOutputMaterial")
        bsdf = nt.nodes.new("ShaderNodeBsdfPrincipled")
        bsdf.inputs["Base Color"].default_value = tuple(p.get("color", (0.75, 0.35, 0.25, 1.0)))
        bsdf.inputs["Roughness"].default_value = p.get("roughness", 0.55)
        if p.get("sss", 0.0) > 0:
            bsdf.inputs["Subsurface Weight"].default_value = p["sss"]
        tex_coord = nt.nodes.new("ShaderNodeTexCoord")
        noise = nt.nodes.new("ShaderNodeTexNoise")
        noise.inputs["Scale"].default_value = p.get("noise_scale", 12.0)
        noise.inputs["Detail"].default_value = 6.0
        vor = nt.nodes.new("ShaderNodeTexVoronoi")
        vor.inputs["Scale"].default_value = p.get("voronoi_scale", 25.0)
        mix = nt.nodes.new("ShaderNodeMix")
        mix.data_type = "FLOAT"
        mix.inputs["Factor"].default_value = 0.35
        bump = nt.nodes.new("ShaderNodeBump")
        bump.inputs["Strength"].default_value = p.get("bump", 0.2)
        nt.links.new(tex_coord.outputs["Object"], noise.inputs["Vector"])
        nt.links.new(tex_coord.outputs["Object"], vor.inputs["Vector"])
        nt.links.new(noise.outputs["Fac"], mix.inputs["A"])
        nt.links.new(vor.outputs["Distance"], mix.inputs["B"])
        nt.links.new(mix.outputs["Result"], bump.inputs["Height"])
        nt.links.new(bump.outputs["Normal"], bsdf.inputs["Normal"])
        nt.links.new(bsdf.outputs["BSDF"], out.inputs["Surface"])
        for oname in p.get("assign_to", []):
            o = bpy.data.objects[oname]
            if o.data.materials:
                o.data.materials[0] = mat
            else:
                o.data.materials.append(mat)
        return {"material": mat.name, "nodes": len(nt.nodes)}

    elif cmd == "animation.keyframe":
        obj = bpy.data.objects[p["object"]]
        data_path = p["data_path"]
        index = p.get("index", -1)
        keys = p["keys"]  # list of [frame, value] or [frame, value, interp]
        for k in keys:
            frame, val = k[0], k[1]
            if data_path.startswith('["'):
                prop_name = data_path[2:-2]
                obj[prop_name] = val
            else:
                if index >= 0:
                    getattr(obj, data_path)[index] = val
                else:
                    setattr(obj, data_path, val)
            obj.keyframe_insert(data_path=data_path, index=index, frame=frame)
        # Apply interpolation & optional stepped modifier
        stepped = p.get("stepped")
        for fc in get_fcurves(obj):
            if fc.data_path == data_path and (index == -1 or fc.array_index == index):
                for idx_k, k in enumerate(keys):
                    if len(k) > 2 and idx_k < len(fc.keyframe_points):
                        fc.keyframe_points[idx_k].interpolation = k[2]
                if stepped:
                    m = fc.modifiers.new(type="STEPPED")
                    m.frame_step = stepped
                    m.frame_offset = 1
        return {"object": obj.name, "data_path": data_path, "key_count": len(keys)}

    elif cmd == "driver.add":
        obj = bpy.data.objects[p["object"]]
        data_path = p["data_path"]
        index = p.get("index", -1)
        fc = obj.driver_add(data_path, index) if index >= 0 else obj.driver_add(data_path)
        drv = fc.driver
        drv.type = "SCRIPTED"
        drv.expression = p["expression"]
        for vspec in p.get("vars", []):
            v = drv.variables.new()
            v.name = vspec["name"]
            v.type = "SINGLE_PROP"
            t = v.targets[0]
            t.id = bpy.data.objects[vspec["target"]]
            t.data_path = vspec["data_path"]
        return {"is_simple_expression": bool(drv.is_simple_expression), "is_valid": bool(drv.is_valid)}

    elif cmd == "snapshot.save":
        path = p["path"]
        bpy.ops.wm.save_as_mainfile(filepath=path, copy=True)
        return {"path": path, "bytes": os.path.getsize(path)}

    elif cmd == "snapshot.restore":
        path = p["path"]
        bpy.ops.wm.open_mainfile(filepath=path)
        return {"path": path, "objects": len(bpy.data.objects)}

    elif cmd == "render.frame":
        frame = p.get("frame", scene.frame_current)
        out_path = p["out"]
        if "pct" in p:
            scene.render.resolution_percentage = p["pct"]
        if "samples" in p:
            scene.eevee.taa_render_samples = p["samples"]
        scene.frame_set(frame)
        scene.render.filepath = out_path
        t0 = time.perf_counter()
        bpy.ops.render.render(write_still=True)
        dt_ms = (time.perf_counter() - t0) * 1000.0
        size = os.path.getsize(out_path) if os.path.exists(out_path) else 0
        return {"frame": frame, "out": out_path, "render_ms": round(dt_ms, 2), "bytes": size}

    elif cmd == "rna.call":
        cat, op_name = p["operator"].split(".", 1)
        op = getattr(getattr(bpy.ops, cat), op_name)
        res = op(**(p.get("args") or {}))
        return {"result": list(res)}

    elif cmd == "shutdown":
        return {"bye": True}

    else:
        raise ValueError(f"Unknown cmd: {cmd}")

def main():
    argv = sys.argv
    sock_path = "/tmp/blender_agent_proto.sock"
    if "--" in argv:
        extra = argv[argv.index("--") + 1:]
        if "--socket" in extra:
            sock_path = extra[extra.index("--socket") + 1]

    if os.path.exists(sock_path):
        os.unlink(sock_path)

    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(4)
    print(f"READY {sock_path}", flush=True)

    running = True
    try:
        while running:
            conn, _ = srv.accept()
            with conn:
                rfile = conn.makefile("r", encoding="utf-8")
                wfile = conn.makefile("w", encoding="utf-8")
                for line in rfile:
                    line = line.strip()
                    if not line:
                        continue
                    t0 = time.perf_counter()
                    try:
                        req = json.loads(line)
                        res = handle_cmd(req)
                        dt_ms = (time.perf_counter() - t0) * 1000.0
                        resp = {"id": req.get("id"), "ok": True, "ms": round(dt_ms, 3), "result": res}
                        if req.get("cmd") == "shutdown":
                            running = False
                    except Exception as e:
                        dt_ms = (time.perf_counter() - t0) * 1000.0
                        resp = {
                            "id": req.get("id") if isinstance(locals().get("req"), dict) else None,
                            "ok": False,
                            "ms": round(dt_ms, 3),
                            "error": str(e),
                            "traceback": traceback.format_exc()[-1000:],
                        }
                    wfile.write(json.dumps(resp) + "\n")
                    wfile.flush()
                    if not running:
                        break
    finally:
        srv.close()
        if os.path.exists(sock_path):
            os.unlink(sock_path)

if __name__ == "__main__":
    main()
