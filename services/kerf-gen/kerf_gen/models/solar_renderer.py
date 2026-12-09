"""SolarRenderer-compatible proxy-to-video renderer adapter.

Consumes a 3D proxy clay guide (`guide`), the optional auxiliary passes `SPEC["reads"]` names
(`guide_depth`, `guide_normals`, `guide_trust`, `guide_projected`, ...), Frame-0 appearance
anchor (`first`), and submodularly selected multi-view references (`ref`), plus text prompt, and
forwards the request to either:
- `KERF_GEN_SOLAR_ENDPOINT`: HTTP JSON endpoint returning raw MP4 bytes (or `{"output_path": ...}`),
- `KERF_GEN_SOLAR_CMD`: local executable invoked as `<cmd> <request.json> <out.mp4>`.
"""
import json
import math
import os
import shlex
import shutil
import subprocess
import tempfile
import urllib.error
import urllib.request

from . import BG, BUNDLE, MASK, PROJECTED, TRUST, Stopped

NAME = "solar-renderer"
WIDTH, HEIGHT = 1344, 768
RATE = 24
SECONDS = 5.0

SPEC = {
    "about": "SolarRenderer-compatible multi-pass proxy-to-video renderer: clay + depth + normals + motion + ids + optional projected appearance + Frame-0 anchor + multi-view refs",
    "size": [WIDTH, HEIGHT],
    "rate": RATE,
    "seconds": SECONDS,
    "reads": [
        "guide",
        f"guide_{BUNDLE}",
        f"guide_{BG}",
        f"guide_{MASK}",
        "guide_depth",
        "guide_normals",
        "guide_motion",
        "guide_ids",
        f"guide_{TRUST}",
        f"guide_{PROJECTED}",
        "first",
        "ref",
    ],
    "more": {
        "steps": 30,
        "guidance": 5.0,
        "strength": 1.0,
        "projected_weight": 1.0,
        "projected_trust_threshold": 0.15,
        "session": "",
        "streaming": False,
        "edit_lambda": 0.0,
        "region_lambdas": "",
        "checkpoint_steps": "",
        "fork_branch": "",
        "reentry_step": 0,
        "code_only": False,
        "bg_preserve": False,
        "auto_lighting": True,
        "window_frames": 21,
        "window_overlap": 5,
        "color_lock": True,
        "color_lock_strength": 0.60,
        "memory_bank": "",
        "memory_write": True,
        "memory_strength": 0.35,
        "negative": "",
    },
}


def _bool_opt(more, key, default=False):
    val = more.get(key, default)
    if isinstance(val, bool):
        return val
    return str(val or "").strip().lower() in ("1", "true", "yes", "on")


def _number(more, key, default, lo=None, hi=None):
    raw = more.get(key, default)
    try:
        val = float(raw)
    except (TypeError, ValueError):
        raise RuntimeError(f"`{key}={raw}` is not a number")
    if not math.isfinite(val):
        raise RuntimeError(f"`{key}={raw}` must be finite")
    if lo is not None:
        val = max(float(lo), val)
    if hi is not None:
        val = min(float(hi), val)
    return val


def _is_kpb_bundle(path):
    if not path:
        return False
    if str(path).lower().endswith(".kpb"):
        return True
    try:
        with open(path, "rb") as f:
            return f.read(4) == b"KPB1"
    except OSError:
        return False


def build_payload(request, out):
    """Build the canonical SolarRenderer conditioning payload from a Kerf generation request."""
    more = request.get("more") or {}
    size = request.get("size") or [WIDTH, HEIGHT]
    guides = dict(request.get("guides") or {})
    guide = request.get("guide")
    guide_is_kpb = bool(guide) and _is_kpb_bundle(guide)
    guide_bundle = guides.get(BUNDLE) or (guide if guide_is_kpb else None)
    guide_clay = None if guide_is_kpb else guide
    seconds_raw = request.get("seconds")
    seconds = _number({"seconds": seconds_raw if seconds_raw is not None else SECONDS}, "seconds", SECONDS, lo=0.0)
    return {
        "guide_clay": guide_clay,
        "guide_bundle": guide_bundle,
        "guide_bg": guides.get(BG),
        "guide_mask": guides.get(MASK),
        "guide_depth": guides.get("depth"),
        "guide_normals": guides.get("normals"),
        "guide_motion": guides.get("motion"),
        "guide_ids": guides.get("ids"),
        "guide_trust": guides.get(TRUST),
        "guide_projected": guides.get(PROJECTED),
        "guides": guides,
        "first_frame": request.get("first"),
        "reference_frames": list(request.get("references") or []),
        "prompt": request.get("prompt") or "",
        "negative_prompt": str(more.get("negative") or ""),
        "size": [int(size[0]), int(size[1])],
        "rate": RATE,
        "seconds": seconds,
        "seed": request.get("seed"),
        "steps": int(_number(more, "steps", 30, lo=1)),
        "guidance": _number(more, "guidance", 5.0, lo=0.0),
        "strength": _number(more, "strength", 1.0, lo=0.0),
        "projected_weight": _number(more, "projected_weight", 1.0, lo=0.0, hi=1.0),
        "projected_trust_threshold": _number(more, "projected_trust_threshold", 0.15, lo=0.0, hi=1.0),
        "session": str(more.get("session") or ""),
        "streaming": _bool_opt(more, "streaming", False),
        "edit_lambda": _number(more, "edit_lambda", 0.0, lo=0.0),
        "region_lambdas": str(more.get("region_lambdas") or ""),
        "checkpoint_steps": str(more.get("checkpoint_steps") or ""),
        "fork_branch": str(more.get("fork_branch") or ""),
        "reentry_step": int(_number(more, "reentry_step", 0, lo=0)),
        "code_only": _bool_opt(more, "code_only", False),
        "bg_preserve": _bool_opt(more, "bg_preserve", False),
        "auto_lighting": _bool_opt(more, "auto_lighting", True),
        "window_frames": int(_number(more, "window_frames", 21, lo=1)),
        "window_overlap": int(_number(more, "window_overlap", 5, lo=0)),
        "color_lock": _bool_opt(more, "color_lock", True),
        "color_lock_strength": _number(more, "color_lock_strength", 0.60, lo=0.0, hi=1.0),
        "memory_bank": str(more.get("memory_bank") or ""),
        "memory_write": _bool_opt(more, "memory_write", True),
        "memory_strength": _number(more, "memory_strength", 0.35, lo=0.0, hi=1.0),
        "out": out,
    }


def generate(request, out, report, stopped):
    """Forward a proxy-scene render request to `KERF_GEN_SOLAR_CMD` or `KERF_GEN_SOLAR_ENDPOINT`."""
    payload = build_payload(request, out)
    cmd_env = os.environ.get("KERF_GEN_SOLAR_CMD", "").strip()
    endpoint = os.environ.get("KERF_GEN_SOLAR_ENDPOINT", "").strip()
    if not cmd_env and not endpoint:
        raise RuntimeError(
            "solar-renderer backend is not configured: set KERF_GEN_SOLAR_CMD or KERF_GEN_SOLAR_ENDPOINT"
        )
    if stopped():
        raise Stopped()

    if cmd_env:
        report(0.1, "invoking solar-renderer command")
        with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False, encoding="utf-8") as tmp:
            json.dump(payload, tmp, indent=2, allow_nan=False)
            req_path = tmp.name
        try:
            argv = shlex.split(cmd_env) + [req_path, out]
            proc = subprocess.run(argv, capture_output=True, text=True)
            if stopped():
                raise Stopped()
            if proc.returncode != 0:
                err = (proc.stderr or proc.stdout).strip()
                raise RuntimeError(f"solar-renderer command failed ({proc.returncode}): {err}")
        finally:
            if os.path.exists(req_path):
                os.remove(req_path)
        report(1.0, "done")
        return

    report(0.1, f"calling {endpoint}")
    body = json.dumps(payload, allow_nan=False).encode("utf-8")
    headers = {"Content-Type": "application/json"}
    token = os.environ.get("KERF_GEN_SOLAR_KEY", "").strip()
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(endpoint, data=body, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=600) as resp:
            if stopped():
                raise Stopped()
            ctype = resp.headers.get("Content-Type", "")
            raw = resp.read()
            if "application/json" in ctype:
                answered = json.loads(raw.decode("utf-8"))
                src = answered.get("output_path")
                if not src or not os.path.isfile(src):
                    raise RuntimeError(f"solar-renderer returned JSON without valid output_path: {answered}")
                shutil.copyfile(src, out)
            else:
                with open(out, "wb") as file:
                    file.write(raw)
    except urllib.error.URLError as err:
        raise RuntimeError(f"solar-renderer endpoint error: {err}") from err
    report(1.0, "done")
