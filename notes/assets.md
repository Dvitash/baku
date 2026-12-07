# Assets and library .blend files: what Blender gives us, and what ba does with it

Measured on Blender 5.3 through ba (round 2, lane r2-assets). Kept because the dead ends cost
time to find and nothing in the agent-facing text should repeat them.

## bpy.data.libraries.load is not RNA

`BlendDataLibraries` carries only `tag` and `remove` in RNA. `load` is a Python-level context
manager (`scripts/modules/bpy_types.py` over `_bpy._library_load`, `python/intern/bpy_library_load.cc`),
so no RNA binding can see it, and `BlendDataLibraries.load` in the binding's DENIED_FUNCTIONS list
never matched anything. ba reaches the same C API (`BKE_blendfile_link_append_*`) from
`ba_shim_library.cc` and spells it `D.libraries.load(path, options)`: one call, because JS has no
`with` and a BlendHandle left open between turns would be state to invalidate.

## wm.append / wm.link are unreliable for an agent, and stay as Blender wrote them

Both polled true and worked headless with `{filepath, directory: LIB + '/Collection/', filename}`
(7-16 ms), and an appended rig kept its action, driver, constraint, modifier, vertex groups,
material and custom properties. What makes them unfit as the interface:

- A name no data-block has still returns `FINISHED` and appends nothing. No error, no report.
- Nothing comes back: not the final names (a collision silently becomes `HeroWave.001`), not
  what the dependencies dragged in.
- Appending non-object data instantiates an object for it (`instance_object_data` default on),
  unreported.
- One operator call per name re-appends shared dependencies: the old `asset.import` turned a
  3-object library into 4 objects (`Hero`, `Hero.001`) because appending `HeroBody` already
  brought `Hero` in.

`asset.load` uses one link/append context for the whole request instead, checks every name
against the library index first, reports the final names, and lists in `not_in_scene` whatever
it loaded that no scene references (a collection's parents walked with
`BKE_collection_is_in_scene`, not a scene walk), since data-only loading is bpy's semantics and
a forgotten link line otherwise shows up only as an empty render. The operators are left exactly as
stock Blender has them: not wrapped, not changed, not taught.

## Library overrides

`id.override_hierarchy_create(scene, view_layer)` returns an override whose every property is
read-only: without `do_fully_editable=true` (the fourth positional argument) Blender marks the
override system-defined and `RNA_property_editable` refuses writes. It also returns `null` for
linked data that nothing instantiates, because `BKE_lib_override_library_create` needs the
reference in the scene. `asset.load {link: true, override: true}` therefore instantiates the
linked data (FILE_ACTIVE_COLLECTION), creates the hierarchy override fully editable, and drops
the linked instantiation so the scene holds one editable copy with the library as its reference.

## Asset catalogs have no API

`asset_data.catalog_id` is writable but takes a raw UUID; `catalog_simple_name` is read-only
(Blender fills it from a catalog service that only an asset browser runs). `bpy.ops.asset.catalog_new`
and `asset.catalogs_save` both poll false headless, with and without a context override. So ba
owns `blender_assets.cats.txt` beside the library: `D.libraries.catalog(datablock,
'character/hero')` creates the catalog line in the current file's catalog file, marks the
data-block as an asset if it is not one, and sets its `catalog_id`, in one call per asset. It
appends `UUID:path:simple_name` lines after a `VERSION 1` header, never rewrites a line it did
not add, and reuses the UUID of a path already in the file. The command behind it is
`asset.catalog` (the file layer); a library's catalogs also come with `asset.library`'s listing.

## Listing a library

`BLO_blendhandle_from_file` + `BLO_blendhandle_get_datablock_info` read the data-block index and
each asset's metadata without loading anything: 9-15 ms, no scene touched. The alternative was a
second session with `session.open` (0.73 s and a whole Blender process) which still showed no
assets, no descriptions, no catalogs and no data-blocks that no object uses.
