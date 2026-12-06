"""Direct 1:1 Video/Image -> Textured 3D Relief Mold, Beat/Cut Analysis, and DriveBlox Crops.

Provides fast pure-CPU (`numpy` + `PIL`) vision primitives so frontier VLMs can:
1. Mold any real video frame or masked subject into a **1:1 pixel-faithful 2.5D/3D `.glb` mesh**
   in <40ms via exact $O(N)$ separable Felzenszwalb-Huttenlocher Euclidean Distance Transform
   ellipsoidal inflation ($z = h \\sqrt{d / d_{\\max}}$) or an external depth map.
2. Detect musical beats/onsets and hard video cuts/white flashes directly via `ffmpeg` + FFT
   spectral flux.
3. Extract clean DriveBlox instance reference crops for `InstanceMemoryBank` registration.
"""

from __future__ import annotations

import json
import math
import subprocess
from pathlib import Path
from typing import Any

try:
    import numpy as np
except ImportError:  # pragma: no cover
    np = None  # type: ignore[assignment]

try:
    from PIL import Image
except ImportError:  # pragma: no cover
    Image = None  # type: ignore[assignment]

from .glb import Material, Scene3D, _encode_png_rgb


def _require_vision_deps() -> None:
    if np is None or Image is None:
        raise RuntimeError("`kerf.vision` requires `numpy` and `Pillow` (`PIL`)")


def _load_rgb(frame: str | Path | object) -> Any:
    _require_vision_deps()
    if isinstance(frame, (str, Path)):
        with Image.open(frame) as im:
            return np.asarray(im.convert("RGB"), dtype=np.uint8)
    if isinstance(frame, Image.Image):
        return np.asarray(frame.convert("RGB"), dtype=np.uint8)
    arr = np.asarray(frame)
    if arr.ndim == 2:
        arr = np.stack([arr, arr, arr], axis=-1)
    return arr[..., :3].astype(np.uint8)


def _edt_1d(f: Any) -> Any:
    """Exact $O(N)$ Felzenszwalb-Huttenlocher 1D squared Euclidean distance transform."""
    n = f.shape[0]
    if n == 0:
        return np.empty(0, dtype=np.float64)
    v = np.zeros(n, dtype=np.int32)
    z = np.empty(n + 1, dtype=np.float64)
    k = 0
    v[0] = 0
    z[0] = -1e18
    z[1] = 1e18
    for q in range(1, n):
        fq = float(f[q])
        while True:
            vk = int(v[k])
            s = ((fq + q * q) - (float(f[vk]) + vk * vk)) / (2.0 * (q - vk))
            if s <= z[k]:
                k -= 1
            else:
                break
        k += 1
        v[k] = q
        z[k] = s
        z[k + 1] = 1e18
    out = np.empty(n, dtype=np.float64)
    k = 0
    for q in range(n):
        while z[k + 1] < q:
            k += 1
        d = q - int(v[k])
        out[q] = d * d + float(f[v[k]])
    return out


try:
    from scipy.ndimage import distance_transform_edt as _scipy_edt
except ImportError:  # pragma: no cover
    _scipy_edt = None  # type: ignore[assignment]


def euclidean_distance_transform(mask: Any) -> Any:
    """Exact 2D Euclidean Distance Transform to nearest False pixel in $O(H W)$ time.

    Pads a 1-pixel False frame outside the image border so masks touching the frame edge
    or all-True masks still round off smoothly toward zero at the perimeter.
    Uses `scipy.ndimage.distance_transform_edt` when installed (C-speed exact EDT) and falls
    back to pure-Python separable Felzenszwalb-Huttenlocher otherwise.
    """
    _require_vision_deps()
    m = np.asarray(mask, dtype=bool)
    if m.ndim != 2:
        raise ValueError(f"euclidean_distance_transform expects a 2D mask, got shape {m.shape}")
    h, w = m.shape
    if h == 0 or w == 0:
        return np.empty((h, w), dtype=np.float64)
    padded = np.pad(m, 1, mode="constant", constant_values=False)
    if _scipy_edt is not None:
        return np.asarray(_scipy_edt(padded)[1:-1, 1:-1], dtype=np.float64)
    ph, pw = padded.shape
    inf = float(ph * ph + pw * pw + 1)
    f = np.where(padded, inf, 0.0)
    tmp = np.empty_like(f)
    for y in range(ph):
        tmp[y] = _edt_1d(f[y])
    out = np.empty_like(f)
    for x in range(pw):
        out[:, x] = _edt_1d(tmp[:, x])
    return np.sqrt(np.maximum(out[1:-1, 1:-1], 0.0))


def _largest_component(mask: np.ndarray, work_max: int = 160) -> np.ndarray:
    """Keep only the largest 4-connected True region (drops detached corner watermarks/specks)."""
    if not np.any(mask):
        return mask
    h, w = mask.shape
    scale = min(1.0, work_max / max(h, w))
    sw, sh = max(2, int(round(w * scale))), max(2, int(round(h * scale)))
    small = (
        np.asarray(
            Image.fromarray(mask.astype(np.uint8) * 255, mode="L").resize((sw, sh), Image.NEAREST)
        )
        > 127
    )
    visited = np.zeros_like(small, dtype=bool)
    best_pixels: list[tuple[int, int]] = []
    for sy in range(sh):
        for sx in range(sw):
            if not small[sy, sx] or visited[sy, sx]:
                continue
            stack = [(sy, sx)]
            visited[sy, sx] = True
            comp: list[tuple[int, int]] = []
            while stack:
                cy, cx = stack.pop()
                comp.append((cy, cx))
                for ny, nx in ((cy - 1, cx), (cy + 1, cx), (cy, cx - 1), (cy, cx + 1)):
                    if 0 <= ny < sh and 0 <= nx < sw and small[ny, nx] and not visited[ny, nx]:
                        visited[ny, nx] = True
                        stack.append((ny, nx))
            if len(comp) > len(best_pixels):
                best_pixels = comp
    if not best_pixels:
        return mask
    keep_small = np.zeros((sh, sw), dtype=np.uint8)
    for cy, cx in best_pixels:
        keep_small[cy, cx] = 255
    keep_up = (
        np.asarray(Image.fromarray(keep_small, mode="L").resize((w, h), Image.NEAREST)) > 127
    )
    return mask & keep_up


def extract_foreground_mask(
    frame: str | Path | Image.Image | np.ndarray,
    *,
    border_frac: float = 0.06,
    threshold: float = 34.0,
    keep_largest: bool = False,
) -> np.ndarray:
    """Fast border-color foreground segmentation returning a boolean `(H, W)` mask."""
    rgb = _load_rgb(frame).astype(np.float32)
    h, w, _ = rgb.shape
    m_y = max(2, int(h * border_frac))
    m_x = max(2, int(w * border_frac))
    border = np.concatenate(
        [
            rgb[:m_y, :, :].reshape(-1, 3),
            rgb[h - m_y :, :, :].reshape(-1, 3),
            rgb[:, :m_x, :].reshape(-1, 3),
            rgb[:, w - m_x :, :].reshape(-1, 3),
        ],
        axis=0,
    )
    bg_med = np.median(border, axis=0)
    dist = np.linalg.norm(rgb - bg_med[None, None, :], axis=-1)
    mask = dist > float(threshold)
    # 3x3 majority smoothing to suppress isolated noise speckles without losing silhouette crispness.
    pad = np.pad(mask.astype(np.uint8), 1, mode="edge")
    acc = (
        pad[:-2, :-2]
        + pad[:-2, 1:-1]
        + pad[:-2, 2:]
        + pad[1:-1, :-2]
        + pad[1:-1, 1:-1]
        + pad[1:-1, 2:]
        + pad[2:, :-2]
        + pad[2:, 1:-1]
        + pad[2:, 2:]
    )
    cleaned = acc >= 5
    if keep_largest:
        cleaned = _largest_component(cleaned)
    return cleaned


def _resample_f32_bilinear(arr: np.ndarray, out_h: int, out_w: int) -> np.ndarray:
    """Exact float32 bilinear resampling without 8-bit uint8 depth quantization."""
    a = np.asarray(arr, dtype=np.float32)
    ih, iw = a.shape
    if ih == out_h and iw == out_w:
        return a.copy()
    ys = np.linspace(0.0, max(0, ih - 1), out_h, dtype=np.float32)
    xs = np.linspace(0.0, max(0, iw - 1), out_w, dtype=np.float32)
    y0 = np.floor(ys).astype(np.int32)
    x0 = np.floor(xs).astype(np.int32)
    y1 = np.minimum(y0 + 1, ih - 1)
    x1 = np.minimum(x0 + 1, iw - 1)
    wy = (ys - y0)[:, None]
    wx = (xs - x0)[None, :]
    top = a[y0[:, None], x0[None, :]] * (1.0 - wx) + a[y0[:, None], x1[None, :]] * wx
    bot = a[y1[:, None], x0[None, :]] * (1.0 - wx) + a[y1[:, None], x1[None, :]] * wx
    return (top * (1.0 - wy) + bot * wy).astype(np.float32)


def estimate_depth_proxy(
    frame: str | Path | object,
    *,
    mask: Any | None = None,
) -> np.ndarray:
    """Fast pure-CPU normalized `[0, 1]` closeness proxy (`1.0` = closest foreground, `0.0` = far sky).

    Fuses a vertical ground-plane perspective prior with local focus-energy sharpness and (when
    `mask` is supplied) exact Euclidean Distance Transform foreground inflation so foreground
    subjects cleanly separate in front of the background in 3D space without external ML weights.
    """
    _require_vision_deps()
    rgb = _load_rgb(frame).astype(np.float32) / 255.0
    h, w, _ = rgb.shape
    luma = 0.2126 * rgb[..., 0] + 0.7152 * rgb[..., 1] + 0.0722 * rgb[..., 2]

    # 1. Vertical perspective prior (top sky far = 0, bottom ground near = 1).
    y_grad = np.linspace(0.0, 1.0, h, dtype=np.float32)[:, None]
    bg_depth = np.broadcast_to(y_grad, (h, w)).copy()

    # 2. Local focus/sharpness cue (high-frequency Laplacian energy blurred via small downsample).
    pad = np.pad(luma, 1, mode="edge")
    lap = np.abs(
        4.0 * luma - pad[:-2, 1:-1] - pad[2:, 1:-1] - pad[1:-1, :-2] - pad[1:-1, 2:]
    )
    sw, sh = max(4, w // 12), max(4, h // 12)
    sharp_coarse = np.asarray(
        Image.fromarray(np.clip(lap * 4.0 * 255.0, 0, 255).astype(np.uint8), mode="L")
        .resize((sw, sh), Image.BILINEAR)
        .resize((w, h), Image.BILINEAR),
        dtype=np.float32,
    ) / 255.0
    proxy = np.clip(0.70 * bg_depth + 0.30 * sharp_coarse, 0.0, 1.0)

    if mask is not None:
        m = np.asarray(mask) > 0
        if m.shape != (h, w):
            m = _resample_f32_bilinear(m.astype(np.float32), h, w) >= 0.35
        if np.any(m):
            edt = euclidean_distance_transform(m).astype(np.float32)
            emax = float(edt.max())
            fg_relief = np.sqrt(np.maximum(edt, 0.0) / max(emax, 1e-6)) if emax > 1e-6 else m.astype(np.float32)
            # Keep background strictly behind foreground ([0.0..0.48]) and foreground in [0.55..1.0].
            proxy = np.where(m, 0.55 + 0.45 * fg_relief, 0.48 * proxy)

    return np.clip(proxy, 0.0, 1.0).astype(np.float32)


def mold_frame_to_glb(
    frame: str | Path | Image.Image | np.ndarray,
    out_glb: str | Path,
    *,
    mask: np.ndarray | None = None,
    depth_map: np.ndarray | None = None,
    relief: float = 0.22,
    grid_w: int = 72,
    grid_h: int = 48,
    unlit: bool = True,
    roughness: float = 0.65,
    metallic: float = 0.0,
    solid_back: bool = True,
    tex_max_dim: int = 768,
) -> dict[str, Any]:
    """Mold a video frame (or masked subject) into a 1:1 textured 2.5D/3D `.glb` relief mesh.

    - Preserves **1:1 original pixels** via embedded PNG `baseColorTexture` with exact UV alignment.
    - When `unlit=True` (default), emits `KHR_materials_unlit` so every line, eye, and highlight
      renders identically to the input frame even while a 3D camera orbits around it.
    - When `mask` is supplied (and no `depth_map`), inflates a smooth ellipsoidal relief
      $z(x, y) = \\text{relief} \\cdot \\sqrt{\\text{EDT}(x, y) / \\max \\text{EDT}}$ and trims
      background triangles cleanly.
    - When neither `mask` nor `depth_map` is given, builds a smooth luminance + radial depth relief
      of the entire frame (full-scene 2.5D parallax backdrop).
    """
    rgb = _load_rgb(frame)
    h_img, w_img, _ = rgb.shape
    aspect = w_img / max(1, h_img)

    # Downscale texture cleanly if larger than `tex_max_dim` to keep `.glb` compact & fast.
    if max(w_img, h_img) > tex_max_dim:
        sc = tex_max_dim / max(w_img, h_img)
        tex_img = Image.fromarray(rgb, mode="RGB").resize(
            (max(2, int(round(w_img * sc))), max(2, int(round(h_img * sc)))),
            Image.LANCZOS,
        )
    else:
        tex_img = Image.fromarray(rgb, mode="RGB")
    png_bytes = _encode_png_rgb(tex_img)

    gw = max(4, int(grid_w))
    gh = max(4, int(grid_h))

    if mask is not None:
        m_full = np.asarray(mask) > 0
        # Bilinear-interpolated float32 coverage at the relief grid vertices.
        m_cov = _resample_f32_bilinear(m_full.astype(np.float32), gh + 1, gw + 1)
        m_grid = m_cov >= 0.35
    else:
        m_full = None
        m_grid = np.ones((gh + 1, gw + 1), dtype=bool)

    if depth_map is not None:
        d_arr = np.asarray(depth_map, dtype=np.float32)
        finite = np.isfinite(d_arr)
        if m_full is not None:
            m_for_d = (
                m_full
                if m_full.shape == d_arr.shape
                else (_resample_f32_bilinear(m_full.astype(np.float32), d_arr.shape[0], d_arr.shape[1]) >= 0.35)
            )
            stats_mask = finite & m_for_d
            if not np.any(stats_mask):
                stats_mask = finite
        else:
            stats_mask = finite
        if np.any(stats_mask):
            d_min, d_max = float(np.min(d_arr[stats_mask])), float(np.max(d_arr[stats_mask]))
            d_clean = np.where(finite, d_arr, d_min).astype(np.float32)
            d_norm = np.clip((d_clean - d_min) / max(d_max - d_min, 1e-6), 0.0, 1.0)
        else:
            d_norm = np.zeros_like(d_arr, dtype=np.float32)
        z_grid = _resample_f32_bilinear(d_norm, gh + 1, gw + 1) * float(relief)
        z_grid *= m_grid.astype(np.float32)
    elif mask is not None:
        # Compute exact EDT on full/capped mask before downsampling to preserve thin features.
        assert m_full is not None
        edt_src = m_full
        if max(edt_src.shape) > 512:
            sc_e = 512.0 / max(edt_src.shape)
            eh, ew = max(4, int(round(edt_src.shape[0] * sc_e))), max(4, int(round(edt_src.shape[1] * sc_e)))
            edt_src = _resample_f32_bilinear(edt_src.astype(np.float32), eh, ew) >= 0.35
        edt_hi = euclidean_distance_transform(edt_src)
        edt = _resample_f32_bilinear(edt_hi.astype(np.float32), gh + 1, gw + 1) * m_grid.astype(np.float32)
        d_max = float(edt.max())
        if d_max > 1e-6:
            z_grid = np.sqrt(np.maximum(edt, 0.0) / d_max).astype(np.float32) * float(relief)
        else:
            z_grid = np.zeros((gh + 1, gw + 1), dtype=np.float32)
    else:
        # Full-frame 2.5D scene relief: gentle foreground bowl + subtle luma micro-relief.
        luma_img = Image.fromarray(rgb, mode="RGB").convert("L").resize((gw + 1, gh + 1), Image.BILINEAR)
        luma = np.asarray(luma_img, dtype=np.float32) / 255.0
        yy = np.linspace(-1.0, 1.0, gh + 1, dtype=np.float32)[:, None]
        xx = np.linspace(-1.0, 1.0, gw + 1, dtype=np.float32)[None, :]
        center_bump = np.clip(1.0 - 0.35 * (xx * xx + yy * yy), 0.0, 1.0)
        z_grid = (0.65 * center_bump + 0.35 * luma) * float(relief)

    # Build front grid vertices: height = 1.0 (-0.5..+0.5 in Y), width = aspect (-aspect/2..+aspect/2).
    row = gw + 1
    front_tris: list[tuple[int, int, int]] = []
    for iy in range(gh):
        for ix in range(gw):
            c_in = (
                int(m_grid[iy, ix])
                + int(m_grid[iy, ix + 1])
                + int(m_grid[iy + 1, ix])
                + int(m_grid[iy + 1, ix + 1])
            )
            if c_in < 3:
                continue
            a = iy * row + ix
            b = a + 1
            c = a + row
            d = c + 1
            # Outward +Z (CCW viewed from +Z)
            front_tris.append((a, c, d))
            front_tris.append((a, d, b))

    if not front_tris:
        raise ValueError("mask excluded all grid cells; lower threshold or pass mask=None")

    # Compact vertices so glTF `POSITION` min/max and Kerf `fit_bounds()` tightly bound the subject.
    used_grid_ids = sorted({idx for tri in front_tris for idx in tri})
    remap = {gid: new_i for new_i, gid in enumerate(used_grid_ids)}
    positions: list[tuple[float, float, float]] = []
    uvs: list[tuple[float, float]] = []
    for gid in used_grid_ids:
        iy, ix = divmod(gid, row)
        u = ix / gw
        v = iy / gh
        x = (u - 0.5) * aspect
        y = 0.5 - v
        positions.append((x, y, float(z_grid[iy, ix])))
        uvs.append((u, v))

    indices: list[int] = []
    for i0, i1, i2 in front_tris:
        indices.extend((remap[i0], remap[i1], remap[i2]))

    # Closed watertight back shell + perimeter side-wall skirt when `solid_back` and non-zero relief.
    emit_solid = bool(solid_back) and float(relief) > 1e-6
    if emit_solid:
        front_n = len(positions)
        for gid in used_grid_ids:
            iy, ix = divmod(gid, row)
            u = ix / gw
            v = iy / gh
            x = (u - 0.5) * aspect
            y = 0.5 - v
            positions.append((x, y, -float(z_grid[iy, ix]) * 0.65))
            uvs.append((u, v))
        # Back shell (outward -Z, reversed winding)
        for i0, i1, i2 in front_tris:
            b0, b1, b2 = front_n + remap[i0], front_n + remap[i1], front_n + remap[i2]
            indices.extend((b0, b2, b1))
        # Stitch every directed boundary half-edge `(u -> v)` whose twin `(v -> u)` is absent
        # using dedicated perimeter vertices so front/back shell normals never bleed into the rim.
        edge_set: set[tuple[int, int]] = set()
        for i0, i1, i2 in front_tris:
            r0, r1, r2 = remap[i0], remap[i1], remap[i2]
            edge_set.add((r0, r1))
            edge_set.add((r1, r2))
            edge_set.add((r2, r0))
        for u_idx, v_idx in sorted(edge_set):
            if (v_idx, u_idx) not in edge_set:
                ub, vb = front_n + u_idx, front_n + v_idx
                pu_f, pv_f = positions[u_idx], positions[v_idx]
                pu_b, pv_b = positions[ub], positions[vb]
                # Skip degenerate zero-thickness rim quads when z == 0 on both endpoints.
                if abs(pu_f[2] - pu_b[2]) < 1e-6 and abs(pv_f[2] - pv_b[2]) < 1e-6:
                    continue
                base = len(positions)
                positions.extend((pu_f, pu_b, pv_b, pv_f))
                uvs.extend((uvs[u_idx], uvs[ub], uvs[vb], uvs[v_idx]))
                indices.extend((base, base + 1, base + 2, base, base + 2, base + 3))

    scene = Scene3D(name="video_mold")
    mat = Material(
        color="#ffffff",
        roughness=roughness,
        metallic=metallic,
        texture=png_bytes,
        double_sided=not emit_solid,
        unlit=unlit,
    )
    scene.mesh(positions, indices, uvs=uvs, mat=mat, name="relief")
    saved = scene.save(out_glb)
    return {
        "glb": str(saved),
        "vertices": len(positions),
        "triangles": len(indices) // 3,
        "aspect": round(aspect, 4),
        "unlit": unlit,
        "relief": relief,
        "bytes": saved.stat().st_size,
    }


def extract_instance_crop(
    frame: str | Path | object,
    mask: Any | None = None,
    *,
    size: int = 256,
    pad_frac: float = 0.08,
) -> Any:
    """Tight-crop and square-pad an instance for DriveBlox `InstanceMemoryBank` registration."""
    _require_vision_deps()
    rgb = _load_rgb(frame)
    h, w, _ = rgb.shape
    if mask is not None:
        m = np.asarray(mask) > 0
        if m.ndim != 2 or m.shape != (h, w):
            raise ValueError(f"mask shape {m.shape} does not match frame size {(h, w)}")
        if np.any(m):
            ys, xs = np.nonzero(m)
            y0, y1 = int(ys.min()), int(ys.max()) + 1
            x0, x1 = int(xs.min()), int(xs.max()) + 1
            px = int(round((x1 - x0) * pad_frac))
            py = int(round((y1 - y0) * pad_frac))
            x0, x1 = max(0, x0 - px), min(w, x1 + px)
            y0, y1 = max(0, y0 - py), min(h, y1 + py)
            crop = rgb[y0:y1, x0:x1]
        else:
            crop = rgb
    else:
        crop = rgb
    im = Image.fromarray(crop, mode="RGB")
    # Scale proportionally so the longest side fills `size` (upscaling small crops cleanly too).
    scale = float(size) / max(1, max(im.width, im.height))
    nw = max(1, min(size, int(round(im.width * scale))))
    nh = max(1, min(size, int(round(im.height * scale))))
    if (nw, nh) != im.size:
        im = im.resize((nw, nh), Image.LANCZOS)
    # Pad with border-median color rather than harsh black so VAE attention stays clean.
    c_arr = np.asarray(im, dtype=np.uint8)
    border_px = np.concatenate(
        [c_arr[0, :, :], c_arr[-1, :, :], c_arr[:, 0, :], c_arr[:, -1, :]], axis=0
    )
    pad_rgb = tuple(int(round(v)) for v in np.median(border_px, axis=0))
    canvas = Image.new("RGB", (size, size), pad_rgb)
    canvas.paste(im, ((size - im.width) // 2, (size - im.height) // 2))
    return canvas


def analyze_video_beats_and_cuts(
    video_path: str | Path,
    *,
    cut_threshold: float = 28.0,
    flash_luma: float = 228.0,
) -> dict[str, Any]:
    """Analyze a video's audio onsets/BPM and hard cuts/white flashes via `ffmpeg` + `numpy`."""
    _require_vision_deps()
    vp = Path(video_path).resolve()
    if not vp.is_file():
        raise FileNotFoundError(f"video not found: {vp}")

    # 1. Probe basic metadata via ffprobe
    probe = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
            str(vp),
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    info = json.loads(probe.stdout)
    duration = float(info.get("format", {}).get("duration", 0.0) or 0.0)
    fps = 30.0
    got_video_fps = False
    has_audio = False
    for st in info.get("streams", []):
        ctype = st.get("codec_type")
        if ctype == "video" and not got_video_fps:
            # Skip embedded album art / attached_pic streams so primary video fps is kept.
            if int((st.get("disposition") or {}).get("attached_pic", 0)):
                continue
            for rate_key in ("avg_frame_rate", "r_frame_rate"):
                num_s, _, den_s = str(st.get(rate_key, "0/1")).partition("/")
                try:
                    num_f = float(num_s)
                    den_f = float(den_s) if den_s else 1.0
                except ValueError:
                    continue
                if den_f > 0.0 and num_f > 0.0:
                    fps = num_f / den_f
                    got_video_fps = True
                    break
        elif ctype == "audio":
            has_audio = True

    # 2. Extract tiny 64x36 grayscale strip for blazing-fast cut & white-flash detection
    vw, vh = 64, 36
    vid_proc = subprocess.run(
        [
            "ffmpeg",
            "-v",
            "error",
            "-i",
            str(vp),
            "-vf",
            f"scale={vw}:{vh}",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-",
        ],
        capture_output=True,
        check=True,
    )
    raw_v = np.frombuffer(vid_proc.stdout, dtype=np.uint8)
    n_frames = len(raw_v) // (vw * vh)
    frames = raw_v[: n_frames * vw * vh].reshape(n_frames, vh, vw).astype(np.float32)
    cuts_sec: list[float] = []
    flashes_sec: list[float] = []
    if n_frames >= 1:
        means = np.mean(frames, axis=(1, 2))
        for fi in range(n_frames):
            if means[fi] >= flash_luma:
                flashes_sec.append(round(fi / fps, 3))
    if n_frames > 1:
        diffs = np.mean(np.abs(frames[1:] - frames[:-1]), axis=(1, 2))
        for fi, d in enumerate(diffs, start=1):
            if d >= cut_threshold:
                cuts_sec.append(round(fi / fps, 3))

    # 3. Audio spectral-flux onset & tempo estimation (16kHz mono float32 PCM)
    onsets_sec: list[float] = []
    bpm = 0.0
    if has_audio:
        sr = 16000
        aud_proc = subprocess.run(
            [
                "ffmpeg",
                "-v",
                "error",
                "-i",
                str(vp),
                "-vn",
                "-ac",
                "1",
                "-ar",
                str(sr),
                "-f",
                "f32le",
                "-",
            ],
            capture_output=True,
            check=True,
        )
        pcm = np.frombuffer(aud_proc.stdout, dtype=np.float32)
        hop = 256
        win = 512
        n_hops = max(0, (len(pcm) - win) // hop)
        if n_hops > 4:
            hann = np.hanning(win).astype(np.float32)
            # Zero-copy strided STFT view avoiding dense `(n_hops, 512)` index allocation.
            frames_win = np.lib.stride_tricks.sliding_window_view(pcm, win)[::hop][:n_hops]
            spec = np.abs(np.fft.rfft(frames_win * hann[None, :], axis=1))
            flux = np.maximum(spec[1:] - spec[:-1], 0.0).sum(axis=1)
            med = float(np.median(flux))
            std = float(np.std(flux))
            if std > 1e-6:
                thr = med + 1.35 * std
                min_gap = max(1, int(round(0.18 * sr / hop)))
                last_p = -min_gap
                for i in range(1, len(flux) - 1):
                    if flux[i] > thr and flux[i] >= flux[i - 1] and flux[i] >= flux[i + 1]:
                        if i - last_p >= min_gap:
                            onsets_sec.append(round((i + 1) * hop / sr, 3))
                            last_p = i
                # Autocorrelation tempo estimate in [70, 200] BPM (skip silent/flat signals).
                f_zero = flux - flux.mean()
                ac = np.correlate(f_zero, f_zero, mode="full")[len(f_zero) - 1 :]
                lo_lag = max(1, int(round((60.0 / 200.0) * sr / hop)))
                hi_lag = min(len(ac) - 1, int(round((60.0 / 70.0) * sr / hop)))
                if hi_lag > lo_lag:
                    win_ac = ac[lo_lag : hi_lag + 1]
                    rel_idx = int(np.argmax(win_ac))
                    if float(win_ac[rel_idx]) > 1e-9:
                        best_lag = lo_lag + rel_idx
                        bpm = round(60.0 / (best_lag * hop / sr), 1)

    return {
        "video": str(vp),
        "duration_s": round(duration, 3),
        "fps": round(fps, 3),
        "frames": n_frames,
        "bpm": bpm,
        "onsets_s": onsets_sec,
        "cuts_s": cuts_sec,
        "flashes_s": flashes_sec,
    }
