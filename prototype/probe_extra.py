import bpy, gpu, json, os, time
from mathutils import Vector

out = {}

# Check undo in background mode
bpy.ops.wm.read_factory_settings(use_empty=True)
out["undo_poll_default"] = bpy.ops.ed.undo.poll()
try:
    bpy.ops.ed.undo_push(message="test")
    out["undo_push_ok"] = True
except Exception as e:
    out["undo_push_ok"] = False
    out["undo_push_err"] = str(e)

# Build quick scene & warm up EEVEE
s = bpy.context.scene
s.render.engine = "BLENDER_EEVEE"
s.render.resolution_x = 960
s.render.resolution_y = 540
s.render.resolution_percentage = 100
s.eevee.taa_render_samples = 8
w = bpy.data.worlds.new("W"); s.world = w; w.use_nodes = True
bpy.ops.mesh.primitive_ico_sphere_add(subdivisions=3, location=(0,0,0))
o = bpy.context.active_object
m = bpy.data.materials.new("M"); m.use_nodes = True
m.node_tree.nodes["Principled BSDF"].inputs["Base Color"].default_value = (0.8, 0.3, 0.2, 1.0)
o.data.materials.append(m)
ld = bpy.data.lights.new("L", "AREA"); ld.energy = 300; lo = bpy.data.objects.new("L", ld); s.collection.objects.link(lo); lo.location = (3,-3,4)
cd = bpy.data.cameras.new("C"); co = bpy.data.objects.new("C", cd); s.collection.objects.link(co); co.location = (0,-4,0)
co.rotation_euler = (Vector((0,0,0)) - co.location).to_track_quat("-Z", "Y").to_euler()
s.camera = co

snap = "/dev/shm/probe_snap.blend"
bpy.ops.wm.save_as_mainfile(filepath=snap, copy=True)

s.render.filepath = "/dev/shm/probe_1.png"
t0 = time.perf_counter()
bpy.ops.render.render(write_still=True)
out["render1_cold_ms"] = round((time.perf_counter() - t0)*1000, 2)

s.render.filepath = "/dev/shm/probe_2.png"
t0 = time.perf_counter()
bpy.ops.render.render(write_still=True)
out["render2_warm_ms"] = round((time.perf_counter() - t0)*1000, 2)

# Now restore snapshot via open_mainfile and render again!
t0 = time.perf_counter()
bpy.ops.wm.open_mainfile(filepath=snap)
out["restore_ms"] = round((time.perf_counter() - t0)*1000, 2)

s = bpy.context.scene
s.render.filepath = "/dev/shm/probe_3.png"
t0 = time.perf_counter()
bpy.ops.render.render(write_still=True)
out["render3_after_restore_ms"] = round((time.perf_counter() - t0)*1000, 2)

# Test node socket introspection speed (Shader + Geometry + Compositor)
t0 = time.perf_counter()
shader_nt = bpy.data.node_groups.new("_probe_sh", "ShaderNodeTree")
geo_nt = bpy.data.node_groups.new("_probe_geo", "GeometryNodeTree")
comp_nt = bpy.data.node_groups.new("_probe_comp", "CompositorNodeTree")
counts = {"shader": 0, "geo": 0, "comp": 0, "sockets": 0}
for name in dir(bpy.types):
    cls = getattr(bpy.types, name, None)
    rna = getattr(cls, "bl_rna", None)
    if not rna:
        continue
    if name.startswith("ShaderNode") and name not in ("ShaderNode", "ShaderNodeTree", "ShaderNodeCustomGroup"):
        try:
            n = shader_nt.nodes.new(name)
            counts["shader"] += 1
            counts["sockets"] += len(n.inputs) + len(n.outputs)
            shader_nt.nodes.remove(n)
        except Exception:
            pass
    elif name.startswith("GeometryNode") and name not in ("GeometryNode", "GeometryNodeTree", "GeometryNodeCustomGroup"):
        try:
            n = geo_nt.nodes.new(name)
            counts["geo"] += 1
            counts["sockets"] += len(n.inputs) + len(n.outputs)
            geo_nt.nodes.remove(n)
        except Exception:
            pass
    elif name.startswith("CompositorNode") and name not in ("CompositorNode", "CompositorNodeTree", "CompositorNodeCustomGroup"):
        try:
            n = comp_nt.nodes.new(name)
            counts["comp"] += 1
            counts["sockets"] += len(n.inputs) + len(n.outputs)
            comp_nt.nodes.remove(n)
        except Exception:
            pass
out["node_socket_introspect_ms"] = round((time.perf_counter() - t0)*1000, 2)
out["node_socket_counts"] = counts

# Verify pixels of warm_1080_f20.png
p20 = os.path.expanduser("~/work/blender-agent/bench_out/warm_1080_f20.png")
img = bpy.data.images.load(p20)
px = list(img.pixels[:8000])
out["warm_1080_f20_dims"] = list(img.size)
out["warm_1080_f20_max_val"] = round(max(px), 4)
out["warm_1080_f20_mean_val"] = round(sum(px)/len(px), 4)

for f in (snap, "/dev/shm/probe_1.png", "/dev/shm/probe_2.png", "/dev/shm/probe_3.png"):
    if os.path.exists(f):
        os.unlink(f)

print("PROBE_START")
print(json.dumps(out, indent=2))
print("PROBE_END")
