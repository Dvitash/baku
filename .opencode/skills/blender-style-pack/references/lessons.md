# Style pack lessons

Read this whole file before building or extending a pack. Append before you report.

**How to add an entry**

- Newest at the bottom. Heading: `### YYYY-MM-DD · <pack, "kit" or "workflow"> · short title`.
- Three parts: **What happened** (concrete: the frame, the number, the call or tool), **Rule** (what to do from now on), **Where** (the file of this skill, the pack or the kit changed to carry it, or "not yet").
- Owner feedback goes in verbatim where short, marked as the owner's.
- If the lesson changes a rule, change the rule in `SKILL.md` or a reference in the same commit. This file is the history; the rules are the other files.
- A lesson that turns out wrong stays: add a dated line under it saying what replaced it.
- Say the machine, engine and whether the GPU was shared for every time. Tag claims as the base skill does; never upgrade a research claim to a fact.

Seeded from the packs built on 2026-12-04 to 2026-12-06 (RTX 5090, Blender 5.3.0, EEVEE on Vulkan, Cycles on OptiX).

---

### 2026-12-04 · kit · A seed hunt and 12 minutes of Cycles for 7.5 seconds

**What happened.** Before any pack existed, a desk scene with a rigid-body collapse was searched over 370 parameter sets (555 files) and rendered in Cycles at about 6 s a frame: 11 min 44 s for 7.5 s. Every pack since renders the same length in under 1.5 min, with every motion exact and re-timeable.
**Rule.** No simulation seed hunts, no sample searches. Fake events with controls and baked keys; fix the samples in the build script.
**Where.** SKILL.md rule 12; `references/costs-and-tests.md`.

### 2026-12-05 · kit · Procedural beat image textures

**What happened.** Three packs were allowed image textures, physics, Geometry Nodes and Cycles and used none: procedural shaders gave the surface detail at zero load time, recolour through one argument and animated where a baked image cannot. Builds took 0.1–0.22 s.
**Rule.** Start procedural; use an image only for a surface that cannot be faked, with its source and licence in the README.
**Where.** `references/anatomy.md` (library holds the materials).

### 2026-12-05 · kit · Simple drivers make a saved file portable

**What happened.** Headless `--factory-startup` turns Python auto-exec off; non-simple drivers then did nothing, silently. With simple drivers only, saved files rendered in plain Blender chunks and in blender-agent workers.
**Rule.** Simple expressions only; audit after every build; non-simple must be 0.
**Where.** SKILL.md rule 4; `references/controls.md`.

### 2026-12-05 · kit · Controls added late are dead controls

**What happened.** Controller properties added after the first depsgraph update were missing from the evaluated copy; drivers read 0 (lights at their pivot inside a head). Reproduced in stock 5.3.
**Rule.** All controller properties first, or tag and revalidate.
**Where.** SKILL.md rule 5; `references/pitfalls.md`.

### 2026-12-06 · kit · Style code out of shared code

**What happened.** Face adapters, lab stages, set materials and style-named modes lived in `lib/`; a new style could not plug in without editing shared code, and the generic puppet was documented as style-agnostic while supporting only two skins. Three commits moved them to `styles/<name>/` files loaded by name and renamed the modes `lit`/`band` and walk styles `plain`/`pushed` (old names deprecated).
**Rule.** Registration by name, lazy loading, no style imports or names in `lib/`.
**Where.** `references/anatomy.md` "Kit interfaces".

### 2026-12-06 · workflow · Three packs invented in one day; where the base fell short

**What happened.** One agent invented three packs from scratch (an orthographic sprung block world on EEVEE, a path-traced night look with faceless figures, a one-bit dithered picture on 3s) and made one film in each. Helped: the rig and `drive` conventions, simple drivers, `scene.validate`, `render.sequence` timing. Fell short: the generic puppet only had two skins (every new pack skinned the rig directly), base references embedded per-style specifics, the plain-Blender chunk script bypassed blender-agent and the GPU gate, the encode tool had no nearest-neighbour scale, contact sheets ignored the scene's engine, Cycles guidance was thin (device per session), zero-scale hiding had no hint, undocumented rig behaviour (hands in hips space, `sit` shift, `cog_x` clamp), and brightness flags fired on every intentional cut (231 of 420 frames in one film).
**Rule.** A pack ships its own render recipe through blender-agent; it documents its rig quirks in "Staging rules"; Cycles packs configure the device per session.
**Where.** Fixed since: contact sheets use the scene engine and the suspect-frame heuristic is gone (blender-agent ea979f1); zero scale is an info note with a hint (0f4296f); encode gained `--scale N --nearest`. This skill: `references/agent-workflow.md`, `references/pitfalls.md`.

### 2026-12-06 · one-bit pack · "1" read as "I" at strip size

**What happened.** The owner: "it misreads at strip size." A payoff screen's "1 CHANGE" read "I CHANGE" because the built-in font draws 1, I and l alike. Measured collisions per cap height (`references/controls.md`); the 1 is now drawn as geometry in the pack, 5 offered as an option, demo pixel-identical. The same bug then appeared in a second pack ("1 KB" read "I KB") and was fixed there too, mid-production, with no frame moved.
**Rule.** Count pixels; draw ambiguous glyphs in the pack, not per film; meaningful 5/8/S/B at 10 px or more.
**Where.** SKILL.md rule 9; `references/controls.md` "Text and UI".

### 2026-12-06 · sprung block pack · A variant family as one opt-in dial

**What happened.** The owner asked for three films each "darker and gorier" than the pack's pastel original. Added one dial (`grim(amount, tint)`, graded at material creation, light defaults follow, emission and accent materials exempt), practical lights on controls, and opt-in pieces and figure controls. Demo pixel-identical at 0 on 8 frames (PSNR inf). Steps targeted mean-luma bands and measured 0.60 / 0.40 / 0.20. Per-frame cost unchanged (103–126 ms at 1280x720); builds grew to 1.5–8 s with up to 1,331 objects, mostly one object per drop.
**Rule.** Variants are a dial plus opt-in pieces with identity defaults and a measured target per step; never a fork.
**Where.** SKILL.md rules 7, 8, 10; `references/controls.md` "Escalation knobs".

### 2026-12-06 · sprung block pack · Under coloured light, colour contrast goes

**What happened.** A red prop on a red-lit floor vanished; glossy materials glowed and made the darkest film's brightest frame the one full of them; point lights put hot spots on glossy floors.
**Rule.** Light the action with a pale key, keep coloured light for walls; check variant materials in the darkest step; `specular_factor = 0` on lights over glossy floors.
**Where.** `references/controls.md`.

### 2026-12-06 · workflow · Agents sleep, probe and re-read

**What happened.** Across 15 sessions (40 h): 19 % of active time in sleep/poll calls with 0 uses of `job.wait`; ~30 probe scripts for what `scene.object_inspect` returns; 0 snapshot calls; 24 % of calls reading source; 136 calls rebuilding and re-rendering a whole film for one change; 13 reinvented sheet/sequence scripts.
**Rule.** The fast path in `references/agent-workflow.md`; the README as the API index.
**Where.** SKILL.md rules 3, 13; `references/agent-workflow.md`.

### 2026-12-06 · workflow · Production agents found pack bugs and worked around them

**What happened.** Story agents hit a `ZeroDivisionError` when a motion helper keyed one control twice in a frame, hop settle keys landing inside the next hop (figure snapped to the floor mid-air), a turn control clamping silently at ±180, drops ignoring furniture, and a sequence helper writing null width/height/samples into `timing.json`. Each was worked around in the production and reported, none fixed.
**Rule.** Feed production bug reports back into the pack as a fix plus test, or as a README weakness until fixed.
**Where.** not yet (pack fixes pending); `references/costs-and-tests.md` "Tests".

### 2026-12-06 · sprung block pack · A second look family as opt-in dials, proven with digests

**What happened.** Murk (dirty, damp, airless) and grotesque (wrong figures, clotting blood) went into the diorama pack as two dials, both 0 by default, next to `grim`. `tools/build_digest.py` on three scenes gave the same digests before the first edit and after each of five commits; the whole check (KIT_INDEX, three digests, four test files) takes about 15 s (linux, RTX 5090 shared with another agent, EEVEE). The demo has no gore, so a probe scene with every gore piece once was written before the first edit; without it the change to `D.wet` would have been unproven.
**Rule.** Prove an opt-in dial with datablock digests, not pixel compares, on scenes that between them contain every piece the change touches. If the demo lacks a piece, write the probe scene first and take its digest before editing.
**Where.** `styles/diorama/README.md` (murk and grotesque rows), `styles/diorama/tests/test_murk_bpy.py` (51 checks); the gore probe is not in the kit yet.

### 2026-12-06 · kit · State that outlives a rebuild in a live session

**What happened.** In a persistent blender-agent session, a rebuild after a murky build left two World mist drivers pointing at the removed `CTRL_murk` (`health.invalid_drivers` in the `python.run_file` result and `scene.validate` both reported them), and a default build after a murky one kept the compositor effect, so the default frame came out hazy. Neither shows in a fresh `blender -b` run, which is how packs were tested until now.
**Rule.** Whatever a pack attaches outside its objects (World animation data, compositor effects, scene-level drivers) its `setup()` removes on every build. Test "B built after A in one session equals a fresh B".
**Where.** `diolib.setup` calls `clear_atmosphere`; `rig.drive()` clears a kept owner's old driver variables; checks in `test_murk_bpy.py`.

### 2026-12-06 · kit · Sizes in pixels must follow the rendered size

**What happened.** The murk's soft blur was 2.5 px, fixed at build time for 1280 wide. The 640x360 review pass was twice as soft as the final, and the first review judged a softness the final did not have.
**Rule.** A size in pixels (blur, bloom radius, line width) is driven from the render resolution and its percentage, so a half-size review pass looks like the final.
**Where.** `diolib.atmosphere` (a driver on `render.resolution_x` and `resolution_percentage`).

### 2026-12-06 · workflow · Spatial checks belong before the final

**What happened.** right-way-up's final was done at 20:51. `scene.overlaps` (exact) at 21:00 found both hands inside the desk top for a hundred frames (33 and 37 intersecting triangles at frame 445), unseen in 30 stills and three review passes. Cost: two builds, a re-render of frames 346 to 470 (10.6 s) and a splice. The other story ran the same check in its second review and found a file passing through a head before its final.
**Rule.** Run `scene.overlaps` exact on the contact frames (figure against furniture, held props against heads) in the same step as `scene.validate`, before the first sequence render. If a late fix only changes the tail of a film, render from the last cut before the change and compare a few frames before the change with the old ones to prove the splice (here 98 dB or better).
**Where.** The pack's README (staging rules) and the production template's `render.md` and loop in the kit that holds the pack; this skill's `references/agent-workflow.md` not yet.

### 2026-12-06 · workflow · A low-key look stays readable by lighting the action

**What happened.** Two films in a dirty, hazy, low-contrast look measured a mean luma a little over half of their pack's default and twice that of its darkest look, and still read in strip tiles 384 px wide. Four things did it: the depth haze starts behind the subject; the action has its own pale key; the faces are turned down from the look's full surface detail (at the full amount a face was noise at that size); and one small thing that had to be seen, a falling drop, got a bright material outside the grade, because the look's graded wet material went near-black at that size.
**Rule.** A low-key look gets its readability from lighting the action, not from overall brightness. Reduce surface detail until it reads at the smallest delivery size. Small elements that must be seen stay out of heavy grading.
**Where.** The pack's own README (its numbers, dial values and staging notes live there, not here).
