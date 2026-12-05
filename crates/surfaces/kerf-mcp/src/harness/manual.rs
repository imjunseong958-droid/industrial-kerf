//! On-demand topic manuals for `look(help="<topic>")` and MCP resources (`kerf://manual/<topic>`).
//!
//! Moving observation-space glossaries and deep workflow guides out of the Turn-0
//! tool input schemas keeps the cached Turn-0 prefix compact while preserving every
//! detail on demand with zero cache invalidation.

use kerf_lang::reference;
use kerf_model::Catalog;
use serde_json::{json, Value};

/// One static on-demand manual entry.
pub(crate) struct Topic {
    pub(crate) name: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) body: &'static str,
}

/// Every static topic available via `look(help="<name>")` or `kerf://manual/<name>`.
/// (`"reference"` is also served dynamically from `kerf_lang::reference`.)
pub(crate) const TOPICS: &[Topic] = &[
    Topic {
        name: "cuts",
        summary: "Sound cuts, speech joins, pauses, repeats, restarts, and `snap=pause` report fields.",
        body: "\
# `look(cuts=true | {\"pauses\": <seconds>})`

Measures how every audio cut sits in each media's own sound levels (0.01 s windows) and transcripts:
- `summary`: counts of `quiet` (in a pause), `low` (breath/decay), `sound` (speech-level sound), `inWords` (cut inside a transcribed word), `tight` (quiet but within 0.05 s of clip sound), `faded` (under a transition), `fadesInSound` (transition plays past a quiet cut into speech-level sound; listed with `fade.seconds` and `fade.level`), `notMeasured`, `tookMore`, and `air` (`least` and `median` quiet in seconds).
- `cuts`: up to 40 unclean cuts (`cutsNotListed` for overflow): `clip`, `end`, `at` (sequence), `source` (media), `before`/`after` dBFS, and `word`.
- `media`: speech and pause dBFS thresholds per media.
- `joins`: where sound crosses between footage stretches: `plays` (words either side with `‖` at cut), `took` (`tookSeconds`), or `replays`. `tookMore` flags joins that cut a restart plus 1–2 extra unmatched words (`out`, `in`) — read `plays` as a sentence.
- With a transcript: `pauses` (waits ≥ 0.75 s unless `{\"pauses\": <seconds>}`, min 0.3 s), `repeats` (doubled words/phrases), and `restarts` (`said`, `between`, `again`), each with `cutTo` when straddling a cut.
- Editing helpers: trim/split with `snap=pause`, shorten a pause with `extract <clip> pause=\"…\" leave=<dur>`, remove repeats/restarts with `extract <clip> said=\"…\"`.",
    },
    Topic {
        name: "eye",
        summary: "Eye-trace across video cuts between shots with guides (`guide`, `take`, `jump`, `reversed`).",
        body: "\
# `look(eye=true | {\"subjects\": {\"<media>\": \"<clip>\"}})`

Reads where the subject sits either side of every video cut between shots that have guide render steps (`render <sequence> …`):
- `summary`: `cuts`, `read`, `held` (subject jumps < 0.1 frame height), `jumps`, `reversed`, `takes`, `notMeasured`.
- `cuts`: each cut (`at`, `from`, `to`, `on` subject clip, optional `transition` and `under` tracks above).
- `guide`: read from the two guides' `ids` passes with nothing made: `out` and `in` boxes `[left, top, right, bottom]` in program frame shares, `jump` (frame heights), `across`/`down` (+right/+down), `size` ratio (>1 larger), `going` (`left`|`right`|`still`), `reversed: true` on opposite motion.
- `take`: same boxes/metrics measured in the generated take frames when both shots have files. If `guide` jumps unintentionally, fix the guide before paying for a take; if `guide` holds and `take` drifts, regenerate or pick another take.
- Use `from`/`to` to narrow long sequences (at most 64 cuts per call; `unread` counts the rest).",
    },
    Topic {
        name: "scopes",
        summary: "Luma/RGB/zones/histogram/vectorscope/HDR numeric color readings and `before` comparisons.",
        body: "\
# `look(scopes=true, at=[...])` (or `edit(scopes=[...])`)

Numeric video scope readings at program positions (8-bit SDR or PQ/HLG BT.2020 HDR):
- `luma`, `red`, `green`, `blue`: `min`, `mean`, `max` in percent.
- `clipped`: sample shares at `black` and `white` as `[R, G, B]`.
- `zones`: shares in `shadows` (<25% luma), `midtones`, and `highlights` (>75%).
- `histogram`: 16 even luma bands, darkest first.
- `chroma`: `castHueDeg`, `castMagnitude` (vectorscope vector in %), `saturation`, `onSkinLine` (share near skin tone line). Vectorscope angles from +Cb: magenta 50, red 103, skin 123, yellow 175, green 230, cyan 283, blue 355.
- `peaks`: densest colors (`hueDeg`, `magnitude`, `share`).
- `hdr` (HDR sequences): `peakNits`, `meanNits`, `overWhite`, `outsideBt709`, `referenceWhite`.
- With `proposal` (or `edit.scopes`), each reading includes `before` so one call compares pre- and post-grade numbers.",
    },
    Topic {
        name: "shows",
        summary: "Frame visibility, bounding boxes, occlusion (`hidden`/`by`), and edge clipping (`shows`).",
        body: "\
# `look(shows=true, at=[...])`

Reads what actually appears on rendered frames from the `ids` pass (lowest track up):
- Per clip: `box` `[left, top, right, bottom]` in frame shares (absent if off-frame), `area` (unoccluded frame share), `shows` (visible frame share), `hidden` (occluded share), `by` (occluders, largest first), `edges` (frame edges touched), `opacity` (when < 1).
- `empty`: share of the frame covered by no clip.
- Watch for: a floor appearing in `by` of an object standing on it, a subject with no `box`, or an unintended edge clip.
- `unread`: clips omitted when exceeding per-frame clip/ID color limits.",
    },
    Topic {
        name: "stands",
        summary: "3D floor contact, floating/sunk/interpenetrating checks, and auto-grounding `script`.",
        body: "\
# `look(stands=true[, at=[...]])`

Measures 3D clip contacts directly in scene geometry (units: frame heights, +Y down) with nothing rendered:
- `ground`: largest lowest clip with nothing underneath.
- `clips` (lowest track up): `on` (supporting clip). Resting clips list `slope` (deg) and `gap`.
- Non-resting runs (`frames: [first, last]`): `floats` (distance above floor), `sunk` (depth below surface + `share` of feet), or `air: true` (`over`/`up`), plus `worst` frame.
- `script`: ready-to-run `set <clip> y=…` grounding line (`cannot` if unsolvable). Run with `edit` and re-check because stacked objects do not move automatically.
- `through`: edge interpenetrations with other clips (`deep`, `share`, `frames`).
- `notMeasured`: mesh-into-mesh detail, round silhouettes inside boxes, alpha/masked/2D clips, cameras/lights/nulls/signals.",
    },
    Topic {
        name: "track",
        summary: "Zero-model point tracking, planar corner pinning, object rotoscoping, and 3D camera solve.",
        body: "\
# `look(track={...}, from=..., to=...)`

Four zero-model visual trackers over `from`–`to`:
1. **Point**: `{\"x\": 0.5, \"y\": 0.4, \"clip\": \"n1\"}` — follows a textured corner; with `clip`, returns a `set` script for x/y keyframes (`lostAt` if lost). Parent overlays to a `gen=null@1`.
2. **Planar surface**: `{\"corners\": [[ul],[ur],[lr],[ll]], \"clip\": \"c2\"}` — tracks a flat screen/sign; returns animated corners, `outline` mask keyframes, and with `clip` a 3D surface placement script.
3. **Deforming object roto**: `{\"inside\": [[x,y],...], \"outside\": [...], \"box\": [l,t,r,b], \"clip\": \"c1\"}` — returns animated mask `outline` (3rd value per corner = edge softness) or `script` (`mask c add object points=...`). For crowded scenes, prefer a segmentation model step (`generate model=<matte>`).
4. **3D camera solve**: `{\"camera\": true, \"fov\": 40, \"clip\": \"cam1\"}` — solves moving camera through a static scene (hide moving overlays first); returns `gen=camera@1` `script`, reprojection `fit` (`error`, `worst`, `agreeing`; <1 px holds, >2 px slides), `fov`, `points`, `solved`/`reason`/`lensKnown`.",
    },
    Topic {
        name: "mesh",
        summary: "glTF inspection, embedded/external camera extraction, multi-mesh alignment, and scale fitting.",
        body: "\
# `look(mesh={\"clip\": \"<id>\", ...})`

Inspects a `gen=mesh@1` clip's glTF file and extracts cameras or aligns reconstructed sets:
- Basic: returns `triangles`, `size` (at `height=1`), `animations` (`name`, `number`, `seconds`, `playing`), and `cameras` (`name`, `number`, `fov`).
- `camera`: name or index of an embedded glTF camera → returns `gen=camera@1` `script` (onto `as` or a new camera) matching the mesh clip's placement and animation.
- `beside`: another mesh clip in the same reconstructed space → returns `height`/`x`/`y`/`z` `script` aligning them into one set.
- `from`: external camera path file (`extrinsics`/`intrinsics` per frame, or a single vertical FOV number) with optional `frame` (default 0), `rate`, `scale`, `lens`, `as`.
- `fits`: footage media id for `from` → solves world `scale` (and `fit.lens` when `lens` omitted) against footage frames, reporting `error` (out of 255) and `sure` confidence ratio.",
    },
    Topic {
        name: "sync",
        summary: "Audio multicam alignment, clock drift/jump detection, and `media sync` / multicam script.",
        body: "\
# `look(sync=[\"ma\", \"mb\", ...])`

Aligns recordings of the same event by audio against the first media:
- `recordings`: per media `offset` (seconds into first), `confidence`, and minute-by-minute `course`:
  - `steady` (`within` seconds),
  - `drift` (`msPerMinute`, `minutes`, `from`→`to`),
  - `jump` (`jumps`: `after`/`before` timestamps and offset change), or
  - `unknown` (<2 matched stretches; `unknown` ranges are never guessed).
- `script`: builds a `multicam` sequence with each steady camera on its own track and writes `media sync mb with=ma@1.5s` (enforced by `sync.slipped` check). Drifting/jumping recordings are omitted into `notPlaced`. Use `seq=multicam` clips with `angle=V2` to switch cameras.",
    },
    Topic {
        name: "takes",
        summary: "Shot graphs (`graph`), take-vs-guide tracking (`takes`, `follows`, `placed`, `held`).",
        body: "\
# Shot Graphs & Take Evaluation (`graph`, `takes`, `follows`, `placed`, `held`)

- `look(graph=\"<media>\")`: returns the shot's step DAG (`text`, `nodes`, `edges`, `cannot`, `notes`, `takes` with `use` lines, and `change` hints). Read before modifying a generated shot.
- `look(takes=\"<media>\")`: scores every kept take of a shot against its guide (`moves=` subjects) with no model call, returning per-take `overlap` (0..1), per-clip `off`/`size`/`frames` of `shown`, and `best`.
- `look(follows=\"<depth_media>\")`: compares a take's estimated depth map against the guide's depth pass (`off`, `farther`, `worst`, `order` rank correlation, per-clip breakdown).
- `look(placed={\"take\": ..., \"clip\": ...})`: tracks one guide subject inside the take picture (`overlap`, `off`, `across`, `down`, `size`, `worst`, `read`).
- `look(held={\"take\": ..., \"depth\": ..., \"clips\": [...]})`: combines `follows` + `placed` into a single 0..1 `held` score per subject and overall.",
    },
    Topic {
        name: "proxy",
        summary: "4D proxy-scene autoBlock, horizon, matte IoU/Chamfer, lift, fit/fitTrack, refs, trustOut.",
        body: "\
# `look(proxy={...})`

Zero-model 4D proxy-scene verification, lifting, fitting, and reference selection:
- `autoBlock`: one-shot video-to-3D sketching (`kind`: `car|human|box|room`, `inside`/`outside`/`box`, `from`/`to`, `groundY`, `smooth`, `knots`, `refine`, `addRoom`, `matteOut`, `trustOut`) — estimates horizon, tracks silhouette, lifts and fits a proxy in one call.
- `horizon: true` (optional `at`, `focusDepth`): projective horizon / ground-plane estimation.
- `matte` (+ optional `clips`): silhouette IoU & Chamfer score against a matte video.
- `coverage: true`: probes novel-view 3D set coverage.
- `lift`: projects tracked 2D foot/wheel contacts `(frame, u, v, heightShare)` onto `groundY` via projective Gauss-Newton smoothing → returns 3D `set` script.
- `fit` (static clip id) / `fitTrack` (multi-knot spline, `knots: 2..6`) + `matte`: optimizes 3D pose against a matte video.
- `refs` (`1..16`, optional `media`, `clips`): submodular K-frame selection anchored at Frame 0 maximizing 3D surface coverage.
- `trustOut` + `matte`: writes epistemic conditioning trust video (`guide_trust`).",
    },
    Topic {
        name: "direct",
        summary: "Inverse XPBD launch physics, SE(3) follow cameras, cameraPath, and CBF actor avoidance.",
        body: "\
# `look(direct={...})`

Physics & cinematography solvers returning ready-to-run `edit` scripts:
- **Inverse physics launch**: `clip` + `target: [x, y, z]` (`x` in frame widths, `y`/`z` in frame heights) + `at` → exact XPBD launch velocity.
- **SE(3) tracking camera**: `follow: \"<clip>\"` (+ optional `camera`, `offset: [x,y,z]`, `smoothing`, `fov`, `every`).
- **Frame-0-anchored camera move**: `cameraPath: \"orbit\"|\"crane\"|\"whip\"` (+ optional `degrees`, `rise`, `focusDepth`, `camera`, `fov`, `every`).
- **Multi-actor CBF avoidance**: `separate: [\"c1\", \"c2\", ...]` (+ optional `radius`, `margin`, `gamma`) → Control Barrier Function collision-free trajectories.",
    },
    Topic {
        name: "synth",
        summary: "Zero-model 3D/4D `parts` (primitives/SDF/rigs), `place`, `fit`, `bundle`, `trackCamera`, `preview`.",
        body: "\
# `synth` Tool Manual

Kerf's built-in Rust 3D/4D geometry, adjoint fitting, tracking, `.kpb` G-buffer, and neural preview tool:
- **`parts` → `.glb` + `edit` script**: each part supports `name`, `shape`, `pos:[x,y,z]`, `rot:[rx,ry,rz]` (deg), `scale:[sx,sy,sz]`, `color:\"#rrggbb\"`, `parent`, `contact:{on|against, side:\"+x\"|\"-x\"|\"+y\"|\"-y\"|\"+z\"|\"-z\", alignCenter?}`.
  - Shapes: `box` (`size:[w,h,d]`, `bevel?`), `sphere` (`radius?` or `size`, `segments?`), `cylinder` (`radius?` or `radiusTop`/`radiusBottom`, `height`), `capsule` (`radius`, `height`), `torus` (`majorRadius`, `minorRadius`), `extrude` (`points:[[x,y],...]`, `depth`), `lathe` (`profile:[[r,y],...]`, `segments?`), `loft` (`sections:[{pos, radius?, points?}]`, `capped?`), `heightfield` (`width`, `length`, `terrain:\"hills\"|\"ramp\"|\"stairs\"|\"valley\"`, `amplitude?`, `steps?`, `heights?`), `sdf` (`tree:{op:\"box|sphere|cylinder|capsule|torus|cone|union|smooth_union|subtract|smooth_subtract|intersect|smooth_intersect\", ...}`, `bounds`, `resolution?`), `mesh` (`vertices`, `indices`), `humanoid` (`height?`, `build?`, `preset?`, `pose?`, `keyframes?`), `skeleton` (`template:\"quadruped\"|\"arm\"`, `bones?`, `size?`, `build?`, `preset?`, `pose?`, `keyframes?`).
  - Camera rests at `z=-1.3737` (`RESTING_FOV=40°`) looking toward `+Z` (`z=0` is the reference frame plane); `groundBase` shifts lowest vertex to `y=0`.
  - `place`: `{box:[x0,y0,x1,y1], groundY?, rotateY?}` places the compiled mesh onto the ground plane projectively.
  - Note: for complex procedural scenes with loops/math/PBR textures or 4D Worlds, prefer `python/kerf` SDK (`look(help=\"python\")`) when Python is available.
- **`fit`**: Reynolds-Transport 7-DoF rigid or 4D Euler-Lagrange trajectory adjoint fit (`clip`, `matte` or `box`+`inside`/`outside`, `at` or `from`/`to`/`keyframes:1..16`, `allowTiltRoll`, `iterations:5..160`).
- **`bundle`**: single-batch lossless `.kpb` G-buffer bundle (`out`, `passes`, `width`, `height`, `fps`, `frames`/`at`, `includeBg`, `cleanPlate`) — zero FFmpeg, 16-bit depth.
- **`trackCamera`**: zero-model GRIC SO(3)/SE(3) moving-camera tracking → `gen=camera@1` keyframes (`from`, `to`, `maxFrames`, `fov`, `excludeBox`, `track`, `clip`, `workWidth`, `backgroundOnly`, `splitCuts`).
- **`preview`** (`auto` permissions): sub-second `POST /v1/preview` neural lookdev (`prompt`, `model`, `still`, `at`, `seconds`, `decode:\"vae\"|\"surrogate\"`, `bgPreserve`, `cleanPlate`, `first`, `refs`, `seed`, `editLambda`, `regionLambdas`, `checkpointSteps`, `forkBranch`, `reentryStep`, `codeOnly`, `memoryBank`, `memoryWrite`, `memoryStrength`, `out`).",
    },
    Topic {
        name: "edit",
        summary: "Proposals, `extend`/`revise`/`forward`, previews, check findings, `restoreTake`, `carry`, `cast`.",
        body: "\
# `edit` Tool Manual

- Every `edit` stages a proposal for user review (unless user permissions auto-accept → `status: accepted`), returning the document diff, check findings, `snapped` adjustments (edge moves / `said=` / `pause=` cuts), and before/after preview contact sheets (up to 8 frames per sheet: generators first, then earliest cut/change frames; before sheet first).
- **Versioning**: `extend: \"<newest_id>\"` runs more lines on top of a pending proposal; `revise: \"<id>\"` replaces it on the base project; `forward: \"<id>\"` (alone) rebases a stale proposal onto the current revision (refused if referenced clips moved/cut/removed — then `revise`).
- **Steps & takes**: write `media add` + `step <media> add` lines directly in a script; tweak with `step <media> set <n> key=val`; revert to a previous take's steps with `restoreTake: {media, take}`; migrate legacy `recipe=` files with `carry: [\"<media>\"]`.
- **Cast/styles**: `cast: [\"cast hero \\\"...\\\" ref=...\"]` appends new cast/style entries immediately (existing ones are user-owned).
- **One-shot grading**: pass `scopes: [\"1s\", ...]` to get post-edit + `before` scope readings in the same call.
- **Check findings**: black frames, edge gaps, flash frames, 1–2 frame stray shots at cuts/overlays, audio cuts inside words, titles/captions outside 90% title safe or overlapping, captions >17 chars/s, <5/6 s, or <2 frames apart.",
    },
    Topic {
        name: "presets",
        summary: "Inspecting, saving, and binding portable `.kerfpreset` templates.",
        body: "\
# Portable `.kerfpreset` Workflow

1. List presets: `look(presets=true)` (shared `presets/`, `.kerf/presets`, project root).
2. Inspect before binding: `look(preset=\"file.kerfpreset\")` → shows pattern, text slots, media slots with compatible imported `fits` (including `latestFrame`), and `made` step-generated media (no binding needed).
3. Save current sequence: `edit(savePreset=\"file.kerfpreset\"[, sequence=..., name=...])` (never overwrites existing files).
4. Apply preset: `edit(preset=\"file.kerfpreset\", bindings={\"slot\": {\"media\": \"m1\", \"from\": \"0f\"}}, texts={\"t1\": \"New title\"})`. Every slot must be bound (min duration includes transition handles). Answer's `ids` maps template ids to new project ids; run `make` for any `made` media.",
    },
    Topic {
        name: "steps",
        summary: "Recipe steps, `make`, `toMake`, `models`, `cast`/`styles`/`brand`, and multi-part shots.",
        body: "\
# Generative Steps & `make` Workflow

- `look()` with no arguments reports `unplaced` files, `toMake` media (steps unrun or stale inputs, with `cannot` blockers and `notes`), `cast`, `styles`, `brand` (colors/fonts/tone/words), and `models` (`size`, `rate`, max `seconds`, `reads`, `more`, `guide`).
- Write steps directly under a media with `edit`: `media add` (at model's size & rate) + `step <media> add …`.
- For shots longer than a model's `seconds`: split into parts with `render <seq> {d2.mp4} from=<s> seconds=<s>`, continue with `generate … guide={d2.mp4} first={a.mp4} from=<s> out={b.mp4}`, and join with `join {a.mp4} {b.mp4} {out} lap=1`.
- Call `make(media=\"<id>\"[, why=\"...\", rolls=1..8, wait=true])` once the edit is accepted (fix any `toMake.cannot` first). In `ask` mode it presents a Make card (`asked`); in `auto` mode it runs (`making`) as a `job` to poll/wait/cancel. Remove scratch trial media with `media remove <id>` once inspected.",
    },
    Topic {
        name: "handoff",
        summary: "Exporting `.otio` and `.fcpxml` timelines via `render(handoff=...)` and `notCarried`.",
        body: "\
# Timeline Handoff (`render(handoff=\"otio\"|\"fcpxml\")`)

- Writes the whole sequence into `deliveries/` with no Python or FFmpeg: `otio` (OpenTimelineIO JSON for DaVinci Resolve & Premiere Pro) or `fcpxml` (FCPXML 1.9 for Final Cut Pro & DaVinci Resolve).
- Always tell the user what `notCarried` and `check` report:
  - Generators, titles, and nested sequences arrive as gaps; captions, clip properties, masks, effects, links, and mix are omitted;
  - Speed ramps export as overall speed and reverse as forward; non-dissolve transitions become dissolves (and in `fcpxml`, off-V1 transitions become cuts and tracks above V1 become connected clips); `otio` carries no frame size.",
    },
    Topic {
        name: "python",
        summary: "Dual-layer authoring with `python/kerf` SDK (`Scene3D`, `Project`, `World`) & `stage_proposal()`.",
        body: "\
# `python/kerf` SDK Dual-Layer Authoring

Use **built-in tools** (`look`, `edit`, `synth`, `render`, `make`) for timeline edits, deterministic inspection, Rust fitting/tracking/preview, and quick changes.
Use **`python/kerf` SDK** (via `kerf run script.py`) for rich procedural 3D/4D scenes, loops/math, procedural PBR `.glb` (`Scene3D`), and 4D footage worlds (`World`):

```python
from kerf import Project, Scene3D, Material, World

# 1. Procedural 3D asset (.glb) + timeline edits
scene = Scene3D()
scene.box(size=(1.0, 0.5, 1.0), mat=Material(color=\"#d08040\", roughness=0.4))
scene.save(\"assets/prop.glb\")

proj = Project(\"demo\", dir=\".\")
seq = proj.sequence(\"s1\", rate=24, size=(1280, 720))
seq.mesh(\"prop1\", file=\"assets/prop.glb\", track=\"V_3d\", at=\"0f\", dur=\"48f\", y=0.2, z=2.0)

# Preferred: stage non-destructively as a kerfd proposal (preserves untouched tracks & undo!)
receipt = proj.stage_proposal(author=\"python-sdk\")
# Or emit canonical edit script directly:
script = proj.to_edit_script(existing_doc=open(\"project.kerf\").read())
```

- `Project.stage_proposal()` / `World.stage_proposal()` invokes `kerf edit --script - --propose`, compiling into canonical `.kerf` edit operations so untouched user tracks stay intact and changes appear as a reviewable proposal in the editor (`kerf proposals` / `kerf accept` / `kerf reject`).
- `Project.save()` writes a standalone `project.kerf` from scratch (for batch/headless creation when no daemon is active).",
    },
];

/// List every available on-demand help topic (static topics + dynamic `reference`).
pub(crate) fn list_topics() -> Value {
    let mut topics: Vec<Value> = TOPICS
        .iter()
        .map(|topic| json!({"topic": topic.name, "summary": topic.summary}))
        .collect();
    topics.push(json!({
        "topic": "reference",
        "summary": "Complete `.kerf` language reference including every FilmCraft, Look, and Raster effect id.",
    }));
    json!({
        "topics": topics,
        "hint": "Call `look` with `help: \"<topic>\"` (or read MCP resource `kerf://manual/<topic>`).",
    })
}

/// Return one on-demand manual body by exact topic name.
pub(crate) fn lookup(topic: &str) -> Option<(&'static str, String)> {
    let key = topic.trim();
    if key == "reference" {
        return Some((
            "Complete `.kerf` language reference",
            reference(Catalog::builtin()),
        ));
    }
    TOPICS
        .iter()
        .find(|entry| entry.name == key)
        .map(|entry| (entry.summary, entry.body.to_owned()))
}

/// All valid topic names for helpful error messages.
pub(crate) fn topic_names() -> String {
    let mut names: Vec<&str> = TOPICS.iter().map(|entry| entry.name).collect();
    names.push("reference");
    names.join(", ")
}
