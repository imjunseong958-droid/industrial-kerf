"""Direct 1:1 Video/Image -> Textured 3D Relief Mold, Beat/Cut Analysis, and DriveBlox Crops.

What is worked out of a picture here is worked out by the engine; this module hands it the
pixels (`numpy` + `PIL`) and writes what comes back:
1. Mold any real video frame or masked subject into a **1:1 pixel-faithful 2.5D/3D `.glb` mesh**,
   its relief rounded from a mask or taken from a depth map (`kerf picture`).
2. Read a video's beats, onsets, cuts and white flashes (`kerf index`).
3. Extract clean DriveBlox instance reference crops for `InstanceMemoryBank` registration.
"""

from __future__ import annotations

import json
import math
import tempfile
import warnings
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
from .project import _find_kerf_bin, _kerf_ran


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


def _asked_of_the_engine(
    op: str,
    rgb: Any,
    planes: dict[str, Any],
    outs: dict[str, tuple[str, Any]],
    **asked: Any,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """What `kerf picture` makes of `rgb` for one `op`: its report, and each file of `outs`
    (a spec key to the file's name and NumPy dtype) read back. `planes` are pictures passed
    beside it or, with no `rgb`, in its place: a spec key to an array of bytes or `float32`."""
    with tempfile.TemporaryDirectory(prefix="kerf_picture_") as td:
        tmp = Path(td)
        spec: dict[str, Any] = {"op": op, **asked}
        if rgb is not None:
            if rgb.ndim != 3 or rgb.shape[2] != 3:
                raise ValueError(f"a frame is grey or has three colours or more, got shape {rgb.shape}")
            np.ascontiguousarray(rgb, dtype=np.uint8).tofile(tmp / "rgb.u8")
            spec.update(rgb_path="rgb.u8", width=rgb.shape[1], height=rgb.shape[0])
        for key, plane in planes.items():
            name = f"{key}.bin"
            np.ascontiguousarray(plane).tofile(tmp / name)
            spec[key] = {"path": name, "width": plane.shape[1], "height": plane.shape[0]}
        for key, (name, _dtype) in outs.items():
            spec[key] = name
        spec_p = tmp / "picture.json"
        spec_p.write_text(json.dumps(spec), encoding="utf-8")
        said = json.loads(_kerf_ran(_find_kerf_bin(), ["picture", str(spec_p)]).stdout)
        return said, {key: np.fromfile(tmp / name, dtype=dtype) for key, (name, dtype) in outs.items()}


def _mask_plane(mask: Any) -> Any:
    """A mask as the engine reads one: a 2D array of bytes, 255 where it is on."""
    m = np.asarray(mask) > 0
    if m.ndim != 2 or m.size == 0:
        raise ValueError(f"a mask is a 2D array with pixels in it, got shape {m.shape}")
    return m.astype(np.uint8) * 255


def extract_foreground_mask(
    frame: str | Path | Image.Image | np.ndarray,
    *,
    border_frac: float = 0.06,
    threshold: float = 34.0,
    keep_largest: bool = False,
) -> np.ndarray:
    """What of a frame is not the colour of its border, as a boolean `(H, W)` mask, found by
    the engine (`kerf picture`). `keep_largest` keeps only the largest piece."""
    rgb = _load_rgb(frame)
    h, w, _ = rgb.shape
    if not (math.isfinite(border_frac) and math.isfinite(threshold)):
        raise ValueError("`border_frac` and `threshold` are finite numbers")
    _said, read = _asked_of_the_engine(
        "mask",
        rgb,
        {},
        {"out": ("mask.u8", np.uint8)},
        border_frac=float(border_frac),
        threshold=float(threshold),
        keep_largest=bool(keep_largest),
    )
    return read["out"].reshape(h, w) > 0


def _resized(what: str, plane: Any, out_h: int, out_w: int, dtype: Any, **asked: Any) -> Any:
    """`plane` at `out_h` by `out_w`, resized by the engine (`kerf picture`) as `what` it holds
    is: `rgb`, `depth` or `mask`."""
    if out_h < 1 or out_w < 1 or plane.shape[0] < 1 or plane.shape[1] < 1:
        raise ValueError(f"nothing of shape {plane.shape[:2]} is resized to {(out_h, out_w)}")
    _said, read = _asked_of_the_engine(
        "resize",
        None,
        {"src": plane},
        {"out": ("out.bin", dtype)},
        what=what,
        width=int(out_w),
        height=int(out_h),
        **asked,
    )
    return read["out"].reshape((out_h, out_w) + plane.shape[2:])


def _resample_f32_bilinear(arr: np.ndarray, out_h: int, out_w: int) -> np.ndarray:
    """`arr` as `float32` at another size, read between its values from corner to corner."""
    a = np.asarray(arr, dtype="<f4")
    if a.ndim != 2:
        raise ValueError(f"a depth is a 2D array, got shape {a.shape}")
    if a.shape == (out_h, out_w):
        return a.astype(np.float32)
    return _resized("depth", a, out_h, out_w, "<f4").astype(np.float32)


def _resized_mask(mask: Any, out_h: int, out_w: int, covered: float) -> Any:
    """A boolean mask at another size: on where the mask covers `covered` of a place or more."""
    m = np.asarray(mask, dtype=bool)
    if m.ndim != 2:
        raise ValueError(f"a mask is a 2D array, got shape {m.shape}")
    if m.shape == (out_h, out_w):
        return m
    return _resized("mask", m.astype(np.uint8) * 255, out_h, out_w, np.uint8, covered=covered) > 0


def _resized_rgb(rgb: Any, out_h: int, out_w: int) -> Any:
    """An RGB picture of bytes at another size, kept sharp."""
    if rgb.shape[:2] == (out_h, out_w):
        return rgb
    return _resized("rgb", np.asarray(rgb, dtype=np.uint8), out_h, out_w, np.uint8)


def estimate_depth_proxy(
    frame: str | Path | object,
    *,
    mask: Any | None = None,
) -> np.ndarray:
    """A guess of how near each pixel of a frame is, `float32` in `[0, 1]` (`1.0` nearest),
    made by the engine (`kerf picture`) from the frame alone: lower in the frame and sharper
    is nearer, and what `mask` covers stands in front of the rest, rounded toward its middle."""
    rgb = _load_rgb(frame)
    h, w, _ = rgb.shape
    planes = {} if mask is None else {"mask": _mask_plane(mask)}
    _said, read = _asked_of_the_engine("nearness", rgb, planes, {"out": ("near.f32", "<f4")})
    return read["out"].reshape(h, w).astype(np.float32)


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

    The mesh is the engine's (`kerf picture`); the frame is its texture.

    - Preserves **1:1 original pixels** via embedded PNG `baseColorTexture` with exact UV alignment.
    - When `unlit=True` (default), emits `KHR_materials_unlit` so every line, eye, and highlight
      renders identically to the input frame even while a 3D camera orbits around it.
    - When `mask` is supplied (and no `depth_map`), the relief is rounded: highest where the
      mask is deepest, and the triangles outside the mask are left out.
    - With a `depth_map` (more being nearer), the relief follows it.
    - When neither `mask` nor `depth_map` is given, the whole frame is a gentle bowl with its
      brightness as a fine relief (a 2.5D parallax backdrop).
    - `grid_w` and `grid_h` are from 4 to 4096 cells, and at most 1,048,576 together.
    """
    rgb = _load_rgb(frame)
    h_img, w_img, _ = rgb.shape
    aspect = w_img / max(1, h_img)

    # Downscale texture cleanly if larger than `tex_max_dim` to keep `.glb` compact & fast.
    if max(w_img, h_img) > tex_max_dim:
        sc = tex_max_dim / max(w_img, h_img)
        tex_img = Image.fromarray(
            _resized_rgb(rgb, max(2, int(round(h_img * sc))), max(2, int(round(w_img * sc)))),
            mode="RGB",
        )
    else:
        tex_img = Image.fromarray(rgb, mode="RGB")
    png_bytes = _encode_png_rgb(tex_img)

    if not math.isfinite(relief):
        raise ValueError("`relief` is a finite number")
    planes: dict[str, Any] = {}
    if mask is not None:
        planes["mask"] = _mask_plane(mask)
    if depth_map is not None:
        depth = np.asarray(depth_map, dtype="<f4")
        if depth.ndim != 2 or depth.size == 0:
            raise ValueError(f"a depth map is a 2D array with pixels in it, got shape {depth.shape}")
        planes["depth"] = depth
    said, read = _asked_of_the_engine(
        "mold",
        rgb,
        planes,
        {
            "out_positions": ("positions.f64", "<f8"),
            "out_uvs": ("uvs.f64", "<f8"),
            "out_indices": ("indices.u32", "<u4"),
        },
        relief=float(relief),
        grid=[max(4, int(grid_w)), max(4, int(grid_h))],
        solid_back=bool(solid_back),
    )
    if not said["triangles"]:
        raise ValueError("mask excluded all grid cells; lower threshold or pass mask=None")
    positions = [tuple(p) for p in read["out_positions"].reshape(-1, 3).tolist()]
    uvs = [tuple(uv) for uv in read["out_uvs"].reshape(-1, 2).tolist()]
    indices = read["out_indices"].tolist()

    scene = Scene3D(name="video_mold")
    mat = Material(
        color="#ffffff",
        roughness=roughness,
        metallic=metallic,
        texture=png_bytes,
        double_sided=not said["closed"],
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
    """Tight-crop and square-pad an instance for DriveBlox `InstanceMemoryBank` registration:
    what `mask` covers of the frame with a margin of `pad_frac`, as large as fits a square of
    `size` pixels (1 to 8192), on the colour of its own border. Cut by the engine
    (`kerf picture`)."""
    _require_vision_deps()
    rgb = _load_rgb(frame)
    h, w, _ = rgb.shape
    size = int(size)
    if not math.isfinite(pad_frac):
        raise ValueError("`pad_frac` is a finite number")
    planes: dict[str, Any] = {}
    if mask is not None:
        m = np.asarray(mask) > 0
        if m.ndim != 2 or m.shape != (h, w):
            raise ValueError(f"mask shape {m.shape} does not match frame size {(h, w)}")
        planes["mask"] = m.astype(np.uint8) * 255
    _said, read = _asked_of_the_engine(
        "crop",
        rgb,
        planes,
        {"out": ("crop.u8", np.uint8)},
        size=size,
        pad_frac=float(pad_frac),
    )
    return Image.fromarray(read["out"].reshape(size, size, 3), mode="RGB")


def analyze_video_beats_and_cuts(
    video_path: str | Path,
    *,
    cut_threshold: float | None = None,
    flash_luma: float = 228.0,
) -> dict[str, Any]:
    """A video's cuts, white flashes, onsets, beats and tempo, as the engine reads them
    (`kerf index`): nothing is computed here, and no `numpy` is needed.

    `flash_luma` is the mean grey, of 255, a frame is a flash at or above. The engine finds
    cuts by its own scene detection, so `cut_threshold` is no longer read.

    Times are in seconds. Beside what this always gave (`bpm`, `onsets_s`, `cuts_s`,
    `flashes_s`), the engine's beat grid and drum hits are there: `beats_s`, `kicks_s`,
    `snares_s`, the pauses in the sound as `pauses_s`, and `tempo_confidence` (0 to 1; 0
    with no steady tempo, when `bpm` is 0 too).
    """
    vp = Path(video_path).resolve()
    if not vp.is_file():
        raise FileNotFoundError(f"video not found: {vp}")
    if cut_threshold is not None:
        warnings.warn(
            "`cut_threshold` is no longer read: the engine finds cuts by its own scene detection",
            DeprecationWarning,
            stacklevel=2,
        )
    ran = _kerf_ran(_find_kerf_bin(), ["index", str(vp), f"--flash-luma={float(flash_luma)!r}"])
    said = json.loads(ran.stdout)
    duration = float(said.get("duration") or 0.0)
    fps = float(said.get("rate") or 0.0)
    tempo = said.get("tempo") or {}

    def seconds(times: Any) -> list[float]:
        return [round(float(t), 3) for t in times or []]

    return {
        "video": str(vp),
        "duration_s": round(duration, 3),
        "fps": round(fps, 3),
        "frames": int(round(duration * fps)),
        "bpm": round(float(tempo.get("bpm") or 0.0), 1),
        "tempo_confidence": round(float(tempo.get("confidence") or 0.0), 3),
        "onsets_s": seconds(said.get("onsets")),
        "beats_s": seconds(said.get("beats")),
        "kicks_s": seconds(said.get("kicks")),
        "snares_s": seconds(said.get("snares")),
        "cuts_s": seconds(said.get("cuts")),
        "flashes_s": seconds(said.get("flashes")),
        "pauses_s": [[round(float(a), 3), round(float(b), 3)] for a, b in said.get("pauses") or []],
    }
