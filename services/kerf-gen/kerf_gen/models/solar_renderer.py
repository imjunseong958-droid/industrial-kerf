"""SolarRenderer-compatible proxy-to-video renderer adapter.

Consumes a 3D proxy clay guide (`guide`), optional auxiliary passes (`guide_depth`,
`guide_normals`, `guide_trust`), Frame-0 appearance anchor (`first`), and submodularly selected
multi-view references (`ref`), plus text prompt, and forwards the request to either:
- `KERF_GEN_SOLAR_ENDPOINT`: HTTP JSON endpoint returning raw MP4 bytes (or `{"output_path": ...}`),
- `KERF_GEN_SOLAR_CMD`: local executable invoked as `<cmd> <request.json> <out.mp4>`.
"""
import json
import os
import shlex
import shutil
import subprocess
import tempfile
import urllib.error
import urllib.request

from . import Stopped

NAME = "solar-renderer"
WIDTH, HEIGHT = 1344, 768
RATE = 24
SECONDS = 5.0

SPEC = {
    "about": "SolarRenderer-compatible multi-pass proxy-to-video renderer: clay + depth + normals + motion + ids + Frame-0 anchor + multi-view refs",
    "size": [WIDTH, HEIGHT],
    "rate": RATE,
    "seconds": SECONDS,
    "reads": [
        "guide",
        "guide_bundle",
        "guide_bg",
        "guide_mask",
        "guide_depth",
        "guide_normals",
        "guide_motion",
        "guide_ids",
        "guide_trust",
        "first",
        "ref",
    ],
    "more": {
        "steps": 30,
        "guidance": 5.0,
        "strength": 1.0,
        "session": "",
        "streaming": False,
        "edit_lambda": 0.0,
        "region_lambdas": "",
        "checkpoint_steps": "",
        "fork_branch": "",
        "reentry_step": 0,
        "code_only": False,
        "negative": "",
    },
}


def build_payload(request, out):
    """Build the canonical SolarRenderer conditioning payload from a Kerf generation request."""
    more = request.get("more") or {}
    size = request.get("size") or [WIDTH, HEIGHT]
    guides = dict(request.get("guides") or {})
    return {
        "guide_clay": request.get("guide"),
        "guide_bundle": guides.get("bundle"),
        "guide_bg": guides.get("bg"),
        "guide_mask": guides.get("mask"),
        "guide_depth": guides.get("depth"),
        "guide_normals": guides.get("normals"),
        "guide_motion": guides.get("motion"),
        "guide_ids": guides.get("ids"),
        "guide_trust": guides.get("trust"),
        "guides": guides,
        "first_frame": request.get("first"),
        "reference_frames": list(request.get("references") or []),
        "prompt": request.get("prompt") or "",
        "negative_prompt": str(more.get("negative") or ""),
        "size": [int(size[0]), int(size[1])],
        "rate": RATE,
        "seconds": float(request.get("seconds") or SECONDS),
        "seed": request.get("seed"),
        "steps": int(float(more.get("steps", 30))),
        "guidance": float(more.get("guidance", 5.0)),
        "strength": float(more.get("strength", 1.0)),
        "session": str(more.get("session") or ""),
        "streaming": str(more.get("streaming") or "").lower() in ("1", "true", "yes", "on"),
        "edit_lambda": float(more.get("edit_lambda", 0.0)),
        "region_lambdas": str(more.get("region_lambdas") or ""),
        "checkpoint_steps": str(more.get("checkpoint_steps") or ""),
        "fork_branch": str(more.get("fork_branch") or ""),
        "reentry_step": int(float(more.get("reentry_step", 0))),
        "code_only": str(more.get("code_only") or "").lower() in ("1", "true", "yes", "on"),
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
            json.dump(payload, tmp, indent=2)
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
    body = json.dumps(payload).encode("utf-8")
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
