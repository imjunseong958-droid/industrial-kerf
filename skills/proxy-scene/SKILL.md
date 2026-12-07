---
name: proxy-scene
description: Edit an existing video in 3D/4D by reconstructing a verified proxy scene (zero-model autoBlock), making exact camera, timing, motion, or VFX edits there, and re-rendering photorealistically.
---

# Video editing via a verified 4D proxy scene

Use this workflow when an edit needs 3D consistency that 2D compositing or direct I2V cannot hold: novel camera moves (orbit, crane, whip), per-subject or per-limb retiming, multi-actor path edits, or 3D-interacting VFX. For color, cuts, or 2D inserts stay in normal editing or `footage-parts`; for small surface changes use direct I2V.

## 1. Block a 3D proxy directly from footage (zero external ML models)

- Inspect footage first (`look` with `media`, `sheet`, `facts`).
- **One-shot `autoBlock`**: call `look` with `proxy: {"autoBlock": {"kind": "car"|"human"|"box"|"room", "clip": "<id>", "box": [x0,y0,x1,y1], "matteOut": "guides/matte.mp4", "trustOut": "guides/trust.mp4", "addRoom": true}}` (optional `inside`/`outside` hints). Estimates horizon, tracks silhouette, writes `matte.mp4` + `trust.mp4`, lifts 3D trajectory via Projective BA + Bilevel spline fit, and returns an edit script.
- Solve a moving camera with `look` (`trackCamera: {}` — GRIC SO(3)/SE(3) VO emitting `gen=camera@1` keyframes; `backgroundOnly: true`, optional `excludeBox`/`fov`/`from`/`to`), estimate horizon (`look` `proxy: {"horizon": true}`), or import extrinsics (`look` `mesh: {"clip": "<set>", "from": "<cam.json>", "fits": "<media>"}`).
- Built-in `gen=mesh@1` proxies: `kind=room`, `car`, `human` (`animation="walk"|"run"`, `parts="arms=... legs=..."`), `box`/`ball`/`cylinder`, or any `.glb`. Manual lift: `look` (`proxy: {"lift": {"clip": "<id>", "points": [...], "groundY": 0.55}}`).
- **Procedural 3D `.glb` & 4D world reconstruction (`sdk/python/kerf`)**: author custom procedural PBR `.glb` assets (`Scene3D`, `Material`) or topology-agnostic footage-reconstructed 4D worlds with harmonic cages & SH lighting (`World.from_video` / `World.from_frames` → `kerf world build`) via the `run` tool (`run(script=...)`; `kerf run script.py` in a terminal) and stage non-destructively with `stage_proposal()` (`look(help="python")`).

## 2. Verify and numerically fit before editing (layered gates)

Accept each layer before advancing to the next (whole-frame overlap hides local errors):

- **L0/L1 Camera & grounding**: verify horizon/camera solve, then run `look` with `stands` and apply its grounding `script` before refining pose.
- **L2 Silhouette & coverage**: call `look` with `fit: {"clip": "<id>", "box": [x0,y0,x1,y1], "from": "0f", "to": "24f", "keyframes": 5}` (or `"matte": "<matte>"`) for 7-DoF Euler-Lagrange trajectory fitting (`box`/`ball`/`cylinder`/`car`/`human`/`.glb`). Camera rests at `z=-1.3737` (`RESTING_FOV=40°`) looking `+Z` (`z=0` is the frame plane).
- **Toric framing**: `gen=camera@1` supports `look_at=<clip> framing=ecu|closeup|mcu|medium|full|wide headroom=... frame_x=... avoid=bottom|<clip_id> geodesic=true`.
- Inspect G-buffer passes: `look` (`pass: "clay"|"depth"|"relative"|"normals"|"motion"|"ids"`) and `shows` at start/mid/end frames (check frame margins and occlusions). Before orbit/crane, check `look` (`proxy: {"coverage": true, "focusDepth": <z>}`); if `minCovered < 0.75`, add back/side geometry so novel views never expose empty backs.

## 3. Edit cleanly in 4D

- **Frame-0 camera moves**: `look` (`direct: {"cameraPath": "orbit"|"crane"|"whip", "degrees": ..., "rise": ..., "focusDepth": ...}`) emits a `geodesic=true` `gen=camera@1` script locked to Frame 0.
- **Per-subject & per-part retiming**: key `seconds={...}`, `past_end=extrapolate|loop|hold|rest`, `parts="arms=1.6 legs=0.5 turn=0"`, and `morphs`/`morph_weight`.
- **Multi-actor avoidance**: `look` (`direct: {"separate": ["a1", "a2", ...]}`) for CBF separation with Frame 0 locked.
- **Parametric 3D VFX**: parametrize by `START`, `DURATION`, `STRENGTH` via scene queries; verify at 4 settings (`default`, `START+delta`, `STRENGTH=0.5`, both). Optical and scene-aware post effects run via `kernel.fx@1` (`op=map|blur|unsharp|bloom|bokeh|sdf_outline`, `stdlib`, or inline `code`), reading 3D scene `depth`, `normal`, `velocity`, and `ids` AOVs directly on `gen=camera@1`.

## 4. Select multi-view references, render, and pass L5 stability QC

- Complementary appearance frames: `look` (`proxy: {"refs": 4, "media": "<src>"}`) returns Frame-0-anchored `recipeArgs`.
- Multi-pass conditioning: use `guide_trust=guides/trust.mp4` with `trust_mode="spectral_rms"` or a lossless `.kpb` bundle (`render` `bundle: {"out": "assets/passes.kpb", "includeBg": true, "cleanPlate": true}` — 16-bit depth + `"bg"` + clean-plate `"mask"` when `frames >= 3`). `wan-vace` accepts `guide=assets/passes.kpb` with `bg_preserve`, `auto_lighting`, `window_frames`, `color_lock`, DriveBlox `memory_bank`/`memory_strength`, and 4D λ-control (`edit_lambda`, `region_lambdas="#rrggbb=0.8"`, `checkpoint_steps="8,16"`, `fork_branch`, `reentry_step`, `code_only`).
- Fast lookdev preview (`auto`): `make` `preview: {"prompt": "...", "still": true, "at": "0f", "bgPreserve": true}` (or `"still": false, "seconds": 0.5, "cleanPlate": true, "decode": "vae"|"surrogate"` plus λ/checkpoint/memory flags) runs `POST /v1/preview` inline before full `make`.
- Wire steps:
  1. `step <shot> add render <proxy-seq> {clay.mp4} size=<W>x<H> rate=<R> pass=clay`, or with `{passes.kpb}` and no `pass=` to draw the lossless bundle in the making. A step is `render`, `generate`, or `join`: the `render` tool's `bundle` is a tool argument, not a step.
  2. `step <shot> add generate model=<renderer> prompt="<appearance + edited action>" guide={clay.mp4} first=<src>@0f ref=<src>@<f1>f ... [guide_trust=guides/trust.mp4] [bg_preserve=true] [auto_lighting=true] seconds=<S> seed=<N>` (`guide={passes.kpb}` for step 1's bundle, `guide=assets/passes.kpb` for one the `render` tool wrote).
- **L5 finish & temporal stability gate**:
  - For CG/3D inserts over real footage, pair `look(matchGrade=...)` (color/tone) with `look(matchSensor=...)` (optical PSF blur/unsharp + Poisson–Gaussian film grain) so synthetic edges and clean flat regions match the camera sensor.
  - After accepting `make`, inspect the take (`media` + `sheet`, `follows`/`placed`, and `look(flicker=true)` over the shot range). If `verdict` reports `global_flicker`, `local_shimmer`, or `isolated_glitches`, tighten `color_lock`/`guide_trust` or re-roll the seed before delivering.
