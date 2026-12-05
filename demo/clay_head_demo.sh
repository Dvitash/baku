#!/usr/bin/env bash
# End-to-end CLI-only demo for blender-agent (ZERO hand-written bpy).
#
# Builds a grotesque stop-motion clay character head with noise sculpting,
# fingerprint bump shader, jaw driven by a guarded custom-property control,
# stepped-on-2s keyframes, 3-point lighting & camera, snapshots, previews,
# a contact sheet, mutation + restore, and 1080p frames.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${1:-${ROOT}/demo_out}"
SESSION="clay-demo-$$"
mkdir -p "${OUT_DIR}"

BA=(uv run --project "${ROOT}" ba --session "${SESSION}")
TIMINGS_LOG="${OUT_DIR}/timings.jsonl"
: > "${TIMINGS_LOG}"

cleanup() {
  "${BA[@]}" daemon stop >/dev/null 2>&1 || true
}
trap cleanup EXIT

run_step() {
  local label="$1"
  shift
  local t0 t1 ms out
  t0=$(python3 -c "import time; print(time.perf_counter())")
  out=$("$@")
  t1=$(python3 -c "import time; print(time.perf_counter())")
  ms=$(python3 -c "print(round((${t1} - ${t0}) * 1000.0, 2))")
  printf '{"step":"%s","wall_ms":%s}\n' "${label}" "${ms}" >> "${TIMINGS_LOG}"
  printf '[%7.1f ms] %s\n' "${ms}" "${label}" >&2
  printf '%s\n' "${out}"
}

T_START=$(python3 -c "import time; print(time.perf_counter())")

# 1. Start warm daemon & reset scene (24 fps, frames 1..12)
run_step "daemon.start" "${BA[@]}" daemon start >/dev/null
run_step "session.reset" "${BA[@]}" session.reset --json '{"width":1920,"height":1080,"samples":16,"fps":24,"frame_start":1,"frame_end":12,"clear_snapshots":true}' >/dev/null

# 2. Build grotesque lumpy clay head (cranium + sculpted brows/jowls/sockets + nose + eyes + hinged jaw)
run_step "head.create" "${BA[@]}" object.create --json '{"name":"Head","type":"ico_sphere","location":[0,0,1.15],"scale":[0.92,0.88,1.08],"smooth":true,"params":{"subdivisions":4,"radius":0.95}}' >/dev/null
run_step "head.sculpt" "${BA[@]}" mesh.bmesh_ops --json '{
  "object":"Head",
  "ops":[
    {"op":"noise_displace","strength":0.09,"scale":2.4,"seed":13,"octaves":3,"along_normal":true},
    {"op":"gaussian_deform","center":[-0.48,-0.62,-0.18],"radius":0.52,"offset":[-0.18,-0.14,-0.12]},
    {"op":"gaussian_deform","center":[0.50,-0.58,-0.14],"radius":0.55,"offset":[0.20,-0.16,-0.10]},
    {"op":"gaussian_deform","center":[0.0,-0.75,0.34],"radius":0.48,"offset":[0.0,-0.20,0.08]},
    {"op":"gaussian_deform","center":[-0.30,-0.78,0.14],"radius":0.22,"offset":[0.0,0.16,0.0]},
    {"op":"gaussian_deform","center":[0.30,-0.78,0.14],"radius":0.22,"offset":[0.0,0.16,0.0]},
    {"op":"smooth","factor":0.35,"iterations":2},
    {"op":"recalc_normals"},
    {"op":"set_smooth_shading","smooth":true}
  ]
}' >/dev/null
run_step "head.displace_mod" "${BA[@]}" modifier.add --json '{"object":"Head","type":"DISPLACE","name":"ClayLumps","props":{"strength":0.06},"texture":{"name":"HeadLumpTex","type":"CLOUDS","noise_scale":0.42,"noise_depth":3}}' >/dev/null
run_step "head.subsurf_mod" "${BA[@]}" modifier.add --json '{"object":"Head","type":"SUBSURF","name":"Subsurf","props":{"levels":1,"render_levels":1}}' >/dev/null

# Crooked lumpy nose
run_step "nose.create" "${BA[@]}" object.create --json '{"name":"Nose","type":"ico_sphere","location":[0.03,-0.88,1.12],"scale":[0.24,0.34,0.28],"smooth":true,"parent":"Head","params":{"subdivisions":3,"radius":0.85}}' >/dev/null
run_step "nose.sculpt" "${BA[@]}" mesh.bmesh_ops --json '{"object":"Nose","ops":[{"op":"noise_displace","strength":0.08,"scale":3.5,"seed":99},{"op":"gaussian_deform","center":[0.0,-0.5,-0.2],"radius":0.5,"offset":[0.08,-0.25,-0.18]},{"op":"set_smooth_shading","smooth":true}]}' >/dev/null

# Bulging asymmetric eyes + dark pupils
run_step "eye_l.create" "${BA[@]}" object.create --json '{"name":"Eye_L","type":"uv_sphere","location":[-0.32,-0.72,1.32],"scale":[0.21,0.20,0.22],"smooth":true,"parent":"Head","params":{"segments":24,"rings":16,"radius":1.0}}' >/dev/null
run_step "eye_r.create" "${BA[@]}" object.create --json '{"name":"Eye_R","type":"uv_sphere","location":[0.34,-0.70,1.35],"scale":[0.18,0.19,0.20],"smooth":true,"parent":"Head","params":{"segments":24,"rings":16,"radius":1.0}}' >/dev/null
run_step "pupil_l.create" "${BA[@]}" object.create --json '{"name":"Pupil_L","type":"uv_sphere","location":[-0.31,-0.90,1.31],"scale":[0.075,0.05,0.075],"smooth":true,"parent":"Head","params":{"segments":16,"rings":12,"radius":1.0}}' >/dev/null
run_step "pupil_r.create" "${BA[@]}" object.create --json '{"name":"Pupil_R","type":"uv_sphere","location":[0.32,-0.87,1.37],"scale":[0.065,0.05,0.065],"smooth":true,"parent":"Head","params":{"segments":16,"rings":12,"radius":1.0}}' >/dev/null

# Hinged lower jaw (pivot near back, sculpted chin forward)
run_step "jaw.create" "${BA[@]}" object.create --json '{"name":"Jaw","type":"ico_sphere","location":[0.0,-0.18,0.58],"scale":[0.66,0.78,0.38],"smooth":true,"parent":"Head","params":{"subdivisions":3,"radius":0.85}}' >/dev/null
run_step "jaw.sculpt" "${BA[@]}" mesh.bmesh_ops --json '{
  "object":"Jaw",
  "ops":[
    {"op":"transform","translate":[0.0,-0.42,-0.12]},
    {"op":"noise_displace","strength":0.07,"scale":2.8,"seed":77},
    {"op":"gaussian_deform","center":[0.0,-0.95,-0.15],"radius":0.45,"offset":[0.0,-0.18,-0.14]},
    {"op":"set_smooth_shading","smooth":true}
  ]
}' >/dev/null

# Pedestal stage plane
"${BA[@]}" object.create --json '{"name":"Stage","type":"plane","location":[0,0,0.0],"params":{"size":14.0}}' >/dev/null

# 3. Clay shader with procedural fingerprint bump (Wave + Noise + Voronoi -> Bump -> Principled)
run_step "material.clay_graph" "${BA[@]}" nodegraph.apply --json '{
  "target_type":"material",
  "target":"GrotesqueClay",
  "mode":"replace",
  "nodes":[
    {"name":"TexCoord","type":"ShaderNodeTexCoord","location":[-900,0]},
    {"name":"Fingerprints","type":"ShaderNodeTexWave","location":[-620,180],"props":{"wave_type":"RINGS","rings_direction":"SPHERICAL","wave_profile":"SIN"},"inputs":{"Scale":18.0,"Distortion":8.5,"Detail":4.0,"Detail Scale":2.0}},
    {"name":"ClayGrain","type":"ShaderNodeTexNoise","location":[-620,-40],"inputs":{"Scale":28.0,"Detail":8.0,"Roughness":0.65}},
    {"name":"ThumbPits","type":"ShaderNodeTexVoronoi","location":[-620,-260],"inputs":{"Scale":11.0}},
    {"name":"MixFine","type":"ShaderNodeMix","location":[-380,60],"props":{"data_type":"FLOAT"},"inputs":{"Factor":0.42}},
    {"name":"MixAll","type":"ShaderNodeMix","location":[-180,-40],"props":{"data_type":"FLOAT"},"inputs":{"Factor":0.28}},
    {"name":"Bump","type":"ShaderNodeBump","location":[20,-80],"inputs":{"Strength":0.28,"Distance":0.02}},
    {"name":"BSDF","type":"ShaderNodeBsdfPrincipled","location":[260,80],"inputs":{"Base Color":[0.74,0.39,0.27,1.0],"Roughness":0.62,"Subsurface Weight":0.18,"Subsurface Scale":0.06}},
    {"name":"Out","type":"ShaderNodeOutputMaterial","location":[560,80]}
  ],
  "links":[
    {"from":"TexCoord.Object","to":"Fingerprints.Vector"},
    {"from":"TexCoord.Object","to":"ClayGrain.Vector"},
    {"from":"TexCoord.Object","to":"ThumbPits.Vector"},
    {"from":"Fingerprints.Fac","to":"MixFine.A"},
    {"from":"ClayGrain.Fac","to":"MixFine.B"},
    {"from":"MixFine.Result","to":"MixAll.A"},
    {"from":"ThumbPits.Distance","to":"MixAll.B"},
    {"from":"MixAll.Result","to":"Bump.Height"},
    {"from":"Bump.Normal","to":"BSDF.Normal"},
    {"from":"BSDF.BSDF","to":"Out.Surface"}
  ]
}' >/dev/null
"${BA[@]}" material.assign --json '{"object":"Head","material":"GrotesqueClay"}' >/dev/null
"${BA[@]}" material.assign --json '{"object":"Nose","material":"GrotesqueClay"}' >/dev/null
"${BA[@]}" material.assign --json '{"object":"Jaw","material":"GrotesqueClay"}' >/dev/null
"${BA[@]}" material.create --json '{"name":"EyeballMat","base_color":[0.92,0.89,0.78,1.0],"roughness":0.14,"coat_weight":0.6,"assign_to":["Eye_L","Eye_R"]}' >/dev/null
"${BA[@]}" material.create --json '{"name":"PupilMat","base_color":[0.02,0.02,0.03,1.0],"roughness":0.08,"assign_to":["Pupil_L","Pupil_R"]}' >/dev/null
"${BA[@]}" material.create --json '{"name":"StageMat","base_color":[0.11,0.11,0.14,1.0],"roughness":0.85,"assign_to":["Stage"]}' >/dev/null

# 4. Control rig with custom properties & guarded simple-expression drivers
run_step "rig.define_controls" "${BA[@]}" rig.define_controls --json '{
  "object":"CTRL_Head",
  "create_empty_if_missing":true,
  "controls":[
    {"name":"jaw_open","default":0.0,"min":0.0,"max":1.0,"description":"Jaw opening (0=closed, 1=wide chomp)"},
    {"name":"head_twist","default":0.0,"min":-1.0,"max":1.0,"description":"Head Z twist"}
  ]
}' >/dev/null

run_step "rig.drive_jaw" "${BA[@]}" rig.drive --json '{
  "object":"Jaw",
  "data_path":"rotation_euler",
  "index":0,
  "expression":"jaw_open * 0.55",
  "variables":[{"name":"jaw_open","type":"SINGLE_PROP","target":"CTRL_Head","data_path":"[\"jaw_open\"]"}]
}' >/dev/null

run_step "rig.drive_head" "${BA[@]}" rig.drive --json '{
  "object":"Head",
  "data_path":"rotation_euler",
  "index":2,
  "expression":"head_twist * 0.28",
  "variables":[{"name":"head_twist","type":"SINGLE_PROP","target":"CTRL_Head","data_path":"[\"head_twist\"]"}]
}' >/dev/null

# 5. Stepped-on-2s stop-motion keyframes (12 frames, 24 fps)
run_step "anim.keyframe_2s" "${BA[@]}" anim.keyframe --json '{
  "batch":{
    "CTRL_Head":{
      "[\"jaw_open\"]":[[1,0.05,"LINEAR"],[5,0.95,"LINEAR"],[9,0.20,"LINEAR"],[11,0.85,"LINEAR"]],
      "[\"head_twist\"]":[[1,-0.5,"LINEAR"],[7,0.65,"LINEAR"],[11,-0.25,"LINEAR"]]
    }
  },
  "stepped_on_2s":true
}' >/dev/null

# 6. Camera, 3-point lights, moody world & AgX render config
run_step "camera.configure" "${BA[@]}" camera.configure --json '{"name":"HeroCam","location":[0.4,-5.4,1.38],"look_at":[0.0,0.0,1.02],"lens":48.0,"dof":{"enabled":true,"focus_distance":5.35,"aperture_fstop":4.0}}' >/dev/null
run_step "light.key" "${BA[@]}" light.configure --json '{"name":"KeyLight","light_type":"AREA","location":[2.6,-2.8,3.2],"energy":520,"color":[1.0,0.92,0.84],"size":2.2,"look_at":[0,0,1.05]}' >/dev/null
run_step "light.fill" "${BA[@]}" light.configure --json '{"name":"FillLight","light_type":"AREA","location":[-2.8,-2.2,1.6],"energy":160,"color":[0.72,0.84,1.0],"size":3.0,"look_at":[0,0,1.05]}' >/dev/null
run_step "light.rim" "${BA[@]}" light.configure --json '{"name":"RimLight","light_type":"AREA","location":[-1.2,2.8,2.6],"energy":380,"color":[1.0,0.78,0.62],"size":1.6,"look_at":[0,0,1.15]}' >/dev/null
run_step "world.configure" "${BA[@]}" world.configure --json '{"color":[0.03,0.035,0.05],"strength":0.45}' >/dev/null
run_step "render.configure" "${BA[@]}" render.configure --json '{"engine":"BLENDER_EEVEE","width":1920,"height":1080,"samples":16,"view_transform":"AgX","fps":24,"frame_start":1,"frame_end":12}' >/dev/null
run_step "scene.validate" "${BA[@]}" scene.validate > "${OUT_DIR}/validate.json"

# 7. Save named /dev/shm snapshot before previews & mutation experiment
run_step "snapshot.save" "${BA[@]}" snapshot.save --json '{"name":"clay_head_v1","note":"Approved sculpted clay head with jaw driver and 2s anim"}' > "${OUT_DIR}/snapshot_save.json"

# 8. Fast warm previews + 6-frame contact sheet
run_step "render.preview_f01" "${BA[@]}" render.preview --json "{\"out\":\"${OUT_DIR}/preview_f01.png\",\"width\":640,\"height\":360,\"samples\":8,\"frame\":1}" > "${OUT_DIR}/preview_f01.json"
run_step "render.preview_f05" "${BA[@]}" render.preview --json "{\"out\":\"${OUT_DIR}/preview_f05.png\",\"width\":640,\"height\":360,\"samples\":8,\"frame\":5}" > "${OUT_DIR}/preview_f05.json"
run_step "render.contact_sheet" "${BA[@]}" render.contact_sheet --json "{\"out\":\"${OUT_DIR}/contact_sheet.png\",\"frames\":[1,3,5,7,9,11],\"cols\":3,\"tile_width\":320,\"tile_height\":180,\"samples\":6}" > "${OUT_DIR}/contact_sheet.json"

# 9. Mutate scene (green clay + displaced head), diff, preview, then restore snapshot
run_step "mutate.clay_color" "${BA[@]}" nodegraph.apply --json '{"target_type":"material","target":"GrotesqueClay","mode":"patch","nodes":[{"name":"BSDF","type":"ShaderNodeBsdfPrincipled","inputs":{"Base Color":[0.15,0.88,0.22,1.0]}}]}' >/dev/null
run_step "mutate.head_move" "${BA[@]}" object.transform --json '{"name":"Head","location":[0.7,0.0,1.6]}' >/dev/null
run_step "snapshot.diff" "${BA[@]}" snapshot.diff --json '{"name":"clay_head_v1"}' > "${OUT_DIR}/diff_mutated.json"
run_step "render.preview_mutated" "${BA[@]}" render.preview --json "{\"out\":\"${OUT_DIR}/preview_mutated.png\",\"width\":640,\"height\":360,\"samples\":6,\"frame\":5}" > "${OUT_DIR}/preview_mutated.json"
run_step "snapshot.restore" "${BA[@]}" snapshot.restore --json '{"name":"clay_head_v1"}' > "${OUT_DIR}/snapshot_restore.json"

# 10. Render 1080p hero frames (frames 1, 5, 11) + save final .blend
run_step "render.1080p_f01" "${BA[@]}" render.frame --json "{\"out\":\"${OUT_DIR}/hero_1080p_f01.png\",\"frame\":1}" > "${OUT_DIR}/hero_1080p_f01.json"
run_step "render.1080p_f05" "${BA[@]}" render.frame --json "{\"out\":\"${OUT_DIR}/hero_1080p_f05.png\",\"frame\":5}" > "${OUT_DIR}/hero_1080p_f05.json"
run_step "render.1080p_f11" "${BA[@]}" render.frame --json "{\"out\":\"${OUT_DIR}/hero_1080p_f11.png\",\"frame\":11}" > "${OUT_DIR}/hero_1080p_f11.json"
run_step "session.save" "${BA[@]}" session.save --json "{\"path\":\"${OUT_DIR}/clay_head.blend\",\"copy\":true}" > "${OUT_DIR}/session_save.json"

T_END=$(python3 -c "import time; print(time.perf_counter())")
TOTAL_S=$(python3 -c "print(round(${T_END} - ${T_START}, 2))")
echo "DEMO COMPLETE in ${TOTAL_S}s -> ${OUT_DIR}"
