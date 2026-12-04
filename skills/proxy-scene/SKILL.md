---
name: proxy-scene
description: Edit an existing video in 3D/4D by reconstructing a verified proxy scene (zero-model autoBlock), making exact camera, timing, motion, or VFX edits there, and re-rendering photorealistically.
---

# Video editing via a verified 4D proxy scene

Use this workflow when an edit needs 3D consistency that 2D compositing or direct I2V cannot hold: novel camera moves (orbit, crane, whip), per-subject or per-limb retiming, multi-actor path edits, or 3D-interacting VFX. For color, cuts, or 2D inserts stay in normal editing or `footage-parts`; for small surface changes use direct I2V.

## 1. Block a 3D proxy directly from footage (zero external ML models)

- Inspect footage first (`look` with `media`, `sheet`, `facts`).
- **One-shot zero-model `autoBlock`**: call `look` with `proxy: {"autoBlock": {"kind": "car"|"human"|"box", "clip": "<id>", "box": [x0,y0,x1,y1], "matteOut": "guides/matte.mp4", "trustOut": "guides/trust.mp4", "addRoom": true}}` (optional `inside`/`outside` hints; box-only uses shadow-invariant GrabCut + Bhattacharyya occlusion recovery). Estimates horizon, tracks silhouette, writes `matte.mp4` + `trust.mp4`, lifts 3D trajectory via Projective BA, runs Bilevel spline fit, and returns an edit script.
- Solve a moving camera with `synth` (`trackCamera: {}` — zero-model GRIC SO(3)/SE(3) visual odometry emitting `gen=camera@1` keyframes; strips 3D overlays automatically on real footage via `backgroundOnly: true`, optional `excludeBox` / `fov` / `from` / `to`), estimate horizon (`look` `proxy: {"horizon": true}`), or import extrinsics (`look` `mesh: {"clip": "<set>", "from": "<cam.json>", "fits": "<media>"}`).
- Built-in 1-line proxies on `gen=mesh@1`: `kind=room`, `car`, `human` (`animation="walk"|"run"`, `parts="arms=... legs=..."`), `box`/`ball`/`cylinder`, or a rigged `.glb`. For manual lifting, track foot/wheel points and call `look` (`proxy: {"lift": {"clip": "<id>", "points": [...], "groundY": 0.55}}`).
- **Custom procedural 3D / Smooth-CSG SDF / articulated rigs (built-in `synth` tool)**: for props, animals, robots, arches, stairs/terrain, or posed rigs, call `synth` with `parts` (`box`/`bevel`, `sphere`, `cylinder`, `capsule`, `torus`, `extrude`, `lathe`, `loft`, `heightfield`, `sdf`, `mesh`, 17-joint `humanoid`, or universal `skeleton` with `template: "quadruped"|"arm"` or custom `bones`), gauge-invariant `contact` (`on`/`against`), and projective `place: {"box": [...], "groundY": ...}` to compile a `.glb` and emit an `edit` script.

## 2. Verify and numerically fit before editing

Do not burn turns nudging 3D coordinates by eye. Place roughly, then solve mechanically:

- Grounding & contacts: `look` with `stands` and run its `script`.
- Silhouette & 4D adjoint fit: call `synth` with `fit: {"clip": "<id>", "box": [x0,y0,x1,y1], "from": "0f", "to": "24f", "keyframes": 5}` (or `"matte": "<matte>"`) for gauge-fixed 7-DoF 4D Euler-Lagrange trajectory fitting, or `fitPose: {"box": [x0,y0,x1,y1], "template": "humanoid"|"quadruped"|"arm", "from": "0f", "to": "24f", "keyframes": 5, "out": "assets/actor.glb"}` (or custom `bones`) for universal $N$-DoF articulated fitting (auto-handles bottom-cropped medium shots, static-camera motion carving, multi-yaw heading, and exports animated `"Action"` `.glb`). Note: Kerf's camera sits at `z=0` looking toward `+Z`.
- Inspect G-buffer passes visually before rendering: `look` with `at` or `sheet` and `pass: "clay"|"depth"|"relative"|"normals"|"motion"|"ids"`.
- Novel-view coverage: before an orbit/crane, run `look` (`proxy: {"coverage": true, "focusDepth": <z>}`); if `minCovered < 0.75`, add back/side geometry.

## 3. Edit cleanly in 4D

- **Frame-0 camera moves**: `look` (`direct: {"cameraPath": "orbit"|"crane"|"whip", "degrees": ..., "rise": ..., "focusDepth": ...}`) emits a `geodesic=true` `gen=camera@1` script anchored identically to Frame 0.
- **Per-subject & per-part retiming**: key `seconds={...}`, set `past_end=extrapolate|loop|hold|rest`, `parts="arms=1.6 legs=0.5 turn=0"`, and `morphs`/`morph_weight`.
- **Multi-actor avoidance**: run `look` (`direct: {"separate": ["a1", "a2", ...]}`) for CBF collision avoidance with Frame 0 locked.
- **Parametric 3D VFX**: parametrize by `START`, `DURATION`, `STRENGTH` via scene queries; verify at 4 settings (`default`, `START+delta`, `STRENGTH=0.5`, both).

## 4. Select multi-view references and render

- Pick complementary appearance frames: `look` (`proxy: {"refs": 4, "media": "<src>"}`) returns Frame-0-anchored `recipeArgs`.
- Precision & multi-pass conditioning: pass `guide_trust=guides/trust.mp4` with `trust_mode="spectral_rms"` and either dense passes or a single-batch lossless `.kpb` bundle (`synth` with `bundle: {"out": "assets/passes.kpb", "includeBg": true, "cleanPlate": true}` — 16-bit depth + untouched `"bg"` + PGL(3) clean-plate erasure `"mask"` when `frames >= 3`, zero FFmpeg). In `wan-vace` `generate` steps, pass `guide=assets/passes.kpb` (or `guide_bundle=assets/passes.kpb`) with optional `bg_preserve=true`, `auto_lighting=true`, `window_frames=81`, `color_lock=true`.
- Fast lookdev preview (`auto` permissions): call `synth` with `preview: {"prompt": "...", "still": true, "at": "0f", "bgPreserve": true}` (or `"still": false, "seconds": 0.5, "cleanPlate": true, "decode": "vae"|"surrogate"`) to run synchronous `POST /v1/preview` with cached homotopy warm-start and inspect the returned preview frame(s) inline before committing to a full `make`.
- Wire steps:
  1. `step <shot> add render <proxy-seq> {clay.mp4} size=<W>x<H> rate=<R> pass=clay` (plus `depth`/`normals`/`ids`/`motion` if read, or use `synth.bundle` `.kpb` directly).
  2. `step <shot> add generate model=<renderer> prompt="<appearance + edited action>" guide={clay.mp4} first=<src>@0f ref=<src>@<f1>f ... [guide_trust=guides/trust.mp4] [bg_preserve=true] [auto_lighting=true] seconds=<S> seed=<N>`
- Run `make` after accepting, then inspect the take (`media` + `sheet`, and `follows`/`placed` if available).
