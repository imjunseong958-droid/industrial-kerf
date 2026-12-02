---
name: proxy-scene
description: Edit an existing video in 3D/4D by reconstructing a verified proxy scene, making exact camera, timing, motion, or VFX edits there, and re-rendering photorealistically.
---

# Video editing via a verified 4D proxy scene

Use this workflow when an edit needs 3D consistency that 2D compositing or direct I2V cannot hold: novel camera moves (orbit, crane, whip), per-subject or per-limb retiming, multi-actor path edits, or 3D-interacting VFX. For color, cuts, or 2D inserts stay in normal editing or `footage-parts`; for small text-only surface changes use direct I2V.

## 1. Block a coarse 3D proxy directly from the footage (zero external 3D models required)

- Inspect the source footage first (`look` with `media`, `sheet`, and `facts`).
- **One-shot zero-model auto-block (preferred starting point)**: call `look` with `proxy: {"autoBlock": {"kind": "car"|"human"|"box", "clip": "<id>", "box": [x0, y0, x1, y1], "matteOut": "guides/matte.mp4", "trustOut": "guides/trust.mp4", "addRoom": true}}` (optional `"inside": [[cx, cy], ...]` and `"outside": [[bx, by], ...]` hints remain supported when disambiguating overlapping subjects, while box-only calls now use shadow-invariant opponent-color GrabCut + automatic Bhattacharyya occlusion recovery). With zero external ML models, this estimates the projective horizon (`horizon`), tracks the moving silhouette via GraphCut/optical flow, writes `matte.mp4` and `trust.mp4`, lifts a smooth 3D trajectory via Anisotropic Projective Bundle Adjustment, refines the moving 3D spline via Bilevel silhouette fitting, and returns a ready-to-run edit script.
- Solve the original camera when it moves: `look` with `track: {"camera": true}` (or estimate horizon/tilt on any frame via `look` with `proxy: {"horizon": true}`, or import external extrinsics via `look` with `mesh: {"clip": "<set>", "from": "<cam.json>", "fits": "<media>"}`).
- Or block manually with built-in 1-line 3D proxies on `gen=mesh@1`: `kind=room` (floor + ceiling + 3 walls for >90% novel-view coverage), `kind=car` (chassis + cabin + 4 wheels), `kind=human` (`animation="walk"|"run"` procedural bipedal puppet with `parts="arms=... legs=..."`), plus `box`/`ball`/`cylinder`, or a rigged `.glb` (`look` with `mesh` reports `bones`, `morphTargets`, and `motionHealth`). For manual 2D→3D lifting, track foot/wheel points via `look` (`track`) and call `look` with `proxy: {"lift": {"clip": "<id>", "points": [...], "groundY": 0.55}}`.
- **Custom procedural 3D / Smooth-CSG SDF / posed humanoid rigs (zero external models, built-in `synth` tool)**: whenever the scene needs custom props, furniture, architectural details, arches, stairs/terrain, or custom human poses (sitting, crouching, waving, reaching, animated joints) beyond the 6 built-in `kind=` shapes, call `synth` directly with declarative `parts` (`box` with `bevel`, `sphere`, `cylinder`, `capsule`, `torus`, `extrude`, `lathe`, `loft`, `heightfield`, Smooth-CSG `sdf`, raw `mesh`, or 17-joint skinned `humanoid`), gauge-invariant `contact` (`on`/`against`), and projective `place: {"box": [x0,y0,x1,y1], "groundY": ...}` to compile a `.glb` inside the project and emit a ready-to-run `edit` script.

## 2. Verify and numerically fit the proxy before editing

Do not burn turns nudging 3D coordinates by eye. Place roughly, then verify and solve mechanically:

- Grounding & contacts: `look` with `stands` and run its `script` to fix floating, sunk, or intersecting clips.
- Silhouette alignment & Bilevel / Reynolds-Transport Adjoint fit: `look` with `proxy: {"matte": "<matte>", "clips": ["<subject>"]}` to measure `meanIou` and `chamfer`. If `meanIou < 0.75`, run `look` with `proxy: {"fit": "<subject>", "matte": "<matte>"}` (static 5-DoF) or `proxy: {"fitTrack": "<subject>", "matte": "<matte>", "knots": 3}` (moving 3D spline), or call `synth` with `fit: {"clip": "<subject>", "matte": "<matte>", "allowTiltRoll": true}` (fast 7-DoF Reynolds-Transport boundary-integral adjoint fit including pitch/roll) or `fitPose: {"matte": "<matte>", "out": "assets/actor_posed.glb"}` (20-DoF articulated humanoid pose fit directly from a matte, zero external pose models) and apply the returned script.
- Novel-view 3D set coverage: before adding a camera orbit or crane, run `look` with `proxy: {"coverage": true, "focusDepth": <z>}`. If `minCovered < 0.75` on the direction you plan to move, add back/side geometry so the renderer does not see empty voids.

## 3. Edit cleanly in 4D

- **Camera moves (Frame-0 anchored)**: `look` with `direct: {"cameraPath": "orbit"|"crane"|"whip", "degrees": ..., "rise": ..., "focusDepth": ...}` emits a `geodesic=true` `gen=camera@1` script whose Frame 0 matches the original camera identically so `first=footage.mp4@0f` holds without a jump.
- **Per-subject & per-part retiming**: key `seconds={...}` on `gen=mesh@1`, set `past_end=extrapolate|loop|hold|rest` when motion extends past the source clip, and set `parts="arms=1.6 legs=0.5 turn=0"` for independent body-part clocks (foot-grounded root lifting keeps feet planted). Drive expressions with `morphs="smile=0.8"` and `morph_weight={...}`.
- **Multi-actor collision avoidance**: after retiming multiple walkers independently, run `look` with `direct: {"separate": ["a1", "a2", ...]}` to resolve path crossings via Control Barrier Function (CBF) avoidance while keeping Frame 0 locked.
- **Parametric 3D VFX**: keep VFX scripts parametrized by `START`, `DURATION`, and `STRENGTH`, reading scene geometry through read-only queries (never hardcoded frame numbers). Verify new VFX at 4 settings (`default`, `START+delta`, `STRENGTH=0.5`, both) before rendering.

## 4. Select multi-view references and render

- Pick complementary appearance frames automatically: `look` with `proxy: {"refs": 4, "media": "<source-media>"}` runs submodular coverage selection anchored at Frame 0 and returns `recipeArgs` (`first=<src>@0f ref=<src>@...`).
- Optional precision map: `autoBlock` writes `guides/trust.mp4` directly (or generate it via `look` with `proxy: {"matte": "<matte>", "clips": ["<subject>"], "trustOut": "guides/trust.mp4"}`). On `wan-vace`, pass `trust_mode="spectral_rms"` (2D spatial LF/HF residual split + RMS energy conservation) or `"latent"` to preserve Frame 0 while sharpening photorealistic background & subject detail.
- Fast interactive previews before final full-res render: `kerf-gen`'s `POST /v1/preview` caches unchanged prompt/Frame-0/reference VAE latents, warm-starts small proxy edits via Continuation Homotopy (`warm_start=true`), and supports zero-muxing `.jpg` contact strips and opt-in sub-second surrogate decoding (`decode="surrogate"`).
- Wire the shot steps:
  1. `step <shot> add render <proxy-seq> {clay.mp4} size=<W>x<H> rate=<R> pass=clay` (add `pass=depth` / `pass=ids` / `pass=normals` if the renderer reads them).
  2. `step <shot> add generate model=<renderer> prompt="<appearance + edited action>" guide={clay.mp4} first=<src>@0f ref=<src>@<f1>f ... [guide_trust=guides/trust.mp4] seconds=<S> seed=<N>`
- Run `make` once the edit is accepted, then inspect the rendered take (`look` with `media` + `sheet`, and `follows`/`placed` if a depth readback is available).
