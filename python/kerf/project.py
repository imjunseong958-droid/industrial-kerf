"""Standard Python authoring API compiling cleanly to canonical `.kerf` IR + CLI execution.

Lets frontier VLMs author timelines, 3D PBR meshes, lighting rigs, cameras, transitions,
subtitles, and DriveBlox Instance Memory registrations in 100% standard Python (`for` loops,
functions, math, `Scene3D`, `mold_frame_to_glb`) while keeping `project.kerf` flat,
deterministic, SHA-256 cacheable, and Git-mergeable.
"""

from __future__ import annotations

import base64
import io
import json
import math
import os
import re
import shutil
import subprocess
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

_HEX_COLOR_RE = re.compile(r"^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$")
_SAFE_BANK_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
_EXPR_CHARS_RE = re.compile(r"^[0-9A-Za-z_+\-*/.,%() \t]+$")
_EXPR_ADJ_WORDS_RE = re.compile(r"[0-9A-Za-z_%]\s+[0-9A-Za-z_]")
_EXPR_OP_OR_CALL_RE = re.compile(r"[+\-*/]|[A-Za-z_][A-Za-z0-9_]*\(")


def _is_kerf_expr(s: str) -> bool:
    """Return True iff `s` is a balanced Kerf math/reactive expression like `(sin(t * 3) + 1)`."""
    if len(s) < 3 or not (s.startswith("(") and s.endswith(")")):
        return False
    if not _EXPR_CHARS_RE.match(s):
        return False
    # Verify outer parens enclose the entire string (rejects `"(a) (b)"`).
    depth = 0
    for idx, ch in enumerate(s):
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth < 0 or (depth == 0 and idx != len(s) - 1):
                return False
    if depth != 0:
        return False
    inner = s[1:-1].strip()
    if not inner or _EXPR_ADJ_WORDS_RE.search(inner):
        return False
    return bool(_EXPR_OP_OR_CALL_RE.search(inner)) or inner.isidentifier()


def _quote(s: str) -> str:
    esc = (
        s.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )
    return f'"{esc}"'


def _fmt_num(v: float | int) -> str:
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return str(v)
    fv = float(v)
    if not math.isfinite(fv):
        raise ValueError(f"non-finite numeric parameter value: {v!r}")
    r = round(fv, 5)
    if abs(r - round(r)) < 1e-6:
        return str(int(round(r)))
    return f"{r:.5f}".rstrip("0").rstrip(".")


def _fmt_time(t: str | int | float, rate: float = 30.0) -> str:
    if isinstance(t, str):
        return t
    if isinstance(t, int):
        return f"{t}f"
    fv = float(t)
    if not math.isfinite(fv):
        raise ValueError(f"non-finite time value: {t!r}")
    return f"{fv:.4f}".rstrip("0").rstrip(".") + "s"


def _fmt_scalar_kf(v: Any) -> str:
    if isinstance(v, (bool, int, float)):
        return _fmt_num(v)
    s = str(v)
    if _HEX_COLOR_RE.match(s) or (
        s and all(ch.isalnum() or ch in "_.-+" for ch in s) and not any(ch.isspace() for ch in s)
    ):
        return s
    return _quote(s)


def _fmt_value(v: Any, rate: float = 30.0) -> str:
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, (int, float)):
        return _fmt_num(v)
    if isinstance(v, Path):
        return _quote(str(v))
    if isinstance(v, dict):
        if not v:
            raise ValueError("keyframe map cannot be empty")
        # Keyframe map `{0: 0.0, 24: (90.0, "ease")}` or `{"0f": "#ff0000", "1.5s": "#00ff00"}`
        parts: list[str] = []
        for k, val in v.items():
            tk = _fmt_time(k, rate)
            if isinstance(val, tuple) and len(val) == 2:
                parts.append(f"{tk}:{_fmt_scalar_kf(val[0])}:{val[1]}")
            else:
                parts.append(f"{tk}:{_fmt_scalar_kf(val)}")
        return "{" + " ".join(parts) + "}"
    s = str(v)
    if _HEX_COLOR_RE.match(s):
        return s
    # Keep bare Kerf math expressions like `(sin(t*3)*0.2)` (compacting optional whitespace so
    # `(sin(t * 3) * 0.2)` remains a single valid Kerf token without misclassifying `(hello world)`).
    if _is_kerf_expr(s):
        return re.sub(r"\s+", "", s)
    if (
        s
        and not s.startswith("#")
        and all(ch.isalnum() or ch in "_.-+/:@" for ch in s)
        and not any(ch.isspace() for ch in s)
        and "/" not in s
        and "\\" not in s
    ):
        return s
    return _quote(s)


def _find_kerf_bin() -> str:
    env_bin = os.environ.get("KERF_BIN")
    if env_bin and Path(env_bin).is_file():
        return env_bin
    # Check workspace target directories before falling back to PATH.
    here = Path(__file__).resolve().parents[2]
    for rel in (
        "target/release/kerf",
        "target/release/kerf.exe",
        "target/debug/kerf",
        "target/debug/kerf.exe",
    ):
        cand = here / rel
        if cand.is_file():
            return str(cand)
    found = shutil.which("kerf")
    if found:
        return found
    raise FileNotFoundError(
        "Could not locate `kerf` binary (set KERF_BIN or build with `cargo build -p kerf-cli`)"
    )


@dataclass
class _ClipNode:
    id: str
    content: str
    at: str
    dur: str
    track: str
    props: dict[str, Any] = field(default_factory=dict)
    effects: list[tuple[str, dict[str, Any]]] = field(default_factory=list)
    parent: str | None = None
    name: str | None = None


class ClipRef:
    """Handle to a placed clip supporting fluent `.fx(...)`, `.set(...)`, and `.parent_to(...)`."""

    def __init__(self, seq: Sequence, node: _ClipNode) -> None:
        self._seq = seq
        self._node = node

    @property
    def id(self) -> str:
        return self._node.id

    def set(self, **props: Any) -> ClipRef:
        self._node.props.update(props)
        return self

    def fx(self, effect: str, **params: Any) -> ClipRef:
        self._node.effects.append((effect, dict(params)))
        return self

    def parent_to(self, parent: ClipRef | str) -> ClipRef:
        self._node.parent = parent.id if isinstance(parent, ClipRef) else str(parent)
        return self


@dataclass
class _Track:
    id: str
    kind: str  # "video" | "audio" | "subtitle"
    name: str | None = None
    clips: list[_ClipNode] = field(default_factory=list)


class Sequence:
    """One timeline sequence inside a [`Project`]."""

    def __init__(
        self,
        project: Project,
        id: str,
        rate: int | float = 30,
        size: tuple[int, int] = (1280, 720),
        audio_hz: int = 48000,
        name: str | None = None,
    ) -> None:
        self._project = project
        self.id = id
        self.rate = rate
        self.size = size
        self.audio_hz = audio_hz
        self.name = name
        self._tracks: dict[str, _Track] = {}
        self._track_order: list[str] = []
        self._transitions: list[tuple[str, str, str, str, str, str, str, dict[str, Any]]] = []
        self._auto_idx = 0

    def _next_id(self, prefix: str) -> str:
        self._auto_idx += 1
        return f"{prefix}_{self._auto_idx}"

    def track(self, id: str, kind: str = "video", name: str | None = None) -> _Track:
        if id not in self._tracks:
            self._tracks[id] = _Track(id=id, kind=kind, name=name)
            self._track_order.append(id)
        elif self._tracks[id].kind != kind:
            raise ValueError(
                f"track `{id}` already exists with kind `{self._tracks[id].kind}`, cannot reuse as `{kind}`"
            )
        return self._tracks[id]

    def _place(
        self,
        id: str | None,
        content: str,
        at: str | int | float,
        dur: str | int | float,
        track: str,
        kind: str = "video",
        track_name: str | None = None,
        parent: ClipRef | str | None = None,
        name: str | None = None,
        props: dict[str, Any] | None = None,
    ) -> ClipRef:
        tr = self.track(track, kind=kind, name=track_name)
        cid = id or self._next_id("c")
        node = _ClipNode(
            id=cid,
            content=content,
            at=_fmt_time(at, float(self.rate)),
            dur=_fmt_time(dur, float(self.rate)),
            track=track,
            props=dict(props or {}),
            parent=parent.id if isinstance(parent, ClipRef) else parent,
            name=name,
        )
        tr.clips.append(node)
        return ClipRef(self, node)

    def mesh(
        self,
        id: str | None = None,
        *,
        file: str | Path | None = None,
        kind: str | None = None,
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        track: str = "V2",
        parent: ClipRef | str | None = None,
        **props: Any,
    ) -> ClipRef:
        p = dict(props)
        if file is not None:
            p["file"] = Path(file)
        if kind is not None:
            p["kind"] = kind
        p.setdefault("three_d", True)
        return self._place(id or self._next_id("mesh"), "gen=mesh@1", at, dur, track, parent=parent, props=p)

    def shape(
        self,
        id: str | None = None,
        *,
        kind: str = "rect",
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        track: str = "V1",
        parent: ClipRef | str | None = None,
        **props: Any,
    ) -> ClipRef:
        p = {"kind": kind, **props}
        return self._place(id or self._next_id("shp"), "gen=shape@1", at, dur, track, parent=parent, props=p)

    def title(
        self,
        text: str,
        id: str | None = None,
        *,
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        track: str = "V5",
        **props: Any,
    ) -> ClipRef:
        p = {"text": str(text), **props}
        return self._place(id or self._next_id("txt"), "gen=title@1", at, dur, track, props=p)

    def pill_subtitle(
        self,
        text: str,
        *,
        at: str | int | float,
        dur: str | int | float,
        prefix: str = "sub",
        bg_track: str = "V4",
        txt_track: str = "V5",
        x: float = 0.0,
        y: float = 0.38,
        bg: str = "#141422",
        bg_opacity: float = 0.86,
        color: str = "#ffffff",
        size: float = 0.044,
        weight: int = 700,
    ) -> tuple[ClipRef, ClipRef]:
        """Place a clean pill backdrop + centered text clip pair."""
        units = sum(0.62 if ord(ch) < 128 else 1.05 for ch in text)
        pw = max(0.20, min(1.65, units * size + 0.09))
        ph = max(0.06, min(0.26, size * 1.55 + 0.044))
        c_bg = self.shape(
            self._next_id(f"{prefix}_bg"),
            kind="rect",
            at=at,
            dur=dur,
            track=bg_track,
            x=x,
            y=y,
            width=pw,
            height=ph,
            round=0.022,
            fill=bg,
            opacity=bg_opacity,
        )
        c_txt = self.title(
            text,
            id=self._next_id(f"{prefix}_txt"),
            at=at,
            dur=dur,
            track=txt_track,
            x=x,
            y=y,
            size=size,
            color=color,
            weight=weight,
        )
        return (c_bg, c_txt)

    def video(
        self,
        media_id: str,
        id: str | None = None,
        *,
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        src: str | int | float = "0f",
        track: str = "V1",
        **props: Any,
    ) -> ClipRef:
        content = f"media={media_id} src={_fmt_time(src, float(self.rate))}"
        return self._place(id or self._next_id("vid"), content, at, dur, track, props=props)

    def seq_clip(
        self,
        seq_id: str,
        id: str | None = None,
        *,
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        src: str | int | float = "0f",
        track: str = "V1",
        **props: Any,
    ) -> ClipRef:
        content = f"seq={seq_id} src={_fmt_time(src, float(self.rate))}"
        return self._place(id or self._next_id("sqc"), content, at, dur, track, props=props)

    def audio(
        self,
        media_id: str,
        id: str | None = None,
        *,
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        src: str | int | float = "0f",
        track: str = "A1",
        **props: Any,
    ) -> ClipRef:
        content = f"media={media_id} src={_fmt_time(src, float(self.rate))}"
        return self._place(
            id or self._next_id("aud"), content, at, dur, track, kind="audio", props=props
        )

    def camera(
        self,
        id: str = "cam",
        *,
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        track: str = "CAM",
        look_at: ClipRef | str | None = None,
        parent: ClipRef | str | None = None,
        **props: Any,
    ) -> ClipRef:
        p = dict(props)
        if look_at is not None:
            p["look_at"] = look_at.id if isinstance(look_at, ClipRef) else str(look_at)
        return self._place(
            id, "gen=camera@1", at, dur, track, track_name="Camera", parent=parent, props=p
        )

    def light(
        self,
        id: str | None = None,
        *,
        kind: str = "point",
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        track: str = "L1",
        color: str = "#ffffff",
        intensity: float = 1.0,
        x: float = 0.0,
        y: float = 0.0,
        z: float = 0.0,
        shadow: float = 0.0,
        size: float | None = None,
        image: str | None = None,
    ) -> ClipRef:
        p: dict[str, Any] = {
            "kind": kind,
            "color": color,
            "intensity": intensity,
            "x": x,
            "y": y,
            "z": z,
            "shadow": shadow,
        }
        if size is not None:
            p["size"] = size
        if image is not None:
            p["image"] = image
        return self._place(id or self._next_id("lgt"), "gen=light@1", at, dur, track, props=p)

    def light_rig(
        self,
        preset: str = "studio",
        *,
        at: str | int | float = "0f",
        dur: str | int | float = "48f",
        intensity: float = 1.0,
        shadow: float = 0.35,
        prefix: str = "lgt",
        tracks: tuple[str, str, str] = ("L1", "L2", "L3"),
    ) -> list[ClipRef]:
        """Place a clean 3-point PBR light rig (`studio`, `dramatic`, `sunset`, `neon`, `daylight`)."""
        presets: dict[str, list[tuple[str, str, str, float, float, float, float, float, float | None]]] = {
            "studio": [
                ("key", "point", "#fff6eb", 1.35, -0.75, -0.65, -0.60, shadow, 0.14),
                ("fill", "ambient", "#d6e6ff", 0.38, 0.0, 0.0, 0.0, 0.0, None),
                ("rim", "point", "#d8ecff", 0.90, 0.55, -0.55, 1.15, 0.0, None),
            ],
            "daylight": [
                ("sun", "directional", "#fff5e4", 1.55, -0.45, 0.65, 0.55, shadow, 3.0),
                ("sky", "ambient", "#bcd8ff", 0.52, 0.0, 0.0, 0.0, 0.0, None),
                ("bounce", "point", "#ffe8c8", 0.35, 0.60, 0.30, -0.80, 0.0, None),
            ],
            "dramatic": [
                ("key", "point", "#ffe2bd", 1.65, -0.85, -0.60, -0.45, max(shadow, 0.6), 0.10),
                ("fill", "ambient", "#263656", 0.28, 0.0, 0.0, 0.0, 0.0, None),
                ("rim", "point", "#7cc4ff", 1.25, 0.70, -0.50, 1.20, 0.0, None),
            ],
            "sunset": [
                ("key", "directional", "#ff9a52", 1.50, -0.75, 0.30, 0.45, shadow, 4.0),
                ("fill", "ambient", "#6a5aa0", 0.42, 0.0, 0.0, 0.0, 0.0, None),
                ("rim", "point", "#ffd488", 0.95, 0.40, -0.45, 1.15, 0.0, None),
            ],
            "neon": [
                ("key", "point", "#30f0ff", 1.35, -0.70, -0.35, -0.55, shadow, 0.12),
                ("fill", "point", "#ff30b8", 1.00, 0.75, -0.25, -0.45, 0.0, 0.12),
                ("amb", "ambient", "#3a2860", 0.35, 0.0, 0.0, 0.0, 0.0, None),
            ],
        }
        key = preset.lower()
        if key not in presets:
            raise ValueError(f"unknown light_rig preset `{preset}` (expected {sorted(presets)})")
        out: list[ClipRef] = []
        for (suffix, kind, col, base_i, x, y, z, sh, sz), tr in zip(presets[key], tracks):
            out.append(
                self.light(
                    id=f"{prefix}_{suffix}",
                    kind=kind,
                    at=at,
                    dur=dur,
                    track=tr,
                    color=col,
                    intensity=round(base_i * intensity, 4),
                    x=x,
                    y=y,
                    z=z,
                    shadow=sh,
                    size=sz,
                )
            )
        return out

    def transition(
        self,
        from_clip: ClipRef | str,
        to_clip: ClipRef | str,
        *,
        id: str | None = None,
        fx: str = "dissolve@1",
        dur: str | int | float = "12f",
        align: str = "center",
        track: str | None = None,
        **params: Any,
    ) -> str:
        a = from_clip.id if isinstance(from_clip, ClipRef) else str(from_clip)
        b = to_clip.id if isinstance(to_clip, ClipRef) else str(to_clip)
        owner = track
        if owner is None:
            if isinstance(from_clip, ClipRef):
                owner = from_clip._node.track
            elif isinstance(to_clip, ClipRef):
                owner = to_clip._node.track
            else:
                for tr in self._tracks.values():
                    if any(c.id in (a, b) for c in tr.clips):
                        owner = tr.id
                        break
        if owner is None:
            raise ValueError(f"cannot determine owning track for transition from `{a}` to `{b}`")
        tr_id = id or self._next_id("tr")
        self._transitions.append(
            (tr_id, owner, a, b, fx, _fmt_time(dur, float(self.rate)), align, dict(params))
        )
        return tr_id

    def _emit_lines(self) -> list[str]:
        w, h = self.size
        hdr = f"sequence {self.id}"
        if self.name:
            hdr += f" name={_quote(self.name)}"
        hdr += f" rate={_fmt_num(self.rate)} size={w}x{h} audio={self.audio_hz}"
        lines = [hdr]
        for tid in self._track_order:
            tr = self._tracks[tid]
            tl = f"  track {tr.id} {tr.kind}"
            if tr.name:
                tl += f" name={_quote(tr.name)}"
            lines.append(tl)
            for clip in tr.clips:
                cl = f"    clip {clip.id} {clip.content} at={clip.at} dur={clip.dur}"
                if clip.name:
                    cl += f" name={_quote(clip.name)}"
                if clip.parent:
                    cl += f" parent={clip.parent}"
                lines.append(cl)
                if clip.props:
                    kv = " ".join(
                        f"{k}={_fmt_value(v, float(self.rate))}" for k, v in clip.props.items() if v is not None
                    )
                    if kv:
                        lines.append(f"      set {kv}")
                for fx_id, fx_params in clip.effects:
                    if fx_params:
                        fkv = " ".join(
                            f"{k}={_fmt_value(v, float(self.rate))}" for k, v in fx_params.items() if v is not None
                        )
                        lines.append(f"      fx {fx_id} {fkv}")
                    else:
                        lines.append(f"      fx {fx_id}")
            for tr_id, owner, a, b, fx, dur, align, params in self._transitions:
                if owner != tr.id:
                    continue
                tl = f"    transition {tr_id} from={a} to={b} fx={fx} dur={dur} align={align}"
                if params:
                    tl += " " + " ".join(
                        f"{k}={_fmt_value(v, float(self.rate))}" for k, v in params.items() if v is not None
                    )
                lines.append(tl)
        return lines


class Project:
    """Top-level Kerf project compiling Python code into canonical `.kerf` IR."""

    def __init__(
        self,
        name: str = "project",
        *,
        dir: str | Path | None = None,
        rate: int | float = 30,
        size: tuple[int, int] = (1280, 720),
        audio_hz: int = 48000,
    ) -> None:
        self.name = name
        default_dir = os.environ.get("KERF_PROJECT_DIR") or "."
        self.dir = Path(dir if dir is not None else default_dir).resolve()
        self.rate = rate
        self.size = size
        self.audio_hz = audio_hz
        self._media: list[str] = []
        self._sequences: dict[str, Sequence] = {}
        self._seq_order: list[str] = []

    def media(
        self,
        id: str,
        path: str | Path,
        *,
        rate: int | float | None = None,
        dur: str | int | float = "10s",
        video: tuple[int, int] | None = None,
        audio: str | None = None,
    ) -> str:
        """Declare a media asset line in the project."""
        r = self.rate if rate is None else rate
        line = f"media {id} path={_quote(str(path))} rate={_fmt_num(r)} dur={_fmt_time(dur, float(r))}"
        if video is not None:
            line += f" video={video[0]}x{video[1]}"
        if audio is not None:
            line += f" audio={audio}"
        self._media.append(line)
        return id

    def sequence(
        self,
        id: str = "main",
        *,
        rate: int | float | None = None,
        size: tuple[int, int] | None = None,
        audio_hz: int | None = None,
        name: str | None = None,
    ) -> Sequence:
        if id not in self._sequences:
            self._sequences[id] = Sequence(
                self,
                id=id,
                rate=self.rate if rate is None else rate,
                size=self.size if size is None else size,
                audio_hz=self.audio_hz if audio_hz is None else audio_hz,
                name=name,
            )
            self._seq_order.append(id)
        return self._sequences[id]

    def to_kerf(self) -> str:
        """Compile this project to canonical `kerf 1` declarative text."""
        lines = ["kerf 1", f"project name={_quote(self.name)}"]
        if self._media:
            lines.append("")
            lines.extend(self._media)
        for sid in self._seq_order:
            lines.append("")
            lines.extend(self._sequences[sid]._emit_lines())
        return "\n".join(lines) + "\n"

    def save(self, path: str | Path | None = None) -> Path:
        """Write `project.kerf` to disk."""
        target = Path(path) if path is not None else (self.dir / "project.kerf")
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(self.to_kerf(), encoding="utf-8")
        return target

    def _run_kerf(self, args: list[str]) -> subprocess.CompletedProcess[str]:
        kerf = _find_kerf_bin()
        proc = subprocess.run([kerf, *args], capture_output=True, text=True)
        if proc.returncode != 0:
            detail = "\n".join(s for s in (proc.stderr.strip(), proc.stdout.strip()) if s)
            raise RuntimeError(
                f"`kerf {' '.join(args)}` failed (code {proc.returncode}):\n{detail}"
            )
        return proc

    def check(self, path: str | Path | None = None, *, fix: bool = False) -> dict[str, Any]:
        doc = self.save(path)
        cmd = ["check", str(doc)]
        if fix:
            cmd.append("--fix")
        res = self._run_kerf(cmd)
        return json.loads(res.stdout)

    def inspect(
        self,
        *,
        at: str | int | float = "0f",
        sequence: str | None = None,
        path: str | Path | None = None,
    ) -> dict[str, Any]:
        doc = self.save(path)
        cmd = ["inspect", str(doc), "--at", _fmt_time(at, float(self.rate))]
        if sequence:
            cmd.extend(["--sequence", sequence])
        res = self._run_kerf(cmd)
        return json.loads(res.stdout)

    def frame(
        self,
        out: str | Path,
        *,
        at: str | int | float = "0f",
        sequence: str | None = None,
        pass_kind: str | None = None,
        gpu: bool = False,
        frames: int | None = None,
        sheet: int | None = None,
        scale: float | None = None,
        path: str | Path | None = None,
    ) -> Path:
        doc = self.save(path)
        out_p = Path(out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        cmd = ["frame", str(doc), "--at", _fmt_time(at, float(self.rate)), "--out", str(out_p)]
        if sequence:
            cmd.extend(["--sequence", sequence])
        if pass_kind:
            cmd.extend(["--pass", pass_kind])
        if gpu:
            cmd.append("--gpu")
        if frames is not None:
            cmd.extend(["--frames", str(int(frames))])
        if sheet is not None:
            cmd.extend(["--sheet", str(int(sheet))])
        if scale is not None:
            cmd.extend(["--scale", _fmt_num(scale)])
        self._run_kerf(cmd)
        return out_p

    def render(
        self,
        out: str | Path,
        *,
        sequence: str | None = None,
        pass_kind: str | None = None,
        preset: str | None = None,
        draft: bool = False,
        no_sound: bool = False,
        no_cache: bool = False,
        path: str | Path | None = None,
    ) -> Path:
        doc = self.save(path)
        out_p = Path(out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        cmd = ["render", str(doc), "--out", str(out_p)]
        if sequence:
            cmd.extend(["--sequence", sequence])
        if pass_kind:
            cmd.extend(["--pass", pass_kind])
        if preset is not None:
            cmd.extend(["--preset", preset])
        if draft:
            cmd.append("--draft")
        if no_sound:
            cmd.append("--no-sound")
        if no_cache:
            cmd.append("--no-cache")
        self._run_kerf(cmd)
        return out_p

    @staticmethod
    def register_instance(
        bank: str,
        clip_id: str,
        image: str | Path | bytes | object,
        *,
        id_rgb: tuple[int, int, int] | None = None,
        area_px: int = 0,
        kerf_gen_url: str = "http://127.0.0.1:8787",
        token: str | None = None,
    ) -> dict[str, Any]:
        """Register an instance visual crop into `kerf-gen`'s DriveBlox `InstanceMemoryBank`."""
        bank_clean = str(bank).strip()
        if not _SAFE_BANK_RE.match(bank_clean) or bank_clean in (".", ".."):
            raise ValueError(
                f"invalid DriveBlox memory bank name `{bank}` (expected [A-Za-z0-9][A-Za-z0-9._-]{{0,63}})"
            )
        parsed = urllib.parse.urlparse(kerf_gen_url)
        if parsed.scheme not in ("http", "https") or not parsed.netloc:
            raise ValueError(f"kerf_gen_url must be an http(s):// URL, got `{kerf_gen_url}`")
        if isinstance(image, (str, Path)):
            raw = Path(image).read_bytes()
        elif isinstance(image, (bytes, bytearray)):
            raw = bytes(image)
        else:
            buf = io.BytesIO()
            image.save(buf, format="PNG")  # type: ignore[attr-defined]
            raw = buf.getvalue()
        payload: dict[str, Any] = {
            "clip_id": clip_id,
            "image_b64": base64.b64encode(raw).decode("ascii"),
            "area_px": int(area_px),
        }
        if id_rgb is not None:
            payload["id_rgb"] = [int(id_rgb[0]), int(id_rgb[1]), int(id_rgb[2])]
        body = json.dumps(payload).encode("utf-8")
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        target_url = f"{kerf_gen_url.rstrip('/')}/v1/memory/{urllib.parse.quote(bank_clean, safe='')}"
        req = urllib.request.Request(target_url, data=body, headers=headers, method="POST")

        class _NoRedirect(urllib.request.HTTPRedirectHandler):
            def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
                raise urllib.error.HTTPError(
                    req.full_url, code, f"refused redirect to {newurl}", headers, fp
                )

        opener = urllib.request.OpenerDirector()
        opener.add_handler(urllib.request.ProxyHandler({}))
        opener.add_handler(urllib.request.HTTPHandler())
        opener.add_handler(urllib.request.HTTPSHandler())
        opener.add_handler(urllib.request.HTTPDefaultErrorHandler())
        opener.add_handler(_NoRedirect())
        try:
            with opener.open(req, timeout=30) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as err:
            err_body = err.read().decode("utf-8", errors="replace")
            raise RuntimeError(
                f"POST {target_url} failed with HTTP {err.code}: {err_body}"
            ) from err
