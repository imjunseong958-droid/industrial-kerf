"""Sovereign 4D World Engine SDK for Industrial Kerf (Non-Gaussian Unified Matrix World).

Unifies footage-extracted 3D layers (static background shell + dynamic foreground objects),
procedural Python `Scene3D` creations, lights, cameras, and 3D titles in a single metric Kerf
world coordinate frame (`+X` right, `+Y` down, `+Z` away, units of frame height `H = 1.0`).

Core guarantees:
1. **Zero-Edit Identity**: Unprojection and glTF centering match `kerf-geom::place::Camera::of`
   and `kerf-compose`'s `Mesh::fitted` algebraically, so zero-edit re-renders (`unlit_footage`)
   reproduce the original footage pixels accurately.
2. **Sovereign Object & Internal Deformation Control**: Every object shares one uniform matrix
   interface (`offset_se3`, `set_pose`, `handle(k).rotate_deg/translate`, `set_material_mode`,
   `set_collider`, `parent_to`, `retime`). Extracted foreground objects carry topology-agnostic
   harmonic $K$-handle cages compiled to standard glTF 2.0 `SKIN` and evaluated by Kerf's native
   Dual-Quaternion Skinning (`Spin(3) ⋉ R³`).
3. **Agent-Native `< 4 KB` Matrix Sheet**: `world.matrix_sheet()` exposes the complete spatial
   state of cameras, lights, objects, bounding boxes, and handles in compact JSON.
"""

from __future__ import annotations

import functools
import hashlib
import json
import math
import os
import re
import secrets
import shutil
import struct
import subprocess
import tempfile
import warnings
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any, Sequence

_SAFE_OBJ_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")


def _validate_object_id(oid: str) -> str:
    if not isinstance(oid, str) or not _SAFE_OBJ_ID_RE.match(oid) or ".." in oid:
        raise ValueError(
            f"invalid object id `{oid!r}` (must match [A-Za-z0-9][A-Za-z0-9._-]{{0,63}} without '..')"
        )
    return oid


def _safe_child_path(root: Path, rel: str) -> Path:
    """Resolve `root / rel` and verify it stays strictly within `root` (prevents path traversal)."""
    root_res = root.resolve()
    cand = (root_res / rel).resolve()
    if not cand.is_relative_to(root_res):
        raise ValueError(f"manifest asset path `{rel}` escapes world directory `{root_res}`")
    return cand


def _compose_direct(delta: SE3, base: SE3) -> SE3:
    """Object-centered direct-product composition in $SO(3) \\times \\mathbb{R}^3$:
    `R_eff = delta.R @ base.R`, `t_eff = base.t + delta.t`."""
    R = _mat3_mul(delta.R, base.R)
    return SE3(
        R=((R[0][0], R[0][1], R[0][2]), (R[1][0], R[1][1], R[1][2]), (R[2][0], R[2][1], R[2][2])),
        t=(base.t[0] + delta.t[0], base.t[1] + delta.t[1], base.t[2] + delta.t[2]),
    )


def _unwrap_deg(prev: float, cur: float) -> float:
    """Unwrap an angle in degrees relative to `prev` so keyframe interpolation never jumps 360°."""
    diff = (cur - prev + 180.0) % 360.0 - 180.0
    return prev + diff


def _continue_deg(prev: float, cur: float) -> float:
    """`cur` as the next key after `prev`: unwrapped only when it is more than a half turn away.

    An angle already within a half turn is kept as it is, so a half-turn step (which could
    unwrap either way) is written the same way every time it is read back and written again.
    """
    return cur if abs(cur - prev) <= 180.0 else _unwrap_deg(prev, cur)


try:
    import numpy as np
except ImportError:  # pragma: no cover
    np = None  # type: ignore[assignment]

try:
    from PIL import Image
except ImportError:  # pragma: no cover
    Image = None  # type: ignore[assignment]

from . import contract as _contract
from .glb import GlbDocument, Material, Scene3D, _encode_png_rgb, read_glb
from .project import (
    Project,
    _find_kerf_bin,
    _spoken_for,
    _fmt_num,
    DocumentError,
    EngineUnavailable,
    _is_document,
    _kerf_lines,
    _KeyedText,
    _read_document,
    _scan_kerf_ids,
    _split_kerf_tokens,
)
from .vision import _load_rgb, _resample_f32_bilinear, euclidean_distance_transform


def _fmt_compact_float(v: float, decimals: int = 5) -> str:
    """Format a finite float compactly with no `-0` or trailing zeros."""
    fv = float(v)
    if not math.isfinite(fv):
        raise ValueError(f"non-finite float value: {v!r}")
    rv = round(fv, decimals)
    if abs(rv) < 0.5 * (10.0 ** (-decimals)):
        return "0"
    if abs(rv - round(rv)) < 1e-9:
        return str(int(round(rv)))
    return f"{rv:.{decimals}f}".rstrip("0").rstrip(".")


def _parse_sh_coeffs_text(text: str) -> list[float] | None:
    """Parse 27 comma/whitespace-separated finite Order-2 SH coefficients `[r0..r8, g0..g8, b0..b8]`."""
    parts = [tok for tok in re.split(r"[,\s]+", text.strip()) if tok]
    if len(parts) != 27:
        return None
    out: list[float] = []
    for tok in parts:
        try:
            fv = float(tok)
        except ValueError:
            return None
        if not math.isfinite(fv):
            return None
        out.append(fv)
    return out


def _normalize_sh_coeffs(raw: Any) -> list[float] | None:
    """Normalize a 27-float list, 3x9 RGB matrix, or comma-separated string into 27 finite floats."""
    if raw is None:
        return None
    if isinstance(raw, str):
        return _parse_sh_coeffs_text(raw)
    if isinstance(raw, (list, tuple)):
        if len(raw) == 3 and all(isinstance(row, (list, tuple)) and len(row) == 9 for row in raw):
            flat = [float(v) for row in raw for v in row]
        elif len(raw) == 27:
            flat = [float(v) for v in raw]
        else:
            return None
        return flat if all(math.isfinite(v) for v in flat) else None
    return None


def _atomic_write_bytes(path: Path, data: bytes) -> None:
    """Write `data` to `path` via a sibling temp file + `os.replace` so readers never see partial files."""
    path.parent.mkdir(parents=True, exist_ok=True)
    # Created with the usual permissions (the process umask applies), as a plain write gives.
    tmp_name = str(path.parent / f".{path.name}.{os.getpid()}.{secrets.token_hex(6)}.tmp")
    fd = os.open(tmp_name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0), 0o666)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(data)
        os.replace(tmp_name, path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


# Clip id of the world anchor: one disabled mesh clip whose `.glb` holds what neither the
# clips nor the object `.glb`s can say. No world object may use it.
WORLD_META_ID = "world_meta"


@functools.lru_cache(maxsize=4)
def _doc_rate(doc_text: str, sequence: str) -> float:
    """The frame rate a document's sequence says (kept for the last few texts: a save that
    changes nothing asks about the same one again)."""
    return float(_parse_kerf_doc(doc_text, target_sequence=sequence)["rate"])


def _is_anchor_id(clip_id: str) -> bool:
    """Whether a clip id is the world anchor's: `world_meta`, or `world_meta_<n>` where a
    document has deleted that id and so never gives it out again."""
    head, _, count = clip_id.partition(WORLD_META_ID + "_")
    return clip_id == WORLD_META_ID or (head == "" and count.isascii() and count.isdigit())
_OBJECT_GLB_SCHEMA = _contract.WORLD_OBJECT_SCHEMA
_WORLD_ANCHOR_SCHEMA = _contract.WORLD_ANCHOR_SCHEMA


def _rz(value: float, digits: int) -> float:
    """`value` rounded to `digits` decimals, with negative zero written as zero."""
    r = round(float(value), digits)
    return 0.0 if r == 0.0 else r


def _frame_of(t: float, fps: float) -> int:
    """The frame the engine puts a time on: the nearest one, a half going to the later frame."""
    return int(math.floor(float(t) * float(fps) + 0.5))


# `(path, size, modification time) -> hash12`: an asset file is read once, not on every save.
_FILE_HASHES: dict[tuple[str, int, int], str] = {}


def _file_hash12(path: Path) -> str:
    """First 12 hex digits of the SHA-256 of a file's bytes."""
    path = Path(path)
    info = path.stat()
    key = (str(path), info.st_size, info.st_mtime_ns)
    known = _FILE_HASHES.get(key)
    if known is None:
        known = hashlib.sha256(path.read_bytes()).hexdigest()[:12]
        if len(_FILE_HASHES) >= 4096:
            _FILE_HASHES.clear()
        _FILE_HASHES[key] = known
    return known


KERF_RESTING_FOV_DEG: float = 40.0
KERF_REST_DIST: float = 0.5 / math.tan(math.radians(KERF_RESTING_FOV_DEG) * 0.5)

Vec3 = tuple[float, float, float]


def _require_numpy() -> None:
    if np is None or Image is None:
        raise RuntimeError("`kerf.world` requires `numpy` and `Pillow` (`PIL`)")


# ---------------------------------------------------------------------------
# SE(3) Lie group in Kerf's canonical world coordinates (+X right, +Y down, +Z away)
# ---------------------------------------------------------------------------


def _rot_x(rad: float) -> list[list[float]]:
    c, s = math.cos(rad), math.sin(rad)
    return [[1.0, 0.0, 0.0], [0.0, c, -s], [0.0, s, c]]


def _rot_y(rad: float) -> list[list[float]]:
    c, s = math.cos(rad), math.sin(rad)
    return [[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]]


def _rot_z(rad: float) -> list[list[float]]:
    c, s = math.cos(rad), math.sin(rad)
    return [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]]


def _mat3_mul(a: Sequence[Sequence[float]], b: Sequence[Sequence[float]]) -> list[list[float]]:
    # Written out: this is most of what reading or writing a pose costs. Each sum starts at
    # `0.0` and adds left to right, which is bit for bit what `sum()` gave before Python 3.12
    # (the sign of a zero too); from 3.12 `sum()` compensates its rounding, so this form is
    # also the one that gives the same poses on every interpreter.
    (a0, a1, a2), (b0, b1, b2) = a, b
    return [
        [
            0.0 + r[0] * b0[0] + r[1] * b1[0] + r[2] * b2[0],
            0.0 + r[0] * b0[1] + r[1] * b1[1] + r[2] * b2[1],
            0.0 + r[0] * b0[2] + r[1] * b1[2] + r[2] * b2[2],
        ]
        for r in (a0, a1, a2)
    ]


def _mat3_vec(a: Sequence[Sequence[float]], v: Sequence[float]) -> Vec3:
    return (
        a[0][0] * v[0] + a[0][1] * v[1] + a[0][2] * v[2],
        a[1][0] * v[0] + a[1][1] * v[1] + a[1][2] * v[2],
        a[2][0] * v[0] + a[2][1] * v[1] + a[2][2] * v[2],
    )


def _mat3_t(a: Sequence[Sequence[float]]) -> list[list[float]]:
    return [[a[c][r] for c in range(3)] for r in range(3)]


def _skew(w: Sequence[float]) -> list[list[float]]:
    return [
        [0.0, -w[2], w[1]],
        [w[2], 0.0, -w[0]],
        [-w[1], w[0], 0.0],
    ]


def _so3_exp(omega: Sequence[float]) -> list[list[float]]:
    wx, wy, wz = float(omega[0]), float(omega[1]), float(omega[2])
    th2 = wx * wx + wy * wy + wz * wz
    if th2 < 1e-10:
        a = 1.0 - th2 / 6.0 + (th2 * th2) / 120.0
        b = 0.5 - th2 / 24.0 + (th2 * th2) / 720.0
    else:
        th = math.sqrt(th2)
        a = math.sin(th) / th
        b = (1.0 - math.cos(th)) / th2
    K = _skew((wx, wy, wz))
    K2 = _mat3_mul(K, K)
    return [
        [(1.0 if r == c else 0.0) + a * K[r][c] + b * K2[r][c] for c in range(3)]
        for r in range(3)
    ]


def _so3_log(R: Sequence[Sequence[float]]) -> Vec3:
    tr = R[0][0] + R[1][1] + R[2][2]
    cos_th = max(-1.0, min(1.0, 0.5 * (tr - 1.0)))
    th = math.acos(cos_th)
    if th < 1e-7:
        return (
            0.5 * (R[2][1] - R[1][2]),
            0.5 * (R[0][2] - R[2][0]),
            0.5 * (R[1][0] - R[0][1]),
        )
    if math.pi - th < 1e-4:
        # Near pi: extract unit axis robustly from quaternion.
        qx, qy, qz, qw = _mat3_to_quat_xyzw(R)
        vlen = math.sqrt(qx * qx + qy * qy + qz * qz)
        if vlen < 1e-12:
            return (0.0, 0.0, 0.0)
        sign = -1.0 if qw < 0.0 else 1.0
        ang = 2.0 * math.atan2(vlen, abs(qw))
        s = sign * ang / vlen
        return (qx * s, qy * s, qz * s)
    s = th / (2.0 * math.sin(th))
    return (
        (R[2][1] - R[1][2]) * s,
        (R[0][2] - R[2][0]) * s,
        (R[1][0] - R[0][1]) * s,
    )


def _mat3_to_quat_xyzw(R: Sequence[Sequence[float]]) -> tuple[float, float, float, float]:
    """Shepperd's numerically stable rotation matrix -> unit quaternion `(qx, qy, qz, qw)`."""
    m00, m01, m02 = R[0][0], R[0][1], R[0][2]
    m10, m11, m12 = R[1][0], R[1][1], R[1][2]
    m20, m21, m22 = R[2][0], R[2][1], R[2][2]
    tr = m00 + m11 + m22
    if tr > 0.0:
        s = math.sqrt(max(tr + 1.0, 1e-18)) * 2.0
        qx, qy, qz, qw = (m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s, 0.25 * s
    elif m00 > m11 and m00 > m22:
        s = math.sqrt(max(1.0 + m00 - m11 - m22, 1e-18)) * 2.0
        qx, qy, qz, qw = 0.25 * s, (m01 + m10) / s, (m02 + m20) / s, (m21 - m12) / s
    elif m11 > m22:
        s = math.sqrt(max(1.0 + m11 - m00 - m22, 1e-18)) * 2.0
        qx, qy, qz, qw = (m01 + m10) / s, 0.25 * s, (m12 + m21) / s, (m02 - m20) / s
    else:
        s = math.sqrt(max(1.0 + m22 - m00 - m11, 1e-18)) * 2.0
        qx, qy, qz, qw = (m02 + m20) / s, (m12 + m21) / s, 0.25 * s, (m10 - m01) / s
    n = math.sqrt(qx * qx + qy * qy + qz * qz + qw * qw)
    if n <= 1e-15:
        return (0.0, 0.0, 0.0, 1.0)
    return (qx / n, qy / n, qz / n, qw / n)


def _quat_xyzw_to_mat3(q: Sequence[float]) -> list[list[float]]:
    qx, qy, qz, qw = float(q[0]), float(q[1]), float(q[2]), float(q[3])
    n = math.sqrt(qx * qx + qy * qy + qz * qz + qw * qw)
    if n <= 1e-15:
        return [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
    qx, qy, qz, qw = qx / n, qy / n, qz / n, qw / n
    xx, yy, zz = qx * qx, qy * qy, qz * qz
    xy, xz, yz = qx * qy, qx * qz, qy * qz
    wx, wy, wz = qw * qx, qw * qy, qw * qz
    return [
        [1.0 - 2.0 * (yy + zz), 2.0 * (xy - wz), 2.0 * (xz + wy)],
        [2.0 * (xy + wz), 1.0 - 2.0 * (xx + zz), 2.0 * (yz - wx)],
        [2.0 * (xz - wy), 2.0 * (yz + wx), 1.0 - 2.0 * (xx + yy)],
    ]


@dataclass(frozen=True)
class SE3:
    """Rigid transformation `(R, t) ∈ SE(3)` in Kerf's canonical normalized world space.

    Axes: `+X` right, `+Y` down, `+Z` away from viewer (units of frame height `H = 1.0`).
    Matches `kerf-geom::lie::Se3` and `kerf-compose` `lifted()` Euler factorization
    `R = Ry(ry) * Rx(rx) * Rz(rz)`.
    """

    R: tuple[Vec3, Vec3, Vec3] = (
        (1.0, 0.0, 0.0),
        (0.0, 1.0, 0.0),
        (0.0, 0.0, 1.0),
    )
    t: Vec3 = (0.0, 0.0, 0.0)

    @classmethod
    def identity(cls) -> SE3:
        return cls()

    @classmethod
    def from_translation(cls, dx: float = 0.0, dy: float = 0.0, dz: float = 0.0) -> SE3:
        return cls(t=(float(dx), float(dy), float(dz)))

    @classmethod
    def from_kerf_euler_deg(
        cls,
        rx: float = 0.0,
        ry: float = 0.0,
        rz: float = 0.0,
        t: Sequence[float] = (0.0, 0.0, 0.0),
    ) -> SE3:
        """Build `SE3` matching Kerf's exact `Ry(ry) * Rx(rx) * Rz(rz)` convention."""
        R = _mat3_mul(_mat3_mul(_rot_y(math.radians(ry)), _rot_x(math.radians(rx))), _rot_z(math.radians(rz)))
        return cls(
            R=((R[0][0], R[0][1], R[0][2]), (R[1][0], R[1][1], R[1][2]), (R[2][0], R[2][1], R[2][2])),
            t=(float(t[0]), float(t[1]), float(t[2])),
        )

    @classmethod
    def from_quat_xyzw(cls, q: Sequence[float], t: Sequence[float] = (0.0, 0.0, 0.0)) -> SE3:
        R = _quat_xyzw_to_mat3(q)
        return cls(
            R=((R[0][0], R[0][1], R[0][2]), (R[1][0], R[1][1], R[1][2]), (R[2][0], R[2][1], R[2][2])),
            t=(float(t[0]), float(t[1]), float(t[2])),
        )

    @classmethod
    def from_matrix4(cls, m: Sequence[Sequence[float]]) -> SE3:
        return cls(
            R=(
                (float(m[0][0]), float(m[0][1]), float(m[0][2])),
                (float(m[1][0]), float(m[1][1]), float(m[1][2])),
                (float(m[2][0]), float(m[2][1]), float(m[2][2])),
            ),
            t=(float(m[0][3]), float(m[1][3]), float(m[2][3])),
        )

    def compose(self, other: SE3) -> SE3:
        R = _mat3_mul(self.R, other.R)
        rt = _mat3_vec(self.R, other.t)
        return SE3(
            R=((R[0][0], R[0][1], R[0][2]), (R[1][0], R[1][1], R[1][2]), (R[2][0], R[2][1], R[2][2])),
            t=(self.t[0] + rt[0], self.t[1] + rt[1], self.t[2] + rt[2]),
        )

    def __matmul__(self, other: SE3) -> SE3:
        return self.compose(other)

    def inverse(self) -> SE3:
        Rt = _mat3_t(self.R)
        nt = _mat3_vec(Rt, (-self.t[0], -self.t[1], -self.t[2]))
        return SE3(
            R=((Rt[0][0], Rt[0][1], Rt[0][2]), (Rt[1][0], Rt[1][1], Rt[1][2]), (Rt[2][0], Rt[2][1], Rt[2][2])),
            t=nt,
        )

    def transform_point(self, p: Sequence[float]) -> Vec3:
        rp = _mat3_vec(self.R, p)
        return (rp[0] + self.t[0], rp[1] + self.t[1], rp[2] + self.t[2])

    def transform_vec(self, v: Sequence[float]) -> Vec3:
        return _mat3_vec(self.R, v)

    def to_matrix4(self) -> list[list[float]]:
        return [
            [self.R[0][0], self.R[0][1], self.R[0][2], self.t[0]],
            [self.R[1][0], self.R[1][1], self.R[1][2], self.t[1]],
            [self.R[2][0], self.R[2][1], self.R[2][2], self.t[2]],
            [0.0, 0.0, 0.0, 1.0],
        ]

    def to_kerf_euler_deg(self) -> Vec3:
        """Extract `(rx, ry, rz)` in degrees matching `R = Ry(ry) * Rx(rx) * Rz(rz)`."""
        sin_rx = max(-1.0, min(1.0, -self.R[1][2]))
        rx = math.asin(sin_rx)
        cos_rx = math.cos(rx)
        if abs(cos_rx) > 1e-7:
            ry = math.atan2(self.R[0][2], self.R[2][2])
            rz = math.atan2(self.R[1][0], self.R[1][1])
        else:
            ry = math.atan2(-self.R[2][0], self.R[0][0])
            rz = 0.0
        return (math.degrees(rx), math.degrees(ry), math.degrees(rz))

    def to_quat_xyzw(self) -> tuple[float, float, float, float]:
        return _mat3_to_quat_xyzw(self.R)

    def to_gltf_quat_xyzw(self) -> tuple[float, float, float, float]:
        """Exact conjugate `C * R * C` into glTF Y-up (`C = diag(1, -1, -1)`)."""
        qx, qy, qz, qw = self.to_quat_xyzw()
        return (qx, -qy, -qz, qw)

    def is_identity(self, tol: float = 1e-7) -> bool:
        if max(abs(self.t[0]), abs(self.t[1]), abs(self.t[2])) > tol:
            return False
        for r in range(3):
            for c in range(3):
                target = 1.0 if r == c else 0.0
                if abs(self.R[r][c] - target) > tol:
                    return False
        return True

    @classmethod
    def exp(cls, omega: Sequence[float], v: Sequence[float]) -> SE3:
        """Closed-form Lie exponential `exp: se(3) -> SE(3)`."""
        wx, wy, wz = float(omega[0]), float(omega[1]), float(omega[2])
        th2 = wx * wx + wy * wy + wz * wz
        R = _so3_exp((wx, wy, wz))
        if th2 < 1e-10:
            c1 = 0.5 - th2 / 24.0 + (th2 * th2) / 720.0
            c2 = 1.0 / 6.0 - th2 / 120.0 + (th2 * th2) / 5040.0
        else:
            th = math.sqrt(th2)
            c1 = (1.0 - math.cos(th)) / th2
            c2 = (th - math.sin(th)) / (th2 * th)
        K = _skew((wx, wy, wz))
        K2 = _mat3_mul(K, K)
        V = [[(1.0 if r == c else 0.0) + c1 * K[r][c] + c2 * K2[r][c] for c in range(3)] for r in range(3)]
        t = _mat3_vec(V, v)
        return cls(
            R=((R[0][0], R[0][1], R[0][2]), (R[1][0], R[1][1], R[1][2]), (R[2][0], R[2][1], R[2][2])),
            t=t,
        )

    def log(self) -> tuple[Vec3, Vec3]:
        """Closed-form Lie logarithm `log: SE(3) -> se(3)` returning `(omega, v)`."""
        omega = _so3_log(self.R)
        wx, wy, wz = omega
        th2 = wx * wx + wy * wy + wz * wz
        if th2 < 1e-10:
            c2 = 1.0 / 12.0 + th2 / 720.0
        else:
            th = math.sqrt(th2)
            half = 0.5 * th
            c2 = (1.0 - th * math.cos(half) / (2.0 * math.sin(half))) / th2
        K = _skew(omega)
        K2 = _mat3_mul(K, K)
        Vinv = [[(1.0 if r == c else 0.0) - 0.5 * K[r][c] + c2 * K2[r][c] for c in range(3)] for r in range(3)]
        v = _mat3_vec(Vinv, self.t)
        return (omega, v)

    def interpolate(self, other: SE3, alpha: float) -> SE3:
        """Shortest geodesic interpolation on SE(3): `self @ exp(alpha * log(self^-1 @ other))`."""
        a = max(0.0, min(1.0, float(alpha)))
        if a <= 0.0:
            return self
        if a >= 1.0:
            return other
        rel = self.inverse().compose(other)
        omega, v = rel.log()
        step = SE3.exp((omega[0] * a, omega[1] * a, omega[2] * a), (v[0] * a, v[1] * a, v[2] * a))
        return self.compose(step)

    def to_rigid_pose_dict(self) -> dict[str, Any]:
        return {
            "r": [[self.R[r][c] for c in range(3)] for r in range(3)],
            "t": [self.t[0], self.t[1], self.t[2]],
        }

    def to_dict(self) -> dict[str, Any]:
        rx, ry, rz = self.to_kerf_euler_deg()
        return {
            "t": [round(self.t[0], 6), round(self.t[1], 6), round(self.t[2], 6)],
            "euler_deg": [round(rx, 5), round(ry, 5), round(rz, 5)],
            "q": [round(v, 7) for v in self.to_quat_xyzw()],
        }

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> SE3:
        t = d.get("t", [0.0, 0.0, 0.0])
        if "q" in d:
            return cls.from_quat_xyzw(d["q"], t)
        eu = d.get("euler_deg", [0.0, 0.0, 0.0])
        return cls.from_kerf_euler_deg(eu[0], eu[1], eu[2], t)


def _canon_euler(pose: SE3) -> Vec3:
    """Kerf Euler degrees of `pose` at 5 decimals, chosen so they read back as themselves.

    Rounding and gimbal lock (`rx = +-90`, where only `ry -+ rz` is defined) can make
    `euler -> R -> euler` land on a different triple; repeating it reaches one that stays put.
    """
    e = tuple(_rz(v, 5) for v in pose.to_kerf_euler_deg())
    for _ in range(6):
        nxt = tuple(_rz(v, 5) for v in SE3.from_kerf_euler_deg(e[0], e[1], e[2]).to_kerf_euler_deg())
        if nxt == e:
            break
        e = nxt
    # -180 and 180 are one angle; which of them comes out of a matrix is noise.
    return tuple(180.0 if v == -180.0 else v for v in e)  # type: ignore[return-value]


def _canon_pose_dict(pose: SE3) -> dict[str, Any]:
    """`SE3.to_dict()` in canonical form: writing, reading and writing again gives the same dict.

    Same keys and precision as `SE3.to_dict()`; `q` is the quaternion of the rounded Euler triple,
    so the three fields always describe one rotation.
    """
    e = _canon_euler(pose)
    q = SE3.from_kerf_euler_deg(e[0], e[1], e[2]).to_quat_xyzw()
    return {
        "t": [_rz(pose.t[0], 6), _rz(pose.t[1], 6), _rz(pose.t[2], 6)],
        "euler_deg": [e[0], e[1], e[2]],
        "q": [_rz(v, 7) for v in q],
    }


def _pose_from_canon(d: dict[str, Any]) -> SE3:
    """Read a pose dict written by `_canon_pose_dict` (or by `SE3.to_dict()`)."""
    if "euler_deg" in d:
        eu = d["euler_deg"]
        return SE3.from_kerf_euler_deg(float(eu[0]), float(eu[1]), float(eu[2]), d.get("t", [0.0, 0.0, 0.0]))
    return SE3.from_dict(d)


def _canon_pose(pose: SE3) -> SE3:
    return _pose_from_canon(_canon_pose_dict(pose))


def _canon_track(track: Sequence[tuple[float, SE3]]) -> list[list[Any]]:
    """A track as a `.glb` records it: key times as they are (a rounded time would slide a key
    off its frame), poses in canonical form."""
    return [[float(t) + 0.0, _canon_pose_dict(p)] for t, p in track]


def _track_from_canon(raw: Any) -> list[tuple[float, SE3]]:
    return [(float(t), _pose_from_canon(d)) for t, d in raw]


# ---------------------------------------------------------------------------
# Exact Kerf Camera Key & WorldCamera
# ---------------------------------------------------------------------------


@dataclass
class CameraKey:
    """One camera keyframe matching Kerf's `gen=camera@1` (`kerf-geom::place::Lens`)."""

    t: float = 0.0
    x: float = 0.0
    y: float = 0.0
    z: float = 0.0
    pan: float = 0.0
    tilt: float = 0.0
    roll: float = 0.0
    fov: float = KERF_RESTING_FOV_DEG

    def basis(self, aspect: float) -> tuple[Vec3, Vec3, Vec3, Vec3, float]:
        """Exact `(eye, right, down, forward, focal)` matching `kerf_geom::place::Camera::of`."""
        eye = (self.x * aspect, self.y, self.z - KERF_REST_DIST)
        pose = SE3.from_kerf_euler_deg(self.tilt, self.pan, self.roll, eye)
        right = (pose.R[0][0], pose.R[1][0], pose.R[2][0])
        down = (pose.R[0][1], pose.R[1][1], pose.R[2][1])
        forward = (pose.R[0][2], pose.R[1][2], pose.R[2][2])
        fov_c = max(1.0, min(170.0, float(self.fov)))
        focal = 0.5 / math.tan(math.radians(fov_c) * 0.5)
        return (eye, right, down, forward, focal)

    def to_se3(self, aspect: float) -> SE3:
        eye = (self.x * aspect, self.y, self.z - KERF_REST_DIST)
        return SE3.from_kerf_euler_deg(self.tilt, self.pan, self.roll, eye)

    @classmethod
    def from_se3(cls, pose: SE3, aspect: float, *, fov: float = KERF_RESTING_FOV_DEG, t: float = 0.0) -> CameraKey:
        tilt, pan, roll = pose.to_kerf_euler_deg()
        return cls(
            t=float(t),
            x=pose.t[0] / max(aspect, 1e-9),
            y=pose.t[1],
            z=pose.t[2] + KERF_REST_DIST,
            pan=pan,
            tilt=tilt,
            roll=roll,
            fov=float(fov),
        )

    def project(self, p_world: Sequence[float], aspect: float) -> tuple[float, float, float] | None:
        eye, right, down, forward, focal = self.basis(aspect)
        dx, dy, dz = p_world[0] - eye[0], p_world[1] - eye[1], p_world[2] - eye[2]
        ahead = dx * forward[0] + dy * forward[1] + dz * forward[2]
        if ahead <= 1e-9:
            return None
        u = 0.5 + (focal / max(aspect, 1e-9)) * (dx * right[0] + dy * right[1] + dz * right[2]) / ahead
        v = 0.5 + focal * (dx * down[0] + dy * down[1] + dz * down[2]) / ahead
        return (u, v, ahead)

    def unproject(self, u: float, v: float, ahead: float, aspect: float) -> Vec3:
        eye, right, down, forward, focal = self.basis(aspect)
        rx = ((u - 0.5) * aspect) / max(focal, 1e-9)
        ry = (v - 0.5) / max(focal, 1e-9)
        return (
            eye[0] + ahead * (forward[0] + rx * right[0] + ry * down[0]),
            eye[1] + ahead * (forward[1] + rx * right[1] + ry * down[1]),
            eye[2] + ahead * (forward[2] + rx * right[2] + ry * down[2]),
        )

    def to_rust_dict(self) -> dict[str, float]:
        return {
            "x": float(self.x),
            "y": float(self.y),
            "z": float(self.z),
            "pan": float(self.pan),
            "tilt": float(self.tilt),
            "roll": float(self.roll),
            "fov": float(self.fov),
        }

    def to_dict(self) -> dict[str, float]:
        return {"t": round(float(self.t), 5), **{k: round(v, 6) for k, v in self.to_rust_dict().items()}}

    @classmethod
    def from_dict(cls, d: dict[str, Any], *, default_fov: float = KERF_RESTING_FOV_DEG) -> CameraKey:
        raw_t = d.get("t")
        if raw_t is None:
            raw_t = d.get("at_secs")
        if raw_t is None:
            raw_t = d.get("atSecs")
        raw_fov = d.get("fov")
        return cls(
            t=float(0.0 if raw_t is None else raw_t),
            x=float(d.get("x", 0.0)),
            y=float(d.get("y", 0.0)),
            z=float(d.get("z", 0.0)),
            pan=float(d.get("pan", 0.0)),
            tilt=float(d.get("tilt", 0.0)),
            roll=float(d.get("roll", 0.0)),
            fov=float(default_fov if raw_fov is None else raw_fov),
        )


class WorldCamera:
    """Sovereign 4D camera rig supporting tracked base motion + composable SE(3)/orbit deltas."""

    def __init__(
        self,
        keys: Sequence[CameraKey] | None = None,
        *,
        aspect: float = 16.0 / 9.0,
        geodesic: bool = True,
    ) -> None:
        self.aspect = float(aspect)
        self.geodesic = bool(geodesic)
        base = list(keys) if keys else [CameraKey()]
        base.sort(key=lambda k: k.t)
        self._base_keys: list[CameraKey] = base
        self._effective_keys: list[CameraKey] = [CameraKey(**k.__dict__) for k in base]
        self._delta_applied: bool = False
        self.toric_target: str | None = None
        self.toric_framing: str | None = None
        self.toric_headroom: float | None = None
        self.toric_screen_x: float | None = None
        self.toric_avoid: str | None = None

    @property
    def keys(self) -> list[CameraKey]:
        return list(self._effective_keys)

    @property
    def delta_applied(self) -> bool:
        return self._delta_applied

    @classmethod
    def from_track_camera(
        cls,
        track_report: dict[str, Any],
        *,
        shot_index: int | None = 0,
        aspect: float = 16.0 / 9.0,
    ) -> WorldCamera:
        """Build a `WorldCamera` from any Kerf camera-tracking report schema:
        - MCP `look(trackCamera)` envelope (`{"trackCamera": {"shots": [{"keyframes": [{"atSecs": ...}]}]}}`),
        - Rust `CameraTrackResult` (`kerf world track`: `shots[].keyframes[].at_secs` / `keyframes[].at_secs`),
        - Flat/legacy `{"keyframes": [{"at_secs" | "atSecs" | "t": ...}]}` or `{"keys": [...]}`.
        Pass `shot_index=None` to use the top-level combined `keyframes` list across all shots.
        """
        if not isinstance(track_report, dict):
            raise TypeError(f"track_report must be a dict, got {type(track_report).__name__}")
        payload: dict[str, Any] = track_report
        for env_key in ("trackCamera", "track_camera"):
            inner = track_report.get(env_key)
            if isinstance(inner, dict):
                payload = inner
                break

        def _fov_from(d: dict[str, Any]) -> float | None:
            for fk in ("fov_deg", "fovDeg", "fov"):
                val = d.get(fk)
                if val is not None:
                    fv = float(val)
                    if math.isfinite(fv) and fv > 0.0:
                        return fv
            return None

        default_fov = _fov_from(payload) or KERF_RESTING_FOV_DEG
        raw_keys: list[dict[str, Any]] = []
        shots = payload.get("shots")
        if isinstance(shots, list) and shots and shot_index is not None:
            idx = int(shot_index)
            if not (-len(shots) <= idx < len(shots)):
                raise IndexError(f"shot_index {idx} out of range for {len(shots)} shot(s)")
            shot = shots[idx]
            if isinstance(shot, dict):
                shot_fov = _fov_from(shot)
                if shot_fov is not None:
                    default_fov = shot_fov
                raw_keys = list(shot.get("keyframes") or shot.get("keys") or [])
            if not raw_keys and idx == 0:
                raw_keys = list(payload.get("keyframes") or payload.get("keys") or [])
        else:
            raw_keys = list(payload.get("keyframes") or payload.get("keys") or [])

        keys = [CameraKey.from_dict(k, default_fov=default_fov) for k in raw_keys if isinstance(k, dict)]
        if not keys:
            keys = [CameraKey(fov=default_fov)]
        return cls(keys, aspect=aspect, geodesic=True)

    def at(self, t: float) -> CameraKey:
        keys = self._effective_keys
        if len(keys) == 1 or t <= keys[0].t:
            return keys[0]
        if t >= keys[-1].t:
            return keys[-1]
        for i in range(len(keys) - 1):
            k0, k1 = keys[i], keys[i + 1]
            if k0.t <= t <= k1.t:
                dt = max(k1.t - k0.t, 1e-9)
                alpha = (t - k0.t) / dt
                p0 = k0.to_se3(self.aspect)
                p1 = k1.to_se3(self.aspect)
                pose = p0.interpolate(p1, alpha)
                fov = k0.fov + (k1.fov - k0.fov) * alpha
                return CameraKey.from_se3(pose, self.aspect, fov=fov, t=t)
        return keys[-1]

    def reset_delta(self) -> WorldCamera:
        self._effective_keys = [CameraKey(**k.__dict__) for k in self._base_keys]
        self._delta_applied = False
        return self

    def compose_delta(
        self,
        *,
        dx: float = 0.0,
        dy: float = 0.0,
        dz: float = 0.0,
        pan_delta: float = 0.0,
        tilt_delta: float = 0.0,
        roll_delta: float = 0.0,
        orbit_yaw: float = 0.0,
        orbit_pitch: float = 0.0,
        dolly: float = 0.0,
        fov_delta: float = 0.0,
        target: Vec3 = (0.0, 0.0, 0.0),
    ) -> WorldCamera:
        """Compose a sovereign camera offset/orbit/dolly/FOV delta onto every camera keyframe."""
        pivot = SE3.from_translation(target[0], target[1], target[2])
        orbit_rot = SE3.from_kerf_euler_deg(orbit_pitch, orbit_yaw, 0.0)
        world_orbit = pivot @ orbit_rot @ pivot.inverse()
        local_rot = SE3.from_kerf_euler_deg(tilt_delta, pan_delta, roll_delta)
        local_dolly = SE3.from_translation(0.0, 0.0, dolly)
        world_shift = SE3.from_translation(dx, dy, dz)

        updated: list[CameraKey] = []
        for k in self._effective_keys:
            pose = k.to_se3(self.aspect)
            pose = world_shift @ world_orbit @ pose @ local_dolly @ local_rot
            fov = max(5.0, min(160.0, k.fov + fov_delta))
            updated.append(CameraKey.from_se3(pose, self.aspect, fov=fov, t=k.t))
        self._effective_keys = updated
        if any(
            abs(v) > 1e-9
            for v in (dx, dy, dz, pan_delta, tilt_delta, roll_delta, orbit_yaw, orbit_pitch, dolly, fov_delta)
        ):
            self._delta_applied = True
        return self

    def set_orbit(
        self,
        *,
        target: Vec3 = (0.0, 0.0, 0.0),
        yaw_start: float = -18.0,
        yaw_end: float = 18.0,
        pitch: float = -6.0,
        distance: float = KERF_REST_DIST,
        fov: float = KERF_RESTING_FOV_DEG,
        duration: float = 2.0,
        steps: int = 9,
    ) -> WorldCamera:
        """Replace camera path with a smooth geodesic turntable orbit around `target`."""
        n = max(2, int(steps))
        out: list[CameraKey] = []
        for i in range(n):
            f = i / (n - 1)
            yaw = yaw_start + (yaw_end - yaw_start) * f
            rot = SE3.from_kerf_euler_deg(pitch, yaw, 0.0)
            fwd = (rot.R[0][2], rot.R[1][2], rot.R[2][2])
            eye = (
                target[0] - fwd[0] * distance,
                target[1] - fwd[1] * distance,
                target[2] - fwd[2] * distance,
            )
            pose = SE3(R=rot.R, t=eye)
            out.append(CameraKey.from_se3(pose, self.aspect, fov=fov, t=f * duration))
        self._effective_keys = out
        self._delta_applied = True
        return self

    def to_dict(self) -> dict[str, Any]:
        return {
            "aspect": self.aspect,
            "geodesic": self.geodesic,
            "delta_applied": self._delta_applied,
            "base_keys": [k.to_dict() for k in self._base_keys],
            "keys": [k.to_dict() for k in self._effective_keys],
        }

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> WorldCamera:
        aspect = float(d.get("aspect", 16.0 / 9.0))
        base = [CameraKey.from_dict(k) for k in d.get("base_keys", d.get("keys", []))] or [CameraKey()]
        cam = cls(base, aspect=aspect, geodesic=bool(d.get("geodesic", True)))
        if "keys" in d and d["keys"]:
            eff = [CameraKey.from_dict(k) for k in d["keys"]]
            eff.sort(key=lambda k: k.t)
            cam._effective_keys = eff
        cam._delta_applied = bool(d.get("delta_applied", False))
        return cam


# ---------------------------------------------------------------------------
# Harmonic Handle Control & Sovereign World Objects
# ---------------------------------------------------------------------------


@dataclass
class CageHandleInfo:
    index: int
    name: str
    vertex_index: int
    anchor_world: Vec3

    def to_dict(self) -> dict[str, Any]:
        return {
            "index": self.index,
            "name": self.name,
            "vertex_index": self.vertex_index,
            "anchor_world": [round(v, 5) for v in self.anchor_world],
        }

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> CageHandleInfo:
        aw = d.get("anchor_world", [0.0, 0.0, 0.0])
        return cls(
            index=int(d["index"]),
            name=str(d["name"]),
            vertex_index=int(d.get("vertex_index", 0)),
            anchor_world=(float(aw[0]), float(aw[1]), float(aw[2])),
        )


class HandleRef:
    """Fluent handle controller for non-rigid Dual-Quaternion Skinning deformation of a WorldObject."""

    def __init__(self, obj: WorldObject, handle_index: int) -> None:
        self._obj = obj
        self._index = handle_index

    @property
    def info(self) -> CageHandleInfo:
        return self._obj.handles[self._index]

    def _apply_delta(self, delta: SE3, at: float | None = None) -> HandleRef:
        existing = self._obj._handle_deltas.get(self._index)
        was_animated = bool(existing) and self._obj._is_handle_track_animated(existing)
        track = self._obj._handle_deltas.setdefault(self._index, [])
        if at is None:
            if not track:
                track.append((0.0, delta))
            else:
                self._obj._handle_deltas[self._index] = [(t, _compose_direct(delta, d)) for (t, d) in track]
        else:
            tf = float(at)
            if not math.isfinite(tf) or tf < 0.0:
                raise ValueError(f"handle keyframe time `at` must be finite and >= 0, got {at!r}")
            for idx, (t, d) in enumerate(track):
                if abs(t - tf) < 1e-6:
                    track[idx] = (tf, _compose_direct(delta, d))
                    break
            else:
                cur = WorldObject._eval_track(track, tf) if track else SE3.identity()
                track.append((tf, _compose_direct(delta, cur)))
                track.sort(key=lambda item: item[0])
        now_animated = self._obj._is_handle_track_animated(self._obj._handle_deltas[self._index])
        # Static single-keyframe edits at t=0 compile to declarative `handles="..."` with zero .glb rebuild.
        if was_animated or now_animated:
            self._obj._glb_dirty = True
        return self

    def rotate_deg(
        self,
        rx: float = 0.0,
        ry: float = 0.0,
        rz: float = 0.0,
        *,
        at: float | None = None,
    ) -> HandleRef:
        return self._apply_delta(SE3.from_kerf_euler_deg(rx, ry, rz), at=at)

    def translate(
        self,
        dx: float = 0.0,
        dy: float = 0.0,
        dz: float = 0.0,
        *,
        at: float | None = None,
    ) -> HandleRef:
        return self._apply_delta(SE3.from_translation(dx, dy, dz), at=at)

    def set_se3(self, se3: SE3, *, at: float | None = None) -> HandleRef:
        existing = self._obj._handle_deltas.get(self._index)
        was_animated = bool(existing) and self._obj._is_handle_track_animated(existing)
        if at is None:
            self._obj._handle_deltas[self._index] = [(0.0, se3)]
        else:
            tf = float(at)
            if not math.isfinite(tf) or tf < 0.0:
                raise ValueError(f"handle keyframe time `at` must be finite and >= 0, got {at!r}")
            track = self._obj._handle_deltas.setdefault(self._index, [])
            track = [(t, d) for (t, d) in track if abs(t - tf) >= 1e-6]
            track.append((tf, se3))
            track.sort(key=lambda item: item[0])
            self._obj._handle_deltas[self._index] = track
        now_animated = self._obj._is_handle_track_animated(self._obj._handle_deltas[self._index])
        if was_animated or now_animated:
            self._obj._glb_dirty = True
        return self

    def reset(self) -> HandleRef:
        prev = self._obj._handle_deltas.pop(self._index, None)
        if prev and self._obj._is_handle_track_animated(prev):
            self._obj._glb_dirty = True
        return self


@dataclass
class WorldLight:
    """Sovereign 3D light in Kerf's unified world space."""

    id: str
    kind: str = "point"  # "point" | "directional" | "ambient" | "environment" | "sh"
    pos: Vec3 = (0.0, -0.5, -0.5)  # world position (point) or shine direction (directional)
    color: str = "#ffffff"
    intensity: float = 1.0
    shadow: float = 0.0
    size: float | None = None
    image: str | None = None
    sh_coeffs: list[float] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "id": self.id,
            "kind": self.kind,
            "pos": [round(v, 5) for v in self.pos],
            "color": self.color,
            "intensity": round(float(self.intensity), 4),
            "shadow": round(float(self.shadow), 4),
            "size": self.size,
            "image": self.image,
        }
        if self.sh_coeffs is not None:
            out["sh_coeffs"] = [round(float(v), 6) for v in self.sh_coeffs]
        return out

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> WorldLight:
        pos = d.get("pos", [0.0, -0.5, -0.5])
        return cls(
            id=str(d["id"]),
            kind=str(d.get("kind", "point")),
            pos=(float(pos[0]), float(pos[1]), float(pos[2])),
            color=str(d.get("color", "#ffffff")),
            intensity=float(d.get("intensity", 1.0)),
            shadow=float(d.get("shadow", 0.0)),
            size=float(d["size"]) if d.get("size") is not None else None,
            image=str(d["image"]) if d.get("image") is not None else None,
            sh_coeffs=_normalize_sh_coeffs(d.get("sh_coeffs")),
        )


@dataclass
class WorldObject:
    """Unified Sovereign 4D World entity (extracted video shell/layer, Python Scene3D, or 3D title)."""

    id: str
    kind: str  # "video_shell" | "video_layer" | "python_3d" | "title_3d"
    mid_world: Vec3 = (0.0, 0.0, 0.0)
    tall_world: float = 1.0
    bbox_min: Vec3 = (-0.5, -0.5, -0.5)
    bbox_max: Vec3 = (0.5, 0.5, 0.5)
    glb_path: Path | None = None
    material_mode: str = "unlit_footage"  # "unlit_footage" | "relightable_pbr"
    roughness: float | None = 0.72
    metallic: float | None = 0.0
    emissive: float = 0.0
    scale: float = 1.0
    opacity: float = 1.0
    visible: bool = True
    parent_id: str | None = None
    physics: str = "none"  # "none" | "static" | "dynamic"
    mass: float = 1.0
    restitution: float = 0.4
    friction: float = 0.35
    time_scale: float = 1.0
    time_offset: float = 0.0
    title_text: str | None = None
    title_color: str = "#ffffff"
    title_size: float = 0.08
    handles: list[CageHandleInfo] = field(default_factory=list)
    base_track: list[tuple[float, SE3]] = field(default_factory=list)
    delta_track: list[tuple[float, SE3]] = field(default_factory=list)
    _handle_deltas: dict[int, list[tuple[float, SE3]]] = field(default_factory=dict)
    # Keyframed `handles={...}` the object's clip holds, as the document wrote it. The SDK does
    # not read inside it: it is written back unchanged, unless a `t=0` handle edit made here says
    # the handles anew or `reset_edits()` takes them off.
    _keyed_handles: _KeyedText | None = field(default=None, repr=False)
    # Canonical mesh payload of a video-extracted object: with the fields above it is what the
    # object's content-addressed `.glb` is written from.
    _mesh_positions_world: Any = None  # np.ndarray (N, 3) float64
    _mesh_uvs: Any = None  # np.ndarray (N, 2) float32
    _mesh_triangles: Any = None  # np.ndarray (T, 3) uint32
    _atlas_png: bytes | None = None
    _specular_png: bytes | None = None
    _cage_joints: Any = None  # np.ndarray (N, 4) uint16
    _cage_weights: Any = None  # np.ndarray (N, 4) float32
    # Set this after changing one of the arrays above in place: the `.glb` is then built again.
    _glb_dirty: bool = False
    _atlas_stats: dict[str, Any] = field(default_factory=dict)
    # The float32 positions the `.glb` stores (centered glTF frame), and the world array and
    # center they were taken from. They are the canonical form: a loaded object writes these
    # back unchanged instead of going through float64 world coordinates again.
    _mesh_positions_gltf: Any = field(default=None, repr=False, compare=False)
    _gltf_source: Any = field(default=None, repr=False, compare=False)
    # Height the `.glb` records (the height at bake); `tall_world` is the height shown.
    _glb_tall_world: float | None = field(default=None, repr=False, compare=False)
    # `(state key, hash12, bytes or None, file or None)` of the last `.glb` built or loaded.
    _glb_memo: Any = field(default=None, repr=False, compare=False)

    def __post_init__(self) -> None:
        _validate_object_id(self.id)
        if not self.base_track:
            self.base_track = [(0.0, SE3.from_translation(*self.mid_world))]
        if not self.delta_track:
            self.delta_track = [(0.0, SE3.identity())]

    def offset_se3(
        self,
        dx: float = 0.0,
        dy: float = 0.0,
        dz: float = 0.0,
        *,
        rx: float = 0.0,
        ry: float = 0.0,
        rz: float = 0.0,
        se3: SE3 | None = None,
        at: float | None = None,
    ) -> WorldObject:
        """Compose an object-centered rigid edit delta (`R = delta.R @ R`, `t = t + delta.t`) in Kerf world space."""
        delta = se3 if se3 is not None else SE3.from_kerf_euler_deg(rx, ry, rz, (dx, dy, dz))
        if at is None:
            self.delta_track = [(t, _compose_direct(delta, d)) for (t, d) in self.delta_track]
        else:
            tf = float(at)
            if not math.isfinite(tf) or tf < 0.0:
                raise ValueError(f"keyframe time `at` must be finite and >= 0, got {at!r}")
            for idx, (t, d) in enumerate(self.delta_track):
                if abs(t - tf) < 1e-6:
                    self.delta_track[idx] = (tf, _compose_direct(delta, d))
                    break
            else:
                cur = self._eval_track(self.delta_track, tf)
                self.delta_track.append((tf, _compose_direct(delta, cur)))
                self.delta_track.sort(key=lambda item: item[0])
        return self

    def set_pose(
        self,
        x: float,
        y: float,
        z: float,
        *,
        rx: float = 0.0,
        ry: float = 0.0,
        rz: float = 0.0,
        at: float | None = None,
    ) -> WorldObject:
        """Set absolute Kerf world-space pose for this object (exact inverse of `effective_pose_at`)."""
        t_world = 0.0 if at is None else float(at)
        if not math.isfinite(t_world) or t_world < 0.0:
            raise ValueError(f"keyframe time `at` must be finite and >= 0, got {at!r}")
        target = SE3.from_kerf_euler_deg(rx, ry, rz, (x, y, z))
        t_src = t_world * self.time_scale + self.time_offset
        base = self._eval_track(self.base_track, t_src)
        # Solve object-centered direct product:
        # `R_delta @ base.R = target.R` => `R_delta = target.R @ base.R^T`
        # `base.t + t_delta = target.t` => `t_delta = target.t - base.t`
        R_d = _mat3_mul(target.R, _mat3_t(base.R))
        delta = SE3(
            R=((R_d[0][0], R_d[0][1], R_d[0][2]), (R_d[1][0], R_d[1][1], R_d[1][2]), (R_d[2][0], R_d[2][1], R_d[2][2])),
            t=(target.t[0] - base.t[0], target.t[1] - base.t[1], target.t[2] - base.t[2]),
        )
        if at is None:
            self.delta_track = [(0.0, delta)]
        else:
            self.delta_track = [(t, d) for (t, d) in self.delta_track if abs(t - t_world) >= 1e-6]
            self.delta_track.append((t_world, delta))
            self.delta_track.sort(key=lambda item: item[0])
        return self

    def handle(self, key: int | str) -> HandleRef:
        """Access one harmonic cage handle by index or spatial name (e.g. `'handle_0_top'` or `'top'`)."""
        if not self.handles:
            raise ValueError(f"object `{self.id}` has no harmonic cage handles")
        if isinstance(key, int):
            if 0 <= key < len(self.handles):
                return HandleRef(self, key)
            raise IndexError(f"handle index {key} out of range 0..{len(self.handles) - 1}")
        needle = key.strip().lower()
        for h in self.handles:
            if h.name.lower() == needle:
                return HandleRef(self, h.index)
        for h in self.handles:
            if needle in h.name.lower():
                return HandleRef(self, h.index)
        raise KeyError(
            f"object `{self.id}` has no handle matching `{key}` (available: {[h.name for h in self.handles]})"
        )

    def set_material_mode(
        self,
        mode: str,
        *,
        roughness: float | None = None,
        metallic: float | None = None,
        emissive: float | None = None,
    ) -> WorldObject:
        """Switch between `'unlit_footage'` (1:1 Zero-Edit Identity) and `'relightable_pbr'`.

        Declarative `.kerf` overrides (`unlit=true|false`, `roughness`, `metallic`, `emissive`)
        are emitted directly in `World.to_project()`, so no `.glb` rebuild is ever required.
        """
        if mode not in ("unlit_footage", "relightable_pbr"):
            raise ValueError(f"material_mode must be 'unlit_footage' or 'relightable_pbr', got `{mode}`")
        self.material_mode = mode
        if roughness is not None:
            self.roughness = max(0.045, min(1.0, float(roughness)))
        if metallic is not None:
            self.metallic = max(0.0, min(1.0, float(metallic)))
        if emissive is not None:
            self.emissive = max(0.0, float(emissive))
        return self

    def set_collider(
        self,
        mode: str = "static",
        *,
        mass: float = 1.0,
        restitution: float = 0.4,
        friction: float = 0.35,
    ) -> WorldObject:
        if mode not in ("none", "static", "dynamic"):
            raise ValueError(f"physics collider mode must be none|static|dynamic, got `{mode}`")
        self.physics = mode
        self.mass = max(0.01, float(mass))
        self.restitution = max(0.0, min(1.0, float(restitution)))
        self.friction = max(0.0, min(2.0, float(friction)))
        return self

    def set_scale(self, scale: float) -> WorldObject:
        self.scale = max(1e-4, float(scale))
        return self

    def retime(self, speed: float = 1.0, offset: float = 0.0) -> WorldObject:
        was_animated = self.has_animated_handle_edits()
        self.time_scale = max(1e-4, float(speed))
        self.time_offset = float(offset)
        if was_animated or self.has_animated_handle_edits():
            self._glb_dirty = True
        return self

    def parent_to(self, parent: WorldObject | str | None) -> WorldObject:
        self.parent_id = parent.id if isinstance(parent, WorldObject) else parent
        return self

    def hide(self) -> WorldObject:
        self.visible = False
        return self

    def show(self) -> WorldObject:
        self.visible = True
        return self

    def reset_edits(self) -> WorldObject:
        was_animated = self.has_animated_handle_edits()
        self.delta_track = [(0.0, SE3.identity())]
        self._handle_deltas.clear()
        self._keyed_handles = None
        if was_animated:
            self._glb_dirty = True
        return self

    @staticmethod
    def _eval_track(track: list[tuple[float, SE3]], t: float) -> SE3:
        if not track:
            return SE3.identity()
        if len(track) == 1 or t <= track[0][0]:
            return track[0][1]
        if t >= track[-1][0]:
            return track[-1][1]
        for i in range(len(track) - 1):
            t0, p0 = track[i]
            t1, p1 = track[i + 1]
            if t0 <= t <= t1:
                alpha = (t - t0) / max(t1 - t0, 1e-9)
                return p0.interpolate(p1, alpha)
        return track[-1][1]

    def effective_pose_at(self, t: float) -> SE3:
        t_src = t * self.time_scale + self.time_offset
        base = self._eval_track(self.base_track, t_src)
        delta = self._eval_track(self.delta_track, t)
        # Apply translation + rotation delta about the object's center (not world origin) when base
        # is positioned at `base.t`: `R_eff = R_delta @ R_base`, `t_eff = base.t + t_delta`.
        R = _mat3_mul(delta.R, base.R)
        return SE3(
            R=((R[0][0], R[0][1], R[0][2]), (R[1][0], R[1][1], R[1][2]), (R[2][0], R[2][1], R[2][2])),
            t=(base.t[0] + delta.t[0], base.t[1] + delta.t[1], base.t[2] + delta.t[2]),
        )

    def _is_handle_track_animated(self, track: Sequence[tuple[float, SE3]]) -> bool:
        """Return True iff `track` needs a glTF `"cage"` animation channel (>= 2 distinct keyframes
        or a single non-identity keyframe at `t > 1e-6`, including after `retime()`)."""
        if not track or not any(not d.is_identity() for _, d in track):
            return False
        distinct_t: list[float] = []
        for t, _ in track:
            tf = float(t)
            if not any(abs(tf - prev) < 1e-6 for prev in distinct_t):
                distinct_t.append(tf)
                if len(distinct_t) >= 2:
                    return True
        t0 = distinct_t[0]
        if t0 > 1e-6:
            return True
        remapped = max(0.0, (t0 - self.time_offset) / self.time_scale)
        return remapped > 1e-6

    def has_animated_handle_edits(self) -> bool:
        return any(self._is_handle_track_animated(tr) for tr in self._handle_deltas.values())

    def static_handle_edits(self) -> list[tuple[int, SE3]]:
        """Return sorted `(handle_index, se3)` pairs for active single-keyframe `t=0` handle edits."""
        out: list[tuple[int, SE3]] = []
        for h_idx in sorted(self._handle_deltas):
            track = self._handle_deltas[h_idx]
            if not track or self._is_handle_track_animated(track):
                continue
            d0 = track[0][1]
            if not d0.is_identity():
                out.append((h_idx, d0))
        return out

    def format_static_handles(self) -> str:
        """Format static `t=0` handle edits as `0:dx,dy,dz,rx,ry,rz ...` matching `three_d/mesh.rs::parse_handles`."""
        tokens: list[str] = []
        for h_idx, d0 in self.static_handle_edits():
            rx, ry, rz = d0.to_kerf_euler_deg()
            dx, dy, dz = d0.t
            tokens.append(
                f"{h_idx}:"
                f"{_fmt_compact_float(dx)},{_fmt_compact_float(dy)},{_fmt_compact_float(dz)},"
                f"{_fmt_compact_float(rx)},{_fmt_compact_float(ry)},{_fmt_compact_float(rz)}"
            )
        return " ".join(tokens)

    def has_active_handle_edits(self) -> bool:
        for track in self._handle_deltas.values():
            for _, d in track:
                if not d.is_identity():
                    return True
        return False

    def has_se3_edit(self) -> bool:
        return any(not d.is_identity() for _, d in self.delta_track)

    # -- canonical content: the bytes of this object's `.glb` ---------------------------------

    def _owns_mesh(self) -> bool:
        return self._mesh_positions_world is not None and self._mesh_triangles is not None

    def _is_skinned(self) -> bool:
        return bool(self.handles) and self._cage_joints is not None and self._cage_weights is not None

    def _positions_gltf(self) -> Any:
        """Vertex positions as the `.glb` stores them: float32 in the centered glTF frame,
        `P_g = [x - mid_x, -(y - mid_y), -(z - mid_z)]`."""
        mid = (float(self.mid_world[0]), float(self.mid_world[1]), float(self.mid_world[2]))
        src = self._gltf_source
        if (
            self._mesh_positions_gltf is not None
            and src is not None
            and src[0] is self._mesh_positions_world
            and src[1] == mid
        ):
            return self._mesh_positions_gltf
        rel = np.asarray(self._mesh_positions_world, dtype=np.float64) - np.array(mid, dtype=np.float64)[None, :]
        pos_g = np.ascontiguousarray(np.stack([rel[:, 0], -rel[:, 1], -rel[:, 2]], axis=-1), dtype="<f4")
        pos_g.setflags(write=False)
        self._mesh_positions_gltf = pos_g
        self._gltf_source = (self._mesh_positions_world, mid)
        return pos_g

    def _canonical_handles(self) -> list[dict[str, Any]]:
        return [
            {
                "index": int(h.index),
                "name": str(h.name),
                "vertex_index": int(h.vertex_index),
                "anchor_world": [_rz(v, 5) for v in h.anchor_world],
            }
            for h in self.handles
        ]

    def _canonical_handle_tracks(self) -> dict[int, list[tuple[float, SE3]]]:
        """The animated cage handle tracks, in the rounded form the `.glb` records."""
        if not self.handles:
            return {}
        out: dict[int, list[tuple[float, SE3]]] = {}
        for h_idx in sorted(self._handle_deltas):
            track = self._handle_deltas[h_idx]
            if track and 0 <= int(h_idx) < len(self.handles) and self._is_handle_track_animated(track):
                out[int(h_idx)] = [(float(t) + 0.0, _canon_pose(d)) for t, d in track]
        return out

    def _specular_record(self, texture_index: int) -> dict[str, Any]:
        """`materials[m].extras.specularImage`: the specular texture and the three bake numbers
        the renderer needs to show it."""
        stats = self._atlas_stats or {}
        gain = stats.get("specular_gain")
        exponent = stats.get("specular_exponent")
        direction = stats.get("specular_dir_world")
        try:
            gain_f = float(gain)  # type: ignore[arg-type]
            exponent_f = float(exponent)  # type: ignore[arg-type]
            dir_f = [float(v) for v in direction]  # type: ignore[union-attr]
        except (TypeError, ValueError):
            gain_f, exponent_f, dir_f = float("nan"), float("nan"), []
        if len(dir_f) != 3 or not all(math.isfinite(v) for v in (gain_f, exponent_f, *dir_f)):
            raise ValueError(
                f"object `{self.id}` has a specular image but its bake record lacks a finite "
                "`specular_gain`, `specular_exponent` or `specular_dir_world`; the image could not be rendered"
            )
        return {"index": int(texture_index), "gain": gain_f, "exponent": exponent_f, "direction_world": dir_f}

    def _glb_state_key(self, duration_s: float) -> tuple[Any, ...]:
        """Cheap key of everything the `.glb` bytes depend on (arrays and images by identity)."""
        tracks = self._canonical_handle_tracks()
        small = {
            "id": self.id,
            "kind": self.kind,
            "mid": [float(v) for v in self.mid_world],
            "tall": float(self.tall_world if self._glb_tall_world is None else self._glb_tall_world),
            "bbox": [[float(v) for v in self.bbox_min], [float(v) for v in self.bbox_max]],
            "base": _canon_track(self.base_track),
            "stats": self._atlas_stats,
            "handles": self._canonical_handles(),
            "tracks": {str(k): _canon_track(tr) for k, tr in tracks.items()},
            # A cage animation is laid out on the timeline, so it depends on these too.
            "anim": [float(self.time_scale), float(self.time_offset), max(0.05, float(duration_s))] if tracks else None,
        }
        return (
            json.dumps(small, sort_keys=True, default=str),
            self._mesh_positions_world,
            self._mesh_uvs,
            self._mesh_triangles,
            self._cage_joints,
            self._cage_weights,
            self._atlas_png,
            self._specular_png,
        )

    @staticmethod
    def _same_state_key(a: tuple[Any, ...], b: tuple[Any, ...]) -> bool:
        return a[0] == b[0] and all(x is y for x, y in zip(a[1:], b[1:]))

    def _build_glb_bytes(self, duration_s: float) -> bytes:
        """This object's `.glb`: a pure function of its canonical content.

        Positions are the float32 centered values, the material is fixed (the clip's `unlit`,
        `roughness`, `metallic` and `emissive` decide the look), and `asset.extras.kerf` carries
        the solved base trajectory and bake record. A cage becomes a glTF skin whose joint nodes
        carry the handles, plus a `"cage"` animation for handle tracks that move over time.
        """
        if np is None:
            raise RuntimeError("building a world object's .glb requires `numpy`")
        if self._glb_tall_world is None:
            self._glb_tall_world = float(self.tall_world)
        mid = (float(self.mid_world[0]), float(self.mid_world[1]), float(self.mid_world[2]))
        pos_g = self._positions_gltf()
        tris = np.ascontiguousarray(self._mesh_triangles, dtype="<u4").reshape(-1)
        uvs = np.ascontiguousarray(self._mesh_uvs, dtype="<f4") if self._mesh_uvs is not None else None

        tracks = self._canonical_handle_tracks()
        kerf_extras: dict[str, Any] = {
            "schema": _OBJECT_GLB_SCHEMA,
            "kind": self.kind,
            "mid_world": [mid[0], mid[1], mid[2]],
            "tall_world": float(self._glb_tall_world),
            "bbox_min": [float(v) for v in self.bbox_min],
            "bbox_max": [float(v) for v in self.bbox_max],
            "base_track": _canon_track(self.base_track),
        }
        if self._atlas_stats:
            kerf_extras["atlas_stats"] = self._atlas_stats
        if tracks:
            kerf_extras["handle_tracks"] = {str(k): _canon_track(tr) for k, tr in tracks.items()}
        if self.handles and not self._is_skinned():
            # Without a cage skin there are no joint nodes to carry the handles.
            kerf_extras["handles"] = self._canonical_handles()

        scene = Scene3D(name=self.id, asset_extras={"kerf": kerf_extras})
        mat_extras: dict[str, Any] | None = None
        if self._atlas_png is not None:
            scene.add_texture(self._atlas_png)  # images[0]: the atlas
        if self._specular_png is not None:
            mat_extras = {"specularImage": self._specular_record(scene.add_texture(self._specular_png))}
        mat = Material(
            color="#ffffff",
            roughness=1.0,
            metallic=0.0,
            texture=self._atlas_png,
            double_sided=True,
            unlit=True,
            extras=mat_extras,
        )

        if not self._is_skinned():
            scene.mesh(pos_g, tris, uvs=uvs, mat=mat, name=self.id)
            return scene.to_glb_bytes()

        handles = self._canonical_handles()
        # The same rounded anchors give the extras, the joint translations and the bind matrices.
        anchors_g: list[Vec3] = [
            (h["anchor_world"][0] - mid[0], -(h["anchor_world"][1] - mid[1]), -(h["anchor_world"][2] - mid[2]))
            for h in handles
        ]
        _mesh_node, joint_nodes = scene.skinned_mesh(
            pos_g,
            tris,
            joints=np.ascontiguousarray(self._cage_joints, dtype="<u2"),
            weights=np.ascontiguousarray(self._cage_weights, dtype="<f4"),
            joint_anchors=anchors_g,
            joint_names=[h["name"] for h in handles],
            uvs=uvs,
            mat=mat,
            name=self.id,
            joint_extras=[{"kerf": {"handle": h}} for h in handles],
        )

        # `"cage"` channels only for handle tracks that move over time (two or more keys, or one
        # key after t=0); a single key at t=0 is the clip's declarative `handles="..."`.
        t_end = max(0.05, float(duration_s))
        for h_idx, j_node in enumerate(joint_nodes):
            track = tracks.get(h_idx)
            if not track:
                continue
            ax, ay, az = anchors_g[h_idx]
            remapped = [max(0.0, (float(ts) - self.time_offset) / self.time_scale) for ts, _ in track]
            if len(track) == 1:
                t0, d0 = remapped[0], track[0][1]
                if t0 > 1e-6:
                    times = [0.0, t0] if t0 >= t_end else [0.0, t0, t_end]
                    deltas = [SE3.identity(), d0] if t0 >= t_end else [SE3.identity(), d0, d0]
                else:
                    times = [0.0, t_end]
                    deltas = [d0, d0]
            else:
                times = remapped
                deltas = [d for _, d in track]
                # Keep timestamps strictly increasing after clamping to >= 0.
                for ti in range(1, len(times)):
                    if times[ti] <= times[ti - 1]:
                        times[ti] = times[ti - 1] + 1e-4
                if times[0] > 1e-6:
                    times = [0.0, *times]
                    deltas = [SE3.identity(), *deltas]
            scene.animate_node(
                j_node,
                times,
                translations=[(ax + d.t[0], ay - d.t[1], az - d.t[2]) for d in deltas],
                rotations_quat=[d.to_gltf_quat_xyzw() for d in deltas],
                name="cage",
            )
        return scene.to_glb_bytes()

    def _glb_payload(self, duration_s: float) -> tuple[Any, str, bytes | None, Path | None]:
        """`(state key, hash12, bytes or None, file or None)` of this object's `.glb`; built only
        when the canonical content changed since the last build or load."""
        key = self._glb_state_key(duration_s)
        memo = self._glb_memo
        if (
            memo is not None
            and memo[0] is not None
            and not self._glb_dirty
            and self._same_state_key(memo[0], key)
        ):
            return memo
        data = self._build_glb_bytes(duration_s)
        memo = (self._glb_state_key(duration_s), hashlib.sha256(data).hexdigest()[:12], data, None)
        self._glb_memo = memo
        self._glb_dirty = False
        return memo

    def content_hash(self, duration_s: float = 0.0) -> str:
        """First 12 hex digits of the SHA-256 of this object's `.glb` bytes: the `<hash12>` in
        `assets/<id>_<hash12>.glb`.

        The `.glb` holds canonical content only (geometry, UVs, atlas and specular images, cage
        skin, handle anchors, the base trajectory, animated cage tracks). What a clip declares
        (material mode, PBR scalars, rigid pose edits, static handle edits, visibility, opacity,
        scale, physics, parent, and the retime of an object without cage animation) is not in it,
        so changing those never changes the hash or writes a file. `duration_s` matters only to an
        object with animated cage handles.
        """
        if self._owns_mesh():
            return self._glb_payload(duration_s)[1]
        if self.glb_path is not None and self.glb_path.is_file():
            return _file_hash12(self.glb_path)
        h = hashlib.sha256()
        h.update(b"kerf.glb.ref.v1\n")
        h.update(self.id.encode("utf-8"))
        h.update(b"\x00")
        h.update(self.kind.encode("utf-8"))
        h.update(struct.pack("<4d", *self.mid_world, float(self.tall_world)))
        return h.hexdigest()[:12]

    def glb_name(self, duration_s: float = 0.0) -> str:
        """File name of this object's content-addressed `.glb` (`<id>_<hash12>.glb`); writes nothing."""
        if not self._owns_mesh() and not (self.glb_path is not None and self.glb_path.is_file()):
            raise RuntimeError(f"object `{self.id}` has neither mesh arrays nor an existing glb_path")
        return f"{self.id}_{self.content_hash(duration_s)}.glb"

    def ensure_glb(self, assets_dir: Path, duration_s: float = 0.0) -> Path:
        """Return the immutable `assets/<id>_<hash12>.glb` for this object, writing it only if
        that file is not there yet."""
        assets_dir = Path(assets_dir)
        if self._owns_mesh():
            key, h12, data, source = self._glb_payload(duration_s)
            target = assets_dir / f"{self.id}_{h12}.glb"
            if not target.is_file():
                if data is None and source is not None and source.is_file():
                    data = source.read_bytes()  # the exact file this object was loaded from
                if data is None:
                    data = self._build_glb_bytes(duration_s)
                _atomic_write_bytes(target, data)
            # Once the bytes are on disk there is no need to hold them.
            self._glb_memo = (key, h12, None, target)
            self.glb_path = target
            return target

        if self.glb_path is not None and self.glb_path.is_file():
            # Named by what the file holds, never by what its name says it holds.
            dst = assets_dir / f"{self.id}_{_file_hash12(self.glb_path)}.glb"
            if not dst.is_file():
                _atomic_write_bytes(dst, self.glb_path.read_bytes())
            self.glb_path = dst
            return dst

        raise RuntimeError(f"object `{self.id}` has neither mesh arrays nor an existing glb_path")

    def rebuild_glb(self, out_path: Path, duration_s: float) -> Path:
        """Build this object's `.glb` from its canonical content and write it to `out_path`.

        The bytes depend on nothing else, so building again from an object loaded from a `.glb`
        gives that file back byte for byte.
        """
        if not self._owns_mesh():
            if self.glb_path is not None and self.glb_path.is_file():
                return self.glb_path
            raise RuntimeError(f"object `{self.id}` has neither mesh arrays nor an existing glb_path")
        data = self._build_glb_bytes(duration_s)
        out_path = Path(out_path)
        _atomic_write_bytes(out_path, data)
        self._glb_memo = (self._glb_state_key(duration_s), hashlib.sha256(data).hexdigest()[:12], None, out_path)
        self._glb_dirty = False
        self.glb_path = out_path
        return out_path


def _object_from_glb(oid: str, doc: GlbDocument, path: Path | None) -> WorldObject | None:
    """The world object a Kerf object `.glb` describes, or None for any other `.glb`.

    Everything canonical comes from the file: the mesh arrays as stored (float32 positions kept
    as they are), both images, the cage skin and its handles, the base trajectory, animated
    handle tracks and the bake record. What the clip declares is applied by the caller.
    """
    extras = doc.asset_extras or {}
    kerf = extras.get("kerf")
    if not isinstance(kerf, dict) or kerf.get("schema") != _OBJECT_GLB_SCHEMA:
        return None
    gltf = doc.json
    try:
        prim = gltf["meshes"][0]["primitives"][0]
        attrs = prim["attributes"]
        pos_g = tris = uvs = joints = weights = None
        if np is not None:
            # Without `numpy` the object carries no arrays and keeps using the file as it is.
            pos_g = doc.accessor(attrs["POSITION"])
            tris = doc.accessor(prim["indices"]).reshape(-1, 3)
            uvs = doc.accessor(attrs["TEXCOORD_0"]) if "TEXCOORD_0" in attrs else None
            joints = doc.accessor(attrs["JOINTS_0"]) if "JOINTS_0" in attrs else None
            weights = doc.accessor(attrs["WEIGHTS_0"]) if "WEIGHTS_0" in attrs else None
        material = gltf["materials"][prim["material"]] if "material" in prim else {}
        base_tex = (material.get("pbrMetallicRoughness") or {}).get("baseColorTexture")
        atlas_png = doc.texture_image_bytes(base_tex["index"]) if isinstance(base_tex, dict) else None
        spec = (material.get("extras") or {}).get("specularImage")
        specular_png = doc.texture_image_bytes(spec["index"]) if isinstance(spec, dict) else None
        handles: list[CageHandleInfo] = []
        skins = gltf.get("skins") or []
        if skins:
            for node_idx in skins[0]["joints"]:
                handle = ((doc.node_extras(node_idx) or {}).get("kerf") or {}).get("handle")
                if not isinstance(handle, dict):
                    raise ValueError(f"joint node {node_idx} carries no Kerf handle record")
                handles.append(CageHandleInfo.from_dict(handle))
        else:
            handles = [CageHandleInfo.from_dict(h) for h in kerf.get("handles") or []]
        mid = tuple(float(v) for v in kerf["mid_world"])
        handle_deltas = {int(k): _track_from_canon(tr) for k, tr in (kerf.get("handle_tracks") or {}).items()}
        obj = WorldObject(
            id=oid,
            kind=str(kerf["kind"]),
            mid_world=mid,  # type: ignore[arg-type]
            tall_world=float(kerf["tall_world"]),
            bbox_min=tuple(float(v) for v in kerf["bbox_min"]),  # type: ignore[arg-type]
            bbox_max=tuple(float(v) for v in kerf["bbox_max"]),  # type: ignore[arg-type]
            glb_path=path,
            handles=handles,
            base_track=_track_from_canon(kerf.get("base_track") or []),
            _handle_deltas=handle_deltas,
            _mesh_uvs=uvs,
            _mesh_triangles=tris,
            _atlas_png=atlas_png,
            _specular_png=specular_png,
            _cage_joints=joints,
            _cage_weights=weights,
            _atlas_stats=dict(kerf.get("atlas_stats") or {}),
        )
    except (KeyError, IndexError, TypeError, AttributeError) as err:
        raise ValueError(f"`{path}` is marked as a Kerf world object but is not laid out as one: {err!r}") from None
    if pos_g is not None:
        # World positions are derived for the API; the stored float32 values stay the canonical ones.
        pos_w = np.array(mid, dtype=np.float64)[None, :] + pos_g.astype(np.float64) * np.array([1.0, -1.0, -1.0])
        obj._mesh_positions_world = pos_w
        obj._mesh_positions_gltf = pos_g
        obj._gltf_source = (pos_w, mid)
    obj._glb_tall_world = float(kerf["tall_world"])
    return obj


# ---------------------------------------------------------------------------
# Sovereign 4D World Container
# ---------------------------------------------------------------------------


class World:
    """Unified Non-Gaussian Sovereign 4D World scene graph.

    All objects (footage-extracted static background shell, dynamic foreground objects, Python
    `Scene3D` models, lights, cameras, 3D titles) live in ONE metric Kerf coordinate frame and
    compile deterministically to canonical `.kerf` via `world.to_project()`.
    """

    def __init__(
        self,
        *,
        size: tuple[int, int] = (1280, 720),
        fps: float = 30.0,
        duration_s: float = 2.0,
        out_dir: str | Path | None = None,
        camera: WorldCamera | None = None,
    ) -> None:
        self.size: tuple[int, int] = (int(size[0]), int(size[1]))
        self.fps: float = float(fps)
        self.duration_s: float = max(1.0 / max(self.fps, 1.0), float(duration_s))
        self.aspect: float = self.size[0] / max(1, self.size[1])
        self.out_dir: Path = (
            Path(out_dir).resolve()
            if out_dir is not None
            else Path(tempfile.mkdtemp(prefix="kerf_world_"))
        )
        self.out_dir.mkdir(parents=True, exist_ok=True)
        self.camera: WorldCamera = camera if camera is not None else WorldCamera(aspect=self.aspect)
        self._objects: dict[str, WorldObject] = {}
        self._object_order: list[str] = []
        self._lights: dict[str, WorldLight] = {}
        self._light_order: list[str] = []
        self.sh_probe: dict[str, Any] | None = None
        # Clip ids this world wrote to or read from its `project.kerf`, by what they are
        # ("camera" | "light" | "object" | "meta"): what `save()` may replace or retire.
        self._owned_clips: dict[str, str] = {}
        # The files of the legacy `world.json` this world was read from, until a save has
        # written all they held into the current layout and removed them.
        self._legacy_files: list[Path] = []
        # The last document `_anchor_meta` loaded on trial, and what it loaded as.
        self._trial_memo: tuple[Any, World] | None = None
        # Asset files each staged proposal created: what `discard_proposal()` may remove.
        self._staged_assets: dict[str, list[str]] = {}
        # Objects a load read from a Kerf object `.glb` (their base is the file's, not the clip's).
        self._glb_loaded: set[str] = set()

    @property
    def objects(self) -> list[WorldObject]:
        return [self._objects[oid] for oid in self._object_order]

    @property
    def lights(self) -> list[WorldLight]:
        return [self._lights[lid] for lid in self._light_order]

    def obj(self, id: str) -> WorldObject:
        if id not in self._objects:
            raise KeyError(f"unknown world object `{id}` (available: {self._object_order})")
        return self._objects[id]

    def light(self, id: str) -> WorldLight:
        if id not in self._lights:
            raise KeyError(f"unknown world light `{id}` (available: {self._light_order})")
        return self._lights[id]

    def _register_obj(self, obj: WorldObject) -> WorldObject:
        if _is_anchor_id(obj.id):
            raise ValueError(f"`{obj.id}` is reserved for the world anchor clip; give the object another id")
        if obj.id not in self._objects:
            self._object_order.append(obj.id)
        self._objects[obj.id] = obj
        return obj

    def add_light(
        self,
        id: str,
        *,
        kind: str = "point",
        pos: Vec3 = (-0.6, -0.5, -0.5),
        color: str = "#ffffff",
        intensity: float = 1.2,
        shadow: float = 0.0,
        size: float | None = None,
        image: str | None = None,
        sh_coeffs: Sequence[float] | str | None = None,
    ) -> WorldLight:
        norm_sh: list[float] | None = None
        if sh_coeffs is not None:
            norm_sh = _normalize_sh_coeffs(sh_coeffs)
            if norm_sh is None:
                raise ValueError("`sh_coeffs` must contain 27 finite floats (flat 27, 3x9 matrix, or string)")
        lt = WorldLight(
            id=id,
            kind=kind,
            pos=(float(pos[0]), float(pos[1]), float(pos[2])),
            color=color,
            intensity=float(intensity),
            shadow=float(shadow),
            size=size,
            image=image,
            sh_coeffs=norm_sh,
        )
        if id not in self._lights:
            self._light_order.append(id)
        self._lights[id] = lt
        return lt

    def clear_lights(self) -> World:
        self._lights.clear()
        self._light_order.clear()
        return self

    def frame_object(
        self,
        obj: WorldObject | str,
        *,
        framing: str = "medium",
        headroom: float = 0.10,
        screen_x: float = 0.50,
        frame_x: float | None = None,
        avoid: WorldObject | str | None = None,
    ) -> World:
        """Bind Kerf's projective Toric camera framing directly to a Sovereign 4D World object.

        `screen_x` is normalized horizontal screen position in `[0, 1]` (`0.50` = center), converted
        to Kerf's signed `frame_x = clamp(screen_x - 0.5, -0.45, 0.45)` offset. Pass `frame_x`
        directly to specify a signed offset in `[-0.45, 0.45]`.
        """
        oid = obj.id if isinstance(obj, WorldObject) else str(obj)
        if oid not in self._objects:
            raise KeyError(f"unknown world object `{oid}` (available: {self._object_order})")
        self.camera.toric_target = oid
        self.camera.toric_framing = str(framing)
        self.camera.toric_headroom = float(headroom)
        signed_x = float(frame_x) if frame_x is not None else (float(screen_x) - 0.5)
        self.camera.toric_screen_x = max(-0.45, min(0.45, signed_x))
        self.camera.toric_avoid = (
            avoid.id if isinstance(avoid, WorldObject) else (str(avoid) if avoid else None)
        )
        return self

    def register_instance(
        self,
        obj: WorldObject | str,
        *,
        bank: str,
        image: str | Path | bytes | object | None = None,
        id_rgb: tuple[int, int, int] | None = None,
        area_px: int = 0,
        kerf_gen_url: str | None = None,
        token: str | None = None,
    ) -> dict[str, Any]:
        """Register a Sovereign 4D World object into `kerf-gen`'s DriveBlox `InstanceMemoryBank`."""
        target = obj if isinstance(obj, WorldObject) else self.obj(str(obj))
        img_payload = image if image is not None else target._atlas_png
        if img_payload is None:
            raise ValueError(
                f"world object `{target.id}` has no baked atlas PNG; pass `image=` explicitly"
            )
        return Project.register_instance(
            bank,
            target.id,
            img_payload,
            id_rgb=id_rgb,
            area_px=area_px,
            kerf_gen_url=kerf_gen_url,
            token=token,
        )

    def apply_sh_lighting(
        self,
        *,
        shadow: float = 0.35,
        key_scale: float = 1.0,
        ambient_scale: float = 1.0,
        use_sh9: bool = True,
    ) -> World:
        """Install Kerf `light@1` lighting matching the estimated SH light probe.

        When `use_sh9=True` and `self.sh_probe` includes a 3x9 Order-2 `sh9_rgb` matrix, emits a
        single native `kind="sh"` Order-2 Spherical Harmonics light (`id="sh_probe"`). Falls back
        to ambient + directional key lights when `sh9_rgb` is absent or `use_sh9=False`.
        """
        if not self.sh_probe:
            self.add_light("sh_amb", kind="ambient", pos=(0.0, 0.0, 0.0), color="#d8e4f5", intensity=0.45)
            self.add_light("sh_key", kind="directional", pos=(0.35, 0.65, 0.65), color="#fff6eb", intensity=1.1, shadow=shadow)
            return self
        if use_sh9:
            sh9_flat = _normalize_sh_coeffs(self.sh_probe.get("sh9_rgb"))
            if sh9_flat is not None:
                self.add_light(
                    "sh_probe",
                    kind="sh",
                    pos=(0.0, 0.0, 0.0),
                    color="#ffffff",
                    intensity=round(float(key_scale), 4),
                    sh_coeffs=sh9_flat,
                )
                return self
        amb = self.sh_probe.get("ambient_rgb", [0.4, 0.4, 0.4])
        amb_max = max(float(amb[0]), float(amb[1]), float(amb[2]), 1e-4)
        amb_hex = _linear_rgb_to_hex([c / amb_max for c in amb])
        key_c = self.sh_probe.get("key_color_rgb", [1.0, 1.0, 1.0])
        key_hex = _linear_rgb_to_hex(key_c)
        shine = self.sh_probe.get("key_shine_dir", [0.3, 0.65, 0.7])
        self.add_light(
            "sh_ambient",
            kind="ambient",
            pos=(0.0, 0.0, 0.0),
            color=amb_hex,
            intensity=round(amb_max * ambient_scale, 4),
        )
        self.add_light(
            "sh_key",
            kind="directional",
            pos=(float(shine[0]), float(shine[1]), float(shine[2])),
            color=key_hex,
            intensity=round(float(self.sh_probe.get("key_intensity", 1.0)) * key_scale, 4),
            shadow=shadow,
            size=4.0,
        )
        return self

    def relight(self, preset: str = "studio", *, shadow: float = 0.45, intensity: float = 1.0, include_shells: bool = True) -> World:
        """Switch extracted objects to `relightable_pbr` and install a dramatic/studio/neon light rig."""
        if include_shells:
            for obj in self.objects:
                if obj.kind in ("video_shell", "video_layer"):
                    obj.set_material_mode("relightable_pbr")
        self.clear_lights()
        key = preset.lower()
        if key == "matched":
            return self.apply_sh_lighting(shadow=shadow, key_scale=intensity, ambient_scale=intensity)
        rigs = {
            "studio": [
                ("key", "point", (-0.75, -0.65, -0.60), "#fff6eb", 1.35, shadow, 0.14),
                ("fill", "ambient", (0.0, 0.0, 0.0), "#d6e6ff", 0.38, 0.0, None),
                ("rim", "point", (0.55, -0.55, 1.15), "#d8ecff", 0.90, 0.0, None),
            ],
            "neon": [
                ("key", "point", (-0.70, -0.35, -0.55), "#30f0ff", 1.45, shadow, 0.12),
                ("fill", "point", (0.75, -0.25, -0.45), "#ff30b8", 1.10, 0.0, 0.12),
                ("amb", "ambient", (0.0, 0.0, 0.0), "#3a2860", 0.35, 0.0, None),
            ],
            "dramatic": [
                ("key", "point", (-0.85, -0.60, -0.45), "#ffe2bd", 1.65, max(shadow, 0.6), 0.10),
                ("fill", "ambient", (0.0, 0.0, 0.0), "#263656", 0.28, 0.0, None),
                ("rim", "point", (0.70, -0.50, 1.20), "#7cc4ff", 1.25, 0.0, None),
            ],
            "sunset": [
                ("key", "directional", (-0.75, 0.30, 0.45), "#ff9a52", 1.50, shadow, 4.0),
                ("fill", "ambient", (0.0, 0.0, 0.0), "#6a5aa0", 0.42, 0.0, None),
                ("rim", "point", (0.40, -0.45, 1.15), "#ffd488", 0.95, 0.0, None),
            ],
        }
        if key not in rigs:
            raise ValueError(f"unknown relight preset `{preset}` (expected {sorted(rigs) + ['matched']})")
        for suffix, lkind, pos, col, base_i, sh, sz in rigs[key]:
            self.add_light(
                f"relight_{suffix}",
                kind=lkind,
                pos=pos,
                color=col,
                intensity=round(base_i * intensity, 4),
                shadow=sh,
                size=sz,
            )
        return self

    def add_scene3d(
        self,
        id: str,
        scene: Scene3D | Path | str,
        *,
        pos: Vec3 = (0.0, 0.0, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        height: float = 0.35,
        roughness: float | None = None,
        metallic: float | None = None,
        emissive: float = 0.0,
        physics: str = "none",
        parent: WorldObject | str | None = None,
    ) -> WorldObject:
        """Add a procedural Python `Scene3D` (or external `.glb`) directly into the Sovereign 4D World.

        Leaves `roughness=None` and `metallic=None` by default so per-part glTF PBR materials
        authored on `Scene3D` are preserved intact unless explicitly overridden.
        """
        _validate_object_id(id)
        assets_dir = self.out_dir / "assets"
        assets_dir.mkdir(parents=True, exist_ok=True)
        if isinstance(scene, Scene3D):
            raw_glb = scene.to_glb_bytes()
            h12 = hashlib.sha256(raw_glb).hexdigest()[:12]
            glb_path = assets_dir / f"{id}_{h12}.glb"
            if not glb_path.is_file():
                _atomic_write_bytes(glb_path, raw_glb)
        else:
            glb_path = Path(scene).resolve()
        h = max(1e-4, float(height))
        half = h * 0.5
        obj = WorldObject(
            id=id,
            kind="python_3d",
            mid_world=(float(pos[0]), float(pos[1]), float(pos[2])),
            tall_world=h,
            bbox_min=(pos[0] - half, pos[1] - half, pos[2] - half),
            bbox_max=(pos[0] + half, pos[1] + half, pos[2] + half),
            glb_path=glb_path,
            material_mode="relightable_pbr",
            roughness=roughness,
            metallic=metallic,
            emissive=emissive,
            physics=physics,
            parent_id=parent.id if isinstance(parent, WorldObject) else parent,
            base_track=[(0.0, SE3.from_kerf_euler_deg(rot[0], rot[1], rot[2], pos))],
        )
        return self._register_obj(obj)

    def add_title(
        self,
        id: str,
        text: str,
        *,
        pos: Vec3 = (0.0, -0.25, 0.0),
        rot: Vec3 = (0.0, 0.0, 0.0),
        size: float = 0.075,
        color: str = "#ffffff",
        parent: WorldObject | str | None = None,
    ) -> WorldObject:
        """Place a 3D world-anchored title card in the same unified matrix space."""
        obj = WorldObject(
            id=id,
            kind="title_3d",
            mid_world=(float(pos[0]), float(pos[1]), float(pos[2])),
            tall_world=float(size),
            bbox_min=(pos[0] - 0.25, pos[1] - size * 0.6, pos[2] - 0.01),
            bbox_max=(pos[0] + 0.25, pos[1] + size * 0.6, pos[2] + 0.01),
            title_text=str(text),
            title_color=color,
            title_size=float(size),
            parent_id=parent.id if isinstance(parent, WorldObject) else parent,
            base_track=[(0.0, SE3.from_kerf_euler_deg(rot[0], rot[1], rot[2], pos))],
        )
        return self._register_obj(obj)

    @classmethod
    def from_frames(
        cls,
        frames: Sequence[str | Path | Any],
        depths: Sequence[Any] | None = None,
        camera_keys: Sequence[CameraKey] | None = None,
        *,
        masks: Sequence[Sequence[Any]] | Sequence[Any] | None = None,
        layer_ids: Sequence[str] | None = None,
        layer_tracks: dict[str, Sequence[SE3]] | None = None,
        fps: float = 30.0,
        duration_s: float | None = None,
        out_dir: str | Path | None = None,
        bg_grid: tuple[int, int] = (48, 32),
        fg_grid: tuple[int, int] = (32, 24),
        atlas_size: tuple[int, int] = (512, 512),
        k_handles: int = 6,
        ref_frame: int = 0,
        default_depth: float = KERF_REST_DIST,
        fg_relief: float = 0.06,
        use_rust_baker: bool = True,
    ) -> World:
        """Build a Sovereign 4D World from observed video frames, depths, cameras, and optional layer masks.

        Args:
            frames: Sequence of `M` RGB frames (`(H, W, 3)` uint8, PIL Images, or paths).
            depths: Optional sequence of `M` forward camera depth maps (`ahead > 0` in frame heights).
                When omitted, uses a planar depth field at `default_depth`.
            camera_keys: Optional sequence of `M` `CameraKey` poses (one per frame). Defaults to static camera.
            masks: Optional foreground object masks:
                - Either a single layer's masks `[mask_frame_0, ..., mask_frame_{M-1}]` (each `(H, W)` bool/u8),
                - Or multiple layers `[[layer0_f0, ...], [layer1_f0, ...]]`.
                Foreground footprints are automatically excluded from the background shell's depth
                field (harmonically inpainted) AND its multi-frame UV atlas (`valid_mask = ~union_fg`),
                producing a clean disoccluded background shell + independently controllable skinned
                foreground 3D objects!
            layer_tracks: Optional per-foreground-layer world SE(3) poses per frame `[T_0, ..., T_{M-1}]`
                (relative to `ref_frame` or absolute center poses). When omitted, estimated automatically
                from 3D mask centroid displacement across frames!
            k_handles: Number of topology-agnostic harmonic cage handles attached to each foreground object.
        """
        _require_numpy()
        if not frames:
            raise ValueError("World.from_frames requires at least one frame")
        fps = float(fps)
        if not math.isfinite(fps) or fps <= 0.0:
            raise ValueError(f"World.from_frames requires finite fps > 0, got {fps!r}")
        rgb_raw = [_load_rgb(f) for f in frames]
        h_img, w_img, _ = rgb_raw[0].shape
        rgb_list: list[np.ndarray] = [rgb_raw[0]]
        for im in rgb_raw[1:]:
            if im.shape[0] != h_img or im.shape[1] != w_img:
                im = np.asarray(
                    Image.fromarray(im, mode="RGB").resize((w_img, h_img), Image.LANCZOS),
                    dtype=np.uint8,
                )
            rgb_list.append(im)
        m_frames = len(rgb_list)
        aspect = w_img / max(1, h_img)

        dur = float(duration_s) if duration_s is not None else max(1.0 / fps, (m_frames - 1) / fps if m_frames > 1 else 2.0)

        # Normalize camera keys (1 per frame).
        if camera_keys is None:
            cam_keys = [
                CameraKey(t=(i / max(1, m_frames - 1)) * dur if m_frames > 1 else 0.0)
                for i in range(m_frames)
            ]
        else:
            cam_keys = list(camera_keys)
            if len(cam_keys) != m_frames:
                raise ValueError(f"camera_keys length {len(cam_keys)} != frames length {m_frames}")
            # Ensure monotonic timestamps when caller left default t=0 on multi-frame inputs.
            if m_frames > 1 and all(abs(k.t) < 1e-9 for k in cam_keys):
                cam_keys = [
                    CameraKey(
                        t=(i / (m_frames - 1)) * dur,
                        x=k.x, y=k.y, z=k.z, pan=k.pan, tilt=k.tilt, roll=k.roll, fov=k.fov,
                    )
                    for i, k in enumerate(cam_keys)
                ]

        # Normalize depth maps (forward depth `ahead > 0` in Kerf frame heights).
        depth_list: list[np.ndarray] = []
        if depths is None:
            for _ in range(m_frames):
                depth_list.append(np.full((h_img, w_img), float(default_depth), dtype=np.float32))
        else:
            if len(depths) != m_frames:
                raise ValueError(f"depths length {len(depths)} != frames length {m_frames}")
            for d in depths:
                arr = np.asarray(d, dtype=np.float32)
                if arr.ndim == 3:
                    arr = arr[..., 0]
                if arr.shape != (h_img, w_img):
                    arr = _resample_f32_bilinear(arr, h_img, w_img)
                finite = np.isfinite(arr) & (arr > 1e-3)
                fill_v = float(np.median(arr[finite])) if np.any(finite) else float(default_depth)
                depth_list.append(np.where(finite, arr, fill_v).astype(np.float32))

        # Normalize foreground masks into `list[list[np.ndarray]]` of shape `(n_layers, m_frames, H, W)`.
        fg_layers: list[list[np.ndarray]] = []
        if masks is not None:
            if isinstance(masks, np.ndarray) and masks.ndim == 4:
                for layer_arr in masks:
                    if len(layer_arr) != m_frames:
                        raise ValueError(f"mask layer length {len(layer_arr)} != frames length {m_frames}")
                    fg_layers.append([_coerce_mask(m, h_img, w_img) for m in layer_arr])
            elif isinstance(masks, np.ndarray) and masks.ndim == 3:
                if len(masks) != m_frames:
                    raise ValueError(f"masks length {len(masks)} != frames length {m_frames}")
                fg_layers.append([_coerce_mask(m, h_img, w_img) for m in masks])
            elif len(masks) > 0:
                first = masks[0]
                is_multi_layer = (
                    isinstance(first, (list, tuple))
                    and len(first) > 0
                    and (
                        isinstance(first[0], (np.ndarray, Image.Image, str, Path))
                        or (isinstance(first[0], (list, tuple)) and len(first[0]) > 0 and isinstance(first[0][0], (list, tuple)))
                    )
                ) or (isinstance(first, np.ndarray) and first.ndim == 3 and first.shape[0] == m_frames and first.shape[1:] != (3, 3))
                if is_multi_layer:
                    for layer_m in masks:
                        if len(layer_m) != m_frames:
                            raise ValueError(f"mask layer length {len(layer_m)} != frames length {m_frames}")
                        fg_layers.append([_coerce_mask(m, h_img, w_img) for m in layer_m])
                else:
                    if len(masks) != m_frames:
                        raise ValueError(f"masks length {len(masks)} != frames length {m_frames}")
                    fg_layers.append([_coerce_mask(m, h_img, w_img) for m in masks])

        ref_idx = max(0, min(m_frames - 1, int(ref_frame)))
        world = cls(
            size=(w_img, h_img),
            fps=fps,
            duration_s=dur,
            out_dir=out_dir,
            camera=WorldCamera(cam_keys, aspect=aspect, geodesic=True),
        )
        assets_dir = world.out_dir / "assets"
        assets_dir.mkdir(parents=True, exist_ok=True)

        # Build union foreground mask per frame so the background shell gets a clean uncontaminated plate!
        union_fg_masks: list[np.ndarray] = []
        for fi in range(m_frames):
            u_m = np.zeros((h_img, w_img), dtype=bool)
            for layer in fg_layers:
                u_m |= layer[fi]
            union_fg_masks.append(u_m)

        # ------------------------------------------------------------------
        # 1. Prepare Static Background Shell & Foreground Dynamic Layer Meshes
        # ------------------------------------------------------------------
        bg_depth_ref = depth_list[ref_idx].copy()
        if np.any(union_fg_masks[ref_idx]):
            # Smoothly fill background depth behind foreground masks so moving foreground objects
            # reveals a clean geometric background surface without stretched depth cliffs.
            bg_depth_ref = _inpaint_depth_harmonic(bg_depth_ref, ~union_fg_masks[ref_idx])

        bg_uv_bounds = _compute_union_frustum_bounds(
            cam_keys, depth_list, ref_idx, aspect
        )
        bg_pos_w, bg_uvs, bg_tris = _build_depth_sheet_mesh(
            bg_depth_ref,
            cam_keys[ref_idx],
            aspect,
            grid_w=bg_grid[0],
            grid_h=bg_grid[1],
            mask=None,
            uv_bounds=bg_uv_bounds,
        )
        bg_valid_masks = [
            _erode_mask_u8(~union_fg_masks[fi], radius=2) if np.any(union_fg_masks[fi]) else None
            for fi in range(m_frames)
        ]

        bake_jobs: list[dict[str, Any]] = [
            {
                "id": "bg_shell",
                "positions_world": bg_pos_w,
                "uvs": bg_uvs,
                "triangles": bg_tris,
                "valid_masks": bg_valid_masks,
                "object_poses": None,
                "k_handles": 0,
                "estimate_lighting": True,
            }
        ]
        # With no depth measured, the background and what moves in front of it would lie on one
        # plane, and the layer's back, `fg_relief` deep, behind the background that it hides.
        # A layer is in front of what it covers: it is brought toward each frame's camera along
        # that camera's own rays, which leaves every pixel of it where the frame has it.
        if depths is None:
            # By the usual share, or by as much as clears the layer's own back if that is more.
            fg_depth_list = [
                depth
                * np.float32(
                    min(_NEARER_THAN_BEHIND, max(0.5, 1.0 - 1.5 * float(fg_relief) / max(float(np.mean(depth)), 1e-6)))
                )
                for depth in depth_list
            ]
        else:
            fg_depth_list = depth_list
        fg_prepared: list[dict[str, Any]] = []
        for li, layer_masks in enumerate(fg_layers):
            lid = _validate_object_id(
                layer_ids[li] if (layer_ids and li < len(layer_ids)) else f"fg_{li}"
            )
            # The layer's shape is taken from the frame that shows the most of it: all of it
            # inside the frame if any frame has it so, and the reference frame among equals.
            l_ref = _fullest_frame(layer_masks, ref_idx)
            if l_ref < 0:
                continue
            # A layer the caller gave poses for is where those poses put it.
            placed = bool(layer_tracks and lid in layer_tracks)
            layer_depths = depth_list if placed else fg_depth_list

            fg_pos_w, fg_uvs, fg_tris = _build_depth_sheet_mesh(
                layer_depths[l_ref],
                cam_keys[l_ref],
                aspect,
                grid_w=fg_grid[0],
                grid_h=fg_grid[1],
                mask=layer_masks[l_ref],
                solid_back=True,
                back_thickness=fg_relief,
            )
            if len(fg_tris) == 0:
                continue

            # Determine per-frame rigid object trajectory (relative to reference frame mesh).
            ref_mid = 0.5 * (fg_pos_w.min(axis=0) + fg_pos_w.max(axis=0))
            if layer_tracks and lid in layer_tracks:
                abs_poses = list(layer_tracks[lid])
                if len(abs_poses) != m_frames:
                    raise ValueError(f"layer_tracks[{lid!r}] length {len(abs_poses)} != {m_frames}")
                ref_pose = abs_poses[l_ref]
                ref_inv = ref_pose.inverse()
                rel_poses = [p @ ref_inv for p in abs_poses]
                base_track = [
                    (cam_keys[fi].t, SE3(R=rel_poses[fi].R, t=rel_poses[fi].transform_point(ref_mid)))
                    for fi in range(m_frames)
                ]
            else:
                # Estimate rigid translation track from masked 3D centroid in each frame!
                rel_poses = []
                base_track = []
                ref_c = _masked_3d_centroid(layer_depths[l_ref], layer_masks[l_ref], cam_keys[l_ref], aspect)
                if ref_c is None:
                    ref_c = (float(ref_mid[0]), float(ref_mid[1]), float(ref_mid[2]))
                centroids = [
                    _masked_3d_centroid(layer_depths[fi], layer_masks[fi], cam_keys[fi], aspect)
                    for fi in range(m_frames)
                ]
                centroids = _whole_centroids(centroids, layer_masks, [key.t for key in cam_keys])
                for fi in range(m_frames):
                    c_fi = centroids[fi]
                    if c_fi is None:
                        rel_t = (0.0, 0.0, 0.0)
                    else:
                        rel_t = (c_fi[0] - ref_c[0], c_fi[1] - ref_c[1], c_fi[2] - ref_c[2])
                    rel_pose = SE3.from_translation(*rel_t)
                    rel_poses.append(rel_pose)
                    base_track.append(
                        (
                            cam_keys[fi].t,
                            SE3.from_translation(
                                float(ref_mid[0]) + rel_t[0],
                                float(ref_mid[1]) + rel_t[1],
                                float(ref_mid[2]) + rel_t[2],
                            ),
                        )
                    )

            # Collapse constant base tracks to a single keyframe for cleaner `.kerf` output.
            if len(base_track) > 1 and all(
                (base_track[0][1].inverse() @ p).is_identity(tol=1e-5) for _, p in base_track[1:]
            ):
                base_track = [base_track[0]]

            fg_valid_masks = [
                (layer_masks[fi].astype(np.uint8) * 255) for fi in range(m_frames)
            ]
            bake_jobs.append(
                {
                    "id": lid,
                    "positions_world": fg_pos_w,
                    "uvs": fg_uvs,
                    "triangles": fg_tris,
                    "valid_masks": fg_valid_masks,
                    "object_poses": rel_poses,
                    "k_handles": max(0, int(k_handles)),
                    "estimate_lighting": False,
                }
            )
            fg_prepared.append(
                {
                    "id": lid,
                    "positions_world": fg_pos_w,
                    "uvs": fg_uvs,
                    "triangles": fg_tris,
                    "base_track": base_track,
                }
            )

        # ------------------------------------------------------------------
        # 2. Single-Process Multi-Object Batch Bake (writes shared obs_i.rgb once!)
        # ------------------------------------------------------------------
        bake_results = _bake_batch_mesh_atlas_and_cage(
            rgb_frames=rgb_list,
            camera_keys=cam_keys,
            object_jobs=bake_jobs,
            atlas_size=atlas_size,
            use_rust=use_rust_baker,
        )

        def _build_atlas_stats_and_spec(res: dict[str, Any]) -> tuple[dict[str, Any], bytes | None]:
            stats: dict[str, Any] = {
                "observed_ratio": round(float(res["observed_ratio"]), 4),
                "observed_texels": int(res["observed_texels"]),
                "filled_texels": int(res["filled_texels"]),
            }
            spec_png: bytes | None = None
            spec_gain = res.get("specular_gain")
            if spec_gain is not None and math.isfinite(float(spec_gain)) and float(spec_gain) > 0.0:
                # Kept at full precision: the renderer reads these three back from the `.glb`.
                stats["specular_gain"] = float(spec_gain)
                spec_dir = res.get("specular_dir_world")
                if spec_dir is not None and len(spec_dir) == 3:
                    stats["specular_dir_world"] = [float(v) for v in spec_dir]
                spec_exp = res.get("specular_exponent")
                if spec_exp is not None and math.isfinite(float(spec_exp)):
                    stats["specular_exponent"] = float(spec_exp)
                spec_rgb = res.get("specular_rgb")
                if spec_rgb is not None:
                    spec_png = _encode_png_rgb(spec_rgb)
            return stats, spec_png

        bg_bake = bake_results[0]
        world.sh_probe = bg_bake.get("light_probe")
        bg_stats, bg_spec_png = _build_atlas_stats_and_spec(bg_bake)
        bg_obj = WorldObject(
            id="bg_shell",
            kind="video_shell",
            mid_world=tuple(bg_bake["mid_world"]),  # type: ignore[arg-type]
            tall_world=float(bg_bake["tall_world"]),
            bbox_min=tuple(bg_bake["bbox_min"]),  # type: ignore[arg-type]
            bbox_max=tuple(bg_bake["bbox_max"]),  # type: ignore[arg-type]
            material_mode="unlit_footage",
            _mesh_positions_world=bg_pos_w,
            _mesh_uvs=bg_uvs,
            _mesh_triangles=bg_tris,
            _atlas_png=_encode_png_rgb(bg_bake["atlas_rgb"]),
            _specular_png=bg_spec_png,
            _atlas_stats=bg_stats,
        )
        bg_obj.ensure_glb(assets_dir, world.duration_s)
        world._register_obj(bg_obj)

        for prep, fg_bake in zip(fg_prepared, bake_results[1:]):
            handles = [CageHandleInfo.from_dict(h) for h in (fg_bake.get("handles") or [])]
            fg_stats, fg_spec_png = _build_atlas_stats_and_spec(fg_bake)
            fg_obj = WorldObject(
                id=prep["id"],
                kind="video_layer",
                mid_world=tuple(fg_bake["mid_world"]),  # type: ignore[arg-type]
                tall_world=float(fg_bake["tall_world"]),
                bbox_min=tuple(fg_bake["bbox_min"]),  # type: ignore[arg-type]
                bbox_max=tuple(fg_bake["bbox_max"]),  # type: ignore[arg-type]
                material_mode="unlit_footage",
                handles=handles,
                base_track=prep["base_track"],
                _mesh_positions_world=prep["positions_world"],
                _mesh_uvs=prep["uvs"],
                _mesh_triangles=prep["triangles"],
                _atlas_png=_encode_png_rgb(fg_bake["atlas_rgb"]),
                _specular_png=fg_spec_png,
                _cage_joints=fg_bake.get("cage_joints"),
                _cage_weights=fg_bake.get("cage_weights"),
                _atlas_stats=fg_stats,
            )
            fg_obj.ensure_glb(assets_dir, world.duration_s)
            world._register_obj(fg_obj)

        return world

    @classmethod
    def from_video(
        cls,
        video_path: str | Path,
        *,
        max_frames: int = 8,
        out_dir: str | Path | None = None,
        auto_segment_motion: bool = True,
        estimate_depth: bool = False,
        track_camera: bool = False,
        fov: float | None = None,
        k_handles: int = 6,
        atlas_size: tuple[int, int] = (512, 512),
    ) -> World:
        """Extract a Sovereign 4D World directly from a video file via `ffmpeg` frame sampling.

        `max_frames` frames are read, from the video's first to its last, each at the time the
        video shows it; the world has the video's frames and no more, so drawn again unchanged
        it plays the video back.

        `fov` is the lens's vertical field of view in degrees, where it is known. With it the
        engine's tracker tells a camera that moves past a flat scene from one that only turns;
        without it the two look alike and such a shot is solved as a turn.

        When `track_camera=True`, estimates camera pan/tilt/roll/translation across sampled frames
        and warps frames into a common reference frame before foreground motion segmentation so
        moving-camera videos do not shatter into full-frame motion noise.
        When `auto_segment_motion=True`, what moves apart from the background is found as motion
        layers by `kerf world segment` (`segment_video`), which holds under a moving camera, and
        where `kerf` cannot be run or the frames number fewer than 3 or more than 24, by how far
        each pixel is from the median of the frames. Under a camera that was solved as
        travelling, a still thing that slides past what is behind it is no mover: only what no
        depth accounts for is cut out. What moves along the camera's own line of travel cannot
        be told from a still thing nearer or farther, and is left in the background.
        When `estimate_depth=True`, the depth of each frame is measured from the others where the
        camera was solved as travelling and nothing moves on its own (a plane sweep; it needs
        detail to match, and the sheet it makes stretches across the edge of a near thing).
        Where the camera travels and something does move, no depth is estimated, and a warning
        says so. Under a camera that stays or only turns the frames hold no depth, and a guess
        from each picture alone is used (`kerf.vision`), which is not the scene's own.
        """
        if fov is not None:
            fov = float(fov)
            # What the engine's tracker takes for a lens.
            if not (math.isfinite(fov) and 1.0 <= fov <= 170.0):
                raise ValueError(f"`fov` is a vertical field of view from 1 to 170 degrees, not {fov}")
        _require_numpy()
        vp = Path(video_path).resolve()
        if not vp.is_file():
            raise FileNotFoundError(f"video not found: {vp}")
        probe = subprocess.run(
            [
                "ffprobe", "-v", "error", "-select_streams", "v:0",
                "-count_frames",
                "-show_entries", "stream=width,height,r_frame_rate,duration,nb_read_frames:format=duration",
                "-of", "json", str(vp),
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        probe_data = json.loads(probe.stdout)
        streams = probe_data.get("streams") or []
        if not streams:
            raise ValueError(f"no video stream found in `{vp}`")
        info = streams[0]
        raw_rate = str(info.get("r_frame_rate", "30/1"))
        num_s, _, den_s = raw_rate.partition("/")
        try:
            num_f = float(num_s)
            den_f = float(den_s or 1.0)
            fps = (num_f / den_f) if (den_f > 0.0 and num_f > 0.0) else 30.0
        except ValueError:
            fps = 30.0
        if not math.isfinite(fps) or fps <= 0.0:
            fps = 30.0

        def _parse_pos_float(val: Any) -> float | None:
            try:
                fv = float(val)
                return fv if (math.isfinite(fv) and fv > 0.0) else None
            except (TypeError, ValueError):
                return None

        dur = (
            _parse_pos_float(info.get("duration"))
            or _parse_pos_float((probe_data.get("format") or {}).get("duration"))
            or 2.0
        )
        # The frames read are frames of the video, named by their number: each is the world's
        # at the very time the video shows it, and the world is as long as the video is.
        try:
            in_video = int(info.get("nb_read_frames"))
        except (TypeError, ValueError):
            in_video = 0
        if in_video < 1:
            in_video = max(1, round(dur * fps))
        indices = _frames_to_read(in_video, max(1, int(max_frames)))

        with tempfile.TemporaryDirectory(prefix="kerf_vid_frames_") as td:
            pattern = str(Path(td) / "f_%04d.png")
            # In groups: the filter's parser takes no more than a hundred terms in a row.
            picked = "+".join(
                "(" + "+".join(f"eq(n\\,{index})" for index in indices[at : at + 40]) + ")"
                for at in range(0, len(indices), 40)
            )
            read = subprocess.run(
                [
                    "ffmpeg", "-hide_banner", "-nostats", "-loglevel", "info", "-y", "-i", str(vp),
                    # Each frame's own time is said as it passes (`showinfo`); then they are
                    # retimed a second apart and written one a second, so that none is written
                    # twice to fill a gap, or dropped, whatever the video's own timing.
                    "-vf", f"select={picked},showinfo,setpts=N/TB",
                    "-r", "1", "-frames:v", str(len(indices)),
                    pattern,
                ],
                capture_output=True,
                text=True,
                errors="replace",
            )
            if read.returncode != 0:
                raise subprocess.CalledProcessError(read.returncode, read.args, read.stdout, read.stderr)
            frame_paths = sorted(Path(td).glob("f_*.png"))
            frames = [_load_rgb(p) for p in frame_paths]
        shown = [float(t) for t in re.findall(r"Parsed_showinfo[^\n]*?pts_time:\s*(-?[0-9.]+)", read.stderr)]
        # Fewer frames than were asked for: the video holds fewer than were counted, and
        # the ones read are the first of those asked for.
        whole = len(frames) == len(indices)
        indices = indices[: len(frames)]
        if len(shown) == len(frames):
            # A video cut without re-encoding can open on frames from before its start, whose
            # times run up to and past those of the frames that follow. A player shows none of
            # them: a frame stays only if every frame after it is later than it is.
            kept, soonest = [], math.inf
            for at in range(len(frames) - 1, -1, -1):
                if shown[at] < soonest:
                    kept.append(at)
                    soonest = shown[at]
            kept.reverse()
            if len(kept) < len(frames):
                whole = False
                frames = [frames[at] for at in kept]
                indices = [indices[at] for at in kept]
                shown = [shown[at] for at in kept]
        if len(shown) == len(frames) and frames:
            sample_times = [t - shown[0] for t in shown]
        else:
            sample_times = [index / fps for index in indices]
        # Whether each frame is shown when its number says, as the engine counts a video's
        # frames: not so in a video whose frames are not evenly timed, whose layers are then
        # not looked for by number.
        on_the_beat = whole and all(abs(t - index / fps) < 0.5 / fps for t, index in zip(sample_times, indices))
        if frames:
            # The world ends on the video's last frame: at that frame's own time where it was
            # read, and a frame short of the video's length where it was not.
            to_the_end = whole and indices[-1] == in_video - 1
            dur = sample_times[-1] if to_the_end else max(sample_times[-1], dur - 1.0 / fps)
        if not frames:
            raise ValueError(f"ffmpeg extracted zero video frames from `{vp}`")

        # Optional moving-camera tracking: prefer Rust's zero-model GRIC SO(3)/SE(3) multi-shot
        # tracker (`kerf world track`), falling back cleanly to FFT phase correlation if `kerf` is
        # unavailable or fails. All frame warps use border-replicated clamping (zero circular roll).
        camera_keys: list[CameraKey] | None = None
        aligned_frames = frames
        in_fov_masks: list[np.ndarray] | None = None
        if track_camera and len(frames) >= 2:
            h0, w0, _ = frames[0].shape
            aspect_v = w0 / max(1, h0)
            n_f = len(frames)

            rust_keys: list[CameraKey] | None = None
            engine_said = ""
            kerf_bin: str | None = None
            try:
                kerf_bin = _find_kerf_bin()
            except FileNotFoundError:
                kerf_bin = None
            except EngineUnavailable as silent:
                kerf_bin = None
                engine_said = str(silent)
            if kerf_bin is not None:
                try:
                    proc = subprocess.run(
                        [
                            kerf_bin,
                            "world",
                            "track",
                            str(vp),
                            "--max-frames",
                            str(max(3, min(240, n_f))),
                            *(["--fov", _fmt_num(float(fov))] if fov is not None else []),
                        ],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    if proc.returncode == 0 and proc.stdout.strip():
                        track_report = json.loads(proc.stdout)
                        rust_keys = _sample_track_report_at_times(
                            track_report, sample_times, aspect=aspect_v
                        )
                    else:
                        engine_said = proc.stderr.strip() or f"exit code {proc.returncode}"
                except (OSError, ValueError, KeyError, IndexError, TypeError, subprocess.SubprocessError) as failed:
                    rust_keys = None
                    engine_said = str(failed)
            else:
                engine_said = engine_said or "no `kerf` binary was found"

            if rust_keys is not None and len(rust_keys) == n_f:
                camera_keys = rust_keys
                ref_cam = camera_keys[0]
                aligned_frames = [frames[0]]
                in_fov_masks = [np.ones((h0, w0), dtype=bool)]
                for fi in range(1, n_f):
                    warped, valid_fov = _warp_frame_to_ref(
                        frames[fi], camera_keys[fi], ref_cam, aspect_v, ref_depth=KERF_REST_DIST
                    )
                    aligned_frames.append(warped)
                    in_fov_masks.append(valid_fov)
            else:
                # Said, not done quietly: what follows only measures how far the picture slid,
                # which is no camera solve, and a script should know which of the two it got.
                warnings.warn(
                    "the engine's camera tracker gave no camera for this video "
                    f"({engine_said or 'its keys did not cover the sampled frames'}); the camera "
                    "is a pan and tilt estimated from how far the picture slid, with no move",
                    stacklevel=2,
                )
                fov_deg = KERF_RESTING_FOV_DEG if fov is None else float(fov)
                f_px = (0.5 * h0) / math.tan(math.radians(fov_deg * 0.5))
                cum_dx, cum_dy = [0.0], [0.0]
                grays = [
                    (0.299 * f[:, :, 0].astype(np.float32)
                     + 0.587 * f[:, :, 1].astype(np.float32)
                     + 0.114 * f[:, :, 2].astype(np.float32))
                    for f in frames
                ]
                win = np.outer(np.hanning(h0), np.hanning(w0)).astype(np.float32)
                for fi in range(1, len(grays)):
                    g0 = (grays[fi - 1] - grays[fi - 1].mean()) * win
                    g1 = (grays[fi] - grays[fi].mean()) * win
                    f0 = np.fft.rfft2(g0)
                    f1 = np.fft.rfft2(g1)
                    cps = f0 * np.conj(f1)
                    cps /= np.maximum(np.abs(cps), 1e-8)
                    corr = np.fft.irfft2(cps, s=(h0, w0))
                    py, px = np.unravel_index(int(np.argmax(corr)), corr.shape)
                    dy = float(py if py <= h0 // 2 else py - h0)
                    dx = float(px if px <= w0 // 2 else px - w0)
                    cum_dx.append(cum_dx[-1] + dx)
                    cum_dy.append(cum_dy[-1] + dy)
                camera_keys = []
                aligned_frames = []
                in_fov_masks = []
                for fi in range(n_f):
                    t_s = sample_times[fi]
                    pan_deg = math.degrees(math.atan2(-cum_dx[fi], f_px))
                    tilt_deg = math.degrees(math.atan2(cum_dy[fi], f_px))
                    camera_keys.append(CameraKey(t=t_s, pan=pan_deg, tilt=tilt_deg, fov=fov_deg))
                    if fi == 0 or (abs(cum_dx[fi]) < 0.5 and abs(cum_dy[fi]) < 0.5):
                        aligned_frames.append(frames[fi])
                        in_fov_masks.append(np.ones((h0, w0), dtype=bool))
                    else:
                        shifted, valid_fov = _shift_frame_border_replicate(
                            frames[fi], -cum_dx[fi], -cum_dy[fi]
                        )
                        aligned_frames.append(shifted)
                        in_fov_masks.append(valid_fov)

        # A camera that travels shows near things sliding past far ones, which is no motion of
        # theirs: what the frames say of depth is read first, and with it which pixels no depth
        # accounts for.
        swept = None
        if (
            (auto_segment_motion or estimate_depth)
            and camera_keys is not None
            and len(frames) >= 3
            and _camera_travel(camera_keys, frames[0].shape[1] / max(1, frames[0].shape[0])) > _TRAVEL_FOR_DEPTH
        ):
            swept = _swept_depths(frames, camera_keys, frames[0].shape[1] / max(1, frames[0].shape[0]))

        masks = None
        layer_masks = (
            _moving_masks_from_layers(vp, frames, fps, indices, in_video)
            if (auto_segment_motion and on_the_beat)
            else None
        )
        if layer_masks is not None and swept is not None:
            layer_masks = [mask & moved for mask, (_, _, moved) in zip(layer_masks, swept)]
            if not _moves_on_its_own([m.mean() for m in layer_masks]):
                layer_masks = [np.zeros_like(mask) for mask in layer_masks]
        if layer_masks is not None:
            if any(m.mean() > 0.005 and m.mean() < 0.75 for m in layer_masks):
                masks = layer_masks
        elif auto_segment_motion and len(aligned_frames) >= 2:
            stack = np.stack([f.astype(np.float32) for f in aligned_frames], axis=0)
            if in_fov_masks is not None:
                fov_stack = np.stack(in_fov_masks, axis=0)
                with np.errstate(all="ignore"):
                    masked_stack = np.where(fov_stack[..., None], stack, np.nan)
                    med = np.nanmedian(masked_stack, axis=0)
                fallback_med = np.median(stack, axis=0)
                med = np.where(np.isfinite(med), med, fallback_med)
                fg_aligned = [
                    (np.linalg.norm(f.astype(np.float32) - med, axis=-1) > 28.0) & fov_m
                    for f, fov_m in zip(aligned_frames, in_fov_masks)
                ]
                if camera_keys is not None:
                    h0, w0, _ = frames[0].shape
                    aspect_v = w0 / max(1, h0)
                    ref_cam = camera_keys[0]
                    fg_m = [
                        fg_aligned[0],
                        *[
                            _warp_mask_to_cam(
                                fg_aligned[fi], ref_cam, camera_keys[fi], aspect_v, ref_depth=KERF_REST_DIST
                            )
                            for fi in range(1, len(fg_aligned))
                        ],
                    ]
                else:
                    fg_m = fg_aligned
            else:
                med = np.median(stack, axis=0)
                fg_m = [np.linalg.norm(f.astype(np.float32) - med, axis=-1) > 28.0 for f in aligned_frames]
            if swept is not None:
                fg_m = [mask & moved for mask, (_, _, moved) in zip(fg_m, swept)]
                if not _moves_on_its_own([m.mean() for m in fg_m]):
                    fg_m = [np.zeros_like(mask) for mask in fg_m]
            if any(m.mean() > 0.005 and m.mean() < 0.75 for m in fg_m):
                masks = fg_m

        depths = None
        # Where no layers were looked for, the sweep still says whether something moves.
        still = masks is None and (
            swept is None or not _moves_on_its_own([moved.mean() for _, _, moved in swept])
        )
        if estimate_depth and swept is not None and still:
            # Measured, where the camera's travel lets it be: each frame's depth as the other
            # frames bear it out, and a smooth fill where the picture has nothing to match.
            depths = [
                _inpaint_depth_harmonic(depth, known) if (known.any() and not known.all()) else depth
                for depth, known, _ in swept
            ]
        elif estimate_depth and swept is not None:
            # Something moves on its own under a camera that travels. The frames agree on no
            # depth for it, and a depth guessed from one picture cannot stand beside a camera
            # that was solved: the world is left flat, each layer in front of the background.
            warnings.warn(
                "depth is not estimated for this video: its camera travels and something in it "
                "moves on its own, which the frames give no depth for; the world is flat layers",
                stacklevel=2,
            )
        elif estimate_depth:
            from . import vision as _vision
            depths = []
            for fi, fr in enumerate(frames):
                m_fi = masks[fi] if (masks is not None and fi < len(masks)) else None
                d_norm = _vision.estimate_depth_proxy(fr, mask=m_fi)
                # Map normalized [0..1] depth proxy to Kerf world Z range [1.1, 3.2] frame heights.
                depths.append(1.1 + 2.1 * (1.0 - np.clip(d_norm, 0.0, 1.0)).astype(np.float32))

        return cls.from_frames(
            frames,
            depths=depths,
            camera_keys=camera_keys,
            masks=masks,
            fps=fps,
            duration_s=dur,
            out_dir=out_dir,
            k_handles=k_handles,
            atlas_size=atlas_size,
        )

    def matrix_sheet(self) -> dict[str, Any]:
        """Return the compact `< 4 KB` Sovereign 4D World Matrix Sheet for chat agents."""
        cam0 = self.camera.at(0.0)
        objs_summary: list[dict[str, Any]] = []
        for o in self.objects:
            p0 = o.effective_pose_at(0.0)
            rx, ry, rz = p0.to_kerf_euler_deg()
            d0 = o.delta_track[0][1]
            entry: dict[str, Any] = {
                "id": o.id,
                "kind": o.kind,
                "visible": o.visible,
                "origin": [round(p0.t[0], 3), round(p0.t[1], 3), round(p0.t[2], 3)],
                "rot_deg": [round(rx, 2), round(ry, 2), round(rz, 2)],
                "height": round(o.tall_world, 3),
                "material": o.material_mode,
                "physics": o.physics,
            }
            if o.has_se3_edit():
                d_rep = next((d for _, d in o.delta_track if not d.is_identity()), d0)
                entry["se3_delta"] = [round(d_rep.t[0], 3), round(d_rep.t[1], 3), round(d_rep.t[2], 3)]
            if o.parent_id:
                entry["parent"] = o.parent_id
            if o.handles:
                entry["handles"] = [
                    {
                        "i": h.index,
                        "name": h.name,
                        "at": [round(v, 3) for v in h.anchor_world],
                        **(
                            {"edited": True}
                            if h.index in o._handle_deltas
                            and any(not d.is_identity() for _, d in o._handle_deltas[h.index])
                            else {}
                        ),
                    }
                    for h in o.handles
                ]
            objs_summary.append(entry)

        lights_summary = [_light_on_sheet(l) for l in self.lights]
        sheet: dict[str, Any] = {
            "schema": _contract.WORLD_SHEET_SCHEMA,
            "size": [self.size[0], self.size[1]],
            "fps": round(self.fps, 3),
            "duration_s": round(self.duration_s, 3),
            "camera": {
                "keys": len(self.camera.keys),
                "delta_applied": self.camera.delta_applied,
                "t0": {
                    "x": round(cam0.x, 3),
                    "y": round(cam0.y, 3),
                    "z": round(cam0.z, 3),
                    "pan": round(cam0.pan, 2),
                    "tilt": round(cam0.tilt, 2),
                    "roll": round(cam0.roll, 2),
                    "fov": round(cam0.fov, 2),
                },
            },
            "objects": objs_summary,
            "lights": lights_summary,
        }
        if self.sh_probe:
            sheet["sh_probe"] = {
                "ambient_rgb": [round(float(v), 3) for v in self.sh_probe.get("ambient_rgb", [0.4, 0.4, 0.4])],
                "key_shine_dir": [round(float(v), 3) for v in self.sh_probe.get("key_shine_dir", [0.0, 0.7, 0.7])],
                "key_intensity": round(float(self.sh_probe.get("key_intensity", 1.0)), 3),
            }
        return sheet

    # -- compiling to `.kerf` ------------------------------------------------------------------

    def _dur_frames(self) -> int:
        """Length of every world clip in frames: one more than the last frame, so that
        `t == duration_s` still renders. `duration_s = (frames - 1) / fps` reads it back."""
        return _frame_of(self.duration_s, self.fps) + 1

    def _composed_parent(self, obj: WorldObject) -> WorldObject | None:
        """The parent whose frame `obj`'s clip is written in. The engine composes no hidden
        (disabled) parent, so a child of one is written in world space; so is anything whose
        parents run in a ring."""
        parent = self._objects.get(obj.parent_id) if obj.parent_id else None
        if parent is None or not parent.visible:
            return None
        seen = {obj.id}
        cur: WorldObject | None = parent
        while cur is not None:
            if cur.id in seen:
                return None
            seen.add(cur.id)
            cur = self._objects.get(cur.parent_id) if cur.parent_id else None
        return parent

    def _snapped_base(self, obj: WorldObject) -> list[tuple[float, SE3]]:
        """`obj`'s base keys on the world timeline as `(frame, pose)`: source times mapped through
        the retime and put on the frame the engine would put them on, poses in the rounded form
        a `.glb` holds (so the same numbers come out before a save and after a load)."""
        scale = obj.time_scale or 1.0
        out: dict[int, SE3] = {}
        for t_src, pose in obj.base_track:
            out[_frame_of((t_src - obj.time_offset) / scale, self.fps)] = _canon_pose(pose)
        return [(float(f), out[f]) for f in sorted(out)]

    def _snapped_delta(self, obj: WorldObject) -> list[tuple[float, SE3]]:
        out: dict[int, SE3] = {}
        for t, pose in obj.delta_track:
            out[_frame_of(t, self.fps)] = pose
        return [(float(f), out[f]) for f in sorted(out)]

    def _emit(self, obj: WorldObject, cache: dict[str, dict[str, Any]] | None = None) -> dict[str, Any]:
        """What `obj`'s clip says of its pose, and where that puts it.

        `frames` are the frames the clip keys: those of the base keys, the edit keys and the
        composed parent's keys. `local` holds, per frame, the six numbers exactly as the document
        carries them (`x y z rotate_x rotate_y rotation` at its five decimals, in the composed
        parent's frame when there is one) and `world` the world pose those written numbers give.
        A child is placed against where its parent's written numbers put the parent, which is
        what the engine composes; that is also what makes save -> load -> save print one text.
        """
        if cache is not None and obj.id in cache:
            return cache[obj.id]
        end = _frame_of(self.duration_s, self.fps)
        base = self._snapped_base(obj)
        delta = self._snapped_delta(obj)
        keyed = [int(f) for f, _ in base] + [int(f) for f, _ in delta]
        frames = {f for f in keyed if 0 <= f <= end}
        # A key off the timeline still shapes the motion up to the timeline's edge.
        if any(f < 0 for f in keyed):
            frames.add(0)
        if any(f > end for f in keyed):
            frames.add(end)
        parent = self._composed_parent(obj)
        parent_world = self._emit(parent, cache)["world"] if parent is not None else None
        if parent_world is not None and len(parent_world) > 1:
            frames |= {int(f) for f, _ in parent_world}
        ordered = sorted(frames) or [0]
        local: list[tuple[float, float, float, float, float, float]] = []
        world: list[tuple[float, SE3]] = []
        prev: tuple[float, float, float] | None = None
        for frame in ordered:
            raw = _compose_direct(
                WorldObject._eval_track(delta, float(frame)), WorldObject._eval_track(base, float(frame))
            )
            parent_w = WorldObject._eval_track(parent_world, float(frame)) if parent_world is not None else None
            # Kerf composes `parent_world * child_local`.
            loc = (parent_w.inverse() @ raw) if parent_w is not None else raw
            e = _canon_euler(loc)
            if prev is not None:
                e = (_continue_deg(prev[0], e[0]), _continue_deg(prev[1], e[1]), _continue_deg(prev[2], e[2]))
            nums = (
                _text_num(loc.t[0] / self.aspect),
                _text_num(loc.t[1]),
                _text_num(loc.t[2]),
                _text_num(e[0]),
                _text_num(e[1]),
                _text_num(e[2]),
            )
            prev = (nums[3], nums[4], nums[5])
            local.append(nums)
            written = SE3.from_kerf_euler_deg(nums[3], nums[4], nums[5], (nums[0] * self.aspect, nums[1], nums[2]))
            world.append((float(frame), (parent_w @ written) if parent_w is not None else written))
        if len(ordered) == 1:
            # One key is a still pose: the clip writes plain numbers, on no frame in particular.
            ordered = [0]
            world = [(0.0, world[0][1])]
        rec = {"frames": ordered, "local": local, "world": world}
        if cache is not None:
            cache[obj.id] = rec
        return rec

    def _pose_props(self, obj: WorldObject, cache: dict[str, dict[str, Any]] | None = None) -> dict[str, Any]:
        """The six pose parameters of `obj`'s clip: numbers for a still object, `{frame: number}`
        maps for a moving one."""
        rec = self._emit(obj, cache)
        if len(rec["frames"]) == 1:
            return dict(zip(_POSE_KEYS, rec["local"][0]))
        return {
            key: {frame: nums[i] for frame, nums in zip(rec["frames"], rec["local"])}
            for i, key in enumerate(_POSE_KEYS)
        }

    def _scratch_dir(self) -> Path:
        """Where a throwaway `World` may point: one is never written, and making it must not
        create this world's directory (a dry run leaves the disk alone)."""
        return self.out_dir if self.out_dir.is_dir() else Path(tempfile.gettempdir())

    def _auto_lights(self) -> list[WorldLight]:
        """The lights `to_project` adds on its own when a relightable object has no light at all."""
        tmp = World(size=self.size, fps=self.fps, duration_s=self.duration_s, out_dir=self._scratch_dir())
        tmp.sh_probe = self.sh_probe
        tmp.apply_sh_lighting()
        return tmp.lights

    def _lights_to_emit(self) -> tuple[list[WorldLight], list[str]]:
        """`(lights to write, ids of those added automatically)`."""
        lights = list(self.lights)
        if lights:
            return lights, []
        any_pbr = any(
            o.visible and o.kind != "title_3d" and o.material_mode == "relightable_pbr" for o in self.objects
        )
        if not any_pbr:
            return [], []
        auto = self._auto_lights()
        return auto, [lt.id for lt in auto]

    def _compile(
        self,
        name: str,
        sequence: str,
        track_prefix: str,
        *,
        write_assets: bool,
        live: dict[str, Any] | None = None,
    ) -> tuple[Project, dict[str, Any]]:
        """Build the `Project` of this world and report `{"new_assets", "clips"}`.

        `write_assets=False` writes no file: every `.glb` is only named. `live` describes the
        document the result will be applied to (`{"clips": {id: {"track": ...}}, "tracks": ids,
        "retired": ids}`): a clip already in it stays on its track, a new clip takes a track
        nothing else uses, and a light the SDK names itself takes an id the document can take.
        """
        for oid in self._objects:
            if _is_anchor_id(oid):
                raise ValueError(f"`{oid}` is reserved for the world anchor clip; give the object another id")
        assets_dir = self.out_dir / "assets"
        if write_assets:
            assets_dir.mkdir(parents=True, exist_ok=True)
        proj = Project(name, dir=self.out_dir, rate=self.fps, size=self.size)
        seq = proj.sequence(sequence, rate=self.fps, size=self.size)
        n_frames = self._dur_frames()
        live_clips: dict[str, Any] = (live or {}).get("clips", {})
        taken: set[str] = set((live or {}).get("tracks", ()))
        new_assets: list[str] = []
        owned: dict[str, str] = {}

        def track_for(cid: str, default: str) -> str:
            if cid in live_clips and live_clips[cid].get("track"):
                return str(live_clips[cid]["track"])
            cand, k = default, 1
            while cand in taken:
                k += 1
                cand = f"{default}_{k}"
            taken.add(cand)
            return cand

        # 1. Camera clip (`gen=camera@1`): geodesic SE(3) keys on whole frames + optional Toric framing.
        by_frame: dict[int, CameraKey] = {}
        for ck in self.camera.keys:
            by_frame[max(0, _frame_of(ck.t, self.fps))] = ck
        cam_frames = sorted(by_frame)
        cam_keys = [by_frame[f] for f in cam_frames]
        toric_props: dict[str, Any] = {}
        if self.camera.toric_target:
            toric_props["look_at"] = self.camera.toric_target
        if self.camera.toric_framing:
            toric_props["framing"] = self.camera.toric_framing
        if self.camera.toric_headroom is not None:
            toric_props["headroom"] = self.camera.toric_headroom
        if self.camera.toric_screen_x is not None:
            toric_props["frame_x"] = self.camera.toric_screen_x
        if self.camera.toric_avoid:
            toric_props["avoid"] = self.camera.toric_avoid
        cam_track = track_for("cam", "CAM")
        if len(cam_keys) == 1 and cam_frames[0] == 0:
            ck = cam_keys[0]
            seq.camera(
                "cam",
                at="0f",
                dur=n_frames,
                track=cam_track,
                x=ck.x,
                y=ck.y,
                z=ck.z,
                pan=ck.pan,
                tilt=ck.tilt,
                roll=ck.roll,
                fov=ck.fov,
                geodesic=self.camera.geodesic,
                **toric_props,
            )
        else:
            pans = [cam_keys[0].pan]
            tilts = [cam_keys[0].tilt]
            rolls = [cam_keys[0].roll]
            for ck in cam_keys[1:]:
                pans.append(_continue_deg(pans[-1], ck.pan))
                tilts.append(_continue_deg(tilts[-1], ck.tilt))
                rolls.append(_continue_deg(rolls[-1], ck.roll))
            cam_cubic = True if (self.camera.geodesic and len(cam_keys) >= 3) else None
            seq.camera(
                "cam",
                at="0f",
                dur=n_frames,
                track=cam_track,
                x={f: k.x for f, k in zip(cam_frames, cam_keys)},
                y={f: k.y for f, k in zip(cam_frames, cam_keys)},
                z={f: k.z for f, k in zip(cam_frames, cam_keys)},
                pan={f: p for f, p in zip(cam_frames, pans)},
                tilt={f: ti for f, ti in zip(cam_frames, tilts)},
                roll={f: r for f, r in zip(cam_frames, rolls)},
                fov={f: k.fov for f, k in zip(cam_frames, cam_keys)},
                geodesic=self.camera.geodesic,
                cubic=cam_cubic,
                **toric_props,
            )
        owned["cam"] = "camera"

        # 2. Lights. If a visible object is `relightable_pbr` and the world has no light, matched
        # SH probe lights are added so a relightable surface is never dark.
        emit_lights, auto_ids = self._lights_to_emit()
        if auto_ids:
            # These ids are the SDK's choice, so finding one the document can take is its job
            # too: an id a document has deleted (an undone proposal's clip, say) is never free
            # again, and one that a clip of another kind or an object of this world holds is
            # not a light's. A light clip already there under the id is the one to write again.
            barred = (
                set((live or {}).get("retired", ()))
                | {cid for cid, clip in live_clips.items() if clip.get("gen") != "light"}
                | set(self._objects)
            )
            fresh: list[WorldLight] = []
            for lt in emit_lights:
                cand, k = lt.id, 1
                while cand in barred:
                    k += 1
                    cand = f"{lt.id}_{k}"
                barred.add(cand)
                fresh.append(lt if cand == lt.id else replace(lt, id=cand))
            emit_lights, auto_ids = fresh, [lt.id for lt in fresh]
        for idx, lt in enumerate(emit_lights):
            light_props: dict[str, Any] = {"kind": lt.kind, "color": lt.color, "intensity": lt.intensity}
            # The engine does not use where an ambient or SH light is, or its shadow. The clip
            # still says them when they are set, so a light is whole in the document.
            placed = lt.kind not in ("ambient", "sh")
            if placed or any(v != 0.0 for v in lt.pos):
                light_props.update(x=lt.pos[0] / self.aspect, y=lt.pos[1], z=lt.pos[2])
            if lt.shadow != 0.0:
                light_props["shadow"] = lt.shadow
            if lt.size is not None:
                light_props["size"] = lt.size
            if lt.image is not None:
                light_props["image"] = lt.image
            if lt.sh_coeffs is not None and len(lt.sh_coeffs) == 27:
                light_props["sh_coeffs"] = ",".join(_fmt_compact_float(v, 6) for v in lt.sh_coeffs)
            seq._place(lt.id, "gen=light@1", "0f", n_frames, track_for(lt.id, f"L{idx + 1}"), props=light_props)
            owned[lt.id] = "light"

        # 3. Objects (`video_shell`, `video_layer`, `python_3d`, `title_3d`). A hidden object keeps
        # its clip, switched off with `enabled=false`.
        cache: dict[str, list[tuple[float, SE3]]] = {}
        for idx, obj in enumerate(self.objects):
            track_name = track_for(obj.id, f"{track_prefix}{idx + 1}")
            parent_obj = self._composed_parent(obj)
            pose = self._pose_props(obj, cache)
            moving = isinstance(pose["x"], dict)
            owned[obj.id] = "object"

            if obj.kind == "title_3d":
                title_clip = seq.title(
                    obj.title_text or obj.id,
                    id=obj.id,
                    at="0f",
                    dur=n_frames,
                    track=track_name,
                    three_d=True,
                    x=pose["x"],
                    y=pose["y"],
                    z=pose["z"],
                    rotate_x=pose["rotate_x"],
                    rotate_y=pose["rotate_y"],
                    rotation=pose["rotation"],
                    size=obj.title_size,
                    color=obj.title_color,
                    opacity=obj.opacity,
                    enabled=obj.visible,
                )
                if parent_obj is not None:
                    title_clip.parent_to(parent_obj.id)
                continue

            glb_name = obj.glb_name(self.duration_s)
            existed = (assets_dir / glb_name).is_file()
            if write_assets:
                obj.ensure_glb(assets_dir, self.duration_s)
            file_rel = f"assets/{glb_name}"
            if not existed:
                new_assets.append(file_rel)

            props: dict[str, Any] = {
                "file": file_rel,
                "height": obj.tall_world,
                "x": pose["x"],
                "y": pose["y"],
                "z": pose["z"],
                "rotate_x": pose["rotate_x"],
                "rotate_y": pose["rotate_y"],
                "rotation": pose["rotation"],
                "scale": obj.scale,
                "opacity": obj.opacity,
                "three_d": True,
                "unlit": "true" if obj.material_mode == "unlit_footage" else "false",
            }
            if moving:
                props["geodesic"] = True
                if len(pose["x"]) >= 3:
                    props["cubic"] = True
            if obj.material_mode == "relightable_pbr":
                if obj.roughness is not None:
                    props["roughness"] = obj.roughness
                if obj.metallic is not None:
                    props["metallic"] = obj.metallic
                if obj.emissive > 0.0:
                    props["emissive"] = obj.emissive
            static_handles_str = obj.format_static_handles()
            if static_handles_str:
                props["handles"] = static_handles_str
            elif obj._keyed_handles is not None:
                props["handles"] = obj._keyed_handles
            if obj.has_animated_handle_edits():
                props["animation"] = "cage"
                props["past_end"] = "hold"
            if obj.physics != "none":
                props["physics"] = obj.physics
                props["mass"] = obj.mass
                props["restitution"] = obj.restitution
                props["friction"] = obj.friction
            props["enabled"] = obj.visible
            seq._place(
                obj.id,
                "gen=mesh@1",
                "0f",
                n_frames,
                track_name,
                parent=parent_obj.id if parent_obj is not None else None,
                props=props,
            )

        # 4. The world anchor: what neither the clips above nor the object `.glb`s can say.
        # A clip that is already in the document keeps its place there, so the document's order
        # can differ from the world's: the anchor then holds the world's.
        order: dict[str, list[str]] = {}
        for key, ids in (
            ("light_order", [lt.id for lt in emit_lights]),
            ("object_order", [obj.id for obj in self.objects]),
        ):
            in_doc = [cid for cid in live_clips if cid in ids] + [cid for cid in ids if cid not in live_clips]
            if in_doc != ids:
                order[key] = ids
        meta = self._anchor_meta(proj.to_kerf(), sequence, emit_lights if auto_ids else [], order)
        anchor_id = next((cid for cid in live_clips if _is_anchor_id(cid)), None)
        if meta or anchor_id is not None or (self.out_dir / "world.json").is_file():
            # An id deleted from a document can never be used in it again, so an anchor clip
            # that is already there stays even when it has nothing left to say, and where the
            # anchor's id was deleted (a proposal that brought the anchor was undone) the anchor
            # takes the next one. Beside a legacy `world.json` the anchor is always written: it
            # is what tells a load that the document, not the manifest, now holds the world.
            retired = set((live or {}).get("retired", ()))
            k = 1
            while anchor_id is None:
                cand = WORLD_META_ID if k == 1 else f"{WORLD_META_ID}_{k}"
                anchor_id = None if cand in retired else cand
                k += 1
            anchor = Scene3D(name="world", asset_extras={"kerf": {"schema": _WORLD_ANCHOR_SCHEMA, **meta}})
            data = anchor.to_glb_bytes()
            anchor_rel = f"assets/world_{hashlib.sha256(data).hexdigest()[:12]}.glb"
            anchor_path = self.out_dir / anchor_rel
            if not anchor_path.is_file():
                new_assets.append(anchor_rel)
                if write_assets:
                    _atomic_write_bytes(anchor_path, data)
            seq._place(
                anchor_id,
                "gen=mesh@1",
                "0f",
                n_frames,
                track_for(anchor_id, "META"),
                props={"file": anchor_rel, "enabled": False},
            )
            owned[anchor_id] = "meta"

        return proj, {"new_assets": new_assets, "clips": owned}

    def to_project(
        self,
        name: str = "Sovereign4DWorld",
        *,
        sequence: str = "main",
        track_prefix: str = "V",
    ) -> Project:
        """Compile the entire Sovereign 4D World into a canonical `.kerf` `Project`.

        The clips say everything that renders. Each mesh clip names an immutable
        `assets/<id>_<hash12>.glb`, written into `<out_dir>/assets` if it is not there yet, and
        one disabled `world_meta` clip names the world anchor `.glb` when the world has something
        only it can hold (camera base keys, the SH probe, retimes, ...).
        """
        return self._compile(name, sequence, track_prefix, write_assets=True)[0]

    # -- the world anchor ----------------------------------------------------------------------

    def _trial_resolver(self) -> Any:
        """Stands in for reading this world's object `.glb`s: what each would load as."""

        def resolve(cid: str, _raw_file: str) -> WorldObject | None:
            src = self._objects.get(cid)
            if src is None:
                return None
            if not src._owns_mesh():
                # Its file is read as any `.glb` is: a Kerf object's without its arrays (no
                # `numpy` when it was loaded), or an opaque mesh.
                if src.glb_path is None or not src.glb_path.is_file():
                    return None
                try:
                    return _object_from_glb(cid, read_glb(src.glb_path), src.glb_path)
                except (OSError, ValueError):
                    return None
            return self._as_loaded(src)

        return resolve

    @staticmethod
    def _as_loaded(src: WorldObject) -> WorldObject:
        """`src` as its own `.glb` would load: canonical content only, in its rounded form."""
        return WorldObject(
            id=src.id,
            kind=src.kind,
            mid_world=src.mid_world,
            tall_world=float(src.tall_world if src._glb_tall_world is None else src._glb_tall_world),
            bbox_min=src.bbox_min,
            bbox_max=src.bbox_max,
            handles=[CageHandleInfo.from_dict(h) for h in src._canonical_handles()],
            base_track=_track_from_canon(_canon_track(src.base_track)),
            _handle_deltas={k: list(tr) for k, tr in src._canonical_handle_tracks().items()},
            _mesh_positions_world=src._mesh_positions_world,
            _mesh_uvs=src._mesh_uvs,
            _mesh_triangles=src._mesh_triangles,
            _cage_joints=src._cage_joints,
            _cage_weights=src._cage_weights,
            _atlas_stats=dict(src._atlas_stats),
        )

    def _anchor_meta(
        self,
        doc_text: str,
        sequence: str,
        auto_lights: Sequence[WorldLight],
        order: dict[str, list[str]] | None = None,
    ) -> dict[str, Any]:
        """What the world anchor must hold: exactly what loading `doc_text` and the object
        `.glb`s without it would get wrong. An empty dict means no anchor is needed.

        Two kinds of entry. What a load needs before it reads the clips (the exact frame rate
        and length, camera base keys, the SH probe, retimes) is decided here directly. The rest
        is found by loading the document with only those and comparing: whatever differs is
        stored, and a load applies it last, on top of that same result.
        """
        pre: dict[str, Any] = {}
        if self.camera.delta_applied:
            pre["camera_base_keys"] = [k.to_dict() for k in self.camera._base_keys]
        if self.sh_probe is not None:
            pre["sh_probe"] = self.sh_probe
        doc_rate = _doc_rate(doc_text, sequence)
        if doc_rate != self.fps:
            pre["fps"] = float(self.fps)
        if (self._dur_frames() - 1) / self.fps != self.duration_s:
            pre["duration_s"] = float(self.duration_s)
        if auto_lights:
            # Lights written for a world that has none are not the world's. Each goes in full
            # beside their ids, so the engine's sheet can tell them from lights the document
            # has changed since, as a load here does.
            pre["auto_lights"] = [lt.id for lt in auto_lights]
            pre["auto_lights_said"] = [
                {
                    "id": lt.id,
                    "kind": lt.kind,
                    "pos": [float(v) for v in lt.pos],
                    "color": lt.color,
                    "intensity": float(lt.intensity),
                    "shadow": float(lt.shadow),
                    "size": None if lt.size is None else float(lt.size),
                    "image": lt.image,
                    "sh_coeffs": None if lt.sh_coeffs is None else [float(v) for v in lt.sh_coeffs],
                }
                for lt in auto_lights
            ]
        pre.update(order or {})
        objects: dict[str, dict[str, Any]] = {
            o.id: {"retime": [float(o.time_scale), float(o.time_offset)]}
            for o in self.objects
            if (o.time_scale, o.time_offset) != (1.0, 0.0)
        }
        if objects:
            pre["objects"] = {oid: dict(rec) for oid, rec in objects.items()}
        # Loading the document on trial is most of what a save costs, and a save that changes
        # nothing asks for the same load again. What it loads as hangs on the text, on `pre`,
        # and on the files of objects whose mesh this world does not hold (a `.glb` this world
        # wrote is named by its content, so the text says it).
        files = []
        for obj in self.objects:
            if not obj._owns_mesh() and obj.glb_path is not None:
                try:
                    stat = obj.glb_path.stat()
                    files.append((obj.id, str(obj.glb_path), stat.st_mtime_ns, stat.st_size))
                except OSError:
                    files.append((obj.id, str(obj.glb_path), None, None))
        key = (doc_text, sequence, str(self.out_dir), json.dumps(pre, sort_keys=True, default=repr), tuple(files))
        if self._trial_memo is not None and self._trial_memo[0] == key:
            trial = self._trial_memo[1]
        else:
            trial = World._from_doc_text(
                doc_text,
                base_dir=self.out_dir,
                out_dir=self._scratch_dir(),
                sequence=sequence,
                resolver=self._trial_resolver(),
                meta=pre,
            )
            self._trial_memo = (key, trial)
        for obj in self.objects:
            got = trial._objects.get(obj.id)
            if got is None:
                continue
            rec = objects.get(obj.id, {})
            # Beside each thing the clips could not say goes what they did say (`doc`): a load
            # takes the anchor's word only while the document still reads that way, so a value
            # an editor changes in `project.kerf` is not put back by a stale anchor.
            doc: dict[str, Any] = {}
            if not all(
                _num_close(getattr(obj, k), getattr(got, k)) for k in ("roughness", "metallic", "emissive")
            ):
                rec["material"] = {"roughness": obj.roughness, "metallic": obj.metallic, "emissive": obj.emissive}
                doc["material"] = {k: getattr(got, k) for k in _ANCHOR_SAID_BY["material"]}
            if not all(_num_close(getattr(obj, k), getattr(got, k)) for k in ("mass", "restitution", "friction")):
                rec["physics"] = {"mass": obj.mass, "restitution": obj.restitution, "friction": obj.friction}
                doc["physics"] = {k: getattr(got, k) for k in _ANCHOR_SAID_BY["physics"]}
            if obj.parent_id != got.parent_id:
                rec["parent_id"] = obj.parent_id
                doc["parent_id"] = got.parent_id
            if obj.id not in trial._glb_loaded:
                # No Kerf-authored `.glb` holds this object's base: once an edit (or a moving
                # parent) parts it from the pose the clip shows, only the anchor has it. The
                # stored, rounded form is what is compared, so a loaded world decides the same.
                stored = _canon_track(obj.base_track)
                if not _tracks_close(_track_from_canon(stored), got.base_track) or not _tracks_close(
                    obj.delta_track, got.delta_track
                ):
                    rec["base_track"] = stored
                for key in ("mid_world", "bbox_min", "bbox_max"):
                    if not all(_num_close(a, b) for a, b in zip(getattr(obj, key), getattr(got, key))):
                        rec[key] = [float(v) for v in getattr(obj, key)]
            fields: dict[str, Any] = {}
            for key in _META_FIELDS:
                a, b = getattr(obj, key), getattr(got, key)
                numeric = isinstance(a, (int, float)) and not isinstance(a, bool) and isinstance(b, (int, float))
                if not (_num_close(a, b) if numeric else a == b):
                    fields[key] = a
                    doc.setdefault("fields", {})[key] = b
            if fields:
                rec["fields"] = fields
            if doc:
                rec["doc"] = doc
            if rec:
                objects[obj.id] = rec
        meta = dict(pre)
        meta.pop("objects", None)
        if objects:
            meta["objects"] = objects
        return meta

    # -- saving --------------------------------------------------------------------------------

    def _doc_is_only_this_world(self, doc_text: str) -> bool:
        """True when `project.kerf` holds nothing but clips this world wrote: rewriting it whole
        then loses nothing. Media, effects, transitions, retired ids, other sequences, clips of
        other ids, and parameters the world does not manage all make the answer False."""
        known = set(self._owned_clips) | {o.id for o in self.objects} | set(self._light_order) | {"cam", WORLD_META_ID}
        sequences = 0
        gen: str | None = None
        for _code, parts in _kerf_lines(doc_text, groups=True):
            head = parts[0]
            if head == "kerf":
                continue
            if head == "project":
                if any(not tok.startswith("name=") for tok in parts[1:]):
                    return False
            elif head == "sequence":
                sequences += 1
                if sequences > 1 or any(
                    tok.split("=", 1)[0] not in ("name", "rate", "size", "audio", "start") for tok in parts[2:]
                ):
                    return False
            elif head == "track":
                if len(parts) < 3 or parts[2] != "video" or any(not tok.startswith("name=") for tok in parts[3:]):
                    return False
            elif head == "clip":
                if len(parts) < 3 or parts[1] not in known:
                    return False
                gen = None
                for tok in parts[2:]:
                    key = tok.split("=", 1)[0]
                    if key == "gen":
                        gen = tok[4:].split("@", 1)[0]
                    elif key not in ("at", "dur", "enabled", "parent"):
                        return False
                if gen not in ("camera", "light", "mesh", "title"):
                    return False
            elif head == "set":
                allowed = _WORLD_PROPS_BY_GEN.get(gen or "", frozenset())
                if any(tok.split("=", 1)[0] not in allowed for tok in parts[1:]):
                    return False
            else:
                return False
        return True

    @staticmethod
    def _doc_summary(doc_text: str) -> Any:
        """A document reduced to what it says, so two spellings of one document compare equal
        (the SDK's and the engine's canonical print differ in order, timecodes and quoting)."""
        parsed = _parse_kerf_doc(doc_text)
        rate = float(parsed["rate"])
        scan = _scan_kerf_ids(doc_text)
        tracks = {cid: info["track"] for seq_clips in scan["clips"].values() for cid, info in seq_clips.items()}

        def norm(value: Any) -> Any:
            if isinstance(value, bool):
                return value
            if isinstance(value, (int, float)):
                return _fmt_num(float(value))
            if isinstance(value, dict):
                return {_frame_of(float(t), rate): norm(v) for t, v in value.items()}
            return str(value)

        clips = []
        for cid in parsed["clip_order"]:
            entry = parsed["clips"][cid]
            props = {k: norm(v) for k, v in entry["props"].items()}
            props.setdefault("enabled", True)
            clips.append(
                (
                    cid,
                    entry.get("gen"),
                    tracks.get(cid),
                    _frame_of(entry.get("at_s", 0.0), rate),
                    _frame_of(entry.get("dur_s", 0.0), rate),
                    sorted(props.items(), key=lambda kv: kv[0]),
                )
            )
        return (_fmt_num(rate), parsed["size"], sorted(scan["sequences"]), clips)

    def _stale_clips(self, owned_now: dict[str, str]) -> tuple[list[str], list[str]]:
        """`(clips to delete, clips to switch off)`: clips this world put in the document for
        things it no longer has. A light is switched off, not deleted: a deleted id is retired
        for good and lights get the same ids again (`relight`, `apply_sh_lighting`)."""
        delete = [cid for cid, kind in self._owned_clips.items() if kind == "object" and cid not in owned_now]
        disable = [cid for cid, kind in self._owned_clips.items() if kind == "light" and cid not in owned_now]
        return delete, disable

    def save(self, directory: str | Path | None = None) -> Path:
        """Persist this world as `project.kerf` plus immutable content-addressed `.glb` files, and
        return the path of `project.kerf`.

        `project.kerf` holds everything that renders (camera, lights, each object's clip, with
        `enabled=false` for a hidden object). `assets/<id>_<hash12>.glb` holds an object's
        canonical content in glTF 2.0 with `extras`, named by the SHA-256 of its bytes, and
        `assets/world_<hash12>.glb` (the `world_meta` clip) holds what neither can say. Nothing
        else is written. A file whose content did not change is not touched; changed content
        gets a new name, so earlier revisions stay valid for `kerfd` proposal reject and undo.

        A `project.kerf` that holds more than this world (other clips, media, effects, ...) is
        edited in place through `kerf edit` instead of rewritten, which needs the `kerf` binary.
        A world that was read from a legacy `world.json` is migrated: once the current layout
        holds it, the manifest and its `.npz` / `.png` sidecars are removed, and so are the
        `.glb`s it named that the document no longer names, unless `kerfd` keeps a journal in
        the directory (an earlier revision may still name them). Legacy files of another world
        are left alone.
        """
        root = Path(directory).resolve() if directory is not None else self.out_dir
        root.mkdir(parents=True, exist_ok=True)
        self.out_dir = root
        target = root / "project.kerf"
        old = target.read_text(encoding="utf-8") if target.is_file() else None

        if old is not None and not self._doc_is_only_this_world(old):
            try:
                kerf_bin = _find_kerf_bin()
            except FileNotFoundError as err:
                raise RuntimeError(
                    f"`{target}` holds more than this world, so it is edited in place rather than "
                    f"rewritten, and that needs the `kerf` binary: {err}"
                ) from None
            scan = _scan_kerf_ids(old)
            seq_id = next(
                (sid for sid, seq_clips in scan["clips"].items() if "cam" in seq_clips or any(_is_anchor_id(cid) for cid in seq_clips)),
                next(iter(scan["clips"]), "main"),
            )
            live = {
                "clips": scan["clips"].get(seq_id, {}),
                "tracks": scan["tracks"].get(seq_id, set()),
                "retired": scan["retired"],
            }
            proj, info = self._compile("Sovereign4DWorld", seq_id, "W", write_assets=True, live=live)
            delete, disable = self._stale_clips(info["clips"])
            script = proj.to_edit_script(
                existing_doc=old, exact=_WORLD_CLIP_PROPS, delete_clips=delete, disable_clips=disable
            )
            if script.strip():
                edit = ["edit", str(target), "--script", "-"]
                # A script that changes nothing (every clip already says this) leaves the file alone.
                probe = proj._run_kerf([*edit, "--dry-run"], input_text=script, kerf_bin=kerf_bin)
                if json.loads(probe.stdout).get("diff"):
                    proj._run_kerf(edit, input_text=script, kerf_bin=kerf_bin)
            self._owned_clips = dict(info["clips"])
            self._discard_legacy(target)
            return target

        name = "Sovereign4DWorld"
        if old is not None:
            m = re.search(r'^project\s+name="((?:[^"\\]|\\.)*)"', old, re.M)
            if m:
                name = _unquote_kerf(f'"{m.group(1)}"')
        proj, info = self._compile(name, "main", "V", write_assets=True)
        text = proj.to_kerf()
        if old is None or (old != text and self._doc_summary(old) != self._doc_summary(text)):
            _atomic_write_bytes(target, text.encode("utf-8"))
        self._owned_clips = dict(info["clips"])
        self._discard_legacy(target)
        return target

    def _discard_legacy(self, doc_path: Path) -> None:
        """Remove the legacy files this world was read from, now that `doc_path` and the `.glb`s
        it names hold all of it. Only files in the directory just saved into go, and a `.glb`
        only where the document does not name it and no `kerfd` journal is kept there."""
        if not self._legacy_files:
            return
        root = doc_path.parent
        doc_text = doc_path.read_text(encoding="utf-8")
        journal = any(root.glob(".kerf-runtime*"))
        elsewhere: list[Path] = []
        for file in self._legacy_files:
            try:
                rel = file.resolve().relative_to(root).as_posix()
            except ValueError:
                # Saved into another directory: the legacy world stays whole where it is, until
                # a save goes into its own directory.
                elsewhere.append(file)
                continue
            if file.suffix == ".glb" and (journal or rel in doc_text):
                continue
            try:
                file.unlink()
            except OSError:
                pass
        self._legacy_files = elsewhere

    def to_edit_script(
        self,
        existing_doc: str | Path | None = None,
        *,
        sequence: str = "main",
        name: str = "sovereign_world",
        track_prefix: str = "W",
        replace_clips: bool = True,
    ) -> str:
        """Compile this 4D World into a non-destructive `.kerf` edit script.

        Writes the content-addressed `.glb` files the script names into `<out_dir>/assets`; it
        does not write `project.kerf`.
        """
        doc_text = self._doc_text(existing_doc)
        proj, info = self._compile(
            name, sequence, track_prefix, write_assets=True, live=self._live_layout(doc_text, sequence)
        )
        delete, disable = self._stale_clips(info["clips"])
        return proj.to_edit_script(
            existing_doc=doc_text,
            replace_clips=replace_clips,
            exact=_WORLD_CLIP_PROPS,
            delete_clips=delete,
            disable_clips=disable,
        )

    @staticmethod
    def _doc_text(existing_doc: str | Path | None) -> str:
        if isinstance(existing_doc, Path):
            return existing_doc.read_text(encoding="utf-8") if existing_doc.is_file() else ""
        return existing_doc if isinstance(existing_doc, str) else ""

    @staticmethod
    def _live_layout(doc_text: str, sequence: str) -> dict[str, Any]:
        scan = _scan_kerf_ids(doc_text)
        return {
            "clips": scan["clips"].get(sequence, {}),
            "tracks": scan["tracks"].get(sequence, set()),
            "retired": scan["retired"],
        }

    def stage_proposal(
        self,
        directory: str | Path | None = None,
        *,
        sequence: str = "main",
        name: str = "sovereign_world",
        track_prefix: str = "W",
        author: str = "python-world",
        revise: str | None = None,
        dry_run: bool = False,
        replace_clips: bool = True,
        fallback_direct: bool = False,
        kerfd: str | Path | None = None,
    ) -> dict[str, Any]:
        """Stage this world's changes as a reviewable `kerfd` proposal against `project.kerf`.

        Writes only the new content-addressed `.glb` files the proposal names (`project.kerf` is
        `kerfd`'s to change, when the proposal is accepted) and lists them as `new_assets` in the
        result. If the proposal is rejected, `discard_proposal()` removes exactly those files
        again; files of an accepted proposal are never removed, so undo and redo keep working.

        `dry_run=True` writes no file at all: the `.glb` files are only named, and the edit
        script is checked with `kerf edit --dry-run` without `kerfd`. The result then lists the
        files a real run would create.
        """
        root = Path(directory).resolve() if directory is not None else self.out_dir
        target = root / "project.kerf"
        doc_text = target.read_text(encoding="utf-8") if target.is_file() else ""
        prev_out = self.out_dir
        self.out_dir = root
        try:
            proj, info = self._compile(
                name, sequence, track_prefix, write_assets=not dry_run, live=self._live_layout(doc_text, sequence)
            )
        finally:
            if dry_run:
                self.out_dir = prev_out
        delete, disable = self._stale_clips(info["clips"])
        edit_kwargs: dict[str, Any] = {
            "replace_clips": replace_clips,
            "exact": _WORLD_CLIP_PROPS,
            "delete_clips": delete,
            "disable_clips": disable,
        }
        if dry_run:
            script = proj.to_edit_script(existing_doc=doc_text, **edit_kwargs)
            if not script.strip():
                return {"ok": True, "mode": "noop", "ops": 0, "diff": "", "dry_run": True, "new_assets": []}
            if target.is_file():
                res = proj._run_kerf(["edit", str(target), "--script", "-", "--dry-run"], input_text=script)
            else:
                # No document yet: check against an empty one kept outside the world directory.
                with tempfile.TemporaryDirectory(prefix="kerf_dry_run_") as tmp:
                    stub = Path(tmp) / "project.kerf"
                    stub.write_text(f'kerf 1\nproject name="{name}"\n', encoding="utf-8")
                    res = proj._run_kerf(["edit", str(stub), "--script", "-", "--dry-run"], input_text=script)
            out = json.loads(res.stdout)
            out.update({"ok": True, "mode": "proposal_dry_run", "dry_run": True, "new_assets": info["new_assets"]})
            return out

        out = proj.stage_proposal(
            target,
            author=author,
            revise=revise,
            dry_run=False,
            fallback_direct=fallback_direct,
            kerfd=kerfd,
            **edit_kwargs,
        )
        out["new_assets"] = list(info["new_assets"])
        proposal_id = out.get("proposalId")
        if isinstance(proposal_id, str):
            self._staged_assets[proposal_id] = list(info["new_assets"])
        elif out.get("mode") != "noop":
            # Applied directly (`fallback_direct`): the document now holds these clips.
            self._owned_clips = dict(info["clips"])
        return out

    def discard_proposal(
        self,
        proposal_id: str,
        directory: str | Path | None = None,
        *,
        new_assets: Sequence[str] | None = None,
        kerfd: str | Path | None = None,
    ) -> dict[str, Any]:
        """Reject a proposal this world staged and remove the asset files only it brought in.

        Asks `kerfd` to reject `proposal_id` and, only once that succeeded, deletes the files
        `stage_proposal()` reported as `new_assets` for it (pass them as `new_assets` when the
        proposal was staged by another `World` instance). A file is kept when the current
        `project.kerf` or any proposal still waiting names it. A proposal that was accepted
        cannot be rejected, so the files of anything undo or redo can reach are never deleted.
        Returns `{"rejected", "removed", "kept"}`.
        """
        root = Path(directory).resolve() if directory is not None else self.out_dir
        staged = list(new_assets) if new_assets is not None else list(self._staged_assets.get(proposal_id, []))
        base_cmd = ["--dir", str(root)]
        kerfd_bin = str(kerfd) if kerfd is not None else os.environ.get("KERFD_BIN")
        if kerfd_bin:
            base_cmd += ["--kerfd", kerfd_bin]
        runner = Project("discard", dir=root)
        res = runner._run_kerf([*base_cmd, "reject", proposal_id])
        if not res.stdout.strip().startswith(f"rejected {proposal_id}"):
            raise RuntimeError(f"`kerf reject {proposal_id}` did not confirm the rejection: {res.stdout.strip()!r}")

        referenced = ""
        target = root / "project.kerf"
        if target.is_file():
            referenced += target.read_text(encoding="utf-8")
        listing = runner._run_kerf([*base_cmd, "proposals"]).stdout
        for line in listing.splitlines():
            waiting = line.split()[0] if line.strip() else ""
            if waiting.startswith("proposal-"):
                referenced += runner._run_kerf([*base_cmd, "proposals", waiting]).stdout
        removed: list[str] = []
        kept: list[str] = []
        root_res = root.resolve()
        for rel in staged:
            file = (root / rel).resolve()
            if not file.is_relative_to(root_res / "assets") or Path(rel).name in referenced:
                kept.append(rel)
                continue
            if file.is_file():
                file.unlink()
                removed.append(rel)
        self._staged_assets.pop(proposal_id, None)
        return {"rejected": proposal_id, "removed": removed, "kept": kept}

    # -- loading -------------------------------------------------------------------------------

    @classmethod
    def load(cls, path: str | Path) -> World:
        """Load a saved Sovereign 4D World from its directory.

        `<dir>/project.kerf` and the `.glb` files it names are the world, and a stale
        `world.json` beside it is ignored. A directory whose world is still a legacy `world.json`
        (schema `kerf.world.v1`, with its `*_mesh.npz` / `*_atlas.png` / `*_specular.png` files)
        is read through the legacy reader with a `DeprecationWarning`; `save()` then writes the
        current layout next to it. That is a directory with no `project.kerf`, or with one that
        an earlier SDK wrote beside the manifest (`to_project().save()`): such a document names
        no world anchor and no Kerf object `.glb`, and holds less than the manifest does.
        `path` may also name a `project.kerf` or a legacy `world.json` file.
        """
        p = Path(path).resolve()
        if p.is_dir():
            doc, legacy = p / "project.kerf", p / "world.json"
            if doc.is_file() and not (legacy.is_file() and not cls._doc_has_world_layout(doc)):
                return cls._load_project(doc)
            if legacy.is_file():
                return cls._load_legacy(legacy)
            raise FileNotFoundError(f"no world in `{p}`: neither `{doc.name}` nor a legacy `{legacy.name}` is there")
        if p.suffix == ".kerf":
            if not p.is_file():
                raise FileNotFoundError(f"project file not found: {p}")
            return cls._load_project(p)
        if not p.is_file():
            raise FileNotFoundError(
                f"no world at `{p}`: expected a directory holding `project.kerf` (or a legacy "
                "`world.json`), or the path of one of those files"
            )
        return cls._load_legacy(p)

    @classmethod
    def _load_project(cls, doc_path: Path, *, sequence: str | None = None, out_dir: Path | None = None) -> World:
        base_dir = doc_path.parent
        return cls._from_doc_text(
            doc_path.read_text(encoding="utf-8"),
            base_dir=base_dir,
            out_dir=out_dir if out_dir is not None else base_dir,
            sequence=sequence,
        )

    @classmethod
    def _from_doc_text(
        cls,
        text: str,
        *,
        base_dir: Path,
        out_dir: Path,
        sequence: str | None = None,
        resolver: Any = None,
        meta: dict[str, Any] | None = None,
    ) -> World:
        """Build a world from `.kerf` text: canonical content from the object `.glb`s, what the
        clips cannot say from the anchor (`meta`, read from the `world_meta` clip's `.glb` when
        not given), and every edit derived as `effective (-) base`."""
        parsed = _parse_kerf_doc(text, default_fps=30.0, target_sequence=sequence, folder=base_dir)
        clips: dict[str, dict[str, Any]] = parsed["clips"]
        if meta is None:
            meta = {}
            anchor_file = next((clips[cid].get("props", {}).get("file") for cid in clips if _is_anchor_id(cid)), None)
            if isinstance(anchor_file, str) and anchor_file.strip():
                meta = _read_world_anchor(_resolve_doc_file(anchor_file, base_dir))
        doc_rate = float(parsed["rate"] or 30.0)
        fps = float(meta["fps"]) if "fps" in meta else doc_rate
        # Every world clip is one frame longer than the world, so its last moment renders.
        ends = [
            _frame_of(c.get("at_s", 0.0) + c.get("dur_s", 0.0), doc_rate)
            for c in clips.values()
            if _is_world_clip(c)
        ]
        duration = 2.0
        if ends:
            duration = max(1, max(ends) - 1) / fps
        if "duration_s" in meta:
            duration = float(meta["duration_s"])
        world = cls(size=parsed["size"] or (1280, 720), fps=fps, duration_s=duration, out_dir=out_dir)
        world.sh_probe = meta.get("sh_probe")
        base_keys = meta.get("camera_base_keys")
        if base_keys:
            world.camera = WorldCamera([CameraKey.from_dict(k) for k in base_keys], aspect=world.aspect)
        world._sync_parsed(parsed, base_dir=base_dir, fresh=True, meta=meta, resolver=resolver)
        return world

    @classmethod
    def _load_legacy(cls, manifest_path: Path) -> World:
        """Read a legacy `world.json` (schema `kerf.world.v1`) with its sidecar files. Read-only."""
        warnings.warn(
            f"`{manifest_path}` is a legacy `world.json` world (mesh `.npz` and atlas/specular "
            "`.png` sidecars). It still loads; `World.save()` migrates it to `project.kerf` plus "
            "content-addressed `.glb` files and removes the legacy files it has taken in.",
            DeprecationWarning,
            stacklevel=3,
        )
        root = manifest_path.parent
        doc = json.loads(manifest_path.read_text(encoding="utf-8"))
        legacy_files = [manifest_path]
        # False once a file the manifest names could not be taken in (no `numpy` for the mesh
        # arrays, or the file is not there): the legacy files are then all this world has of
        # it, and a save keeps every one of them.
        took_all_in = True
        size = (int(doc["size"][0]), int(doc["size"][1]))
        world = cls(
            size=size,
            fps=float(doc.get("fps", 30.0)),
            duration_s=float(doc.get("duration_s", 2.0)),
            out_dir=root,
            camera=WorldCamera.from_dict(doc["camera"]),
        )
        world.sh_probe = doc.get("sh_probe")
        for ld in doc.get("lights", []):
            lt = WorldLight.from_dict(ld)
            world._lights[lt.id] = lt
            world._light_order.append(lt.id)
        for od in doc.get("objects", []):
            oid = _validate_object_id(str(od["id"]))
            pos_w = uvs = tris = cj = cw = None
            if od.get("mesh_npz") and np is None:
                took_all_in = False
            if od.get("mesh_npz") and np is not None:
                npz_p = _safe_child_path(root, str(od["mesh_npz"]))
                took_all_in = took_all_in and npz_p.is_file()
                if npz_p.is_file():
                    with np.load(npz_p) as z:
                        pos_w = z["positions_world"]
                        tris = z["triangles"]
                        uvs = z["uvs"] if "uvs" in z else None
                        cj = z["cage_joints"] if "cage_joints" in z else None
                        cw = z["cage_weights"] if "cage_weights" in z else None
            atlas_png = None
            if od.get("atlas_png"):
                ap = _safe_child_path(root, str(od["atlas_png"]))
                took_all_in = took_all_in and ap.is_file()
                if ap.is_file():
                    atlas_png = ap.read_bytes()
            specular_png = None
            if od.get("specular_png"):
                sp = _safe_child_path(root, str(od["specular_png"]))
                took_all_in = took_all_in and sp.is_file()
                if sp.is_file():
                    specular_png = sp.read_bytes()
            glb_path = _safe_child_path(root, str(od["glb"])) if od.get("glb") else None
            legacy_files += [
                _safe_child_path(root, str(od[key]))
                for key in ("mesh_npz", "atlas_png", "specular_png", "glb")
                if od.get(key)
            ]
            handle_deltas: dict[int, list[tuple[float, SE3]]] = {}
            for hk, tr in (od.get("handle_deltas") or {}).items():
                handle_deltas[int(hk)] = [(float(t), SE3.from_dict(sd)) for t, sd in tr]
            obj = WorldObject(
                id=oid,
                kind=str(od["kind"]),
                mid_world=tuple(float(v) for v in od["mid_world"]),  # type: ignore[arg-type]
                tall_world=float(od["tall_world"]),
                bbox_min=tuple(float(v) for v in od["bbox_min"]),  # type: ignore[arg-type]
                bbox_max=tuple(float(v) for v in od["bbox_max"]),  # type: ignore[arg-type]
                glb_path=glb_path,
                material_mode=str(od.get("material_mode", "unlit_footage")),
                roughness=None if od.get("roughness") is None else float(od["roughness"]),
                metallic=None if od.get("metallic") is None else float(od["metallic"]),
                emissive=float(od.get("emissive", 0.0)),
                scale=float(od.get("scale", 1.0)),
                opacity=float(od.get("opacity", 1.0)),
                visible=bool(od.get("visible", True)),
                parent_id=od.get("parent_id"),
                physics=str(od.get("physics", "none")),
                mass=float(od.get("mass", 1.0)),
                restitution=float(od.get("restitution", 0.4)),
                friction=float(od.get("friction", 0.35)),
                time_scale=float(od.get("time_scale", 1.0)),
                time_offset=float(od.get("time_offset", 0.0)),
                title_text=od.get("title_text"),
                title_color=str(od.get("title_color", "#ffffff")),
                title_size=float(od.get("title_size", 0.08)),
                handles=[CageHandleInfo.from_dict(h) for h in od.get("handles", [])],
                base_track=[(float(t), SE3.from_dict(sd)) for t, sd in od.get("base_track", [])],
                delta_track=[(float(t), SE3.from_dict(sd)) for t, sd in od.get("delta_track", [])],
                _handle_deltas=handle_deltas,
                _mesh_positions_world=pos_w,
                _mesh_uvs=uvs,
                _mesh_triangles=tris,
                _atlas_png=atlas_png,
                _specular_png=specular_png,
                _cage_joints=cj,
                _cage_weights=cw,
                _atlas_stats=dict(od.get("atlas_stats") or {}),
            )
            world._register_obj(obj)
        world._legacy_files = legacy_files if took_all_in else []
        return world

    def _file_resolver(self, base_dir: Path) -> Any:
        """Reads the `.glb` a mesh clip names; gives the object a Kerf object `.glb` describes."""

        def resolve(cid: str, raw_file: str) -> WorldObject | None:
            file = _resolve_doc_file(raw_file, base_dir)
            if file is None or not file.is_file():
                return None
            try:
                data = file.read_bytes()
                obj = _object_from_glb(cid, read_glb(data), file)
            except (OSError, ValueError):
                return None  # not a readable Kerf object: an opaque mesh, as before
            if obj is not None:
                obj._glb_memo = (None, hashlib.sha256(data).hexdigest()[:12], None, file)
            return obj

        return resolve

    def sync_from_project(
        self,
        project_path: str | Path,
        *,
        sequence: str | None = None,
    ) -> World:
        """Reverse-sync Editor/MCP edits from a `.kerf` document (or edit script) back into this `World`.

        Parses `clip ... gen=camera|mesh|light|title` blocks and `set [<id>] ...` lines and updates
        camera keys, SH/standard lights, object poses (handling parent-local inverse conversion),
        visibility (`enabled=false`), material mode (`unlit`), PBR scalars
        (`roughness`/`metallic`/`emissive`), and static declarative `handles` without triggering
        `.glb` rebuilds. What only the anchor holds (base keys, retimes, ...) stays as this world
        has it.
        """
        p = Path(project_path).resolve()
        if p.is_dir():
            p = p / "project.kerf"
        if not p.is_file():
            raise FileNotFoundError(f"project file not found: {p}")
        parsed = _parse_kerf_doc(
            p.read_text(encoding="utf-8"),
            default_fps=self.fps,
            target_sequence=sequence,
            folder=p.parent,
        )
        self._sync_parsed(parsed, base_dir=p.parent, fresh=False)
        return self

    def _sync_parsed(
        self,
        parsed: dict[str, Any],
        *,
        base_dir: Path,
        fresh: bool,
        meta: dict[str, Any] | None = None,
        resolver: Any = None,
    ) -> None:
        """Apply a parsed `.kerf` document or edit script to this world.

        `fresh` is a load: the world was just made from the document's header, every clip is the
        whole truth, and `meta` (the anchor) supplies what the clips cannot say.
        """
        if resolver is None:
            resolver = self._file_resolver(base_dir)
        meta = meta or {}
        meta_objs: dict[str, Any] = (meta.get("objects") or {}) if fresh else {}
        fps = self.fps
        doc_size = parsed["size"]
        doc_aspect = (doc_size[0] / max(1, doc_size[1])) if doc_size is not None else self.aspect
        clips: dict[str, dict[str, Any]] = parsed["clips"]
        clip_order: list[str] = parsed["clip_order"]

        def enabled_in_doc(cid: str, current: bool) -> bool:
            centry = clips.get(cid)
            if centry is None:
                return current
            if centry.get("track_enabled") is False:
                return False  # a clip shows only on a track that does
            raw = centry["props"].get("enabled")
            if raw is None:
                return True if centry.get("is_full_clip") else current
            return raw if isinstance(raw, bool) else str(raw).lower() != "false"

        def resets_of(centry: dict[str, Any]) -> set[str]:
            raw = centry["props"].get("reset")
            return {s.strip() for s in str(raw).split(",") if s.strip()} if raw else set()

        # 1. Sync camera clip (`cam` preferred, else first `gen=camera`).
        cam_cid: str | None = None
        if "cam" in clips and clips["cam"].get("gen") in ("camera", None):
            cam_cid = "cam"
        else:
            for cid in clip_order:
                if clips[cid].get("gen") == "camera":
                    cam_cid = cid
                    break
        if cam_cid is not None:
            centry = clips[cam_cid]
            cprops = centry["props"]
            cleared = resets_of(centry)
            whole = bool(centry.get("is_full_clip"))
            if "geodesic" in cprops:
                gv = cprops["geodesic"]
                self.camera.geodesic = gv if isinstance(gv, bool) else str(gv).lower() == "true"
            if "look_at" in cprops:
                lv = str(cprops["look_at"]).strip()
                self.camera.toric_target = lv or None
            elif whole or "look_at" in cleared:
                self.camera.toric_target = None
            if "framing" in cprops:
                fv = str(cprops["framing"]).strip()
                self.camera.toric_framing = None if (not fv or fv == "none") else fv
            elif whole or "framing" in cleared:
                self.camera.toric_framing = None
            if "headroom" in cprops:
                self.camera.toric_headroom = _eval_kf_float(cprops["headroom"], 0.0, 0.10)
            elif whole or "headroom" in cleared:
                self.camera.toric_headroom = None
            if "frame_x" in cprops:
                self.camera.toric_screen_x = _eval_kf_float(cprops["frame_x"], 0.0, 0.0)
            elif whole or "frame_x" in cleared:
                self.camera.toric_screen_x = None
            if "avoid" in cprops:
                av = str(cprops["avoid"]).strip()
                self.camera.toric_avoid = av or None
            elif whole or "avoid" in cleared:
                self.camera.toric_avoid = None

            cam_pose_keys = ("x", "y", "z", "pan", "tilt", "roll", "fov")
            if any(k in cprops for k in cam_pose_keys):
                cam_frames = sorted({max(0, _frame_of(t, fps)) for t in _collect_kf_times(cprops, cam_pose_keys)})
                new_cam_keys: list[CameraKey] = []
                for frame in cam_frames:
                    t_val = frame / fps
                    ref = self.camera.at(t_val)
                    new_cam_keys.append(
                        CameraKey(
                            t=t_val,
                            **{
                                key: (
                                    _kf_at_frame(cprops[key], frame, fps, getattr(ref, key))
                                    if key in cprops
                                    else getattr(ref, key)
                                )
                                for key in cam_pose_keys
                            },
                        )
                    )
                self.camera._effective_keys = new_cam_keys
                if fresh:
                    # With base keys in the anchor the camera has a delta; without, the keys
                    # the document shows are the base.
                    if meta.get("camera_base_keys"):
                        self.camera._delta_applied = True
                    else:
                        self.camera._base_keys = [CameraKey(**k.__dict__) for k in new_cam_keys]
                        self.camera._delta_applied = False
                else:
                    base_k = self.camera._base_keys
                    same_as_base = len(base_k) == len(new_cam_keys) and all(
                        abs(a.t - b.t) < 1e-4
                        and abs(a.x - b.x) < 1e-5
                        and abs(a.y - b.y) < 1e-5
                        and abs(a.z - b.z) < 1e-5
                        and abs(a.pan - b.pan) < 1e-4
                        and abs(a.tilt - b.tilt) < 1e-4
                        and abs(a.roll - b.roll) < 1e-4
                        and abs(a.fov - b.fov) < 1e-4
                        for a, b in zip(base_k, new_cam_keys)
                    )
                    self.camera._delta_applied = not same_as_base
            self._owned_clips[cam_cid] = "camera"

        # 2. Sync lights (including native Order-2 `kind=sh` lights with `sh_coeffs`).
        for cid in clip_order:
            centry = clips[cid]
            if _is_anchor_id(cid) or (centry.get("gen") != "light" and cid not in self._lights):
                continue
            if centry.get("gen") == "light":
                self._owned_clips[cid] = "light"
            if not enabled_in_doc(cid, True):
                # A light switched off in the document is not one of the world's lights.
                if cid in self._lights:
                    del self._lights[cid]
                    self._light_order.remove(cid)
                continue
            lprops = centry["props"]
            prev_lt = self._lights.get(cid)
            lkind = str(lprops.get("kind", prev_lt.kind if prev_lt else "point"))
            prev_pos = prev_lt.pos if prev_lt else (0.0, 0.0, 0.0)
            lx = _eval_kf_float(lprops["x"], 0.0, prev_pos[0] / doc_aspect) * doc_aspect if "x" in lprops else prev_pos[0]
            ly = _eval_kf_float(lprops["y"], 0.0, prev_pos[1]) if "y" in lprops else prev_pos[1]
            lz = _eval_kf_float(lprops["z"], 0.0, prev_pos[2]) if "z" in lprops else prev_pos[2]
            lcolor = str(lprops.get("color", prev_lt.color if prev_lt else "#ffffff"))
            lint = _eval_kf_float(lprops["intensity"], 0.0, prev_lt.intensity if prev_lt else 1.0) if "intensity" in lprops else (prev_lt.intensity if prev_lt else 1.0)
            lshadow = _eval_kf_float(lprops["shadow"], 0.0, prev_lt.shadow if prev_lt else 0.0) if "shadow" in lprops else (prev_lt.shadow if prev_lt else 0.0)
            lsize = _eval_kf_float(lprops["size"], 0.0) if "size" in lprops else (prev_lt.size if prev_lt else None)
            limg = (str(lprops["image"]) or None) if "image" in lprops else (prev_lt.image if prev_lt else None)
            if "sh_coeffs" in lprops:
                lsh = _normalize_sh_coeffs(lprops["sh_coeffs"])
            elif lkind == "sh" and prev_lt is not None:
                lsh = prev_lt.sh_coeffs
            else:
                lsh = None
            lt = WorldLight(
                id=cid,
                kind=lkind,
                pos=(lx, ly, lz),
                color=lcolor,
                intensity=lint,
                shadow=lshadow,
                size=lsize,
                image=limg,
                sh_coeffs=lsh,
            )
            if cid not in self._lights:
                self._light_order.append(cid)
            self._lights[cid] = lt

        # 3. Sync objects (`gen=mesh`, a `gen=title` in depth, and `set <existing_id>` edits).
        obj_cids: list[str] = []
        for cid in clip_order:
            centry = clips[cid]
            gen = centry.get("gen")
            if _is_anchor_id(cid):
                if gen == "mesh":
                    self._owned_clips[cid] = "meta"
                continue
            if cid == cam_cid or (gen is None and cid in self._lights):
                continue
            if cid in self._objects or gen == "mesh" or (gen == "title" and _is_true(centry["props"].get("three_d"))):
                obj_cids.append(cid)

        # Ensure new objects exist, and settle parents and visibility, before pose resolution.
        new_obj_ids: set[str] = set()
        loaded_glb_ids: list[str] = []
        for cid in obj_cids:
            centry = clips[cid]
            oprops = centry["props"]
            gen = centry.get("gen")
            if cid not in self._objects:
                if not _SAFE_OBJ_ID_RE.match(cid) or ".." in cid:
                    continue
                if gen == "title":
                    size = _eval_kf_float(oprops.get("size", 0.075), 0.0, 0.075)
                    obj = WorldObject(
                        id=cid,
                        kind="title_3d",
                        tall_world=size,
                        title_text=str(oprops.get("text", cid)),
                        title_color=str(oprops.get("color", "#ffffff")),
                        title_size=size,
                    )
                    new_obj_ids.add(cid)
                else:
                    raw_file = oprops.get("file")
                    has_file = isinstance(raw_file, str) and bool(raw_file.strip())
                    baked = resolver(cid, raw_file) if has_file else None
                    if baked is not None:
                        obj = baked
                        loaded_glb_ids.append(cid)
                    else:
                        tall = max(1e-4, _eval_kf_float(oprops.get("height", 0.25), 0.0, 0.25))
                        half = 0.5 * tall
                        obj = WorldObject(
                            id=cid,
                            kind="python_3d",
                            tall_world=tall,
                            bbox_min=(-half, -half, -half),
                            bbox_max=(half, half, half),
                            glb_path=_resolve_doc_file(raw_file, base_dir) if has_file else None,
                            material_mode="unlit_footage" if _is_true(oprops.get("unlit")) else "relightable_pbr",
                            roughness=None,
                            metallic=None,
                        )
                        new_obj_ids.add(cid)
                retime = (meta_objs.get(cid) or {}).get("retime")
                if retime:
                    # The poses below are read against the base at the object's own time.
                    obj.time_scale, obj.time_offset = float(retime[0]), float(retime[1])
                self._register_obj(obj)
            obj = self._objects[cid]
            self._owned_clips[cid] = "object"
            parent_val = centry.get("parent")
            if "parent" in oprops:
                parent_val = str(oprops["parent"]).strip()
            if parent_val is not None:
                obj.parent_id = None if (not parent_val or parent_val == "none") else str(parent_val)
            elif centry.get("is_full_clip"):
                # A whole clip without `parent=` has none composed. The link itself is dropped
                # only if it would have been written: a hidden parent's children carry none.
                par = self._objects.get(obj.parent_id) if obj.parent_id else None
                if par is not None and enabled_in_doc(par.id, par.visible):
                    obj.parent_id = None
            obj.visible = enabled_in_doc(cid, obj.visible)

        composed: dict[str, str | None] = {}
        for cid in obj_cids:
            if cid in self._objects:
                par = self._composed_parent(self._objects[cid])
                composed[cid] = par.id if par is not None else None

        # Topologically sort objects (parents before children) so parent-local poses un-nest cleanly.
        ordered_cids: list[str] = []
        visited: set[str] = set()
        visiting: set[str] = set()
        cid_set = set(obj_cids)

        def _visit(cid: str) -> None:
            if cid in visited or cid in visiting or cid not in self._objects:
                return
            visiting.add(cid)
            pid = composed.get(cid)
            if pid and pid in cid_set and pid not in visited:
                _visit(pid)
            visiting.remove(cid)
            visited.add(cid)
            ordered_cids.append(cid)

        for cid in obj_cids:
            _visit(cid)

        poses_by_cid: dict[str, list[tuple[int, SE3]]] = {}
        for cid in ordered_cids:
            obj = self._objects[cid]
            centry = clips[cid]
            oprops = centry["props"]
            is_full_clip = bool(centry.get("is_full_clip"))
            cleared = resets_of(centry)

            if "unlit" in oprops:
                uv = oprops["unlit"]
                if uv is True or str(uv).lower() == "true":
                    obj.material_mode = "unlit_footage"
                elif uv is False or str(uv).lower() == "false":
                    obj.material_mode = "relightable_pbr"
            if "roughness" in oprops:
                obj.roughness = _keep_exact(obj.roughness, max(0.045, min(1.0, _eval_kf_float(oprops["roughness"], 0.0, 0.72))))
            if "metallic" in oprops:
                obj.metallic = _keep_exact(obj.metallic, max(0.0, min(1.0, _eval_kf_float(oprops["metallic"], 0.0, 0.0))))
            if "emissive" in oprops:
                obj.emissive = _keep_exact(obj.emissive, max(0.0, _eval_kf_float(oprops["emissive"], 0.0, 0.0)))
            if "scale" in oprops:
                obj.scale = _keep_exact(obj.scale, max(1e-4, _eval_kf_float(oprops["scale"], 0.0, obj.scale)))
            if "opacity" in oprops:
                obj.opacity = _keep_exact(obj.opacity, _eval_kf_float(oprops["opacity"], 0.0, obj.opacity))
            if "height" in oprops:
                obj.tall_world = _keep_exact(obj.tall_world, max(1e-4, _eval_kf_float(oprops["height"], 0.0, obj.tall_world)))
            if "physics" in oprops:
                pm = str(oprops["physics"]).strip().lower()
                if pm in ("none", "static", "dynamic"):
                    obj.physics = pm
            elif "physics" in cleared or (is_full_clip and centry.get("gen") == "mesh"):
                obj.physics = "none"
            if "mass" in oprops:
                obj.mass = _keep_exact(obj.mass, max(0.01, _eval_kf_float(oprops["mass"], 0.0, obj.mass)))
            if "restitution" in oprops:
                obj.restitution = _keep_exact(
                    obj.restitution, max(0.0, min(1.0, _eval_kf_float(oprops["restitution"], 0.0, obj.restitution)))
                )
            if "friction" in oprops:
                obj.friction = _keep_exact(
                    obj.friction, max(0.0, min(2.0, _eval_kf_float(oprops["friction"], 0.0, obj.friction)))
                )
            if "file" in oprops and isinstance(oprops["file"], str) and oprops["file"].strip():
                resolved_fp = _resolve_doc_file(oprops["file"], base_dir)
                if resolved_fp is not None and (resolved_fp.is_file() or obj.glb_path is None):
                    obj.glb_path = resolved_fp
            if obj.kind == "title_3d":
                if "text" in oprops:
                    obj.title_text = str(oprops["text"])
                if "color" in oprops:
                    obj.title_color = str(oprops["color"])
                if "size" in oprops:
                    obj.title_size = _keep_exact(obj.title_size, _eval_kf_float(oprops["size"], 0.0, obj.title_size))

            if "handles" in oprops:
                # Keyed handles are kept whole and say no static handle: `_parse_handles_str` reads none in them.
                keyed_h = oprops["handles"] if isinstance(oprops["handles"], _KeyedText) else None
                obj._keyed_handles = keyed_h
                raw_h = "" if keyed_h is not None else str(oprops["handles"])
                parsed_h = _parse_handles_str(raw_h, obj.handles)
                # Remove prior static handles; keep any animated tracks untouched unless overridden.
                for hk in list(obj._handle_deltas):
                    if not obj._is_handle_track_animated(obj._handle_deltas[hk]):
                        del obj._handle_deltas[hk]
                for h_idx, h_se3 in parsed_h.items():
                    if not h_se3.is_identity():
                        obj._handle_deltas[h_idx] = [(0.0, h_se3)]
            elif is_full_clip or "handles" in cleared:
                # A whole clip without `handles=` (or one that resets it) has no static handle edit.
                obj._keyed_handles = None
                for hk in list(obj._handle_deltas):
                    if not obj._is_handle_track_animated(obj._handle_deltas[hk]):
                        del obj._handle_deltas[hk]

            if any(k in oprops for k in _POSE_KEYS):
                pid = composed.get(cid)
                parent_obj = self._objects.get(pid) if pid else None
                parent_track = self._emit(parent_obj)["world"] if parent_obj is not None else None
                cur_track = self._emit(obj)["world"]
                frames = sorted({max(0, _frame_of(t, fps)) for t in _collect_kf_times(oprops, _POSE_KEYS)})
                world_poses: list[tuple[int, SE3]] = []
                for frame in frames:
                    parent_w = WorldObject._eval_track(parent_track, float(frame)) if parent_track is not None else None
                    cur_w = WorldObject._eval_track(cur_track, float(frame))
                    cur_local = (parent_w.inverse() @ cur_w) if parent_w is not None else cur_w
                    cur_rx, cur_ry, cur_rz = cur_local.to_kerf_euler_deg()

                    def said(key: str, current: float) -> float:
                        return _kf_at_frame(oprops[key], frame, fps, current) if key in oprops else current

                    lx = said("x", 0.0) * doc_aspect if "x" in oprops else cur_local.t[0]
                    local_pose = SE3.from_kerf_euler_deg(
                        said("rotate_x", cur_rx),
                        said("rotate_y", cur_ry),
                        said("rotation", cur_rz),
                        (lx, said("y", cur_local.t[1]), said("z", cur_local.t[2])),
                    )
                    world_poses.append((frame, (parent_w @ local_pose) if parent_w is not None else local_pose))
                poses_by_cid[cid] = world_poses

                if cid in new_obj_ids:
                    # Nothing holds a base for this object: where the document puts it is its base.
                    obj.base_track = [
                        ((frame / fps) * obj.time_scale + obj.time_offset, w_pose) for frame, w_pose in world_poses
                    ]
                    obj.delta_track = [(0.0, SE3.identity())]
                    p0 = world_poses[0][1].t
                    obj.mid_world = p0
                    if obj.kind == "title_3d":
                        obj.tall_world = obj.title_size
                        obj.bbox_min = (p0[0] - 0.25, p0[1] - obj.title_size * 0.6, p0[2] - 0.01)
                        obj.bbox_max = (p0[0] + 0.25, p0[1] + obj.title_size * 0.6, p0[2] + 0.01)
                    else:
                        half = 0.5 * obj.tall_world
                        obj.bbox_min = (p0[0] - half, p0[1] - half, p0[2] - half)
                        obj.bbox_max = (p0[0] + half, p0[1] + half, p0[2] + half)
                if cid not in new_obj_ids or all(k in oprops for k in _POSE_KEYS):
                    obj.delta_track = self._settle_delta(obj, self._deltas_to(obj, world_poses), oprops)

        if not fresh:
            self._adopt_loaded_glbs(loaded_glb_ids)
            return

        # A load: finish with what only the anchor knows, on top of what the clips gave.
        for cid in ordered_cids:
            rec = meta_objs.get(cid)
            obj = self._objects[cid]
            if isinstance(rec, dict) and "base_track" in rec and cid in new_obj_ids and cid in poses_by_cid:
                obj.base_track = _track_from_canon(rec["base_track"])
                obj.delta_track = self._settle_delta(obj, self._deltas_to(obj, poses_by_cid[cid]), clips[cid]["props"])
        for cid, rec in meta_objs.items():
            obj = self._objects.get(cid)
            if obj is None or not isinstance(rec, dict):
                continue
            # An anchor written before it kept `doc` is taken at its word, as it was then.
            trusted = "doc" not in rec
            doc = rec.get("doc")
            doc = doc if isinstance(doc, dict) else {}
            # What the clips say now, before the anchor adds anything: each of the anchor's
            # values is taken only where the document still reads as it did when it was written.
            says = {key: getattr(obj, key) for key in {*_META_FIELDS, *_ANCHOR_SAID_BY["material"], *_ANCHOR_SAID_BY["physics"]}}

            def unchanged(was: Any) -> bool:
                return trusted or (
                    isinstance(was, dict) and all(_same_said(says.get(key), value) for key, value in was.items())
                )

            stash = rec.get("material")
            if isinstance(stash, dict) and unchanged(doc.get("material")):
                obj.roughness = None if stash.get("roughness") is None else float(stash["roughness"])
                obj.metallic = None if stash.get("metallic") is None else float(stash["metallic"])
                obj.emissive = float(stash.get("emissive", 0.0))
            stash = rec.get("physics")
            if isinstance(stash, dict) and unchanged(doc.get("physics")):
                obj.mass = float(stash.get("mass", obj.mass))
                obj.restitution = float(stash.get("restitution", obj.restitution))
                obj.friction = float(stash.get("friction", obj.friction))
            if "parent_id" in rec and (trusted or ("parent_id" in doc and obj.parent_id == doc["parent_id"])):
                obj.parent_id = rec["parent_id"]
            for key in ("mid_world", "bbox_min", "bbox_max"):
                if key in rec:
                    setattr(obj, key, tuple(float(v) for v in rec[key]))
            was_fields = doc.get("fields")
            for key, value in (rec.get("fields") or {}).items():
                if key in _META_FIELDS and (
                    trusted
                    or (isinstance(was_fields, dict) and key in was_fields and _same_said(says[key], was_fields[key]))
                ):
                    setattr(obj, key, value)
        in_doc = [cid for cid in clip_order if cid in self._objects]
        self._object_order = in_doc + [oid for oid in self._object_order if oid not in in_doc]
        if fresh:
            # The world's own order, where the document could not take it (clips that were
            # already there keep their place). Ids the anchor does not list follow, as they are.
            for key, ids in (("light_order", self._light_order), ("object_order", self._object_order)):
                rank = {str(cid): i for i, cid in enumerate(meta.get(key) or [])}
                ids.sort(key=lambda cid: rank.get(cid, len(rank)))
        auto_ids = [str(v) for v in (meta.get("auto_lights") or [])]
        if auto_ids and auto_ids == self._light_order:
            # Lights `to_project` added on its own are not the world's: they are left out again,
            # unless the document has changed them since.
            # By place, not by id: an automatic light takes another id where its own is not free.
            expect = self._auto_lights()
            if len(expect) == len(auto_ids) and all(
                _lights_close(self._lights[cid], a) for cid, a in zip(auto_ids, expect)
            ):
                self._lights.clear()
                self._light_order.clear()
        self._adopt_loaded_glbs(loaded_glb_ids)

    def _adopt_loaded_glbs(self, ids: Sequence[str]) -> None:
        """The file an object was read from is its `.glb` until its canonical content changes."""
        self._glb_loaded.update(ids)
        for cid in ids:
            obj = self._objects[cid]
            memo = obj._glb_memo
            if memo is not None and memo[0] is None:
                obj._glb_memo = (obj._glb_state_key(self.duration_s), memo[1], None, memo[3])

    def _deltas_to(self, obj: WorldObject, world_poses: Sequence[tuple[int, SE3]]) -> list[tuple[float, SE3]]:
        """The edit that takes `obj`'s base to each of `world_poses` (`(frame, pose)`), per key."""
        base = self._snapped_base(obj)
        return [
            (frame / self.fps, _delta_between(w_pose, WorldObject._eval_track(base, float(frame))))
            for frame, w_pose in world_poses
        ]

    def _settle_delta(
        self,
        obj: WorldObject,
        per_key: list[tuple[float, SE3]],
        oprops: dict[str, Any],
    ) -> list[tuple[float, SE3]]:
        """Pick `obj`'s edit track from the per-key deltas a document gives.

        No edit, or one constant edit, is preferred, but only when writing the object out again
        gives the document's own numbers; otherwise the per-key deltas, which always do, are
        kept. Either way the next save prints what was read.
        """
        if not per_key:
            return [(0.0, SE3.identity())]
        first = per_key[0][1]
        if not all(k in oprops for k in _POSE_KEYS):
            # A partial edit cannot be checked against the document: keep the simple reading.
            if len(per_key) > 1 and all((first.inverse() @ d).is_identity(tol=1e-5) for _, d in per_key[1:]):
                return [(0.0, first)]
            return per_key
        candidates: list[SE3] = []
        if all(_poses_close(d, SE3.identity(), 1e-4) for _, d in per_key):
            candidates.append(SE3.identity())
        if all(_poses_close(d, first, 1e-4) for _, d in per_key):
            # Five decimals of text blur a constant edit by a few 1e-6 per key: try its round
            # numbers before the first key's own.
            mean_t = [sum(d.t[i] for _, d in per_key) / len(per_key) for i in range(3)]
            e = _canon_euler(first)
            for t_digits, e_digits in ((5, 4), (4, 3)):
                candidates.append(
                    SE3.from_kerf_euler_deg(
                        round(e[0], e_digits) + 0.0,
                        round(e[1], e_digits) + 0.0,
                        round(e[2], e_digits) + 0.0,
                        tuple(round(v, t_digits) + 0.0 for v in mean_t),  # type: ignore[arg-type]
                    )
                )
            candidates.append(first)
        for cand in candidates:
            obj.delta_track = [(0.0, cand)]
            if self._reemits(obj, oprops):
                return [(0.0, cand)]
        return per_key

    def _reemits(self, obj: WorldObject, oprops: dict[str, Any]) -> bool:
        """Whether `obj`'s clip would be written with exactly the six pose parameters `oprops` has."""
        rec = self._emit(obj)
        doc_frames = sorted({max(0, _frame_of(t, self.fps)) for t in _collect_kf_times(oprops, _POSE_KEYS)})
        if rec["frames"] != doc_frames:
            return False
        for frame, nums in zip(rec["frames"], rec["local"]):
            for key, num in zip(_POSE_KEYS, nums):
                if _fmt_num(num) != _fmt_num(_kf_at_frame(oprops[key], frame, self.fps, 0.0)):
                    return False
        return True

    @classmethod
    def from_project(
        cls,
        project_path: str | Path,
        *,
        world_dir: str | Path | None = None,
        sequence: str | None = None,
    ) -> World:
        """Load a `World` from a `project.kerf` and the `.glb` files it names.

        A legacy `world.json` is attached (read, then synced with the project) when `world_dir`
        names one, or when one sits beside a project that has nothing of the current layout in
        it (no `world_meta` clip and no Kerf object `.glb`).
        """
        p = Path(project_path).resolve()
        if p.is_dir():
            p = p / "project.kerf"
        if not p.is_file():
            raise FileNotFoundError(f"project file not found: {p}")
        out_dir = p.parent
        legacy: Path | None = None
        if world_dir is not None:
            wd = Path(world_dir).resolve()
            wj = wd / "world.json" if wd.is_dir() else wd
            out_dir = wd if wd.is_dir() else wd.parent
            if wj.is_file() and wj.suffix == ".json":
                legacy = wj
        else:
            sibling = p.parent / "world.json"
            if sibling.is_file() and not cls._doc_has_world_layout(p):
                legacy = sibling
        if legacy is not None:
            return cls._load_legacy(legacy).sync_from_project(p, sequence=sequence)
        return cls._load_project(p, sequence=sequence, out_dir=out_dir)

    @staticmethod
    def _doc_has_world_layout(doc_path: Path) -> bool:
        """True when the project names a world anchor or a Kerf object `.glb`."""
        parsed = _parse_kerf_doc(doc_path.read_text(encoding="utf-8"), folder=doc_path.parent)
        for cid, entry in parsed["clips"].items():
            if entry.get("gen") != "mesh":
                continue
            if _is_anchor_id(cid):
                return True
            file = _resolve_doc_file(entry["props"].get("file"), doc_path.parent)
            if file is None or not file.is_file():
                continue
            try:
                kerf = (read_glb(file).asset_extras or {}).get("kerf")
            except (OSError, ValueError):
                continue
            if isinstance(kerf, dict) and kerf.get("schema") == _OBJECT_GLB_SCHEMA:
                return True
        return False


# Parameters the world writes on its clips. Only these are reset when a clip stops setting them,
# and a document whose world clips set anything else is edited in place, never rewritten.
_WORLD_PROPS_BY_GEN: dict[str, frozenset[str]] = {
    "camera": frozenset(
        {"x", "y", "z", "pan", "tilt", "roll", "fov", "geodesic", "cubic", "look_at", "framing", "headroom", "frame_x", "avoid"}
    ),
    "light": frozenset({"kind", "color", "intensity", "x", "y", "z", "shadow", "size", "image", "sh_coeffs"}),
    "mesh": frozenset(
        {
            "file", "height", "x", "y", "z", "rotate_x", "rotate_y", "rotation", "scale", "opacity", "three_d",
            "unlit", "geodesic", "cubic", "roughness", "metallic", "emissive", "handles", "animation", "past_end",
            "physics", "mass", "restitution", "friction",
        }
    ),
    "title": frozenset(
        {"text", "three_d", "x", "y", "z", "rotate_x", "rotate_y", "rotation", "size", "color", "opacity"}
    ),
}
_WORLD_CLIP_PROPS: frozenset[str] = frozenset().union(*_WORLD_PROPS_BY_GEN.values())
_POSE_KEYS = ("x", "y", "z", "rotate_x", "rotate_y", "rotation")
# Object fields the anchor's per-object `fields` record may carry (those no clip parameter shows).
_META_FIELDS = (
    "kind", "tall_world", "scale", "opacity", "visible", "material_mode", "physics",
    "title_text", "title_color", "title_size",
)

# What in the document decides a stash the anchor keeps: the values themselves, and the switch
# that makes the document leave them out.
_ANCHOR_SAID_BY = {
    "material": ("material_mode", "roughness", "metallic", "emissive"),
    "physics": ("physics", "mass", "restitution", "friction"),
}


def _same_said(a: Any, b: Any) -> bool:
    """Whether the document says now (`a`) what it said when the anchor was written (`b`)."""
    numeric = all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in (a, b))
    return _num_close(a, b) if numeric else a == b


def _num_close(a: Any, b: Any, tol: float = 5e-5) -> bool:
    """Equal at the precision the `.kerf` text carries (`None` only equals `None`)."""
    if a is None or b is None:
        return a is b
    return abs(float(a) - float(b)) <= tol


def _poses_close(a: SE3, b: SE3, tol: float) -> bool:
    return all(abs(x - y) <= tol for x, y in zip(a.t, b.t)) and all(
        abs(a.R[r][c] - b.R[r][c]) <= tol for r in range(3) for c in range(3)
    )


def _tracks_close(a: Sequence[tuple[float, SE3]], b: Sequence[tuple[float, SE3]]) -> bool:
    return len(a) == len(b) and all(
        abs(ta - tb) <= 1e-6 and _poses_close(pa, pb, 5e-5) for (ta, pa), (tb, pb) in zip(a, b)
    )


def _light_on_sheet(light: WorldLight) -> dict[str, Any]:
    """A light as the compact world sheet says it."""
    return {
        "id": light.id,
        "kind": light.kind,
        "pos": [round(v, 3) for v in light.pos],
        "color": light.color,
        "intensity": round(light.intensity, 3),
        "shadow": round(light.shadow, 2),
        **({"sh_order": 2} if light.kind == "sh" and light.sh_coeffs is not None else {}),
    }


def _lights_close(a: WorldLight, b: WorldLight) -> bool:
    return (
        a.kind == b.kind
        and a.color == b.color
        and a.image == b.image
        and _num_close(a.intensity, b.intensity)
        and _num_close(a.shadow, b.shadow)
        and _num_close(a.size, b.size)
        and all(_num_close(x, y) for x, y in zip(a.pos, b.pos))
        and (a.sh_coeffs is None) == (b.sh_coeffs is None)
        and all(_num_close(x, y, 2e-6) for x, y in zip(a.sh_coeffs or [], b.sh_coeffs or []))
    )


def _text_num(value: float) -> float:
    """`value` as the `.kerf` text carries it (five decimals)."""
    return float(_fmt_num(float(value)))


def _kf_at_frame(val: Any, frame: int, fps: float, default: float) -> float:
    """A parameter's number on `frame`: a key's own number when one sits on that frame, else
    the value between keys."""
    if isinstance(val, dict):
        for kt, kv in val.items():
            if max(0, _frame_of(float(kt), fps)) == frame:
                return _eval_kf_float(kv, 0.0, default)
    return _eval_kf_float(val, frame / fps, default)


def _delta_between(target: SE3, base: SE3) -> SE3:
    """The object-centered edit that takes `base` to `target`:
    `R_delta = target.R @ base.R^T`, `t_delta = target.t - base.t`."""
    R_d = _mat3_mul(target.R, _mat3_t(base.R))
    return SE3(
        R=((R_d[0][0], R_d[0][1], R_d[0][2]), (R_d[1][0], R_d[1][1], R_d[1][2]), (R_d[2][0], R_d[2][1], R_d[2][2])),
        t=(target.t[0] - base.t[0], target.t[1] - base.t[1], target.t[2] - base.t[2]),
    )


def _is_true(value: Any) -> bool:
    return value is True or str(value).lower() == "true"


def _is_world_clip(entry: dict[str, Any]) -> bool:
    """A camera, a light, a mesh, or a title in depth: what a world is made of."""
    gen = entry.get("gen")
    return gen in ("camera", "light", "mesh") or (gen == "title" and _is_true(entry["props"].get("three_d")))


def _keep_exact(current: float | None, incoming: float) -> float:
    """`current` when the document's number is `current` at the document's precision; else the
    document's number. Reading a value back therefore never wears its digits down."""
    if current is not None and _fmt_num(float(current)) == _fmt_num(float(incoming)):
        return float(current)
    return float(incoming)


def _resolve_doc_file(raw_file: Any, base_dir: Path) -> Path | None:
    """The file a clip's `file=` names: absolute, or relative to the document's directory."""
    if not isinstance(raw_file, str) or not raw_file.strip():
        return None
    fp = Path(raw_file)
    return fp if fp.is_absolute() else (base_dir / fp).resolve()


def _read_world_anchor(file: Path | None) -> dict[str, Any]:
    """`asset.extras.kerf` of a world anchor `.glb` without its `schema` key ({} if it is not one)."""
    if file is None or not file.is_file():
        warnings.warn(
            f"the world anchor `{file}` named by the `{WORLD_META_ID}` clip is missing; what only it "
            "held (camera base keys, SH probe, retimes, ...) loads as defaults",
            RuntimeWarning,
            stacklevel=4,
        )
        return {}
    try:
        kerf = (read_glb(file).asset_extras or {}).get("kerf")
    except (OSError, ValueError) as err:
        warnings.warn(f"the world anchor `{file}` cannot be read ({err}); loading without it", RuntimeWarning, stacklevel=4)
        return {}
    if not isinstance(kerf, dict) or kerf.get("schema") != _WORLD_ANCHOR_SCHEMA:
        return {}
    return {k: v for k, v in kerf.items() if k != "schema"}


# ---------------------------------------------------------------------------
# Reverse-Sync `.kerf` Parser, Camera Track Sampling & Border-Replicated Warps
# ---------------------------------------------------------------------------

_TIMECODE_KF_RE = re.compile(r"^(\d{1,2}:\d{2}:\d{2}[:;]\d{1,3}):(.*)$")


def _unquote_kerf(tok: str) -> str:
    """Strip surrounding double quotes and unescape standard `.kerf` escape sequences."""
    s = tok.strip()
    if len(s) >= 2 and s[0] == '"' and s[-1] == '"':
        inner = s[1:-1]
        out: list[str] = []
        i = 0
        n = len(inner)
        while i < n:
            ch = inner[i]
            if ch == "\\" and i + 1 < n:
                nxt = inner[i + 1]
                if nxt == "n":
                    out.append("\n")
                elif nxt == "r":
                    out.append("\r")
                elif nxt == "t":
                    out.append("\t")
                else:
                    out.append(nxt)
                i += 2
            else:
                out.append(ch)
                i += 1
        return "".join(out)
    return s


def _parse_time_secs(tok: str, rate: float) -> float | None:
    """Parse a Kerf time token (`0f`, `1.5s`, `250ms`, `00:00:01:12`) to seconds."""
    t = tok.strip()
    if not t:
        return None
    r = rate if (math.isfinite(rate) and rate > 0.0) else 30.0
    if t.endswith("ms"):
        try:
            v = float(t[:-2]) * 1e-3
            return v if math.isfinite(v) else None
        except ValueError:
            return None
    if t.endswith("s"):
        try:
            v = float(t[:-1])
            return v if math.isfinite(v) else None
        except ValueError:
            return None
    if t.endswith("f"):
        try:
            v = float(t[:-1]) / r
            return v if math.isfinite(v) else None
        except ValueError:
            return None
    tc = t.replace(";", ":").split(":")
    if len(tc) == 4 and all(p.isdigit() for p in tc):
        hh, mm, ss, ff = (int(p) for p in tc)
        return float(hh * 3600 + mm * 60 + ss) + float(ff) / r
    try:
        v = float(t)
        return v if math.isfinite(v) else None
    except ValueError:
        return None


def _parse_scalar_token(raw: str) -> Any:
    s = raw.strip()
    if len(s) >= 2 and s[0] == '"' and s[-1] == '"':
        return _unquote_kerf(s)
    if s == "true":
        return True
    if s == "false":
        return False
    try:
        fv = float(s)
        if math.isfinite(fv):
            return fv
    except ValueError:
        pass
    return s


def _parse_kerf_param_value(raw: str, rate: float) -> Any:
    s = raw.strip()
    if len(s) >= 2 and s[0] == "{" and s[-1] == "}":
        inner = s[1:-1].strip()
        if not inner:
            return {}
        kf_map: dict[float, Any] = {}
        for entry in _split_kerf_tokens(inner, groups=True):
            m = _TIMECODE_KF_RE.match(entry)
            if m is not None:
                t_tok, rest = m.group(1), m.group(2)
            elif ":" in entry:
                t_tok, rest = entry.split(":", 1)
            else:
                continue
            t_sec = _parse_time_secs(t_tok, rate)
            if t_sec is None:
                continue
            rest_s = rest.strip()
            if rest_s.startswith('"'):
                # Extract quoted string before any trailing `:easing` tag.
                esc = False
                end_q = -1
                for idx in range(1, len(rest_s)):
                    ch = rest_s[idx]
                    if esc:
                        esc = False
                    elif ch == "\\":
                        esc = True
                    elif ch == '"':
                        end_q = idx
                        break
                val_tok = rest_s[: end_q + 1] if end_q > 0 else rest_s
            else:
                val_tok = rest_s.split(":", 1)[0]
            kf_map[t_sec] = _parse_scalar_token(val_tok)
        return kf_map
    return _parse_scalar_token(s)


def _collect_kf_times(props: dict[str, Any], keys: Sequence[str]) -> list[float]:
    times: list[float] = []
    for k in keys:
        v = props.get(k)
        if isinstance(v, dict):
            for t in v:
                tf = float(t)
                if not any(abs(tf - prev) < 1e-6 for prev in times):
                    times.append(tf)
    if not times:
        return [0.0]
    times.sort()
    return times


def _eval_kf_float(val: Any, t: float, default: float = 0.0) -> float:
    if isinstance(val, bool):
        return 1.0 if val else 0.0
    if isinstance(val, (int, float)):
        fv = float(val)
        return fv if math.isfinite(fv) else default
    if isinstance(val, dict) and val:
        items = sorted((float(kt), kv) for kt, kv in val.items())
        if len(items) == 1 or t <= items[0][0]:
            return _eval_kf_float(items[0][1], t, default)
        if t >= items[-1][0]:
            return _eval_kf_float(items[-1][1], t, default)
        for i in range(len(items) - 1):
            t0, v0 = items[i]
            t1, v1 = items[i + 1]
            if t0 <= t <= t1:
                a = (t - t0) / max(t1 - t0, 1e-9)
                f0 = _eval_kf_float(v0, t0, default)
                f1 = _eval_kf_float(v1, t1, default)
                return f0 + (f1 - f0) * a
        return _eval_kf_float(items[-1][1], t, default)
    try:
        fv = float(val)
        return fv if math.isfinite(fv) else default
    except (TypeError, ValueError):
        return default


def _parse_handles_str(text: str, known_handles: Sequence[CageHandleInfo]) -> dict[int, SE3]:
    """Parse `handles="index_or_name:dx,dy,dz[,rx,ry,rz] ..."` matching `three_d/mesh.rs::parse_handles`."""
    out: dict[int, SE3] = {}
    for tok in re.split(r"[\s;]+", text.strip()):
        if not tok or ":" not in tok:
            continue
        target, coords = tok.split(":", 1)
        target = target.strip()
        if not target:
            continue
        raw_nums = [s.strip() for s in coords.split(",")]
        if len(raw_nums) not in (3, 6):
            continue
        try:
            nums = [float(s) for s in raw_nums]
        except ValueError:
            continue
        if not all(math.isfinite(v) for v in nums):
            continue
        dx, dy, dz = nums[0], nums[1], nums[2]
        rx, ry, rz = (nums[3], nums[4], nums[5]) if len(nums) == 6 else (0.0, 0.0, 0.0)
        delta = SE3.from_kerf_euler_deg(rx, ry, rz, (dx, dy, dz))

        matched: list[int] = []
        if target.isdigit():
            matched.append(int(target))
        else:
            needle = target.lower()
            matched = [h.index for h in known_handles if h.name.lower() == needle]
            if not matched:
                matched = [h.index for h in known_handles if needle in h.name.lower()]
        for h_idx in matched:
            prev = out.get(h_idx)
            out[h_idx] = _compose_direct(delta, prev) if prev is not None else delta
    return out


def _parse_kerf_doc(
    doc_text: str,
    *,
    default_fps: float = 30.0,
    target_sequence: str | None = None,
    folder: str | Path | None = None,
) -> dict[str, Any]:
    """What a `project.kerf` document, or a `set <id> ...` edit script, says of a sequence's
    clips: `rate`, `size`, `clips` (each with `gen`, `parent`, `props`, `at_s`, `dur_s`,
    `track_enabled`) and `clip_order`.

    A document is read by the engine ([`_read_document`]): its own parser is the one that
    knows the grammar. An edit script has no document under it for the engine to read it
    onto, and is walked here.
    """
    if _is_document(doc_text):
        try:
            view = _read_document(doc_text, str(folder) if folder is not None else None)
        except (FileNotFoundError, EngineUnavailable, OSError):
            # No `kerf` binary that answers here: the lines are walked as an edit script's
            # are, which reads what this SDK writes but not all the engine's grammar.
            return _parse_kerf_script(doc_text, default_fps=default_fps, target_sequence=target_sequence)
        except DocumentError as refused:
            # Walked all the same, as it was before the engine read documents, so a world can
            # still be loaded from, or saved over, a document that needs mending. What the
            # engine says of it is passed on: it will not render until that is put right.
            warnings.warn(f"{refused}; read line by line instead", stacklevel=2)
            return _parse_kerf_script(doc_text, default_fps=default_fps, target_sequence=target_sequence)
        parsed = _clips_of_view(view, doc_text, default_fps=default_fps, target_sequence=target_sequence)
        keyed = [cid for cid, clip in parsed["clips"].items() if clip["props"].get("handles") is _KEYED_HANDLES]
        if keyed:
            # Cage handles keyed over time are text the world writes back as it was written
            # (`24f`, not the `1s` the engine would print), so that text is taken as it stands.
            written = _parse_kerf_script(doc_text, default_fps=default_fps, target_sequence=target_sequence)
            for cid in keyed:
                raw = written["clips"].get(cid, {}).get("props", {}).get("handles")
                if isinstance(raw, _KeyedText):
                    parsed["clips"][cid]["props"]["handles"] = raw
                else:
                    del parsed["clips"][cid]["props"]["handles"]
        return parsed
    return _parse_kerf_script(doc_text, default_fps=default_fps, target_sequence=target_sequence)


_KEYED_HANDLES = object()
"""Stands in [`_clips_of_view`] for cage handles keyed over time, until their text is read."""


def _written_rate(sequence: dict[str, Any], doc_text: str) -> float:
    """A sequence's rate as its document writes it, which is the rate a world is made at and
    writes back: `29.97` stays 29.97 and `23.98` 23.98, though the engine counts the frames
    of both at an NTSC fraction and says so in its view. A rate written as a fraction, or
    not found on the sequence's line, is the engine's."""
    for _code, parts in _kerf_lines(doc_text):
        if parts[0] == "sequence" and len(parts) >= 2 and parts[1] == sequence["id"]:
            written = next((tok[len("rate=") :] for tok in parts[2:] if tok.startswith("rate=")), "")
            try:
                rate = float(written)
            except ValueError:
                break
            if math.isfinite(rate) and rate > 0.0:
                return rate
            break
    return float(sequence["fps"])


def _clips_of_view(
    view: dict[str, Any],
    doc_text: str,
    *,
    default_fps: float,
    target_sequence: str | None,
) -> dict[str, Any]:
    """The engine's view of a document as [`_parse_kerf_doc`] hands it on: the clips of
    `target_sequence`, or of the first sequence."""
    sequences = view.get("sequences") or []
    chosen = next((seq for seq in sequences if seq["id"] == target_sequence), None)
    if chosen is None and target_sequence is None and sequences:
        chosen = sequences[0]
    if chosen is None:
        return {"rate": float(default_fps), "size": None, "duration_s": 0.0, "clips": {}, "clip_order": []}
    rate = _written_rate(chosen, doc_text)
    clips: dict[str, dict[str, Any]] = {}
    clip_order: list[str] = []
    for track in chosen.get("tracks", []):
        for clip in track.get("clips", []):
            props: dict[str, Any] = {}
            for name, value in (clip.get("props") or {}).items():
                if not isinstance(value, list):
                    props[name] = value
                elif name == "handles":
                    props[name] = _KEYED_HANDLES
                else:
                    # Whole frames of the sequence, which is what the world keys on.
                    props[name] = {key["frame"] / rate: key["value"] for key in value}
            parent = clip.get("parent")
            if parent is not None:
                props["parent"] = parent
            if not clip.get("enabled", True):
                props["enabled"] = False
            clips[clip["id"]] = {
                "id": clip["id"],
                "gen": clip.get("fx") if clip.get("kind") == "generator" else None,
                "parent": parent,
                "props": props,
                "is_full_clip": True,
                "at_s": clip["startFrame"] / rate,
                "dur_s": clip["durationFrames"] / rate,
                "track_enabled": bool(track.get("enabled", True)),
            }
            clip_order.append(clip["id"])
    return {
        "rate": rate,
        "size": (int(chosen["width"]), int(chosen["height"])),
        "duration_s": float(chosen.get("duration") or 0.0),
        "clips": clips,
        "clip_order": clip_order,
    }


def _parse_kerf_script(
    doc_text: str,
    *,
    default_fps: float = 30.0,
    target_sequence: str | None = None,
) -> dict[str, Any]:
    """Walk an edit script's (`set <id> ...`, `clip`, `overwrite`) lines for what it sets."""
    rate: float = float(default_fps)
    size: tuple[int, int] | None = None
    max_end_s: float = 0.0
    clips: dict[str, dict[str, Any]] = {}
    clip_order: list[str] = []
    cur_seq: str | None = None
    active_seq: str | None = target_sequence
    cur_clip: str | None = None
    track_enabled = True

    def _in_target_seq() -> bool:
        if cur_seq is None:
            return True
        if active_seq is None:
            return True
        return cur_seq == active_seq

    def _ensure_clip(cid: str, *, gen: str | None = None, is_full: bool = False) -> dict[str, Any]:
        if cid not in clips:
            clips[cid] = {
                "id": cid,
                "gen": gen,
                "parent": None,
                "props": {},
                "is_full_clip": is_full,
            }
            clip_order.append(cid)
        else:
            if gen is not None:
                clips[cid]["gen"] = gen
            if is_full:
                clips[cid]["is_full_clip"] = True
        return clips[cid]

    def _apply_kv_tokens(target: dict[str, Any], tokens: Sequence[str], *, skip_meta: bool = False) -> None:
        meta_keys = {"gen", "at", "dur", "on", "as", "name", "parent", "media", "seq", "src"}
        for tok in tokens:
            if "=" not in tok:
                continue
            k, raw_v = tok.split("=", 1)
            k = k.strip()
            if not k:
                continue
            if k == "parent":
                target["parent"] = _unquote_kerf(raw_v)
                target["props"]["parent"] = _unquote_kerf(raw_v)
                continue
            if skip_meta and k in meta_keys:
                continue
            if k == "handles" and raw_v.startswith("{") and raw_v.endswith("}"):
                # A key of cage handles holds handles text (`12f:0:0.1,0,0;top:0,0.2,0:ease`),
                # which is no number to read: the group stays as it is written.
                target["props"][k] = _KeyedText(raw_v)
                continue
            target["props"][k] = _parse_kerf_param_value(raw_v, rate)

    for _code, parts in _kerf_lines(doc_text, groups=True):
        head = parts[0]

        if head == "sequence" and len(parts) >= 2:
            seq_idx = 2 if (parts[1] == "add" and len(parts) >= 3) else 1
            cur_seq = parts[seq_idx]
            cur_clip = None
            if active_seq is None:
                active_seq = cur_seq
            if _in_target_seq():
                for tok in parts[seq_idx + 1 :]:
                    if tok.startswith("rate="):
                        try:
                            rv = float(_unquote_kerf(tok[5:]))
                            if math.isfinite(rv) and rv > 0.0:
                                rate = rv
                        except ValueError:
                            pass
                    elif tok.startswith("size="):
                        sz = _unquote_kerf(tok[5:]).lower().split("x")
                        if len(sz) == 2 and sz[0].isdigit() and sz[1].isdigit():
                            w_i, h_i = int(sz[0]), int(sz[1])
                            if w_i > 0 and h_i > 0:
                                size = (w_i, h_i)
        elif head == "use" and len(parts) >= 2:
            cur_seq = parts[1]
            cur_clip = None
            if active_seq is None:
                active_seq = cur_seq
        elif head == "track":
            cur_clip = None
            track_enabled = "enabled=false" not in parts[1:]
        elif head == "clip" and len(parts) >= 2:
            cur_clip = None
            if not _in_target_seq():
                continue
            cid = parts[1]
            gen_base: str | None = None
            at_s = 0.0
            dur_s = 0.0
            for tok in parts[2:]:
                if tok.startswith("gen="):
                    gen_base = _unquote_kerf(tok[4:]).split("@", 1)[0]
                elif tok.startswith("at="):
                    parsed_t = _parse_time_secs(_unquote_kerf(tok[3:]), rate)
                    if parsed_t is not None:
                        at_s = parsed_t
                elif tok.startswith("dur="):
                    parsed_d = _parse_time_secs(_unquote_kerf(tok[4:]), rate)
                    if parsed_d is not None:
                        dur_s = parsed_d
            max_end_s = max(max_end_s, at_s + dur_s)
            entry = _ensure_clip(cid, gen=gen_base, is_full=True)
            entry["at_s"] = at_s
            entry["dur_s"] = dur_s
            entry["track_enabled"] = track_enabled
            _apply_kv_tokens(entry, parts[2:], skip_meta=True)
            cur_clip = cid
        elif head == "overwrite" and len(parts) >= 2:
            cur_clip = None
            if not _in_target_seq():
                continue
            cid_opt: str | None = None
            gen_base = None
            for tok in parts[1:]:
                if tok.startswith("as="):
                    cid_opt = _unquote_kerf(tok[3:])
                elif tok.startswith("gen="):
                    gen_base = _unquote_kerf(tok[4:]).split("@", 1)[0]
            if cid_opt:
                entry = _ensure_clip(cid_opt, gen=gen_base, is_full=True)
                _apply_kv_tokens(entry, parts[1:], skip_meta=True)
                cur_clip = cid_opt
        elif head == "set" and len(parts) >= 2:
            if not _in_target_seq():
                continue
            if "=" not in parts[1]:
                # Top-level edit syntax: `set <clip_id> k=v ...`
                target_id = parts[1]
                entry = _ensure_clip(target_id, is_full=False)
                _apply_kv_tokens(entry, parts[2:])
            elif cur_clip is not None and cur_clip in clips:
                # Indented clip-block syntax: `set k=v ...`
                _apply_kv_tokens(clips[cur_clip], parts[1:])
        elif head in ("transition", "media", "retired", "project", "kerf"):
            cur_clip = None

    return {
        "rate": rate,
        "size": size,
        "duration_s": max_end_s,
        "clips": clips,
        "clip_order": clip_order,
    }


@dataclass
class MotionSegmentation:
    """The motion layers `kerf world segment` found in a video: which of its pixels move together.

    `labels[frame, y, x]` is the layer a pixel of a sampled frame belongs to: 0 for the background,
    1 and up for each flat thing that moves another way, and 255 for a pixel no layer accounts for
    (something that moves and is not flat, or that has no detail to follow). `layers` describes
    each as the command prints it: `index`, `kind` (`background`, `plane` or `residual`),
    `area_mean`, `inliers`, `gric`, `homographies_to_ref` (9 numbers a frame, row by row, from that
    frame's pixels to those of frame `ref_frame`) and `bboxes`.
    """

    labels: Any
    layers: list[dict[str, Any]]
    frame_times_secs: list[float]
    fps: float
    ref_frame: int
    mode: str
    label_paths: list[str] = field(default_factory=list)

    def mask(self, layer: int, frame: int) -> Any:
        """The pixels of sampled frame `frame` that are layer `layer`'s, as a boolean picture."""
        return self.labels[frame] == layer


def segment_video(
    video_path: str | Path,
    *,
    max_frames: int = 12,
    max_layers: int = 3,
    out_dir: str | Path | None = None,
    kerf_bin: str | None = None,
    work_width: int = 384,
    start_s: float | None = None,
    end_s: float | None = None,
) -> MotionSegmentation:
    """Split a video into motion layers with `kerf world segment`.

    `max_frames` frames (3 to 24) are sampled evenly from `start_s` to `end_s`, the whole video
    by default, and read `work_width` pixels wide at most; up to `max_layers` layers are looked
    for, the background among them. The label maps are kept as `labels_0000.u8` and on in
    `out_dir` when one is given, and their paths are then in `label_paths`.

    Raises `FileNotFoundError` when the video or the `kerf` binary is missing and `RuntimeError`
    when the command fails. A thing of one color all over that moves less than its own length
    while the frames are sampled is not told from the background behind it.
    """
    _require_numpy()
    vp = Path(video_path).resolve()
    if not vp.is_file():
        raise FileNotFoundError(f"video not found: {vp}")
    binary = _spoken_for(kerf_bin) if kerf_bin else _find_kerf_bin()
    with tempfile.TemporaryDirectory(prefix="kerf_segment_") as scratch:
        folder = Path(out_dir).resolve() if out_dir is not None else Path(scratch)
        cmd = [
            binary, "world", "segment", str(vp),
            "--max-frames", str(int(max_frames)),
            "--max-layers", str(int(max_layers)),
            "--work-width", str(int(work_width)),
            "--out-dir", str(folder),
        ]
        if start_s is not None:
            cmd += ["--from", repr(float(start_s))]
        if end_s is not None:
            cmd += ["--to", repr(float(end_s))]
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"`kerf world segment` failed ({proc.returncode}): {proc.stderr.strip()}")
        report = json.loads(proc.stdout)
        width, height = int(report["width"]), int(report["height"])
        labels = np.stack(
            [np.fromfile(path, dtype=np.uint8).reshape(height, width) for path in report["label_paths"]]
        )
    return MotionSegmentation(
        labels=labels,
        layers=list(report["layers"]),
        frame_times_secs=[float(t) for t in report["frame_times_secs"]],
        fps=float(report["fps"]),
        ref_frame=int(report["ref_frame"]),
        mode=str(report["mode"]),
        label_paths=[str(path) for path in report["label_paths"]] if out_dir is not None else [],
    )


_NEARER_THAN_BEHIND = 0.93
"""How much nearer its camera a layer is put than what it covers, where nothing measures the
gap: far enough that its back, 0.06 frame heights deep by default at the resting distance of
1.37, clears what is behind it."""

_MOST_COMPARED = 7
"""How many other frames a frame is compared with for its depth."""

_TRAVEL_FOR_DEPTH = 0.01 * KERF_REST_DIST
"""How far a camera has to travel over the sampled frames, in frame heights, before the frames
are asked for depth: a hundredth of the distance its resting frame is seen from, under which
nothing nearer than far away slides a pixel."""


def _camera_travel(keys: Sequence[CameraKey], aspect: float) -> float:
    """The farthest any of the cameras is from the first, in frame heights. A key's `x` is in
    frame widths, which `aspect` turns into heights."""
    first = keys[0]
    return max(
        math.dist((key.x * aspect, key.y, key.z), (first.x * aspect, first.y, first.z)) for key in keys
    )


def _moves_on_its_own(shares: Sequence[float]) -> bool:
    """Whether what a plane sweep could match at no depth, as a share of each frame, is
    something moving. The first and last frames have every other frame to one side of them,
    so what a near thing hides there is matched in none and reads as moved; what moves on its
    own does so in most frames. Fewer than half is the camera's travel, not a mover."""
    return 2 * sum(share > 0.005 for share in shares) > len(shares)


def _swept_depths(
    frames: Sequence[Any],
    keys: Sequence[CameraKey],
    aspect: float,
    *,
    work_width: int = 160,
    steps: int = 48,
) -> list[tuple[Any, Any, Any]]:
    """Each frame's depth as the other frames bear it out, for cameras that are known and travel:
    a plane sweep (Collins 1996). For every frame, `(depth, known, moved)` at the frame's size:
    `depth` ahead of its camera in frame heights, `known` where the picture has detail enough
    for the frames to tell one depth from another, and `moved` where they agree at no depth,
    which is what moves on its own or is hidden in the other frames.

    A plane facing the frame's camera is tried at `steps` depths, even in `1/depth` from far
    (6 resting distances) to near (0.3). At each the other frames are carried onto it and compared;
    the nearer half of them is what counts (Kang and Szeliski 2001), so that a pixel hidden in
    some frames is still matched in the others, over a 5 by 5 window. The frames are compared
    with their longer side `work_width` pixels: the depth sheet they become is coarser than that.
    """
    height, width = frames[0].shape[:2]
    # The longer side is `work_width`: an upright picture is not compared at more pixels.
    shrink = min(1.0, float(work_width) / max(width, height))
    work_w = max(16, round(width * shrink))
    work_h = max(9, round(height * shrink))
    small = [
        np.asarray(Image.fromarray(frame).resize((work_w, work_h), Image.BILINEAR), dtype=np.uint8)
        for frame in frames
    ]
    inverse = np.linspace(1.0 / (6.0 * KERF_REST_DIST), 1.0 / (0.3 * KERF_REST_DIST), steps)
    count = len(frames)
    out = []
    for i in range(count):
        mine = small[i].astype(np.float32)
        cost = np.empty((steps, work_h, work_w), dtype=np.float32)
        # At most `_MOST_COMPARED` of the other frames, evenly from all of them: more add
        # little that these do not show, and the work grows with each.
        others = [j for j in range(count) if j != i]
        others = [others[at] for at in _even_frames(len(others), min(_MOST_COMPARED, len(others)))]
        half = max(1, (len(others) + 1) // 2)
        for step, per_depth in enumerate(inverse):
            errors = []
            for j in others:
                sx, sy, seen = _projective_warp_coords(keys[i], keys[j], work_w, work_h, aspect, 1.0 / per_depth)
                carried = _bilinear_sample_rgb_border_replicate(small[j], sx, sy).astype(np.float32)
                error = np.abs(carried - mine).mean(axis=-1)
                error[~seen] = np.inf
                errors.append(error)
            nearest = np.sort(np.stack(errors), axis=0)[:half]
            agreed = np.isfinite(nearest)
            total = np.where(agreed, nearest, 0.0).sum(axis=0)
            cost[step] = np.where(agreed.any(axis=0), total / np.maximum(agreed.sum(axis=0), 1), 255.0)
        padded = np.pad(cost, ((0, 0), (2, 2), (2, 2)), mode="edge")
        summed = np.pad(np.cumsum(np.cumsum(padded, axis=1), axis=2), ((0, 0), (1, 0), (1, 0)))
        window = (summed[:, 5:, 5:] - summed[:, :-5, 5:] - summed[:, 5:, :-5] + summed[:, :-5, :-5]) / 25.0
        best = window.min(axis=0)
        depth = (1.0 / inverse[window.argmin(axis=0)]).astype(np.float32)
        # Levels of 0..255: detail enough that the depths differ by more than the picture's
        # noise, and a best match still worse than a moving edge blurs to.
        known = (window.max(axis=0) - best) > 4.0
        # A pixel no other frame shows at any depth (254 and up) is unseen, not moving.
        moved = (best > 24.0) & (best < 254.0)

        def full(picture: Any, how: int) -> Any:
            return np.asarray(Image.fromarray(picture).resize((width, height), how))

        out.append(
            (
                full(depth, Image.BILINEAR).astype(np.float32),
                full(known.astype(np.uint8) * 255, Image.NEAREST) > 0,
                # Spread a little past where it was found: a mover's own edge is part of it.
                full(moved.astype(np.uint8) * 255, Image.BILINEAR) > 48,
            )
        )
    return out


def _runs_off(mask: Any) -> bool:
    """Whether a mask reaches the edge of its frame, so that the frame may show only part of it."""
    return bool(mask[0].any() or mask[-1].any() or mask[:, 0].any() or mask[:, -1].any())


def _whole_centroids(centroids: Sequence[Any], masks: Sequence[Any], times: Sequence[float]) -> list[Any]:
    """A layer's centre in each frame, with the frames that cut it off at the frame's edge put
    right. The middle of the part still in the frame is not the middle of the thing, so where
    two frames or more show all of it, its centre in a frame that does not is carried on in a
    straight line from the two such frames nearest in time."""
    whole = [
        index for index, (centre, mask) in enumerate(zip(centroids, masks))
        if centre is not None and not _runs_off(mask)
    ]
    if len(whole) < 2:
        return list(centroids)
    # Cut off, not merely touching the edge: it shows a good deal less than the whole frames do.
    usual = float(np.median([np.count_nonzero(masks[index]) for index in whole]))
    out = list(centroids)
    for index, centre in enumerate(centroids):
        if index in whole or centre is None or np.count_nonzero(masks[index]) > 0.85 * usual:
            continue
        a, b = sorted(whole, key=lambda other: abs(times[other] - times[index]))[:2]
        span = times[b] - times[a]
        if abs(span) < 1e-9:
            continue
        along = (times[index] - times[a]) / span
        out[index] = tuple(centroids[a][k] + along * (centroids[b][k] - centroids[a][k]) for k in range(3))
    return out


def _fullest_frame(masks: Sequence[Any], preferred: int) -> int:
    """The frame whose mask shows the most of a layer: one that does not run off the frame's
    edge before one that does, then the largest, then `preferred`. -1 when no frame shows any."""
    best, best_key = -1, None
    for index, mask in enumerate(masks):
        area = int(np.count_nonzero(mask))
        if area == 0:
            continue
        key = (not _runs_off(mask), area, index == preferred)
        if best_key is None or key > best_key:
            best, best_key = index, key
    return best


def _even_frames(in_video: int, count: int) -> list[int]:
    """`count` frames of a video of `in_video`, by number, from its first to its last and as
    evenly between as whole frames allow: the frames `kerf world segment` reads for the same
    count over the same span."""
    if count <= 1 or in_video <= 1:
        return [0]
    last = in_video - 1
    return [(last * k + (count - 1) // 2) // (count - 1) for k in range(count)]


_MOST_LAYER_FRAMES = 24
"""The most frames `kerf world segment` reads at once."""


def _frames_to_read(in_video: int, count: int) -> list[int]:
    """`count` frames of a video of `in_video`, by number, from its first to its last: taken
    evenly from among the frames the motion layers are found on (`_even_frames` of up to
    `_MOST_LAYER_FRAMES`), so that every frame read has its layers, found with the frames
    between to go by."""
    dense = _even_frames(in_video, min(_MOST_LAYER_FRAMES, in_video))
    if count > len(dense):
        # More than the layers are found on: these have none, and are spread as they are.
        return _even_frames(in_video, min(count, in_video))
    return [dense[at] for at in _even_frames(len(dense), count)]


def _moving_masks_from_layers(video: Path, frames: Sequence[Any], fps: float, indices: Sequence[int], in_video: int) -> list[Any] | None:
    """For frames number `indices` of `video` (`_frames_to_read`), which pixels of each are not
    the background's, by `kerf world segment`: the layers it finds hold under a moving camera
    too. None when it cannot be asked or its frames do not line up with these."""
    dense = _even_frames(in_video, min(_MOST_LAYER_FRAMES, in_video))
    if len(frames) != len(indices) or len(dense) < 3 or not set(indices) <= set(dense):
        return None
    try:
        found = segment_video(video, max_frames=len(dense), start_s=dense[0] / fps, end_s=dense[-1] / fps)
    except _contract.ContractMismatch:
        raise
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError):
        return None
    if [round(t * fps) for t in found.frame_times_secs] != dense:
        return None
    at = [dense.index(index) for index in indices]
    height, width = frames[0].shape[:2]
    rows = np.arange(height) * found.labels.shape[1] // height
    cols = np.arange(width) * found.labels.shape[2] // width
    return [found.labels[index][rows][:, cols] != 0 for index in at]



def _sample_track_report_at_times(
    track_report: dict[str, Any],
    times: Sequence[float],
    *,
    aspect: float,
) -> list[CameraKey]:
    """Interpolate a single- or multi-shot `CameraTrackResult` / MCP `trackCamera` report at `times`."""
    payload: dict[str, Any] = track_report
    for env_key in ("trackCamera", "track_camera"):
        inner = track_report.get(env_key)
        if isinstance(inner, dict):
            payload = inner
            break
    shots = payload.get("shots")
    if isinstance(shots, list) and len(shots) >= 2:
        shot_spans: list[tuple[float, float, WorldCamera]] = []
        for si, s in enumerate(shots):
            if not isinstance(s, dict):
                continue
            cam_s = WorldCamera.from_track_camera(payload, shot_index=si, aspect=aspect)
            ks = cam_s.keys
            s_start = float(s.get("start_secs", s.get("startSecs", ks[0].t)))
            s_end = float(s.get("end_secs", s.get("endSecs", ks[-1].t)))
            shot_spans.append((s_start, s_end, cam_s))
        if shot_spans:
            out: list[CameraKey] = []
            for t_s in times:
                chosen = shot_spans[0][2]
                best_dist = float("inf")
                for s_start, s_end, cam_s in shot_spans:
                    if s_start - 1e-6 <= t_s <= s_end + 1e-6:
                        chosen = cam_s
                        best_dist = 0.0
                        break
                    dist = (s_start - t_s) if t_s < s_start else (t_s - s_end)
                    if dist < best_dist:
                        best_dist = dist
                        chosen = cam_s
                ck = chosen.at(t_s)
                out.append(CameraKey(
                    t=float(t_s), x=ck.x, y=ck.y, z=ck.z,
                    pan=ck.pan, tilt=ck.tilt, roll=ck.roll, fov=ck.fov,
                ))
            return out

    cam = WorldCamera.from_track_camera(track_report, shot_index=0, aspect=aspect)
    out = []
    for t_s in times:
        ck = cam.at(t_s)
        out.append(CameraKey(
            t=float(t_s), x=ck.x, y=ck.y, z=ck.z,
            pan=ck.pan, tilt=ck.tilt, roll=ck.roll, fov=ck.fov,
        ))
    return out


def _bilinear_sample_rgb_border_replicate(
    frame: np.ndarray,
    sx: np.ndarray,
    sy: np.ndarray,
) -> np.ndarray:
    """Bilinearly sample `(H, W, 3)` uint8 image with border-replicated edge clamping (no wrap)."""
    h, w, _ = frame.shape
    cx = np.clip(sx, 0.0, float(max(0, w - 1)))
    cy = np.clip(sy, 0.0, float(max(0, h - 1)))
    x0 = np.floor(cx).astype(np.int32)
    y0 = np.floor(cy).astype(np.int32)
    x1 = np.minimum(x0 + 1, max(0, w - 1))
    y1 = np.minimum(y0 + 1, max(0, h - 1))
    wx = (cx - x0)[..., None].astype(np.float32)
    wy = (cy - y0)[..., None].astype(np.float32)
    f32 = frame.astype(np.float32)
    top = f32[y0, x0] * (1.0 - wx) + f32[y0, x1] * wx
    bot = f32[y1, x0] * (1.0 - wx) + f32[y1, x1] * wx
    return np.clip(np.rint(top * (1.0 - wy) + bot * wy), 0.0, 255.0).astype(np.uint8)


def _shift_frame_border_replicate(
    frame: np.ndarray,
    shift_x: float,
    shift_y: float,
) -> tuple[np.ndarray, np.ndarray]:
    """Translate `frame` by `(shift_x, shift_y)` pixels using border replication (never `np.roll`)."""
    h, w, _ = frame.shape
    xs = (np.arange(w, dtype=np.float64) - float(shift_x))[None, :]
    ys = (np.arange(h, dtype=np.float64) - float(shift_y))[:, None]
    in_fov = (xs >= 0.0) & (xs <= max(0, w - 1)) & (ys >= 0.0) & (ys <= max(0, h - 1))
    sx = np.broadcast_to(xs, (h, w))
    sy = np.broadcast_to(ys, (h, w))
    return _bilinear_sample_rgb_border_replicate(frame, sx, sy), np.broadcast_to(in_fov, (h, w)).copy()


def _projective_warp_coords(
    dst_cam: CameraKey,
    src_cam: CameraKey,
    w: int,
    h: int,
    aspect: float,
    ref_depth: float,
) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Compute source pixel `(sx, sy)` and `in_fov` mask mapping `dst_cam` pixels through `ref_depth` into `src_cam`."""
    u = ((np.arange(w, dtype=np.float64) + 0.5) / max(1, w))[None, :]
    v = ((np.arange(h, dtype=np.float64) + 0.5) / max(1, h))[:, None]
    e0, r0, d0, f0, foc0 = dst_cam.basis(aspect)
    rx = ((u - 0.5) * aspect) / max(foc0, 1e-9)
    ry = (v - 0.5) / max(foc0, 1e-9)
    px = e0[0] + ref_depth * (f0[0] + rx * r0[0] + ry * d0[0])
    py = e0[1] + ref_depth * (f0[1] + rx * r0[1] + ry * d0[1])
    pz = e0[2] + ref_depth * (f0[2] + rx * r0[2] + ry * d0[2])

    e1, r1, d1, f1, foc1 = src_cam.basis(aspect)
    dx = px - e1[0]
    dy = py - e1[1]
    dz = pz - e1[2]
    ahead = dx * f1[0] + dy * f1[1] + dz * f1[2]
    valid_z = ahead > 1e-6
    inv_a = 1.0 / np.where(valid_z, ahead, 1.0)
    u1 = 0.5 + (foc1 / max(aspect, 1e-9)) * (dx * r1[0] + dy * r1[1] + dz * r1[2]) * inv_a
    v1 = 0.5 + foc1 * (dx * d1[0] + dy * d1[1] + dz * d1[2]) * inv_a
    in_fov = valid_z & (u1 >= 0.0) & (u1 <= 1.0) & (v1 >= 0.0) & (v1 <= 1.0)
    sx = np.where(valid_z, u1 * w - 0.5, 0.0)
    sy = np.where(valid_z, v1 * h - 0.5, 0.0)
    return sx, sy, in_fov


def _warp_frame_to_ref(
    frame: np.ndarray,
    src_cam: CameraKey,
    ref_cam: CameraKey,
    aspect: float,
    *,
    ref_depth: float = KERF_REST_DIST,
) -> tuple[np.ndarray, np.ndarray]:
    """Warp `frame` (taken by `src_cam`) into `ref_cam` view with border-replicated clamping."""
    h, w, _ = frame.shape
    if (
        abs(src_cam.x - ref_cam.x) < 1e-7
        and abs(src_cam.y - ref_cam.y) < 1e-7
        and abs(src_cam.z - ref_cam.z) < 1e-7
        and abs(src_cam.pan - ref_cam.pan) < 1e-6
        and abs(src_cam.tilt - ref_cam.tilt) < 1e-6
        and abs(src_cam.roll - ref_cam.roll) < 1e-6
        and abs(src_cam.fov - ref_cam.fov) < 1e-6
    ):
        return frame, np.ones((h, w), dtype=bool)
    sx, sy, in_fov = _projective_warp_coords(ref_cam, src_cam, w, h, aspect, ref_depth)
    return _bilinear_sample_rgb_border_replicate(frame, sx, sy), in_fov


def _warp_mask_to_cam(
    mask_ref: np.ndarray,
    ref_cam: CameraKey,
    dst_cam: CameraKey,
    aspect: float,
    *,
    ref_depth: float = KERF_REST_DIST,
) -> np.ndarray:
    """Warp a boolean foreground mask from `ref_cam` back into `dst_cam` pixel coordinates."""
    h, w = mask_ref.shape
    if (
        abs(dst_cam.x - ref_cam.x) < 1e-7
        and abs(dst_cam.y - ref_cam.y) < 1e-7
        and abs(dst_cam.z - ref_cam.z) < 1e-7
        and abs(dst_cam.pan - ref_cam.pan) < 1e-6
        and abs(dst_cam.tilt - ref_cam.tilt) < 1e-6
        and abs(dst_cam.roll - ref_cam.roll) < 1e-6
        and abs(dst_cam.fov - ref_cam.fov) < 1e-6
    ):
        return mask_ref
    sx, sy, in_fov = _projective_warp_coords(dst_cam, ref_cam, w, h, aspect, ref_depth)
    ix = np.clip(np.rint(sx).astype(np.int32), 0, max(0, w - 1))
    iy = np.clip(np.rint(sy).astype(np.int32), 0, max(0, h - 1))
    return mask_ref[iy, ix] & in_fov


def _fit_inverse_depth_plane(inv_depth: np.ndarray, valid: np.ndarray) -> tuple[float, float]:
    """Fit `inv_depth(u, v) = a*u + b*v + c` in pixel-center UV via border-weighted centered OLS."""
    h, w = inv_depth.shape
    if h < 1 or w < 1 or int(np.count_nonzero(valid)) < 3:
        return (0.0, 0.0)
    step_y = max(1, h // 48)
    step_x = max(1, w // 48)
    sample_mask = np.zeros((h, w), dtype=bool)
    sample_mask[::step_y, ::step_x] = True
    # Always include the outer border ring (slightly higher weight) so wings stay anchored on edges.
    border_mask = np.zeros((h, w), dtype=bool)
    bx = max(1, w // 16)
    by = max(1, h // 16)
    border_mask[:by, ::max(1, step_x // 2)] = True
    border_mask[max(0, h - by) :, ::max(1, step_x // 2)] = True
    border_mask[::max(1, step_y // 2), :bx] = True
    border_mask[::max(1, step_y // 2), max(0, w - bx) :] = True
    sel = (sample_mask | border_mask) & valid
    ys, xs = np.nonzero(sel)
    if len(xs) < 3:
        ys, xs = np.nonzero(valid)
        if len(xs) < 3:
            return (0.0, 0.0)
    du = (xs.astype(np.float64) + 0.5) / w - 0.5
    dv = (ys.astype(np.float64) + 0.5) / h - 0.5
    vals = inv_depth[ys, xs].astype(np.float64)
    sw = np.where(border_mask[ys, xs], math.sqrt(2.0), 1.0)
    A = np.stack([du * sw, dv * sw, sw], axis=1)
    b_vec = vals * sw
    coef, _, _, _ = np.linalg.lstsq(A, b_vec, rcond=1e-12)
    a_val = float(coef[0]) if w >= 2 else 0.0
    b_val = float(coef[1]) if h >= 2 else 0.0
    if not (math.isfinite(a_val) and math.isfinite(b_val)):
        return (0.0, 0.0)
    return (a_val, b_val)


# ---------------------------------------------------------------------------
# Geometry & Baking Internals (Rust `kerf world bake` accelerator + NumPy fallback)
# ---------------------------------------------------------------------------


def _linear_rgb_to_hex(rgb: Sequence[float]) -> str:
    vals: list[int] = []
    for c in rgb[:3]:
        lin = max(0.0, min(1.0, float(c)))
        s = lin * 12.92 if lin <= 0.0031308 else 1.055 * (lin ** (1.0 / 2.4)) - 0.055
        vals.append(max(0, min(255, int(round(s * 255.0)))))
    return f"#{vals[0]:02x}{vals[1]:02x}{vals[2]:02x}"


def _coerce_mask(mask: Any, h: int, w: int) -> np.ndarray:
    arr = np.asarray(mask)
    if arr.ndim == 3:
        arr = arr[..., 0]
    m = arr > 0
    if m.shape != (h, w):
        m = _resample_f32_bilinear(m.astype(np.float32), h, w) >= 0.5
    return m.astype(bool)


def _erode_mask_u8(valid: np.ndarray, radius: int = 1) -> np.ndarray:
    """Erode a boolean validity mask by `radius` pixels (prevents foreground fringe bleed onto bg)."""
    cur = valid.astype(bool)
    for _ in range(max(0, radius)):
        p = np.pad(cur, 1, mode="edge")
        cur = (
            p[:-2, :-2] & p[:-2, 1:-1] & p[:-2, 2:]
            & p[1:-1, :-2] & p[1:-1, 1:-1] & p[1:-1, 2:]
            & p[2:, :-2] & p[2:, 1:-1] & p[2:, 2:]
        )
    return (cur.astype(np.uint8) * 255)


_INPAINT_CELLS = 2400
"""Most cells in the coarse grid `_inpaint_depth_harmonic` solves its trend on."""

_INPAINT_SMOOTHING = 30.0
"""How strongly that trend is held smooth against following each cell's mean."""


def _difference_gram(n: int, order: int) -> np.ndarray:
    """`DᵀD` for the `order`-th difference `D` of `n` samples in a row; zero when `n <= order`."""
    d = np.eye(n)
    for _ in range(order):
        d = d[1:] - d[:-1]
    return d.T @ d


def _smoothing_spline(mean: np.ndarray, weight: np.ndarray, order: int) -> np.ndarray:
    """The grid `u` that minimises `Σ weight·(u − mean)² + λ·|Dᵏu|²`, `k = order`: a thin-plate
    smoothing spline of that order with nothing imposed at the grid's edge. `|Dᵏu|²` sums the
    squares of every `k`-th difference that fits in the grid, the mixed ones with their binomial
    weights, so a polynomial below degree `k` costs nothing and is what the grid follows where
    `weight` is zero: flat for `k = 1`, a plane for `k = 2`, a quadric for `k = 3`.

    The system is banded by grid row, so it is solved a row at a time (block `LDLᵀ`) in a few
    milliseconds where a dense solve of the same unknowns takes hundreds."""
    rows, cols = weight.shape
    if cols > rows:
        return _smoothing_spline(mean.T, weight.T, order).T
    along = [_difference_gram(cols, k) for k in range(order + 1)]
    down = [_difference_gram(rows, k) for k in range(order + 1)]
    # band[i][a] couples row i + a to row i.
    band = []
    for i in range(rows):
        row = [
            _INPAINT_SMOOTHING
            * sum(math.comb(order, k) * down[k][i + a, i] * along[order - k] for k in range(order + 1))
            for a in range(min(order, rows - 1 - i) + 1)
        ]
        row[0] = row[0] + np.diag(weight[i] + 1e-12)
        band.append(row)
    z = [weight[i] * mean[i] for i in range(rows)]
    back = []
    for i in range(rows):
        below = band[i][1:]
        # Only the lower half of the system is kept, so the pivot's two halves must agree: left
        # to drift apart by rounding, the difference doubles with every row.
        pivot = 0.5 * (band[i][0] + band[i][0].T)
        solved = np.linalg.solve(pivot, np.column_stack([b.T for b in below] + [z[i]]))
        z[i] = solved[:, -1]
        steps = [solved[:, a * cols : (a + 1) * cols] for a in range(len(below))]
        back.append(steps)
        for a, step in enumerate(steps, start=1):
            z[i + a] = z[i + a] - below[a - 1] @ z[i]
            for c in range(a, len(below) + 1):
                band[i + a][c - a] = band[i + a][c - a] - below[c - 1] @ step
    for i in range(rows - 2, -1, -1):
        for a, step in enumerate(back[i], start=1):
            z[i] = z[i] - step @ z[i + a]
    return np.stack(z)


def _fixes_polynomial(cells: np.ndarray, degree: int) -> bool:
    """Whether values at `cells` settle every polynomial of `degree` in the two grid coordinates."""
    ys, xs = np.nonzero(cells)
    y = ys / max(cells.shape[0] - 1, 1) * 2.0 - 1.0
    x = xs / max(cells.shape[1] - 1, 1) * 2.0 - 1.0
    terms = [x**i * y**j for i in range(degree + 1) for j in range(degree + 1 - i)]
    if len(ys) < len(terms):
        return False
    sizes = np.linalg.svd(np.stack(terms, axis=1), compute_uv=False)
    return bool(sizes[-1] > 1e-6 * sizes[0])


def _grown(cells: np.ndarray) -> np.ndarray:
    """`cells` and every cell that touches one, corners included."""
    rows, cols = cells.shape
    p = np.pad(cells, 1)
    out = cells.copy()
    for dy in range(3):
        for dx in range(3):
            out |= p[dy : dy + rows, dx : dx + cols]
    return out


def _inverse_depth_trend(inv_d: np.ndarray, valid: np.ndarray) -> np.ndarray:
    """A smooth field over the whole picture that follows the valid inverse depth at the scale of
    a coarse grid and carries on across the holes: a smoothing spline through the means of the
    grid cells that are valid throughout, read back at every pixel.

    The spline's order is chosen by what the data bears out. Order 2 carries a plane into a hole
    and order 3 a curved surface, which is far closer behind a curved wall and far worse behind a
    noisy flat one, where it follows curvature that is only noise. So both are first fitted with
    the data nearest the holes left out, as wide a band of it as the holes are deep, and order 3
    is used only where it foretold that band better. Data that fixes no plane gets order 1."""
    h, w = inv_d.shape
    s = max(1, int(math.ceil(math.sqrt(h * w / _INPAINT_CELLS))))
    rows, cols = int(math.ceil(h / s)), int(math.ceil(w / s))
    spare = ((0, rows * s - h), (0, cols * s - w))
    count = np.pad(valid.astype(np.float64), spare).reshape(rows, s, cols, s).sum(axis=(1, 3))
    total = np.pad(np.where(valid, inv_d, 0.0), spare).reshape(rows, s, cols, s).sum(axis=(1, 3))
    mean = total / np.maximum(count, 1.0)
    # A cell that is partly hole has its mean off its centre, which would tilt the fit, so such
    # cells count only when no cell is whole.
    weight = (count >= s * s - 0.5).astype(np.float64)
    if not weight.any():
        weight = count / float(s * s)
    known = weight > 0.0

    order = 1
    if _fixes_polynomial(known, 1):
        order = 2
        reach, seen = 0, known
        while not seen.all():
            seen = _grown(seen)
            reach += 1
        held, near = np.zeros_like(known), ~known
        for _ in range(reach):
            near = _grown(near)
            if 2 * np.count_nonzero(known & ~near) < np.count_nonzero(known):
                break
            held = known & near
        kept = known & ~held
        if held.any() and _fixes_polynomial(kept, 2):
            missed = [
                float(np.mean((_smoothing_spline(mean, weight * kept, k)[held] - mean[held]) ** 2))
                for k in (2, 3)
            ]
            if missed[1] < missed[0]:
                order = 3
    coarse = _smoothing_spline(mean, weight, order)

    # Bilinear between cell centres, and the same line carried on past the outermost centres.
    yy = (np.arange(h) + 0.5) / s - 0.5
    xx = (np.arange(w) + 0.5) / s - 0.5
    y0 = np.clip(np.floor(yy).astype(int), 0, max(rows - 2, 0))
    x0 = np.clip(np.floor(xx).astype(int), 0, max(cols - 2, 0))
    y1 = np.minimum(y0 + 1, rows - 1)
    x1 = np.minimum(x0 + 1, cols - 1)
    fy = (yy - y0)[:, None]
    fx = (xx - x0)[None, :]
    top = coarse[y0]
    bottom = coarse[y1]
    return (1.0 - fy) * ((1.0 - fx) * top[:, x0] + fx * top[:, x1]) + fy * (
        (1.0 - fx) * bottom[:, x0] + fx * bottom[:, x1]
    )


def _inpaint_depth_harmonic(depth: np.ndarray, valid: np.ndarray, iters: int = 40) -> np.ndarray:
    """Fill the pixels of `depth` that `valid` leaves out, in inverse depth (`1/d`, which is affine
    on any tilted plane), and return the rest as they came.

    The fill is a smooth trend through the valid pixels (`_inverse_depth_trend`) plus a correction
    that takes up what the valid pixels differ from it by at the hole's edge and dies away inwards:
    `iters` averaging sweeps of that difference from zero, which reach about `sqrt(iters)` pixels
    into the hole. Past the picture's edge each sweep reads the line through the two pixels inside
    it, so a hole that runs off the picture is filled on a slope as well as a hole inside it; a
    repeated edge pixel would flatten it.

    What it cannot know: anything finer than the trend's grid further than the correction
    reaches, and any step in depth inside a hole. The result is held within a quarter of the
    smallest and four times the largest valid inverse depth, since a spline can overshoot."""
    if np.all(valid) or not np.any(valid):
        return depth.copy()
    inv_d = 1.0 / np.maximum(depth.astype(np.float64), 1e-4)
    h, w = inv_d.shape
    hole = ~valid
    lo_inv = float(np.min(inv_d[valid])) * 0.25
    hi_inv = float(np.max(inv_d[valid])) * 4.0
    trend = _inverse_depth_trend(inv_d, valid)

    # The correction with one more pixel all round, swept only over the box the hole lies in.
    p = np.zeros((h + 2, w + 2), dtype=np.float64)
    p[1:-1, 1:-1] = np.where(valid, inv_d - trend, 0.0)
    hy, hx = np.nonzero(hole)
    top, bottom, left, right = int(hy.min()), int(hy.max()) + 1, int(hx.min()), int(hx.max()) + 1
    box = p[top + 1 : bottom + 1, left + 1 : right + 1]
    in_box = hole[top:bottom, left:right]
    for _ in range(iters):
        p[0] = 2.0 * p[1] - p[2] if h > 1 else p[1]
        p[-1] = 2.0 * p[-2] - p[-3] if h > 1 else p[-2]
        p[:, 0] = 2.0 * p[:, 1] - p[:, 2] if w > 1 else p[:, 1]
        p[:, -1] = 2.0 * p[:, -2] - p[:, -3] if w > 1 else p[:, -2]
        avg = 0.25 * (
            p[top:bottom, left + 1 : right + 1]
            + p[top + 2 : bottom + 2, left + 1 : right + 1]
            + p[top + 1 : bottom + 1, left:right]
            + p[top + 1 : bottom + 1, left + 2 : right + 2]
        )
        box[in_box] = avg[in_box]
    filled = np.clip(trend[hole] + p[1:-1, 1:-1][hole], lo_inv, hi_inv)
    out = depth.astype(np.float32).copy()
    out[hole] = (1.0 / np.maximum(filled, 1e-6)).astype(np.float32)
    return out


def _masked_3d_centroid(
    depth: np.ndarray,
    mask: np.ndarray,
    cam: CameraKey,
    aspect: float,
) -> Vec3 | None:
    ys, xs = np.nonzero(mask)
    if len(xs) == 0:
        return None
    h, w = depth.shape
    step = max(1, len(xs) // 512)
    xs_s = xs[::step]
    ys_s = ys[::step]
    us = (xs_s.astype(np.float64) + 0.5) / w
    vs = (ys_s.astype(np.float64) + 0.5) / h
    ds = depth[ys_s, xs_s].astype(np.float64)
    eye, right, down, forward, focal = cam.basis(aspect)
    rx = ((us - 0.5) * aspect) / max(focal, 1e-9)
    ry = (vs - 0.5) / max(focal, 1e-9)
    px = eye[0] + ds * (forward[0] + rx * right[0] + ry * down[0])
    py = eye[1] + ds * (forward[1] + rx * right[1] + ry * down[1])
    pz = eye[2] + ds * (forward[2] + rx * right[2] + ry * down[2])
    return (float(np.mean(px)), float(np.mean(py)), float(np.mean(pz)))


def _compute_union_frustum_bounds(
    cam_keys: Sequence[CameraKey],
    depths: Sequence[np.ndarray],
    ref_idx: int,
    aspect: float,
) -> tuple[float, float, float, float]:
    """Expand background shell frustum `(u0, u1, v0, v1)` in `ref_idx` camera space to cover
    panning/tilting/dollying camera frames cleanly across a multi-frame sweep."""
    u0, u1, v0, v1 = 0.0, 1.0, 0.0, 1.0
    if len(cam_keys) <= 1:
        return (u0, u1, v0, v1)
    ref_cam = cam_keys[ref_idx]
    for fi, ck in enumerate(cam_keys):
        if fi == ref_idx:
            continue
        dep = depths[fi]
        h, w = dep.shape
        corners = [
            (0.0, 0.0, float(dep[0, 0])),
            (1.0, 0.0, float(dep[0, w - 1])),
            (0.0, 1.0, float(dep[h - 1, 0])),
            (1.0, 1.0, float(dep[h - 1, w - 1])),
            (0.5, 0.0, float(dep[0, w // 2])),
            (0.5, 1.0, float(dep[h - 1, w // 2])),
            (0.0, 0.5, float(dep[h // 2, 0])),
            (1.0, 0.5, float(dep[h // 2, w - 1])),
        ]
        for cu, cv, cd in corners:
            pw = ck.unproject(cu, cv, cd, aspect)
            proj = ref_cam.project(pw, aspect)
            if proj is not None:
                ru, rv, _ = proj
                u0 = min(u0, ru)
                u1 = max(u1, ru)
                v0 = min(v0, rv)
                v1 = max(v1, rv)
    return (
        max(-0.6, u0),
        min(1.6, u1),
        max(-0.6, v0),
        min(1.6, v1),
    )


def _build_depth_sheet_mesh(
    depth: np.ndarray,
    cam: CameraKey,
    aspect: float,
    *,
    grid_w: int,
    grid_h: int,
    mask: np.ndarray | None = None,
    solid_back: bool = False,
    back_thickness: float = 0.05,
    uv_bounds: tuple[float, float, float, float] | None = None,
) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Unproject a depth map (and optional foreground mask) into exact Kerf metric world coordinates."""
    gw = max(4, int(grid_w))
    gh = max(4, int(grid_h))
    h_img, w_img = depth.shape

    if mask is not None:
        ys, xs = np.nonzero(mask)
        if len(xs) == 0:
            return (np.zeros((0, 3), dtype=np.float64), np.zeros((0, 2), dtype=np.float32), np.zeros((0, 3), dtype=np.uint32))
        x0 = int(xs.min())
        x1 = int(xs.max())
        y0 = int(ys.min())
        y1 = int(ys.max())
        u0, u1 = x0 / w_img, (x1 + 1) / w_img
        v0, v1 = y0 / h_img, (y1 + 1) / h_img
        depth_crop = depth[y0 : y1 + 1, x0 : x1 + 1]
        mask_crop = mask[y0 : y1 + 1, x0 : x1 + 1]
        # Evaluate coverage at cell centers so silhouette edges stay subpixel-tight with zero erosion.
        cell_cov = _resample_f32_bilinear(mask_crop.astype(np.float32), gh, gw)
        cell_active = cell_cov >= 0.45
        if not np.any(cell_active):
            cell_active = cell_cov > 0.0
        m_cov = _resample_f32_bilinear(mask_crop.astype(np.float32), gh + 1, gw + 1)
        m_grid = m_cov >= 0.25
        # Sample depth cleanly inside the mask (nearest-inpaint masked-out corners so silhouette
        # vertices never interpolate background depth onto the foreground object!).
        fg_depth_clean = _inpaint_depth_harmonic(depth_crop, mask_crop, iters=12)
        d_grid = _resample_f32_bilinear(fg_depth_clean.astype(np.float32), gh + 1, gw + 1)
        # Mild EDT back inflation when creating a solid volumetric foreground shell.
        edt_norm = np.zeros((gh + 1, gw + 1), dtype=np.float32)
        if solid_back:
            edt_raw = euclidean_distance_transform(mask_crop)
            edt_g = _resample_f32_bilinear(edt_raw.astype(np.float32), gh + 1, gw + 1) * m_grid.astype(np.float32)
            emax = float(edt_g.max())
            if emax > 1e-6:
                edt_norm = np.sqrt(np.maximum(edt_g, 0.0) / emax).astype(np.float32)
    else:
        u0, u1, v0, v1 = uv_bounds if uv_bounds is not None else (0.0, 1.0, 0.0, 1.0)
        if u0 == 0.0 and u1 == 1.0 and v0 == 0.0 and v1 == 1.0:
            d_grid_f64 = _resample_f32_bilinear(depth.astype(np.float32), gh + 1, gw + 1).astype(np.float64)
        else:
            # Exact projective planar inverse-depth extrapolation outside `[0, 1]^2`:
            # any flat 3D plane satisfies exact affine inverse depth `1/ahead(u, v) = a*u + b*v + c`
            # in normalized camera UV with pixel centers `u = (x + 0.5)/W`, `v = (y + 0.5)/H`.
            # Evaluating `1/d(u, v) = 1/d(u_c, v_c) + a*(u - u_c) + b*(v - v_c)` preserves exact
            # observed depth inside the frustum, keeps C^0 continuity on non-planar scenes, and
            # reproduces any tilted 3D plane across panoramic wings to floating-point precision.
            d_src = np.asarray(depth, dtype=np.float64)
            valid_d = np.isfinite(d_src) & (d_src > 1e-6)
            if np.any(valid_d):
                min_d = float(np.min(d_src[valid_d]))
                max_d = float(np.max(d_src[valid_d]))
                med_d = float(np.median(d_src[valid_d]))
            else:
                min_d = max_d = med_d = float(KERF_REST_DIST)
            d_clean = np.where(valid_d, d_src, med_d)
            inv_src = 1.0 / np.maximum(d_clean, 1e-6)

            a_slope, b_slope = _fit_inverse_depth_plane(inv_src, valid_d)

            us_1d = np.linspace(u0, u1, gw + 1, dtype=np.float64)
            vs_1d = np.linspace(v0, v1, gh + 1, dtype=np.float64)
            u_lo = 0.5 / w_img if w_img >= 2 else 0.5
            u_hi = 1.0 - 0.5 / w_img if w_img >= 2 else 0.5
            v_lo = 0.5 / h_img if h_img >= 2 else 0.5
            v_hi = 1.0 - 0.5 / h_img if h_img >= 2 else 0.5
            uc_1d = np.clip(us_1d, u_lo, u_hi)
            vc_1d = np.clip(vs_1d, v_lo, v_hi)

            fx = np.clip(uc_1d * w_img - 0.5, 0.0, float(max(0, w_img - 1)))
            fy = np.clip(vc_1d * h_img - 0.5, 0.0, float(max(0, h_img - 1)))
            x0s = np.floor(fx).astype(np.int32)
            y0s = np.floor(fy).astype(np.int32)
            x1s = np.minimum(x0s + 1, max(0, w_img - 1))
            y1s = np.minimum(y0s + 1, max(0, h_img - 1))
            wx = (fx - x0s)[None, :]
            wy = (fy - y0s)[:, None]
            top = inv_src[y0s[:, None], x0s[None, :]] * (1.0 - wx) + inv_src[y0s[:, None], x1s[None, :]] * wx
            bot = inv_src[y1s[:, None], x0s[None, :]] * (1.0 - wx) + inv_src[y1s[:, None], x1s[None, :]] * wx
            inv_clamped = top * (1.0 - wy) + bot * wy

            inv_ext = inv_clamped + (a_slope * (us_1d - uc_1d))[None, :] + (b_slope * (vs_1d - vc_1d))[:, None]
            d_min_safe = max(1e-4, 0.25 * min_d)
            d_max_safe = max(d_min_safe * 1.01, 4.0 * max_d)
            inv_ext = np.clip(inv_ext, 1.0 / d_max_safe, 1.0 / d_min_safe)
            d_grid_f64 = 1.0 / inv_ext
        cell_active = np.ones((gh, gw), dtype=bool)
        edt_norm = np.zeros((gh + 1, gw + 1), dtype=np.float32)

    us = np.linspace(u0, u1, gw + 1, dtype=np.float64)[None, :]
    vs = np.linspace(v0, v1, gh + 1, dtype=np.float64)[:, None]
    # Local chart UVs span [0, 1]^2 cleanly so foreground objects use 100% of their atlas resolution!
    lu = np.linspace(0.0, 1.0, gw + 1, dtype=np.float32)[None, :]
    lv = np.linspace(0.0, 1.0, gh + 1, dtype=np.float32)[:, None]

    eye, right, down, forward, focal = cam.basis(aspect)
    rx = ((us - 0.5) * aspect) / max(focal, 1e-9)
    ry = (vs - 0.5) / max(focal, 1e-9)
    dir_x = forward[0] + rx * right[0] + ry * down[0]
    dir_y = forward[1] + rx * right[1] + ry * down[1]
    dir_z = forward[2] + rx * right[2] + ry * down[2]

    d64 = d_grid.astype(np.float64) if mask is not None else d_grid_f64
    px = eye[0] + d64 * dir_x
    py = eye[1] + d64 * dir_y
    pz = eye[2] + d64 * dir_z

    vert_used = np.zeros((gh + 1, gw + 1), dtype=bool)
    vert_used[:-1, :-1] |= cell_active
    vert_used[:-1, 1:] |= cell_active
    vert_used[1:, :-1] |= cell_active
    vert_used[1:, 1:] |= cell_active

    vert_id = np.full((gh + 1, gw + 1), -1, dtype=np.int32)
    used_ys, used_xs = np.nonzero(vert_used)
    n_front = len(used_ys)
    vert_id[used_ys, used_xs] = np.arange(n_front, dtype=np.int32)

    front_pos = np.stack([px[used_ys, used_xs], py[used_ys, used_xs], pz[used_ys, used_xs]], axis=-1)
    front_uv = np.stack([np.broadcast_to(lu, (gh + 1, gw + 1))[used_ys, used_xs], np.broadcast_to(lv, (gh + 1, gw + 1))[used_ys, used_xs]], axis=-1)

    cy, cx = np.nonzero(cell_active)
    a = vert_id[cy, cx]
    b = vert_id[cy, cx + 1]
    c = vert_id[cy + 1, cx]
    d = vert_id[cy + 1, cx + 1]
    # Outward CCW winding facing camera (`-Z` in Kerf, `+Z` in glTF): `(a, c, d)` and `(a, d, b)`.
    front_tris = np.concatenate(
        [np.stack([a, c, d], axis=-1), np.stack([a, d, b], axis=-1)], axis=0
    ).astype(np.uint32)

    if not solid_back or mask is None:
        return (front_pos, front_uv, front_tris)

    # Extrude back surface strictly along camera `forward` (zero perspective flare past the
    # front silhouette!) with smooth EDT pillow inflation so orbiting reveals a solid 3D body.
    # Pack front & back into TWO DISJOINT UV charts ([0.01..0.48] vs [0.52..0.99] in U) with
    # gutter padding so multi-view UV baking observes front & back faces independently without
    # first-writer-wins UV collision!
    thick = float(back_thickness) * (0.12 + 0.88 * edt_norm.astype(np.float64))
    bpx = px + thick * forward[0]
    bpy = py + thick * forward[1]
    bpz = pz + thick * forward[2]
    back_pos = np.stack([bpx[used_ys, used_xs], bpy[used_ys, used_xs], bpz[used_ys, used_xs]], axis=-1)
    front_uv_packed = np.stack(
        [0.01 + front_uv[:, 0] * 0.47, 0.01 + front_uv[:, 1] * 0.98], axis=-1
    )
    back_uv_packed = np.stack(
        [0.52 + front_uv[:, 0] * 0.47, 0.01 + front_uv[:, 1] * 0.98], axis=-1
    )
    back_tris = np.concatenate(
        [np.stack([a + n_front, d + n_front, c + n_front], axis=-1), np.stack([a + n_front, b + n_front, d + n_front], axis=-1)],
        axis=0,
    ).astype(np.uint32)

    # Stitch boundary edges of `cell_active` so front & back form a closed shell.
    rim_tris: list[tuple[int, int, int]] = []
    for y_i, x_i in zip(cy.tolist(), cx.tolist()):
        va = int(vert_id[y_i, x_i])
        vb = int(vert_id[y_i, x_i + 1])
        vc = int(vert_id[y_i + 1, x_i])
        vd = int(vert_id[y_i + 1, x_i + 1])
        if y_i == 0 or not cell_active[y_i - 1, x_i]:
            rim_tris.extend([(va, vb, vb + n_front), (va, vb + n_front, va + n_front)])
        if y_i == gh - 1 or not cell_active[y_i + 1, x_i]:
            rim_tris.extend([(vd, vc, vc + n_front), (vd, vc + n_front, vd + n_front)])
        if x_i == 0 or not cell_active[y_i, x_i - 1]:
            rim_tris.extend([(vc, va, va + n_front), (vc, va + n_front, vc + n_front)])
        if x_i == gw - 1 or not cell_active[y_i, x_i + 1]:
            rim_tris.extend([(vb, vd, vd + n_front), (vb, vd + n_front, vb + n_front)])

    all_pos = np.concatenate([front_pos, back_pos], axis=0)
    all_uv = np.concatenate([front_uv_packed, back_uv_packed], axis=0)
    if rim_tris:
        all_tris = np.concatenate([front_tris, back_tris, np.asarray(rim_tris, dtype=np.uint32)], axis=0)
    else:
        all_tris = np.concatenate([front_tris, back_tris], axis=0)
    return (all_pos, all_uv, all_tris)


def _parse_rust_bake_report(
    report: dict[str, Any],
    *,
    atlas_p: Path,
    spec_p: Path,
    joints_p: Path,
    weights_p: Path,
    n_verts: int,
    aw: int,
    ah: int,
    k_handles: int,
) -> dict[str, Any]:
    atlas_rgb = np.frombuffer(atlas_p.read_bytes(), dtype=np.uint8).reshape((ah, aw, 3)).copy()
    cage_joints = None
    cage_weights = None
    if k_handles > 0 and joints_p.is_file() and weights_p.is_file():
        cage_joints = np.frombuffer(joints_p.read_bytes(), dtype="<u2").reshape((n_verts, 4)).copy()
        cage_weights = np.frombuffer(weights_p.read_bytes(), dtype="<f4").reshape((n_verts, 4)).copy()

    spec_gain = report.get("specular_gain")
    spec_dir = report.get("specular_dir_world")
    spec_exp = report.get("specular_exponent")
    spec_rgb = None
    spec_report_path = report.get("out_specular_rgb_path")
    cand_spec = Path(spec_report_path) if spec_report_path else spec_p
    if (
        spec_gain is not None
        and float(spec_gain) > 0.0
        and cand_spec.is_file()
    ):
        raw_spec = cand_spec.read_bytes()
        if len(raw_spec) == ah * aw * 3:
            spec_rgb = np.frombuffer(raw_spec, dtype=np.uint8).reshape((ah, aw, 3)).copy()

    out: dict[str, Any] = {
        "id": report.get("id"),
        "atlas_rgb": atlas_rgb,
        "mid_world": report["mid_world"],
        "tall_world": report["tall_world"],
        "bbox_min": report["bbox_min"],
        "bbox_max": report["bbox_max"],
        "observed_ratio": report["observed_ratio"],
        "observed_texels": report["observed_texels"],
        "filled_texels": report["filled_texels"],
        "handles": report.get("handles"),
        "cage_joints": cage_joints,
        "cage_weights": cage_weights,
        "light_probe": report.get("light_probe"),
    }
    if spec_gain is not None and float(spec_gain) > 0.0:
        out["specular_gain"] = float(spec_gain)
        if spec_dir is not None:
            out["specular_dir_world"] = [float(v) for v in spec_dir]
        if spec_exp is not None:
            out["specular_exponent"] = float(spec_exp)
        if spec_rgb is not None:
            out["specular_rgb"] = spec_rgb
    return out


def _bake_batch_mesh_atlas_and_cage(
    *,
    rgb_frames: list[np.ndarray],
    camera_keys: list[CameraKey],
    object_jobs: list[dict[str, Any]],
    atlas_size: tuple[int, int],
    use_rust: bool = True,
) -> list[dict[str, Any]]:
    """Bake `[bg_shell, fg_0, fg_1, ...]` in a single `kerf world bake` batch call (shared frames)."""
    if not object_jobs:
        return []
    kerf_bin: str | None = None
    if use_rust:
        try:
            kerf_bin = _find_kerf_bin()
        except (FileNotFoundError, EngineUnavailable):
            kerf_bin = None

    if kerf_bin is not None:
        return _bake_batch_via_rust_cli(
            kerf_bin=kerf_bin,
            rgb_frames=rgb_frames,
            camera_keys=camera_keys,
            object_jobs=object_jobs,
            atlas_size=atlas_size,
        )

    return [
        _bake_numpy_fallback(
            positions_world=job["positions_world"],
            uvs=job["uvs"],
            triangles=job["triangles"],
            rgb_frames=rgb_frames,
            camera_keys=camera_keys,
            valid_masks=job["valid_masks"],
            atlas_size=atlas_size,
            k_handles=int(job.get("k_handles", 0)),
        )
        for job in object_jobs
    ]


def _bake_batch_via_rust_cli(
    *,
    kerf_bin: str,
    rgb_frames: list[np.ndarray],
    camera_keys: list[CameraKey],
    object_jobs: list[dict[str, Any]],
    atlas_size: tuple[int, int],
) -> list[dict[str, Any]]:
    """Write shared `obs_i.rgb` files ONCE and invoke `kerf world bake <batch_spec.json>` ONCE."""
    aw, ah = int(atlas_size[0]), int(atlas_size[1])
    with tempfile.TemporaryDirectory(prefix="kerf_world_batch_bake_") as td:
        tmp = Path(td)
        obs_specs: list[dict[str, Any]] = []
        for fi, (rgb, ck) in enumerate(zip(rgb_frames, camera_keys)):
            h, w, _ = rgb.shape
            rgb_p = tmp / f"obs_{fi}.rgb"
            rgb_p.write_bytes(np.ascontiguousarray(rgb, dtype=np.uint8).tobytes())
            obs_specs.append(
                {
                    "width": int(w),
                    "height": int(h),
                    "rgb_path": str(rgb_p),
                    "camera": ck.to_rust_dict(),
                }
            )

        obj_specs: list[dict[str, Any]] = []
        io_paths: list[tuple[Path, Path, Path, Path, int, int]] = []
        for oi, job in enumerate(object_jobs):
            pos_w = job["positions_world"]
            uvs = job["uvs"]
            tris = job["triangles"]
            vmasks: list[np.ndarray | None] = job["valid_masks"]
            oposes: list[SE3] | None = job.get("object_poses")
            k_handles = int(job.get("k_handles", 0))
            estimate_lighting = bool(job.get("estimate_lighting", False))

            pos_p = tmp / f"obj_{oi}_pos.f64"
            uv_p = tmp / f"obj_{oi}_uv.f32"
            tri_p = tmp / f"obj_{oi}_tri.u32"
            atlas_p = tmp / f"obj_{oi}_atlas.rgb"
            spec_p = tmp / f"obj_{oi}_specular.rgb"
            joints_p = tmp / f"obj_{oi}_joints.u16"
            weights_p = tmp / f"obj_{oi}_weights.f32"
            pos_p.write_bytes(np.ascontiguousarray(pos_w, dtype="<f8").tobytes())
            uv_p.write_bytes(np.ascontiguousarray(uvs, dtype="<f4").tobytes())
            tri_p.write_bytes(np.ascontiguousarray(tris, dtype="<u4").tobytes())

            ospec: dict[str, Any] = {
                "id": str(job.get("id", f"obj_{oi}")),
                "positions_f64_path": str(pos_p),
                "uvs_f32_path": str(uv_p),
                "triangles_u32_path": str(tri_p),
                "atlas_width": aw,
                "atlas_height": ah,
                "out_atlas_rgb_path": str(atlas_p),
                "out_specular_rgb_path": str(spec_p),
                "estimate_lighting": estimate_lighting,
            }
            if any(vm is not None for vm in vmasks):
                mask_paths: list[str | None] = []
                for fi, vm in enumerate(vmasks):
                    if vm is None:
                        mask_paths.append(None)
                    else:
                        mp = tmp / f"obj_{oi}_mask_{fi}.u8"
                        mp.write_bytes(np.ascontiguousarray(vm, dtype=np.uint8).tobytes())
                        mask_paths.append(str(mp))
                ospec["valid_mask_paths"] = mask_paths
            if oposes is not None and any(not p.is_identity() for p in oposes):
                ospec["object_poses"] = [
                    (None if p.is_identity() else p.to_rigid_pose_dict()) for p in oposes
                ]
            if k_handles > 0:
                ospec["k_handles"] = k_handles
                ospec["out_cage_joints_path"] = str(joints_p)
                ospec["out_cage_weights_path"] = str(weights_p)

            obj_specs.append(ospec)
            io_paths.append((atlas_p, spec_p, joints_p, weights_p, len(pos_w), k_handles))

        batch_spec = {"observations": obs_specs, "objects": obj_specs}
        spec_p_json = tmp / "batch_spec.json"
        spec_p_json.write_text(json.dumps(batch_spec), encoding="utf-8")
        proc = subprocess.run(
            [kerf_bin, "world", "bake", str(spec_p_json)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"`kerf world bake` batch failed ({proc.returncode}): {proc.stderr.strip()}")

        batch_report = json.loads(proc.stdout)
        reports = batch_report.get("objects")
        if not isinstance(reports, list) or len(reports) != len(object_jobs):
            raise RuntimeError(
                f"`kerf world bake` batch returned {0 if not isinstance(reports, list) else len(reports)} "
                f"report(s), expected {len(object_jobs)}"
            )
        return [
            _parse_rust_bake_report(
                rep,
                atlas_p=atlas_p,
                spec_p=spec_p,
                joints_p=joints_p,
                weights_p=weights_p,
                n_verts=n_verts,
                aw=aw,
                ah=ah,
                k_handles=k_handles,
            )
            for rep, (atlas_p, spec_p, joints_p, weights_p, n_verts, k_handles) in zip(reports, io_paths)
        ]


def _spatial_handle_tag(d: Sequence[float]) -> str:
    ax, ay, az = abs(d[0]), abs(d[1]), abs(d[2])
    if max(ax, ay, az) < 1e-5:
        return "center"
    if ay >= ax and ay >= az:
        return "top" if d[1] < 0.0 else "bottom"
    if ax >= ay and ax >= az:
        return "left" if d[0] < 0.0 else "right"
    return "front" if d[2] < 0.0 else "back"


def _bake_numpy_fallback(
    *,
    positions_world: np.ndarray,
    uvs: np.ndarray,
    triangles: np.ndarray,
    rgb_frames: list[np.ndarray],
    camera_keys: list[CameraKey],
    valid_masks: list[np.ndarray | None],
    atlas_size: tuple[int, int],
    k_handles: int,
) -> dict[str, Any]:
    """Pure-NumPy fallback when the compiled `kerf` binary is not present on PATH."""
    aw, ah = int(atlas_size[0]), int(atlas_size[1])
    if len(positions_world) == 0:
        return {
            "atlas_rgb": np.zeros((ah, aw, 3), dtype=np.uint8),
            "mid_world": [0.0, 0.0, 0.0],
            "tall_world": 1.0,
            "bbox_min": [0.0, 0.0, 0.0],
            "bbox_max": [0.0, 0.0, 0.0],
            "observed_ratio": 0.0,
            "observed_texels": 0,
            "filled_texels": 0,
            "handles": None,
            "cage_joints": None,
            "cage_weights": None,
            "light_probe": None,
        }
    lo = positions_world.min(axis=0)
    hi = positions_world.max(axis=0)
    mid = 0.5 * (lo + hi)
    size = hi - lo
    tall = float(size[1]) if size[1] > 1e-12 else float(max(size[0], size[2], 1e-6))

    # Pick the first frame with non-empty valid_mask (handles non-frame-0 foregrounds) and for
    # clean-plate backgrounds with holes, fuse valid pixels across frames before filling holes.
    ref_idx = 0
    for fi, vm in enumerate(valid_masks):
        if vm is not None and np.any(vm > 0):
            ref_idx = fi
            break
    src_rgb = rgb_frames[ref_idx].copy()
    vm_ref = valid_masks[ref_idx] if ref_idx < len(valid_masks) else None
    if vm_ref is not None and np.any(vm_ref > 0) and not np.all(vm_ref > 0):
        cov = float((vm_ref > 0).mean())
        if cov > 0.55 and len(rgb_frames) > 1:
            # Background shell with foreground cutout holes: fuse valid pixels from all frames.
            acc = np.zeros(src_rgb.shape, dtype=np.float32)
            cnt = np.zeros(src_rgb.shape[:2], dtype=np.float32)
            for fr, vm in zip(rgb_frames, valid_masks):
                ok = (vm > 0) if vm is not None else np.ones(src_rgb.shape[:2], dtype=bool)
                acc[ok] += fr[ok].astype(np.float32)
                cnt[ok] += 1.0
            valid_any = cnt > 0
            filled = src_rgb.copy()
            filled[valid_any] = np.clip(acc[valid_any] / cnt[valid_any, None], 0, 255).astype(np.uint8)
            if not np.all(valid_any) and np.any(valid_any):
                mean_bg = filled[valid_any].mean(axis=0).astype(np.uint8)
                filled[~valid_any] = mean_bg
            src_rgb = filled
        else:
            ys, xs = np.nonzero(vm_ref > 0)
            if len(xs) > 0:
                src_rgb = src_rgb[int(ys.min()) : int(ys.max()) + 1, int(xs.min()) : int(xs.max()) + 1]
    ref_img = Image.fromarray(src_rgb, mode="RGB").resize((aw, ah), Image.LANCZOS)
    atlas_rgb = np.asarray(ref_img, dtype=np.uint8)

    handles = None
    cage_joints = None
    cage_weights = None
    if k_handles > 0 and len(positions_world) > 0:
        n = len(positions_world)
        k = min(k_handles, n)
        c = positions_world.mean(axis=0)
        h_verts = [int(np.argmax(np.sum((positions_world - c) ** 2, axis=1)))]
        min_d2 = np.sum((positions_world - positions_world[h_verts[0]]) ** 2, axis=1)
        while len(h_verts) < k:
            nv = int(np.argmax(min_d2))
            if min_d2[nv] <= 1e-18 or nv in h_verts:
                break
            h_verts.append(nv)
            min_d2 = np.minimum(min_d2, np.sum((positions_world - positions_world[nv]) ** 2, axis=1))
        d2_all = np.stack([np.sum((positions_world - positions_world[hv]) ** 2, axis=1) for hv in h_verts], axis=1)
        min_row = np.maximum(d2_all.min(axis=1, keepdims=True), 1e-12)
        inv_w = 1.0 / np.maximum(d2_all / min_row, 1.0)
        inv_w /= np.maximum(inv_w.sum(axis=1, keepdims=True), 1e-12)
        order = np.argsort(-inv_w, axis=1)[:, :4]
        top_w = np.take_along_axis(inv_w, order, axis=1)
        top_w /= np.maximum(top_w.sum(axis=1, keepdims=True), 1e-12)
        cage_joints = np.zeros((n, 4), dtype=np.uint16)
        cage_weights = np.zeros((n, 4), dtype=np.float32)
        m_c = order.shape[1]
        cage_joints[:, :m_c] = order.astype(np.uint16)
        cage_weights[:, :m_c] = top_w.astype(np.float32)
        for hi_idx, hv in enumerate(h_verts):
            cage_joints[hv] = [hi_idx, 0, 0, 0]
            cage_weights[hv] = [1.0, 0.0, 0.0, 0.0]
        handles = [
            {
                "index": idx,
                "name": f"handle_{idx}_{_spatial_handle_tag(positions_world[hv] - c)}",
                "vertex_index": hv,
                "anchor_world": [float(v) for v in positions_world[hv]],
            }
            for idx, hv in enumerate(h_verts)
        ]

    return {
        "atlas_rgb": atlas_rgb,
        "mid_world": [float(v) for v in mid],
        "tall_world": tall,
        "bbox_min": [float(v) for v in lo],
        "bbox_max": [float(v) for v in hi],
        "observed_ratio": 1.0,
        "observed_texels": aw * ah,
        "filled_texels": 0,
        "handles": handles,
        "cage_joints": cage_joints,
        "cage_weights": cage_weights,
        "light_probe": None,
    }
