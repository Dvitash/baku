# Stock glTF tests

Run from the repository root. Use the Blender 5.3.0 binary, its matching
source checkout with the test data hydrated via Git LFS, Node 22 and Yarn 1.
Keep the two upstream checkouts outside the Baku tree.

```sh
export BLENDER_SRC=/path/to/blender GLTF_BLENDER_IO=/path/to/glTF-Blender-IO
export BLENDER=/path/to/blender-5.3.0/blender
git -C "$BLENDER_SRC" checkout 02f0899d78e374b63e7181d9061e1f7ab03419cc
git -C "$BLENDER_SRC" lfs pull --include='tests/files/io_tests/gltf/**,tests/files/io_tests/empty.blend'
git -C "$GLTF_BLENDER_IO" checkout 726240f2320052a006d0f2b8736889855b920f8a
(cd "$GLTF_BLENDER_IO/tests" && yarn install --frozen-lockfile --ignore-scripts)
cargo build -p ba-commands --release --example gltf_upstream
export BA_GLTF_WRITER="$PWD/target/release/examples/gltf_upstream"
export BA_GLTF_UPSTREAM_OUT=/absolute/path/to/new-results-dir
cargo test -p ba-commands --features script --test gltf upstream_gltf -- --ignored --nocapture
```

`blender` on the suite PATH adds `hook.py` before the upstream scripts. It
intercepts only `bpy.ops.export_scene.gltf`. The original scripts still select
the inputs, remember scene options, run imports, supply keyword arguments and
perform all comparisons. Native exports open the source blend directly, or a
temporary copy of the scene imported by Blender for roundtrips. The latter
includes a save/reopen boundary. No stock exporter is used to produce results.
The three Blender import tests and two Khronos validator smoke tests are
controls; they don't exercise Baku's writer.

The runner fails on any mismatch or incomplete inventory. See `mocha.json`,
the Blender HTML diffs and the three logs in the results directory. Do not
update the upstream references or loosen their thresholds.
