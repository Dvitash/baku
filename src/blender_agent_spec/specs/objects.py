"""Object CRUD, transforms, duplication, and joining command specifications (MIT)."""

from __future__ import annotations

from typing import Any

from ..schema import CommandSpec

OBJECT_TYPES = [
    "cube",
    "ico_sphere",
    "uv_sphere",
    "cylinder",
    "cone",
    "torus",
    "plane",
    "grid",
    "monkey",
    "empty",
    "camera",
    "light",
    "curve",
    "text",
    "mesh",
]

LIGHT_TYPES = ["POINT", "SUN", "SPOT", "AREA"]


def _vec3(description: str) -> dict[str, Any]:
    return {
        "type": "array",
        "items": {"type": "number"},
        "minItems": 3,
        "maxItems": 3,
        "description": description,
    }


def _summary_props() -> dict[str, Any]:
    """Properties shared by the compact object summary returned by handlers."""
    return {
        "name": {"type": "string", "description": "Object name (after Blender's auto-suffix)."},
        "type": {
            "type": "string",
            "description": "Blender object type, e.g. MESH, EMPTY, CAMERA, LIGHT, CURVE, FONT.",
        },
        "data": {
            "type": ["string", "null"],
            "description": "Name of the object's data-block, or null for empties.",
        },
        "location": _vec3("Local object location in world units."),
        "rotation_euler": _vec3("Local Euler rotation in radians."),
        "rotation_degrees": _vec3("Local Euler rotation in degrees."),
        "rotation_mode": {"type": "string", "description": "Active rotation mode, e.g. XYZ."},
        "scale": _vec3("Local object scale."),
        "parent": {
            "type": ["string", "null"],
            "description": "Parent object name, or null when unparented.",
        },
        "collections": {
            "type": "array",
            "items": {"type": "string"},
            "description": "All collections the object is linked into.",
        },
        "collection": {
            "type": "string",
            "description": "Primary/last-linked collection name.",
        },
        "hide_viewport": {"type": "boolean"},
        "hide_render": {"type": "boolean"},
        "custom_props": {
            "type": "object",
            "description": "Custom properties as a plain JSON object.",
        },
        "vertices": {"type": "integer", "minimum": 0},
        "edges": {"type": "integer", "minimum": 0},
        "polygons": {"type": "integer", "minimum": 0},
        "materials": {
            "type": "array",
            "items": {"type": "string"},
            "description": "Material names in the object's data-block slots.",
        },
        "smooth": {
            "type": "boolean",
            "description": "True when every polygon uses smooth shading (mesh objects only).",
        },
    }


_PRIMITIVE_PARAMS: dict[str, Any] = {
    "type": "object",
    "description": (
        "Primitive-specific parameters. Only the keys relevant to the chosen type are used. "
        "Mesh primitives are built with bmesh (never bpy.ops) so they work in headless mode."
    ),
    "properties": {
        "size": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": (
                "Cube/plane edge length (default 2.0), grid overall width (default 2.0), "
                "monkey uniform scale (default 1.0), or text font size (default 1.0)."
            ),
        },
        "radius": {
            "type": "number",
            "minimum": 0,
            "description": "Sphere/cylinder/cone/curve radius (default 1.0).",
        },
        "radius2": {
            "type": "number",
            "minimum": 0,
            "description": "Cone top radius; 0 gives a pointed cone (default 0).",
        },
        "major_radius": {
            "type": "number",
            "minimum": 0,
            "description": "Torus distance from origin to ring center (default 1.0).",
        },
        "minor_radius": {
            "type": "number",
            "minimum": 0,
            "description": "Torus ring radius (default 0.25).",
        },
        "subdivisions": {
            "type": "integer",
            "minimum": 1,
            "maximum": 6,
            "description": "Icosphere subdivision level (default 2).",
        },
        "segments": {
            "type": "integer",
            "minimum": 3,
            "maximum": 512,
            "description": (
                "Radial segments for spheres/cylinder/cone/torus, or grid X segments "
                "(defaults: sphere 32, cylinder/cone 32, torus 48, grid 10)."
            ),
        },
        "rings": {
            "type": "integer",
            "minimum": 3,
            "maximum": 512,
            "description": (
                "UV-sphere latitude rings (default 16), torus minor segments (default 12), "
                "or grid Y segments (defaults to segments)."
            ),
        },
        "depth": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Cylinder/cone height (default 2.0).",
        },
        "vertices": {
            "type": "array",
            "items": _vec3("Vertex position."),
            "description": "Explicit mesh vertices (type='mesh' only).",
        },
        "edges": {
            "type": "array",
            "items": {
                "type": "array",
                "items": {"type": "integer", "minimum": 0},
                "minItems": 2,
                "maxItems": 2,
            },
            "description": "Explicit mesh edges as vertex-index pairs (type='mesh' only).",
        },
        "faces": {
            "type": "array",
            "items": {
                "type": "array",
                "items": {"type": "integer", "minimum": 0},
                "minItems": 3,
            },
            "description": "Explicit mesh faces as vertex-index lists (type='mesh' only).",
        },
        "lens": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Camera focal length in mm (default 50).",
        },
        "sensor_width": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Camera sensor width in mm (default 36).",
        },
        "camera_type": {
            "type": "string",
            "enum": ["PERSP", "ORTHO", "PANO"],
            "description": "Camera projection type (default PERSP).",
        },
        "clip_start": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Camera near clip distance (default 0.1).",
        },
        "clip_end": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Camera far clip distance (default 1000).",
        },
        "ortho_scale": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Orthographic camera scale.",
        },
        "light_type": {
            "type": "string",
            "enum": LIGHT_TYPES,
            "description": "Light kind (default POINT).",
        },
        "energy": {
            "type": "number",
            "minimum": 0,
            "description": "Light power in watts (SUN uses irradiance; default 1000, SUN 3).",
        },
        "color": {
            "type": "array",
            "items": {"type": "number", "minimum": 0, "maximum": 1},
            "minItems": 3,
            "maxItems": 4,
            "description": "RGB(/A) light color (default white).",
        },
        "shadow_soft_size": {
            "type": "number",
            "minimum": 0,
            "description": "Point/spot shadow soft size (default 0.25).",
        },
        "size_y": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Area light Y size when shape is rectangular.",
        },
        "spot_size_degrees": {
            "type": "number",
            "minimum": 1,
            "maximum": 180,
            "description": "Spot cone angle in degrees (default 45).",
        },
        "spot_blend": {
            "type": "number",
            "minimum": 0,
            "maximum": 1,
            "description": "Spot edge softness (default 0.15).",
        },
        "text": {
            "type": "string",
            "description": "Text body for type='text' (default 'Text').",
        },
        "points": {
            "type": "array",
            "items": _vec3("Curve control point."),
            "minItems": 2,
            "description": "Poly-spline control points for type='curve'.",
        },
        "cyclic": {
            "type": "boolean",
            "description": "Close the curve spline (default false).",
        },
        "extrude": {
            "type": "number",
            "minimum": 0,
            "description": "Text extrude depth or curve bevel depth (default 0).",
        },
        "align_x": {
            "type": "string",
            "enum": ["LEFT", "CENTER", "RIGHT"],
            "description": "Text horizontal alignment (default LEFT).",
        },
        "empty_display_type": {
            "type": "string",
            "enum": ["PLAIN_AXES", "ARROWS", "SINGLE_ARROW", "CIRCLE", "CUBE", "SPHERE", "CONE", "IMAGE"],
            "description": "Empty viewport display shape (default PLAIN_AXES).",
        },
        "empty_display_size": {
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Empty viewport display size (default 1.0).",
        },
    },
    "additionalProperties": False,
}

_CUSTOM_PROPS_SCHEMA: dict[str, Any] = {
    "type": "object",
    "description": (
        "Custom properties to create or update. Each value is either a plain JSON value or an "
        "object of the form {default|value, min?, max?, soft_min?, soft_max?, description?, "
        "subtype?, step?, precision?} to also configure UI metadata. A null value deletes the "
        "property."
    ),
    "additionalProperties": {
        "type": ["number", "boolean", "string", "array", "object", "null"],
    },
}

SPECS: list[CommandSpec] = [
    CommandSpec(
        name="object.create",
        category="object",
        summary="Create a primitive, empty, camera, light, curve, text, or explicit mesh object.",
        description=(
            "Creates a new object and links it to the scene (or the named collection). Mesh "
            "primitives are generated with bmesh (cube, ico_sphere, uv_sphere, cylinder, cone, "
            "torus, plane, grid, monkey, explicit mesh) and never rely on bpy.ops, so the "
            "command is fully headless-safe. Camera, light, empty, curve, and text datablocks "
            "are built via bpy.data. Location/rotation/scale are applied as the object's local "
            "transform; when a parent is given the parent inverse is compensated so the "
            "requested location remains the object's world location. Explicit duplicate names "
            "raise INVALID_STATE; omitted names are auto-suffixed by Blender."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "type": {
                    "type": "string",
                    "enum": OBJECT_TYPES,
                    "description": "Primitive/object kind to create.",
                },
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Explicit object name; must not already exist.",
                },
                "location": _vec3("World-space location (default [0, 0, 0])."),
                "rotation_euler": _vec3("Local Euler rotation in radians."),
                "rotation_degrees": _vec3("Local Euler rotation in degrees (alternative to rotation_euler)."),
                "scale": _vec3("Local scale (default [1, 1, 1])."),
                "smooth": {
                    "type": "boolean",
                    "description": "Enable smooth shading on all mesh polygons (default false).",
                },
                "parent": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Existing object to parent to, keeping the requested world location.",
                },
                "collection": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Target collection name; created under the scene collection if missing.",
                },
                "params": _PRIMITIVE_PARAMS,
            },
            "required": ["type"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "description": "Compact summary of the created object.",
            "properties": {
                **_summary_props(),
                "primitive": {
                    "type": "string",
                    "description": "The requested primitive kind from params.type.",
                },
            },
            "required": ["name", "type", "primitive"],
        },
        examples=[
            {
                "params": {"type": "uv_sphere", "name": "HeroHead", "params": {"segments": 48, "rings": 24}, "smooth": True},
                "note": "Smooth UV sphere at the origin",
            },
            {
                "params": {"type": "cube", "name": "Pedestal", "location": [0, 0, 0.5], "scale": [1, 1, 0.5]},
                "note": "Flat scaled cube",
            },
            {
                "params": {
                    "type": "light",
                    "name": "KeyLight",
                    "location": [3, -3, 4],
                    "params": {"light_type": "AREA", "energy": 500, "size": 2},
                },
                "note": "Area key light",
            },
            {
                "params": {
                    "type": "mesh",
                    "name": "Pyramid",
                    "params": {
                        "vertices": [[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0], [0, 0, 1]],
                        "faces": [[0, 1, 2, 3], [0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]],
                    },
                },
                "note": "Explicit pyramid mesh",
            },
        ],
        mutating=True,
    ),
    CommandSpec(
        name="object.transform",
        category="object",
        summary="Set, offset, look at, and bake object transforms.",
        description=(
            "Updates an object's local location/rotation/scale. Values are absolute by default; "
            "pass delta=true to add to location/rotation and multiply scale. rotation_degrees is "
            "a degrees convenience for rotation_euler (pass one, not both). look_at points the "
            "object's track_axis (default '-Z') at a world-space target using up_axis (default "
            "'Y'), exactly like a camera. apply_transform=true bakes the local matrix into the "
            "mesh vertices and resets the object transform to identity (mesh objects only, "
            "headless-safe, and it un-shares the mesh data when other objects share it)."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Object to transform."},
                "location": _vec3("Absolute or delta location."),
                "rotation_euler": _vec3("Absolute or delta Euler rotation in radians."),
                "rotation_degrees": _vec3("Absolute or delta Euler rotation in degrees."),
                "scale": _vec3("Absolute scale, or multiplier when delta=true."),
                "delta": {
                    "type": "boolean",
                    "description": "Add location/rotation and multiply scale instead of replacing (default false).",
                },
                "look_at": _vec3("World-space target point for the object's track axis."),
                "track_axis": {
                    "type": "string",
                    "enum": ["-Z", "Z", "-Y", "Y", "-X", "X"],
                    "description": "Axis pointed at look_at (default '-Z').",
                },
                "up_axis": {
                    "type": "string",
                    "enum": ["Y", "Z", "X"],
                    "description": "Up axis constraint for look_at (default 'Y').",
                },
                "apply_transform": {
                    "type": "boolean",
                    "description": "Bake the local transform into mesh vertices and reset it to identity.",
                },
            },
            "required": ["name"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "type": {"type": "string"},
                "location": _vec3("Final local location."),
                "rotation_euler": _vec3("Final local Euler rotation in radians."),
                "rotation_degrees": _vec3("Final local Euler rotation in degrees."),
                "rotation_mode": {"type": "string"},
                "scale": _vec3("Final local scale."),
                "matrix_world": {
                    "type": "array",
                    "items": {"type": "array", "items": {"type": "number"}},
                    "description": "4x4 world matrix (row-major).",
                },
                "applied": {
                    "type": "boolean",
                    "description": "True when the local transform was baked into mesh vertices.",
                },
            },
            "required": ["name", "type", "location", "rotation_euler", "scale", "applied"],
        },
        examples=[
            {"params": {"name": "HeroHead", "location": [0, 0, 1.6]}, "note": "Move object"},
            {"params": {"name": "Cube", "location": [1, 0, 0], "delta": True}, "note": "Offset by +X"},
            {"params": {"name": "Camera", "look_at": [0, 0, 1]}, "note": "Aim camera at target"},
            {"params": {"name": "Statue", "rotation_degrees": [0, 0, 90], "apply_transform": True}, "note": "Bake rotation into mesh"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="object.set",
        category="object",
        summary="Rename, reparent, move collections, hide, shade, and set custom properties.",
        description=(
            "Non-transform object edits: rename, parent/unparent (keeping the world transform by "
            "default), move to a collection, toggle viewport/render visibility, toggle smooth "
            "shading on meshes, and set custom properties with optional UI metadata "
            "(min/max/soft range/description/subtype). Parent cycles are rejected. Unknown "
            "objects, parents, and collections are created only for collections; a missing "
            "parent or object raises NOT_FOUND."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Object to edit."},
                "new_name": {"type": "string", "minLength": 1, "description": "New unique object name."},
                "parent": {
                    "type": ["string", "null"],
                    "description": "Parent object name, or null to unparent.",
                },
                "keep_transform": {
                    "type": "boolean",
                    "description": "Preserve the world transform when reparenting (default true).",
                },
                "collection": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Collection to move the object into; created if missing.",
                },
                "hide_viewport": {"type": "boolean"},
                "hide_render": {"type": "boolean"},
                "smooth": {
                    "type": "boolean",
                    "description": "Smooth/flat shade all polygons (mesh objects only).",
                },
                "custom_props": _CUSTOM_PROPS_SCHEMA,
            },
            "required": ["name"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "description": "Compact summary of the object after the update.",
            "properties": _summary_props(),
            "required": ["name", "type"],
        },
        examples=[
            {"params": {"name": "Cube", "parent": "Empty"}, "note": "Parent while preserving world transform"},
            {"params": {"name": "Cube", "hide_render": True}, "note": "Exclude from renders"},
            {"params": {"name": "Empty", "custom_props": {"jaw_open": {"default": 0.0, "min": -1.0, "max": 1.0, "description": "Jaw control"}}}, "note": "Add a ranged control property"},
            {"params": {"name": "Cube", "new_name": "HeroHead"}, "note": "Rename"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="object.delete",
        category="object",
        summary="Delete one or more objects, optionally purging orphan data.",
        description=(
            "Removes objects by name (single 'name' or a 'names' list). All names are validated "
            "before anything is deleted, so a missing name raises NOT_FOUND and leaves the "
            "scene untouched. With purge_orphans=true, orphaned meshes/materials/etc. are "
            "purged afterwards and the purged datablock count is returned."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Single object name to delete."},
                "names": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                    "minItems": 1,
                    "description": "List of object names to delete.",
                },
                "purge_orphans": {
                    "type": "boolean",
                    "description": "Purge datablocks left with zero users (default false).",
                },
            },
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "deleted": {"type": "array", "items": {"type": "string"}},
                "count": {"type": "integer", "minimum": 0},
                "purged": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Number of orphan datablocks purged.",
                },
            },
            "required": ["deleted", "count", "purged"],
        },
        examples=[
            {"params": {"name": "OldCube"}, "note": "Delete one object"},
            {"params": {"names": ["Cube", "Light"], "purge_orphans": True}, "note": "Delete several and clean orphan data"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="object.duplicate",
        category="object",
        summary="Duplicate an object as a deep copy or a linked duplicate.",
        description=(
            "Copies an object, its modifiers, constraints, and animation data into the same "
            "collection(s). linked=false (default) deep-copies the object data-block (mesh, "
            "curve, light, camera, ...); linked=true shares it, matching Blender's Alt+D. "
            "Optionally renames the copy, sets an absolute location, and/or applies an offset "
            "to the source location. Explicit names that already exist raise INVALID_STATE."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Source object name."},
                "new_name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Name for the copy; auto-suffixed by Blender when omitted.",
                },
                "linked": {
                    "type": "boolean",
                    "description": "Share the source data-block instead of copying it (default false).",
                },
                "location": _vec3("Absolute location for the copy (defaults to the source location)."),
                "offset": _vec3("Offset added to the base location of the copy."),
            },
            "required": ["name"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "source": {"type": "string"},
                "type": {"type": "string"},
                "linked": {"type": "boolean"},
                "data": {"type": ["string", "null"]},
                "location": _vec3("Final local location of the copy."),
                "vertices": {"type": "integer", "minimum": 0},
                "polygons": {"type": "integer", "minimum": 0},
            },
            "required": ["name", "source", "linked"],
        },
        examples=[
            {"params": {"name": "Cube", "new_name": "Cube.Deep"}, "note": "Independent deep copy"},
            {"params": {"name": "Cube", "new_name": "Cube.Linked", "linked": True, "offset": [2, 0, 0]}, "note": "Linked copy offset in X"},
        ],
        mutating=True,
    ),
    CommandSpec(
        name="object.join",
        category="object",
        summary="Join mesh objects into a target using pure bmesh merging.",
        description=(
            "Merges one or more mesh objects into 'target' in the target's local space. "
            "Source geometry is transformed by each source's relative world matrix, UV layers "
            "are preserved, materials are appended to the target and face material indices "
            "remapped, and sources are removed afterwards unless remove_sources=false. This is "
            "implemented with bmesh (no bpy.ops), so it is fully headless-safe. Modifiers are "
            "not applied: the base mesh data is merged. Non-mesh targets/sources, self-joins, "
            "and objects with shape keys raise INVALID_STATE."
        ),
        params_schema={
            "type": "object",
            "properties": {
                "target": {"type": "string", "minLength": 1, "description": "Mesh object to join into."},
                "sources": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                    "minItems": 1,
                    "description": "Mesh objects to merge into the target.",
                },
                "remove_sources": {
                    "type": "boolean",
                    "description": "Delete source objects after joining (default true).",
                },
            },
            "required": ["target", "sources"],
            "additionalProperties": False,
        },
        result_schema={
            "type": "object",
            "properties": {
                "target": {"type": "string"},
                "joined": {"type": "array", "items": {"type": "string"}},
                "removed_sources": {"type": "boolean"},
                "vertices": {"type": "integer", "minimum": 0},
                "edges": {"type": "integer", "minimum": 0},
                "polygons": {"type": "integer", "minimum": 0},
                "materials": {"type": "array", "items": {"type": "string"}},
            },
            "required": ["target", "joined", "vertices", "polygons"],
        },
        examples=[
            {"params": {"target": "Body", "sources": ["ArmL", "ArmR"]}, "note": "Merge arms into body"},
            {"params": {"target": "Body", "sources": ["ArmL"], "remove_sources": False}, "note": "Keep the source object"},
        ],
        mutating=True,
    ),
]
