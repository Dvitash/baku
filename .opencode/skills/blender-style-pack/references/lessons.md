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
