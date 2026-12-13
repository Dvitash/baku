"""A self-contained dependency graph fixture; the stock Blender executable creates it."""
import bpy
import os

D, C = bpy.data, bpy.context
bpy.ops.wm.read_factory_settings(use_empty=True)


def cube(name):
    bpy.ops.mesh.primitive_cube_add()
    ob = C.object
    ob.name = name
    return ob


def collection(name):
    col = D.collections.new(name)
    C.scene.collection.children.link(col)
    return col


linked = cube("Linked")
library = os.path.join(os.path.dirname(__file__), "library.blend")
D.libraries.write(library, {linked})
D.objects.remove(linked, do_unlink=True)
with D.libraries.load(library, link=True) as (_, dest):
    dest.objects = ["Linked"]
members = collection("Members")
members.objects.link(dest.objects[0])
instance = D.objects.new("Instance", None)
C.scene.collection.objects.link(instance)
instance.instance_type = 'COLLECTION'
instance.instance_collection = members

target = cube("Target")
C.scene.collection.objects.unlink(target)
members.objects.link(target)
target["drive"] = 0.0
target.scale = (.5, .5, .5)
cut = cube("Cut").modifiers.new("Difference", 'BOOLEAN')
cut.object = target
cut.operation = 'DIFFERENCE'
wrap = cube("Wrap").modifiers.new("Surface", 'SHRINKWRAP')
wrap.target = target

bpy.ops.curve.primitive_bezier_curve_add()
curve = C.object
curve.name = "Path"
cube("Bent").modifiers.new("Bend", 'CURVE').object = curve

bpy.ops.object.armature_add()
rig = C.object
rig.name = "Rig"
skin = cube("Skin")
skin.vertex_groups.new(name="Bone").add(list(range(8)), 1.0, 'REPLACE')
skin.modifiers.new("Deform", 'ARMATURE').object = rig


def driven(fc):
    var = fc.driver.variables.new()
    var.type = 'SINGLE_PROP'
    var.targets[0].id = target
    var.targets[0].data_path = '["drive"]'
    fc.driver.expression = var.name


driven(instance.driver_add("location", 1))
keyed = cube("Shape")
keyed.shape_key_add(name="Basis")
key = keyed.shape_key_add(name="Lift")
key.data[0].co.z += 2
driven(key.driver_add("value"))

for kind, source in [('Object', target), ('Collection', members)]:
    tree = D.node_groups.new(kind, "GeometryNodeTree")
    tree.interface.new_socket(name="Geometry", in_out='OUTPUT', socket_type='NodeSocketGeometry')
    info = tree.nodes.new('GeometryNode' + kind + 'Info')
    info.transform_space = 'RELATIVE'
    info.inputs[kind].default_value = source
    realize = tree.nodes.new('GeometryNodeRealizeInstances')
    output = tree.nodes.new('NodeGroupOutput')
    tree.links.new(info.outputs['Geometry' if kind == 'Object' else 'Instances'], realize.inputs[0])
    tree.links.new(realize.outputs[0], output.inputs[0])
    cube(kind).modifiers.new("Read", 'NODES').node_group = tree

toggle = collection("Toggle")
child = cube("Child")
child.parent = target
C.scene.collection.objects.unlink(child)
toggle.objects.link(child)
emitter = cube("Emitter")
bpy.ops.object.particle_system_add()
settings = emitter.particle_systems[0].settings
settings.count = 5
settings.frame_start = settings.frame_end = 1
settings.physics_type = 'NO'
emitter.location.z = 1
emitter.keyframe_insert("location", index=2, frame=1)
emitter.location.z = 3
emitter.keyframe_insert("location", index=2, frame=5)
C.scene.frame_set(1)
# Untouched IDs keep the local edits sparse, even with all the dependencies above.
for i in range(128):
    C.scene.collection.objects.link(D.objects.new(f"Static{i}", None))
bpy.ops.wm.save_as_mainfile(filepath=os.path.join(os.path.dirname(__file__), "fixture.blend"))
