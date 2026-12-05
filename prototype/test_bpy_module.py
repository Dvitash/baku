import time, os, json
t0 = time.perf_counter()
import bpy
import gpu
t_import = (time.perf_counter() - t0) * 1000.0

bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene
scene.render.engine = "BLENDER_EEVEE"
scene.render.resolution_x = 960
scene.render.resolution_y = 540
scene.render.resolution_percentage = 100
scene.eevee.taa_render_samples = 8

# World
w = bpy.data.worlds.new("World")
scene.world = w
w.use_nodes = True
w.node_tree.nodes["Background"].inputs[0].default_value = (0.05, 0.05, 0.08, 1.0)

# Mesh + Material
bpy.ops.mesh.primitive_ico_sphere_add(subdivisions=3, radius=1.0, location=(0, 0, 0))
obj = bpy.context.active_object
mat = bpy.data.materials.new("TestMat")
mat.use_nodes = True
mat.node_tree.nodes["Principled BSDF"].inputs["Base Color"].default_value = (0.85, 0.25, 0.2, 1.0)
obj.data.materials.append(mat)

# Light
ldata = bpy.data.lights.new("Sun", type="AREA")
ldata.energy = 300.0
lobj = bpy.data.objects.new("Sun", ldata)
scene.collection.objects.link(lobj)
lobj.location = (3, -3, 4)

# Camera
cdata = bpy.data.cameras.new("Cam")
cobj = bpy.data.objects.new("Cam", cdata)
scene.collection.objects.link(cobj)
cobj.location = (0, -4.5, 1.2)
from mathutils import Vector
cobj.rotation_euler = (Vector((0, 0, 0)) - cobj.location).to_track_quat("-Z", "Y").to_euler()
scene.camera = cobj

out1 = os.path.expanduser("~/work/blender-agent/bench_out/bpy_mod_eevee_1.png")
out2 = os.path.expanduser("~/work/blender-agent/bench_out/bpy_mod_eevee_2.png")
os.makedirs(os.path.dirname(out1), exist_ok=True)

scene.render.filepath = out1
tr0 = time.perf_counter()
bpy.ops.render.render(write_still=True)
t_render1 = (time.perf_counter() - tr0) * 1000.0

obj.location.x = 0.5
scene.render.filepath = out2
tr1 = time.perf_counter()
bpy.ops.render.render(write_still=True)
t_render2 = (time.perf_counter() - tr1) * 1000.0

# Verify rendered image pixels aren't all black!
img = bpy.data.images.load(out1)
px = list(img.pixels[:4000])  # sample pixels
non_zero = sum(1 for v in px if v > 0.01)

res = {
    "bpy_version": bpy.app.version_string,
    "import_ms": round(t_import, 2),
    "gpu_backend": gpu.platform.backend_type_get(),
    "gpu_renderer": gpu.platform.renderer_get(),
    "render1_cold_ms": round(t_render1, 2),
    "render2_warm_ms": round(t_render2, 2),
    "out1_bytes": os.path.getsize(out1),
    "out2_bytes": os.path.getsize(out2),
    "sample_nonzero_channels": non_zero,
}
print("BPY_MOD_RESULT_START")
print(json.dumps(res, indent=2))
print("BPY_MOD_RESULT_END")
