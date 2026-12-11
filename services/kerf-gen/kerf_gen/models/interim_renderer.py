"""Model-agnostic interim renderer bridge for pre-custom-model workflows.

This module replaces legacy model-specific glue with a clean, vendor-neutral compiler layer
that sits between Kerf's deterministic scene passes and any external video/image generator
(commercial API, local HTTP diffusion worker, or CLI runner) until a custom Kerf neural
model is ready:

1. **Symbolic Cue & Color-Tag Prompt Binding** (`bind_region_prompts`): binds Kerf `regions`
   and tracked `moves` to deterministic color tags matching Kerf's `pass=cue` identity palette
   so RGB-only video models receive unambiguous entity identity without custom adapters.
2. **Dilated Entity-Edit Mask Union** (`compute_edit_mask_boxes`): computes per-frame
   normalized union boxes over original and edited trajectories dilated by a configurable
   margin (`edit_dilation`) so external video-editing backends preserve untouched background.
3. **Pluggable Backend Dispatch**: forwards the compiled conditioning bundle to
   `KERF_INTERIM_ENDPOINT` (HTTP JSON) or `KERF_INTERIM_CMD` (CLI subprocess), or falls back
   to a deterministic zero-GPU FFmpeg compositor when no external backend is configured,
   always writing the compiled `<out>.prompt.json` manifest sidecar.
"""
import json
import os
import shlex
import subprocess
import tempfile
import urllib.request

from . import Stopped

NAME = "interim"
WIDTH, HEIGHT = 832, 480
RATE = 16
SECONDS = 5

SPEC = {
    "about": (
        "pre-custom-model agnostic bridge: symbolic RGB cue pass, color-tag entity prompt "
        "binding, dilated edit-mask union, and pluggable HTTP/CLI backend"
    ),
    "size": [WIDTH, HEIGHT],
    "rate": RATE,
    "seconds": SECONDS,
    "reads": [
        "guide",
        "guide_cue",
        "guide_clay",
        "guide_depth",
        "guide_normals",
        "guide_motion",
        "guide_ids",
        "guide_bundle",
        "guide_bg",
        "guide_mask",
        "guide_trust",
        "guide_projected",
        "first",
        "last",
        "ref",
        "moves",
        "regions",
    ],
    "more": {
        "backend": "auto",
        "edit_dilation": 0.04,
        "cue_mode": "symbolic_rgb",
    },
}

STILLS = (".png", ".jpg", ".jpeg", ".webp")

# High-contrast natural-language color tags aligned with Kerf's golden-angle clip identity hues.
CUE_COLOR_TAGS = (
    "red",
    "cyan",
    "amber",
    "emerald",
    "violet",
    "magenta",
    "cobalt",
    "lime",
    "coral",
    "teal",
    "gold",
    "indigo",
)


def ffmpeg():
    return os.environ.get("KERF_GEN_FFMPEG", "ffmpeg")


def _clamp01(value):
    return max(0.0, min(1.0, float(value)))


def bind_region_prompts(base_prompt, regions=None, moves=None, palette=CUE_COLOR_TAGS):
    """Compile a base prompt plus Kerf `regions` / `moves` into a color-tag bound prompt and
    structured entity table for RGB-cue-conditioned generators."""
    base = (base_prompt or "").strip()
    regions = list(regions or [])
    moves = list(moves or [])
    bindings = []
    used_names = set()

    for idx, region in enumerate(regions):
        tag = palette[idx % len(palette)]
        text = str(region.get("prompt") or "").strip()
        mask = region.get("mask")
        name = str(region.get("name") or f"region_{idx}")
        used_names.add(name)
        bindings.append(
            {
                "index": idx,
                "name": name,
                "color_tag": tag,
                "prompt": text,
                "mask": mask,
                "source": "region",
            }
        )

    for m_idx, move in enumerate(moves):
        name = str(move.get("name") or f"entity_{m_idx}")
        if name in used_names:
            continue
        tag = palette[len(bindings) % len(palette)]
        bindings.append(
            {
                "index": len(bindings),
                "name": name,
                "color_tag": tag,
                "prompt": name,
                "mask": None,
                "source": "move",
            }
        )

    clauses = []
    for item in bindings:
        desc = item["prompt"] or item["name"]
        clauses.append(f"[{item['color_tag']}] {desc}")

    if clauses and base:
        compiled = f"{base} | Cue bindings: {'; '.join(clauses)}"
    elif clauses:
        compiled = f"Cue bindings: {'; '.join(clauses)}"
    else:
        compiled = base

    return compiled, bindings


def _place_to_box(place):
    """Convert Kerf move place `[cx, cy, w, h]` into normalized `[x0, y0, x1, y1]`."""
    if not place or len(place) != 4:
        return None
    cx, cy, w, h = (float(v) for v in place)
    hw = abs(w) * 0.5
    hh = abs(h) * 0.5
    return [cx - hw, cy - hh, cx + hw, cy + hh]


def _union_box(a, b):
    if a is None:
        return b
    if b is None:
        return a
    return [min(a[0], b[0]), min(a[1], b[1]), max(a[2], b[2]), max(a[3], b[3])]


def _dilate_box(box, dilation):
    if box is None:
        return None
    d = max(0.0, float(dilation))
    x0 = _clamp01(box[0] - d)
    y0 = _clamp01(box[1] - d)
    x1 = _clamp01(box[2] + d)
    y1 = _clamp01(box[3] + d)
    return [round(x0, 6), round(y0, 6), round(x1, 6), round(y1, 6)]


def compute_edit_mask_boxes(moves=None, before_moves=None, dilation=0.04):
    """Compute per-frame dilated edit-mask union boxes `[x0, y0, x1, y1]` covering every
    tracked entity in `moves` (and optionally `before_moves` for edit-delta preservation)."""
    moves = list(moves or [])
    before_moves = list(before_moves or [])
    all_tracks = moves + before_moves
    if not all_tracks:
        return []
    frame_count = max((len(track.get("places") or []) for track in all_tracks), default=0)
    per_frame = []
    for frame in range(frame_count):
        box = None
        for track in all_tracks:
            places = track.get("places") or []
            if frame < len(places):
                box = _union_box(box, _place_to_box(places[frame]))
        per_frame.append(_dilate_box(box, dilation))
    return per_frame


def build_conditioning_manifest(request):
    """Compile a Kerf `/v1` generation request into a vendor-agnostic conditioning manifest."""
    more = request.get("more") or {}
    dilation = float(more.get("edit_dilation", 0.04) or 0.04)
    compiled_prompt, bindings = bind_region_prompts(
        request.get("prompt") or "",
        regions=request.get("regions"),
        moves=request.get("moves"),
    )
    guides = dict(request.get("guides") or {})
    primary_cue = (
        guides.get("cue")
        or request.get("guide")
        or guides.get("clay")
        or guides.get("depth")
        or request.get("first")
    )
    edit_boxes = compute_edit_mask_boxes(
        moves=request.get("moves"),
        dilation=dilation,
    )
    size = request.get("size") or [WIDTH, HEIGHT]
    return {
        "schema": "kerf-interim-conditioning/v1",
        "model": NAME,
        "cue_mode": str(more.get("cue_mode") or "symbolic_rgb"),
        "base_prompt": request.get("prompt") or "",
        "compiled_prompt": compiled_prompt,
        "entity_bindings": bindings,
        "primary_cue": primary_cue,
        "guides": guides,
        "first": request.get("first"),
        "last": request.get("last"),
        "references": list(request.get("references") or []),
        "edit_mask_boxes": edit_boxes,
        "edit_dilation": dilation,
        "size": [int(size[0]), int(size[1])],
        "seconds": float(request.get("seconds") or SECONDS),
        "seed": request.get("seed"),
    }


def _write_sidecar(out, manifest):
    sidecar = f"{out}.prompt.json"
    with open(sidecar, "w", encoding="utf-8") as handle:
        json.dump(manifest, handle, indent=2, sort_keys=True)
    return sidecar


def _dispatch_http(endpoint, manifest, out, report, stopped):
    if stopped():
        raise Stopped()
    report(0.25, f"dispatching to interim endpoint {endpoint}")
    payload = json.dumps(manifest).encode("utf-8")
    req = urllib.request.Request(
        endpoint,
        data=payload,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    timeout = float(os.environ.get("KERF_INTERIM_TIMEOUT", "300"))
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = resp.read()
    if stopped():
        raise Stopped()
    if not data:
        raise RuntimeError(f"interim endpoint {endpoint} returned empty body")
    with open(out, "wb") as handle:
        handle.write(data)


def _dispatch_cmd(command_template, manifest, out, report, stopped):
    if stopped():
        raise Stopped()
    report(0.25, "dispatching to interim CLI backend")
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False, encoding="utf-8") as tmp:
        json.dump(manifest, tmp)
        manifest_path = tmp.name
    try:
        argv = shlex.split(command_template) + ["--manifest", manifest_path, "--out", out]
        done = subprocess.run(argv, capture_output=True, text=True)
        if stopped():
            raise Stopped()
        if done.returncode != 0:
            raise RuntimeError(f"interim command failed: {done.stderr.strip() or done.stdout.strip()}")
        if not os.path.isfile(out):
            raise RuntimeError("interim command exited 0 without writing output file")
    finally:
        if os.path.exists(manifest_path):
            os.unlink(manifest_path)


def _render_offline_fallback(manifest, out, report, stopped):
    if stopped():
        raise Stopped()
    width, height = manifest["size"]
    seconds = min(float(manifest["seconds"] or SECONDS), SECONDS)
    still = os.path.splitext(out)[1].lower() in STILLS
    source = manifest.get("primary_cue")
    report(0.5, "synthesizing deterministic interim preview from cue pass" if source else "drawing test cue")
    vf = f"scale={width}:{height}:force_original_aspect_ratio=increase,crop={width}:{height}"
    if not still:
        vf += f",fps={RATE}"
    command = [ffmpeg(), "-hide_banner", "-loglevel", "error", "-y"]
    if source and os.path.isfile(source):
        command += ["-i", source]
    else:
        command += ["-f", "lavfi", "-i", f"testsrc2=size={width}x{height}:rate={RATE}"]
    command += ["-vf", vf, "-an"]
    if still:
        command += ["-frames:v", "1"]
    else:
        command += ["-t", f"{seconds}", "-c:v", "libx264", "-pix_fmt", "yuv420p"]
    command.append(out)
    done = subprocess.run(command, capture_output=True, text=True)
    if stopped():
        raise Stopped()
    if done.returncode != 0:
        raise RuntimeError(f"ffmpeg interim fallback failed: {done.stderr.strip()}")


def generate(request, out, report, stopped):
    """Run the model-agnostic interim renderer bridge for `request` and write to `out`."""
    if stopped():
        raise Stopped()
    manifest = build_conditioning_manifest(request)
    report(0.1, "compiled symbolic cue manifest")

    more = request.get("more") or {}
    backend = str(more.get("backend") or "auto").strip().lower()
    endpoint = os.environ.get("KERF_INTERIM_ENDPOINT", "").strip()
    cmd = os.environ.get("KERF_INTERIM_CMD", "").strip()

    if backend == "http" or (backend == "auto" and endpoint):
        if not endpoint:
            raise RuntimeError("backend=http requested but KERF_INTERIM_ENDPOINT is unset")
        manifest["resolved_backend"] = "http"
        _dispatch_http(endpoint, manifest, out, report, stopped)
    elif backend == "cmd" or (backend == "auto" and cmd):
        if not cmd:
            raise RuntimeError("backend=cmd requested but KERF_INTERIM_CMD is unset")
        manifest["resolved_backend"] = "cmd"
        _dispatch_cmd(cmd, manifest, out, report, stopped)
    else:
        manifest["resolved_backend"] = "offline_cue_fallback"
        _render_offline_fallback(manifest, out, report, stopped)

    _write_sidecar(out, manifest)
    report(1.0, f"made ({manifest['resolved_backend']})")
