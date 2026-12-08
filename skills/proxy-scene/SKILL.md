---
name: proxy-scene
description: Make a shot that follows a reference video in 3D/4D by measuring the reference, authoring a proxy scene fitted to the measurements (zero-model autoBlock, fit), making exact camera, timing, motion, or VFX edits there, and having a model make the pixels.
---

# A shot that follows a reference video

Use this when a shot needs 3D consistency that 2D compositing or direct I2V cannot hold: novel camera moves (orbit, crane, whip), per-subject or per-limb retiming, multi-actor paths, or 3D-interacting VFX. Color, cuts, and 2D inserts stay in normal editing or `footage-parts`, small surface changes in direct I2V.

One loop: measure the reference, author a 3D scene, render its passes, compare them with the measurements, refine, and let a model make the pixels. A measurement is a target to fit, never the result.

## 1. Measure the reference (zero external ML models)

- Inspect it (`look` with `media`, `sheet`, `facts`); the `media` index has its scene cuts.
- Camera: `look` `trackCamera: {}` (GRIC `gen=camera@1` keys per shot; `backgroundOnly: true`). Give `fov` when the lens is known.
- Horizon: `look` `proxy: {"horizon": true}` (`v`, `tiltDeg`, no roll, `suggestedGroundY`) reads the program frame: measure before the scene covers the footage.
- Subjects: a matte (white on black) from `autoBlock`'s `matteOut` or a segmentation step (`footage-parts`); motion layers from `kerf world segment` (`kerf.world.segment_video`).

## 2. Author the scene

- Built-in `gen=mesh@1` proxies (`kind=room|car|human|box|ball|cylinder`, `animation="walk"|"run"` on `human`) or any `.glb`, with `gen=camera@1` and `gen=light@1`.
- **One-shot `autoBlock`**: `look` with `proxy: {"autoBlock": {"kind": "car"|"human"|"box"|"room", "clip": "<id>", "box": [x0,y0,x1,y1], "matteOut": "guides/matte.mp4", "trustOut": "guides/trust.mp4", "addRoom": true}}` (optional `inside`/`outside`) places that proxy and fits it to the reference: horizon, silhouette track, ground lift (Projective BA), silhouette fit (Bilevel spline), edit script.
- By hand: `proxy: {"lift": {"clip": "<id>", "points": [...], "groundY": 0.55}}`.
- Models of your own: `Scene3D`/`Material` via `run`, in a `World` with lights and the tracked camera (`WorldCamera.from_track_camera`), staged with `stage_proposal()` (`look(help="python")`).

## 3. Render passes and compare (layered gates)

Accept each layer before the next (whole-frame overlap hides local errors); refine and compare again until it holds:

- **L0/L1 Camera & grounding**: check the camera solve and horizon, then run `look` with `stands` and apply its grounding `script` before refining pose.
- **No matte**: `look` `proxy: {"compare": {"reference": "<video>", "weigh": ["<clip>"], "overlay": "cmp.png"}}`: `edgePx` (lower), `bitsPerPx`, `unconstrained` (pin: floor contact, known size). `fitScene` (`reference`, `numbers: [{"clip", "params": ["x","z"]}]`) sets them; apply its `script`.
- **L2 Silhouette**: `look` `proxy: {"matte": "<matte>"}` scores IoU/Chamfer; refit with `proxy.fit`/`fitTrack` + `matte`, or `look` `fit: {"clip": "<id>", "box": [x0,y0,x1,y1], "from": "0f", "to": "24f", "keyframes": 5}` (7-DoF). A camera clip at rest (`z=0`) sees from world `z=-1.3737` (`RESTING_FOV=40°`) looking `+Z`; `z=0` is the frame plane.
- **Toric framing**: `gen=camera@1` supports `look_at=<clip> framing=ecu|closeup|mcu|medium|full|wide headroom=... frame_x=... avoid=bottom|<clip_id> geodesic=true`.
- Inspect G-buffer passes: `look` (`pass: "clay"|"depth"|"relative"|"normals"|"motion"|"ids"`) and `shows` at start/mid/end frames (margins, occlusions). Before orbit/crane, check `look` (`proxy: {"coverage": true, "focusDepth": <z>}`); if `minCovered < 0.75`, add back/side geometry so novel views never expose empty backs.

## 4. Edit cleanly in 4D

- **Frame-0 camera moves**: `look` (`direct: {"cameraPath": "orbit"|"crane"|"whip", "degrees": ..., "rise": ..., "focusDepth": ...}`) emits a `geodesic=true` `gen=camera@1` script locked to Frame 0.
- **Per-subject & per-part retiming**: key `seconds={...}`, `past_end=extrapolate|loop|hold|rest`, `parts="arms=1.6 legs=0.5 turn=0"`, and `morphs`/`morph_weight`.
- **Multi-actor avoidance**: `look` (`direct: {"separate": ["a1", "a2", ...]}`) for CBF separation with Frame 0 locked.
- **Parametric 3D VFX**: parametrize by `START`, `DURATION`, `STRENGTH` via scene queries (verify 4 settings); camera/AOV post uses `kernel.fx@1` (`depth`/`normal`/`velocity`/`ids`) on `gen=camera@1`.

## 5. Generate the pixels and pass L5 stability QC

- Complementary appearance frames: `look` (`proxy: {"refs": 4, "media": "<src>"}`) returns Frame-0-anchored `recipeArgs`.
- Multi-pass conditioning: use `guide_trust=guides/trust.mp4` with `trust_mode="spectral_rms"` or a lossless `.kpb` bundle (`render` `bundle: {"out": "assets/passes.kpb", "includeBg": true, "cleanPlate": true}` — 16-bit depth + `"bg"` + clean-plate `"mask"` when `frames >= 3`). What else a model takes is its `more` (`look()` `models`).
- Fast lookdev preview (`auto`): `make` `preview: {"prompt": "...", "still": true, "at": "0f", "bgPreserve": true}` (a short clip with `"still": false`; more flags in `help: "steps"`) runs `POST /v1/preview` inline before full `make`.
- Wire steps:
  1. `step <shot> add render <proxy-seq> {clay.mp4} size=<W>x<H> rate=<R> pass=clay`, or with `{passes.kpb}` and no `pass=` to draw the lossless bundle in the making. A step is `render`, `generate`, or `join`: the `render` tool's `bundle` is a tool argument, not a step.
  2. `step <shot> add generate model=<renderer> prompt="<appearance + edited action>" guide={clay.mp4} first=<src>@0f ref=<src>@<f1>f ... [guide_trust=guides/trust.mp4] [bg_preserve=true] [auto_lighting=true] seconds=<S> seed=<N>` (`guide={passes.kpb}` for step 1's bundle, `guide=assets/passes.kpb` for one the `render` tool wrote).
- **L5 finish & temporal stability gate**:
  - For CG/3D inserts over real footage, pair `look(matchGrade=...)` (color/tone) with `look(matchSensor=...)` (optical PSF blur/unsharp + Poisson–Gaussian film grain) so synthetic edges and clean flat regions match the camera sensor.
  - After accepting `make`, inspect the take (`media` + `sheet`, `follows`/`placed`, and `look(flicker=true)` over the shot range). If `verdict` reports `global_flicker`, `local_shimmer`, or `isolated_glitches`, tighten `color_lock`/`guide_trust` or re-roll the seed before delivering.
