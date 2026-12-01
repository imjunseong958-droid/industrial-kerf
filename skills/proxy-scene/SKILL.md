---
name: proxy-scene
description: Edit an existing video in 3D/4D by reconstructing a verified proxy scene, making exact camera, timing, motion, or VFX edits there, and re-rendering photorealistically.
---

# Video editing via a verified 4D proxy scene

Use this workflow when an edit needs 3D consistency that 2D compositing or direct I2V cannot hold: novel camera moves (orbit, crane, whip), per-subject or per-limb retiming, multi-actor path edits, or 3D-interacting VFX. For color, cuts, or 2D inserts stay in normal editing or `footage-parts`; for small text-only surface changes use direct I2V.

## 1. Block a coarse 3D proxy directly from the footage (zero external 3D models required)

- Inspect the source footage first (`look` with `media`, `sheet`, and `facts`).
- Solve the original camera when it moves: `look` with `track: {"camera": true}` (or import external extrinsics via `look` with `mesh: {"clip": "<set>", "from": "<cam.json>", "fits": "<media>"}`).
- Build a lightweight coarse 3D proxy in the renderer model's `size` and `<= seconds` — the neural renderer takes photorealistic texture and fine silhouette from `first=<src>@0f` and `ref=`, so coarse 3D layout + motion + occlusion order is enough:
  - Use built-in 1-line 3D proxies on `gen=mesh@1`: `kind=room` (floor + ceiling + 3 walls for >90% novel-view coverage), `kind=car` (chassis + cabin + 4 wheels), `kind=human` (`animation="walk"|"run"` procedural bipedal puppet with `parts="arms=... legs=..."`), plus `box`/`ball`/`cylinder`, or a rigged `.glb` (`look` with `mesh` reports `bones`, `morphTargets`, and `motionHealth`: `maxBoneLengthDriftPct`, `maxJointAccel`).
  - Lift moving 2D subjects to 3D ground trajectories with zero ML models: track the foot/wheel contact points via `look` (`track`), then call `look` with `proxy: {"lift": {"clip": "<id>", "points": [...], "groundY": 0.55}}` (anisotropic projective Gauss-Newton smoother) and apply the emitted `set` script.

## 2. Verify and numerically fit the proxy before editing

Do not burn turns nudging 3D coordinates by eye. Place roughly, then verify and solve mechanically:

- Grounding & contacts: `look` with `stands` and run its `script` to fix floating, sunk, or intersecting clips.
- Silhouette alignment & Bilevel fit: `look` with `proxy: {"matte": "<matte>", "clips": ["<subject>"]}` to measure `meanIou` and `chamfer`. If `meanIou < 0.75`, run `look` with `proxy: {"fit": "<subject>", "matte": "<matte>"}` (static pose) or `proxy: {"fitTrack": "<subject>", "matte": "<matte>", "knots": 3}` (moving 3D spline) and apply the returned `set` script.
- Novel-view 3D set coverage: before adding a camera orbit or crane, run `look` with `proxy: {"coverage": true, "focusDepth": <z>}`. If `minCovered < 0.75` on the direction you plan to move, add back/side geometry so the renderer does not see empty voids.

## 3. Edit cleanly in 4D

- **Camera moves (Frame-0 anchored)**: `look` with `direct: {"cameraPath": "orbit"|"crane"|"whip", "degrees": ..., "rise": ..., "focusDepth": ...}` emits a `geodesic=true` `gen=camera@1` script whose Frame 0 matches the original camera identically so `first=footage.mp4@0f` holds without a jump.
- **Per-subject & per-part retiming**: key `seconds={...}` on `gen=mesh@1`, set `past_end=extrapolate|loop|hold|rest` when motion extends past the source clip, and set `parts="arms=1.6 legs=0.5 turn=0"` for independent body-part clocks (foot-grounded root lifting keeps feet planted). Drive expressions with `morphs="smile=0.8"` and `morph_weight={...}`.
- **Multi-actor collision avoidance**: after retiming multiple walkers independently, run `look` with `direct: {"separate": ["a1", "a2", ...]}` to resolve path crossings via Control Barrier Function (CBF) avoidance while keeping Frame 0 locked.
- **Parametric 3D VFX**: keep VFX scripts parametrized by `START`, `DURATION`, and `STRENGTH`, reading scene geometry through read-only queries (never hardcoded frame numbers). Verify new VFX at 4 settings (`default`, `START+delta`, `STRENGTH=0.5`, both) before rendering.

## 4. Select multi-view references and render

- Pick complementary appearance frames automatically: `look` with `proxy: {"refs": 4, "media": "<source-media>"}` runs submodular coverage selection anchored at Frame 0 and returns `recipeArgs` (`first=<src>@0f ref=<src>@...`).
- Optional precision map: for coarse proxies, `look` with `proxy: {"matte": "<matte>", "clips": ["<subject>"], "trustOut": "guides/trust.mp4"}` writes a per-pixel `guide_trust` map (`255` confirmed subject, `150` boundary band, `96` rough background).
- Wire the shot steps:
  1. `step <shot> add render <proxy-seq> {clay.mp4} size=<W>x<H> rate=<R> pass=clay` (add `pass=depth` / `pass=ids` / `pass=normals` if the renderer reads them).
  2. `step <shot> add generate model=<renderer> prompt="<appearance + edited action>" guide={clay.mp4} first=<src>@0f ref=<src>@<f1>f ... [guide_trust=guides/trust.mp4] seconds=<S> seed=<N>`
- Run `make` once the edit is accepted, then inspect the rendered take (`look` with `media` + `sheet`, and `follows`/`placed` if a depth readback is available).
