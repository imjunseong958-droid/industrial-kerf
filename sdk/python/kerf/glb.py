"""Pure-Python glTF 2.0 (.glb) procedural PBR 3D scene & texture builder.

Generates compact, valid binary `.glb` assets directly from standard Python with:
- Full glTF 2.0 PBR materials (`baseColorFactor`, embedded PNG `baseColorTexture`,
  `metallicFactor`, `roughnessFactor`, `emissiveFactor` + `KHR_materials_emissive_strength`,
  `doubleSided`, and `KHR_materials_unlit` for 1:1 unlit video/photo relief molds).
- Outward-wound right-handed Y-up primitives (`box`, `beveled_box`, `cylinder`, `cone`,
  `sphere`, `torus`, `plane`, `quad`, `tube`, `lathe`, `truss_beam`, and raw `mesh`).
- Hierarchical node groups and glTF keyframe animations.
- Fast procedural PBR textures (`tex_wood`, `tex_concrete`, `tex_checker`, `tex_stripes`,
  `tex_water`, `tex_gradient`, `tex_image`) via `numpy` + `PIL`.
- glTF 2.0 `extras` on the asset, nodes and materials, plus auxiliary embedded images
  (`Scene3D.add_texture`), and `read_glb` to read all of it back.

The writer is a pure function of what the scene was given: no timestamps, a fixed JSON key
order, and the same bytes whether NumPy is installed (fast `tobytes()` packing) or not.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import math
import struct
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Iterable, Sequence

try:
    import numpy as np
except ImportError:  # pragma: no cover
    np = None  # type: ignore[assignment]

try:
    from PIL import Image
except ImportError:  # pragma: no cover
    Image = None  # type: ignore[assignment]


Vec3 = tuple[float, float, float]

# Tests set this to run the stdlib packers on a machine that has NumPy, to compare the bytes.
_FORCE_STDLIB = False


def _np():
    """NumPy for the optional fast paths, or None when it is absent (or switched off by a test)."""
    return None if _FORCE_STDLIB else np


def _plain(values):
    """An array handed to the stdlib packers, as nested lists (exact for f32 and integers)."""
    if values is not None and _np() is None and hasattr(values, "tolist"):
        return values.tolist()
    return values


def _canonical_extras(value, where: str):
    """A plain-JSON copy of `value` with object keys sorted, so equal extras give equal bytes."""
    if isinstance(value, dict):
        out = {}
        for key in sorted(value, key=lambda k: (not isinstance(k, str), str(k))):
            if not isinstance(key, str):
                raise TypeError(f"{where}: extras object keys must be strings, got {key!r}")
            out[key] = _canonical_extras(value[key], where)
        return out
    if isinstance(value, (list, tuple)):
        return [_canonical_extras(v, where) for v in value]
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        return int(value)
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError(f"{where}: extras numbers must be finite, got {value!r}")
        return float(value)
    if hasattr(value, "tolist"):  # NumPy scalar or array
        return _canonical_extras(value.tolist(), where)
    raise TypeError(f"{where}: extras value {value!r} is not JSON")


def _srgb_to_linear(c: float) -> float:
    c = max(0.0, min(1.0, float(c)))
    return c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4


def _parse_color_linear_rgba(color: str | Sequence[float]) -> tuple[float, float, float, float]:
    """Convert `#rrggbb[aa]` or sRGB `(r, g, b[, a])` to linear RGBA."""
    if isinstance(color, str):
        s = color.strip().lstrip("#")
        if len(s) == 3:
            s = "".join(ch * 2 for ch in s) + "ff"
        elif len(s) == 4:
            s = "".join(ch * 2 for ch in s)
        elif len(s) == 6:
            s = s + "ff"
        if len(s) < 8:
            raise ValueError(f"invalid hex color `{color}`")
        r = int(s[0:2], 16) / 255.0
        g = int(s[2:4], 16) / 255.0
        b = int(s[4:6], 16) / 255.0
        a = int(s[6:8], 16) / 255.0
        return (_srgb_to_linear(r), _srgb_to_linear(g), _srgb_to_linear(b), max(0.0, min(1.0, a)))
    vals = [float(x) for x in color[:4]]
    rgb = vals[:3]
    if any(v > 1.0 for v in rgb):
        rgb = [v / 255.0 for v in rgb]
    a = 1.0
    if len(vals) >= 4:
        a = vals[3] / 255.0 if vals[3] > 1.0 else vals[3]
    return (_srgb_to_linear(rgb[0]), _srgb_to_linear(rgb[1]), _srgb_to_linear(rgb[2]), max(0.0, min(1.0, a)))


def _parse_color_linear(color: str | Sequence[float]) -> tuple[float, float, float]:
    """Convert `#rrggbb` or sRGB `(r, g, b)` (in `[0, 1]` or `[0, 255]`) to linear RGB."""
    r, g, b, _ = _parse_color_linear_rgba(color)
    return (r, g, b)


def _parse_rgb_u8(color: str | Sequence[float]) -> tuple[int, int, int]:
    if isinstance(color, str):
        s = color.strip().lstrip("#")
        if len(s) == 3:
            s = "".join(ch * 2 for ch in s)
        if len(s) < 6:
            raise ValueError(f"invalid hex color `{color}`")
        return (int(s[0:2], 16), int(s[2:4], 16), int(s[4:6], 16))
    vals = [float(x) for x in color[:3]]
    if all(v <= 1.0 for v in vals):
        return (
            max(0, min(255, int(round(vals[0] * 255)))),
            max(0, min(255, int(round(vals[1] * 255)))),
            max(0, min(255, int(round(vals[2] * 255)))),
        )
    return (
        max(0, min(255, int(round(vals[0])))),
        max(0, min(255, int(round(vals[1])))),
        max(0, min(255, int(round(vals[2])))),
    )


def _encode_png_rgb(arr_u8) -> bytes:
    """Encode a `(H, W, 3)` uint8 numpy array (or PIL Image) into PNG bytes."""
    if Image is None:
        raise RuntimeError("Pillow (`PIL`) is required to encode embedded glTF PNG textures")
    if isinstance(arr_u8, Image.Image):
        img = arr_u8.convert("RGB")
    else:
        img = Image.fromarray(np.asarray(arr_u8, dtype=np.uint8), mode="RGB")
    buf = io.BytesIO()
    img.save(buf, format="PNG", compress_level=3)
    return buf.getvalue()


def tex_image(source: bytes | str | Path | object) -> bytes:
    """Convert raw image bytes, a file path, PIL Image, or `(H,W,3)` uint8 array to PNG bytes."""
    if isinstance(source, (bytes, bytearray)):
        raw = bytes(source)
        if raw[:8] == b"\x89PNG\r\n\x1a\n":
            return raw
        if Image is None:
            raise RuntimeError("Pillow is required to transcode non-PNG image bytes")
        with Image.open(io.BytesIO(raw)) as im:
            return _encode_png_rgb(im)
    if isinstance(source, (str, Path)):
        p = Path(source)
        raw = p.read_bytes()
        if raw[:8] == b"\x89PNG\r\n\x1a\n":
            return raw
        if Image is None:
            raise RuntimeError("Pillow is required to transcode non-PNG image files")
        with Image.open(p) as im:
            return _encode_png_rgb(im)
    return _encode_png_rgb(source)


def _require_numpy() -> None:
    if np is None or Image is None:
        raise RuntimeError("Procedural texture generators require `numpy` and `Pillow`")


def tex_wood(
    w: int = 256,
    h: int = 256,
    base: str | Sequence[float] = "#c99254",
    grain: str | Sequence[float] = "#8f5b28",
    planks: int = 8,
    seed: int = 0,
) -> bytes:
    """Procedural PBR wood plank texture with longitudinal grain streaks & plank tone variation."""
    _require_numpy()
    rng = np.random.default_rng(seed)
    c0 = np.array(_parse_rgb_u8(base), dtype=np.float32)
    c1 = np.array(_parse_rgb_u8(grain), dtype=np.float32)
    y = np.linspace(0.0, 1.0, h, dtype=np.float32)[:, None]
    x = np.linspace(0.0, 1.0, w, dtype=np.float32)[None, :]
    plank_idx = np.floor(x * max(1, planks)).astype(np.int32) % max(1, planks)
    plank_tone = rng.uniform(0.86, 1.12, size=max(1, planks)).astype(np.float32)[plank_idx]
    plank_phase = rng.uniform(0.0, 6.283, size=max(1, planks)).astype(np.float32)[plank_idx]
    ring = np.sin((x * max(1, planks) * 9.0 + np.sin(y * 7.5 + plank_phase) * 0.55) * math.pi)
    fine = np.sin((x * max(1, planks) * 34.0 + y * 2.0 + plank_phase) * math.pi) * 0.25
    t = np.clip(0.5 + 0.35 * ring + fine, 0.0, 1.0)
    rgb = (c0 * (1.0 - t[..., None]) + c1 * t[..., None]) * plank_tone[..., None]
    # Crisp dark plank seams
    seam_x = (x[0] * max(1, planks)) % 1.0
    seam = (seam_x < 0.025) | (seam_x > 0.975)
    rgb[:, seam] *= 0.42
    # Cross joints staggered per plank
    joint_y = (y * 2.0 + (plank_idx % 2) * 0.5) % 1.0
    rgb[joint_y < 0.012] *= 0.50
    return _encode_png_rgb(np.clip(rgb, 0, 255).astype(np.uint8))


def tex_concrete(
    w: int = 256,
    h: int = 256,
    base: str | Sequence[float] = "#7d828c",
    speck: float = 0.14,
    tiles: int = 0,
    seed: int = 0,
) -> bytes:
    """Procedural concrete / asphalt / stone texture with multi-scale grain and optional joints."""
    _require_numpy()
    rng = np.random.default_rng(seed)
    c0 = np.array(_parse_rgb_u8(base), dtype=np.float32)
    fine = rng.normal(0.0, speck, size=(h, w, 1)).astype(np.float32)
    coarse_small = rng.normal(0.0, speck * 0.7, size=(max(4, h // 8), max(4, w // 8))).astype(
        np.float32
    )
    coarse_img = Image.fromarray(
        np.clip((coarse_small + 0.5) * 255.0, 0, 255).astype(np.uint8), mode="L"
    ).resize((w, h), Image.BILINEAR)
    coarse = (np.asarray(coarse_img, dtype=np.float32) / 255.0 - 0.5)[..., None]
    rgb = c0 * (1.0 + fine + coarse)
    if tiles > 0:
        y = np.linspace(0.0, 1.0, h, dtype=np.float32)[:, None]
        x = np.linspace(0.0, 1.0, w, dtype=np.float32)[None, :]
        gx = (x * tiles) % 1.0
        gy = (y * tiles) % 1.0
        rgb[(gx < 0.02) | (gy < 0.02)] *= 0.65
    return _encode_png_rgb(np.clip(rgb, 0, 255).astype(np.uint8))


def tex_checker(
    w: int = 256,
    h: int = 256,
    a: str | Sequence[float] = "#e8eaf0",
    b: str | Sequence[float] = "#2c3140",
    cells: int = 8,
) -> bytes:
    """Crisp procedural checkerboard texture."""
    _require_numpy()
    ca = np.array(_parse_rgb_u8(a), dtype=np.uint8)
    cb = np.array(_parse_rgb_u8(b), dtype=np.uint8)
    yi = (np.arange(h) * cells // h)[:, None]
    xi = (np.arange(w) * cells // w)[None, :]
    mask = ((xi + yi) & 1) == 0
    rgb = np.where(mask[..., None], ca, cb)
    return _encode_png_rgb(rgb)


def tex_stripes(
    w: int = 256,
    h: int = 256,
    a: str | Sequence[float] = "#202838",
    b: str | Sequence[float] = "#e84868",
    bands: int = 8,
    vertical: bool = False,
) -> bytes:
    """Procedural stripe texture (road markings, wallpapers, awnings, banners)."""
    _require_numpy()
    ca = np.array(_parse_rgb_u8(a), dtype=np.uint8)
    cb = np.array(_parse_rgb_u8(b), dtype=np.uint8)
    if vertical:
        idx = (np.arange(w) * bands // w)[None, :]
        mask = np.broadcast_to((idx & 1) == 0, (h, w))
    else:
        idx = (np.arange(h) * bands // h)[:, None]
        mask = np.broadcast_to((idx & 1) == 0, (h, w))
    rgb = np.where(mask[..., None], ca, cb)
    return _encode_png_rgb(rgb)


def tex_water(
    w: int = 256,
    h: int = 256,
    deep: str | Sequence[float] = "#1b4568",
    highlight: str | Sequence[float] = "#5ca0c8",
    seed: int = 0,
) -> bytes:
    """Procedural rippling water texture for rivers, bays, and pools."""
    _require_numpy()
    rng = np.random.default_rng(seed)
    c0 = np.array(_parse_rgb_u8(deep), dtype=np.float32)
    c1 = np.array(_parse_rgb_u8(highlight), dtype=np.float32)
    y = np.linspace(0.0, 2.0 * math.pi, h, dtype=np.float32)[:, None]
    x = np.linspace(0.0, 2.0 * math.pi, w, dtype=np.float32)[None, :]
    wave = (
        0.45 * np.sin(y * 14.0 + np.sin(x * 3.0) * 1.4)
        + 0.30 * np.sin(y * 23.0 - x * 4.0 + 1.1)
        + 0.25 * np.sin(y * 37.0 + x * 7.0 + 2.3)
    )
    shimmer = np.clip(0.45 + 0.45 * wave + rng.normal(0.0, 0.04, size=(h, w)), 0.0, 1.0)
    rgb = c0 * (1.0 - shimmer[..., None]) + c1 * shimmer[..., None]
    return _encode_png_rgb(np.clip(rgb, 0, 255).astype(np.uint8))


def tex_gradient(
    w: int = 256,
    h: int = 256,
    top: str | Sequence[float] = "#4a8ce0",
    bottom: str | Sequence[float] = "#e8f2fc",
    horizon: str | Sequence[float] | None = None,
) -> bytes:
    """Vertical gradient texture (skies, walls, environment panoramas)."""
    _require_numpy()
    ct = np.array(_parse_rgb_u8(top), dtype=np.float32)
    cb = np.array(_parse_rgb_u8(bottom), dtype=np.float32)
    t = np.linspace(0.0, 1.0, h, dtype=np.float32)[:, None, None]
    if horizon is None:
        col = ct * (1.0 - t) + cb * t
    else:
        ch = np.array(_parse_rgb_u8(horizon), dtype=np.float32)
        upper = ct * (1.0 - np.clip(t * 2.0, 0.0, 1.0)) + ch * np.clip(t * 2.0, 0.0, 1.0)
        lower = ch * (1.0 - np.clip((t - 0.5) * 2.0, 0.0, 1.0)) + cb * np.clip(
            (t - 0.5) * 2.0, 0.0, 1.0
        )
        col = np.where(t <= 0.5, upper, lower)
    rgb = np.broadcast_to(col, (h, w, 3))
    return _encode_png_rgb(np.clip(rgb, 0, 255).astype(np.uint8))


@dataclass(frozen=True)
class Material:
    """glTF 2.0 PBR surface material."""

    color: str | tuple[float, float, float] | tuple[float, float, float, float] = "#d8dce6"
    roughness: float = 0.55
    metallic: float = 0.0
    emissive: str | tuple[float, float, float] | None = None
    emissive_strength: float = 1.0
    texture: bytes | None = None
    double_sided: bool = False
    unlit: bool = False
    alpha: float | None = None
    alpha_mode: str | None = None
    alpha_cutoff: float | None = None
    # Written as the glTF material's `extras` (plain JSON; keys are sorted when written).
    extras: dict | None = field(default=None, hash=False)

    def _effective_rgba(self) -> tuple[float, float, float, float]:
        r, g, b, a = _parse_color_linear_rgba(self.color)
        if self.alpha is not None:
            a = max(0.0, min(1.0, float(self.alpha)))
        return (r, g, b, a)

    def _key(self) -> tuple:
        c = self._effective_rgba()
        em = _parse_color_linear(self.emissive) if self.emissive is not None else None
        tex_h = hashlib.sha256(self.texture).digest() if self.texture is not None else None
        am = self.alpha_mode.upper() if self.alpha_mode else ("BLEND" if c[3] < 0.999 else "OPAQUE")
        ac = round(float(self.alpha_cutoff), 4) if self.alpha_cutoff is not None else None
        return (
            tuple(round(v, 5) for v in c),
            round(max(0.045, min(1.0, float(self.roughness))), 4),
            round(max(0.0, min(1.0, float(self.metallic))), 4),
            tuple(round(v, 5) for v in em) if em is not None else None,
            round(max(0.0, float(self.emissive_strength)), 4),
            tex_h,
            bool(self.double_sided),
            bool(self.unlit),
            am,
            ac,
            json.dumps(_canonical_extras(self.extras, "Material.extras"), separators=(",", ":"), allow_nan=False)
            if self.extras is not None
            else None,
        )


def _euler_xyz_to_quat(rx_deg: float, ry_deg: float, rz_deg: float) -> tuple[float, float, float, float]:
    """Euler XYZ degrees -> unit quaternion `(x, y, z, w)` matching glTF node rotation."""
    hx = math.radians(rx_deg) * 0.5
    hy = math.radians(ry_deg) * 0.5
    hz = math.radians(rz_deg) * 0.5
    cx, sx = math.cos(hx), math.sin(hx)
    cy, sy = math.cos(hy), math.sin(hy)
    cz, sz = math.cos(hz), math.sin(hz)
    # q = qz * qy * qx
    x = sx * cy * cz - cx * sy * sz
    y = cx * sy * cz + sx * cy * sz
    z = cx * cy * sz - sx * sy * cz
    w = cx * cy * cz + sx * sy * sz
    return (x, y, z, w)


def _normalize3(v: Vec3) -> Vec3:
    l = math.sqrt(v[0] * v[0] + v[1] * v[1] + v[2] * v[2])
    if l < 1e-12:
        return (0.0, 1.0, 0.0)
    return (v[0] / l, v[1] / l, v[2] / l)


def _cross3(a: Vec3, b: Vec3) -> Vec3:
    return (
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    )


def _sub3(a: Vec3, b: Vec3) -> Vec3:
    return (a[0] - b[0], a[1] - b[1], a[2] - b[2])


def _add3(a: Vec3, b: Vec3) -> Vec3:
    return (a[0] + b[0], a[1] + b[1], a[2] + b[2])


def _scale3(a: Vec3, s: float) -> Vec3:
    return (a[0] * s, a[1] * s, a[2] * s)


def _compute_vertex_normals_numpy(xp, positions, indices):
    """`_compute_vertex_normals` in NumPy, or None when the input is not plain numeric arrays.

    Every float64 operation is done in the order the loop below does it (`bincount` adds a
    vertex's triangles one after another, as the loop does), so both give the same bytes.
    """
    try:
        p = xp.asarray(positions, dtype=xp.float64)
        idx = xp.asarray(indices)
    except (TypeError, ValueError):
        return None
    if p.ndim != 2 or p.shape[1] < 3 or idx.ndim != 1 or idx.dtype.kind not in "iu" or len(p) == 0:
        return None
    n_tri = idx.size // 3
    if n_tri == 0 or int(idx.min()) < 0 or int(idx.max()) >= len(p):
        return None
    tri = idx[: n_tri * 3].astype(xp.intp).reshape(-1, 3)
    p0 = p[tri[:, 0], :3]
    a = p[tri[:, 1], :3] - p0
    b = p[tri[:, 2], :3] - p0
    cross = (
        a[:, 1] * b[:, 2] - a[:, 2] * b[:, 1],
        a[:, 2] * b[:, 0] - a[:, 0] * b[:, 2],
        a[:, 0] * b[:, 1] - a[:, 1] * b[:, 0],
    )
    flat = tri.reshape(-1)
    acc = xp.empty((len(p), 3), dtype=xp.float64)
    for c in range(3):
        acc[:, c] = xp.bincount(flat, weights=xp.repeat(cross[c], 3), minlength=len(p))
    length = xp.sqrt(acc[:, 0] * acc[:, 0] + acc[:, 1] * acc[:, 1] + acc[:, 2] * acc[:, 2])
    flat_face = length < 1e-12
    with xp.errstate(divide="ignore", invalid="ignore"):
        out = acc / length[:, None]
    out[flat_face] = (0.0, 1.0, 0.0)
    return out


def _compute_vertex_normals(
    positions: Sequence[Vec3], indices: Sequence[int]
) -> Sequence[Vec3]:
    xp = _np()
    if xp is not None:
        fast = _compute_vertex_normals_numpy(xp, positions, indices)
        if fast is not None:
            return fast
    positions = _plain(positions)
    indices = _plain(indices)
    acc = [[0.0, 0.0, 0.0] for _ in range(len(positions))]
    for i in range(0, len(indices) - 2, 3):
        i0, i1, i2 = indices[i], indices[i + 1], indices[i + 2]
        p0, p1, p2 = positions[i0], positions[i1], positions[i2]
        n = _cross3(_sub3(p1, p0), _sub3(p2, p0))
        for idx in (i0, i1, i2):
            acc[idx][0] += n[0]
            acc[idx][1] += n[1]
            acc[idx][2] += n[2]
    return [_normalize3((a[0], a[1], a[2])) for a in acc]


class _BinBuilder:
    """Append-only 4-byte-aligned glTF binary buffer builder."""

    def __init__(self) -> None:
        self.buf = bytearray()
        self.views: list[dict] = []
        self.accessors: list[dict] = []

    def _align4(self) -> None:
        rem = len(self.buf) & 3
        if rem:
            self.buf.extend(b"\x00" * (4 - rem))

    def push_bytes(self, data: bytes, target: int | None = None) -> int:
        self._align4()
        offset = len(self.buf)
        self.buf.extend(data)
        self._align4()
        view: dict = {"buffer": 0, "byteOffset": offset, "byteLength": len(data)}
        if target is not None:
            view["target"] = target
        self.views.append(view)
        return len(self.views) - 1

    @staticmethod
    def _pack_f32_numpy(values, arity: int, with_bounds: bool):
        """`(bytes, count, bounds)` through NumPy, or None to leave the input to `_pack_f32_stdlib`."""
        xp = _np()
        if xp is None:
            return None
        try:
            arr = xp.asarray(values)
        except (TypeError, ValueError):
            return None
        if arr.dtype.kind not in "fiu" or arr.size == 0:
            return None
        if arity == 1:
            if arr.ndim != 1:
                return None
        elif arr.ndim != 2 or arr.shape[1] < arity:
            return None
        else:
            arr = arr[:, :arity]
        with xp.errstate(over="ignore", invalid="ignore"):
            packed = xp.ascontiguousarray(arr, dtype="<f4")
        if not bool(xp.isfinite(packed).all()):
            return None  # the stdlib packer decides what a non-finite or too-large value does
        bounds = None
        if with_bounds:
            # Bounds are taken from the values as given (not the rounded f32), as the stdlib path does.
            lo = arr.min(axis=0)
            hi = arr.max(axis=0)
            if arity == 1:
                bounds = ([float(lo) + 0.0], [float(hi) + 0.0])
            else:
                bounds = ([float(v) + 0.0 for v in lo], [float(v) + 0.0 for v in hi])
        return packed.tobytes(), int(arr.shape[0]), bounds

    @staticmethod
    def _pack_f32_stdlib(values, arity: int, with_bounds: bool):
        values = _plain(values)
        if arity == 1:
            flat = [float(v) for v in values]
            count = len(flat)
        else:
            flat = []
            count = len(values)
            for row in values:
                for c in range(arity):
                    flat.append(float(row[c]))
        raw = struct.pack(f"<{len(flat)}f", *flat) if flat else b""
        bounds = None
        if with_bounds and count > 0:
            # `+ 0.0` writes a negative zero bound as `0.0` whichever of the two zeros came first.
            if arity == 1:
                bounds = ([min(flat) + 0.0], [max(flat) + 0.0])
            else:
                bounds = (
                    [min(flat[c::arity]) + 0.0 for c in range(arity)],
                    [max(flat[c::arity]) + 0.0 for c in range(arity)],
                )
        return raw, count, bounds

    def push_f32_vec(
        self,
        values: Sequence[Sequence[float]] | Sequence[float],
        arity: int,
        with_bounds: bool = False,
        target: int | None = None,
    ) -> int:
        """Append float32 scalars or vectors; `values` may be nested sequences or a NumPy array."""
        packed = self._pack_f32_numpy(values, arity, with_bounds)
        if packed is None:
            packed = self._pack_f32_stdlib(values, arity, with_bounds)
        raw, count, bounds = packed
        bv = self.push_bytes(raw, target=target)
        type_name = {1: "SCALAR", 2: "VEC2", 3: "VEC3", 4: "VEC4"}[arity]
        acc: dict = {
            "bufferView": bv,
            "componentType": 5126,
            "count": count,
            "type": type_name,
        }
        if bounds is not None:
            acc["min"] = bounds[0]
            acc["max"] = bounds[1]
        self.accessors.append(acc)
        return len(self.accessors) - 1

    def push_indices(self, indices: Sequence[int], force_u32: bool = False) -> int:
        """Append triangle indices as u16 when they fit (u32 otherwise, or always with `force_u32`)."""
        raw = None
        xp = _np()
        if xp is not None:
            try:
                arr = xp.asarray(indices)
            except (TypeError, ValueError):
                arr = None
            if arr is not None and arr.ndim == 1 and arr.dtype.kind in "iu" and arr.size > 0:
                lo, hi = int(arr.min()), int(arr.max())
                if lo >= 0 and hi <= 0xFFFFFFFF:
                    count, min_idx, max_idx = int(arr.size), lo, hi
                    # glTF 2.0 §3.7.2.1 reserves 65535 (`0xFFFF`) for primitive restart in UNSIGNED_SHORT.
                    comp = 5125 if (force_u32 or max_idx >= 65535) else 5123
                    raw = arr.astype("<u4" if comp == 5125 else "<u2").tobytes()
        if raw is None:
            indices = _plain(indices)
            count = len(indices)
            min_idx = int(min(indices)) if count > 0 else 0
            max_idx = int(max(indices)) if count > 0 else 0
            if force_u32 or max_idx >= 65535:
                raw = struct.pack(f"<{count}I", *indices) if count else b""
                comp = 5125
            else:
                raw = struct.pack(f"<{count}H", *indices) if count else b""
                comp = 5123
        bv = self.push_bytes(raw, target=34963)
        self.accessors.append(
            {
                "bufferView": bv,
                "componentType": comp,
                "count": count,
                "type": "SCALAR",
                "min": [min_idx],
                "max": [max_idx],
            }
        )
        return len(self.accessors) - 1

    def push_u16_vec4(self, values: Sequence[Sequence[int]], target: int | None = 34962) -> int:
        raw = None
        xp = _np()
        if xp is not None:
            try:
                arr = xp.asarray(values)
            except (TypeError, ValueError):
                arr = None
            if (
                arr is not None
                and arr.ndim == 2
                and arr.shape[1] >= 4
                and arr.dtype.kind in "iu"
                and arr.size > 0
                and int(arr.min()) >= 0
                and int(arr.max()) <= 0xFFFF
            ):
                count = int(arr.shape[0])
                raw = xp.ascontiguousarray(arr[:, :4], dtype="<u2").tobytes()
        if raw is None:
            values = _plain(values)
            count = len(values)
            flat: list[int] = []
            for row in values:
                flat.extend((int(row[0]), int(row[1]), int(row[2]), int(row[3])))
            raw = struct.pack(f"<{len(flat)}H", *flat) if flat else b""
        bv = self.push_bytes(raw, target=target)
        self.accessors.append(
            {
                "bufferView": bv,
                "componentType": 5123,
                "count": count,
                "type": "VEC4",
            }
        )
        return len(self.accessors) - 1

    def push_mat4_f32(self, matrices: Sequence[Sequence[float]]) -> int:
        """Push column-major 4x4 float32 matrices (glTF `MAT4`, e.g., `inverseBindMatrices`)."""
        count = len(matrices)
        flat: list[float] = []
        for m in matrices:
            if len(m) != 16:
                raise ValueError(f"MAT4 entry requires 16 floats, got {len(m)}")
            flat.extend(float(v) for v in m)
        raw = struct.pack(f"<{len(flat)}f", *flat) if flat else b""
        # glTF 2.0 §3.7.3.1: inverseBindMatrices bufferViews must omit `target`.
        bv = self.push_bytes(raw, target=None)
        self.accessors.append(
            {
                "bufferView": bv,
                "componentType": 5126,
                "count": count,
                "type": "MAT4",
            }
        )
        return len(self.accessors) - 1


def _coerce_material(
    mat: Material | str | tuple[float, float, float] | tuple[float, float, float, float] | None,
    double_sided: bool | None = None,
) -> Material:
    if mat is None:
        return Material(double_sided=bool(double_sided)) if double_sided is not None else Material()
    if isinstance(mat, Material):
        if double_sided is not None and mat.double_sided != double_sided:
            return replace(mat, double_sided=double_sided)
        return mat
    return Material(color=mat, double_sided=bool(double_sided) if double_sided is not None else False)


def _flat_triangles(indices):
    """Triangle indices as one flat run, from that or from one row of three per triangle.

    A `(T, 3)` array of faces is how NumPy, trimesh and Blender hand a mesh over; a flat list
    is how glTF stores it. Either is taken, and anything else is said to be neither.
    """
    shape = getattr(indices, "shape", None)
    if shape is not None:
        if len(shape) == 1:
            return indices
        if len(shape) == 2 and shape[1] == 3:
            return indices.reshape(-1)
        raise ValueError(f"triangle indices are a flat run or one row of 3 per triangle, not an array of shape {tuple(shape)}")
    def is_row(row) -> bool:
        if isinstance(row, (list, tuple)):
            return True
        return getattr(row, "ndim", None) == 1

    if len(indices) > 0 and any(is_row(row) for row in indices):
        if not all(is_row(row) and len(row) == 3 for row in indices):
            raise ValueError("triangle indices given as rows must have 3 in every row")
        return [i for row in indices for i in row]
    return indices


def _index_range(indices) -> tuple[int, int]:
    """`(min, max)` of a non-empty index list or array."""
    xp = _np()
    if xp is not None and hasattr(indices, "dtype"):
        arr = xp.asarray(indices)
        if arr.dtype.kind in "iu" and arr.size > 0:
            return int(arr.min()), int(arr.max())
    return int(min(indices)), int(max(indices))


def _coerce_scale(scale: float | Sequence[float]) -> Vec3:
    if isinstance(scale, (int, float)):
        s = float(scale)
        return (s, s, s)
    return (float(scale[0]), float(scale[1]), float(scale[2]))


class Scene3D:
    """Declarative pure-Python 3D scene graph that compiles to binary glTF 2.0 (`.glb`).

    Coordinate system follows glTF 2.0 standard: `+X` right, `+Y` up, `+Z` toward viewer.
    """

    def __init__(self, name: str = "scene", asset_extras: dict | None = None) -> None:
        self.name = name
        # Written as the glTF `asset.extras` (plain JSON; keys are sorted when written).
        self.asset_extras: dict | None = asset_extras
        self._bin = _BinBuilder()
        self._nodes: list[dict] = []
        self._root_nodes: list[int] = []
        self._parent_stack: list[int] = []
        self._meshes: list[dict] = []
        self._materials: list[dict] = []
        self._material_cache: dict[tuple, int] = {}
        self._textures: list[dict] = []
        self._images: list[dict] = []
        self._image_cache: dict[bytes, int] = {}
        self._skins: list[dict] = []
        self._animations: list[dict] = []
        self._node_by_name: dict[str, int] = {}
        self._extensions_used: set[str] = set()

    def _register_texture(self, png_bytes: bytes) -> int:
        digest = hashlib.sha256(png_bytes).digest()
        if digest in self._image_cache:
            return self._image_cache[digest]
        bv = self._bin.push_bytes(png_bytes)
        img_idx = len(self._images)
        self._images.append({"bufferView": bv, "mimeType": "image/png"})
        tex_idx = len(self._textures)
        self._textures.append({"source": img_idx, "sampler": 0})
        self._image_cache[digest] = tex_idx
        return tex_idx

    def add_texture(self, png_bytes: bytes) -> int:
        """Embed a PNG as an image + texture and return the TEXTURE index.

        For images no standard material slot points at: put the returned index in a material's
        `extras` (e.g. `Material(extras={"specularImage": {"index": i}})`). The same bytes embed
        once, and textures are numbered in the order they are first added.
        """
        if not isinstance(png_bytes, (bytes, bytearray)):
            raise TypeError("add_texture expects encoded PNG bytes")
        return self._register_texture(bytes(png_bytes))

    def set_node_extras(self, node: int | str, extras: dict | None) -> None:
        """Set (or with None, remove) the glTF `extras` of a node given by index or name."""
        node_idx = self._node_by_name[node] if isinstance(node, str) else int(node)
        if node_idx < 0 or node_idx >= len(self._nodes):
            raise IndexError(f"set_node_extras index {node_idx} out of range [0, {len(self._nodes) - 1}]")
        if extras is None:
            self._nodes[node_idx].pop("extras", None)
        else:
            self._nodes[node_idx]["extras"] = _canonical_extras(extras, "node extras")

    def _register_material(self, mat: Material) -> int:
        key = mat._key()
        if key in self._material_cache:
            return self._material_cache[key]
        r, g, b, a = mat._effective_rgba()
        pbr: dict = {
            "baseColorFactor": [r, g, b, a],
            "metallicFactor": max(0.0, min(1.0, float(mat.metallic))),
            "roughnessFactor": max(0.045, min(1.0, float(mat.roughness))),
        }
        if mat.texture is not None:
            tex_idx = self._register_texture(mat.texture)
            pbr["baseColorTexture"] = {"index": tex_idx}
        entry: dict = {
            "pbrMetallicRoughness": pbr,
            "doubleSided": bool(mat.double_sided),
        }
        eff_alpha_mode = mat.alpha_mode.upper() if mat.alpha_mode else ("BLEND" if a < 0.999 else None)
        if eff_alpha_mode and eff_alpha_mode != "OPAQUE":
            entry["alphaMode"] = eff_alpha_mode
            if eff_alpha_mode == "MASK" and mat.alpha_cutoff is not None:
                entry["alphaCutoff"] = max(0.0, min(1.0, float(mat.alpha_cutoff)))
        exts: dict = {}
        if mat.emissive is not None:
            er, eg, eb = _parse_color_linear(mat.emissive)
            entry["emissiveFactor"] = [er, eg, eb]
            if mat.emissive_strength != 1.0:
                exts["KHR_materials_emissive_strength"] = {
                    "emissiveStrength": max(0.0, float(mat.emissive_strength))
                }
                self._extensions_used.add("KHR_materials_emissive_strength")
        if mat.unlit:
            exts["KHR_materials_unlit"] = {}
            self._extensions_used.add("KHR_materials_unlit")
        if exts:
            entry["extensions"] = exts
        if mat.extras is not None:
            entry["extras"] = _canonical_extras(mat.extras, "Material.extras")
        idx = len(self._materials)
        self._materials.append(entry)
        self._material_cache[key] = idx
        return idx

    def _add_node(
        self,
        name: str | None = None,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mesh_idx: int | None = None,
        extras: dict | None = None,
    ) -> int:
        node: dict = {}
        if name:
            node["name"] = name
        if mesh_idx is not None:
            node["mesh"] = mesh_idx
        if any(abs(v) > 1e-9 for v in pos):
            node["translation"] = [float(pos[0]), float(pos[1]), float(pos[2])]
        if any(abs(v) > 1e-9 for v in rot):
            qx, qy, qz, qw = _euler_xyz_to_quat(rot[0], rot[1], rot[2])
            node["rotation"] = [qx, qy, qz, qw]
        sc = _coerce_scale(scale)
        if any(abs(v - 1.0) > 1e-9 for v in sc):
            node["scale"] = [sc[0], sc[1], sc[2]]
        if extras is not None:
            node["extras"] = _canonical_extras(extras, "node extras")
        idx = len(self._nodes)
        self._nodes.append(node)
        if name:
            self._node_by_name[name] = idx
        if self._parent_stack:
            parent = self._nodes[self._parent_stack[-1]]
            parent.setdefault("children", []).append(idx)
        else:
            self._root_nodes.append(idx)
        return idx

    @contextlib.contextmanager
    def group(
        self,
        name: str | None = None,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        extras: dict | None = None,
    ):
        """Context manager grouping child geometry under a shared transform node."""
        idx = self._add_node(name=name, pos=pos, rot=rot, scale=scale, extras=extras)
        self._parent_stack.append(idx)
        try:
            yield idx
        finally:
            self._parent_stack.pop()

    def mesh(
        self,
        positions: Sequence[Vec3],
        indices: Sequence[int],
        *,
        normals: Sequence[Vec3] | None = None,
        uvs: Sequence[tuple[float, float]] | None = None,
        colors: Sequence[tuple[float, float, float]] | None = None,
        mat: Material | str | tuple[float, float, float] | None = None,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        name: str | None = None,
        extras: dict | None = None,
        indices_u32: bool = False,
    ) -> int:
        """Add an arbitrary indexed triangle mesh (right-handed CCW front faces).

        The arrays may be nested sequences or NumPy arrays; `indices` is a flat run or one row of
        three per triangle (a `(T, 3)` array of faces). `indices_u32` always
        stores 32-bit indices; otherwise 16-bit ones are used when they fit.
        """
        indices = _flat_triangles(indices)
        positions, indices, normals, uvs, colors = (_plain(v) for v in (positions, indices, normals, uvs, colors))
        if len(positions) == 0 or len(indices) == 0:
            raise ValueError("mesh requires non-empty positions and indices")
        if len(indices) % 3 != 0:
            raise ValueError(f"triangle mesh indices must be a multiple of 3, got {len(indices)}")
        n_pos = len(positions)
        lo_idx, hi_idx = _index_range(indices)
        if lo_idx < 0 or hi_idx >= n_pos:
            raise ValueError(f"mesh indices out of range [0, {n_pos - 1}]")
        if normals is not None and len(normals) != n_pos:
            raise ValueError(f"normals length {len(normals)} != positions length {n_pos}")
        if uvs is not None and len(uvs) != n_pos:
            raise ValueError(f"uvs length {len(uvs)} != positions length {n_pos}")
        if colors is not None and len(colors) != n_pos:
            raise ValueError(f"colors length {len(colors)} != positions length {n_pos}")
        material = _coerce_material(mat)
        mat_idx = self._register_material(material)
        nrm = normals if normals is not None else _compute_vertex_normals(positions, indices)
        pos_acc = self._bin.push_f32_vec(positions, 3, with_bounds=True, target=34962)
        nrm_acc = self._bin.push_f32_vec(nrm, 3, target=34962)
        idx_acc = self._bin.push_indices(indices, force_u32=indices_u32)
        attrs: dict = {"POSITION": pos_acc, "NORMAL": nrm_acc}
        if uvs is not None:
            attrs["TEXCOORD_0"] = self._bin.push_f32_vec(uvs, 2, target=34962)
        if colors is not None:
            attrs["COLOR_0"] = self._bin.push_f32_vec(colors, 3, target=34962)
        mesh_idx = len(self._meshes)
        self._meshes.append({"primitives": [{"attributes": attrs, "indices": idx_acc, "material": mat_idx}]})
        return self._add_node(name=name, pos=pos, rot=rot, scale=scale, mesh_idx=mesh_idx, extras=extras)

    def skinned_mesh(
        self,
        positions: Sequence[Vec3],
        indices: Sequence[int],
        *,
        joints: Sequence[tuple[int, int, int, int]],
        weights: Sequence[tuple[float, float, float, float]],
        joint_anchors: Sequence[Vec3],
        inverse_bind_matrices: Sequence[Sequence[float]] | None = None,
        joint_names: Sequence[str] | None = None,
        normals: Sequence[Vec3] | None = None,
        uvs: Sequence[tuple[float, float]] | None = None,
        colors: Sequence[tuple[float, float, float]] | None = None,
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
        joint_extras: Sequence[dict | None] | None = None,
        extras: dict | None = None,
        indices_u32: bool = False,
    ) -> tuple[int, list[int]]:
        """Add an indexed triangle mesh bound to a glTF 2.0 `SKIN` (for Dual-Quaternion Skinning).

        Each joint `k` rests at `joint_anchors[k]` with exact `inverseBindMatrices[k] = T(-anchor_k)`
        so at rest (`animation=None` or identity joint deltas) every vertex stays bit-identically at
        `positions[v]`. Returns `(mesh_node_idx, joint_node_indices)`.

        `inverse_bind_matrices`, where given, are those matrices already worked out: one
        column-major row of 16 for each joint.

        The arrays may be nested sequences or NumPy arrays. `joint_extras[k]` becomes joint node
        `k`'s glTF `extras`, `extras` the mesh node's.
        """
        indices = _flat_triangles(indices)
        positions, indices, joints, weights, normals, uvs, colors = (
            _plain(v) for v in (positions, indices, joints, weights, normals, uvs, colors)
        )
        n_pos = len(positions)
        if n_pos == 0 or len(indices) == 0:
            raise ValueError("skinned_mesh requires non-empty positions and indices")
        if len(indices) % 3 != 0:
            raise ValueError(f"triangle mesh indices must be a multiple of 3, got {len(indices)}")
        if len(joints) != n_pos or len(weights) != n_pos:
            raise ValueError(
                f"joints ({len(joints)}) and weights ({len(weights)}) must match positions ({n_pos})"
            )
        n_joints = len(joint_anchors)
        if n_joints == 0:
            raise ValueError("skinned_mesh requires at least one joint anchor")
        if n_joints > 65535:
            raise ValueError(f"skinned_mesh supports at most 65535 joints, got {n_joints}")
        joints_in_range = False
        xp = _np()
        if xp is not None and hasattr(joints, "dtype"):
            jarr = xp.asarray(joints)
            joints_in_range = bool(
                jarr.dtype.kind in "iu" and jarr.size > 0 and int(jarr.min()) >= 0 and int(jarr.max()) < n_joints
            )
        if not joints_in_range:
            for vi, jrow in enumerate(joints):
                for ji in jrow:
                    if ji < 0 or ji >= n_joints:
                        raise ValueError(
                            f"skinned_mesh vertex {vi} joint index {ji} out of range [0, {n_joints - 1}]"
                        )
        if inverse_bind_matrices is not None and len(inverse_bind_matrices) != n_joints:
            raise ValueError(
                f"inverse_bind_matrices length {len(inverse_bind_matrices)} != joint_anchors length {n_joints}"
            )
        if joint_names is not None and len(joint_names) != n_joints:
            raise ValueError(f"joint_names length {len(joint_names)} != joint_anchors length {n_joints}")
        if joint_extras is not None and len(joint_extras) != n_joints:
            raise ValueError(f"joint_extras length {len(joint_extras)} != joint_anchors length {n_joints}")

        material = _coerce_material(mat)
        mat_idx = self._register_material(material)
        nrm = normals if normals is not None else _compute_vertex_normals(positions, indices)
        pos_acc = self._bin.push_f32_vec(positions, 3, with_bounds=True, target=34962)
        nrm_acc = self._bin.push_f32_vec(nrm, 3, target=34962)
        idx_acc = self._bin.push_indices(indices, force_u32=indices_u32)
        joints_acc = self._bin.push_u16_vec4(joints, target=34962)
        weights_acc = self._bin.push_f32_vec(weights, 4, target=34962)
        attrs: dict = {
            "POSITION": pos_acc,
            "NORMAL": nrm_acc,
            "JOINTS_0": joints_acc,
            "WEIGHTS_0": weights_acc,
        }
        if uvs is not None:
            attrs["TEXCOORD_0"] = self._bin.push_f32_vec(uvs, 2, target=34962)
        if colors is not None:
            attrs["COLOR_0"] = self._bin.push_f32_vec(colors, 3, target=34962)

        joint_nodes: list[int] = []
        inv_bind_mats: list[list[float]] = []
        for k, anchor in enumerate(joint_anchors):
            ax, ay, az = float(anchor[0]), float(anchor[1]), float(anchor[2])
            jname = joint_names[k] if joint_names is not None else f"handle_{k}"
            jn = self._add_node(
                name=jname, pos=(ax, ay, az), extras=joint_extras[k] if joint_extras is not None else None
            )
            joint_nodes.append(jn)
            if inverse_bind_matrices is not None:
                inv_bind_mats.append([float(v) for v in inverse_bind_matrices[k]])
                continue
            # Column-major T(-anchor) so `T(anchor) * T(-anchor) = I` at bind pose.
            inv_bind_mats.append(
                [
                    1.0, 0.0, 0.0, 0.0,
                    0.0, 1.0, 0.0, 0.0,
                    0.0, 0.0, 1.0, 0.0,
                    -ax, -ay, -az, 1.0,
                ]
            )
        ibm_acc = self._bin.push_mat4_f32(inv_bind_mats)
        skin_idx = len(self._skins)
        self._skins.append({"joints": joint_nodes, "inverseBindMatrices": ibm_acc})

        mesh_idx = len(self._meshes)
        self._meshes.append({"primitives": [{"attributes": attrs, "indices": idx_acc, "material": mat_idx}]})
        mesh_node = self._add_node(name=name, mesh_idx=mesh_idx, extras=extras)
        self._nodes[mesh_node]["skin"] = skin_idx
        return (mesh_node, joint_nodes)

    def box(
        self,
        size: Vec3 = (1.0, 1.0, 1.0),
        *,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        uv_scale: tuple[float, float] = (1.0, 1.0),
        name: str | None = None,
    ) -> int:
        """Closed outward-wound axis-aligned box with per-face normals and UVs."""
        hx, hy, hz = size[0] * 0.5, size[1] * 0.5, size[2] * 0.5
        us, vs = uv_scale
        faces = [
            # +Z front
            ((-hx, hy, hz), (-hx, -hy, hz), (hx, -hy, hz), (hx, hy, hz), (0.0, 0.0, 1.0)),
            # -Z back
            ((hx, hy, -hz), (hx, -hy, -hz), (-hx, -hy, -hz), (-hx, hy, -hz), (0.0, 0.0, -1.0)),
            # +X right
            ((hx, hy, hz), (hx, -hy, hz), (hx, -hy, -hz), (hx, hy, -hz), (1.0, 0.0, 0.0)),
            # -X left
            ((-hx, hy, -hz), (-hx, -hy, -hz), (-hx, -hy, hz), (-hx, hy, hz), (-1.0, 0.0, 0.0)),
            # +Y top
            ((-hx, hy, -hz), (-hx, hy, hz), (hx, hy, hz), (hx, hy, -hz), (0.0, 1.0, 0.0)),
            # -Y bottom
            ((-hx, -hy, hz), (-hx, -hy, -hz), (hx, -hy, -hz), (hx, -hy, hz), (0.0, -1.0, 0.0)),
        ]
        positions: list[Vec3] = []
        normals: list[Vec3] = []
        uvs: list[tuple[float, float]] = []
        indices: list[int] = []
        for a, b, c, d, n in faces:
            base = len(positions)
            positions.extend((a, b, c, d))
            normals.extend((n, n, n, n))
            uvs.extend(((0.0, 0.0), (0.0, vs), (us, vs), (us, 0.0)))
            indices.extend((base, base + 1, base + 2, base, base + 2, base + 3))
        return self.mesh(
            positions,
            indices,
            normals=normals,
            uvs=uvs,
            mat=_coerce_material(mat),
            pos=pos,
            rot=rot,
            scale=scale,
            name=name,
        )

    def beveled_box(
        self,
        size: Vec3 = (1.0, 1.0, 1.0),
        bevel: float = 0.05,
        *,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        """Box with chamfered edges that catch crisp GGX specular rim highlights."""
        sx, sy, sz = abs(float(size[0])), abs(float(size[1])), abs(float(size[2]))
        if sx < 1e-6 or sy < 1e-6 or sz < 1e-6:
            raise ValueError(f"beveled_box requires positive extents, got {size}")
        b = max(0.0, min(float(bevel), min(sx, sy, sz) * 0.45))
        if b < 1e-5:
            return self.box((sx, sy, sz), pos=pos, rot=rot, scale=scale, mat=mat, name=name)
        hx, hy, hz = sx * 0.5, sy * 0.5, sz * 0.5
        ix, iy, iz = hx - b, hy - b, hz - b
        # Build flat-normal core faces + separate bevel strips and corner chamfers so flat box
        # faces keep crisp planar normals while every chamfer edge catches GGX specular highlights.
        positions: list[Vec3] = []
        normals: list[Vec3] = []
        uvs: list[tuple[float, float]] = []
        indices: list[int] = []

        def _add_quad(a: Vec3, b_pt: Vec3, c: Vec3, d: Vec3, n: Vec3) -> None:
            base = len(positions)
            nrm = _normalize3(n)
            positions.extend((a, b_pt, c, d))
            normals.extend((nrm, nrm, nrm, nrm))
            uvs.extend(((0.0, 0.0), (0.0, 1.0), (1.0, 1.0), (1.0, 0.0)))
            indices.extend((base, base + 1, base + 2, base, base + 2, base + 3))

        def _add_tri(a: Vec3, b_pt: Vec3, c: Vec3, n: Vec3) -> None:
            base = len(positions)
            nrm = _normalize3(n)
            positions.extend((a, b_pt, c))
            normals.extend((nrm, nrm, nrm))
            uvs.extend(((0.0, 0.0), (0.5, 1.0), (1.0, 0.0)))
            indices.extend((base, base + 1, base + 2))

        # 6 flat inset faces (exact outward axis normals)
        _add_quad((-ix, iy, hz), (-ix, -iy, hz), (ix, -iy, hz), (ix, iy, hz), (0.0, 0.0, 1.0))
        _add_quad((ix, iy, -hz), (ix, -iy, -hz), (-ix, -iy, -hz), (-ix, iy, -hz), (0.0, 0.0, -1.0))
        _add_quad((hx, iy, iz), (hx, -iy, iz), (hx, -iy, -iz), (hx, iy, -iz), (1.0, 0.0, 0.0))
        _add_quad((-hx, iy, -iz), (-hx, -iy, -iz), (-hx, -iy, iz), (-hx, iy, iz), (-1.0, 0.0, 0.0))
        _add_quad((-ix, hy, -iz), (-ix, hy, iz), (ix, hy, iz), (ix, hy, -iz), (0.0, 1.0, 0.0))
        _add_quad((-ix, -hy, iz), (-ix, -hy, -iz), (ix, -hy, -iz), (ix, -hy, iz), (0.0, -1.0, 0.0))

        # 4 vertical edge chamfers (±X, ±Z)
        _add_quad((ix, iy, hz), (ix, -iy, hz), (hx, -iy, iz), (hx, iy, iz), (1.0, 0.0, 1.0))
        _add_quad((hx, iy, -iz), (hx, -iy, -iz), (ix, -iy, -hz), (ix, iy, -hz), (1.0, 0.0, -1.0))
        _add_quad((-ix, iy, -hz), (-ix, -iy, -hz), (-hx, -iy, -iz), (-hx, iy, -iz), (-1.0, 0.0, -1.0))
        _add_quad((-hx, iy, iz), (-hx, -iy, iz), (-ix, -iy, hz), (-ix, iy, hz), (-1.0, 0.0, 1.0))

        # 4 top edge chamfers (+Y with ±Z, ±X)
        _add_quad((-ix, hy, iz), (-ix, iy, hz), (ix, iy, hz), (ix, hy, iz), (0.0, 1.0, 1.0))
        _add_quad((ix, hy, -iz), (ix, iy, -hz), (-ix, iy, -hz), (-ix, hy, -iz), (0.0, 1.0, -1.0))
        _add_quad((ix, hy, iz), (hx, iy, iz), (hx, iy, -iz), (ix, hy, -iz), (1.0, 1.0, 0.0))
        _add_quad((-ix, hy, -iz), (-hx, iy, -iz), (-hx, iy, iz), (-ix, hy, iz), (-1.0, 1.0, 0.0))

        # 4 bottom edge chamfers (-Y with ±Z, ±X)
        _add_quad((-ix, -iy, hz), (-ix, -hy, iz), (ix, -hy, iz), (ix, -iy, hz), (0.0, -1.0, 1.0))
        _add_quad((ix, -iy, -hz), (ix, -hy, -iz), (-ix, -hy, -iz), (-ix, -iy, -hz), (0.0, -1.0, -1.0))
        _add_quad((hx, -iy, iz), (ix, -hy, iz), (ix, -hy, -iz), (hx, -iy, -iz), (1.0, -1.0, 0.0))
        _add_quad((-hx, -iy, -iz), (-ix, -hy, -iz), (-ix, -hy, iz), (-hx, -iy, iz), (-1.0, -1.0, 0.0))

        # 8 triangular corner bevels (±X, ±Y, ±Z), outward-wound CCW
        for sx_s in (-1.0, 1.0):
            for sy_s in (-1.0, 1.0):
                for sz_s in (-1.0, 1.0):
                    p_x = (sx_s * hx, sy_s * iy, sz_s * iz)
                    p_y = (sx_s * ix, sy_s * hy, sz_s * iz)
                    p_z = (sx_s * ix, sy_s * iy, sz_s * hz)
                    n_c = (sx_s, sy_s, sz_s)
                    cr = _cross3(_sub3(p_y, p_x), _sub3(p_z, p_x))
                    if cr[0] * n_c[0] + cr[1] * n_c[1] + cr[2] * n_c[2] >= 0.0:
                        _add_tri(p_x, p_y, p_z, n_c)
                    else:
                        _add_tri(p_x, p_z, p_y, n_c)

        return self.mesh(
            positions,
            indices,
            normals=normals,
            uvs=uvs,
            mat=_coerce_material(mat),
            pos=pos,
            rot=rot,
            scale=scale,
            name=name,
        )

    def plane(
        self,
        width: float = 4.0,
        depth: float = 4.0,
        *,
        subdivs: tuple[int, int] = (1, 1),
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        uv_scale: tuple[float, float] = (1.0, 1.0),
        name: str | None = None,
    ) -> int:
        """Horizontal XZ surface facing `+Y` (floor, ground, lane, road, water)."""
        nx, nz = max(1, int(subdivs[0])), max(1, int(subdivs[1]))
        us, vs = uv_scale
        positions: list[Vec3] = []
        normals: list[Vec3] = []
        uvs: list[tuple[float, float]] = []
        indices: list[int] = []
        for iz in range(nz + 1):
            fz = iz / nz
            z = (fz - 0.5) * depth
            for ix in range(nx + 1):
                fx = ix / nx
                x = (fx - 0.5) * width
                positions.append((x, 0.0, z))
                normals.append((0.0, 1.0, 0.0))
                uvs.append((fx * us, fz * vs))
        row = nx + 1
        for iz in range(nz):
            for ix in range(nx):
                a = iz * row + ix
                b = a + 1
                c = a + row
                d = c + 1
                # Outward +Y (CCW viewed from +Y)
                indices.extend((a, c, d, a, d, b))
        return self.mesh(
            positions,
            indices,
            normals=normals,
            uvs=uvs,
            mat=_coerce_material(mat, double_sided=True),
            pos=pos,
            rot=rot,
            scale=scale,
            name=name,
        )

    def quad(
        self,
        width: float = 1.0,
        height: float = 1.0,
        *,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        uv_scale: tuple[float, float] = (1.0, 1.0),
        name: str | None = None,
    ) -> int:
        """Vertical XY quad facing `+Z` (wall, screen, poster, backdrop)."""
        hx, hy = width * 0.5, height * 0.5
        us, vs = uv_scale
        positions = [(-hx, hy, 0.0), (-hx, -hy, 0.0), (hx, -hy, 0.0), (hx, hy, 0.0)]
        normals = [(0.0, 0.0, 1.0)] * 4
        uvs = [(0.0, 0.0), (0.0, vs), (us, vs), (us, 0.0)]
        indices = [0, 1, 2, 0, 2, 3]
        return self.mesh(
            positions,
            indices,
            normals=normals,
            uvs=uvs,
            mat=_coerce_material(mat, double_sided=True),
            pos=pos,
            rot=rot,
            scale=scale,
            name=name,
        )

    def sphere(
        self,
        radius: float = 0.5,
        *,
        rings: int = 16,
        segments: int = 24,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        """Smooth UV sphere with outward analytical normals."""
        rings = max(4, rings)
        segments = max(6, segments)
        positions: list[Vec3] = []
        normals: list[Vec3] = []
        uvs: list[tuple[float, float]] = []
        indices: list[int] = []
        for r in range(rings + 1):
            v = r / rings
            phi = v * math.pi
            sp, cp = math.sin(phi), math.cos(phi)
            for s in range(segments + 1):
                u = s / segments
                theta = u * math.tau
                nx = sp * math.sin(theta)
                ny = cp
                nz = sp * math.cos(theta)
                positions.append((nx * radius, ny * radius, nz * radius))
                normals.append((nx, ny, nz))
                uvs.append((u, v))
        row = segments + 1
        for r in range(rings):
            for s in range(segments):
                a = r * row + s
                b = a + 1
                c = a + row
                d = c + 1
                if r > 0:
                    indices.extend((a, c, b))
                if r < rings - 1:
                    indices.extend((b, c, d))
        return self.mesh(
            positions,
            indices,
            normals=normals,
            uvs=uvs,
            mat=_coerce_material(mat),
            pos=pos,
            rot=rot,
            scale=scale,
            name=name,
        )

    def cylinder(
        self,
        radius: float = 0.5,
        height: float = 1.0,
        *,
        radius_top: float | None = None,
        segments: int = 24,
        capped: bool = True,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        """Cylinder / frustum along Y with smooth side normals and flat caps."""
        rb = float(radius)
        rt = rb if radius_top is None else float(radius_top)
        hy = height * 0.5
        segs = max(6, segments)
        slope = (rb - rt) / max(height, 1e-6)
        positions: list[Vec3] = []
        normals: list[Vec3] = []
        uvs: list[tuple[float, float]] = []
        indices: list[int] = []
        for s in range(segs + 1):
            u = s / segs
            th = u * math.tau
            sx, cz = math.sin(th), math.cos(th)
            n = _normalize3((sx, slope, cz))
            positions.append((sx * rt, hy, cz * rt))
            normals.append(n)
            uvs.append((u, 0.0))
            positions.append((sx * rb, -hy, cz * rb))
            normals.append(n)
            uvs.append((u, 1.0))
        for s in range(segs):
            a = s * 2
            b = a + 1
            c = a + 2
            d = a + 3
            if rb > 1e-6:
                indices.extend((a, b, d))
            if rt > 1e-6:
                indices.extend((a, d, c))
        if capped:
            if rt > 1e-6:
                tc = len(positions)
                positions.append((0.0, hy, 0.0))
                normals.append((0.0, 1.0, 0.0))
                uvs.append((0.5, 0.5))
                ring_start = len(positions)
                for s in range(segs):
                    th = (s / segs) * math.tau
                    sx, cz = math.sin(th), math.cos(th)
                    positions.append((sx * rt, hy, cz * rt))
                    normals.append((0.0, 1.0, 0.0))
                    uvs.append((0.5 + 0.5 * sx, 0.5 + 0.5 * cz))
                for s in range(segs):
                    indices.extend((tc, ring_start + s, ring_start + (s + 1) % segs))
            if rb > 1e-6:
                bc = len(positions)
                positions.append((0.0, -hy, 0.0))
                normals.append((0.0, -1.0, 0.0))
                uvs.append((0.5, 0.5))
                ring_start = len(positions)
                for s in range(segs):
                    th = (s / segs) * math.tau
                    sx, cz = math.sin(th), math.cos(th)
                    positions.append((sx * rb, -hy, cz * rb))
                    normals.append((0.0, -1.0, 0.0))
                    uvs.append((0.5 + 0.5 * sx, 0.5 + 0.5 * cz))
                for s in range(segs):
                    indices.extend((bc, ring_start + (s + 1) % segs, ring_start + s))
        return self.mesh(
            positions,
            indices,
            normals=normals,
            uvs=uvs,
            mat=_coerce_material(mat),
            pos=pos,
            rot=rot,
            scale=scale,
            name=name,
        )

    def cone(
        self,
        radius: float = 0.5,
        height: float = 1.0,
        *,
        segments: int = 24,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        return self.cylinder(
            radius=radius,
            height=height,
            radius_top=0.0,
            segments=segments,
            capped=True,
            pos=pos,
            rot=rot,
            scale=scale,
            mat=mat,
            name=name,
        )

    def torus(
        self,
        major: float = 0.5,
        minor: float = 0.15,
        *,
        major_segs: int = 28,
        minor_segs: int = 14,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        """Torus lying in the XZ plane (around Y axis)."""
        major_segs = max(3, int(major_segs))
        minor_segs = max(3, int(minor_segs))
        positions: list[Vec3] = []
        normals: list[Vec3] = []
        uvs: list[tuple[float, float]] = []
        indices: list[int] = []
        for i in range(major_segs + 1):
            u = i / major_segs
            phi = u * math.tau
            cp, sp = math.cos(phi), math.sin(phi)
            for j in range(minor_segs + 1):
                v = j / minor_segs
                th = v * math.tau
                ct, st = math.cos(th), math.sin(th)
                r = major + minor * ct
                positions.append((r * cp, minor * st, r * sp))
                normals.append((ct * cp, st, ct * sp))
                uvs.append((u, v))
        row = minor_segs + 1
        for i in range(major_segs):
            for j in range(minor_segs):
                a = i * row + j
                b = a + 1
                c = a + row
                d = c + 1
                indices.extend((a, b, d, a, d, c))
        return self.mesh(
            positions,
            indices,
            normals=normals,
            uvs=uvs,
            mat=_coerce_material(mat),
            pos=pos,
            rot=rot,
            scale=scale,
            name=name,
        )

    def lathe(
        self,
        profile_ry: Sequence[tuple[float, float]],
        *,
        segments: int = 24,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        scale: float | Vec3 = (1.0, 1.0, 1.0),
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        """Revolve a 2D `(radius, y)` profile (bottom-to-top) around the Y axis (bowling pins, lamps, vases)."""
        if len(profile_ry) < 2:
            raise ValueError("lathe profile requires at least 2 (radius, y) points")
        segs = max(6, segments)
        positions: list[Vec3] = []
        normals: list[Vec3] = []
        uvs: list[tuple[float, float]] = []
        indices: list[int] = []
        n_p = len(profile_ry)
        prof = [(max(1e-5, float(r)), float(y)) for r, y in profile_ry]
        # Normalize descending-Y profiles to ascending bottom-to-top so outward normals and CCW
        # winding are always outward-facing regardless of input profile order.
        if prof[-1][1] < prof[0][1]:
            prof.reverse()
        # Analytical smooth outward normals welded seamlessly across the u=0/u=1 UV seam.
        ring_slopes: list[tuple[float, float]] = []
        for j in range(n_p):
            j0 = max(0, j - 1)
            j1 = min(n_p - 1, j + 1)
            dr = prof[j1][0] - prof[j0][0]
            dy = prof[j1][1] - prof[j0][1]
            ln = math.hypot(dr, dy)
            if ln < 1e-12:
                ring_slopes.append((1.0, 0.0))
            else:
                # Outward normal for ascending y profile is (dy, -dr) normalized.
                ring_slopes.append((dy / ln, -dr / ln))
        for j, (r, y) in enumerate(prof):
            v = j / (n_p - 1)
            nr, ny = ring_slopes[j]
            for i in range(segs + 1):
                u = i / segs
                th = u * math.tau
                st, ct = math.sin(th), math.cos(th)
                positions.append((r * st, y, r * ct))
                normals.append(_normalize3((nr * st, ny, nr * ct)))
                uvs.append((u, 1.0 - v))
        row = segs + 1
        for j in range(n_p - 1):
            for i in range(segs):
                a = j * row + i
                b = a + 1
                c = a + row
                d = c + 1
                indices.extend((a, b, d, a, d, c))
        return self.mesh(
            positions,
            indices,
            normals=normals,
            uvs=uvs,
            mat=_coerce_material(mat),
            pos=pos,
            rot=rot,
            scale=scale,
            name=name,
        )

    def tube(
        self,
        points: Sequence[Vec3],
        radius: float | Sequence[float] = 0.04,
        *,
        segments: int = 10,
        capped: bool = True,
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        """Sweep a circular tube along a 3D polyline using minimal-rotation Bishop frames."""
        if len(points) < 2:
            raise ValueError("tube requires at least 2 points")
        if isinstance(radius, (int, float)):
            radii = [float(radius)] * len(points)
        else:
            radii = [float(r) for r in radius]
            if len(radii) != len(points):
                raise ValueError(
                    f"tube radius sequence length {len(radii)} != points length {len(points)}"
                )
        segs = max(4, int(segments))
        tangents: list[Vec3] = []
        for i in range(len(points)):
            if i == 0:
                t = _normalize3(_sub3(points[1], points[0]))
            elif i == len(points) - 1:
                t = _normalize3(_sub3(points[-1], points[-2]))
            else:
                t = _normalize3(_sub3(points[i + 1], points[i - 1]))
            tangents.append(t)
        # Initial normal orthogonal to tangents[0]
        ref = (0.0, 1.0, 0.0) if abs(tangents[0][1]) < 0.9 else (1.0, 0.0, 0.0)
        u_vec = _normalize3(_cross3(ref, tangents[0]))
        v_vec = _normalize3(_cross3(tangents[0], u_vec))
        positions: list[Vec3] = []
        normals: list[Vec3] = []
        uvs: list[tuple[float, float]] = []
        indices: list[int] = []
        for i, (pt, t, rad) in enumerate(zip(points, tangents, radii)):
            if i > 0:
                # Minimal-rotation Bishop parallel transport via Rodrigues rotation (never collapses
                # even when `t` swings onto the previous `u_vec` axis).
                t_prev = tangents[i - 1]
                axis = _cross3(t_prev, t)
                sin_a = math.sqrt(axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2])
                cos_a = max(-1.0, min(1.0, t_prev[0] * t[0] + t_prev[1] * t[1] + t_prev[2] * t[2]))
                if sin_a > 1e-8:
                    k_ax = (axis[0] / sin_a, axis[1] / sin_a, axis[2] / sin_a)
                    k_dot_u = k_ax[0] * u_vec[0] + k_ax[1] * u_vec[1] + k_ax[2] * u_vec[2]
                    k_x_u = _cross3(k_ax, u_vec)
                    u_rot = (
                        u_vec[0] * cos_a + k_x_u[0] * sin_a + k_ax[0] * k_dot_u * (1.0 - cos_a),
                        u_vec[1] * cos_a + k_x_u[1] * sin_a + k_ax[1] * k_dot_u * (1.0 - cos_a),
                        u_vec[2] * cos_a + k_x_u[2] * sin_a + k_ax[2] * k_dot_u * (1.0 - cos_a),
                    )
                    proj = u_rot[0] * t[0] + u_rot[1] * t[1] + u_rot[2] * t[2]
                    u_vec = _normalize3(_sub3(u_rot, _scale3(t, proj)))
                elif cos_a < 0.0:
                    # 180-degree reversal: flip `u_vec` smoothly around an orthogonal axis.
                    u_vec = _scale3(u_vec, -1.0)
                v_vec = _normalize3(_cross3(t, u_vec))
            v_coord = i / (len(points) - 1)
            for s in range(segs + 1):
                u_coord = s / segs
                th = u_coord * math.tau
                ct, st = math.cos(th), math.sin(th)
                n = _normalize3(_add3(_scale3(u_vec, ct), _scale3(v_vec, st)))
                positions.append(_add3(pt, _scale3(n, rad)))
                normals.append(n)
                uvs.append((u_coord, v_coord))
        row = segs + 1
        for i in range(len(points) - 1):
            for s in range(segs):
                a = i * row + s
                b = a + 1
                c = a + row
                d = c + 1
                indices.extend((a, b, d, a, d, c))
        if capped:
            # Separate flat-normal cap vertices so end-caps don't inherit radial side normals.
            n0 = _scale3(tangents[0], -1.0)
            c0 = len(positions)
            positions.append(points[0])
            normals.append(n0)
            uvs.append((0.5, 0.5))
            ring0 = len(positions)
            for s in range(segs):
                positions.append(positions[s])
                normals.append(n0)
                uvs.append((0.5, 0.5))
            for s in range(segs):
                indices.extend((c0, ring0 + (s + 1) % segs, ring0 + s))

            n1 = tangents[-1]
            c1 = len(positions)
            base = (len(points) - 1) * row
            positions.append(points[-1])
            normals.append(n1)
            uvs.append((0.5, 0.5))
            ring1 = len(positions)
            for s in range(segs):
                positions.append(positions[base + s])
                normals.append(n1)
                uvs.append((0.5, 0.5))
            for s in range(segs):
                indices.extend((c1, ring1 + s, ring1 + (s + 1) % segs))
        return self.mesh(positions, indices, normals=normals, uvs=uvs, mat=_coerce_material(mat), name=name)

    def strut(
        self,
        p0: Vec3,
        p1: Vec3,
        radius: float = 0.04,
        *,
        segments: int = 8,
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        """Structural beam/bar connecting `p0` to `p1` (trusses, cables, legs, handrails)."""
        return self.tube([p0, p1], radius=radius, segments=segments, capped=True, mat=mat, name=name)

    def truss_span(
        self,
        start: Vec3,
        end: Vec3,
        height: float = 1.0,
        width: float = 0.8,
        bays: int = 8,
        bar_radius: float = 0.045,
        *,
        mat: Material | str | tuple[float, float, float] | None = None,
        name: str | None = None,
    ) -> int:
        """Build a 3D Warren/Pratt steel bridge truss span in a single grouped node."""
        dx, dy, dz = _sub3(end, start)
        span = math.sqrt(dx * dx + dy * dy + dz * dz)
        if span < 1e-6:
            raise ValueError("truss_span requires distinct `start` and `end` points")
        fwd = (dx / span, dy / span, dz / span)
        ref_up = (0.0, 1.0, 0.0) if abs(fwd[1]) < 0.99 else (0.0, 0.0, 1.0)
        side = _normalize3(_cross3(fwd, ref_up))
        up = _normalize3(_cross3(side, fwd))
        hw = width * 0.5
        bays = max(1, bays)
        with self.group(name=name or "truss_span") as gid:
            for sgn in (-1.0, 1.0):
                off = _scale3(side, sgn * hw)
                b0 = _add3(start, off)
                b1 = _add3(end, off)
                t0 = _add3(b0, _scale3(up, height))
                t1 = _add3(b1, _scale3(up, height))
                # Top & bottom chords
                self.strut(b0, b1, radius=bar_radius * 1.2, mat=mat)
                self.strut(t0, t1, radius=bar_radius * 1.2, mat=mat)
                for i in range(bays + 1):
                    f = i / bays
                    bp = _add3(b0, _scale3(fwd, span * f))
                    tp = _add3(bp, _scale3(up, height))
                    self.strut(bp, tp, radius=bar_radius, mat=mat)
                    if i < bays:
                        bp_n = _add3(b0, _scale3(fwd, span * (i + 1) / bays))
                        tp_n = _add3(bp_n, _scale3(up, height))
                        if i % 2 == 0:
                            self.strut(bp, tp_n, radius=bar_radius * 0.85, mat=mat)
                        else:
                            self.strut(tp, bp_n, radius=bar_radius * 0.85, mat=mat)
            # Cross-bracing deck & top struts
            for i in range(bays + 1):
                f = i / bays
                mid_b = _add3(start, _scale3(fwd, span * f))
                mid_t = _add3(mid_b, _scale3(up, height))
                self.strut(
                    _add3(mid_b, _scale3(side, -hw)),
                    _add3(mid_b, _scale3(side, hw)),
                    radius=bar_radius * 0.9,
                    mat=mat,
                )
                self.strut(
                    _add3(mid_t, _scale3(side, -hw)),
                    _add3(mid_t, _scale3(side, hw)),
                    radius=bar_radius * 0.8,
                    mat=mat,
                )
        return gid

    def animate_node(
        self,
        node: int | str,
        times: Sequence[float],
        *,
        translations: Sequence[Vec3] | None = None,
        rotations_deg: Sequence[Vec3] | None = None,
        rotations_quat: Sequence[tuple[float, float, float, float]] | None = None,
        scales: Sequence[Vec3] | None = None,
        name: str = "anim",
    ) -> None:
        """Add glTF keyframe animation channels on a node by index or name.

        Multiple calls sharing the same `name` merge their channels into one animation clip so
        multi-joint harmonic cages play synchronously under a single glTF animation name.
        """
        if translations is None and rotations_deg is None and rotations_quat is None and scales is None:
            return
        if rotations_deg is not None and rotations_quat is not None:
            raise ValueError("animate_node accepts either `rotations_deg` or `rotations_quat`, not both")
        t_list = [float(t) for t in times]
        if not t_list:
            raise ValueError("animate_node requires non-empty `times`")
        if t_list[0] < 0.0 or any(not math.isfinite(t) for t in t_list):
            raise ValueError("animate_node `times` must be finite and >= 0")
        for i in range(1, len(t_list)):
            if t_list[i] < t_list[i - 1]:
                raise ValueError(f"animate_node `times` must be non-decreasing: {t_list[i]} < {t_list[i - 1]}")
        for label, seq in (
            ("translations", translations),
            ("rotations_deg", rotations_deg),
            ("rotations_quat", rotations_quat),
            ("scales", scales),
        ):
            if seq is not None and len(seq) != len(t_list):
                raise ValueError(f"animate_node `{label}` length {len(seq)} != times length {len(t_list)}")
        node_idx = self._node_by_name[node] if isinstance(node, str) else int(node)
        if node_idx < 0 or node_idx >= len(self._nodes):
            raise IndexError(f"animate_node index {node_idx} out of range [0, {len(self._nodes) - 1}]")
        time_acc = self._bin.push_f32_vec(t_list, 1, with_bounds=True)
        channels: list[dict] = []
        samplers: list[dict] = []
        if translations is not None:
            out_acc = self._bin.push_f32_vec(translations, 3)
            samplers.append({"input": time_acc, "output": out_acc, "interpolation": "LINEAR"})
            channels.append({"sampler": len(samplers) - 1, "target": {"node": node_idx, "path": "translation"}})
        if rotations_deg is not None or rotations_quat is not None:
            quats: list[tuple[float, float, float, float]] = []
            raw_quats = (
                [_euler_xyz_to_quat(r[0], r[1], r[2]) for r in rotations_deg]
                if rotations_deg is not None
                else [(float(q[0]), float(q[1]), float(q[2]), float(q[3])) for q in rotations_quat]  # type: ignore[union-attr]
            )
            for q in raw_quats:
                n = math.sqrt(q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3])
                if n > 1e-12:
                    q = (q[0] / n, q[1] / n, q[2] / n, q[3] / n)
                else:
                    q = (0.0, 0.0, 0.0, 1.0)
                # Enforce double-cover hemisphere continuity on S^3 so glTF SLERP never takes
                # the long 360-degree reverse arc across 180-degree rotation boundaries.
                if quats:
                    prev = quats[-1]
                    if prev[0] * q[0] + prev[1] * q[1] + prev[2] * q[2] + prev[3] * q[3] < 0.0:
                        q = (-q[0], -q[1], -q[2], -q[3])
                quats.append(q)
            out_acc = self._bin.push_f32_vec(quats, 4)
            samplers.append({"input": time_acc, "output": out_acc, "interpolation": "LINEAR"})
            channels.append({"sampler": len(samplers) - 1, "target": {"node": node_idx, "path": "rotation"}})
        if scales is not None:
            out_acc = self._bin.push_f32_vec(scales, 3)
            samplers.append({"input": time_acc, "output": out_acc, "interpolation": "LINEAR"})
            channels.append({"sampler": len(samplers) - 1, "target": {"node": node_idx, "path": "scale"}})
        if channels:
            existing = next((a for a in self._animations if a.get("name") == name), None)
            if existing is not None:
                base = len(existing["samplers"])
                existing["samplers"].extend(samplers)
                # glTF 2.0 §3.7.3.1 forbids two channels in the same animation targeting the same
                # `(node, path)`; replace any prior channel with the same target cleanly.
                new_targets = {(ch["target"]["node"], ch["target"]["path"]) for ch in channels}
                existing["channels"] = [
                    ch
                    for ch in existing["channels"]
                    if (ch["target"]["node"], ch["target"]["path"]) not in new_targets
                ]
                for ch in channels:
                    existing["channels"].append({"sampler": base + ch["sampler"], "target": ch["target"]})
            else:
                self._animations.append({"name": name, "channels": channels, "samplers": samplers})

    def to_glb_bytes(self) -> bytes:
        """Serialize the scene to a valid binary glTF 2.0 (`.glb`) byte buffer."""
        scene_obj: dict = {"name": self.name}
        if self._root_nodes:
            scene_obj["nodes"] = list(self._root_nodes)
        asset: dict = {"version": "2.0", "generator": "industrial-kerf-python-sdk"}
        if self.asset_extras is not None:
            asset["extras"] = _canonical_extras(self.asset_extras, "asset extras")
        gltf: dict = {
            "asset": asset,
            "scene": 0,
            "scenes": [scene_obj],
        }
        if self._nodes:
            gltf["nodes"] = self._nodes
        if self._meshes:
            gltf["meshes"] = self._meshes
        if self._materials:
            gltf["materials"] = self._materials
        if self._skins:
            gltf["skins"] = self._skins
        if len(self._bin.buf) > 0:
            gltf["buffers"] = [{"byteLength": len(self._bin.buf)}]
        if self._bin.views:
            gltf["bufferViews"] = self._bin.views
        if self._bin.accessors:
            gltf["accessors"] = self._bin.accessors
        if self._textures:
            gltf["textures"] = self._textures
            gltf["images"] = self._images
            gltf["samplers"] = [
                {"magFilter": 9729, "minFilter": 9987, "wrapS": 10497, "wrapT": 10497}
            ]
        if self._animations:
            gltf["animations"] = self._animations
        if self._extensions_used:
            gltf["extensionsUsed"] = sorted(self._extensions_used)

        return _encode_glb(gltf, bytes(self._bin.buf))

    def save(self, path: str | Path) -> Path:
        """Write binary `.glb` to disk and return the resolved `Path`."""
        p = Path(path)
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(self.to_glb_bytes())
        return p


def _encode_glb(gltf: dict, bin_chunk: bytes) -> bytes:
    """The GLB container for a glTF JSON object and its (possibly empty) binary buffer."""
    json_bytes = json.dumps(gltf, separators=(",", ":"), allow_nan=False).encode("utf-8")
    json_bytes += b" " * (-len(json_bytes) & 3)
    if len(bin_chunk) > 0:
        bin_bytes = bin_chunk + b"\x00" * (-len(bin_chunk) & 3)
        total_len = 12 + 8 + len(json_bytes) + 8 + len(bin_bytes)
        header = struct.pack("<III", _GLB_MAGIC, 2, total_len)
        json_hdr = struct.pack("<II", len(json_bytes), _GLB_CHUNK_JSON)
        bin_hdr = struct.pack("<II", len(bin_bytes), _GLB_CHUNK_BIN)
        return header + json_hdr + json_bytes + bin_hdr + bin_bytes
    total_len = 12 + 8 + len(json_bytes)
    header = struct.pack("<III", _GLB_MAGIC, 2, total_len)
    json_hdr = struct.pack("<II", len(json_bytes), _GLB_CHUNK_JSON)
    return header + json_hdr + json_bytes


_GLB_MAGIC = 0x46546C67
_GLB_CHUNK_JSON = 0x4E4F534A
_GLB_CHUNK_BIN = 0x004E4942

# glTF componentType -> (struct code, NumPy dtype, byte size)
_GLB_COMPONENTS = {
    5120: ("b", "<i1", 1),
    5121: ("B", "<u1", 1),
    5122: ("h", "<i2", 2),
    5123: ("H", "<u2", 2),
    5125: ("I", "<u4", 4),
    5126: ("f", "<f4", 4),
}
_GLB_TYPE_ARITY = {"SCALAR": 1, "VEC2": 2, "VEC3": 3, "VEC4": 4, "MAT2": 4, "MAT3": 9, "MAT4": 16}
_GLB_OBJECT_LISTS = (
    "accessors",
    "animations",
    "bufferViews",
    "buffers",
    "images",
    "materials",
    "meshes",
    "nodes",
    "samplers",
    "scenes",
    "skins",
    "textures",
)


def _glb_count(value, what: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise ValueError(f"malformed GLB: {what} must be a non-negative integer, got {value!r}")
    return value


class GlbDocument:
    """A binary glTF 2.0 file read by `read_glb`: the parsed JSON, the BIN chunk, and accessors to both.

    `json` is the glTF JSON object exactly as parsed (key order kept) and `bin` the binary buffer
    (`b""` when the file has none). Every helper raises `ValueError` for a file that does not
    hold together (an index out of range, a view that runs past the buffer, ...).
    """

    def __init__(self, gltf: dict, bin_chunk: bytes) -> None:
        self.json = gltf
        self.bin = bin_chunk

    def _item(self, collection: str, index) -> dict:
        items = self.json.get(collection)
        if isinstance(index, bool) or not isinstance(index, int):
            raise ValueError(f"malformed GLB: {collection} index must be an integer, got {index!r}")
        if not isinstance(items, list) or index < 0 or index >= len(items):
            size = len(items) if isinstance(items, list) else 0
            raise ValueError(f"malformed GLB: {collection}[{index}] does not exist ({size} entries)")
        return items[index]

    @staticmethod
    def _extras(entry: dict):
        extras = entry.get("extras")
        return extras if isinstance(extras, dict) else None

    @property
    def asset_extras(self) -> dict | None:
        """`asset.extras`, or None when the file has none."""
        return self._extras(self.json["asset"])

    def node_extras(self, index: int) -> dict | None:
        """`nodes[index].extras`, or None when that node has none."""
        return self._extras(self._item("nodes", index))

    def material_extras(self, index: int) -> dict | None:
        """`materials[index].extras`, or None when that material has none."""
        return self._extras(self._item("materials", index))

    def _view_bytes(self, index) -> tuple[int, int, dict]:
        """`(start, length, view)` of a bufferView, checked against the BIN chunk."""
        view = self._item("bufferViews", index)
        if view.get("buffer", 0) != 0:
            raise ValueError(f"malformed GLB: bufferViews[{index}] uses a buffer other than the embedded one")
        start = _glb_count(view.get("byteOffset", 0), f"bufferViews[{index}].byteOffset")
        length = _glb_count(view.get("byteLength"), f"bufferViews[{index}].byteLength")
        if start + length > len(self.bin):
            raise ValueError(
                f"malformed GLB: bufferViews[{index}] covers bytes {start}..{start + length} "
                f"of a {len(self.bin)}-byte buffer"
            )
        return start, length, view

    def accessor(self, index: int):
        """The data of `accessors[index]`.

        With NumPy installed: a read-only array of shape `(count,)` for `SCALAR` and
        `(count, components)` otherwise, in the stored component type. Without it: a list of
        numbers for `SCALAR` and a list of tuples otherwise.
        """
        acc = self._item("accessors", index)
        where = f"accessors[{index}]"
        if "sparse" in acc:
            raise ValueError(f"unsupported GLB: {where} is sparse")
        component = acc.get("componentType")
        if isinstance(component, bool) or not isinstance(component, int) or component not in _GLB_COMPONENTS:
            raise ValueError(f"malformed GLB: {where}.componentType {component!r} is not a glTF component type")
        kind = acc.get("type")
        if not isinstance(kind, str) or kind not in _GLB_TYPE_ARITY:
            raise ValueError(f"malformed GLB: {where}.type {kind!r} is not a glTF accessor type")
        code, dtype, size = _GLB_COMPONENTS[component]
        arity = _GLB_TYPE_ARITY[kind]
        if kind.startswith("MAT") and size < 4:
            raise ValueError(f"unsupported GLB: {where} is a matrix of {size}-byte components")
        count = _glb_count(acc.get("count"), f"{where}.count")
        element = arity * size
        xp = _np()
        if "bufferView" not in acc:
            # glTF 2.0 §3.6.2: an accessor without a bufferView is all zeros.
            if count * element > 1 << 31:
                raise ValueError(f"malformed GLB: {where} declares {count} elements with no data")
            if xp is not None:
                out = xp.zeros((count,) if arity == 1 else (count, arity), dtype=dtype)
                out.setflags(write=False)
                return out
            zero = 0.0 if code == "f" else 0
            return [zero] * count if arity == 1 else [(zero,) * arity] * count
        start, length, view = self._view_bytes(acc["bufferView"])
        offset = start + _glb_count(acc.get("byteOffset", 0), f"{where}.byteOffset")
        stride = view.get("byteStride")
        stride = element if stride is None else _glb_count(stride, f"bufferViews[{acc['bufferView']}].byteStride")
        if count > 0 and stride < element:
            raise ValueError(f"malformed GLB: {where} elements are {element} bytes but its stride is {stride}")
        needed = stride * (count - 1) + element if count > 0 else 0
        if offset + needed > start + length:
            raise ValueError(
                f"malformed GLB: {where} needs {needed} bytes at {offset - start} of a {length}-byte bufferView"
            )
        if xp is not None:
            if stride == element or count == 0:
                out = xp.frombuffer(self.bin, dtype=dtype, count=count * arity, offset=offset)
                return out if arity == 1 else out.reshape(count, arity)
            out = xp.ndarray((count, arity), dtype=dtype, buffer=self.bin, offset=offset, strides=(stride, size)).copy()
            out.setflags(write=False)
            return out[:, 0] if arity == 1 else out
        if stride == element or count == 0:
            flat = struct.unpack_from(f"<{count * arity}{code}", self.bin, offset)
        else:
            flat = tuple(
                v for i in range(count) for v in struct.unpack_from(f"<{arity}{code}", self.bin, offset + i * stride)
            )
        if arity == 1:
            return list(flat)
        return [flat[i : i + arity] for i in range(0, count * arity, arity)]

    def meshes(self) -> list[dict]:
        """Every triangle primitive a node shows, as arrays to compute on.

        One entry per primitive of each node that has a mesh: `node` (its index), `name`,
        `material` (index, or None), `positions` `(N, 3)`, `triangles` `(T, 3)`, and `normals`,
        `uvs`, `colors` where the file has them (None otherwise). Positions are the mesh's own,
        before its node's transform, which is in `json["nodes"][node]`. A primitive with no
        indices is read as its vertices in order; one that is not triangles is left out. With
        NumPy the arrays are read-only views of the file: `.copy()` one to change it.
        """
        xp = _np()
        found: list[dict] = []
        nodes = self.json.get("nodes")
        for node_index, node in enumerate(nodes if isinstance(nodes, list) else []):
            if "mesh" not in node:
                continue
            where = f"nodes[{node_index}]'s mesh"
            mesh = self._item("meshes", node["mesh"])
            primitives = mesh.get("primitives", [])
            if not isinstance(primitives, list):
                raise ValueError(f"malformed GLB: the primitives of {where} are not a list")
            for primitive in primitives:
                attributes = primitive.get("attributes") if isinstance(primitive, dict) else None
                if not isinstance(attributes, dict):
                    raise ValueError(f"malformed GLB: a primitive of {where} has no attributes")
                if primitive.get("mode", 4) != 4 or "POSITION" not in attributes:
                    continue

                def read(key: str, kind: str):
                    if key not in attributes:
                        return None
                    if self._item("accessors", attributes[key]).get("type") != kind:
                        raise ValueError(f"malformed GLB: {key} of {where} is not {kind}")
                    return self.accessor(attributes[key])

                positions = read("POSITION", "VEC3")
                count = len(positions)
                if "indices" in primitive:
                    declared = self._item("accessors", primitive["indices"])
                    if declared.get("type") != "SCALAR" or declared.get("componentType") not in (5121, 5123, 5125):
                        raise ValueError(f"malformed GLB: the indices of {where} are not unsigned integers")
                    flat = self.accessor(primitive["indices"])
                    if len(flat) > 0 and int(max(flat) if xp is None else flat.max()) >= count:
                        raise ValueError(f"malformed GLB: the indices of {where} reach past its {count} vertices")
                elif xp is not None:
                    flat = xp.arange(count, dtype=xp.uint32)
                    flat.setflags(write=False)
                else:
                    flat = list(range(count))
                if len(flat) % 3 != 0:
                    raise ValueError(f"malformed GLB: a triangle primitive of {where} has {len(flat)} indices")
                if xp is not None:
                    triangles = flat.reshape(-1, 3)
                else:
                    triangles = [tuple(flat[i : i + 3]) for i in range(0, len(flat), 3)]
                found.append(
                    {
                        "node": node_index,
                        "name": node.get("name", mesh.get("name")),
                        "material": primitive.get("material"),
                        "positions": positions,
                        "triangles": triangles,
                        "normals": read("NORMAL", "VEC3"),
                        "uvs": read("TEXCOORD_0", "VEC2"),
                        "colors": self.accessor(attributes["COLOR_0"]) if "COLOR_0" in attributes else None,
                    }
                )
        return found

    def image_bytes(self, index: int) -> bytes:
        """The encoded bytes (PNG, JPEG, ...) of the embedded `images[index]`."""
        image = self._item("images", index)
        if "bufferView" in image:
            start, length, _view = self._view_bytes(image["bufferView"])
            return bytes(self.bin[start : start + length])
        uri = image.get("uri")
        if isinstance(uri, str) and uri.startswith("data:") and ";base64," in uri:
            import base64
            import binascii

            try:
                return base64.b64decode(uri.split(";base64,", 1)[1], validate=True)
            except (binascii.Error, ValueError) as err:
                raise ValueError(f"malformed GLB: images[{index}] has a broken data URI: {err}") from None
        raise ValueError(f"unsupported GLB: images[{index}] is not embedded in the file")

    def texture_image_bytes(self, index: int) -> bytes:
        """The encoded bytes of the image `textures[index]` shows."""
        texture = self._item("textures", index)
        if "source" not in texture:
            raise ValueError(f"malformed GLB: textures[{index}] has no source image")
        return self.image_bytes(texture["source"])

    def to_glb_bytes(self) -> bytes:
        """Write the document back out; a file this module wrote comes back byte for byte."""
        return _encode_glb(self.json, self.bin)


def read_glb(source: bytes | bytearray | memoryview | str | Path) -> GlbDocument:
    """Read a binary glTF 2.0 file (a path, or its bytes) into a `GlbDocument`.

    Checks the container (magic, version 2, declared lengths, 4-byte chunk padding, a JSON chunk
    first) and that the JSON is a glTF object whose collections are lists of objects and whose
    buffer fits the BIN chunk. Raises `ValueError` saying what is wrong with a malformed file.
    """
    if isinstance(source, (bytes, bytearray, memoryview)):
        data = bytes(source)
    else:
        data = Path(source).read_bytes()
    if len(data) < 12:
        raise ValueError(f"malformed GLB: {len(data)} bytes is shorter than the 12-byte header")
    magic, version, total = struct.unpack_from("<III", data, 0)
    if magic != _GLB_MAGIC:
        raise ValueError("malformed GLB: the file does not start with the magic `glTF`")
    if version != 2:
        raise ValueError(f"unsupported GLB: container version {version} (only version 2 is read)")
    if total != len(data):
        raise ValueError(f"malformed GLB: the header declares {total} bytes but the file has {len(data)}")
    gltf_bytes = None
    bin_chunk = b""
    seen_bin = False
    offset = 12
    index = 0
    while offset < len(data):
        if offset + 8 > len(data):
            raise ValueError(f"malformed GLB: chunk {index} header runs past the end of the file")
        length, kind = struct.unpack_from("<II", data, offset)
        offset += 8
        if length & 3:
            raise ValueError(f"malformed GLB: chunk {index} is {length} bytes, not padded to a multiple of 4")
        if offset + length > len(data):
            raise ValueError(f"malformed GLB: chunk {index} declares {length} bytes but only {len(data) - offset} follow")
        if index == 0:
            if kind != _GLB_CHUNK_JSON:
                raise ValueError("malformed GLB: the first chunk is not the JSON chunk")
            gltf_bytes = data[offset : offset + length]
        elif index == 1 and kind == _GLB_CHUNK_BIN:
            bin_chunk = data[offset : offset + length]
            seen_bin = True
        elif kind in (_GLB_CHUNK_JSON, _GLB_CHUNK_BIN):
            raise ValueError(f"malformed GLB: chunk {index} repeats or misplaces a JSON/BIN chunk")
        offset += length
        index += 1
    if gltf_bytes is None:
        raise ValueError("malformed GLB: the file has no JSON chunk")
    try:
        gltf = json.loads(gltf_bytes.decode("utf-8"))
    except RecursionError:
        raise ValueError("malformed GLB: the JSON chunk nests too deeply") from None
    except ValueError as err:  # UnicodeDecodeError and JSONDecodeError are both ValueError
        raise ValueError(f"malformed GLB: the JSON chunk does not parse: {err}") from None
    if not isinstance(gltf, dict):
        raise ValueError("malformed GLB: the JSON chunk is not an object")
    asset = gltf.get("asset")
    if not isinstance(asset, dict) or not isinstance(asset.get("version"), str):
        raise ValueError("malformed GLB: the JSON has no `asset.version`")
    for key in _GLB_OBJECT_LISTS:
        items = gltf.get(key)
        if items is None:
            continue
        if not isinstance(items, list) or not all(isinstance(item, dict) for item in items):
            raise ValueError(f"malformed GLB: `{key}` must be a list of objects")
    buffers = gltf.get("buffers") or []
    if buffers:
        declared = _glb_count(buffers[0].get("byteLength"), "buffers[0].byteLength")
        if "uri" not in buffers[0]:
            if not seen_bin:
                raise ValueError("malformed GLB: the JSON declares an embedded buffer but the file has no BIN chunk")
            if declared > len(bin_chunk):
                raise ValueError(
                    f"malformed GLB: buffers[0] declares {declared} bytes but the BIN chunk has {len(bin_chunk)}"
                )
            # Drop the chunk's alignment padding so `bin` is exactly the declared buffer.
            if len(bin_chunk) - declared < 4:
                bin_chunk = bin_chunk[:declared]
    return GlbDocument(gltf, bin_chunk)
