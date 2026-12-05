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

import hashlib
import json
import math
import os
import re
import shutil
import struct
import subprocess
import tempfile
from dataclasses import dataclass, field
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

try:
    import numpy as np
except ImportError:  # pragma: no cover
    np = None  # type: ignore[assignment]

try:
    from PIL import Image
except ImportError:  # pragma: no cover
    Image = None  # type: ignore[assignment]

from .glb import Material, Scene3D, _encode_png_rgb
from .project import Project, _find_kerf_bin, _strip_comment_quote_aware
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
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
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


def _hash_ndarray(hasher: Any, tag: bytes, arr: Any, dtype_str: str) -> None:
    """Feed a numpy array into `hasher` with zero copy when already contiguous in canonical dtype."""
    if arr is None:
        hasher.update(tag)
        hasher.update(b"\x00")
        return
    dt = np.dtype(dtype_str)
    if isinstance(arr, np.ndarray) and arr.dtype == dt and arr.flags.c_contiguous:
        a = arr
    else:
        a = np.ascontiguousarray(arr, dtype=dt)
    hasher.update(tag)
    hasher.update(b"\x01")
    hasher.update(struct.pack("<I", a.ndim))
    for dim in a.shape:
        hasher.update(struct.pack("<Q", int(dim)))
    hasher.update(memoryview(a).cast("B"))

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
    return [
        [sum(a[r][k] * b[k][c] for k in range(3)) for c in range(3)]
        for r in range(3)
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
    # Canonical mesh payload for video-extracted assets so material/cage toggles regenerate `.glb` cleanly.
    _mesh_positions_world: Any = None  # np.ndarray (N, 3) float64
    _mesh_uvs: Any = None  # np.ndarray (N, 2) float32
    _mesh_triangles: Any = None  # np.ndarray (T, 3) uint32
    _atlas_png: bytes | None = None
    _specular_png: bytes | None = None
    _cage_joints: Any = None  # np.ndarray (N, 4) uint16
    _cage_weights: Any = None  # np.ndarray (N, 4) float32
    _glb_dirty: bool = False
    _mesh_saved_hash: str | None = None
    _mesh_saved_path: Path | None = None
    _atlas_saved_hash: str | None = None
    _atlas_saved_path: Path | None = None
    _specular_saved_hash: str | None = None
    _specular_saved_path: Path | None = None
    _atlas_hash_cache: tuple[bytes, str] | None = field(default=None, repr=False, compare=False)
    _specular_hash_cache: tuple[bytes, str] | None = field(default=None, repr=False, compare=False)
    _atlas_stats: dict[str, Any] = field(default_factory=dict)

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

    def _mesh_content_hash(self) -> str | None:
        if self._mesh_positions_world is None or np is None:
            return None
        h = hashlib.sha256()
        _hash_ndarray(h, b"pos", self._mesh_positions_world, "<f8")
        _hash_ndarray(h, b"tri", self._mesh_triangles, "<u4")
        _hash_ndarray(h, b"uv", self._mesh_uvs, "<f4")
        _hash_ndarray(h, b"cj", self._cage_joints, "<u2")
        _hash_ndarray(h, b"cw", self._cage_weights, "<f4")
        return h.hexdigest()

    def _atlas_content_hash(self) -> str | None:
        raw = self._atlas_png
        if raw is None:
            return None
        cache = self._atlas_hash_cache
        if cache is not None and cache[0] is raw:
            return cache[1]
        digest = hashlib.sha256(raw).hexdigest()
        self._atlas_hash_cache = (raw, digest)
        return digest

    def _specular_content_hash(self) -> str | None:
        raw = self._specular_png
        if raw is None:
            return None
        cache = self._specular_hash_cache
        if cache is not None and cache[0] is raw:
            return cache[1]
        digest = hashlib.sha256(raw).hexdigest()
        self._specular_hash_cache = (raw, digest)
        return digest

    def content_hash(
        self,
        duration_s: float = 0.0,
        *,
        _mesh_hash: str | None = None,
        _atlas_hash: str | None = None,
    ) -> str:
        """Deterministic 12-hex-char SHA-256 prefix of this object's canonical `.glb` payload
        (geometry, UVs, atlas PNG, cage weights/anchors, and animated-cage deltas only).

        Declarative `.kerf` overrides (`material_mode`/`unlit`, `roughness`, `metallic`, `emissive`,
        rigid `delta_track`, and static `t=0` handle deltas) are intentionally excluded so toggling
        them produces zero `.glb` rebuilds and preserves older revisions immutably on disk.
        """
        if self._mesh_positions_world is None or self._mesh_triangles is None:
            if self.glb_path is not None and self.glb_path.is_file():
                return hashlib.sha256(self.glb_path.read_bytes()).hexdigest()[:12]
            h = hashlib.sha256()
            h.update(b"kerf.glb.ref.v1\n")
            h.update(self.id.encode("utf-8"))
            h.update(b"\x00")
            h.update(self.kind.encode("utf-8"))
            h.update(struct.pack("<4d", *self.mid_world, float(self.tall_world)))
            return h.hexdigest()[:12]

        h = hashlib.sha256()
        h.update(b"kerf.glb.v2\n")
        h.update(struct.pack("<3d", float(self.mid_world[0]), float(self.mid_world[1]), float(self.mid_world[2])))
        mh = _mesh_hash if _mesh_hash is not None else (self._mesh_content_hash() or "")
        ah = _atlas_hash if _atlas_hash is not None else (self._atlas_content_hash() or "")
        h.update(mh.encode("ascii"))
        h.update(b"|")
        h.update(ah.encode("ascii"))
        h.update(b"|")
        if self.handles and self._cage_joints is not None and self._cage_weights is not None:
            h.update(struct.pack("<I", len(self.handles)))
            for ch in self.handles:
                nb = ch.name.encode("utf-8")
                # Match `CageHandleInfo.to_dict()` 5-decimal rounding so `save() -> load() -> save()`
                # always resolves to the exact same content-addressed `.glb` hash.
                aw = [
                    0.0 if abs(round(float(v), 5)) < 1e-12 else round(float(v), 5)
                    for v in ch.anchor_world
                ]
                h.update(struct.pack("<II3d", int(ch.index), len(nb), aw[0], aw[1], aw[2]))
                h.update(nb)
        animated_items = [
            (h_idx, self._handle_deltas[h_idx])
            for h_idx in sorted(self._handle_deltas)
            if self._is_handle_track_animated(self._handle_deltas[h_idx])
        ]
        if animated_items:
            t_end = round(max(0.05, float(duration_s)), 5)
            h.update(
                struct.pack(
                    "<I3d",
                    len(animated_items),
                    t_end,
                    round(float(self.time_scale), 5),
                    round(float(self.time_offset), 5),
                )
            )
            for h_idx, track in animated_items:
                h.update(struct.pack("<II", int(h_idx), len(track)))
                for ts, d in track:
                    qx, qy, qz, qw = d.to_gltf_quat_xyzw()
                    # Canonicalize Spin(3) double cover (q ~ -q), round to 5 decimals matching
                    # `SE3.to_dict()` round-trip stability, and eliminate -0.0.
                    if qw < 0.0 or (qw == 0.0 and (qx < 0.0 or (qx == 0.0 and (qy < 0.0 or (qy == 0.0 and qz < 0.0))))):
                        qx, qy, qz, qw = -qx, -qy, -qz, -qw
                    vals = [
                        0.0 if abs(round(float(v), 5)) < 1e-12 else round(float(v), 5)
                        for v in (ts, d.t[0], d.t[1], d.t[2], qx, qy, qz, qw)
                    ]
                    h.update(struct.pack("<8d", *vals))
        return h.hexdigest()[:12]

    def ensure_glb(
        self,
        assets_dir: Path,
        duration_s: float = 0.0,
        *,
        _mesh_hash: str | None = None,
        _atlas_hash: str | None = None,
    ) -> Path:
        """Return the content-addressed immutable `assets/<id>_<hash12>.glb`, building only on cache miss."""
        if self._mesh_positions_world is not None and self._mesh_triangles is not None:
            h12 = self.content_hash(duration_s, _mesh_hash=_mesh_hash, _atlas_hash=_atlas_hash)
            target = assets_dir / f"{self.id}_{h12}.glb"
            if target.is_file():
                self.glb_path = target
                self._glb_dirty = False
                return target
            return self.rebuild_glb(target, duration_s)

        if self.glb_path is not None and self.glb_path.is_file():
            prefix = f"{self.id}_"
            stem = self.glb_path.stem
            if (
                self.glb_path.parent.resolve() == assets_dir.resolve()
                and stem.startswith(prefix)
                and len(stem) == len(prefix) + 12
                and all(ch in "0123456789abcdef" for ch in stem[len(prefix) :])
            ):
                self._glb_dirty = False
                return self.glb_path
            raw = self.glb_path.read_bytes()
            h12 = hashlib.sha256(raw).hexdigest()[:12]
            dst = assets_dir / f"{self.id}_{h12}.glb"
            if not dst.is_file():
                _atomic_write_bytes(dst, raw)
            self.glb_path = dst
            self._glb_dirty = False
            return dst

        raise RuntimeError(f"object `{self.id}` has neither mesh arrays nor an existing glb_path")

    def rebuild_glb(self, out_path: Path, duration_s: float) -> Path:
        """Emit (or refresh) this object's binary `.glb` with exact centering, canonical unlit material
        (overridden declaratively via `unlit`/`roughness`/`metallic`/`emissive` in `.kerf`), and
        Harmonic Cage glTF 2.0 `SKIN` + `"cage"` animation channels for animated handle tracks."""
        if self._mesh_positions_world is None or self._mesh_triangles is None:
            if self.glb_path is not None and self.glb_path.is_file():
                return self.glb_path
            raise RuntimeError(f"object `{self.id}` has neither mesh arrays nor an existing glb_path")

        pos_w = np.asarray(self._mesh_positions_world, dtype=np.float64)
        tris = np.asarray(self._mesh_triangles, dtype=np.uint32)
        uvs = np.asarray(self._mesh_uvs, dtype=np.float32) if self._mesh_uvs is not None else None
        mid = np.array(self.mid_world, dtype=np.float64)
        # Exact Kerf world -> glTF Y-up, Z-toward centered bijection:
        # `P_g = [P_w.x - mid_x, -(P_w.y - mid_y), -(P_w.z - mid_z)]`
        rel = pos_w - mid[None, :]
        pos_g = np.stack([rel[:, 0], -rel[:, 1], -rel[:, 2]], axis=-1)
        pos_g_list = [(float(p[0]), float(p[1]), float(p[2])) for p in pos_g]
        uv_list = [(float(u[0]), float(u[1])) for u in uvs] if uvs is not None else None
        idx_list = [int(i) for i in tris.reshape(-1)]

        # Fixed canonical material (`unlit=True`, `roughness=1.0`, `metallic=0.0`) keeps `.glb`
        # bytes immutable across `set_material_mode()` toggles; `three_d/mesh.rs` applies exact
        # clip-level `unlit=true|false`, `roughness`, `metallic`, and `emissive` overrides at render.
        mat = Material(
            color="#ffffff",
            roughness=1.0,
            metallic=0.0,
            texture=self._atlas_png,
            double_sided=True,
            unlit=True,
        )
        scene = Scene3D(name=self.id)

        if self.handles and self._cage_joints is not None and self._cage_weights is not None:
            j_arr = np.asarray(self._cage_joints, dtype=np.uint16)
            w_arr = np.asarray(self._cage_weights, dtype=np.float32)
            j_list = [(int(r[0]), int(r[1]), int(r[2]), int(r[3])) for r in j_arr]
            w_list = [(float(r[0]), float(r[1]), float(r[2]), float(r[3])) for r in w_arr]
            anchors_g: list[Vec3] = []
            jnames: list[str] = []
            for h in self.handles:
                ax = h.anchor_world[0] - self.mid_world[0]
                ay = -(h.anchor_world[1] - self.mid_world[1])
                az = -(h.anchor_world[2] - self.mid_world[2])
                anchors_g.append((ax, ay, az))
                jnames.append(h.name)

            _mesh_node, joint_nodes = scene.skinned_mesh(
                pos_g_list,
                idx_list,
                joints=j_list,
                weights=w_list,
                joint_anchors=anchors_g,
                joint_names=jnames,
                uvs=uv_list,
                mat=mat,
                name=self.id,
            )

            # Emit `"cage"` animation channels strictly for multi-keyframe (or `t > 0`) handle tracks;
            # static `t=0` handle deltas are applied declaratively via `handles="..."` without double-application.
            if self.has_animated_handle_edits():
                t_end = max(0.05, float(duration_s))
                remap_t = lambda ts: max(0.0, (float(ts) - self.time_offset) / self.time_scale)
                for h_idx, j_node in enumerate(joint_nodes):
                    track = self._handle_deltas.get(h_idx)
                    if not track or not self._is_handle_track_animated(track):
                        continue
                    ax, ay, az = anchors_g[h_idx]
                    if len(track) == 1:
                        t0, d0 = remap_t(track[0][0]), track[0][1]
                        if t0 > 1e-6:
                            times = [0.0, t0] if t0 >= t_end else [0.0, t0, t_end]
                            deltas = [SE3.identity(), d0] if t0 >= t_end else [SE3.identity(), d0, d0]
                        else:
                            times = [0.0, t_end]
                            deltas = [d0, d0]
                    else:
                        times = [remap_t(t) for t, _ in track]
                        deltas = [d for _, d in track]
                        # Ensure strictly non-decreasing timestamps after clamping to >= 0.
                        for ti in range(1, len(times)):
                            if times[ti] <= times[ti - 1]:
                                times[ti] = times[ti - 1] + 1e-4
                        if times[0] > 1e-6:
                            times = [0.0, *times]
                            deltas = [SE3.identity(), *deltas]
                    trans_g = [(ax + d.t[0], ay - d.t[1], az - d.t[2]) for d in deltas]
                    quats_g = [d.to_gltf_quat_xyzw() for d in deltas]
                    scene.animate_node(
                        j_node,
                        times,
                        translations=trans_g,
                        rotations_quat=quats_g,
                        name="cage",
                    )
        else:
            scene.mesh(pos_g_list, idx_list, uvs=uv_list, mat=mat, name=self.id)

        _atomic_write_bytes(out_path, scene.to_glb_bytes())
        self.glb_path = out_path
        self._glb_dirty = False
        return out_path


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
        fg_prepared: list[dict[str, Any]] = []
        for li, layer_masks in enumerate(fg_layers):
            lid = _validate_object_id(
                layer_ids[li] if (layer_ids and li < len(layer_ids)) else f"fg_{li}"
            )
            # Choose reference frame where this foreground layer has visible pixels.
            l_ref = ref_idx if np.any(layer_masks[ref_idx]) else next(
                (fi for fi, m in enumerate(layer_masks) if np.any(m)), -1
            )
            if l_ref < 0:
                continue

            fg_pos_w, fg_uvs, fg_tris = _build_depth_sheet_mesh(
                depth_list[l_ref],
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
                ref_c = _masked_3d_centroid(depth_list[l_ref], layer_masks[l_ref], cam_keys[l_ref], aspect)
                if ref_c is None:
                    ref_c = (float(ref_mid[0]), float(ref_mid[1]), float(ref_mid[2]))
                for fi in range(m_frames):
                    c_fi = _masked_3d_centroid(depth_list[fi], layer_masks[fi], cam_keys[fi], aspect)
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
                stats["specular_gain"] = round(float(spec_gain), 6)
                spec_dir = res.get("specular_dir_world")
                if spec_dir is not None and len(spec_dir) == 3:
                    stats["specular_dir_world"] = [round(float(v), 6) for v in spec_dir]
                spec_exp = res.get("specular_exponent")
                if spec_exp is not None and math.isfinite(float(spec_exp)):
                    stats["specular_exponent"] = round(float(spec_exp), 4)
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
        k_handles: int = 6,
        atlas_size: tuple[int, int] = (512, 512),
    ) -> World:
        """Extract a Sovereign 4D World directly from a video file via `ffmpeg` frame sampling.

        When `track_camera=True`, estimates camera pan/tilt/roll/translation across sampled frames
        and warps frames into a common reference frame before foreground motion segmentation so
        moving-camera videos do not shatter into full-frame motion noise.
        When `estimate_depth=True`, computes a per-frame depth proxy via `kerf.vision`.
        """
        _require_numpy()
        vp = Path(video_path).resolve()
        if not vp.is_file():
            raise FileNotFoundError(f"video not found: {vp}")
        probe = subprocess.run(
            [
                "ffprobe", "-v", "error", "-select_streams", "v:0",
                "-show_entries", "stream=width,height,r_frame_rate,duration:format=duration",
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
        sample_fps = max(0.5, min(fps, max_frames / max(dur, 0.2)))

        with tempfile.TemporaryDirectory(prefix="kerf_vid_frames_") as td:
            pattern = str(Path(td) / "f_%04d.png")
            subprocess.run(
                [
                    "ffmpeg", "-v", "error", "-y", "-i", str(vp),
                    "-vf", f"fps={sample_fps:.4f}", "-frames:v", str(max(1, max_frames)),
                    pattern,
                ],
                check=True,
            )
            frame_paths = sorted(Path(td).glob("f_*.png"))
            frames = [_load_rgb(p) for p in frame_paths]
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
            sample_times = [(fi / max(1, n_f - 1)) * dur for fi in range(n_f)]

            rust_keys: list[CameraKey] | None = None
            kerf_bin: str | None = None
            try:
                kerf_bin = _find_kerf_bin()
            except FileNotFoundError:
                kerf_bin = None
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
                except (OSError, ValueError, KeyError, IndexError, TypeError, subprocess.SubprocessError):
                    rust_keys = None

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
                fov_deg = KERF_RESTING_FOV_DEG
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

        masks = None
        if auto_segment_motion and len(aligned_frames) >= 2:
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
            if any(m.mean() > 0.005 and m.mean() < 0.75 for m in fg_m):
                masks = fg_m

        depths = None
        if estimate_depth:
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

        lights_summary = [
            {
                "id": l.id,
                "kind": l.kind,
                "pos": [round(v, 3) for v in l.pos],
                "color": l.color,
                "intensity": round(l.intensity, 3),
                "shadow": round(l.shadow, 2),
                **({"sh_order": 2} if l.kind == "sh" and l.sh_coeffs is not None else {}),
            }
            for l in self.lights
        ]
        sheet: dict[str, Any] = {
            "schema": "kerf.world.sheet.v1",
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

    def to_project(
        self,
        name: str = "Sovereign4DWorld",
        *,
        sequence: str = "main",
        track_prefix: str = "V",
    ) -> Project:
        """Compile the entire Sovereign 4D World into a canonical `.kerf` `Project`."""
        assets_dir = self.out_dir / "assets"
        assets_dir.mkdir(parents=True, exist_ok=True)
        proj = Project(name, dir=self.out_dir, rate=self.fps, size=self.size)
        seq = proj.sequence(sequence, rate=self.fps, size=self.size)
        # Kerf clip intervals are half-open `[at, at + dur)`; pad by 1 frame so `at=duration_s`
        # renders the final keyframe cleanly instead of landing past clip end.
        dur = self.duration_s + (1.0 / max(self.fps, 1.0))

        # 1. Camera clip (`gen=camera@1`) with exact geodesic SE(3) keyframes + optional Toric framing.
        cam_keys = self.camera.keys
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
        if len(cam_keys) == 1:
            ck = cam_keys[0]
            seq.camera(
                "cam",
                at="0f",
                dur=dur,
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
                pans.append(_unwrap_deg(pans[-1], ck.pan))
                tilts.append(_unwrap_deg(tilts[-1], ck.tilt))
                rolls.append(_unwrap_deg(rolls[-1], ck.roll))
            cam_cubic = True if (self.camera.geodesic and len(cam_keys) >= 3) else None
            seq.camera(
                "cam",
                at="0f",
                dur=dur,
                x={k.t: k.x for k in cam_keys},
                y={k.t: k.y for k in cam_keys},
                z={k.t: k.z for k in cam_keys},
                pan={k.t: p for k, p in zip(cam_keys, pans)},
                tilt={k.t: ti for k, ti in zip(cam_keys, tilts)},
                roll={k.t: r for k, r in zip(cam_keys, rolls)},
                fov={k.t: k.fov for k in cam_keys},
                geodesic=self.camera.geodesic,
                cubic=cam_cubic,
                **toric_props,
            )

        # 2. Lights: if any visible object uses `relightable_pbr` and no lights are registered yet,
        # emit matched SH probe lights automatically so relightable surfaces are never dark!
        any_pbr = any(
            o.visible and o.kind != "title_3d" and o.material_mode == "relightable_pbr"
            for o in self.objects
        )
        emit_lights = list(self.lights)
        if any_pbr and not emit_lights:
            tmp = World(size=self.size, fps=self.fps, duration_s=dur, out_dir=self.out_dir)
            tmp.sh_probe = self.sh_probe
            tmp.apply_sh_lighting()
            emit_lights = tmp.lights
        for idx, lt in enumerate(emit_lights):
            sh_str: str | None = None
            if lt.sh_coeffs is not None and len(lt.sh_coeffs) == 27:
                sh_str = ",".join(_fmt_compact_float(v, 6) for v in lt.sh_coeffs)
            seq.light(
                id=lt.id,
                kind=lt.kind,
                at="0f",
                dur=dur,
                track=f"L{idx + 1}",
                color=lt.color,
                intensity=lt.intensity,
                x=lt.pos[0] / self.aspect,
                y=lt.pos[1],
                z=lt.pos[2],
                shadow=lt.shadow,
                size=lt.size,
                image=lt.image,
                sh_coeffs=sh_str,
            )

        # 3. Objects (`video_shell`, `video_layer`, `python_3d`, `title_3d`).
        visible_objs = {o.id: o for o in self.objects if o.visible}
        for idx, obj in enumerate(self.objects):
            if not obj.visible:
                continue
            track_name = f"{track_prefix}{idx + 1}"
            parent_obj = visible_objs.get(obj.parent_id) if obj.parent_id else None
            eff_parent = parent_obj.id if parent_obj is not None else None
            # Map retimed source timestamps back to world timeline time `t_w = (t_src - offset) / scale`.
            base_world_times = {
                max(0.0, round((t_src - obj.time_offset) / obj.time_scale, 5))
                for t_src, _ in obj.base_track
                if ((t_src - obj.time_offset) / obj.time_scale) >= -1e-6
            }
            delta_world_times = {max(0.0, round(t, 5)) for t, _ in obj.delta_track if t >= -1e-6}
            parent_times: set[float] = set()
            if parent_obj is not None:
                parent_times |= {
                    max(0.0, round((t_src - parent_obj.time_offset) / parent_obj.time_scale, 5))
                    for t_src, _ in parent_obj.base_track
                    if ((t_src - parent_obj.time_offset) / parent_obj.time_scale) >= -1e-6
                }
                parent_times |= {
                    max(0.0, round(t, 5)) for t, _ in parent_obj.delta_track if t >= -1e-6
                }
            t_set = sorted(
                t for t in (base_world_times | delta_world_times | parent_times) if t <= dur + 1e-4
            )
            if not t_set:
                t_set = [0.0]
            elif abs(obj.time_scale - 1.0) > 1e-6 or abs(obj.time_offset) > 1e-6:
                if t_set[0] > 1e-5:
                    t_set = [0.0, *t_set]
                if t_set[-1] < self.duration_s - 1e-5:
                    t_set = [*t_set, round(self.duration_s, 5)]

            def _emitted_pose(t_val: float) -> SE3:
                w_pose = obj.effective_pose_at(t_val)
                if parent_obj is not None:
                    # Kerf composes `parent_world * child_local`, so convert child's world pose
                    # into its parent's local frame to prevent double-translation/rotation!
                    p_world = parent_obj.effective_pose_at(t_val)
                    return p_world.inverse() @ w_pose
                return w_pose

            if len(t_set) == 1:
                p = _emitted_pose(t_set[0])
                rx, ry, rz = p.to_kerf_euler_deg()
                px_val: Any = p.t[0] / self.aspect
                py_val: Any = p.t[1]
                pz_val: Any = p.t[2]
                rx_val: Any = rx
                ry_val: Any = ry
                rz_val: Any = rz
            else:
                poses = [(t, _emitted_pose(t)) for t in t_set]
                raw_eulers = [p.to_kerf_euler_deg() for _, p in poses]
                unwrapped: list[Vec3] = [raw_eulers[0]]
                for cur in raw_eulers[1:]:
                    prev = unwrapped[-1]
                    unwrapped.append(
                        (
                            _unwrap_deg(prev[0], cur[0]),
                            _unwrap_deg(prev[1], cur[1]),
                            _unwrap_deg(prev[2], cur[2]),
                        )
                    )
                eulers = list(zip(t_set, unwrapped))
                px_val = {t: p.t[0] / self.aspect for t, p in poses}
                py_val = {t: p.t[1] for t, p in poses}
                pz_val = {t: p.t[2] for t, p in poses}
                rx_val = {t: eu[0] for t, eu in eulers}
                ry_val = {t: eu[1] for t, eu in eulers}
                rz_val = {t: eu[2] for t, eu in eulers}

            if obj.kind == "title_3d":
                t_clip = seq.title(
                    obj.title_text or obj.id,
                    id=obj.id,
                    at="0f",
                    dur=dur,
                    track=track_name,
                    three_d=True,
                    x=px_val,
                    y=py_val,
                    z=pz_val,
                    rotate_x=rx_val,
                    rotate_y=ry_val,
                    rotation=rz_val,
                    size=obj.title_size,
                    color=obj.title_color,
                    opacity=obj.opacity,
                )
                if eff_parent:
                    t_clip.parent_to(eff_parent)
                continue

            target_glb = obj.ensure_glb(assets_dir, self.duration_s)

            props: dict[str, Any] = {
                "file": target_glb,
                "height": obj.tall_world,
                "x": px_val,
                "y": py_val,
                "z": pz_val,
                "rotate_x": rx_val,
                "rotate_y": ry_val,
                "rotation": rz_val,
                "scale": obj.scale,
                "opacity": obj.opacity,
                "three_d": True,
                "unlit": "true" if obj.material_mode == "unlit_footage" else "false",
            }
            if len(t_set) >= 2:
                props["geodesic"] = True
            if len(t_set) >= 3:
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
            if obj.has_animated_handle_edits():
                props["animation"] = "cage"
                props["past_end"] = "hold"
            if obj.physics != "none":
                props["physics"] = obj.physics
                props["mass"] = obj.mass
                props["restitution"] = obj.restitution
                props["friction"] = obj.friction

            seq.mesh(
                id=obj.id,
                at="0f",
                dur=dur,
                track=track_name,
                parent=eff_parent,
                **props,
            )

        return proj

    def save(self, directory: str | Path | None = None) -> Path:
        """Persist the Sovereign 4D World manifest (`world.json`) and content-addressed binary assets.

        Unchanged `.glb`, `*_mesh.npz`, `*_atlas.png`, and `*_specular.png` files are never
        rewritten on disk, and modified `.glb` assets are written under new SHA-256 filenames so
        prior revisions stay immutable for `kerfd` proposal reject and undo.
        """
        root = Path(directory).resolve() if directory is not None else self.out_dir
        assets = root / "assets"
        if not os.path.isdir(assets):
            assets.mkdir(parents=True, exist_ok=True)
        self.out_dir = root

        serialized_objs: list[dict[str, Any]] = []
        for obj in self.objects:
            mesh_hash = obj._mesh_content_hash()
            atlas_hash = obj._atlas_content_hash()

            glb_rel: str | None = None
            if obj.kind != "title_3d":
                if obj._mesh_positions_world is not None or (
                    obj.glb_path is not None and os.path.isfile(obj.glb_path)
                ):
                    dst_glb = obj.ensure_glb(
                        assets,
                        self.duration_s,
                        _mesh_hash=mesh_hash,
                        _atlas_hash=atlas_hash,
                    )
                    if os.path.isfile(dst_glb):
                        glb_rel = f"assets/{dst_glb.name}"

            mesh_npz_rel: str | None = None
            if obj._mesh_positions_world is not None and np is not None:
                npz_path = assets / f"{obj.id}_mesh.npz"
                if not (
                    obj._mesh_saved_hash == mesh_hash
                    and obj._mesh_saved_path == npz_path
                    and os.path.isfile(npz_path)
                ):
                    payload: dict[str, Any] = {
                        "positions_world": np.asarray(obj._mesh_positions_world, dtype=np.float64),
                        "triangles": np.asarray(obj._mesh_triangles, dtype=np.uint32),
                    }
                    if obj._mesh_uvs is not None:
                        payload["uvs"] = np.asarray(obj._mesh_uvs, dtype=np.float32)
                    if obj._cage_joints is not None:
                        payload["cage_joints"] = np.asarray(obj._cage_joints, dtype=np.uint16)
                    if obj._cage_weights is not None:
                        payload["cage_weights"] = np.asarray(obj._cage_weights, dtype=np.float32)
                    np.savez_compressed(npz_path, **payload)
                    obj._mesh_saved_hash = mesh_hash
                    obj._mesh_saved_path = npz_path
                mesh_npz_rel = f"assets/{obj.id}_mesh.npz"

            atlas_rel: str | None = None
            if obj._atlas_png is not None:
                atlas_path = assets / f"{obj.id}_atlas.png"
                if not (
                    obj._atlas_saved_hash == atlas_hash
                    and obj._atlas_saved_path == atlas_path
                    and os.path.isfile(atlas_path)
                ):
                    _atomic_write_bytes(atlas_path, obj._atlas_png)
                    obj._atlas_saved_hash = atlas_hash
                    obj._atlas_saved_path = atlas_path
                atlas_rel = f"assets/{obj.id}_atlas.png"

            spec_rel: str | None = None
            if obj._specular_png is not None:
                spec_path = assets / f"{obj.id}_specular.png"
                spec_hash = obj._specular_content_hash()
                if not (
                    obj._specular_saved_hash == spec_hash
                    and obj._specular_saved_path == spec_path
                    and os.path.isfile(spec_path)
                ):
                    _atomic_write_bytes(spec_path, obj._specular_png)
                    obj._specular_saved_hash = spec_hash
                    obj._specular_saved_path = spec_path
                spec_rel = f"assets/{obj.id}_specular.png"

            obj_entry: dict[str, Any] = {
                "id": obj.id,
                "kind": obj.kind,
                "mid_world": list(obj.mid_world),
                "tall_world": obj.tall_world,
                "bbox_min": list(obj.bbox_min),
                "bbox_max": list(obj.bbox_max),
                "glb": glb_rel,
                "mesh_npz": mesh_npz_rel,
                "atlas_png": atlas_rel,
                "material_mode": obj.material_mode,
                "roughness": obj.roughness,
                "metallic": obj.metallic,
                "emissive": obj.emissive,
                "scale": obj.scale,
                "opacity": obj.opacity,
                "visible": obj.visible,
                "parent_id": obj.parent_id,
                "physics": obj.physics,
                "mass": obj.mass,
                "restitution": obj.restitution,
                "friction": obj.friction,
                "time_scale": obj.time_scale,
                "time_offset": obj.time_offset,
                "title_text": obj.title_text,
                "title_color": obj.title_color,
                "title_size": obj.title_size,
                "handles": [h.to_dict() for h in obj.handles],
                "base_track": [[t, p.to_dict()] for t, p in obj.base_track],
                "delta_track": [[t, p.to_dict()] for t, p in obj.delta_track],
                "handle_deltas": {
                    str(k): [[t, d.to_dict()] for t, d in tr]
                    for k, tr in obj._handle_deltas.items()
                },
                "atlas_stats": obj._atlas_stats,
            }
            if spec_rel is not None:
                obj_entry["specular_png"] = spec_rel
            serialized_objs.append(obj_entry)

        manifest = {
            "schema": "kerf.world.v1",
            "size": [self.size[0], self.size[1]],
            "fps": self.fps,
            "duration_s": self.duration_s,
            "camera": self.camera.to_dict(),
            "lights": [l.to_dict() for l in self.lights],
            "sh_probe": self.sh_probe,
            "objects": serialized_objs,
            "matrix_sheet": self.matrix_sheet(),
        }
        out_json = root / "world.json"
        out_json.write_text(json.dumps(manifest, separators=(",", ":")), encoding="utf-8")
        return out_json

    def to_edit_script(
        self,
        existing_doc: str | Path | None = None,
        *,
        sequence: str = "main",
        name: str = "sovereign_world",
        track_prefix: str = "W",
        replace_clips: bool = True,
    ) -> str:
        """Compile this 4D World into a non-destructive `.kerf` edit script."""
        self.save()
        return self.to_project(
            name=name, sequence=sequence, track_prefix=track_prefix
        ).to_edit_script(existing_doc=existing_doc, replace_clips=replace_clips)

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
        """Persist `.glb`/world assets and stage timeline changes as a reviewable `kerfd` proposal.
        When `dry_run=True`, performs a pure in-memory preview without mutating `world.json` or
        writing `.glb` files to `directory`."""
        root = Path(directory).resolve() if directory is not None else self.out_dir
        if not dry_run:
            self.save(root)
        proj = self.to_project(name=name, sequence=sequence, track_prefix=track_prefix)
        proj.dir = root
        return proj.stage_proposal(
            root / "project.kerf",
            author=author,
            revise=revise,
            dry_run=dry_run,
            replace_clips=replace_clips,
            fallback_direct=fallback_direct,
            kerfd=kerfd,
        )

    @classmethod
    def load(cls, path: str | Path) -> World:
        """Load a persisted Sovereign 4D World from a directory or `world.json` path."""
        p = Path(path).resolve()
        manifest_path = p / "world.json" if p.is_dir() else p
        root = manifest_path.parent
        doc = json.loads(manifest_path.read_text(encoding="utf-8"))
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
            npz_loaded_path: Path | None = None
            if od.get("mesh_npz") and np is not None:
                npz_p = _safe_child_path(root, str(od["mesh_npz"]))
                if npz_p.is_file():
                    with np.load(npz_p) as z:
                        pos_w = z["positions_world"]
                        tris = z["triangles"]
                        uvs = z["uvs"] if "uvs" in z else None
                        cj = z["cage_joints"] if "cage_joints" in z else None
                        cw = z["cage_weights"] if "cage_weights" in z else None
                    npz_loaded_path = npz_p.resolve()
            atlas_png = None
            atlas_loaded_path: Path | None = None
            if od.get("atlas_png"):
                ap = _safe_child_path(root, str(od["atlas_png"]))
                if ap.is_file():
                    atlas_png = ap.read_bytes()
                    atlas_loaded_path = ap.resolve()
            specular_png = None
            specular_loaded_path: Path | None = None
            if od.get("specular_png"):
                sp = _safe_child_path(root, str(od["specular_png"]))
                if sp.is_file():
                    specular_png = sp.read_bytes()
                    specular_loaded_path = sp.resolve()
            glb_path = _safe_child_path(root, str(od["glb"])) if od.get("glb") else None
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
            if npz_loaded_path is not None:
                obj._mesh_saved_hash = obj._mesh_content_hash()
                obj._mesh_saved_path = npz_loaded_path
            if atlas_loaded_path is not None:
                obj._atlas_saved_hash = obj._atlas_content_hash()
                obj._atlas_saved_path = atlas_loaded_path
            if specular_loaded_path is not None:
                obj._specular_saved_hash = obj._specular_content_hash()
                obj._specular_saved_path = specular_loaded_path
            world._register_obj(obj)
        return world

    def sync_from_project(
        self,
        project_path: str | Path,
        *,
        sequence: str | None = None,
    ) -> World:
        """Reverse-sync Editor/MCP edits from a `.kerf` document (or edit script) back into this `World`.

        Parses `clip ... gen=camera|mesh|light|title` blocks and `set [<id>] ...` lines and updates
        camera keys, SH/standard lights, object poses (handling parent-local inverse conversion),
        material mode (`unlit`), PBR scalars (`roughness`/`metallic`/`emissive`), and static
        declarative `handles` without triggering `.glb` rebuilds.
        """
        p = Path(project_path).resolve()
        if p.is_dir():
            p = p / "project.kerf"
        if not p.is_file():
            raise FileNotFoundError(f"project file not found: {p}")
        base_dir = p.parent
        parsed = _parse_kerf_doc(
            p.read_text(encoding="utf-8"),
            default_fps=self.fps,
            target_sequence=sequence,
        )
        doc_size = parsed["size"]
        doc_aspect = (
            (doc_size[0] / max(1, doc_size[1])) if doc_size is not None else self.aspect
        )
        clips: dict[str, dict[str, Any]] = parsed["clips"]
        clip_order: list[str] = parsed["clip_order"]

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
            cprops = clips[cam_cid]["props"]
            if "geodesic" in cprops:
                gv = cprops["geodesic"]
                self.camera.geodesic = gv if isinstance(gv, bool) else str(gv).lower() == "true"
            if "look_at" in cprops:
                lv = str(cprops["look_at"]).strip()
                self.camera.toric_target = lv or None
            if "framing" in cprops:
                fv = str(cprops["framing"]).strip()
                self.camera.toric_framing = None if (not fv or fv == "none") else fv
            if "headroom" in cprops:
                self.camera.toric_headroom = _eval_kf_float(cprops["headroom"], 0.0, 0.10)
            if "frame_x" in cprops:
                self.camera.toric_screen_x = _eval_kf_float(cprops["frame_x"], 0.0, 0.0)
            if "avoid" in cprops:
                av = str(cprops["avoid"]).strip()
                self.camera.toric_avoid = av or None

            cam_pose_keys = ("x", "y", "z", "pan", "tilt", "roll", "fov")
            if any(k in cprops for k in cam_pose_keys):
                cam_ts = _collect_kf_times(cprops, cam_pose_keys)
                new_cam_keys: list[CameraKey] = []
                for t_val in cam_ts:
                    ref = self.camera.at(t_val)
                    new_cam_keys.append(
                        CameraKey(
                            t=t_val,
                            x=_eval_kf_float(cprops["x"], t_val, ref.x) if "x" in cprops else ref.x,
                            y=_eval_kf_float(cprops["y"], t_val, ref.y) if "y" in cprops else ref.y,
                            z=_eval_kf_float(cprops["z"], t_val, ref.z) if "z" in cprops else ref.z,
                            pan=_eval_kf_float(cprops["pan"], t_val, ref.pan) if "pan" in cprops else ref.pan,
                            tilt=_eval_kf_float(cprops["tilt"], t_val, ref.tilt) if "tilt" in cprops else ref.tilt,
                            roll=_eval_kf_float(cprops["roll"], t_val, ref.roll) if "roll" in cprops else ref.roll,
                            fov=_eval_kf_float(cprops["fov"], t_val, ref.fov) if "fov" in cprops else ref.fov,
                        )
                    )
                self.camera._effective_keys = new_cam_keys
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

        # 2. Sync lights (including native Order-2 `kind=sh` lights with `sh_coeffs`).
        for cid in clip_order:
            centry = clips[cid]
            if centry.get("gen") != "light" and cid not in self._lights:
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

        # 3. Sync objects (`gen=mesh`, `gen=title`, and `set <existing_id>` edits).
        obj_cids: list[str] = []
        for cid in clip_order:
            centry = clips[cid]
            gen = centry.get("gen")
            if gen in ("mesh", "title") or cid in self._objects:
                if cid == cam_cid or (gen is None and cid in self._lights):
                    continue
                obj_cids.append(cid)

        # Ensure new objects exist and parent links are applied before pose resolution.
        new_obj_ids: set[str] = set()
        for cid in obj_cids:
            centry = clips[cid]
            oprops = centry["props"]
            gen = centry.get("gen")
            if cid not in self._objects:
                if not _SAFE_OBJ_ID_RE.match(cid) or ".." in cid:
                    continue
                if gen == "title":
                    obj = WorldObject(
                        id=cid,
                        kind="title_3d",
                        title_text=str(oprops.get("text", cid)),
                        title_color=str(oprops.get("color", "#ffffff")),
                        title_size=_eval_kf_float(oprops.get("size", 0.075), 0.0, 0.075),
                    )
                else:
                    raw_file = oprops.get("file")
                    glb_p: Path | None = None
                    if isinstance(raw_file, str) and raw_file.strip():
                        fp = Path(raw_file)
                        glb_p = fp if fp.is_absolute() else (base_dir / fp).resolve()
                    tall = max(1e-4, _eval_kf_float(oprops.get("height", 0.25), 0.0, 0.25))
                    half = 0.5 * tall
                    unlit_raw = oprops.get("unlit")
                    mat_mode = (
                        "unlit_footage"
                        if (unlit_raw is True or str(unlit_raw).lower() == "true")
                        else "relightable_pbr"
                    )
                    obj = WorldObject(
                        id=cid,
                        kind="python_3d",
                        tall_world=tall,
                        bbox_min=(-half, -half, -half),
                        bbox_max=(half, half, half),
                        glb_path=glb_p,
                        material_mode=mat_mode,
                        roughness=None,
                        metallic=None,
                    )
                self._register_obj(obj)
                new_obj_ids.add(cid)
            obj = self._objects[cid]
            parent_val = centry.get("parent")
            if "parent" in oprops:
                parent_val = str(oprops["parent"]).strip()
            if parent_val is not None:
                obj.parent_id = None if (not parent_val or parent_val == "none") else str(parent_val)

        # Topologically sort objects (parents before children) so parent-local poses un-nest cleanly.
        ordered_cids: list[str] = []
        visited: set[str] = set()
        visiting: set[str] = set()
        cid_set = set(obj_cids)

        def _visit(cid: str) -> None:
            if cid in visited or cid in visiting or cid not in self._objects:
                return
            visiting.add(cid)
            pid = self._objects[cid].parent_id
            if pid and pid in cid_set and pid not in visited:
                _visit(pid)
            visiting.remove(cid)
            visited.add(cid)
            ordered_cids.append(cid)

        for cid in obj_cids:
            _visit(cid)

        pose_keys = ("x", "y", "z", "rotate_x", "rotate_y", "rotation")
        for cid in ordered_cids:
            obj = self._objects[cid]
            centry = clips[cid]
            oprops = centry["props"]
            is_full_clip = bool(centry.get("is_full_clip"))

            if "unlit" in oprops:
                uv = oprops["unlit"]
                if uv is True or str(uv).lower() == "true":
                    obj.material_mode = "unlit_footage"
                elif uv is False or str(uv).lower() == "false":
                    obj.material_mode = "relightable_pbr"
            if "roughness" in oprops:
                obj.roughness = max(0.045, min(1.0, _eval_kf_float(oprops["roughness"], 0.0, 0.72)))
            if "metallic" in oprops:
                obj.metallic = max(0.0, min(1.0, _eval_kf_float(oprops["metallic"], 0.0, 0.0)))
            if "emissive" in oprops:
                obj.emissive = max(0.0, _eval_kf_float(oprops["emissive"], 0.0, 0.0))
            if "scale" in oprops:
                obj.scale = max(1e-4, _eval_kf_float(oprops["scale"], 0.0, obj.scale))
            if "opacity" in oprops:
                obj.opacity = _eval_kf_float(oprops["opacity"], 0.0, obj.opacity)
            if "height" in oprops:
                obj.tall_world = max(1e-4, _eval_kf_float(oprops["height"], 0.0, obj.tall_world))
            if "physics" in oprops:
                pm = str(oprops["physics"]).strip().lower()
                if pm in ("none", "static", "dynamic"):
                    obj.physics = pm
            if "mass" in oprops:
                obj.mass = max(0.01, _eval_kf_float(oprops["mass"], 0.0, obj.mass))
            if "restitution" in oprops:
                obj.restitution = max(0.0, min(1.0, _eval_kf_float(oprops["restitution"], 0.0, obj.restitution)))
            if "friction" in oprops:
                obj.friction = max(0.0, min(2.0, _eval_kf_float(oprops["friction"], 0.0, obj.friction)))
            if "file" in oprops and isinstance(oprops["file"], str) and oprops["file"].strip():
                fp = Path(oprops["file"])
                resolved_fp = fp if fp.is_absolute() else (base_dir / fp).resolve()
                if resolved_fp.is_file() or obj.glb_path is None:
                    obj.glb_path = resolved_fp
            if obj.kind == "title_3d":
                if "text" in oprops:
                    obj.title_text = str(oprops["text"])
                if "color" in oprops:
                    obj.title_color = str(oprops["color"])
                if "size" in oprops:
                    obj.title_size = _eval_kf_float(oprops["size"], 0.0, obj.title_size)

            if "handles" in oprops:
                raw_h = str(oprops["handles"])
                parsed_h = _parse_handles_str(raw_h, obj.handles)
                # Remove prior static handles; keep any animated tracks untouched unless overridden.
                for hk in list(obj._handle_deltas):
                    if not obj._is_handle_track_animated(obj._handle_deltas[hk]):
                        del obj._handle_deltas[hk]
                for h_idx, h_se3 in parsed_h.items():
                    if not h_se3.is_identity():
                        obj._handle_deltas[h_idx] = [(0.0, h_se3)]
            elif is_full_clip:
                # Full `clip` block explicitly omitting `handles=` clears stale static overrides.
                for hk in list(obj._handle_deltas):
                    if not obj._is_handle_track_animated(obj._handle_deltas[hk]):
                        del obj._handle_deltas[hk]

            if any(k in oprops for k in pose_keys):
                parent_obj = self._objects.get(obj.parent_id) if obj.parent_id else None
                ts = _collect_kf_times(oprops, pose_keys)
                world_poses: list[tuple[float, SE3]] = []
                for t_val in ts:
                    cur_w = obj.effective_pose_at(t_val)
                    cur_local = (
                        parent_obj.effective_pose_at(t_val).inverse() @ cur_w
                        if parent_obj is not None
                        else cur_w
                    )
                    cur_rx, cur_ry, cur_rz = cur_local.to_kerf_euler_deg()
                    lx = (
                        _eval_kf_float(oprops["x"], t_val, cur_local.t[0] / doc_aspect) * doc_aspect
                        if "x" in oprops
                        else cur_local.t[0]
                    )
                    ly = _eval_kf_float(oprops["y"], t_val, cur_local.t[1]) if "y" in oprops else cur_local.t[1]
                    lz = _eval_kf_float(oprops["z"], t_val, cur_local.t[2]) if "z" in oprops else cur_local.t[2]
                    lrx = _eval_kf_float(oprops["rotate_x"], t_val, cur_rx) if "rotate_x" in oprops else cur_rx
                    lry = _eval_kf_float(oprops["rotate_y"], t_val, cur_ry) if "rotate_y" in oprops else cur_ry
                    lrz = _eval_kf_float(oprops["rotation"], t_val, cur_rz) if "rotation" in oprops else cur_rz
                    local_pose = SE3.from_kerf_euler_deg(lrx, lry, lrz, (lx, ly, lz))
                    w_pose = (parent_obj.effective_pose_at(t_val) @ local_pose) if parent_obj is not None else local_pose
                    world_poses.append((t_val, w_pose))

                if cid in new_obj_ids:
                    obj.base_track = world_poses
                    obj.delta_track = [(0.0, SE3.identity())]
                    p0 = world_poses[0][1].t
                    obj.mid_world = p0
                    half = 0.5 * obj.tall_world
                    obj.bbox_min = (p0[0] - half, p0[1] - half, p0[2] - half)
                    obj.bbox_max = (p0[0] + half, p0[1] + half, p0[2] + half)
                else:
                    new_deltas: list[tuple[float, SE3]] = []
                    for t_val, w_pose in world_poses:
                        t_src = t_val * obj.time_scale + obj.time_offset
                        base = obj._eval_track(obj.base_track, t_src)
                        R_d = _mat3_mul(w_pose.R, _mat3_t(base.R))
                        delta = SE3(
                            R=(
                                (R_d[0][0], R_d[0][1], R_d[0][2]),
                                (R_d[1][0], R_d[1][1], R_d[1][2]),
                                (R_d[2][0], R_d[2][1], R_d[2][2]),
                            ),
                            t=(w_pose.t[0] - base.t[0], w_pose.t[1] - base.t[1], w_pose.t[2] - base.t[2]),
                        )
                        new_deltas.append((t_val, delta))
                    if len(new_deltas) > 1 and all(
                        (new_deltas[0][1].inverse() @ d).is_identity(tol=1e-5) for _, d in new_deltas[1:]
                    ):
                        new_deltas = [(0.0, new_deltas[0][1])]
                    obj.delta_track = new_deltas

        return self

    @classmethod
    def from_project(
        cls,
        project_path: str | Path,
        *,
        world_dir: str | Path | None = None,
        sequence: str | None = None,
    ) -> World:
        """Load a `World` synced with `project.kerf` (attaching to a sibling or explicit `world.json` if present)."""
        p = Path(project_path).resolve()
        if p.is_dir():
            p = p / "project.kerf"
        if not p.is_file():
            raise FileNotFoundError(f"project file not found: {p}")
        if world_dir is not None:
            wd = Path(world_dir).resolve()
            wj = wd / "world.json" if wd.is_dir() else wd
            out_dir = wd if wd.is_dir() else wd.parent
        else:
            wj = p.parent / "world.json"
            out_dir = p.parent
        if wj.is_file():
            return cls.load(wj).sync_from_project(p, sequence=sequence)
        parsed = _parse_kerf_doc(
            p.read_text(encoding="utf-8"),
            default_fps=30.0,
            target_sequence=sequence,
        )
        size = parsed["size"] or (1280, 720)
        fps = parsed["rate"] or 30.0
        dur = parsed["duration_s"] if (parsed["duration_s"] and parsed["duration_s"] > 0.0) else 2.0
        world = cls(size=size, fps=fps, duration_s=dur, out_dir=out_dir)
        return world.sync_from_project(p, sequence=sequence)


# ---------------------------------------------------------------------------
# Reverse-Sync `.kerf` Parser, Camera Track Sampling & Border-Replicated Warps
# ---------------------------------------------------------------------------

_TIMECODE_KF_RE = re.compile(r"^(\d{1,2}:\d{2}:\d{2}[:;]\d{1,3}):(.*)$")


def _split_kerf_kv_tokens(line: str) -> list[str]:
    """Split a `.kerf` line into tokens keeping `"..."` quotes and `{...}` keyframe maps intact."""
    tokens: list[str] = []
    cur: list[str] = []
    in_quote = False
    esc = False
    brace_depth = 0
    for ch in line:
        if in_quote:
            cur.append(ch)
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_quote = False
            continue
        if ch == '"':
            in_quote = True
            cur.append(ch)
        elif ch == "{":
            brace_depth += 1
            cur.append(ch)
        elif ch == "}":
            brace_depth = max(0, brace_depth - 1)
            cur.append(ch)
        elif ch.isspace() and brace_depth == 0:
            if cur:
                tokens.append("".join(cur))
                cur.clear()
        else:
            cur.append(ch)
    if cur:
        tokens.append("".join(cur))
    return tokens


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
        for entry in _split_kerf_kv_tokens(inner):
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
) -> dict[str, Any]:
    """Parse canonical `project.kerf` documents and/or `set <id> ...` edit scripts."""
    rate: float = float(default_fps)
    size: tuple[int, int] | None = None
    max_end_s: float = 0.0
    clips: dict[str, dict[str, Any]] = {}
    clip_order: list[str] = []
    cur_seq: str | None = None
    active_seq: str | None = target_sequence
    cur_clip: str | None = None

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
            target["props"][k] = _parse_kerf_param_value(raw_v, rate)

    for raw in doc_text.splitlines():
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        code = _strip_comment_quote_aware(stripped)
        parts = _split_kerf_kv_tokens(code)
        if not parts:
            continue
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


def _inpaint_depth_harmonic(depth: np.ndarray, valid: np.ndarray, iters: int = 40) -> np.ndarray:
    """Fill masked-out foreground holes in a background depth map in projective inverse-depth
    (`1/d`, which is affine — hence exactly harmonic `Δ(1/d) = 0` — on any tilted 3D plane)."""
    if np.all(valid) or not np.any(valid):
        return depth.copy()
    d_safe = np.maximum(depth.astype(np.float64), 1e-4)
    inv_d = 1.0 / d_safe
    h, w = inv_d.shape
    hole = ~valid
    min_inv = float(np.min(inv_d[valid]))
    max_inv = float(np.max(inv_d[valid]))
    lo_inv = min_inv * 0.25
    hi_inv = max_inv * 4.0

    # Prefer fitting a linear inverse-depth plane `1/d = a*u + b*v + c` on valid pixels (biased
    # toward hole-border pixels when present) so tilted planar walls/floors fill without bow error.
    seeded = False
    vy, vx = np.nonzero(valid)
    if len(vx) >= 6:
        p_hole = np.pad(hole, 1, mode="constant", constant_values=False)
        dil = (
            p_hole[:-2, 1:-1] | p_hole[2:, 1:-1] | p_hole[1:-1, :-2] | p_hole[1:-1, 2:]
        )
        border = valid & dil
        by, bx = np.nonzero(border)
        if len(bx) >= 6:
            sy, sx = by, bx
        else:
            step = max(1, len(vx) // 1024)
            sy, sx = vy[::step], vx[::step]
        us = (sx.astype(np.float64) + 0.5) / max(w, 1)
        vs = (sy.astype(np.float64) + 0.5) / max(h, 1)
        A = np.stack([us, vs, np.ones_like(us)], axis=-1)
        if np.linalg.matrix_rank(A) == 3:
            coef, *_ = np.linalg.lstsq(A, inv_d[sy, sx], rcond=None)
            if np.all(np.isfinite(coef)):
                hy, hx = np.nonzero(hole)
                hu = (hx.astype(np.float64) + 0.5) / max(w, 1)
                hv = (hy.astype(np.float64) + 0.5) / max(h, 1)
                pred = coef[0] * hu + coef[1] * hv + coef[2]
                inv_d[hy, hx] = np.clip(pred, lo_inv, hi_inv)
                seeded = True

    if not seeded:
        try:
            from scipy.ndimage import distance_transform_edt as _edt

            _, indices = _edt(hole, return_indices=True)
            inv_d[hole] = inv_d[indices[0][hole], indices[1][hole]]
        except Exception:
            inv_d[hole] = float(np.median(inv_d[valid]))

    # Harmonic Laplace relaxation strictly inside the masked hole (exact zero residual on any
    # tilted 3D plane, smoothly matches non-planar curved boundaries).
    inv_f32 = inv_d.astype(np.float32)
    for _ in range(iters):
        p = np.pad(inv_f32, 1, mode="edge")
        avg = 0.25 * (p[:-2, 1:-1] + p[2:, 1:-1] + p[1:-1, :-2] + p[1:-1, 2:])
        inv_f32[hole] = avg[hole]
    out = depth.astype(np.float32).copy()
    out[hole] = (1.0 / np.maximum(inv_f32[hole], 1e-6)).astype(np.float32)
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


def _bake_mesh_atlas_and_cage(
    *,
    positions_world: np.ndarray,
    uvs: np.ndarray,
    triangles: np.ndarray,
    rgb_frames: list[np.ndarray],
    camera_keys: list[CameraKey],
    valid_masks: list[np.ndarray | None],
    object_poses: list[SE3] | None,
    atlas_size: tuple[int, int],
    k_handles: int,
    estimate_lighting: bool,
    use_rust: bool = True,
) -> dict[str, Any]:
    """Bake multi-frame UV atlas, harmonic K-handle cage, and SH light probe (Rust CLI accelerated)."""
    kerf_bin: str | None = None
    if use_rust:
        try:
            kerf_bin = _find_kerf_bin()
        except FileNotFoundError:
            kerf_bin = None

    if kerf_bin is not None:
        return _bake_via_rust_cli(
            kerf_bin=kerf_bin,
            positions_world=positions_world,
            uvs=uvs,
            triangles=triangles,
            rgb_frames=rgb_frames,
            camera_keys=camera_keys,
            valid_masks=valid_masks,
            object_poses=object_poses,
            atlas_size=atlas_size,
            k_handles=k_handles,
            estimate_lighting=estimate_lighting,
        )

    return _bake_numpy_fallback(
        positions_world=positions_world,
        uvs=uvs,
        triangles=triangles,
        rgb_frames=rgb_frames,
        camera_keys=camera_keys,
        valid_masks=valid_masks,
        atlas_size=atlas_size,
        k_handles=k_handles,
    )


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
        except FileNotFoundError:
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
            err_txt = proc.stderr.strip()
            # Compatibility fallback only when running against a pre-batch `kerf` binary that
            # rejects `WorldBakeBatchSpec` for lacking top-level `positions_f64_path`.
            if "positions_f64_path" in err_txt and "WorldBakeSpec requires" in err_txt:
                return [
                    _bake_via_rust_cli(
                        kerf_bin=kerf_bin,
                        positions_world=job["positions_world"],
                        uvs=job["uvs"],
                        triangles=job["triangles"],
                        rgb_frames=rgb_frames,
                        camera_keys=camera_keys,
                        valid_masks=job["valid_masks"],
                        object_poses=job.get("object_poses"),
                        atlas_size=atlas_size,
                        k_handles=int(job.get("k_handles", 0)),
                        estimate_lighting=bool(job.get("estimate_lighting", False)),
                    )
                    for job in object_jobs
                ]
            raise RuntimeError(f"`kerf world bake` batch failed ({proc.returncode}): {err_txt}")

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


def _bake_via_rust_cli(
    *,
    kerf_bin: str,
    positions_world: np.ndarray,
    uvs: np.ndarray,
    triangles: np.ndarray,
    rgb_frames: list[np.ndarray],
    camera_keys: list[CameraKey],
    valid_masks: list[np.ndarray | None],
    object_poses: list[SE3] | None,
    atlas_size: tuple[int, int],
    k_handles: int,
    estimate_lighting: bool,
) -> dict[str, Any]:
    aw, ah = int(atlas_size[0]), int(atlas_size[1])
    with tempfile.TemporaryDirectory(prefix="kerf_world_bake_") as td:
        tmp = Path(td)
        pos_p = tmp / "pos.f64"
        uv_p = tmp / "uv.f32"
        tri_p = tmp / "tri.u32"
        atlas_p = tmp / "atlas.rgb"
        spec_p = tmp / "specular.rgb"
        pos_p.write_bytes(np.ascontiguousarray(positions_world, dtype="<f8").tobytes())
        uv_p.write_bytes(np.ascontiguousarray(uvs, dtype="<f4").tobytes())
        tri_p.write_bytes(np.ascontiguousarray(triangles, dtype="<u4").tobytes())

        obs_specs: list[dict[str, Any]] = []
        for fi, (rgb, ck, vmask) in enumerate(zip(rgb_frames, camera_keys, valid_masks)):
            h, w, _ = rgb.shape
            rgb_p = tmp / f"obs_{fi}.rgb"
            rgb_p.write_bytes(np.ascontiguousarray(rgb, dtype=np.uint8).tobytes())
            entry: dict[str, Any] = {
                "width": int(w),
                "height": int(h),
                "rgb_path": str(rgb_p),
                "camera": ck.to_rust_dict(),
            }
            if object_poses is not None and not object_poses[fi].is_identity():
                entry["object_pose"] = object_poses[fi].to_rigid_pose_dict()
            if vmask is not None:
                m_p = tmp / f"mask_{fi}.u8"
                m_p.write_bytes(np.ascontiguousarray(vmask, dtype=np.uint8).tobytes())
                entry["valid_mask_path"] = str(m_p)
            obs_specs.append(entry)

        spec: dict[str, Any] = {
            "positions_f64_path": str(pos_p),
            "uvs_f32_path": str(uv_p),
            "triangles_u32_path": str(tri_p),
            "observations": obs_specs,
            "atlas_width": aw,
            "atlas_height": ah,
            "out_atlas_rgb_path": str(atlas_p),
            "out_specular_rgb_path": str(spec_p),
            "estimate_lighting": bool(estimate_lighting),
        }
        joints_p = tmp / "joints.u16"
        weights_p = tmp / "weights.f32"
        if k_handles > 0:
            spec["k_handles"] = int(k_handles)
            spec["out_cage_joints_path"] = str(joints_p)
            spec["out_cage_weights_path"] = str(weights_p)

        spec_p_json = tmp / "spec.json"
        spec_p_json.write_text(json.dumps(spec), encoding="utf-8")
        proc = subprocess.run(
            [kerf_bin, "world", "bake", str(spec_p_json)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"`kerf world bake` failed ({proc.returncode}): {proc.stderr.strip()}")
        report = json.loads(proc.stdout)
        return _parse_rust_bake_report(
            report,
            atlas_p=atlas_p,
            spec_p=spec_p,
            joints_p=joints_p,
            weights_p=weights_p,
            n_verts=len(positions_world),
            aw=aw,
            ah=ah,
            k_handles=k_handles,
        )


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
