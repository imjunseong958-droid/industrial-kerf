"""Wan 2.1 VACE 1.3B, through diffusers' WanVACEPipeline: a shot that follows a guide Kerf draws
(its depth, its ids, its picture), from a first frame or with pictures to look like, as a prompt
says. What it takes is said here and nowhere else.

Its weights are the single files Wan is published as, in `KERF_GEN_WAN_VACE` (by default
`/workspace/models/wan-vace-1.3b`): `wan2.1_vace_1.3B_fp16.safetensors`,
`umt5_xxl_fp16.safetensors` and `wan_2.1_vae.safetensors`, with diffusers' configs and the
tokenizer beside them in `diffusers/`, from `Wan-AI/Wan2.1-VACE-1.3B-diffusers`.

A line can set `steps` (30), `guidance` (5), `strength`, how closely the guide is followed (1),
and `negative`, what the picture should not have.

Of `regions` it reads the prompts alone, said after the line's own: no region's mask is read,
so what a clip says it is describes the shot and is not held to where the clip is.
"""
import hashlib
import math
import os
import random
import re
import subprocess
import sys
import threading

# MIOpen searches every way to run a convolution the first time it meets one, which takes
# minutes for the VAE's; FAST takes the first that works.
os.environ.setdefault("MIOPEN_FIND_MODE", "FAST")

from . import BG, BUNDLE, MASK, PROJECTED, TRUST, Stopped  # noqa: E402

NAME = "wan-vace"
WIDTH, HEIGHT = 832, 480
RATE = 16
FRAMES = 81
SECONDS = (FRAMES - 1) / RATE
STEPS = 30
GUIDANCE = 5.0
NEGATIVE = (
    "bright colors, overexposed, static, blurred details, subtitles, style, artwork, painting, "
    "picture, still, overall gray, worst quality, low quality, JPEG artifacts, ugly, deformed, "
    "extra fingers, poorly drawn hands, poorly drawn face, mutated, disfigured, misshapen limbs, "
    "fused fingers, still picture, cluttered background, three legs, many people in the "
    "background, walking backwards"
)

SPEC = {
    "about": "Wan 2.1 VACE 1.3B: multi-pass 3D guide (clay + depth + normals + motion + ids + optional projected appearance) with Lagrangian homotopy preview",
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
        # Of a region only what it says it is, which the prompt ends with (`prompt_of`): where
        # the guide shows it, its mask, is not read.
        "regions",
    ],
    "more": {
        "steps": STEPS,
        "guidance": GUIDANCE,
        "strength": 1.0,
        "trust_floor": 0.35,
        "trust_mode": "latent",
        "projected_weight": 1.0,
        "projected_trust_threshold": 0.15,
        "coarse_cutoff": 0.0,
        "coarse_tail": 1.0,
        "multipass_fusion": 0.15,
        "cfg_min_sigma": 0.0,
        "bg_preserve": "auto",
        "rg_handoff": True,
        "auto_lighting": True,
        "halo_px": 12,
        "shadow_px": 14,
        "window_frames": 21,
        "window_overlap": 5,
        "color_lock": True,
        "color_lock_strength": 0.60,
        "preview": False,
        "warm_start": True,
        "warm_steps": 2,
        "warm_sigma": None,
        "decode": "vae",
        "session": "",
        "edit_lambda": 0.0,
        "region_lambdas": "",
        "checkpoint_steps": "",
        "fork_branch": "",
        "reentry_step": 0,
        "code_only": False,
        "memory_bank": "",
        "memory_write": True,
        "memory_strength": 0.35,
        "negative": "",
    },
}

STILLS = (".png", ".jpg", ".jpeg", ".webp")

_pipe = None
_loading = threading.Lock()
_prompt_cache = {}
_PROMPT_CACHE_MAX = 8
_inactive_cache = {}
_INACTIVE_CACHE_MAX = 8
_ref_cache = {}
_REF_CACHE_MAX = 16
_homotopy_cache = {}
_HOMOTOPY_CACHE_MAX = 4
_last_stats = {}


def last_stats():
    """Telemetry from the most recent `generate` call (cache hits, homotopy warm-start, timings)."""
    return dict(_last_stats)


def _lru_put(cache, max_len, key, value):
    if key in cache:
        cache.pop(key)
    elif len(cache) >= max_len:
        cache.pop(next(iter(cache)))
    cache[key] = value


def _file_fingerprint(path):
    if not path:
        return None
    try:
        st = os.stat(path)
        return (os.path.abspath(path), st.st_mtime_ns, st.st_size)
    except OSError:
        return (os.path.abspath(path), 0, 0)


def _encode_prompt_cached(pipe, prompt, negative_prompt, use_cfg):
    """Cache UMT5-XXL text embeddings so interactive preview tweaks skip the 11 GB text encoder."""
    import torch

    key = (prompt, negative_prompt if use_cfg else None, bool(use_cfg))
    cached = _prompt_cache.get(key)
    if cached is not None:
        return cached
    with torch.no_grad():
        pos, neg = pipe.encode_prompt(
            prompt=prompt,
            negative_prompt=negative_prompt if use_cfg else None,
            do_classifier_free_guidance=bool(use_cfg),
            num_videos_per_prompt=1,
            device=pipe._execution_device,
            dtype=pipe.transformer.dtype,
        )
    _lru_put(_prompt_cache, _PROMPT_CACHE_MAX, key, (pos, neg))
    return pos, neg


def weights():
    return os.environ.get("KERF_GEN_WAN_VACE", "/workspace/models/wan-vace-1.3b")


def ffmpeg():
    return os.environ.get("KERF_GEN_FFMPEG", "ffmpeg")


def prepare():
    """Load the pipeline onto the GPU, once: a server does it before it listens."""
    global _pipe
    with _loading:
        if _pipe is not None:
            return _pipe
        import torch
        from diffusers import (
            AutoencoderKLWan,
            UniPCMultistepScheduler,
            WanVACEPipeline,
            WanVACETransformer3DModel,
        )
        from safetensors.torch import load_file
        from transformers import AutoTokenizer, UMT5EncoderModel

        folder = weights()
        configs = os.path.join(folder, "diffusers")
        print(f"loading {NAME} from {folder}", file=sys.stderr, flush=True)
        transformer = WanVACETransformer3DModel.from_single_file(
            os.path.join(folder, "wan2.1_vace_1.3B_fp16.safetensors"),
            config=configs,
            subfolder="transformer",
            torch_dtype=torch.bfloat16,
        )
        vae = AutoencoderKLWan.from_single_file(
            os.path.join(folder, "wan_2.1_vae.safetensors"),
            config=configs,
            subfolder="vae",
            torch_dtype=torch.float32,
        )
        text_encoder = UMT5EncoderModel.from_pretrained(
            None,
            config=UMT5EncoderModel.config_class.from_pretrained(os.path.join(configs, "text_encoder")),
            state_dict=load_file(os.path.join(folder, "umt5_xxl_fp16.safetensors")),
            torch_dtype=torch.bfloat16,
        )
        pipe = WanVACEPipeline(
            tokenizer=AutoTokenizer.from_pretrained(os.path.join(configs, "tokenizer")),
            text_encoder=text_encoder,
            vae=vae,
            scheduler=UniPCMultistepScheduler.from_pretrained(os.path.join(configs, "scheduler")),
            transformer=transformer,
        )
        _pipe = pipe.to("cuda")
        print(f"{NAME} is loaded", file=sys.stderr, flush=True)
        return _pipe


MAX_LONG_FRAMES = 481  # 30s at 16 fps (Wan causal-VAE 4k + 1)


def frames_for(seconds, max_frames=None):
    """How many frames a shot of `seconds` is: Wan makes 4k + 1.

    Supports multi-window long videos up to `MAX_LONG_FRAMES` (30s at 16 fps); callers requesting
    a single-window clip can pass `max_frames=FRAMES` (81).
    """
    if not seconds:
        return FRAMES
    wanted = round(float(seconds) * RATE / 4) * 4 + 1
    cap = int(max_frames) if max_frames is not None else MAX_LONG_FRAMES
    return max(5, min(cap, wanted))


def size_of(request):
    """The size a request asks, each side a multiple of 16, else the model's own."""
    size = request.get("size")
    if not size:
        return WIDTH, HEIGHT
    width, height = (max(16, int(side) // 16 * 16) for side in size)
    return width, height


def prompt_of(request):
    """The prompt, with what clips of the guide say they are after it. That is all of `regions`
    this model reads: a region's mask, where the guide shows it, places nothing."""
    said = [request.get("prompt") or ""]
    said += [region["prompt"] for region in request.get("regions") or [] if region.get("prompt")]
    return ". ".join(part.strip().rstrip(".") for part in said if part.strip())


def fit(image, width, height, resample=None):
    """`image` filling `width` x `height`, what is over cut off evenly."""
    from PIL import Image

    if resample is None:
        resample = Image.LANCZOS
    image = image.convert("RGB")
    scale = max(width / image.width, height / image.height)
    resized = image.resize(
        (max(width, round(image.width * scale)), max(height, round(image.height * scale))),
        resample,
    )
    left = (resized.width - width) // 2
    top = (resized.height - height) // 2
    return resized.crop((left, top, left + width, top + height))


def _is_still_image(path):
    """Detect PNG/JPEG/WebP either by extension or by magic bytes (for extensionless SHA-256 blobs)."""
    if os.path.splitext(path)[1].lower() in STILLS:
        return True
    try:
        with open(path, "rb") as f:
            head = f.read(12)
    except OSError:
        return False
    return (
        head.startswith(b"\x89PNG\r\n\x1a\n")
        or head.startswith(b"\xff\xd8\xff")
        or (head[:4] == b"RIFF" and head[8:12] == b"WEBP")
    )


def _is_kpb_bundle(path):
    """Detect a lossless Kerf Pass Bundle (`.kpb`) by extension or `KPB1` magic bytes
    (required for extensionless SHA-256 blobs stored by `kerf_gen.server`)."""
    if not path:
        return False
    if str(path).lower().endswith(".kpb"):
        return True
    try:
        with open(path, "rb") as f:
            return f.read(4) == b"KPB1"
    except OSError:
        return False


def read_frames(path, width, height, count, resample=None):
    """The first `count` frames of the video (or still image) at `path`, filling `width` x `height`
    at the model's rate; the last is held where it is shorter."""
    import numpy as np
    from PIL import Image

    if _is_still_image(path):
        img = fit(Image.open(path), width, height, resample=resample)
        return [img] * max(1, int(count))

    picture = (
        f"scale={width}:{height}:force_original_aspect_ratio=increase,crop={width}:{height},fps={RATE}"
    )
    read = subprocess.run(
        [ffmpeg(), "-hide_banner", "-loglevel", "error", "-i", path, "-vf", picture,
         "-frames:v", str(count), "-f", "rawvideo", "-pix_fmt", "rgb24", "-"],
        capture_output=True,
    )
    if read.returncode != 0:
        raise RuntimeError(f"the guide does not read: {read.stderr.decode(errors='replace').strip()}")
    frames = np.frombuffer(read.stdout, dtype=np.uint8).reshape(-1, height, width, 3)
    if len(frames) == 0:
        raise RuntimeError("the guide has no frames")
    images = [Image.fromarray(frame) for frame in frames]
    while len(images) < count:
        images.append(images[-1])
    return images


def number(more, name, default):
    try:
        val = float(more.get(name, default))
    except (TypeError, ValueError):
        raise RuntimeError(f"`{name}={more.get(name)}` is not a number")
    if not math.isfinite(val):
        raise RuntimeError(f"`{name}={more.get(name)}` must be finite")
    return val


def apply_epistemic_trust(video, trust_frames, keep_first=False, floor=0.35):
    """Spatially weight guide contrast toward neutral VACE grey (127) by per-pixel epistemic trust.

    Pixels with trust=255 (confirmed proxy/source subject core or intentional VFX) retain 100% of
    the structural guide; boundary mismatch bands (150) and rough backgrounds (96) are softly
    attenuated toward neutral grey so the diffusion prior refines boundaries using Frame 0 instead
    of copying coarse proxy silhouettes. Frame 0 is preserved untouched when `keep_first=True`.
    """
    import numpy as np
    from PIL import Image

    floor = max(0.0, min(1.0, float(floor)))
    weighted = []
    for idx, frame in enumerate(video):
        if keep_first and idx == 0:
            weighted.append(frame)
            continue
        trust = trust_frames[min(idx, len(trust_frames) - 1)].convert("L")
        if trust.size != frame.size:
            trust = trust.resize(frame.size, Image.BILINEAR)
        t = np.asarray(trust, dtype=np.float32) / 255.0
        w = (floor + (1.0 - floor) * t)[..., None]
        g = np.asarray(frame.convert("RGB"), dtype=np.float32)
        blended = np.clip(127.0 + w * (g - 127.0), 0.0, 255.0).round().astype(np.uint8)
        weighted.append(Image.fromarray(blended, mode="RGB"))
    return weighted


def apply_projected_epistemic_gating(
    video,
    projected_frames,
    trust_frames=None,
    keep_first=False,
    trust_threshold=0.15,
    weight=1.0,
    occ_list=None,
):
    """Blend calibrated camera-projected RGB radiance (`projected_frames`) into the structural
    guide (`video`) using a $C^1$ Hermite smoothstep gate driven by continuous epistemic trust.

    - Pixels with trust `t <= trust_threshold` (unobserved / occluded / background regions) retain
      the structural clay/neutral guide verbatim (`gate = 0`) so diffusion inpaints them cleanly.
    - Pixels with trust `t = 1` receive `weight * projected + (1 - weight) * guide` (100%
      calibrated projected appearance when `weight = 1.0`, unless `trust_threshold >= 1.0`).
    - When `occ_list` is provided (from `use_bg_preserve=True`), gating is restricted strictly to
      occupied 3D foreground pixels so the neutral-gray edit halo and shadow apron remain clean.
    - When `trust_frames` is `None`, falls back to a smooth noise-tolerant support ramp over
      `max(RGB) in [2, 8]` so lossy H.264/JPEG black background noise does not bleed through.
    - Frame 0 is preserved untouched (in RGB mode) when `keep_first=True`.
    """
    import numpy as np
    from PIL import Image

    w_raw = float(weight)
    tau_raw = float(trust_threshold)
    if not math.isfinite(w_raw):
        raise ValueError(f"projected weight must be finite, got {weight!r}")
    if not math.isfinite(tau_raw):
        raise ValueError(f"projected trust_threshold must be finite, got {trust_threshold!r}")
    if not projected_frames:
        return [im.convert("RGB") for im in video]
    w = max(0.0, min(1.0, w_raw))
    has_trust = bool(trust_frames)
    if w <= 1e-6 or (has_trust and tau_raw >= 1.0):
        return [im.convert("RGB") for im in video]
    tau = max(0.0, tau_raw)
    inv_span = 1.0 / max(1.0 - tau, 1e-6)

    gated = []
    for idx, frame in enumerate(video):
        if keep_first and idx == 0:
            gated.append(frame.convert("RGB"))
            continue
        proj = projected_frames[min(idx, len(projected_frames) - 1)].convert("RGB")
        if proj.size != frame.size:
            proj = proj.resize(frame.size, Image.BILINEAR)
        p = np.asarray(proj, dtype=np.float32)
        g = np.asarray(frame.convert("RGB"), dtype=np.float32)
        if has_trust:
            tr = trust_frames[min(idx, len(trust_frames) - 1)].convert("L")
            if tr.size != frame.size:
                tr = tr.resize(frame.size, Image.BILINEAR)
            t = np.asarray(tr, dtype=np.float32) / 255.0
            u = np.clip((t - tau) * inv_span, 0.0, 1.0)
            gate = w * (u * u * (3.0 - 2.0 * u))
        else:
            support = np.clip((p.max(axis=-1) - 2.0) / 6.0, 0.0, 1.0)
            gate = w * support
        if occ_list:
            occ = np.asarray(occ_list[min(idx, len(occ_list) - 1)], dtype=bool)
            if occ.shape != (g.shape[0], g.shape[1]):
                occ_im = Image.fromarray(occ.astype(np.uint8) * 255, mode="L").resize(
                    (g.shape[1], g.shape[0]), Image.NEAREST
                )
                occ = np.asarray(occ_im, dtype=np.uint8) > 127
            gate = gate * occ.astype(np.float32)
        gate3 = gate[..., None]
        blended = np.clip((1.0 - gate3) * g + gate3 * p, 0.0, 255.0).round().astype(np.uint8)
        gated.append(Image.fromarray(blended, mode="RGB"))
    return gated


def spectral_gate(sigma, cutoff=0.45, tail=0.25):
    """Smooth C^1 coarse-to-fine frequency gate g(sigma) for rectified-flow timesteps.

    During high-noise early steps (`sigma >= cutoff`, where global 3D layout/motion is formed),
    returns `1.0`. During low-noise late steps (`sigma < cutoff`, where high-frequency edges and
    photorealistic textures emerge), smoothly cosine-decays to `tail` so coarse 3D proxy boxes do
    not imprint boxy CG silhouettes over details anchored in Frame 0 / reference frames.
    """
    sigma = max(0.0, min(1.0, float(sigma)))
    cutoff = max(0.0, min(1.0, float(cutoff)))
    tail = max(0.0, min(1.0, float(tail)))
    if cutoff <= 1e-6 or tail >= 1.0 - 1e-6 or sigma >= cutoff:
        return 1.0
    ramp = 0.5 * (1.0 - math.cos(math.pi * sigma / cutoff))
    return tail + (1.0 - tail) * ramp


def build_latent_spatial_grid(
    trust_frames,
    num_frames,
    num_refs,
    t_patches,
    h_patches,
    w_patches,
    keep_first=True,
    floor=0.35,
    lock_slices=None,
):
    """Build exact `(t_patches, h_patches, w_patches)` spatial epistemic weights and Dirichlet
    boundary mask directly on the DiT post-patch token grid.

    - All `num_refs` reference slices and the locked prefix video slices (`lock_slices` if given,
      else `1 if keep_first else 0`) are marked `boundary_mask = True` and held strictly at `1.0`
      so causal 3D VAE encoding and DiT injection preserve Frame 0 and multi-window overlap tails
      with zero leakage.
    - Generated slices `t_p >= lock_end` pool the corresponding 4-frame causal VAE chunk of
      `trust_frames` onto `(h_patches, w_patches)` mapped into `[floor, 1.0]`.
    """
    import numpy as np
    from PIL import Image

    floor = max(0.0, min(1.0, float(floor)))
    spatial = np.ones((t_patches, h_patches, w_patches), dtype=np.float32)
    boundary = np.zeros((t_patches, h_patches, w_patches), dtype=bool)

    n_lock = (1 if keep_first else 0) if lock_slices is None else max(0, int(lock_slices))
    lock_end = min(t_patches, int(num_refs) + n_lock)
    if lock_end > 0:
        boundary[:lock_end, :, :] = True

    if trust_frames:
        n_trust = len(trust_frames)
        # Video temporal latent slice 0 corresponds to pixel frame 0; slice k >= 1 covers
        # pixel frames [4*(k-1)+1 .. min(4*k, num_frames-1)].
        for t_p in range(lock_end, t_patches):
            vid_k = t_p - int(num_refs)
            if vid_k <= 0:
                f_lo, f_hi = 0, 1
            else:
                f_lo = min(n_trust - 1, 4 * (vid_k - 1) + 1)
                f_hi = min(n_trust, max(f_lo + 1, 4 * vid_k + 1))
            acc = np.zeros((h_patches, w_patches), dtype=np.float32)
            for fi in range(f_lo, f_hi):
                img = trust_frames[fi].convert("L").resize((w_patches, h_patches), Image.BOX)
                acc += np.asarray(img, dtype=np.float32) / 255.0
            mean_t = acc / max(1, f_hi - f_lo)
            spatial[t_p] = floor + (1.0 - floor) * mean_t

    return spatial, boundary


class LatentPrecisionController:
    """Forward pre-hook injecting per-layer, per-token, per-timestep precision weights
    `(L, 1, N_tokens, 1)` directly into `WanVACETransformer3DModel.forward` without touching
    pixel-space video frames before the causal 3D VAE."""

    def __init__(
        self,
        num_layers,
        patch_size,
        num_frames,
        num_refs,
        trust_frames,
        keep_first=True,
        base_strength=1.0,
        trust_floor=0.35,
        coarse_cutoff=0.0,
        coarse_tail=1.0,
        lock_slices=None,
    ):
        self.num_layers = int(num_layers)
        self.patch_size = tuple(patch_size)
        self.num_frames = int(num_frames)
        self.num_refs = int(num_refs)
        self.trust_frames = trust_frames
        self.keep_first = bool(keep_first)
        self.lock_slices = lock_slices
        self.base_strength = float(base_strength)
        self.trust_floor = float(trust_floor)
        self.coarse_cutoff = float(coarse_cutoff)
        self.coarse_tail = float(coarse_tail)
        self._cache = {}

    def _tensors_for(self, t_p, h_p, w_p, device, dtype):
        import torch

        key = (t_p, h_p, w_p, device, dtype)
        cached = self._cache.get(key)
        if cached is not None:
            return cached
        spatial_np, boundary_np = build_latent_spatial_grid(
            self.trust_frames,
            self.num_frames,
            self.num_refs,
            t_p,
            h_p,
            w_p,
            keep_first=self.keep_first,
            floor=self.trust_floor,
            lock_slices=self.lock_slices,
        )
        spatial_t = torch.from_numpy(spatial_np.reshape(-1)).to(device=device, dtype=dtype)
        boundary_t = torch.from_numpy(boundary_np.reshape(-1)).to(device=device)
        self._cache[key] = (spatial_t, boundary_t)
        return spatial_t, boundary_t

    def pre_hook(self, module, args, kwargs):
        import torch

        hidden = kwargs.get("hidden_states") if kwargs else None
        if hidden is None and len(args) >= 1:
            hidden = args[0]
        timestep = kwargs.get("timestep") if kwargs else None
        if timestep is None and len(args) >= 2:
            timestep = args[1]
        if hidden is None or timestep is None:
            return None

        _, _, t_lat, h_lat, w_lat = hidden.shape
        p_t, p_h, p_w = self.patch_size
        t_p, h_p, w_p = t_lat // p_t, h_lat // p_h, w_lat // p_w
        sigma = float(timestep.flatten()[0].item()) / 1000.0
        g = spectral_gate(sigma, self.coarse_cutoff, self.coarse_tail)

        spatial_t, boundary_t = self._tensors_for(t_p, h_p, w_p, hidden.device, hidden.dtype)
        base_t = torch.full_like(spatial_t, self.base_strength)
        gen_t = spatial_t * (self.base_strength * g)
        tokens = torch.where(boundary_t, base_t, gen_t)
        scale_4d = tokens.view(1, 1, -1, 1).expand(self.num_layers, 1, -1, 1).contiguous()

        new_kwargs = dict(kwargs)
        new_kwargs["control_hidden_states_scale"] = scale_4d
        return args, new_kwargs


class SpectralSplitVACEController:
    """Spatial frequency-split VACE residual hook decomposing each VACE block's `conditioning_states`
    on the 2D latent patch grid `(H_p, W_p)` into low-frequency geometry/layout `c_LF` (3x3
    reflective average) and high-frequency residual `c_HF = c - c_LF`.

    Attenuates ONLY `c_HF` in low-trust / late denoising steps while keeping `c_LF` structure
    and strictly locking reference slices and Frame 0 untouched (`1.0`). When `energy_match=True`,
    conserves per-token RMS norm (bounded `[0.8, 1.25]`) so background contrast & detail energy
    do not collapse under reduced guidance.
    """

    def __init__(
        self,
        patch_size,
        num_frames,
        num_refs,
        trust_frames,
        keep_first=True,
        trust_floor=0.25,
        coarse_cutoff=0.45,
        coarse_tail=0.20,
        lf_floor=0.85,
        energy_match=False,
        bandwidth_frames=None,
        lock_slices=None,
    ):
        self.patch_size = tuple(patch_size)
        self.num_frames = int(num_frames)
        self.num_refs = int(num_refs)
        self.trust_frames = trust_frames
        self.bandwidth_frames = bandwidth_frames
        self.keep_first = bool(keep_first)
        self.lock_slices = lock_slices
        self.trust_floor = float(trust_floor)
        self.coarse_cutoff = float(coarse_cutoff)
        self.coarse_tail = float(coarse_tail)
        self.lf_floor = float(lf_floor)
        self.energy_match = bool(energy_match)
        self._grid_cache = {}
        self._cur_shape = None
        self._cur_sigma = 1.0
        self._handles = []

    def _get_grid(self, t_p, h_p, w_p, device, dtype):
        import torch

        key = (t_p, h_p, w_p, device, dtype)
        cached = self._grid_cache.get(key)
        if cached is not None:
            return cached
        spatial_np, boundary_np = build_latent_spatial_grid(
            self.trust_frames,
            self.num_frames,
            self.num_refs,
            t_p,
            h_p,
            w_p,
            keep_first=self.keep_first,
            floor=self.trust_floor,
            lock_slices=self.lock_slices,
        )
        if self.bandwidth_frames:
            # MDL continuous-bandwidth modulation: boost HF preservation where deterministic 3D
            # depth/normal edges are sharp and attenuate HF where geometry is flat/uncertain.
            bw_np, _ = build_latent_spatial_grid(
                self.bandwidth_frames,
                self.num_frames,
                self.num_refs,
                t_p,
                h_p,
                w_p,
                keep_first=self.keep_first,
                floor=max(0.20, self.trust_floor),
            )
            spatial_np = spatial_np * bw_np
        lf_np, _ = build_latent_spatial_grid(
            self.trust_frames,
            self.num_frames,
            self.num_refs,
            t_p,
            h_p,
            w_p,
            keep_first=self.keep_first,
            floor=self.lf_floor,
        )
        sp = torch.from_numpy(spatial_np).to(device=device, dtype=dtype)
        lf = torch.from_numpy(lf_np).to(device=device, dtype=dtype)
        bd = torch.from_numpy(boundary_np).to(device=device)
        self._grid_cache[key] = (sp, lf, bd)
        return sp, lf, bd

    def filter_conditioning(self, cond_states, t_p, h_p, w_p, sigma):
        """Filter `[B, T_p*H_p*W_p, D]` VACE conditioning states via 2D spatial LF/HF split."""
        import torch
        import torch.nn.functional as F

        b, n_tok, d = cond_states.shape
        if n_tok != t_p * h_p * w_p:
            return cond_states
        sp, lf, bd = self._get_grid(t_p, h_p, w_p, cond_states.device, cond_states.dtype)
        g_hf = spectral_gate(sigma, self.coarse_cutoff, self.coarse_tail)

        x = cond_states.view(b, t_p, h_p, w_p, d).permute(0, 1, 4, 2, 3).reshape(b * t_p, d, h_p, w_p)
        c_lf = F.avg_pool2d(F.pad(x, (1, 1, 1, 1), mode="reflect"), kernel_size=3, stride=1)
        c_hf = x - c_lf

        ones = torch.ones_like(sp)
        w_hf = (
            torch.where(bd, ones, sp * g_hf)
            .view(1, t_p, 1, h_p, w_p)
            .expand(b, -1, 1, -1, -1)
            .reshape(b * t_p, 1, h_p, w_p)
        )
        w_lf = (
            torch.where(bd, ones, lf)
            .view(1, t_p, 1, h_p, w_p)
            .expand(b, -1, 1, -1, -1)
            .reshape(b * t_p, 1, h_p, w_p)
        )
        filtered = w_lf * c_lf + w_hf * c_hf

        if self.energy_match:
            rms_orig = torch.sqrt(x.float().pow(2).mean(dim=1, keepdim=True) + 1e-6)
            rms_filt = torch.sqrt(filtered.float().pow(2).mean(dim=1, keepdim=True) + 1e-6)
            gain = (rms_orig / rms_filt).clamp(0.8, 1.25).to(filtered.dtype)
            bd_4d = (
                bd.view(1, t_p, 1, h_p, w_p)
                .expand(b, -1, 1, -1, -1)
                .reshape(b * t_p, 1, h_p, w_p)
            )
            filtered = torch.where(bd_4d, x, filtered * gain)

        return filtered.view(b, t_p, d, h_p, w_p).permute(0, 1, 3, 4, 2).reshape(b, n_tok, d)

    def _pre_hook(self, module, args, kwargs):
        hidden = kwargs.get("hidden_states") if kwargs else None
        if hidden is None and len(args) >= 1:
            hidden = args[0]
        timestep = kwargs.get("timestep") if kwargs else None
        if timestep is None and len(args) >= 2:
            timestep = args[1]
        if hidden is None or timestep is None:
            return None
        _, _, t_lat, h_lat, w_lat = hidden.shape
        p_t, p_h, p_w = self.patch_size
        self._cur_shape = (t_lat // p_t, h_lat // p_h, w_lat // p_w)
        self._cur_sigma = float(timestep.flatten()[0].item()) / 1000.0
        return None

    def _vace_block_hook(self, module, args, output):
        if self._cur_shape is None or not isinstance(output, tuple) or len(output) != 2:
            return output
        cond_states, ctrl_next = output
        t_p, h_p, w_p = self._cur_shape
        return (self.filter_conditioning(cond_states, t_p, h_p, w_p, self._cur_sigma), ctrl_next)

    def install(self, transformer):
        self._handles.append(
            transformer.register_forward_pre_hook(self._pre_hook, with_kwargs=True)
        )
        for blk in transformer.vace_blocks:
            self._handles.append(blk.register_forward_hook(self._vace_block_hook))

    def remove(self):
        for h in self._handles:
            h.remove()
        self._handles.clear()


def unshift_sigma(sigma_shifted, flow_shift=3.0):
    """Invert Wan's rectified-flow time shift `s' = k*s / (1 + (k - 1)*s)` back to raw linear `s`."""
    s = max(1e-4, min(0.9999, float(sigma_shifted)))
    k = max(1e-4, float(flow_shift))
    return s / (k - (k - 1.0) * s)


def adaptive_homotopy_sigma(delta_c, min_sigma=0.82, max_sigma=0.94, max_delta=0.35):
    """Map normalized latent conditioning perturbation `delta_c` to a safe Continuation Homotopy
    re-entry noise level, returning `None` (cold schedule) when `delta_c > max_delta` so large
    structural proxy changes never freeze onto stale geometry."""
    dc = float(delta_c)
    if dc < 0.0 or dc > float(max_delta):
        return None
    frac = dc / max(float(max_delta), 1e-6)
    return float(min_sigma) + (float(max_sigma) - float(min_sigma)) * frac


def latent_phase_shift_2d(prev_cond, new_cond, prev_x0, num_refs, keep_first=True):
    """Eulerian-Lagrangian predictor: estimate 2D spatial shift per temporal slice between previous
    and new reactive conditioning latents via CPU 2D FFT phase correlation (~0.05 ms, avoiding
    GPU rocFFT cold-load latency) and transport `prev_x0` on GPU.

    When `keep_first=True` (Frame-0 boundary anchored) and `t_vid > 1`, slice `0` is left locked
    and only slices `1..t_vid` are transported; for 1-frame still lookdev or pure-3D guides
    (`keep_first=False`), all generated video slices `0..t_vid` are transported while reference
    slices `0..num_refs` remain untouched."""
    import numpy as np
    import torch
    import torch.nn.functional as F

    out = prev_x0.clone()
    _, _, t_vid, h, w = prev_cond.shape
    a_mean = prev_cond[0].float().mean(dim=0).detach().cpu().numpy()
    b_mean = new_cond[0].float().mean(dim=0).detach().cpu().numpy()
    shifts = []
    start_t = 1 if (keep_first and t_vid > 1) else 0
    for t in range(start_t, t_vid):
        fa = np.fft.rfft2(a_mean[t] - a_mean[t].mean())
        fb = np.fft.rfft2(b_mean[t] - b_mean[t].mean())
        cross = fb * np.conj(fa)
        cross = cross / (np.abs(cross) + 1e-6)
        corr = np.fft.irfft2(cross, s=(h, w))
        flat_idx = int(np.argmax(corr))
        dy, dx = divmod(flat_idx, w)
        if dy > h // 2:
            dy -= h
        if dx > w // 2:
            dx -= w
        dy = max(-4, min(4, dy))
        dx = max(-6, min(6, dx))
        shifts.append((dy, dx))
        if dy != 0 or dx != 0:
            yy, xx = torch.meshgrid(
                torch.linspace(-1.0, 1.0, h, device=prev_x0.device),
                torch.linspace(-1.0, 1.0, w, device=prev_x0.device),
                indexing="ij",
            )
            grid_x = xx - 2.0 * dx / max(1, w - 1)
            grid_y = yy - 2.0 * dy / max(1, h - 1)
            grid = torch.stack([grid_x, grid_y], dim=-1).unsqueeze(0)
            sl = prev_x0[:, :, num_refs + t, :, :].float()
            warped = F.grid_sample(
                sl, grid, mode="bilinear", padding_mode="border", align_corners=True
            )
            out[:, :, num_refs + t, :, :] = warped.to(prev_x0.dtype)
    return out, shifts


def _fit_pass(image, width, height, resample):
    """Aspect-preserving cover-crop to `(width, height)` preserving image mode and resampling filter."""
    if image.size == (width, height):
        return image
    scale = max(width / max(1, image.width), height / max(1, image.height))
    rw = max(width, round(image.width * scale))
    rh = max(height, round(image.height * scale))
    resized = image.resize((rw, rh), resample)
    left = (resized.width - width) // 2
    top = (resized.height - height) // 2
    return resized.crop((left, top, left + width, top + height))


def read_kpb_bundle(path, width, height, count):
    """Read a lossless Kerf Pass Bundle v1 (`.kpb`, magic `KPB1`) in pure NumPy with zero FFmpeg.

    Returns a dict mapping pass names (`"clay"`, `"depth"`, `"normals"`, `"ids"`, `"motion"`, ...)
    to lists of `count` PIL Images cover-cropped to `(width, height)` preserving aspect ratio.
    Full 16-bit little-endian depth buffers are auto-stretched over occupied pixels `[p2..p98]` so
    distant 3D scenes (`z = 4..15`) preserve crisp depth gradients instead of collapsing into dark
    8-bit levels.
    """
    import struct
    import numpy as np
    from PIL import Image

    with open(path, "rb") as f:
        raw = f.read()
    if len(raw) < 24 or raw[:4] != b"KPB1":
        raise ValueError(f"not a valid KPB1 bundle: {path}")
    bw, bh, bframes, _bfps, num_passes = struct.unpack_from("<IIIII", raw, 4)
    if bw == 0 or bh == 0 or bframes == 0:
        raise ValueError(f"invalid KPB1 dimensions ({bw}x{bh}x{bframes}): {path}")
    pos = 24
    entries = []
    for _ in range(num_passes):
        if pos >= len(raw):
            raise ValueError(f"truncated KPB1 pass header: {path}")
        nlen = raw[pos]
        pos += 1
        if pos + nlen + 10 > len(raw):
            raise ValueError(f"truncated KPB1 pass entry: {path}")
        name = raw[pos : pos + nlen].decode("utf-8", errors="replace")
        pos += nlen
        channels, bpc = raw[pos], raw[pos + 1]
        pos += 2
        byte_len = struct.unpack_from("<Q", raw, pos)[0]
        pos += 8
        expected = int(bframes) * int(bh) * int(bw) * int(channels) * int(bpc)
        if channels not in (1, 3, 4) or bpc not in (1, 2) or byte_len != expected:
            raise ValueError(
                f"KPB1 pass `{name}` byte_len {byte_len} != expected {expected} (ch={channels}, bpc={bpc})"
            )
        entries.append((name, channels, bpc, byte_len))

    want = max(1, int(count))
    t_avail = int(bframes)
    out = {}
    for name, channels, bpc, byte_len in entries:
        if pos + byte_len > len(raw):
            raise ValueError(f"truncated KPB1 payload for pass `{name}`: {path}")
        buf = memoryview(raw)[pos : pos + byte_len]
        pos += byte_len
        if bpc == 2:
            arr16 = np.frombuffer(buf, dtype="<u2").reshape(t_avail, bh, bw, channels).astype(np.float32) / 65535.0
            resample = Image.NEAREST if name in ("ids", MASK) else Image.BILINEAR
            if channels == 1 and name in ("depth", "relative"):
                # Auto-stretch across occupied depth pixels [p2..p98] across the whole clip so depth
                # stays temporally consistent while utilizing full 8-bit dynamic range [0.25..1.0].
                ch0 = arr16[:, :, :, 0]
                occ = ch0 > 1e-4
                if occ.any():
                    vals = ch0[occ]
                    lo = float(np.percentile(vals, 2))
                    hi = float(np.percentile(vals, 98))
                    span = max(hi - lo, 1e-3)
                    stretched = np.where(occ, 0.25 + 0.75 * np.clip((ch0 - lo) / span, 0.0, 1.0), 0.0)
                else:
                    stretched = ch0
                frames = []
                for i in range(want):
                    sl = stretched[min(i, t_avail - 1)]
                    u8 = np.clip(sl * 255.0, 0.0, 255.0).round().astype(np.uint8)
                    im = Image.fromarray(u8, mode="L")
                    if im.size != (width, height):
                        im = _fit_pass(im, width, height, resample)
                    frames.append(im)
                out[name] = frames
            else:
                frames = []
                for i in range(want):
                    sl = arr16[min(i, t_avail - 1)]
                    u8 = np.clip(sl * 255.0, 0.0, 255.0).round().astype(np.uint8)
                    if channels == 3:
                        im = Image.fromarray(u8, mode="RGB")
                    elif channels == 4:
                        im = Image.fromarray(u8[:, :, :3], mode="RGB")
                    else:
                        im = Image.fromarray(u8[:, :, 0], mode="L")
                    if im.size != (width, height):
                        im = _fit_pass(im, width, height, resample)
                    frames.append(im)
                out[name] = frames
        else:
            arr8 = np.frombuffer(buf, dtype=np.uint8).reshape(t_avail, bh, bw, channels)
            resample = Image.NEAREST if name in ("ids", MASK) else Image.BILINEAR
            frames = []
            for i in range(want):
                sl = arr8[min(i, t_avail - 1)]
                if channels == 3:
                    im = Image.fromarray(sl, mode="RGB")
                elif channels == 4:
                    im = Image.fromarray(sl[:, :, :3], mode="RGB")
                else:
                    im = Image.fromarray(sl[:, :, 0], mode="L")
                if im.size != (width, height):
                    im = _fit_pass(im, width, height, resample)
                frames.append(im)
            out[name] = frames
    return out


def directional_shadow_offset(light_dir, shadow_px=14.0):
    """Project a 3D unit key-light vector `(lx, ly, lz)` (`+X` right, `+Y` up, `+Z` toward camera)
    onto a 2D image-space ground-plane cast-shadow offset `(dx_px, dy_px)` (`+dx` right, `+dy` down).

    - Light from upper-left (`lx < 0, ly > 0`) casts shadow down-and-right (`dx > 0, dy > 0`).
    - Light from upper-right (`lx > 0, ly > 0`) casts shadow down-and-left (`dx < 0, dy > 0`).
    - Low grazing elevation (`ly` small) extends lateral shadow length; backlit (`lz < 0`) casts
      shadow forward/downward toward the camera.
    """
    import numpy as np

    v = np.asarray(light_dir, dtype=np.float32).reshape(3)
    norm = float(np.linalg.norm(v))
    if norm < 1e-6:
        return 0.0, float(shadow_px)
    lx, ly, lz = float(v[0] / norm), float(v[1] / norm), float(v[2] / norm)
    elev = max(0.32, ly)
    horiz_ratio = float(np.clip(-lx / elev, -2.0, 2.0))
    # Backlit (lz < 0) stretches cast shadow forward (+dy down); front-lit keeps it compact beneath feet.
    down_ratio = float(np.clip((0.48 + 0.52 * max(-0.35, -lz)) / max(0.45, elev), 0.25, 1.85))
    mag = float(np.hypot(horiz_ratio, down_ratio))
    if mag < 1e-4:
        return 0.0, float(shadow_px)
    # Preserve base contact shadow length while allowing grazing angles up to 1.65x reach.
    reach = float(shadow_px) * float(np.clip(0.85 + 0.45 * min(mag, 2.0), 0.75, 1.65))
    return reach * (horiz_ratio / mag), reach * (down_ratio / mag)


def _fibonacci_sphere(n_dirs=96):
    """Deterministic uniform Fibonacci-lattice unit directions on $S^2$ (`(n_dirs, 3)`)."""
    import numpy as np

    idx = np.arange(n_dirs, dtype=np.float32) + 0.5
    phi = np.arccos(1.0 - 2.0 * idx / float(n_dirs))
    theta = np.pi * (1.0 + math.sqrt(5.0)) * idx
    sx = np.sin(phi) * np.cos(theta)
    sy = np.cos(phi)  # +Y up
    sz = np.sin(phi) * np.sin(theta)
    return np.stack([sx, sy, sz], axis=-1)


def _solve_lambertian_hemisphere_probe(n_all, obs_luma):
    """Exact non-negative half-cosine Lambertian directional solver on the partial front hemisphere
    (`n_z > 0`), avoiding the `1`-vs-`n_z` collinearity bias of unconstrained linear SH on a single
    camera view and accurately recovering overhead, side-lit, AND backlit (`l_z < 0`) key lights.

    Evaluates 96 uniform Fibonacci-sphere light candidates with closed-form non-negative
    `(ambient >= 0, key >= 0)` regression + 3-iteration Huber-IRLS tangent-plane refinement on $S^2$.
    Returns `(l_best, r2_fit, key_contrast)`.
    """
    import numpy as np

    dirs = _fibonacci_sphere(96)  # (K, 3)
    # Vectorized clamped cosine matrix `(K, M)` for all 96 directions at once (~0.4 ms).
    c_mat = np.clip(dirs @ n_all.T, 0.0, 1.0)  # (K, M)
    y = obs_luma.astype(np.float64)
    y_mean = float(y.mean())
    y_var = float(np.var(y))
    if y_var <= 1e-6:
        return None, 0.0, 0.0

    # Closed-form 2-parameter least squares `y ~ a + b * c` with `b >= 0, a >= 0` for every candidate.
    c_mean = c_mat.mean(axis=1, keepdims=True)
    c_cent = c_mat - c_mean
    y_cent = y[None, :] - y_mean
    cov = (c_cent * y_cent).sum(axis=1)
    c_ss = (c_cent * c_cent).sum(axis=1)
    b = np.where(c_ss > 1e-6, np.maximum(cov / np.maximum(c_ss, 1e-8), 0.0), 0.0)
    a = np.maximum(y_mean - b * c_mean[:, 0], 0.0)
    # Recompute exact MSE under `(a, b)`.
    pred = a[:, None] + b[:, None] * c_mat
    mse = ((pred - y[None, :]) ** 2).mean(axis=1)
    best_idx = int(np.argmin(mse))
    l_cur = dirs[best_idx].astype(np.float64)

    # Local multi-scale tangent-plane refinement on $S^2$ (Huber-robust against fur/albedo spots).
    def _huber_loss(lv):
        c = np.clip(n_all @ lv, 0.0, 1.0)
        cm = float(c.mean())
        cc = c - cm
        ss = float((cc * cc).sum())
        if ss <= 1e-8:
            return 1e9, 0.0, 0.0, 0.0
        bv = max(0.0, float((cc * (y - y_mean)).sum()) / ss)
        av = max(0.0, y_mean - bv * cm)
        res = (av + bv * c) - y
        # 1 Huber-IRLS reweight step for outlier albedo robustness.
        abs_r = np.abs(res)
        delta = max(0.04, float(np.median(abs_r)) * 1.6)
        w = np.where(abs_r <= delta, 1.0, delta / np.maximum(abs_r, 1e-6))
        ws = float(w.sum())
        c_w = float((w * c).sum()) / ws
        y_w = float((w * y).sum()) / ws
        cc_w = c - c_w
        ss_w = float((w * cc_w * cc_w).sum())
        if ss_w > 1e-8:
            bv = max(0.0, float((w * cc_w * (y - y_w)).sum()) / ss_w)
            av = max(0.0, y_w - bv * c_w)
            res = (av + bv * c) - y
            abs_r = np.abs(res)
        huber = float(np.where(abs_r <= delta, 0.5 * res * res, delta * (abs_r - 0.5 * delta)).mean())
        r2 = float(np.clip(1.0 - float(np.mean(res * res)) / y_var, 0.0, 1.0))
        return huber, av, bv, r2

    best_loss, best_a, best_b, best_r2 = _huber_loss(l_cur)
    for step_rad in (0.18, 0.08, 0.035, 0.015):
        # Build orthonormal tangent frame `(t1, t2)` at `l_cur` on $S^2$.
        ref_ax = np.array([1.0, 0.0, 0.0]) if abs(l_cur[0]) < 0.8 else np.array([0.0, 1.0, 0.0])
        t1 = np.cross(l_cur, ref_ax)
        t1 /= max(1e-8, float(np.linalg.norm(t1)))
        t2 = np.cross(l_cur, t1)
        improved = True
        while improved:
            improved = False
            for du, dv in ((1, 0), (-1, 0), (0, 1), (0, -1), (0.7, 0.7), (-0.7, 0.7), (0.7, -0.7), (-0.7, -0.7)):
                cand = l_cur + step_rad * (du * t1 + dv * t2)
                cand /= max(1e-8, float(np.linalg.norm(cand)))
                loss, av, bv, r2 = _huber_loss(cand)
                if loss < best_loss - 1e-7:
                    best_loss, best_a, best_b, best_r2 = loss, av, bv, r2
                    l_cur = cand
                    improved = True
                    break

    contrast = best_b / max(0.05, best_a + 0.5 * best_b)
    return l_cur.astype(np.float32), best_r2, float(contrast)


def estimate_scene_lighting_sh(bg_frames, normal_frames=None, occ_list=None, shadow_px=14.0):
    """Zero-model real-footage 3D lighting & cast-shadow direction inverse solver.

    Fuses three deterministic physical cues (zero external ML models):
      1. Cue A (Subject-Normal Non-Negative Half-Cosine Lambertian Probe): first tests
         row-wise subject presence against left/right background strips so empty-plate insertion
         shots never suffer horizon-to-`n_y` correlation; when an actual subject occupies `occ_b`,
         solves an exact 96-direction Fibonacci-sphere half-cosine probe + Huber-IRLS $S^2$ tangent
         refinement (eliminating front-hemisphere `1`-vs-`n_z` collinearity and recovering backlit
         light!).
      2. Cue B (Background Upper-Hemisphere Radiance Dipole + Color Temperature): luminance dipole on
         the upper 48% of background pixels strictly outside `occ_list` plus key/ambient RGB tints
         (handles empty-plate 3D object insertion cleanly).
      3. Cue C (Ground-Contact Shadow Ring Radon Azimuth): radial darkening profile in the ground
         ring beneath the lower silhouette foot band to reinforce horizontal shadow direction.

    Frames: `light_dir` points toward the key light in the camera space of the `normals` pass
    (`+X` right, `+Y` up, `+Z` toward the camera). Despite the name, no Spherical Harmonics
    coefficients are returned, and none must be added in this frame under the key `sh_coeffs`:
    Kerf's own Order-2 SH lights (`gen=light@1 kind=sh`, `sh_coeffs`) take 27 floats
    `[r0..r8, g0..g8, b0..b8]` over `[1, ny, nz, nx, nx*ny, ny*nz, 3*nz*nz - 1, nx*nz, nx*nx - ny*ny]`
    of the normal in Kerf's world (`+Y` down, `+Z` away). A fit to this frame's normals over
    `[1, nx, ny, nz, ...]` becomes one of those only with its `nx`, `ny`, `nz` terms re-ordered,
    its `ny`, `nz`, `nx*ny`, and `nx*nz` terms negated, its matrix laid a channel at a time, and,
    where the camera is turned, the turn applied.
    """
    import numpy as np
    from PIL import Image, ImageFilter

    default_light = np.array([-0.28, 0.74, 0.61], dtype=np.float32)
    default_light /= np.linalg.norm(default_light)
    if not bg_frames:
        dx, dy = directional_shadow_offset(default_light, shadow_px)
        return {
            "light_dir": [round(float(x), 4) for x in default_light],
            "shadow_vec": [round(dx, 2), round(dy, 2)],
            "key_tint": [1.0, 1.0, 1.0],
            "amb_tint": [0.95, 0.97, 1.0],
            "r2_sh": 0.0,
            "w_sh": 0.0,
            "source": "default",
        }

    n_frames = len(bg_frames)
    sample_idxs = sorted(
        set(int(round(i * (n_frames - 1) / max(1, min(5, n_frames) - 1))) for i in range(min(5, n_frames)))
    )

    env_lx_vals, env_ly_vals = [], []
    key_tints, amb_tints = [], []
    radon_lx_vals, radon_weights = [], []
    subject_presence_scores = []

    sh_normals_pool = []
    sh_rgb_pool = []

    for fi in sample_idxs:
        bg_im = bg_frames[min(fi, n_frames - 1)].convert("RGB")
        w, h = bg_im.size
        bg_srgb = np.asarray(bg_im, dtype=np.float32) / 255.0
        bg_lin = np.power(np.clip(bg_srgb, 0.0, 1.0), 2.2)
        bg_luma = 0.2126 * bg_lin[..., 0] + 0.7152 * bg_lin[..., 1] + 0.0722 * bg_lin[..., 2]

        occ_b = None
        if occ_list and fi < len(occ_list):
            occ_b = np.asarray(occ_list[fi], dtype=bool)
            if occ_b.shape != (h, w):
                occ_im = Image.fromarray(occ_b.astype(np.uint8) * 255, mode="L").resize((w, h), Image.NEAREST)
                occ_b = np.asarray(occ_im, dtype=np.uint8) > 127

        if occ_b is not None and occ_b.any():
            dil_im = Image.fromarray(occ_b.astype(np.uint8) * 255, mode="L").filter(ImageFilter.MaxFilter(15))
            bg_mask = np.asarray(dil_im, dtype=np.uint8) < 128
        else:
            bg_mask = np.ones((h, w), dtype=bool)

        # --- Cue B: Upper-hemisphere sky radiance dipole & key/ambient chromaticity ---
        top_h = max(4, int(round(h * 0.48)))
        bot_y = min(h - 4, int(round(h * 0.55)))
        top_mask = bg_mask[:top_h, :]
        bot_mask = bg_mask[bot_y:, :]
        if int(top_mask.sum()) >= 32:
            xs = np.linspace(-1.0, 1.0, w, dtype=np.float32)[None, :]
            top_l = bg_luma[:top_h, :]
            weights_top = np.where(
                top_mask, np.maximum(top_l - float(np.median(top_l[top_mask])), 0.0) + 1e-4, 0.0
            )
            w_sum = float(weights_top.sum())
            if w_sum > 1e-5:
                lx_c = float((weights_top * xs).sum() / w_sum)
                env_lx_vals.append(float(np.clip(lx_c * 1.65, -0.90, 0.90)))
            top_mean = float(top_l[top_mask].mean())
            bot_mean = float(bg_luma[bot_y:, :][bot_mask].mean()) if int(bot_mask.sum()) >= 32 else top_mean
            sky_contrast = float(np.clip((top_mean - bot_mean) / max(0.08, top_mean + bot_mean), -0.4, 0.7))
            env_ly_vals.append(float(np.clip(0.56 + 0.32 * sky_contrast, 0.30, 0.88)))

        if int(bg_mask.sum()) >= 64:
            bg_pix_l = bg_luma[bg_mask]
            bg_pix_rgb = bg_srgb[bg_mask]
            hi_thr = float(np.percentile(bg_pix_l, 85))
            lo_thr = float(np.percentile(bg_pix_l, 35))
            hi_rgb = bg_pix_rgb[bg_pix_l >= hi_thr].mean(axis=0)
            lo_rgb = bg_pix_rgb[bg_pix_l <= lo_thr].mean(axis=0)

            def _norm_tint(rgb):
                lum = max(0.08, float(0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]))
                raw = np.clip(rgb / lum, 0.65, 1.45)
                return 0.55 * raw + 0.45 * np.ones(3, dtype=np.float32)

            key_tints.append(_norm_tint(hi_rgb))
            amb_tints.append(_norm_tint(lo_rgb))

        # --- Empty-plate vs Subject-replacement presence detector (zero ML!) ---
        # Compare each occupied row inside `occ_b` against background pixels on the SAME row
        # (via linear horizontal interpolation across the left/right edges of `occ_b`): on an empty
        # background plate (sky/horizon/gradient), interior matches the row-wise horizontal line
        # closely; on an actual 3D subject, interior deviates strongly from the flanking background!
        if occ_b is not None and int(occ_b.sum()) >= 64:
            ys_o, xs_o = np.where(occ_b)
            y0_o, y1_o = int(ys_o.min()), int(ys_o.max())
            row_diffs = []
            for yr in range(y0_o, y1_o + 1, max(1, (y1_o - y0_o) // 24)):
                occ_xs = np.where(occ_b[yr])[0]
                if len(occ_xs) < 4:
                    continue
                xl, xr = int(occ_xs[0]), int(occ_xs[-1])
                left_s = bg_lin[yr, max(0, xl - 14) : max(1, xl - 2)]
                right_s = bg_lin[yr, min(w - 1, xr + 2) : min(w, xr + 14)]
                if len(left_s) >= 2 and len(right_s) >= 2:
                    c_l = left_s.mean(axis=0)
                    c_r = right_s.mean(axis=0)
                    t_x = ((occ_xs - xl) / max(1.0, float(xr - xl)))[:, None]
                    interp = (1.0 - t_x) * c_l[None, :] + t_x * c_r[None, :]
                    row_diffs.append(float(np.abs(bg_lin[yr, occ_xs] - interp).mean()))
            if row_diffs:
                subject_presence_scores.append(float(np.median(row_diffs)))

        # --- Cue C: Ground-contact shadow ring Radon azimuth ---
        if occ_b is not None and int(occ_b.sum()) >= 64:
            ys, xs_o = np.where(occ_b)
            cx = float(xs_o.mean())
            y_bot = float(ys.max())
            obj_w = max(8.0, float(xs_o.max() - xs_o.min()))
            r_near = max(4.0, 0.14 * obj_w)
            r_far = max(12.0, 0.60 * obj_w)
            angles = np.linspace(0.15 * np.pi, 0.85 * np.pi, 9, dtype=np.float32)
            sector_drops = []
            for ang in angles:
                ca, sa = float(np.cos(ang)), float(np.sin(ang))
                near_vals, far_vals = [], []
                for rad in np.linspace(r_near, r_far, 6):
                    px = int(round(cx + rad * ca))
                    py = int(round(y_bot - 0.08 * obj_w + rad * sa * 0.55))
                    if 0 <= px < w and 0 <= py < h and not occ_b[py, px]:
                        near_vals.append(float(bg_luma[py, px]))
                for rad in np.linspace(r_far * 1.15, r_far * 1.65, 4):
                    px = int(round(cx + rad * ca))
                    py = int(round(y_bot - 0.08 * obj_w + rad * sa * 0.55))
                    if 0 <= px < w and 0 <= py < h and not occ_b[py, px]:
                        far_vals.append(float(bg_luma[py, px]))
                if near_vals and far_vals:
                    sector_drops.append(max(0.0, float(np.mean(far_vals)) - float(np.mean(near_vals))))
                else:
                    sector_drops.append(0.0)
            drops = np.asarray(sector_drops, dtype=np.float32)
            max_drop = float(drops.max())
            min_drop = float(drops.min())
            if max_drop - min_drop > 0.045:
                w_ang = np.maximum(drops - min_drop, 0.0) ** 2
                s_x = float((w_ang * np.cos(angles)).sum() / max(1e-6, float(w_ang.sum())))
                radon_lx_vals.append(float(np.clip(-s_x, -0.9, 0.9)))
                radon_weights.append(float(np.clip((max_drop - min_drop) / 0.18, 0.0, 1.0)))

        # --- Cue A: Subject-normal sample collection ---
        if normal_frames and occ_b is not None and int(occ_b.sum()) >= 64:
            n_im = normal_frames[min(fi, len(normal_frames) - 1)].convert("RGB")
            if n_im.size != (w, h):
                n_im = n_im.resize((w, h), Image.BILINEAR)
            n_rgb = np.asarray(n_im, dtype=np.float32) / 255.0
            n_vec = n_rgb * 2.0 - 1.0
            n_norm = np.linalg.norm(n_vec, axis=-1, keepdims=True)
            eroded = (
                np.asarray(
                    Image.fromarray(occ_b.astype(np.uint8) * 255, mode="L").filter(ImageFilter.MinFilter(3)),
                    dtype=np.uint8,
                )
                > 127
            )
            valid = eroded & (n_norm[..., 0] > 0.25) & (n_vec[..., 2] > 0.04)
            if int(valid.sum()) >= 48:
                nv = n_vec[valid] / n_norm[valid]
                rv = bg_lin[valid]
                step = max(1, len(nv) // 1024)
                sh_normals_pool.append(nv[::step])
                sh_rgb_pool.append(rv[::step])

    # Assemble Cue B (+ Cue C) environment estimate.
    lx_env = float(np.median(env_lx_vals)) if env_lx_vals else -0.28
    ly_env = float(np.median(env_ly_vals)) if env_ly_vals else 0.65
    if radon_lx_vals and sum(radon_weights) > 0.25:
        w_rad = float(np.clip(np.mean(radon_weights), 0.0, 0.75))
        lx_rad = float(np.average(radon_lx_vals, weights=radon_weights))
        lx_env = (1.0 - w_rad) * lx_env + w_rad * lx_rad
    lz_env = float(np.sqrt(max(0.12, 1.0 - min(0.88, lx_env * lx_env + ly_env * ly_env))))
    l_env = np.array([lx_env, ly_env, lz_env], dtype=np.float32)
    l_env /= max(1e-6, float(np.linalg.norm(l_env)))

    key_tint = np.mean(key_tints, axis=0) if key_tints else np.array([1.0, 1.0, 1.0], dtype=np.float32)
    amb_tint = np.mean(amb_tints, axis=0) if amb_tints else np.array([0.95, 0.97, 1.0], dtype=np.float32)

    # Gate Cue A on subject presence (`> 0.055` linear RGB deviation from row-interpolated BG)
    # so an empty-plate insertion shot cleanly falls through to Cue B sky radiance.
    subject_present = (
        float(np.median(subject_presence_scores)) >= 0.055 if subject_presence_scores else True
    )

    l_sh = None
    r2_sh = 0.0
    key_contrast = 0.0
    if subject_present and sh_normals_pool:
        n_all = np.concatenate(sh_normals_pool, axis=0).astype(np.float64)
        rgb_all = np.concatenate(sh_rgb_pool, axis=0).astype(np.float64)
        m_pts = len(n_all)
        if m_pts >= 48:
            obs_luma = 0.2126 * rgb_all[:, 0] + 0.7152 * rgb_all[:, 1] + 0.0722 * rgb_all[:, 2]
            l_sh, r2_sh, key_contrast = _solve_lambertian_hemisphere_probe(n_all, obs_luma)

    # Epistemic fusion of hemisphere Lambertian probe (Cue A) with background radiance/shadow (B+C).
    w_sh = 0.0
    if l_sh is not None:
        w_sh = float(
            np.clip((r2_sh - 0.10) / 0.30, 0.0, 1.0)
            * np.clip((key_contrast - 0.15) / 0.35, 0.0, 1.0)
        )
    if w_sh > 0.05 and l_sh is not None:
        fused = w_sh * l_sh + (1.0 - w_sh) * l_env
        n_f = float(np.linalg.norm(fused))
        light_dir = fused / n_f if n_f > 1e-5 else l_env
        source = "sh_normals" if w_sh >= 0.75 else "fused"
    else:
        light_dir = l_env
        source = "env_sky"

    dx, dy = directional_shadow_offset(light_dir, shadow_px)
    return {
        "light_dir": [round(float(x), 4) for x in light_dir],
        "shadow_vec": [round(dx, 2), round(dy, 2)],
        "key_tint": [round(float(x), 4) for x in key_tint],
        "amb_tint": [round(float(x), 4) for x in amb_tint],
        "r2_sh": round(float(r2_sh), 4),
        "w_sh": round(float(w_sh), 4),
        "source": source,
    }


def build_3d_edit_masks(
    ids_frames,
    count,
    orig_mask_frames=None,
    halo_px=12,
    shadow_down_px=14,
    feather_px=4.0,
    light_dir=None,
):
    """Build anisotropic Minkowski-sum 3D edit masks from deterministic `ids` occupancy (+ optional
    original-subject matte union for ghost-free object replacement).

    Adds an isotropic latent-aligned halo (`halo_px`) plus a ground-contact shadow apron from the
    lower 35% of the silhouette. When `light_dir` (solved via Track 6 Lambertian probe / background
    dipole) is provided, sweeps a directional Minkowski line-segment shadow apron away from the light;
    otherwise falls back to a symmetric downward apron (`shadow_down_px`).
    """
    import numpy as np
    from PIL import Image, ImageFilter

    n = max(1, int(count))
    masks_hard, masks_soft, occ_list = [], [], []
    for i in range(n):
        im = ids_frames[min(i, len(ids_frames) - 1)].convert("RGB")
        w, h = im.size
        arr = np.asarray(im, dtype=np.uint8)
        # Kerf's Pass::Ids background is black (0, 0, 0). Only subtract a non-black corner color if
        # all four corners agree on a uniform synthetic background (never misclassify a 3D mesh that
        # covers top-left pixel (0, 0) as background!).
        corners = (arr[0, 0], arr[0, -1], arr[-1, 0], arr[-1, -1])
        if any(int(c.sum()) <= 12 for c in corners):
            occ_b = arr.sum(axis=-1) > 12
        else:
            bg = arr[0, 0]
            occ_b = (
                (np.abs(arr.astype(np.int16) - bg.astype(np.int16)).sum(axis=-1) > 12)
                & (arr.sum(axis=-1) > 12)
            )
        orig_b = None
        if orig_mask_frames:
            om = orig_mask_frames[min(i, len(orig_mask_frames) - 1)].convert("L")
            if om.size != (w, h):
                om = om.resize((w, h), Image.NEAREST)
            orig_b = np.asarray(om, dtype=np.uint8) > 127

        occ_u8 = occ_b.astype(np.uint8) * 255
        scale = max(1.0, w / 320.0)
        h_px = max(1, int(round(halo_px * scale)))
        s_px = max(0, int(round(shadow_down_px * scale)))
        f_px = max(0.5, float(feather_px) * scale)

        dil_np = np.array(
            Image.fromarray(occ_u8, mode="L").filter(ImageFilter.MaxFilter(h_px * 2 + 1)),
            dtype=np.uint8,
            copy=True,
        )
        if orig_b is not None and orig_b.any():
            # Union original-subject erasure mask with a compact feather margin (keeps background
            # PSNR high outside the erased footprint while letting VACE refine harmonic fill).
            orig_r = max(2, int(round(max(2.0, halo_px * 0.35) * scale)))
            orig_u8 = orig_b.astype(np.uint8) * 255
            orig_dil = np.asarray(
                Image.fromarray(orig_u8, mode="L").filter(ImageFilter.MaxFilter(orig_r * 2 + 1)),
                dtype=np.uint8,
            )
            dil_np = np.maximum(dil_np, orig_dil)
        ys, _ = np.where(occ_b)
        if len(ys) > 0 and s_px > 0:
            y_cut = int(ys.min() + (0.65 if light_dir is not None else 0.72) * (ys.max() - ys.min()))
            foot = np.zeros_like(occ_u8)
            foot[y_cut:, :] = occ_u8[y_cut:, :]
            if light_dir is not None:
                # Directional Minkowski line-segment sweep along ground-projected cast shadow vector.
                sdx, sdy = directional_shadow_offset(light_dir, float(s_px))
                pad_r = max(2, int(round(s_px * 0.45)))
                fnp = np.asarray(
                    Image.fromarray(foot, mode="L").filter(ImageFilter.MaxFilter(pad_r * 2 + 1)),
                    dtype=np.uint8,
                )
                steps_n = 5
                for st in range(1, steps_n + 1):
                    frac = float(st) / float(steps_n)
                    ox = int(round(sdx * frac))
                    oy = int(round(sdy * frac))
                    src_y0 = max(0, -oy)
                    src_y1 = min(h, h - oy)
                    src_x0 = max(0, -ox)
                    src_x1 = min(w, w - ox)
                    if src_y1 > src_y0 and src_x1 > src_x0:
                        dst_y0 = src_y0 + oy
                        dst_x0 = src_x0 + ox
                        seg = fnp[src_y0:src_y1, src_x0:src_x1]
                        dil_np[dst_y0 : dst_y0 + seg.shape[0], dst_x0 : dst_x0 + seg.shape[1]] = (
                            np.maximum(
                                dil_np[dst_y0 : dst_y0 + seg.shape[0], dst_x0 : dst_x0 + seg.shape[1]],
                                seg,
                            )
                        )
            else:
                fnp = np.asarray(
                    Image.fromarray(foot, mode="L").filter(ImageFilter.MaxFilter(s_px * 2 + 1)),
                    dtype=np.uint8,
                )
                shift = s_px // 2
                shifted = np.zeros_like(fnp)
                if shift > 0 and shift < h:
                    shifted[shift:, :] = fnp[:-shift, :]
                else:
                    shifted = fnp
                dil_np = np.maximum(dil_np, shifted)

        hard_im = Image.fromarray(dil_np, mode="L")
        soft_arr = (
            np.asarray(hard_im.filter(ImageFilter.GaussianBlur(radius=f_px)), dtype=np.float32)
            / 255.0
        )
        masks_hard.append(hard_im)
        masks_soft.append(soft_arr)
        occ_list.append(occ_b)
    return masks_hard, masks_soft, occ_list


def build_neutral_reactive_guide(
    clay_frames,
    depth_frames,
    occ_list,
    normal_frames=None,
    lighting=None,
):
    """Compose a clean VACE reactive stream carrying 3D geometry strictly on 3D object pixels
    (`occ_list`) and neutral mid-gray `(127.5, 127.5, 127.5)` (`0.0` in VAE space) everywhere else
    so the dilation/shadow halo never injects dark background blobs into VACE.

    When `normal_frames` and Track 6 solved `lighting` are provided, injects a scene-matched
    Lambertian + Fresnel-rim + color-temperature relit shading cue so the reactive stream already
    agrees with the real background plate's sun/studio direction and chromatic warmth/coolness.
    """
    import numpy as np
    from PIL import Image

    l_vec = None
    key_tint = np.ones(3, dtype=np.float32)
    amb_tint = np.ones(3, dtype=np.float32)
    if lighting and lighting.get("light_dir"):
        lv = np.asarray(lighting["light_dir"], dtype=np.float32).reshape(3)
        ln = float(np.linalg.norm(lv))
        if ln > 1e-5:
            l_vec = lv / ln
        if lighting.get("key_tint"):
            raw_kt = np.asarray(lighting["key_tint"], dtype=np.float32).reshape(1, 1, 3)
            # Keep reactive guide shading primarily luminance-driven (15% subtle color temp) so
            # VACE follows directional light/shadow contrast without staining object albedo.
            key_tint = 0.85 + 0.15 * raw_kt
        if lighting.get("amb_tint"):
            raw_at = np.asarray(lighting["amb_tint"], dtype=np.float32).reshape(1, 1, 3)
            amb_tint = 0.85 + 0.15 * raw_at

    out = []
    for i, occ_b in enumerate(occ_list):
        c_im = clay_frames[min(i, len(clay_frames) - 1)].convert("RGB")
        h, w = occ_b.shape
        if c_im.size != (w, h):
            c_im = c_im.resize((w, h), Image.BILINEAR)
        c_np = np.asarray(c_im, dtype=np.float32)
        relit_np = None
        if normal_frames and l_vec is not None:
            n_im = normal_frames[min(i, len(normal_frames) - 1)].convert("RGB")
            if n_im.size != (w, h):
                n_im = n_im.resize((w, h), Image.BILINEAR)
            n_vec = (np.asarray(n_im, dtype=np.float32) / 255.0) * 2.0 - 1.0
            n_unit = n_vec / np.linalg.norm(n_vec, axis=-1, keepdims=True).clip(min=1e-4)
            ndotl = np.clip((n_unit * l_vec[None, None, :]).sum(axis=-1, keepdims=True), 0.0, 1.0)
            # Soft sky-hemisphere ambient + directional key + gentle grazing Fresnel rim.
            sky_up = 0.5 + 0.5 * np.clip(n_unit[..., 1:2], -1.0, 1.0)
            rim = np.power(1.0 - np.abs(n_unit[..., 2:3]), 2.0) * (0.35 + 0.65 * ndotl)
            shaded = (
                (0.24 + 0.14 * sky_up) * amb_tint
                + 0.62 * ndotl * key_tint
                + 0.14 * rim * key_tint
            )
            relit_np = np.clip(shaded, 0.06, 0.96) * 255.0

        if depth_frames:
            d_im = depth_frames[min(i, len(depth_frames) - 1)].convert("L")
            if d_im.size != (w, h):
                d_im = d_im.resize((w, h), Image.BILINEAR)
            d_raw = np.asarray(d_im, dtype=np.float32) / 255.0
            d_st, _ = _stretch_depth_01(d_raw)
            d_255 = np.repeat(d_st[..., None] * 255.0, 3, axis=-1)
            if relit_np is not None:
                g_obj = 0.36 * c_np + 0.36 * relit_np + 0.28 * d_255
            else:
                g_obj = 0.55 * c_np + 0.45 * d_255
        elif relit_np is not None:
            g_obj = 0.50 * c_np + 0.50 * relit_np
        else:
            g_obj = c_np
        g_clean = np.where(occ_b[..., None], g_obj, 127.5).clip(0.0, 255.0).round().astype(np.uint8)
        out.append(Image.fromarray(g_clean, mode="RGB"))
    return out


def _stretch_depth_01(d):
    """Auto-stretch an occupied 2D float32 depth map `[0, 1]` to `[0.25, 1.0]` over `[p2..p98]`
    so distant 3D scenes do not lose depth contrast."""
    import numpy as np

    occ = d > 0.015
    if not occ.any():
        return d, occ.astype(np.float32)
    vals = d[occ]
    lo = float(np.percentile(vals, 2))
    hi = float(np.percentile(vals, 98))
    if hi - lo < 0.01:
        return np.where(occ, 0.65, 0.0).astype(np.float32), occ.astype(np.float32)
    stretched = np.where(occ, 0.25 + 0.75 * np.clip((d - lo) / (hi - lo), 0.0, 1.0), 0.0)
    return stretched.astype(np.float32), occ.astype(np.float32)


def build_mdl_bandwidth_frames(depth_frames, normal_frames, ids_frames, count):
    """Derive per-pixel MDL continuous-bandwidth maps `omega_c(x, y, t)` in `[0, 255]` from
    Kerf's deterministic 3D G-buffer passes (`depth`, `normals`, `ids`).

    High values (`~255`) mark deterministic 3D geometry silhouettes and high-curvature edges where
    the 3D mesh should control high-frequency detail; mid-low values (`~96..160`) mark flat empty
    background voids where the neural renderer owns high-frequency stochastic texture.
    """
    import numpy as np
    from PIL import Image

    if not depth_frames and not normal_frames and not ids_frames:
        return None
    out = []
    for i in range(max(1, int(count))):
        base_img = (
            depth_frames[min(i, len(depth_frames) - 1)]
            if depth_frames
            else (
                normal_frames[min(i, len(normal_frames) - 1)]
                if normal_frames
                else ids_frames[min(i, len(ids_frames) - 1)]
            )
        )
        w, h = base_img.size
        omega = np.full((h, w), 0.42, dtype=np.float32)

        if ids_frames:
            id_arr = np.asarray(
                ids_frames[min(i, len(ids_frames) - 1)].convert("RGB").resize((w, h), Image.NEAREST),
                dtype=np.float32,
            )
            occ = (id_arr.max(axis=-1) > 4.0).astype(np.float32)
            omega = np.maximum(omega, 0.35 + 0.45 * occ)

        if depth_frames:
            d_raw = (
                np.asarray(
                    depth_frames[min(i, len(depth_frames) - 1)].convert("L").resize((w, h), Image.BILINEAR),
                    dtype=np.float32,
                )
                / 255.0
            )
            d, occ_d = _stretch_depth_01(d_raw)
            gx = np.abs(np.diff(d, axis=1, prepend=d[:, :1]))
            gy = np.abs(np.diff(d, axis=0, prepend=d[:1, :]))
            edge_d = np.clip((gx + gy) * 6.0, 0.0, 1.0)
            omega = np.maximum(omega, 0.30 + 0.45 * occ_d + 0.25 * edge_d)

        if normal_frames:
            n = (
                np.asarray(
                    normal_frames[min(i, len(normal_frames) - 1)].convert("RGB").resize((w, h), Image.BILINEAR),
                    dtype=np.float32,
                )
                / 255.0
            )
            occ_n = (n.max(axis=-1) > 0.03).astype(np.float32)
            gnx = np.linalg.norm(np.diff(n, axis=1, prepend=n[:, :1, :]), axis=-1)
            gny = np.linalg.norm(np.diff(n, axis=0, prepend=n[:1, :, :]), axis=-1)
            curv = np.clip((gnx + gny) * 2.5, 0.0, 1.0)
            omega = np.maximum(omega, 0.35 + 0.40 * occ_n + 0.25 * curv)

        u8 = np.clip(omega * 255.0, 0.0, 255.0).round().astype(np.uint8)
        out.append(Image.fromarray(u8, mode="L"))
    return out


def fuse_multipass_guide(
    video,
    depth_frames,
    normal_frames,
    weight=0.15,
    keep_first=False,
    light_dir=None,
):
    """Enrich a 3D clay guide with analytical camera-space normal key-fill shading (in Kerf's `+Y`
    up, `+Z` toward-camera normal basis) and depth-contour cues when auxiliary dense passes
    (`guide_depth`, `guide_normals`) are provided.

    Preserves Frame 0 untouched when `keep_first=True` and leaves `video` unchanged when `weight <= 0`.
    """
    import numpy as np
    from PIL import Image

    w_blend = max(0.0, min(0.5, float(weight)))
    if w_blend <= 1e-6 or (not depth_frames and not normal_frames):
        return video
    fused = []
    if light_dir is not None:
        l_vec = np.asarray(light_dir, dtype=np.float32).reshape(3)
    else:
        l_vec = np.array([-0.35, 0.55, 0.76], dtype=np.float32)
    l_vec /= max(1e-6, float(np.linalg.norm(l_vec)))
    for idx, frame in enumerate(video):
        if keep_first and idx == 0:
            fused.append(frame)
            continue
        base = np.asarray(frame.convert("RGB"), dtype=np.float32) / 255.0
        h, w = base.shape[:2]
        cue = base.copy()
        if normal_frames:
            n_img = normal_frames[min(idx, len(normal_frames) - 1)].convert("RGB")
            if n_img.size != (w, h):
                n_img = n_img.resize((w, h), Image.BILINEAR)
            n_rgb = np.asarray(n_img, dtype=np.float32) / 255.0
            occ = (n_rgb.max(axis=-1, keepdims=True) > 0.03).astype(np.float32)
            n_vec = n_rgb * 2.0 - 1.0
            n_norm = np.linalg.norm(n_vec, axis=-1, keepdims=True).clip(min=1e-4)
            n_unit = n_vec / n_norm
            ndotl = np.clip((n_unit * l_vec[None, None, :]).sum(axis=-1, keepdims=True), 0.0, 1.0)
            shade = 0.22 + 0.78 * ndotl
            cue = np.where(occ > 0.5, 0.65 * cue + 0.35 * shade, cue)
        if depth_frames:
            d_img = depth_frames[min(idx, len(depth_frames) - 1)].convert("L")
            if d_img.size != (w, h):
                d_img = d_img.resize((w, h), Image.BILINEAR)
            d_raw = np.asarray(d_img, dtype=np.float32) / 255.0
            d, _ = _stretch_depth_01(d_raw)
            gx = np.abs(np.diff(d, axis=1, prepend=d[:, :1]))
            gy = np.abs(np.diff(d, axis=0, prepend=d[:1, :]))
            contour = np.clip((gx + gy) * 4.5, 0.0, 0.6)[..., None]
            cue = np.clip(cue * (1.0 - 0.5 * contour), 0.0, 1.0)
        mixed = np.clip((1.0 - w_blend) * base + w_blend * cue, 0.0, 1.0)
        fused.append(Image.fromarray((mixed * 255.0).round().astype(np.uint8), mode="RGB"))
    return fused


def _causal_vae_frame_index(vid_slice: int, n_vid: int) -> int:
    """Map Wan2.1 causal 3D VAE video slice `k` to its representative source frame index.

    Slice 0 encodes frame 0 alone; slice `k >= 1` encodes frames `4*(k-1)+1 .. 4*k`
    (midpoint `4*k - 2`, clamped to `n_vid - 1`).
    """
    if n_vid <= 1 or vid_slice <= 0:
        return 0
    return min(n_vid - 1, 4 * vid_slice - 2)


def decode_kerf_motion_flow(motion_frames, t_vid, h_lat, w_lat):
    """Decode Kerf's analytical `Pass::Motion` RGB frames onto the causal VAE latent grid
    `(t_vid, 2, h_lat, w_lat)` in normalized `[-1, 1]` grid_sample displacement units.

    Kerf encodes motion as `R = 0.5 + dx / (2 * most)`, `G = 0.5 + dy / (2 * most)`, `B = 1` where
    `most = 0.125 * frame_height` (see `kerf_model::making::Pass::Motion`).
    """
    import numpy as np
    from PIL import Image

    if not motion_frames:
        return None
    n_m = len(motion_frames)
    flow = np.zeros((t_vid, 2, h_lat, w_lat), dtype=np.float32)
    valid = np.zeros((t_vid, 1, h_lat, w_lat), dtype=np.float32)
    aspect = float(w_lat) / max(1.0, float(h_lat))
    for t in range(t_vid):
        fi = _causal_vae_frame_index(t, n_m)
        img = motion_frames[fi].convert("RGB").resize((w_lat, h_lat), Image.BOX)
        arr = np.asarray(img, dtype=np.float32) / 255.0
        v = (arr[..., 2] > 0.5).astype(np.float32)
        # Displacements in shares of frame height (`most = 0.125`), mapped to grid_sample [-1, 1] span (2.0).
        # Apply a 1-LSB deadzone around 0.5 (127..128 in 8-bit) so stationary pixels never micro-blur.
        raw_dx = arr[..., 0] - 0.5
        raw_dy = arr[..., 1] - 0.5
        raw_dx = np.where(np.abs(raw_dx) <= (1.0 / 255.0), 0.0, raw_dx)
        raw_dy = np.where(np.abs(raw_dy) <= (1.0 / 255.0), 0.0, raw_dy)
        dx_h = raw_dx * 0.25 * v
        dy_h = raw_dy * 0.25 * v
        flow[t, 0] = np.clip(2.0 * dx_h / max(0.25, aspect), -0.5, 0.5)
        flow[t, 1] = np.clip(2.0 * dy_h, -0.5, 0.5)
        valid[t, 0] = v
    return flow, valid


def compute_disocclusion_field(
    prev_react,
    new_react,
    prev_depth_lat=None,
    new_depth_lat=None,
    prev_norm_lat=None,
    new_norm_lat=None,
):
    """Compute spatially varying 3D disocclusion & geometric-change mask `D(t, y, x) in [0, 1]`
    on the video latent grid `(1, 1, t_vid, h, w)`.

    Combines depth-jump discontinuities, surface-normal orientation deltas (3D rotation/relighting),
    and reactive latent perturbations so the Continuation Homotopy bridge re-injects noise ONLY
    where 3D visibility or surface orientation actually changed, preventing ghosting on disoccluded
    regions while preserving cleanly advected surfaces.
    """
    import torch

    diff_r = (new_react.float() - prev_react.float()).abs().mean(dim=1, keepdim=True)
    scale_r = prev_react.float().abs().mean().clamp(min=0.15)
    d_field = (diff_r / (scale_r * 1.35)).clamp(0.0, 1.0)

    if prev_depth_lat is not None and new_depth_lat is not None and prev_depth_lat.shape == new_depth_lat.shape:
        d_jump = (new_depth_lat.float() - prev_depth_lat.float()).abs()
        # A sharp depth discontinuity (> 12% full-range jump) signals occlusion/disocclusion.
        d_occ = (d_jump / 0.14).clamp(0.0, 1.0)
        d_field = torch.maximum(d_field, d_occ)

    if prev_norm_lat is not None and new_norm_lat is not None and prev_norm_lat.shape == new_norm_lat.shape:
        # Cosine distance `(1 - dot(n0, n1)) / 2` detects 3D rotation & shading change.
        n0 = prev_norm_lat.float() * 2.0 - 1.0
        n1 = new_norm_lat.float() * 2.0 - 1.0
        n0 = n0 / n0.norm(dim=1, keepdim=True).clamp(min=1e-4)
        n1 = n1 / n1.norm(dim=1, keepdim=True).clamp(min=1e-4)
        ang_delta = ((1.0 - (n0 * n1).sum(dim=1, keepdim=True)) * 0.5).clamp(0.0, 1.0)
        d_field = torch.maximum(d_field, (ang_delta * 1.4).clamp(0.0, 1.0))

    return d_field


def latent_lagrangian_advect(
    prev_cond,
    new_cond,
    prev_x0,
    num_refs,
    keep_first=True,
    motion_frames=None,
    disocc_field=None,
    prev_motion_frames=None,
):
    """3D-guided Lagrangian latent advection along the edit homotopy `prev_cond -> new_cond`.

    Strictly enforces the zero-edit identity invariant: when `prev_cond == new_cond` (identical
    conditioning rerun), returns `prev_x0` unchanged (`0.0` drift) rather than spuriously warping
    moving objects along inter-frame temporal optical flow. When conditioning actually changed,
    applies global FFT phase alignment plus local 3D flow transport gated to edited regions (or
    differential edit-homotopy flow `flow_new - flow_prev` when `prev_motion_frames` is given).
    """
    import torch
    import torch.nn.functional as F

    _, _, t_vid, h, w = prev_cond.shape
    start_t = 1 if (keep_first and t_vid > 1) else 0
    mean_disocc = float(disocc_field.mean().item()) if disocc_field is not None else 0.0

    cond_delta = (new_cond.float() - prev_cond.float()).abs().mean(dim=1, keepdim=True)
    rel_edit = float(
        (new_cond.float() - prev_cond.float()).norm().item()
        / (float(prev_cond.float().norm().item()) + 1e-6)
    )
    if rel_edit <= 1e-6:
        zero_shifts = [(0, 0) for _ in range(start_t, t_vid)]
        return prev_x0.clone(), mean_disocc, "identity", zero_shifts

    # First apply global FFT phase alignment to compensate camera/edit shifts.
    warped_x0, shifts = latent_phase_shift_2d(
        prev_cond, new_cond, prev_x0, num_refs, keep_first=keep_first
    )
    mode = "phase_2d"

    if motion_frames:
        decoded = decode_kerf_motion_flow(motion_frames, t_vid, h, w)
        if decoded is not None:
            flow_np, valid_np = decoded
            if prev_motion_frames:
                prev_dec = decode_kerf_motion_flow(prev_motion_frames, t_vid, h, w)
                if prev_dec is not None:
                    flow_np = flow_np - prev_dec[0]
            flow_t = torch.from_numpy(flow_np).to(device=prev_x0.device, dtype=torch.float32)
            valid_t = torch.from_numpy(valid_np).to(device=prev_x0.device, dtype=torch.float32)
            yy, xx = torch.meshgrid(
                torch.linspace(-1.0, 1.0, h, device=prev_x0.device),
                torch.linspace(-1.0, 1.0, w, device=prev_x0.device),
                indexing="ij",
            )
            edit_scale = float(prev_cond.float().abs().mean().item())
            edit_thr = max(1e-5, edit_scale * 1e-3)
            for t in range(start_t, t_vid):
                if float(valid_t[t].max().item()) < 0.5:
                    continue
                edit_mask = (cond_delta[0, 0, t] > edit_thr).to(dtype=torch.float32)
                if float(edit_mask.max().item()) < 0.5:
                    continue
                # Backward Lagrangian advection gated strictly to valid edited regions.
                gx = (xx - flow_t[t, 0]).clamp(-1.0, 1.0)
                gy = (yy - flow_t[t, 1]).clamp(-1.0, 1.0)
                grid = torch.stack([gx, gy], dim=-1).unsqueeze(0)
                sl = warped_x0[:, :, num_refs + t, :, :].float()
                adv = F.grid_sample(
                    sl, grid, mode="bilinear", padding_mode="border", align_corners=True
                )
                v_mask = (valid_t[t] * edit_mask.unsqueeze(0)).unsqueeze(0)
                blended = v_mask * adv + (1.0 - v_mask) * sl
                warped_x0[:, :, num_refs + t, :, :] = blended.to(prev_x0.dtype)
            mode = "lagrangian_3d"

    return warped_x0, mean_disocc, mode, shifts


def inhomogeneous_homotopy_bridge(warped_x0, base_eps, s0, num_refs, disocc_field=None, keep_first=True):
    """Build spatially inhomogeneous Continuation Homotopy bridge:
      x_{s(x,y,t)} = (1 - sigma_local) * warped_x0 + sigma_local * eps
    where `sigma_local = s0 + (1 - s0) * disocc(x, y, t)` on generated slices, locking reference
    slices and Frame 0 strictly to the uniform base schedule `s0`.
    """
    import torch

    if disocc_field is None:
        return (1.0 - s0) * warped_x0 + s0 * base_eps
    sigma_map = torch.full(
        (1, 1, warped_x0.shape[2], warped_x0.shape[3], warped_x0.shape[4]),
        float(s0),
        device=warped_x0.device,
        dtype=warped_x0.dtype,
    )
    t_vid = disocc_field.shape[2]
    local_s = (float(s0) + (1.0 - float(s0)) * disocc_field.to(device=warped_x0.device, dtype=warped_x0.dtype)).clamp(
        float(s0), 0.995
    )
    start_t = 1 if (keep_first and t_vid > 1) else 0
    if start_t < t_vid:
        sigma_map[:, :, num_refs + start_t : num_refs + t_vid, :, :] = local_s[:, :, start_t:t_vid, :, :]
    return (1.0 - sigma_map) * warped_x0 + sigma_map * base_eps


def _frames_to_latent_grid(frames, t_vid, h_lat, w_lat, channels, device):
    """Pool auxiliary dense guide frames (`depth` C=1 or `normals` C=3) onto `(1, C, t_vid, h_lat, w_lat)`."""
    import numpy as np
    import torch
    from PIL import Image

    if not frames:
        return None
    n = len(frames)
    mode = "L" if channels == 1 else "RGB"
    out = np.zeros((1, channels, t_vid, h_lat, w_lat), dtype=np.float32)
    for t in range(t_vid):
        fi = _causal_vae_frame_index(t, n)
        img = frames[fi].convert(mode).resize((w_lat, h_lat), Image.BOX)
        arr = np.asarray(img, dtype=np.float32) / 255.0
        if channels == 1:
            out[0, 0, t] = arr
        else:
            out[0, :, t] = arr.transpose(2, 0, 1)
    return torch.from_numpy(out).to(device=device, dtype=torch.float32)


def _surrogate_frame_indices(num_frames, t_lat):
    """Map each causal VAE temporal slice `0..t_lat` to its representative RGB frame index."""
    if t_lat <= 1:
        return [0]
    idxs = [0] + [min(num_frames - 1, 4 * k - 1) for k in range(1, t_lat)]
    idxs[-1] = max(0, num_frames - 1)
    return idxs


def fit_ridge_surrogate_decoder(z_lat, rgb_frames_01, lam=1.0):
    """Fit a scene-adaptive linear 3x3-latent-patch -> 4x4x3 RGB Koopman observation decoder in
    closed form (`np.linalg.solve` on CPU ~0.5 ms, avoiding ROCm hipSOLVER cold-load latency)."""
    import numpy as np
    import torch
    import torch.nn.functional as F

    _, c, t_lat, hl, wl = z_lat.shape
    t_rgb = rgb_frames_01.shape[0]
    frame_idxs = _surrogate_frame_indices(t_rgb, t_lat)

    tgt = torch.from_numpy(rgb_frames_01[frame_idxs]).to(z_lat.device, dtype=torch.float32)
    tgt = tgt.permute(0, 3, 1, 2)
    tgt_half = F.interpolate(tgt, size=(hl * 4, wl * 4), mode="area")
    y = tgt_half.view(t_lat, 3, hl, 4, wl, 4).permute(0, 2, 4, 1, 3, 5).reshape(-1, 48)

    z_2d = z_lat[0].float().permute(1, 0, 2, 3)
    patches = F.unfold(F.pad(z_2d, (1, 1, 1, 1), mode="replicate"), kernel_size=3)
    x = patches.permute(0, 2, 1).reshape(-1, c * 9)
    ones = torch.ones((x.shape[0], 1), device=x.device, dtype=torch.float32)
    x_aug = torch.cat([x, ones], dim=1)

    # Solve tiny (145x145) SPD system on CPU (~0.4 ms) so there is zero GPU solver overhead.
    xtx = (x_aug.T @ x_aug).detach().cpu().numpy().astype(np.float64)
    xtx += float(lam) * np.eye(xtx.shape[0], dtype=np.float64)
    xty = (x_aug.T @ y).detach().cpu().numpy().astype(np.float64)
    w_np = np.linalg.solve(xtx, xty).astype(np.float32)
    return torch.from_numpy(w_np).to(device=z_lat.device, dtype=torch.float32), frame_idxs


def apply_ridge_surrogate_decoder(z_lat, w_mat, out_h, out_w, num_frames):
    """Apply the scene-adaptive Ridge surrogate decoder (~0.9 ms on GPU) and expand latent slices
    to `num_frames` RGB `[0, 1]` frames."""
    import numpy as np
    import torch
    import torch.nn.functional as F

    _, c, t_lat, hl, wl = z_lat.shape
    z_2d = z_lat[0].float().permute(1, 0, 2, 3)
    patches = F.unfold(F.pad(z_2d, (1, 1, 1, 1), mode="replicate"), kernel_size=3)
    x = patches.permute(0, 2, 1).reshape(-1, c * 9)
    ones = torch.ones((x.shape[0], 1), device=x.device, dtype=torch.float32)
    pred = torch.cat([x, ones], dim=1) @ w_mat.to(device=x.device, dtype=torch.float32)
    pred_img = (
        pred.view(t_lat, hl, wl, 3, 4, 4).permute(0, 3, 1, 4, 2, 5).reshape(t_lat, 3, hl * 4, wl * 4)
    )
    pred_up = F.interpolate(pred_img, size=(out_h, out_w), mode="bilinear", align_corners=False)
    key_rgb = pred_up.permute(0, 2, 3, 1).clamp(0.0, 1.0).detach().cpu().numpy()
    if num_frames <= 1 or t_lat == 1:
        return np.repeat(key_rgb[:1], max(1, num_frames), axis=0)
    # Piecewise linear interpolation between causal latent slice anchors [0, 3, 7, ...].
    anchors = np.array(_surrogate_frame_indices(num_frames, t_lat), dtype=np.float32)
    out = np.empty((num_frames, out_h, out_w, 3), dtype=np.float32)
    for fi in range(num_frames):
        idx = int(np.searchsorted(anchors, fi, side="right")) - 1
        idx = max(0, min(t_lat - 2, idx))
        a0, a1 = float(anchors[idx]), float(anchors[idx + 1])
        alpha = 0.0 if a1 <= a0 else max(0.0, min(1.0, (fi - a0) / (a1 - a0)))
        out[fi] = (1.0 - alpha) * key_rgb[idx] + alpha * key_rgb[idx + 1]
    return out


def _flag(more, name, default=False):
    val = more.get(name, default)
    if isinstance(val, bool):
        return val
    if isinstance(val, str):
        return val.strip().lower() in ("1", "true", "yes", "on")
    return bool(val)


def _parse_bg_preserve_mode(more):
    """Parse `more["bg_preserve"]` into an explicit tri-state: `"auto"` | `True` | `False`.

    - `"auto"` (default in `SPEC["more"]["bg_preserve"]`, also used when omitted or `None`):
      auto-activates background preservation when an explicit clean-plate `bg` (`guides["bg"]`
      or KPB `"bg"`) AND `ids` are present, without promoting a composited KPB `"picture"` pass.
    - `True` (`True`, `"true"`, `"1"`, `"yes"`, `"on"`): activates background preservation and
      allows falling back to KPB `"picture"` when no explicit clean-plate `"bg"` is supplied.
    - `False` (`False`, `"false"`, `"0"`, `"no"`, `"off"`): disables both KPB `"picture"`
      fallback and background preservation even when `"bg"` + `"ids"` are present.
    """
    val = more.get("bg_preserve")
    if val is None:
        return "auto"
    if isinstance(val, bool):
        return val
    if isinstance(val, str):
        s = val.strip().lower()
        if s in ("", "auto"):
            return "auto"
        if s in ("1", "true", "yes", "on"):
            return True
        return False
    return bool(val)


def _encode_vae_norm(vae, x, latents_mean, latents_std):
    import torch

    with torch.no_grad():
        z = vae.encode(x.to(dtype=vae.dtype)).latent_dist.mode()
        return ((z.float() - latents_mean) * latents_std).to(vae.dtype)


def plan_temporal_windows(count, window_frames=21, overlap_frames=5):
    """Partition `[0, count)` into causal-VAE-aligned (`4m + 1`) overlapping temporal charts
    `[(start, end, overlap), ...]` for linear-VRAM long-video 3D neural VFX stitching.

    - Enforces `window_frames` and `overlap_frames` to exact `4k + 1` Wan2.1 causal VAE cadence.
    - Returns a single window `[(0, count, 0)]` with zero overhead when `count <= window_frames`.
    - Guarantees every window produces at least 4 new frames and adjacent windows share an exact
      causal overlap `ov = 4k + 1 >= 5` so VACE's temporal attention sees both appearance and velocity.
    """
    n = max(1, int(count))
    w_align = max(9, ((max(9, int(window_frames)) - 1) // 4) * 4 + 1)
    o_align = max(5, ((max(5, int(overlap_frames)) - 1) // 4) * 4 + 1)
    o_align = min(o_align, w_align - 4)
    if n <= w_align:
        return [(0, n, 0)]

    stride = max(4, w_align - o_align)
    windows = []
    s = 0
    prev_end = 0
    while s < n:
        e = min(n, s + w_align)
        ov = 0 if s == 0 else max(0, prev_end - s)
        # Ensure the tail window advances by >= 4 frames and stays causal-VAE aligned (`4m + 1`)
        # whenever `n` is `4k + 1`.
        if s > 0 and (e - s) < o_align + 4:
            target_len = min(w_align, max(o_align + 4, ((e - max(0, e - w_align) - 1) // 4) * 4 + 1))
            s = max(0, e - target_len)
            # Snap `s` to a 4-frame stride from `prev_end - 1` so `prev_end - s` stays `4k + 1`.
            if prev_end > s:
                rem = (prev_end - s - 1) % 4
                if rem != 0 and s >= (4 - rem):
                    s -= 4 - rem
            ov = max(0, prev_end - s)
        windows.append((s, e, ov))
        prev_end = e
        if e >= n:
            break
        s += stride
    # Avoid degenerate 1-generated-slice tail stubs (`e - prev_e <= 4`): if the previous window has
    # spare stride (`>= 12` new frames), shift the final boundary earlier by 4 frames (1 causal
    # VAE slice) so both trailing windows keep `>= 2` generated slices at zero extra compute.
    if len(windows) >= 2:
        ps, pe, pov = windows[-2]
        ls, le, lov = windows[-1]
        prev_new = pe - (ps + pov)
        last_new = le - (ls + lov)
        if last_new <= 4 and prev_new >= 12 and (pe - 4) > (ps + pov) and ls >= 4:
            windows[-2] = (ps, pe - 4, pov)
            windows[-1] = (ls - 4, le, lov)
    return windows


def partition_of_unity_blend(prev_tail, cur_head):
    """Blend overlapping video frames `(ov, H, W, 3)` with a $C^1$ raised-cosine (Hann)
    partition-of-unity ramp (`w[0] = 0.0`, `w[-1] = 1.0`, `w + (1 - w) == 1` everywhere)."""
    import numpy as np

    ov = int(min(prev_tail.shape[0], cur_head.shape[0]))
    if ov <= 0:
        return cur_head
    if ov == 1:
        return 0.5 * prev_tail[:1] + 0.5 * cur_head[:1]
    t = np.linspace(0.0, np.pi, ov, dtype=np.float32)
    w = (0.5 * (1.0 - np.cos(t))).reshape(ov, 1, 1, 1)
    return np.clip((1.0 - w) * prev_tail[:ov] + w * cur_head[:ov], 0.0, 1.0)


def _srgb_to_oklab(rgb):
    """Exact Björn Ottosson Oklab forward transform (`rgb` in `[0, 1]` float32/float64 -> `(..., 3)`)."""
    import numpy as np

    c = np.clip(rgb.astype(np.float64), 0.0, 1.0)
    lin = np.where(c <= 0.04045, c / 12.92, np.power((c + 0.055) / 1.055, 2.4))
    r, g, b = lin[..., 0], lin[..., 1], lin[..., 2]
    l = np.maximum(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b, 0.0)
    m = np.maximum(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b, 0.0)
    s = np.maximum(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b, 0.0)
    l_ = np.cbrt(l)
    m_ = np.cbrt(m)
    s_ = np.cbrt(s)
    L = 0.2104542553 * l_ + 0.7936177850 * m_ - 0.0040720468 * s_
    a = 1.9779984951 * l_ - 2.4285922050 * m_ + 0.4505937099 * s_
    b_ = 0.0259040371 * l_ + 0.7827717662 * m_ - 0.8086757660 * s_
    return np.stack([L, a, b_], axis=-1)


def _oklab_to_srgb(lab):
    """Exact inverse Oklab transform (`(..., 3)` -> sRGB float32 clipped to `[0, 1]`)."""
    import numpy as np

    L, a, b_ = lab[..., 0], lab[..., 1], lab[..., 2]
    l_ = L + 0.3963377774 * a + 0.2158037573 * b_
    m_ = L - 0.1055613458 * a - 0.0638541728 * b_
    s_ = L - 0.0894841775 * a - 1.2914855480 * b_
    l = l_ * l_ * l_
    m = m_ * m_ * m_
    s = s_ * s_ * s_
    r_lin = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s
    g_lin = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s
    b_lin = -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s
    lin = np.clip(np.stack([r_lin, g_lin, b_lin], axis=-1), 0.0, 1.0)
    srgb = np.where(lin <= 0.0031308, 12.92 * lin, 1.055 * np.power(lin, 1.0 / 2.4) - 0.055)
    return np.clip(srgb, 0.0, 1.0).astype(np.float32)


def optimal_transport_color_match(
    src_frames,
    ref_frames,
    src_occ=None,
    ref_occ=None,
    blend_masks=None,
    strength=0.60,
    ramp_frames=0,
    bg_luma_delta=0.0,
):
    """Closed-loop Monge-Kantorovich Gaussian $W_2$ Optimal-Transport color-drift lock in
    perceptual Oklab space across multi-window VACE renders.

    Computes the unique symmetric positive-definite Brenier optimal transport map
    $T(x) = \\mu_r + A (x - \\mu_s)$ with
    $A = \\Sigma_s^{-1/2} (\\Sigma_s^{1/2} \\Sigma_r \\Sigma_s^{1/2})^{1/2} \\Sigma_s^{-1/2}$
    (eigenvalue-clamped to `[0.72, 1.38]`) strictly inside the foreground occupancy mask, while
    allowing genuine exterior background illumination changes (`bg_luma_delta`) to pass through
    the luminance channel and keeping untouched background pixels strictly bit-exact.
    """
    import numpy as np

    alpha = float(np.clip(strength, 0.0, 1.0))
    src = np.asarray(src_frames, dtype=np.float32)
    ref = np.asarray(ref_frames, dtype=np.float32)
    if alpha <= 1e-6 or src.ndim != 4 or ref.ndim != 4 or src.shape[0] == 0 or ref.shape[0] == 0:
        return src, {"applied": False, "w2_before": 0.0, "w2_after": 0.0, "mean_shift": 0.0}

    t_s, h_s, w_s, _ = src.shape
    t_r, h_r, w_r, _ = ref.shape

    src_lab = _srgb_to_oklab(src)
    ref_lab = _srgb_to_oklab(ref)

    if src_occ is not None:
        s_mask = np.asarray(src_occ, dtype=np.float32) > 0.5
        if s_mask.shape != (t_s, h_s, w_s):
            s_mask = np.broadcast_to(s_mask[:1], (t_s, h_s, w_s))
    else:
        s_mask = np.ones((t_s, h_s, w_s), dtype=bool)

    if ref_occ is not None:
        r_mask = np.asarray(ref_occ, dtype=np.float32) > 0.5
        if r_mask.shape != (t_r, h_r, w_r):
            r_mask = np.broadcast_to(r_mask[:1], (t_r, h_r, w_r))
    else:
        r_mask = np.ones((t_r, h_r, w_r), dtype=bool)

    # Measure source distribution from post-overlap frames when available so the transport targets
    # the newly generated tail without being diluted by the already-locked overlap prefix.
    stat_start = min(max(0, int(ramp_frames)), max(0, t_s - 1))
    xs = src_lab[stat_start:][s_mask[stat_start:]]
    if xs.shape[0] < 32:
        xs = src_lab[s_mask]
    yr = ref_lab[r_mask]
    if xs.shape[0] < 32 or yr.shape[0] < 32:
        return src, {"applied": False, "w2_before": 0.0, "w2_after": 0.0, "mean_shift": 0.0}

    eps = 2e-4
    mu_s = xs.mean(axis=0)
    mu_r = yr.mean(axis=0).copy()
    # Allow real scene exposure/lighting shifts from exterior background to pass through L channel.
    mu_r[0] = float(np.clip(mu_r[0] + float(np.clip(bg_luma_delta, -0.15, 0.15)), 0.05, 0.96))

    xc = xs - mu_s
    yc = yr - yr.mean(axis=0)
    cov_s = (xc.T @ xc) / max(1, xs.shape[0] - 1) + eps * np.eye(3, dtype=np.float64)
    cov_r = (yc.T @ yc) / max(1, yr.shape[0] - 1) + eps * np.eye(3, dtype=np.float64)
    cov_s = 0.5 * (cov_s + cov_s.T)
    cov_r = 0.5 * (cov_r + cov_r.T)

    # Exact symmetric matrix square root & inverse square root via eigendecomposition.
    ev_s, q_s = np.linalg.eigh(cov_s)
    ev_s = np.maximum(ev_s, eps)
    s_half = (q_s * np.sqrt(ev_s)) @ q_s.T
    s_inv_half = (q_s / np.sqrt(ev_s)) @ q_s.T

    m_mat = s_half @ cov_r @ s_half
    m_mat = 0.5 * (m_mat + m_mat.T)
    ev_m, q_m = np.linalg.eigh(m_mat)
    ev_m = np.maximum(ev_m, 1e-10)
    m_half = (q_m * np.sqrt(ev_m)) @ q_m.T

    # Analytical Gaussian 2-Wasserstein distance before transport.
    bures2 = max(0.0, float(np.trace(cov_s + cov_r - 2.0 * m_half)))
    w2_before = math.sqrt(float(np.sum((mu_s - mu_r) ** 2)) + bures2)

    # Symmetric positive-definite Monge map A with bounded eigenvalues [0.72, 1.38].
    a_raw = s_inv_half @ m_half @ s_inv_half
    a_raw = 0.5 * (a_raw + a_raw.T)
    ev_a, q_a = np.linalg.eigh(a_raw)
    ev_a_clamped = np.clip(ev_a, 0.72, 1.38)
    a_mat = (q_a * ev_a_clamped) @ q_a.T

    # Temporal ramp: smoothly ramp 0 -> alpha over `ramp_frames` to prevent any seam discontinuity.
    t_weights = np.full((t_s,), alpha, dtype=np.float64)
    rf = min(max(0, int(ramp_frames)), t_s)
    if rf > 0:
        t_weights[:rf] = alpha * 0.5 * (1.0 - np.cos(np.linspace(0.0, np.pi, rf, dtype=np.float64)))

    if blend_masks is not None:
        sp_mask = np.clip(np.asarray(blend_masks, dtype=np.float64), 0.0, 1.0)
        if sp_mask.shape != (t_s, h_s, w_s):
            sp_mask = np.broadcast_to(sp_mask[:1], (t_s, h_s, w_s))
    else:
        sp_mask = s_mask.astype(np.float64)

    # Apply transport strictly where `sp_mask > 0`; untouched exterior stays bit-exact verbatim!
    mapped_lab = np.einsum("ij,...j->...i", a_mat, src_lab - mu_s) + mu_r
    eff_w = (t_weights[:, None, None] * sp_mask)[..., None]
    out_lab = src_lab + eff_w * (mapped_lab - src_lab)
    out_rgb_all = _oklab_to_srgb(out_lab)
    out_rgb = np.where(eff_w > 1e-6, out_rgb_all, src).astype(np.float32)

    # Measure post-transport W2 distance on post-overlap foreground samples.
    out_lab_chk = _srgb_to_oklab(out_rgb[stat_start:])
    xo = out_lab_chk[s_mask[stat_start:]]
    if xo.shape[0] >= 32:
        mu_o = xo.mean(axis=0)
        xoc = xo - mu_o
        cov_o = (xoc.T @ xoc) / max(1, xo.shape[0] - 1) + eps * np.eye(3, dtype=np.float64)
        cov_o = 0.5 * (cov_o + cov_o.T)
        ev_o, q_o = np.linalg.eigh(cov_o)
        o_half = (q_o * np.sqrt(np.maximum(ev_o, eps))) @ q_o.T
        mo = 0.5 * (o_half @ cov_r @ o_half + (o_half @ cov_r @ o_half).T)
        ev_mo = np.maximum(np.linalg.eigvalsh(mo), 1e-10)
        bures2_after = max(0.0, float(np.trace(cov_o + cov_r) - 2.0 * np.sum(np.sqrt(ev_mo))))
        w2_after = math.sqrt(float(np.sum((mu_o - mu_r) ** 2)) + bures2_after)
    else:
        w2_after = w2_before

    mean_shift = float(np.mean(np.abs(out_rgb[s_mask] - src[s_mask])))
    return out_rgb, {
        "applied": True,
        "w2_before": round(w2_before, 5),
        "w2_after": round(w2_after, 5),
        "mean_shift": round(mean_shift, 5),
    }


def advect_latent_noise_tail(prev_eps_tail, motion_frames, t_vid_win, h_lat, w_lat):
    """Measure-preserving Common Random Numbers (CRN) noise transport across temporal windows.

    Bilinear `grid_sample` low-pass filters white Gaussian noise (killing high spatial frequencies
    even after variance rescaling), which pushes rectified-flow DiTs off-distribution. Instead,
    this extracts the median active 3D object velocity `(dy, dx)` from Kerf's `Pass::Motion` pass
    and applies a **bijective torus permutation** (`torch.roll`), which preserves exact i.i.d.
    $\mathcal{N}(0, I)$ statistics and flat power spectral density $S(\omega) \equiv 1$ everywhere.
    """
    import numpy as np
    import torch

    if prev_eps_tail is None:
        return None
    t_ov = int(prev_eps_tail.shape[2])
    if t_ov <= 0 or t_vid_win <= 0:
        return None
    out = prev_eps_tail.detach().clone()
    if not motion_frames or t_ov >= t_vid_win:
        return out

    decoded = decode_kerf_motion_flow(motion_frames, t_vid_win, h_lat, w_lat)
    if decoded is None:
        return out
    flow_np, valid_np = decoded
    if t_ov >= flow_np.shape[0] or float(valid_np[t_ov].max()) < 0.5:
        return out

    # Compute exact integer latent-cell displacement from active 3D motion pixels.
    vm_np = valid_np[t_ov, 0] > 0.5
    dx_norm = float(np.median(flow_np[t_ov, 0][vm_np]))
    dy_norm = float(np.median(flow_np[t_ov, 1][vm_np]))
    # Convert normalized `[-1, 1]` flow span (`2.0`) to integer latent cells.
    dx_cells = int(round(dx_norm * 0.5 * float(w_lat)))
    dy_cells = int(round(dy_norm * 0.5 * float(h_lat)))

    # Bijective torus shift on the final overlap slice preserves exact i.i.d. N(0, I) whiteness.
    last_sl = out[:, :, -1, :, :]
    adv_exact = torch.roll(last_sl, shifts=(dy_cells, dx_cells), dims=(-2, -1))
    valid_t = torch.from_numpy(valid_np[t_ov]).to(device=out.device, dtype=out.dtype).unsqueeze(0)
    return (out, adv_exact, valid_t)


# ---------------------------------------------------------------------------
# 4D Scene-Graph-as-Pixels Control (Unified λ-field + 0-NFE Bypass + Checkpoint Tree)
# ---------------------------------------------------------------------------


def parse_region_lambdas(spec) -> dict:
    """Parse per-ID λ preservation map from either a dict or compact `#rrggbb=0.9,...` string."""
    if not spec:
        return {}
    if isinstance(spec, dict):
        items = spec.items()
    else:
        items = []
        for tok in str(spec).split(","):
            tok = tok.strip()
            if "=" in tok:
                k, v = tok.split("=", 1)
                items.append((k.strip(), v.strip()))
    out = {}
    for k, v in items:
        ks = str(k).strip().lstrip("#")
        if len(ks) != 6:
            continue
        try:
            rgb = (int(ks[0:2], 16), int(ks[2:4], 16), int(ks[4:6], 16))
            raw_v = float(v)
            if not math.isfinite(raw_v):
                continue
            lam = max(0.0, min(1.0, raw_v))
        except ValueError:
            continue
        out[rgb] = lam
    return out


def build_id_lambda_field(
    ids_frames,
    region_lambdas,
    default_lambda: float = 0.0,
    t_lat: int = 1,
    h_lat: int = 1,
    w_lat: int = 1,
    tolerance: int = 6,
    num_refs: int = 0,
):
    """Map Kerf's deterministic `guide_ids` pass into a spatiotemporal λ(t, h, w) ∈ [0, 1] field.

    Uses `Image.NEAREST` downsampling (zero silhouette edge color bleed) and Chebyshev `L_inf <= tolerance`
    matching (matching Kerf's `ids.rs` palette margin `APART=10, NEAR=6`) aligned to Wan2.1's causal-VAE
    temporal slices. Prefix reference slices `0..num_refs` are strictly locked (`1.0`).
    """
    import numpy as np
    from PIL import Image

    lam_default = float(np.clip(default_lambda, 0.0, 1.0))
    t_out = max(1, int(t_lat))
    h_out = max(1, int(h_lat))
    w_out = max(1, int(w_lat))
    n_refs = max(0, min(int(num_refs), t_out))
    field = np.full((t_out, h_out, w_out), lam_default, dtype=np.float32)
    if n_refs > 0:
        field[:n_refs] = 1.0

    parsed = parse_region_lambdas(region_lambdas)
    if not ids_frames or not parsed:
        return field[None, None, ...]

    n_vid = len(ids_frames)
    tol = max(0, int(tolerance))
    for ti in range(n_refs, t_out):
        fi = _causal_vae_frame_index(ti - n_refs, n_vid)
        im = ids_frames[fi].convert("RGB").resize((w_out, h_out), Image.NEAREST)
        arr = np.asarray(im, dtype=np.int16)
        grid = np.full((h_out, w_out), lam_default, dtype=np.float32)
        for (r, g, b), lam in parsed.items():
            linf = np.maximum(
                np.maximum(np.abs(arr[..., 0] - r), np.abs(arr[..., 1] - g)),
                np.abs(arr[..., 2] - b),
            )
            grid[linf <= tol] = lam
        field[ti] = grid
    return field[None, None, ...]


def compute_unified_lambda_velocity(v_tar, v_src, z_src, eps, lam):
    """Unified Flow Matching velocity interpolating SDEdit (λ=0) and FlowEdit (λ=1):

        v = (1 - λ) * v_tar + λ * (v_tar - v_src + (eps - z_src))

    Accepts either scalar `lam` ∈ [0, 1] or a broadcastable spatiotemporal field `lam(B,1,T,H,W)`,
    operating identically on numpy arrays and PyTorch tensors.
    """
    v_lin = eps - z_src
    v_flowedit = v_tar - v_src + v_lin
    return (1.0 - lam) * v_tar + lam * v_flowedit


def apply_code_only_bypass(neural_frames, draft_frames, bypass_mask=None):
    """Lossless 0-NFE exact pixel bypass for crisp typography, vector graphics, and UI overlays.

    When `bypass_mask` is `None`, returns `draft_frames` directly (pure `code_only` mode, 0 VAE blur).
    Otherwise composites exact `draft_frames` pixels where `bypass_mask > 0` onto `neural_frames`.
    """
    import numpy as np

    draft = np.asarray(draft_frames, dtype=np.float32)
    if draft.max() > 1.5:
        draft = draft / 255.0
    if bypass_mask is None:
        return np.clip(draft, 0.0, 1.0)
    neural = np.asarray(neural_frames, dtype=np.float32)
    if neural.max() > 1.5:
        neural = neural / 255.0
    m = np.asarray(bypass_mask, dtype=np.float32)
    if m.ndim == 3:
        m = m[..., None]
    m = np.clip(m, 0.0, 1.0)
    return np.clip(m * draft + (1.0 - m) * neural, 0.0, 1.0)


class TrajectoryCheckpointTree:
    """In-memory bounded cache of mid-trajectory flow checkpoints for closed-loop branching.

    Records `(step_idx, sigma, x_t, x0_hat)` snapshots along a denoising pass so a subsequent
    `.kerf` scene-graph edit can fork from `reentry_step` via masked advection + λ-field
    interpolation instead of re-denoising from pure noise (t=1).
    """

    def __init__(self, max_branches: int = 16, max_steps_per_branch: int = 8):
        self._max_branches = max(1, int(max_branches))
        self._max_steps = max(1, int(max_steps_per_branch))
        self._branches: dict = {}
        self._order: list = []

    def record(self, branch_id: str, step_idx: int, sigma: float, x_t, v_t=None, cond_digest: str = ""):
        x0_hat = (x_t - sigma * v_t) if v_t is not None else x_t
        if branch_id not in self._branches:
            self._branches[branch_id] = {}
            self._order.append(branch_id)
            while len(self._order) > self._max_branches:
                evict = self._order.pop(0)
                self._branches.pop(evict, None)
        slot = self._branches[branch_id]
        # Offload stored checkpoint latents to CPU host RAM so 16x8 branches never bloat GPU VRAM.
        def _clone_cpu(t):
            if hasattr(t, "detach"):
                return t.detach().to("cpu").clone()
            return t.copy()
        slot[int(step_idx)] = {
            "step": int(step_idx),
            "sigma": float(sigma),
            "x_t": _clone_cpu(x_t),
            "x0_hat": _clone_cpu(x0_hat),
            "cond_digest": str(cond_digest),
        }
        while len(slot) > self._max_steps:
            oldest_step = min(slot.keys())
            slot.pop(oldest_step, None)

    def get(self, branch_id: str, step_idx: int):
        slot = self._branches.get(branch_id)
        if not slot:
            return None
        if int(step_idx) in slot:
            return slot[int(step_idx)]
        # Nearest recorded step at or before requested `step_idx`.
        candidates = [s for s in slot.keys() if s <= int(step_idx)]
        if not candidates:
            return None
        return slot[max(candidates)]

    def fork_latent(self, branch_id: str, reentry_step: int, edited_x0, eps, mask_lat=None):
        """Fork from `branch_id` at `reentry_step`, re-noising only the edited masked region.

        Returns `(latents, sigma_reentry, steps_saved)` or `None` if no checkpoint exists.
        """
        ckpt = self.get(branch_id, reentry_step)
        if ckpt is None:
            return None
        sigma = ckpt["sigma"]
        base_x0 = ckpt["x0_hat"]
        ref_t = edited_x0 if edited_x0 is not None else eps
        if hasattr(base_x0, "to") and hasattr(ref_t, "device"):
            base_x0 = base_x0.to(device=ref_t.device, dtype=ref_t.dtype)
        if base_x0.shape != eps.shape:
            return None
        if edited_x0 is None:
            blended_x0 = base_x0
        else:
            if base_x0.shape != edited_x0.shape:
                return None
            if mask_lat is not None:
                blended_x0 = mask_lat * edited_x0 + (1.0 - mask_lat) * base_x0
            else:
                blended_x0 = edited_x0
        x_reentry = (1.0 - sigma) * blended_x0 + sigma * eps
        return x_reentry, sigma, ckpt["step"]

    def list_steps(self, branch_id: str) -> list:
        slot = self._branches.get(branch_id)
        return sorted(slot.keys()) if slot else []

    def list_all(self) -> dict:
        return {bid: sorted(slot.keys()) for bid, slot in self._branches.items()}


_trajectory_tree = TrajectoryCheckpointTree()


def list_checkpoints(branch_id=None):
    """Return recorded mid-trajectory checkpoint steps for `branch_id` or all active branches."""
    if branch_id:
        return {"branch": str(branch_id), "steps": _trajectory_tree.list_steps(str(branch_id))}
    return {"branches": _trajectory_tree.list_all()}


_SAFE_BANK_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
_MAX_MEMORY_IMAGE_BYTES = 8 * 1024 * 1024
_MAX_MEMORY_IMAGE_DIM = 2048
_STORED_CROP_MAX_DIM = 512


def _validate_bank_name(bank: str) -> str:
    key = str(bank or "").strip()
    if not _SAFE_BANK_RE.match(key) or key in (".", ".."):
        raise ValueError(
            f"invalid memory bank `{bank}` (expected [A-Za-z0-9][A-Za-z0-9._-]{{0,63}})"
        )
    return key


def _coerce_id_rgb(raw, clip_id: str = "") -> tuple[int, int, int]:
    """Parse an RGB triple from `[r,g,b]`, `#rrggbb`, or hash `clip_id` deterministically."""
    if isinstance(raw, (list, tuple)) and len(raw) >= 3:
        return (
            max(0, min(255, int(raw[0]))),
            max(0, min(255, int(raw[1]))),
            max(0, min(255, int(raw[2]))),
        )
    if isinstance(raw, str) and raw.strip():
        s = raw.strip().lstrip("#")
        if len(s) >= 6:
            try:
                return (int(s[0:2], 16), int(s[2:4], 16), int(s[4:6], 16))
            except ValueError:
                pass
    h = hashlib.sha256(clip_id.encode("utf-8")).digest()
    # Stay clear of pure black (background) & pure white (flash).
    return (40 + (h[0] % 180), 40 + (h[1] % 180), 40 + (h[2] % 180))


class InstanceMemoryBank:
    """DriveBlox-inspired thread-safe Instance-Level Memory routed by Kerf's `Pass::Ids`.

    Instead of retaining $O(T H W)$ frame-level KV caches that bloat memory and break across
    hard cuts or white flashes, each 3D instance `(bank, id_rgb)` keeps:
    - Its best-view RGB reference crop (updated only when visibility `area_px` improves and the
      frame is not a near-white flash).
    - A compact `(C, K_h, K_w)` spatial-pooled latent appearance descriptor (`4x4 = 16` tokens per
      instance) plus chromatic mean/std, routed directly onto every matching `(t, h, w)` cell in
      subsequent windows/shots via exact `Image.NEAREST` ID masks and Chebyshev `L_inf <= 6`.
    """

    def __init__(self, max_banks: int = 16, max_instances_per_bank: int = 32, grid_k: int = 4):
        self._lock = threading.RLock()
        self._max_banks = max(1, int(max_banks))
        self._max_instances = max(1, int(max_instances_per_bank))
        self._grid_k = max(2, int(grid_k))
        self._banks: dict[str, dict[tuple[int, int, int], dict]] = {}
        self._bank_order: list[str] = []

    def clear(self) -> None:
        with self._lock:
            self._banks.clear()
            self._bank_order.clear()

    def delete_bank(self, bank: str) -> bool:
        with self._lock:
            key = str(bank).strip()
            if key not in self._banks:
                return False
            del self._banks[key]
            if key in self._bank_order:
                self._bank_order.remove(key)
            return True

    def _touch_bank_locked(self, bank: str) -> dict[tuple[int, int, int], dict]:
        key = str(bank).strip()
        if key not in self._banks:
            while len(self._bank_order) >= self._max_banks:
                old = self._bank_order.pop(0)
                self._banks.pop(old, None)
            self._banks[key] = {}
            self._bank_order.append(key)
        else:
            if key in self._bank_order:
                self._bank_order.remove(key)
            self._bank_order.append(key)
        return self._banks[key]

    def _entry_summary(self, rgb: tuple[int, int, int], e: dict) -> dict:
        proto = e.get("latent_proto")
        tokens = int(self._grid_k * self._grid_k) if proto is not None else 0
        return {
            "clip_id": e["clip_id"],
            "id_rgb": [int(rgb[0]), int(rgb[1]), int(rgb[2])],
            "id_hex": f"#{rgb[0]:02x}{rgb[1]:02x}{rgb[2]:02x}",
            "area_px": int(e["area_px"]),
            "has_crop": e.get("crop_png") is not None,
            "has_latent": proto is not None,
            "tokens": tokens,
            "updates": int(e["updates"]),
            "rgb_mean": [round(float(v), 4) for v in e.get("rgb_mean", (0.5, 0.5, 0.5))],
        }

    def list_banks(self) -> dict:
        with self._lock:
            return {
                "banks": {
                    b: {
                        "count": len(entries),
                        "tokens": sum(
                            self._grid_k * self._grid_k
                            for e in entries.values()
                            if e.get("latent_proto") is not None
                        ),
                        "instances": [self._entry_summary(rgb, e) for rgb, e in entries.items()],
                    }
                    for b, entries in self._banks.items()
                }
            }

    def get_bank(self, bank: str):
        with self._lock:
            key = str(bank).strip()
            entries = self._banks.get(key)
            if entries is None:
                return None
            return {
                "bank": key,
                "count": len(entries),
                "tokens": sum(
                    self._grid_k * self._grid_k
                    for e in entries.values()
                    if e.get("latent_proto") is not None
                ),
                "instances": [self._entry_summary(rgb, e) for rgb, e in entries.items()],
            }

    def register(
        self,
        bank: str,
        clip_id: str,
        *,
        id_rgb=None,
        image=None,
        crop_png: bytes | None = None,
        latent_proto=None,
        area_px: int = 0,
        force: bool = False,
        flash_luma: float = 0.94,
    ) -> dict:
        """Register or best-view-update an instance inside `bank`."""
        import io
        import numpy as np
        from PIL import Image

        bank_key = _validate_bank_name(bank)
        rgb_key = _coerce_id_rgb(id_rgb, clip_id=str(clip_id))
        png_bytes = crop_png
        has_image_stats = False
        rgb_mean = (0.5, 0.5, 0.5)
        rgb_std = (0.2, 0.2, 0.2)
        inferred_area = max(0, int(area_px))

        if png_bytes is not None and len(png_bytes) > _MAX_MEMORY_IMAGE_BYTES:
            raise ValueError(f"image payload exceeds {_MAX_MEMORY_IMAGE_BYTES} bytes")

        def _reject_flash_result() -> dict:
            with self._lock:
                existing = self._banks.get(bank_key, {}).get(rgb_key)
                if existing is not None:
                    return {**self._entry_summary(rgb_key, existing), "updated": False, "rejected": "flash"}
            return {
                "clip_id": str(clip_id),
                "id_rgb": [int(rgb_key[0]), int(rgb_key[1]), int(rgb_key[2])],
                "updated": False,
                "rejected": "flash",
            }

        if image is not None:
            if isinstance(image, Image.Image):
                if image.width > _MAX_MEMORY_IMAGE_DIM or image.height > _MAX_MEMORY_IMAGE_DIM:
                    raise ValueError(
                        f"image dimensions {image.size} exceed {_MAX_MEMORY_IMAGE_DIM}x{_MAX_MEMORY_IMAGE_DIM}"
                    )
                im = image.convert("RGB")
            else:
                raw_arr = np.asarray(image)
                if raw_arr.ndim < 2 or raw_arr.shape[0] > _MAX_MEMORY_IMAGE_DIM or raw_arr.shape[1] > _MAX_MEMORY_IMAGE_DIM:
                    raise ValueError("image dimensions invalid or exceed limit")
                im = Image.fromarray(raw_arr.astype(np.uint8), mode="RGB")
            if inferred_area <= 0:
                inferred_area = int(im.width * im.height)
            if max(im.width, im.height) > _STORED_CROP_MAX_DIM:
                im = im.copy()
                im.thumbnail((_STORED_CROP_MAX_DIM, _STORED_CROP_MAX_DIM), Image.LANCZOS)
            arr = np.asarray(im, dtype=np.float32) / 255.0
            if (not force) and float(arr.mean()) >= float(flash_luma):
                return _reject_flash_result()
            rgb_mean = tuple(float(v) for v in arr.mean(axis=(0, 1)))
            rgb_std = tuple(float(v) for v in arr.std(axis=(0, 1)))
            has_image_stats = True
            if png_bytes is None:
                buf = io.BytesIO()
                im.save(buf, format="PNG")
                png_bytes = buf.getvalue()
        elif png_bytes is not None:
            with Image.open(io.BytesIO(png_bytes)) as im_opened:
                if im_opened.width > _MAX_MEMORY_IMAGE_DIM or im_opened.height > _MAX_MEMORY_IMAGE_DIM:
                    raise ValueError(
                        f"image dimensions {im_opened.size} exceed {_MAX_MEMORY_IMAGE_DIM}x{_MAX_MEMORY_IMAGE_DIM}"
                    )
                im = im_opened.convert("RGB")
                if inferred_area <= 0:
                    inferred_area = int(im.width * im.height)
                if max(im.width, im.height) > _STORED_CROP_MAX_DIM:
                    im.thumbnail((_STORED_CROP_MAX_DIM, _STORED_CROP_MAX_DIM), Image.LANCZOS)
                    buf = io.BytesIO()
                    im.save(buf, format="PNG")
                    png_bytes = buf.getvalue()
                arr = np.asarray(im, dtype=np.float32) / 255.0
                if (not force) and float(arr.mean()) >= float(flash_luma):
                    return _reject_flash_result()
                rgb_mean = tuple(float(v) for v in arr.mean(axis=(0, 1)))
                rgb_std = tuple(float(v) for v in arr.std(axis=(0, 1)))
                has_image_stats = True

        proto_np = None
        if latent_proto is not None:
            arr_p = latent_proto.detach().cpu().float().numpy() if hasattr(latent_proto, "detach") else np.asarray(
                latent_proto, dtype=np.float32
            )
            if arr_p.ndim != 3:
                raise ValueError(f"`latent_proto` must be a 3D (C, K_h, K_w) tensor, got shape {arr_p.shape}")
            c_p, kh_p, kw_p = arr_p.shape
            if not (1 <= c_p <= 64 and 1 <= kh_p <= 16 and 1 <= kw_p <= 16):
                raise ValueError(
                    f"`latent_proto` shape {arr_p.shape} out of allowed bounds (C<=64, K<=16)"
                )
            if not np.all(np.isfinite(arr_p)):
                raise ValueError("`latent_proto` must contain only finite values")
            proto_np = np.array(arr_p, dtype=np.float32, copy=True)

        with self._lock:
            entries = self._touch_bank_locked(bank_key)
            existing = entries.get(rgb_key)
            if existing is not None and not force and inferred_area < int(existing["area_px"]):
                # Best-view retention: keep higher-area crop, optionally fill missing latent.
                if existing.get("latent_proto") is None and proto_np is not None:
                    existing["latent_proto"] = proto_np
                    existing["updates"] += 1
                    return {**self._entry_summary(rgb_key, existing), "updated": True}
                return {**self._entry_summary(rgb_key, existing), "updated": False}

            if existing is None and len(entries) >= self._max_instances:
                # Evict lowest-area entry when at capacity.
                evict_key = min(entries.items(), key=lambda kv: kv[1]["area_px"])[0]
                del entries[evict_key]

            prev_updates = existing["updates"] if existing is not None else 0
            # Preserve an explicit user-registered clip_id when an auto-harvested `inst_*` updates it.
            cid_req = str(clip_id).strip()
            if existing is not None and (not cid_req or cid_req.startswith("inst_")) and existing.get("clip_id"):
                final_cid = existing["clip_id"]
            else:
                final_cid = cid_req or f"id_{rgb_key[0]:02x}{rgb_key[1]:02x}{rgb_key[2]:02x}"
            entries[rgb_key] = {
                "clip_id": final_cid,
                "area_px": max(1, inferred_area),
                "crop_png": png_bytes if png_bytes is not None else (existing.get("crop_png") if existing else None),
                "latent_proto": proto_np if proto_np is not None else (existing.get("latent_proto") if existing else None),
                "rgb_mean": rgb_mean if has_image_stats else (existing.get("rgb_mean", rgb_mean) if existing else rgb_mean),
                "rgb_std": rgb_std if has_image_stats else (existing.get("rgb_std", rgb_std) if existing else rgb_std),
                "updates": prev_updates + 1,
            }
            return {**self._entry_summary(rgb_key, entries[rgb_key]), "updated": True}

    def harvest_from_frames(
        self,
        bank: str,
        ids_frames,
        rgb_frames,
        *,
        latents=None,
        num_refs: int = 0,
        min_area_px: int = 48,
        flash_luma: float = 0.94,
        tolerance: int = 6,
    ) -> dict:
        """Scan rendered frames + `ids_frames` and harvest best-view crops & `(C, K, K)` latent prototypes."""
        import numpy as np
        from PIL import Image

        bank_key = _validate_bank_name(bank)
        if not ids_frames or rgb_frames is None or len(rgb_frames) == 0:
            return {"harvested": 0, "skipped_flashes": 0}

        lat_np = None
        if latents is not None:
            raw_l = latents.detach().cpu().float().numpy() if hasattr(latents, "detach") else np.asarray(
                latents, dtype=np.float32
            )
            if raw_l.ndim == 5:
                lat_np = raw_l[0, :, num_refs:]  # (C, T_vid, H_lat, W_lat)

        with self._lock:
            known_rgbs = list(self._banks.get(bank_key, {}).keys())

        tol = max(0, int(tolerance))

        def _snap_id_rgb(rgb: tuple[int, int, int], anchors: list[tuple[int, int, int]]) -> tuple[int, int, int]:
            for cand in anchors:
                if (
                    abs(rgb[0] - cand[0]) <= tol
                    and abs(rgb[1] - cand[1]) <= tol
                    and abs(rgb[2] - cand[2]) <= tol
                ):
                    return cand
            return rgb

        n_frames = min(len(ids_frames), len(rgb_frames))
        best_per_id: dict[tuple[int, int, int], tuple[int, int, tuple[int, int, int, int]]] = {}
        skipped_flashes = 0

        for fi in range(n_frames):
            rf = rgb_frames[fi]
            if isinstance(rf, Image.Image):
                rgb_arr = np.asarray(rf.convert("RGB"), dtype=np.float32) / 255.0
            else:
                raw_rf = np.asarray(rf)
                if np.issubdtype(raw_rf.dtype, np.floating):
                    rgb_arr = raw_rf.astype(np.float32)
                    if float(rgb_arr.max()) > 1.5:
                        rgb_arr = rgb_arr / 255.0
                else:
                    rgb_arr = raw_rf.astype(np.float32) / 255.0
            if float(rgb_arr.mean()) >= float(flash_luma):
                skipped_flashes += 1
                continue

            h_f, w_f = rgb_arr.shape[:2]
            id_im = ids_frames[fi].convert("RGB").resize((w_f, h_f), Image.NEAREST)
            id_arr = np.asarray(id_im, dtype=np.uint8)
            flat = id_arr.reshape(-1, 3)
            # Quantize background [0,0,0] out and cluster H.264/YUV420p RGB jitter within Chebyshev L_inf <= tol.
            non_bg = (flat[:, 0] > 4) | (flat[:, 1] > 4) | (flat[:, 2] > 4)
            if not np.any(non_bg):
                continue
            fg = flat[non_bg]
            packed = (
                (fg[:, 0].astype(np.int32) << 16)
                | (fg[:, 1].astype(np.int32) << 8)
                | fg[:, 2].astype(np.int32)
            )
            uniq, counts = np.unique(packed, return_counts=True)
            order = np.argsort(-counts)
            frame_anchors = list(known_rgbs)
            merged_counts: dict[tuple[int, int, int], int] = {}
            for idx_o in order:
                cnt_i = int(counts[idx_o])
                code = int(uniq[idx_o])
                rgb = ((code >> 16) & 255, (code >> 8) & 255, code & 255)
                canon = _snap_id_rgb(rgb, frame_anchors)
                if canon == rgb and canon not in frame_anchors:
                    frame_anchors.append(canon)
                merged_counts[canon] = merged_counts.get(canon, 0) + cnt_i

            id_i16 = id_arr.astype(np.int16)
            for canon, cnt_i in merged_counts.items():
                if cnt_i < min_area_px:
                    continue
                prev = best_per_id.get(canon)
                if prev is None or cnt_i > prev[0]:
                    linf = np.maximum(
                        np.maximum(np.abs(id_i16[..., 0] - canon[0]), np.abs(id_i16[..., 1] - canon[1])),
                        np.abs(id_i16[..., 2] - canon[2]),
                    )
                    m = linf <= tol
                    if not np.any(m):
                        continue
                    ys, xs = np.nonzero(m)
                    bbox = (int(xs.min()), int(ys.min()), int(xs.max()) + 1, int(ys.max()) + 1)
                    best_per_id[canon] = (cnt_i, fi, bbox)
                    if canon not in known_rgbs:
                        known_rgbs.append(canon)

        harvested = 0
        for rgb, (area_px, fi, (x0, y0, x1, y1)) in best_per_id.items():
            rf = rgb_frames[fi]
            if isinstance(rf, Image.Image):
                rgb_u8 = np.asarray(rf.convert("RGB"), dtype=np.uint8)
            else:
                raw_rf = np.asarray(rf)
                if np.issubdtype(raw_rf.dtype, np.floating):
                    arr = raw_rf.astype(np.float32)
                    if float(arr.max()) <= 1.5:
                        arr = np.clip(arr * 255.0 + 0.5, 0, 255)
                    rgb_u8 = np.clip(arr, 0, 255).astype(np.uint8)
                else:
                    rgb_u8 = np.clip(raw_rf, 0, 255).astype(np.uint8)
            h_f, w_f = rgb_u8.shape[:2]
            crop = Image.fromarray(rgb_u8[y0:y1, x0:x1], mode="RGB")
            crop.thumbnail((256, 256), Image.LANCZOS)

            proto = None
            if lat_np is not None and lat_np.shape[1] > 0:
                c_dim, t_vid, h_lat, w_lat = lat_np.shape
                ti = 0 if fi == 0 else min(t_vid - 1, 1 + (fi - 1) // 4)
                lx0 = max(0, int(math.floor(x0 * w_lat / max(1, w_f))))
                lx1 = min(w_lat, max(lx0 + 1, int(math.ceil(x1 * w_lat / max(1, w_f)))))
                ly0 = max(0, int(math.floor(y0 * h_lat / max(1, h_f))))
                ly1 = min(h_lat, max(ly0 + 1, int(math.ceil(y1 * h_lat / max(1, h_f)))))
                patch = lat_np[:, ti, ly0:ly1, lx0:lx1]  # (C, ph, pw)
                # Spatial adaptive pool onto compact (C, grid_k, grid_k) descriptor.
                k = self._grid_k
                proto = np.empty((c_dim, k, k), dtype=np.float32)
                ph, pw = patch.shape[1], patch.shape[2]
                for gy in range(k):
                    py0 = (gy * ph) // k
                    py1 = max(py0 + 1, ((gy + 1) * ph) // k)
                    for gx in range(k):
                        px0 = (gx * pw) // k
                        px1 = max(px0 + 1, ((gx + 1) * pw) // k)
                        proto[:, gy, gx] = patch[:, py0:py1, px0:px1].mean(axis=(1, 2))

            res = self.register(
                bank,
                clip_id=f"inst_{rgb[0]:02x}{rgb[1]:02x}{rgb[2]:02x}",
                id_rgb=rgb,
                image=crop,
                latent_proto=proto,
                area_px=area_px,
            )
            if res.get("updated"):
                harvested += 1
        return {"harvested": harvested, "skipped_flashes": skipped_flashes}

    def get_reference_images(self, bank: str, ids_frames, max_refs: int = 2, tolerance: int = 6):
        """Return best-view PIL crops for banked instances visible in `ids_frames`."""
        import io
        import numpy as np
        from PIL import Image

        with self._lock:
            entries = self._banks.get(str(bank).strip())
            if not entries or not ids_frames:
                return []
            snapshot = [(rgb, e.get("crop_png")) for rgb, e in entries.items() if e.get("crop_png")]
        if not snapshot:
            return []

        sample_idx = sorted({0, len(ids_frames) // 2, len(ids_frames) - 1})
        tol = max(0, int(tolerance))
        scores: dict[tuple[int, int, int], int] = {}
        for fi in sample_idx:
            im = ids_frames[fi].convert("RGB").resize((64, 36), Image.NEAREST)
            arr = np.asarray(im, dtype=np.int16)
            for rgb, _ in snapshot:
                linf = np.maximum(
                    np.maximum(np.abs(arr[..., 0] - rgb[0]), np.abs(arr[..., 1] - rgb[1])),
                    np.abs(arr[..., 2] - rgb[2]),
                )
                cnt = int((linf <= tol).sum())
                if cnt > 0:
                    scores[rgb] = scores.get(rgb, 0) + cnt
        ranked = sorted(scores.items(), key=lambda kv: kv[1], reverse=True)[: max(0, int(max_refs))]
        png_map = dict(snapshot)
        out = []
        for rgb, _ in ranked:
            raw = png_map.get(rgb)
            if raw:
                with Image.open(io.BytesIO(raw)) as im_opened:
                    out.append(im_opened.convert("RGB"))
        return out

    def route_memory_field(
        self,
        bank: str,
        ids_frames,
        target_shape: tuple[int, int, int, int, int],
        *,
        num_refs: int = 0,
        tolerance: int = 6,
    ):
        """Spatially route stored `(C, K, K)` instance prototypes onto latent grid `target_shape`.

        Returns `(mem_latent, mem_mask, stats)`:
        - `mem_latent`: `(1, C, T_lat, H_lat, W_lat)` float32 routed appearance prior.
        - `mem_mask`: `(1, 1, T_lat, H_lat, W_lat)` float32 binary routing mask (`0` on `0..num_refs`).
        - `stats`: matched instance IDs, coverage, compact token count vs equivalent frame KV tokens.
        """
        import numpy as np
        from PIL import Image

        _, c_dim, t_lat, h_lat, w_lat = [int(x) for x in target_shape]
        n_refs = max(0, min(int(num_refs), t_lat))
        mem_lat = np.zeros((1, c_dim, t_lat, h_lat, w_lat), dtype=np.float32)
        mem_mask = np.zeros((1, 1, t_lat, h_lat, w_lat), dtype=np.float32)

        with self._lock:
            entries = self._banks.get(str(bank).strip())
            if not entries or not ids_frames:
                return mem_lat, mem_mask, {
                    "bank": str(bank),
                    "matched_instances": [],
                    "coverage_frac": 0.0,
                    "memory_tokens": 0,
                    "frame_kv_tokens_equivalent": int(max(1, t_lat - n_refs) * h_lat * w_lat),
                    "compression_ratio": 0.0,
                }
            snapshot = [
                (rgb, e["clip_id"], e["latent_proto"])
                for rgb, e in entries.items()
                if e.get("latent_proto") is not None and e["latent_proto"].shape[0] == c_dim
            ]

        n_vid = len(ids_frames)
        tol = max(0, int(tolerance))
        matched_ids: set[str] = set()
        for ti in range(n_refs, t_lat):
            fi = _causal_vae_frame_index(ti - n_refs, n_vid)
            im = ids_frames[fi].convert("RGB").resize((w_lat, h_lat), Image.NEAREST)
            arr = np.asarray(im, dtype=np.int16)
            for rgb, clip_id, proto in snapshot:
                linf = np.maximum(
                    np.maximum(np.abs(arr[..., 0] - rgb[0]), np.abs(arr[..., 1] - rgb[1])),
                    np.abs(arr[..., 2] - rgb[2]),
                )
                m = linf <= tol
                if not np.any(m):
                    continue
                matched_ids.add(clip_id)
                ys, xs = np.nonzero(m)
                y0, y1 = int(ys.min()), int(ys.max())
                x0, x1 = int(xs.min()), int(xs.max())
                k_h, k_w = proto.shape[1], proto.shape[2]
                # Map each active pixel inside the instance's bbox to its normalized (gy, gx) token.
                gy = np.clip(
                    np.round((ys - y0) * (k_h - 1) / max(1, y1 - y0)).astype(np.int32), 0, k_h - 1
                )
                gx = np.clip(
                    np.round((xs - x0) * (k_w - 1) / max(1, x1 - x0)).astype(np.int32), 0, k_w - 1
                )
                mem_lat[0, :, ti, ys, xs] = proto[:, gy, gx].T
                mem_mask[0, 0, ti, ys, xs] = 1.0

        vid_cells = max(1, (t_lat - n_refs) * h_lat * w_lat)
        mem_tokens = sum(int(p.shape[1] * p.shape[2]) for _, _, p in snapshot)
        return mem_lat, mem_mask, {
            "bank": str(bank),
            "matched_instances": sorted(matched_ids),
            "coverage_frac": round(float(mem_mask[:, :, n_refs:].sum()) / vid_cells, 4),
            "memory_tokens": mem_tokens,
            "frame_kv_tokens_equivalent": vid_cells,
            "compression_ratio": round(vid_cells / max(1, mem_tokens), 2) if mem_tokens > 0 else 0.0,
        }


_instance_memory = InstanceMemoryBank()


def list_memory_banks():
    return _instance_memory.list_banks()


def get_memory_bank(bank: str):
    return _instance_memory.get_bank(bank)


def register_memory_instance(bank: str, payload: dict):
    import base64

    bank_key = _validate_bank_name(bank)
    clip_id = str(payload.get("clip_id") or "").strip()
    if not clip_id:
        raise ValueError("`clip_id` is required")
    crop_png = None
    if payload.get("image_b64"):
        b64_str = str(payload["image_b64"])
        if len(b64_str) > (_MAX_MEMORY_IMAGE_BYTES * 4) // 3 + 16:
            raise ValueError(f"`image_b64` exceeds {_MAX_MEMORY_IMAGE_BYTES} byte limit")
        crop_png = base64.b64decode(b64_str, validate=True)
        if len(crop_png) > _MAX_MEMORY_IMAGE_BYTES:
            raise ValueError(f"decoded image exceeds {_MAX_MEMORY_IMAGE_BYTES} byte limit")
    latent_proto = payload.get("latent_proto")
    return _instance_memory.register(
        bank_key,
        clip_id=clip_id,
        id_rgb=payload.get("id_rgb"),
        crop_png=crop_png,
        latent_proto=latent_proto,
        area_px=int(payload.get("area_px") or 0),
        force=bool(payload.get("force", False)),
    )


def _augment_refs_with_memory(memory_bank, ids_frames, references, ref_fps, max_total: int = 3):
    """Append visible DriveBlox best-view instance crops BEFORE installing VACE controllers,
    tagging each crop with its SHA-256 content fingerprint so `_ref_cache` reuses VAE latents."""
    eff_refs = list(references) if references else []
    eff_fps = list(ref_fps) if ref_fps else []
    if memory_bank and ids_frames and len(eff_refs) < max_total:
        bank_refs = _instance_memory.get_reference_images(
            str(memory_bank), ids_frames, max_refs=max_total - len(eff_refs)
        )
        for im_ref in bank_refs:
            digest = hashlib.sha256(im_ref.tobytes()).hexdigest()[:24]
            eff_refs.append(im_ref)
            eff_fps.append(("mem_ref", digest, im_ref.size))
    return eff_refs, eff_fps


def delete_memory_bank(bank: str) -> bool:
    return _instance_memory.delete_bank(bank)


def _run_vace_cached(
    pipe,
    *,
    video,
    mask,
    references,
    first_fp,
    ref_fps,
    prompt_embeds,
    negative_prompt_embeds,
    height,
    width,
    count,
    steps,
    guidance,
    strength,
    seed,
    preview,
    warm_start,
    warm_steps,
    warm_sigma_override,
    decode_mode,
    session_key,
    motion_frames,
    depth_frames,
    normal_frames,
    cfg_min_sigma=0.0,
    bg_frames=None,
    soft_masks=None,
    rg_handoff=True,
    bg_fp=None,
    eps_head_override=None,
    capture_eps=None,
    prefix_lock_frames=0,
    edit_lambda=0.0,
    region_lambdas=None,
    ids_frames=None,
    checkpoint_steps=None,
    checkpoint_branch="",
    fork_branch="",
    reentry_step=0,
    memory_bank="",
    memory_write=True,
    memory_strength=0.35,
    keep_homotopy=False,
    report,
    stopped,
):
    """Cached-boundary + Continuation-Homotopy Wan VACE execution path.

    Caches unchanged `inactive` (Frame 0) and `reference_images` 3D VAE latents across edits,
    and in interactive `preview=True` mode warm-starts incremental proxy edits from the cached
    previous clean latent via 2D FFT phase-correlation transport + truncated rectified-flow ODE.
    """
    import time
    import numpy as np
    import torch

    device = pipe._execution_device
    tr_dtype = pipe.transformer.dtype
    vae_dtype = pipe.vae.dtype
    use_cfg = guidance > 1.0
    latents_mean = torch.tensor(pipe.vae.config.latents_mean, device=device, dtype=torch.float32).view(
        1, pipe.vae.config.z_dim, 1, 1, 1
    )
    latents_std = 1.0 / torch.tensor(pipe.vae.config.latents_std, device=device, dtype=torch.float32).view(
        1, pipe.vae.config.z_dim, 1, 1, 1
    )

    stats = {
        "inact_cached": False,
        "refs_cached": 0,
        "warm_started": False,
        "delta_c": None,
        "sigma_start": 1.0,
        "steps_run": steps,
        "decode_mode": "vae",
    }

    def _sync():
        if preview and device.type == "cuda":
            torch.cuda.synchronize()

    _sync()
    t_enc = time.perf_counter()
    # Callers already augment `references` with DriveBlox memory crops before installing VACE
    # controllers so `controller.num_refs == len(refs_t[0])` stays 100% in sync.
    v_t, m_t, refs_t = pipe.preprocess_conditions(
        video, mask, references or None, 1, height, width, count, torch.float32, device
    )
    num_refs = len(refs_t[0])
    m_bin = torch.where(m_t > 0.5, 1.0, 0.0).to(dtype=vae_dtype)
    v_vae = v_t.to(dtype=vae_dtype)
    dual_bg = bg_frames is not None

    # 1. Inactive VAE latent cache: either clean real-footage background `v_bg*(1-M)` in 3D-masked
    #    editing mode, or Frame-0 / all-zero boundary in full-frame mode. Always fingerprint actual
    #    tensor bytes when no file fingerprint is given (prevents multi-window `"__zero__"` collisions
    #    and CPython `id(...)` address reuse aliasing).
    def _tensor_digest(t_cpu) -> str:
        arr_bytes = np.ascontiguousarray(t_cpu.detach().float().cpu().numpy()).tobytes()
        return hashlib.sha256(arr_bytes).hexdigest()[:24]

    if dual_bg:
        v_bg_t, _, _ = pipe.preprocess_conditions(
            bg_frames, mask, None, 1, height, width, count, torch.float32, device
        )
        v_inact_src = v_bg_t.to(dtype=vae_dtype) * (1.0 - m_bin)
        # Hash exact binary mask tensor bytes (not just scalar mean!) so translated masks of equal
        # area never collide in `_inactive_cache`.
        mask_sig = _tensor_digest(m_bin)
        bg_tag = bg_fp if bg_fp is not None else _tensor_digest(v_inact_src)
        inact_key = ("bg", bg_tag, mask_sig, width, height, count)
        stats["bg_preserve"] = True
        stats["mask_area_pct"] = round(float(m_bin.float().mean().item()) * 100.0, 2)
    else:
        v_inact_src = v_vae * (1.0 - m_bin)
        inact_tag = first_fp if (first_fp is not None and float(m_bin[:, :, 1:].min().item()) > 0.5) else _tensor_digest(v_inact_src)
        inact_key = ("std", inact_tag, width, height, count)

    inact_lat = _inactive_cache.get(inact_key)
    if inact_lat is not None and inact_lat.device == device and inact_lat.dtype == vae_dtype:
        stats["inact_cached"] = True
    else:
        inact_lat = _encode_vae_norm(pipe.vae, v_inact_src, latents_mean, latents_std)
        _lru_put(_inactive_cache, _INACTIVE_CACHE_MAX, inact_key, inact_lat)

    # 2. Reactive (3D guide) VAE encode (+ neutral zero-reactive latent for RG scale handoff).
    react_lat = _encode_vae_norm(pipe.vae, v_vae * m_bin, latents_mean, latents_std)
    react_zero_lat = (
        _encode_vae_norm(pipe.vae, torch.zeros_like(v_vae), latents_mean, latents_std)
        if (dual_bg and rg_handoff)
        else None
    )
    cond_vid = torch.cat([inact_lat, react_lat], dim=1)

    # 3. Reference image VAE latent cache (exact reuse across every camera/proxy tweak!).
    ref_chunks = []
    for ref_tensor, rfp in zip(refs_t[0], ref_fps):
        rkey = (rfp, width, height) if rfp is not None else None
        cached_ref = _ref_cache.get(rkey) if rkey is not None else None
        if cached_ref is not None and cached_ref.device == device and cached_ref.dtype == vae_dtype:
            ref_chunks.append(cached_ref)
            stats["refs_cached"] += 1
        else:
            ref_in = ref_tensor.to(dtype=vae_dtype)[None, :, None, :, :]
            rlat = _encode_vae_norm(pipe.vae, ref_in, latents_mean, latents_std)
            rpair = torch.cat([rlat, torch.zeros_like(rlat)], dim=1)
            if rkey is not None:
                _lru_put(_ref_cache, _REF_CACHE_MAX, rkey, rpair)
            ref_chunks.append(rpair)

    cond_full = torch.cat(ref_chunks + [cond_vid], dim=2) if ref_chunks else cond_vid
    mask_lat = pipe.prepare_masks(m_t, refs_t, None)
    # Exact causal-VAE alignment for locked prefix frames: diffusers' `prepare_masks` uses uniform
    # `nearest-exact` sampling (which samples frame 5 for slice 1 of a 17-frame clip even though
    # Wan2.1's causal 3D VAE maps `[0] -> slice 0` and `[1..4] -> slice 1`). Explicitly zero the
    # exact `1 + (ov - 1) // 4` causal prefix slices so `mask_lat` agrees 1-to-1 with `inact_lat`.
    if prefix_lock_frames > 0:
        t_lock = min(1 + max(0, (int(prefix_lock_frames) - 1) // 4), int(cond_vid.shape[2]))
        mask_lat[:, :, num_refs : num_refs + t_lock] = 0.0
    cond_latents = torch.cat([cond_full, mask_lat], dim=1).to(tr_dtype)
    cond_zero_latents = None
    if react_zero_lat is not None:
        cz_vid = torch.cat([inact_lat, react_zero_lat], dim=1)
        cz_full = torch.cat(ref_chunks + [cz_vid], dim=2) if ref_chunks else cz_vid
        cond_zero_latents = torch.cat([cz_full, mask_lat], dim=1).to(tr_dtype)
    _sync()
    stats["encode_ms"] = round((time.perf_counter() - t_enc) * 1000.0, 1)

    # 4. Prepare Common Random Numbers noise `eps` + optional cross-window Lagrangian CRN overlap
    #    transport + optional Continuation Homotopy warm-start.
    gen = torch.Generator("cuda").manual_seed(int(seed) % 2**63)
    eps = pipe.prepare_latents(
        1,
        pipe.transformer.config.in_channels,
        height,
        width,
        count + num_refs * pipe.vae_scale_factor_temporal,
        torch.float32,
        device,
        gen,
        None,
    )
    if eps_head_override is not None:
        if isinstance(eps_head_override, tuple):
            ov_eps, adv_next, adv_valid = eps_head_override
        else:
            ov_eps, adv_next, adv_valid = eps_head_override, None, None
        # Causal-VAE phase exactness: slice 0 is a 1-frame spatial anchor, while slices `1..` are
        # 4-frame spatiotemporal chunks. Copy ONLY the matching 4-frame overlap slices (`1..t_ov`)
        # so 4-frame noise statistics never collide with 1-frame slice 0.
        t_ov = min(int(ov_eps.shape[2]), int(eps.shape[2]) - num_refs)
        if t_ov >= 2 and ov_eps.shape[-2:] == eps.shape[-2:]:
            eps[:, :, num_refs + 1 : num_refs + t_ov] = ov_eps[:, :, 1:t_ov].to(
                device=eps.device, dtype=eps.dtype
            )
            if adv_next is not None and num_refs + t_ov < int(eps.shape[2]):
                # Gentle spherical variance-preserving blend on the first fresh causal slice along
                # 3D motion flow (`sin^2 + cos^2 == 1` preserves exact unit Gaussian prior).
                fresh = eps[:, :, num_refs + t_ov].clone()
                theta = 1.25  # cos(1.25) ~= 0.315 gentle 3D-motion correlation, 0.949 fresh diversity
                slerp = math.cos(theta) * adv_next.to(device=eps.device, dtype=eps.dtype) + math.sin(
                    theta
                ) * fresh
                vm = adv_valid.to(device=eps.device, dtype=eps.dtype)
                eps[:, :, num_refs + t_ov] = vm * slerp + (1.0 - vm) * fresh
    if capture_eps is not None:
        capture_eps["eps_vid"] = eps[:, :, num_refs:].detach().clone()

    use_homotopy_state = bool(
        session_key
        and (
            preview
            or keep_homotopy
            or float(edit_lambda) > 0.0
            or bool(region_lambdas)
            or bool(fork_branch)
            or bool(checkpoint_steps)
        )
    )
    prev = _homotopy_cache.get(session_key) if use_homotopy_state else None
    latents = eps.clone()
    used_warm = False
    _, _, t_vid_cur, h_lat_cur, w_lat_cur = react_lat.shape
    depth_lat_cur = _frames_to_latent_grid(depth_frames, t_vid_cur, h_lat_cur, w_lat_cur, 1, device)
    norm_lat_cur = _frames_to_latent_grid(normal_frames, t_vid_cur, h_lat_cur, w_lat_cur, 3, device)
    if (
        preview
        and warm_start
        and prev is not None
        and prev["x0"].shape == eps.shape
        and prev["react"].shape == react_lat.shape
    ):
        delta_c = float(
            (react_lat.float() - prev["react"].float()).norm()
            / (prev["react"].float().norm() + 1e-6)
        )
        stats["delta_c"] = round(delta_c, 4)
        disocc = compute_disocclusion_field(
            prev["react"],
            react_lat,
            prev_depth_lat=prev.get("depth_lat"),
            new_depth_lat=depth_lat_cur,
            prev_norm_lat=prev.get("norm_lat"),
            new_norm_lat=norm_lat_cur,
        )
        mean_disocc = float(disocc.mean().item())
        stats["mean_disocc"] = round(mean_disocc, 4)
        sigma_target = (
            float(warm_sigma_override)
            if warm_sigma_override is not None
            else adaptive_homotopy_sigma(max(delta_c, mean_disocc * 0.6))
        )
        if sigma_target is not None and 0.1 < sigma_target < 0.99:
            n_warm = max(1, min(steps, int(warm_steps)))
            flow_shift = float(getattr(pipe.scheduler.config, "flow_shift", 3.0))
            raw_start = unshift_sigma(sigma_target, flow_shift)
            raw_sigmas = np.linspace(raw_start, 1.0 / 1000.0, n_warm + 1)[:-1].astype(np.float32)
            pipe.scheduler.set_timesteps(sigmas=raw_sigmas, device=device)
            s0 = float(pipe.scheduler.sigmas[0].item())
            warped_x0, _, adv_mode, _shifts = latent_lagrangian_advect(
                prev["react"],
                react_lat,
                prev["x0"],
                num_refs,
                keep_first=bool(first_fp),
                motion_frames=motion_frames,
                disocc_field=disocc,
            )
            # Spatially inhomogeneous Common Random Numbers bridge: cleanly advected 3D surfaces
            # preserve cached latents while disoccluded/rotated regions receive higher re-noising.
            base_eps = prev["eps"] if prev["eps"].shape == eps.shape else eps
            latents = inhomogeneous_homotopy_bridge(
                warped_x0,
                base_eps,
                s0,
                num_refs,
                disocc_field=disocc,
                keep_first=bool(first_fp),
            )
            stats["warm_started"] = True
            stats["advection_mode"] = adv_mode
            stats["sigma_start"] = round(s0, 4)
            stats["steps_run"] = n_warm
            used_warm = True

    if not used_warm and fork_branch and int(reentry_step) > 0:
        ckpt_peek = _trajectory_tree.get(str(fork_branch), int(reentry_step))
        has_prev_x0 = prev is not None and prev["x0"].shape == latents.shape
        fork_src = (
            prev["x0"]
            if has_prev_x0
            else (
                ckpt_peek["x0_hat"].to(device=latents.device, dtype=latents.dtype)
                if ckpt_peek is not None and hasattr(ckpt_peek["x0_hat"], "to")
                else (ckpt_peek["x0_hat"] if ckpt_peek is not None else latents)
            )
        )
        fork_mask_lat = None
        if has_prev_x0 and (region_lambdas or float(edit_lambda) > 0.0) and ids_frames:
            fm_np = build_id_lambda_field(
                ids_frames,
                region_lambdas,
                default_lambda=float(edit_lambda),
                t_lat=latents.shape[2],
                h_lat=latents.shape[3],
                w_lat=latents.shape[4],
                num_refs=num_refs,
            )
            fork_mask_lat = torch.from_numpy(fm_np).to(device=device, dtype=latents.dtype)
        forked = _trajectory_tree.fork_latent(
            str(fork_branch), int(reentry_step), fork_src, eps, mask_lat=fork_mask_lat
        )
        if forked is not None:
            fork_lat, fork_sigma, saved_step = forked
            pipe.scheduler.set_timesteps(steps, device=device)
            all_ts = pipe.scheduler.timesteps
            if 0 < saved_step < len(all_ts):
                pipe.scheduler.timesteps = all_ts[saved_step:]
                if hasattr(pipe.scheduler, "sigmas") and len(pipe.scheduler.sigmas) > saved_step:
                    pipe.scheduler.sigmas = pipe.scheduler.sigmas[saved_step:]
                latents = fork_lat
                stats["forked_from"] = str(fork_branch)
                stats["sigma_start"] = round(float(fork_sigma), 4)
                stats["steps_saved"] = int(saved_step)
                stats["steps_run"] = int(len(pipe.scheduler.timesteps))
                used_warm = True

    if not used_warm:
        pipe.scheduler.set_timesteps(steps, device=device)

    # Precompute spatiotemporal λ(t, h, w) field from Kerf's deterministic `ids` pass when
    # unified SDEdit ↔ FlowEdit control is active (aligned to Wan2.1 causal-VAE slices).
    lam_tensor = None
    src_anchor_x0 = None
    src_anchor_eps = None
    if (float(edit_lambda) > 0.0 or region_lambdas) and prev is not None and prev["x0"].shape == latents.shape:
        lam_np = build_id_lambda_field(
            ids_frames,
            region_lambdas,
            default_lambda=float(edit_lambda),
            t_lat=latents.shape[2],
            h_lat=latents.shape[3],
            w_lat=latents.shape[4],
            num_refs=num_refs,
        )
        lam_tensor = torch.from_numpy(lam_np).to(device=device, dtype=torch.float32)
        src_anchor_x0 = prev["x0"].float()
        src_anchor_eps = prev["eps"].float() if prev["eps"].shape == eps.shape else eps.float()

    # DriveBlox Instance-Level Memory spatial latent routing across cuts, speed-ramps & flashes.
    mem_lat_t = None
    mem_mask_t = None
    mem_strength = float(np.clip(memory_strength, 0.0, 1.0))
    if memory_bank and ids_frames and mem_strength > 0.0:
        m_lat_np, m_mask_np, m_stats = _instance_memory.route_memory_field(
            str(memory_bank),
            ids_frames,
            tuple(int(d) for d in latents.shape),
            num_refs=num_refs,
        )
        stats["instance_memory"] = m_stats
        if m_stats.get("matched_instances"):
            mem_lat_t = torch.from_numpy(m_lat_np).to(device=device, dtype=torch.float32)
            mem_mask_t = torch.from_numpy(m_mask_np).to(device=device, dtype=torch.float32)
            # Never perturb locked anchor slices (Frame 0 when `first_fp` is set, or multi-window overlap).
            lock_slices = 1 if first_fp else 0
            if prefix_lock_frames > 0:
                lock_slices = max(lock_slices, 1 + max(0, (int(prefix_lock_frames) - 1) // 4))
            if lock_slices > 0:
                mem_mask_t[:, :, : min(int(mem_mask_t.shape[2]), num_refs + lock_slices)] = 0.0
            # Softly bias initial noisy trajectory toward the instance's banked appearance prior.
            # Cap `s_eff <= 0.92` so cold starts (`sigmas[0] == 1.0`) still carry the visual prior.
            s_init = float(pipe.scheduler.sigmas[0].item()) if len(pipe.scheduler.sigmas) > 0 else 1.0
            s_eff = min(s_init, 0.92)
            mem_noisy = (1.0 - s_eff) * mem_lat_t + s_eff * eps.float()
            w_init = mem_mask_t * (mem_strength * 0.5)
            latents = (latents.float() * (1.0 - w_init) + mem_noisy * w_init).to(latents.dtype)

    vace_layers = pipe.transformer.config.vace_layers
    cond_scale = torch.full((len(vace_layers),), float(strength), device=device, dtype=tr_dtype)
    timesteps = pipe.scheduler.timesteps
    n_run = len(timesteps)

    # 5. Denoising loop with Limited-Interval CFG (Kynkaanniemi et al., NeurIPS 2024):
    #    Apply full CFG on structural/semantic high-sigma steps (`sigma > cfg_min_sigma`) and
    #    skip the redundant `uncond` DiT pass on the final detail step (`sigma <= cfg_min_sigma`),
    #    avoiding low-noise oversaturation while saving ~25-33% DiT compute in preview mode.
    t_dit = time.perf_counter()
    cfg_steps_run = 0
    flow_shift = float(getattr(pipe.scheduler.config, "flow_shift", 3.0))
    with torch.no_grad():
        for i, ts in enumerate(timesteps):
            if stopped():
                raise Stopped()
            latent_in = latents.to(tr_dtype)
            t_vec = ts.expand(1)
            sigma_raw = unshift_sigma(float(ts.item()) / 1000.0, flow_shift)
            # Renormalization-Group Scale-Decoupled Reactive Handoff: lock exact 3D pose &
            # silhouette on coarse high-sigma steps (sigma_raw >= 0.70), then hand off reactive
            # stream smoothly to zero on fine low-sigma steps (sigma_raw <= 0.35) so photorealistic
            # materials & cast shadows integrate seamlessly with the locked `inact_lat` background.
            if cond_zero_latents is not None:
                w_geo = float(np.clip((sigma_raw - 0.35) / 0.35, 0.0, 1.0))
                if w_geo >= 0.99:
                    step_cond = cond_latents
                elif w_geo <= 0.01:
                    step_cond = cond_zero_latents
                else:
                    step_cond = (w_geo * cond_latents + (1.0 - w_geo) * cond_zero_latents).to(tr_dtype)
            else:
                step_cond = cond_latents
            with pipe.transformer.cache_context("cond"):
                noise_pred = pipe.transformer(
                    hidden_states=latent_in,
                    timestep=t_vec,
                    encoder_hidden_states=prompt_embeds,
                    control_hidden_states=step_cond,
                    control_hidden_states_scale=cond_scale,
                    return_dict=False,
                )[0]
            if use_cfg and (cfg_min_sigma <= 0.0 or sigma_raw > cfg_min_sigma or i == 0):
                cfg_steps_run += 1
                with pipe.transformer.cache_context("uncond"):
                    noise_uncond = pipe.transformer(
                        hidden_states=latent_in,
                        timestep=t_vec,
                        encoder_hidden_states=negative_prompt_embeds,
                        control_hidden_states=step_cond,
                        control_hidden_states_scale=cond_scale,
                        return_dict=False,
                    )[0]
                    noise_pred = noise_uncond + guidance * (noise_pred - noise_uncond)
            if lam_tensor is not None and src_anchor_x0 is not None:
                # Unified λ-field FlowEdit ↔ SDEdit velocity interpolation driven by Kerf `ids`:
                # v = (1 - λ) * v_tar + λ * (v_tar - v_src + (eps - z_src)).
                # Evaluate true contrastive source velocity on the EXACT shifted `sigma_t` manifold
                # with matching CFG so `tar == src, λ = 1` satisfies exact fixed-point identity.
                sigma_t = (
                    float(pipe.scheduler.sigmas[i].item())
                    if i < len(pipe.scheduler.sigmas)
                    else float(ts.item()) / 1000.0
                )
                x_src_t = ((1.0 - sigma_t) * src_anchor_x0 + sigma_t * src_anchor_eps).to(tr_dtype)
                src_cond_base = prev.get("cond_latents")
                src_cond_zero = prev.get("cond_zero_latents")
                if src_cond_base is None or src_cond_base.shape != step_cond.shape:
                    src_cond = step_cond
                elif src_cond_zero is not None and src_cond_zero.shape == src_cond_base.shape:
                    # Apply the exact same RG scale handoff schedule to `v_src` so `tar == src`
                    # satisfies bit-exact FlowEdit fixed-point identity even with `rg_handoff=True`.
                    w_geo_src = float(np.clip((sigma_raw - 0.35) / 0.35, 0.0, 1.0))
                    if w_geo_src >= 0.99:
                        src_cond = src_cond_base
                    elif w_geo_src <= 0.01:
                        src_cond = src_cond_zero
                    else:
                        src_cond = (w_geo_src * src_cond_base + (1.0 - w_geo_src) * src_cond_zero).to(tr_dtype)
                else:
                    src_cond = src_cond_base
                src_pe = prev.get("prompt_embeds")
                if src_pe is None:
                    src_pe = prompt_embeds
                src_npe = prev.get("negative_prompt_embeds")
                if src_npe is None:
                    src_npe = negative_prompt_embeds
                with pipe.transformer.cache_context("src"):
                    v_src = pipe.transformer(
                        hidden_states=x_src_t,
                        timestep=t_vec,
                        encoder_hidden_states=src_pe,
                        control_hidden_states=src_cond.to(tr_dtype),
                        control_hidden_states_scale=cond_scale,
                        return_dict=False,
                    )[0].float()
                if use_cfg and (cfg_min_sigma <= 0.0 or sigma_raw > cfg_min_sigma or i == 0):
                    with pipe.transformer.cache_context("src_uncond"):
                        v_src_uncond = pipe.transformer(
                            hidden_states=x_src_t,
                            timestep=t_vec,
                            encoder_hidden_states=src_npe,
                            control_hidden_states=src_cond.to(tr_dtype),
                            control_hidden_states_scale=cond_scale,
                            return_dict=False,
                        )[0].float()
                    v_src = v_src_uncond + guidance * (v_src - v_src_uncond)
                noise_pred = compute_unified_lambda_velocity(
                    noise_pred.float(),
                    v_src,
                    src_anchor_x0,
                    src_anchor_eps,
                    lam_tensor,
                ).to(noise_pred.dtype)
            latents = pipe.scheduler.step(noise_pred, ts, latents, return_dict=False)[0]
            # Use post-step shifted `sigma_next` (`sigmas[i + 1]`) so the final denoising step
            # (`sigma_next == 0.0`) NEVER injects Gaussian noise into clean `x_0`.
            sigma_next = (
                float(pipe.scheduler.sigmas[i + 1].item())
                if (i + 1) < len(pipe.scheduler.sigmas)
                else 0.0
            )
            if mem_lat_t is not None and mem_mask_t is not None and sigma_next > 0.20:
                w_step = mem_mask_t * (mem_strength * 0.18 * sigma_next)
                mem_at_t = (1.0 - sigma_next) * mem_lat_t + sigma_next * eps.float()
                latents = (latents.float() * (1.0 - w_step) + mem_at_t * w_step).to(latents.dtype)
            ckpt_branch_id = str(checkpoint_branch or "").strip() or (str(session_key) if session_key else "")
            if checkpoint_steps and ckpt_branch_id and (i + 1) in checkpoint_steps:
                _trajectory_tree.record(
                    ckpt_branch_id,
                    i + 1,
                    sigma_next,
                    latents,
                    v_t=noise_pred,
                    cond_digest=str(stats.get("sigma_start", "")),
                )
            report((i + 1) / max(1, n_run), f"step {i + 1} of {n_run}")
    _sync()
    stats["dit_ms"] = round((time.perf_counter() - t_dit) * 1000.0, 1)
    stats["cfg_steps"] = cfg_steps_run
    if edit_lambda > 0.0 or region_lambdas:
        stats["edit_lambda"] = float(edit_lambda)
    ckpt_branch_id = str(checkpoint_branch or "").strip() or (str(session_key) if session_key else "")
    if checkpoint_steps and ckpt_branch_id:
        stats["checkpoint_branch"] = ckpt_branch_id
        stats["checkpoints"] = _trajectory_tree.list_steps(ckpt_branch_id)

    if stopped():
        raise Stopped()

    # 6. Decode: fast ~0.9ms Scene-Adaptive Ridge Surrogate (opt-in) or exact 3D VAE decode.
    t_dec = time.perf_counter()
    vid_latents = latents[:, :, num_refs:]
    if decode_mode == "surrogate" and prev is not None and prev.get("ridge_w") is not None:
        made = apply_ridge_surrogate_decoder(vid_latents, prev["ridge_w"], height, width, count)
        stats["decode_mode"] = "surrogate"
        ridge_w = prev["ridge_w"]
    else:
        with torch.no_grad():
            z_dec = (vid_latents.float() / latents_std + latents_mean).to(vae_dtype)
            dec = pipe.vae.decode(z_dec, return_dict=False)[0]
            made = np.clip(pipe.video_processor.postprocess_video(dec, output_type="np")[0], 0.0, 1.0)
        ridge_w = None
        if preview and session_key:
            try:
                ridge_w, _ = fit_ridge_surrogate_decoder(vid_latents, made, lam=1.0)
            except Exception:
                ridge_w = None
    _sync()
    stats["decode_ms"] = round((time.perf_counter() - t_dec) * 1000.0, 1)

    # Feathered pixel-space background lock: guarantees untouched background pixels outside the
    # 3D edit + contact-shadow apron stay pixel-exact to the original footage (>45 dB PSNR).
    if dual_bg and soft_masks:
        bg_np = np.stack(
            [np.asarray(im.convert("RGB").resize((width, height)), dtype=np.float32) / 255.0 for im in bg_frames[:count]],
            axis=0,
        )
        if bg_np.shape[0] < made.shape[0]:
            pad_n = made.shape[0] - bg_np.shape[0]
            bg_np = np.concatenate([bg_np, np.repeat(bg_np[-1:], pad_n, axis=0)], axis=0)
        alpha = np.stack(soft_masks[: made.shape[0]], axis=0)[..., None].astype(np.float32)
        made = np.clip(alpha * made + (1.0 - alpha) * bg_np, 0.0, 1.0)

    if memory_bank and memory_write and ids_frames:
        harvest = _instance_memory.harvest_from_frames(
            str(memory_bank),
            ids_frames,
            made,
            latents=latents,
            num_refs=num_refs,
        )
        stats.setdefault("instance_memory", {})["harvest"] = harvest

    if use_homotopy_state:
        _lru_put(
            _homotopy_cache,
            _HOMOTOPY_CACHE_MAX,
            session_key,
            {
                "x0": latents.detach().clone(),
                "react": react_lat.detach().clone(),
                "cond_latents": cond_latents.detach().clone(),
                "cond_zero_latents": cond_zero_latents.detach().clone() if cond_zero_latents is not None else None,
                "prompt_embeds": prompt_embeds.detach().clone() if hasattr(prompt_embeds, "detach") else prompt_embeds,
                "negative_prompt_embeds": (
                    negative_prompt_embeds.detach().clone()
                    if hasattr(negative_prompt_embeds, "detach")
                    else negative_prompt_embeds
                ),
                "eps": eps.detach().clone(),
                "depth_lat": depth_lat_cur.detach().clone() if depth_lat_cur is not None else None,
                "norm_lat": norm_lat_cur.detach().clone() if norm_lat_cur is not None else None,
                "ridge_w": ridge_w,
            },
        )
    return made, stats


def _write_output(frames, out, width, height, still, preview):
    """Write RGB uint8 frames cleanly: zero-muxing PIL for stills & preview contact strips,
    ultrafast H.264 for preview videos, archival H.264 for final renders."""
    from PIL import Image

    ext = os.path.splitext(out)[1].lower()
    if ext in STILLS:
        if still or len(frames) == 1:
            img = Image.fromarray(frames[0], mode="RGB")
        else:
            # Multi-frame preview contact strip (up to 4 evenly spaced frames, ~8ms, zero FFmpeg!).
            n_show = min(4, len(frames))
            idxs = [round(i * (len(frames) - 1) / max(1, n_show - 1)) for i in range(n_show)]
            img = Image.new("RGB", (width * n_show, height))
            for col, fi in enumerate(idxs):
                img.paste(Image.fromarray(frames[fi], mode="RGB"), (col * width, 0))
        save_kwargs = {"quality": 85} if ext in (".jpg", ".jpeg", ".webp") else {}
        img.save(out, **save_kwargs)
        return

    command = [
        ffmpeg(), "-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo",
        "-pix_fmt", "rgb24", "-s", f"{width}x{height}", "-r", str(RATE), "-i", "-",
    ]
    if preview:
        command += ["-c:v", "libx264", "-preset", "ultrafast", "-crf", "22", "-pix_fmt", "yuv420p"]
    else:
        command += ["-c:v", "libx264", "-preset", "medium", "-crf", "16", "-pix_fmt", "yuv420p"]
    command.append(out)
    written = subprocess.run(command, input=frames.tobytes(), capture_output=True)
    if written.returncode != 0:
        raise RuntimeError(f"ffmpeg failed: {written.stderr.decode(errors='replace').strip()}")


def generate(request, out, report, stopped):
    """Make what `request` asks, every file in it a path here, at `out`."""
    global _last_stats
    import numpy as np
    from PIL import Image

    pipe = prepare()
    more = request.get("more") or {}
    preview = _flag(more, "preview", False)
    ext = os.path.splitext(out)[1].lower()
    is_image_out = ext in STILLS
    still = is_image_out and (not preview or not request.get("seconds"))

    if preview and not request.get("size"):
        # Interactive neural preview default: 320x192 (~1.1s full VAE, ~0.6s surrogate on MI250).
        width, height = 320, 192
    else:
        width, height = size_of(request)
    count = 1 if still else frames_for(request.get("seconds"), max_frames=FRAMES if preview else None)
    default_steps = 4 if preview else STEPS
    default_guidance = 4.0 if preview else GUIDANCE
    steps = max(1, int(number(more, "steps", default_steps)))
    guidance = number(more, "guidance", default_guidance)
    cfg_min_sigma = number(more, "cfg_min_sigma", 0.38 if preview else 0.0)
    strength = number(more, "strength", 1.0)
    trust_floor = number(more, "trust_floor", 0.35)
    trust_mode = str(more.get("trust_mode") or "latent").strip().lower()
    projected_weight = number(more, "projected_weight", 1.0)
    projected_trust_threshold = number(more, "projected_trust_threshold", 0.15)
    coarse_cutoff = number(more, "coarse_cutoff", 0.25 if preview else 0.0)
    coarse_tail = number(more, "coarse_tail", 0.35 if preview else 1.0)
    warm_start = _flag(more, "warm_start", preview)
    warm_steps = max(1, int(number(more, "warm_steps", 2)))
    warm_sigma_override = (
        number(more, "warm_sigma", 0.90) if more.get("warm_sigma") is not None else None
    )
    decode_mode = str(more.get("decode") or "vae").strip().lower()

    guide = request.get("guide")
    guides = request.get("guides") or {}
    report(0.0, "reading what it is handed")

    guide_is_kpb = bool(guide) and _is_kpb_bundle(guide)
    bundle_path = guides.get(BUNDLE)
    if not bundle_path and guide_is_kpb:
        bundle_path = guide
    bundle_passes = read_kpb_bundle(bundle_path, width, height, count) if bundle_path else {}
    has_projected_input = (
        bool(guides.get(PROJECTED)) or bool(bundle_passes.get(PROJECTED))
    ) and projected_weight > 1e-6
    has_guide = bool(guide) or bool(bundle_passes) or has_projected_input

    # Copy lists from `bundle_passes` so Frame-0 replacement (`video[0] = ...`) never mutates a
    # shared pass list in place, and only select structural base passes (`clay`, `depth`, `normals`,
    # `relative`) — never `projected`, `trust`, `ids`, `mask`, `motion`, or `bg`.
    if "clay" in bundle_passes and (not guide or guide_is_kpb):
        video = [im.convert("RGB") for im in bundle_passes["clay"]]
    elif guide and not guide_is_kpb:
        video = read_frames(guide, width, height, count)
    else:
        base_pass = None
        for cand in ("clay", "depth", "normals", "relative"):
            if cand in bundle_passes:
                base_pass = bundle_passes[cand]
                break
        if base_pass is not None:
            video = [im.convert("RGB") for im in base_pass]
        else:
            # Grey, the colour VACE reads as no guide.
            video = [Image.new("RGB", (width, height), (127, 127, 127)) for _ in range(count)]
    # White where it makes the picture; black where it keeps what it is handed.
    mask = [Image.new("L", (width, height), 255) for _ in range(count)]
    first_path = request.get("first")
    ref_paths = list(request.get("references") or [])
    if still and has_guide and first_path:
        # In 1-frame still lookdev, overwriting video[0] with `first` (mask=0) would echo Frame 0
        # unchanged and ignore the 3D guide at the current playhead. Promote `first` into cached
        # reference images instead so appearance matches Frame 0 while geometry follows the guide.
        if first_path not in ref_paths:
            ref_paths.insert(0, first_path)
        first_path = None
    has_first = bool(first_path)
    if has_first:
        video[0] = fit(Image.open(first_path), width, height)
        mask[0] = Image.new("L", (width, height), 0)

    trust_frames = None
    if has_guide:
        if guides.get(TRUST):
            trust_frames = read_frames(guides[TRUST], width, height, count, resample=Image.BILINEAR)
        elif bundle_passes.get(TRUST):
            trust_frames = bundle_passes.get(TRUST)
    projected_frames = (
        read_frames(guides[PROJECTED], width, height, count, resample=Image.BILINEAR)
        if guides.get(PROJECTED)
        else bundle_passes.get(PROJECTED)
    )
    projected_active = (
        has_guide
        and projected_frames is not None
        and projected_weight > 1e-6
        and not (bool(trust_frames) and projected_trust_threshold >= 1.0)
    )

    depth_frames = (
        read_frames(guides["depth"], width, height, count)
        if guides.get("depth")
        else bundle_passes.get("depth")
    )
    normal_frames = (
        read_frames(guides["normals"], width, height, count)
        if guides.get("normals")
        else bundle_passes.get("normals")
    )
    motion_frames = (
        read_frames(guides["motion"], width, height, count)
        if guides.get("motion")
        else bundle_passes.get("motion")
    )
    ids_frames = (
        read_frames(guides["ids"], width, height, count)
        if guides.get("ids")
        else bundle_passes.get("ids")
    )
    auto_lighting = _flag(more, "auto_lighting", True)
    bg_mode = _parse_bg_preserve_mode(more)
    bg_path = guides.get(BG)
    need_bg_frames = (bg_mode is not False) or auto_lighting
    explicit_bg_frames = (
        (read_frames(bg_path, width, height, count) if bg_path else bundle_passes.get(BG))
        if need_bg_frames
        else None
    )
    if explicit_bg_frames:
        bg_frames = explicit_bg_frames
    elif bg_mode is True:
        # Only explicit `bg_preserve=True` promotes composited KPB `"picture"` as a background
        # plate; `"auto"` (omitted) and `False` never silently lock `"picture"`.
        bg_frames = bundle_passes.get("picture") or None
    else:
        bg_frames = None
    orig_mask_frames = (
        read_frames(guides[MASK], width, height, count)
        if guides.get(MASK)
        else bundle_passes.get(MASK)
    )
    use_bg_preserve = (
        bg_mode is not False
        and bg_frames is not None
        and ids_frames is not None
    )
    # When calibrated projected RGB is active, default RG fine-step handoff off (unless explicitly
    # requested) so projected surface appearance is not zeroed out at `sigma_raw <= 0.35`.
    rg_handoff = _flag(more, "rg_handoff", not projected_active)
    halo_px = int(number(more, "halo_px", 12))
    shadow_px = int(number(more, "shadow_px", 14))

    # Track 6: Zero-model subject-normal Lambertian probe + background sky/shadow-ring lighting
    # estimation, in the `normals` pass's camera space (see `estimate_scene_lighting_sh`).
    lighting = None
    if auto_lighting and bg_frames is not None:
        pre_occ = None
        if ids_frames is not None:
            pre_occ = []
            for i in range(count):
                im_i = ids_frames[min(i, len(ids_frames) - 1)].convert("RGB")
                arr_i = np.asarray(im_i, dtype=np.uint8)
                corners_i = (arr_i[0, 0], arr_i[0, -1], arr_i[-1, 0], arr_i[-1, -1])
                if any(int(c.sum()) <= 12 for c in corners_i):
                    pre_occ.append(arr_i.sum(axis=-1) > 12)
                else:
                    bg_c = arr_i[0, 0]
                    pre_occ.append(
                        (np.abs(arr_i.astype(np.int16) - bg_c.astype(np.int16)).sum(axis=-1) > 12)
                        & (arr_i.sum(axis=-1) > 12)
                    )
        lighting = estimate_scene_lighting_sh(
            bg_frames,
            normal_frames=normal_frames,
            occ_list=pre_occ,
            shadow_px=float(shadow_px),
        )

    soft_masks = None
    occ_list = None
    if use_bg_preserve:
        mask, soft_masks, occ_list = build_3d_edit_masks(
            ids_frames,
            count,
            orig_mask_frames=orig_mask_frames,
            halo_px=halo_px,
            shadow_down_px=shadow_px,
            light_dir=lighting["light_dir"] if lighting else None,
        )
        video = build_neutral_reactive_guide(
            video,
            depth_frames,
            occ_list,
            normal_frames=normal_frames if auto_lighting else None,
            lighting=lighting,
        )
        if has_first:
            mask[0] = Image.new("L", (width, height), 0)
            soft_masks[0] = np.zeros((height, width), dtype=np.float32)
    else:
        multipass_fusion = number(more, "multipass_fusion", 0.15)
        if has_guide and (depth_frames or normal_frames) and multipass_fusion > 1e-6:
            video = fuse_multipass_guide(
                video,
                depth_frames,
                normal_frames,
                weight=multipass_fusion,
                keep_first=has_first,
                light_dir=lighting["light_dir"] if lighting else None,
            )
    if projected_active:
        video = apply_projected_epistemic_gating(
            video,
            projected_frames,
            trust_frames=trust_frames,
            keep_first=has_first,
            trust_threshold=projected_trust_threshold,
            weight=projected_weight,
            occ_list=occ_list if use_bg_preserve else None,
        )
    if has_guide and trust_frames is not None and trust_mode == "pixel":
        video = apply_epistemic_trust(
            video,
            trust_frames,
            keep_first=has_first,
            floor=trust_floor,
        )
    bandwidth_frames = build_mdl_bandwidth_frames(depth_frames, normal_frames, ids_frames, count)

    references = [fit(Image.open(path), width, height) for path in ref_paths]
    seed = request.get("seed")
    if seed is None:
        seed = random.randrange(2**32)

    use_ctrl = has_guide and (
        (trust_frames is not None and trust_mode != "pixel")
        or (bandwidth_frames is not None and trust_mode in ("spectral", "spectral_rms"))
        or (coarse_cutoff > 1e-6 and coarse_tail < 1.0 - 1e-6)
    )

    def _install_controller(
        win_count, win_num_refs, win_trust, win_bw, win_keep_first, win_lock_slices=None
    ):
        if not use_ctrl:
            return None, None
        if trust_mode in ("spectral", "spectral_rms"):
            ctrl = SpectralSplitVACEController(
                patch_size=pipe.transformer.config.patch_size,
                num_frames=win_count,
                num_refs=win_num_refs,
                trust_frames=win_trust,
                keep_first=win_keep_first,
                trust_floor=trust_floor,
                coarse_cutoff=coarse_cutoff,
                coarse_tail=coarse_tail,
                energy_match=(trust_mode == "spectral_rms"),
                bandwidth_frames=win_bw,
                lock_slices=win_lock_slices,
            )
            ctrl.install(pipe.transformer)
            return None, ctrl
        ctrl = LatentPrecisionController(
            num_layers=len(pipe.transformer.config.vace_layers),
            patch_size=pipe.transformer.config.patch_size,
            num_frames=win_count,
            num_refs=win_num_refs,
            trust_frames=win_trust if trust_mode != "pixel" else None,
            keep_first=win_keep_first,
            base_strength=strength,
            trust_floor=trust_floor,
            coarse_cutoff=coarse_cutoff,
            coarse_tail=coarse_tail,
            lock_slices=win_lock_slices,
        )
        return pipe.transformer.register_forward_pre_hook(ctrl.pre_hook, with_kwargs=True), None

    prompt_text = prompt_of(request)
    neg_text = more.get("negative") or NEGATIVE
    use_cfg = guidance > 1.0
    prompt_embeds, negative_prompt_embeds = _encode_prompt_cached(
        pipe, prompt_text, neg_text, use_cfg
    )

    first_fp = _file_fingerprint(first_path)
    ref_fps = [_file_fingerprint(p) for p in ref_paths]
    explicit_session = str(more.get("session") or "").strip()
    checkpoint_branch = explicit_session or "default"
    # When an explicit `session` is given, decouple the homotopy key from prompt & reference file
    # paths so FlowEdit (`edit_lambda` / `region_lambdas`) finds the prior session across prompt
    # or reference edits instead of always missing the cache.
    session_key = (
        ("session", explicit_session, width, height, count, int(seed))
        if explicit_session
        else (prompt_text, first_fp, tuple(ref_fps), width, height, count, int(seed))
    )

    # Track 8: Causal-VAE-aligned overlapping sliding-window stitching for long videos.
    window_frames = int(number(more, "window_frames", 21))
    window_overlap = int(number(more, "window_overlap", 5))
    color_lock = _flag(more, "color_lock", True)
    color_lock_strength = float(np.clip(number(more, "color_lock_strength", 0.60), 0.0, 1.0))
    windows = (
        [(0, count, 0)]
        if still or preview or count <= window_frames
        else plan_temporal_windows(count, window_frames=window_frames, overlap_frames=window_overlap)
    )

    edit_lambda = float(np.clip(number(more, "edit_lambda", 0.0), 0.0, 1.0))
    region_lambdas = more.get("region_lambdas") or ""
    fork_branch = str(more.get("fork_branch") or "").strip()
    reentry_step = max(0, int(number(more, "reentry_step", 0)))
    code_only = _flag(more, "code_only", False)
    memory_bank = str(more.get("memory_bank") or "").strip()
    if memory_bank:
        memory_bank = _validate_bank_name(memory_bank)
    memory_write = _flag(more, "memory_write", True)
    memory_strength = float(np.clip(number(more, "memory_strength", 0.35), 0.0, 1.0))
    ckpt_raw = str(more.get("checkpoint_steps") or "").strip()
    checkpoint_steps = {
        int(tok.strip())
        for tok in ckpt_raw.split(",")
        if tok.strip().isdigit() and int(tok.strip()) > 0
    }

    if code_only and video:
        # 0-NFE exact pixel bypass (no DiT steps, no VAE blur): lossless typography / vector graphics.
        draft_np = np.stack(
            [np.asarray(im.convert("RGB").resize((width, height)), dtype=np.float32) / 255.0 for im in video[:count]],
            axis=0,
        )
        bypassed = apply_code_only_bypass(None, draft_np)
        frames_u8 = (np.clip(bypassed, 0.0, 1.0) * 255.0 + 0.5).astype(np.uint8)
        _write_output(frames_u8, out, width, height, still, preview)
        _last_stats = {"code_only": True, "steps_run": 0, "dit_ms": 0.0, "decode_ms": 0.0}
        report(1.0, "code_only bypass")
        return

    if len(windows) == 1:
        eff_references, eff_ref_fps = _augment_refs_with_memory(
            memory_bank, ids_frames, references, ref_fps, max_total=3
        )
        eff_session_key = (*session_key, memory_bank, len(eff_references))
        keep_homotopy = bool(explicit_session or edit_lambda > 0.0 or region_lambdas or checkpoint_steps or fork_branch)
        hook_handle, spectral_ctrl = _install_controller(
            count, len(eff_references), trust_frames, bandwidth_frames, has_first
        )
        try:
            made, stats = _run_vace_cached(
                pipe,
                video=video,
                mask=mask,
                references=eff_references,
                first_fp=first_fp,
                ref_fps=eff_ref_fps,
                prompt_embeds=prompt_embeds,
                negative_prompt_embeds=negative_prompt_embeds if use_cfg else None,
                height=height,
                width=width,
                count=count,
                steps=steps,
                guidance=guidance,
                strength=strength,
                seed=seed,
                preview=preview,
                warm_start=warm_start,
                warm_steps=warm_steps,
                warm_sigma_override=warm_sigma_override,
                decode_mode=decode_mode,
                session_key=eff_session_key,
                motion_frames=motion_frames,
                depth_frames=depth_frames,
                normal_frames=normal_frames,
                cfg_min_sigma=cfg_min_sigma,
                bg_frames=bg_frames if use_bg_preserve else None,
                soft_masks=soft_masks if use_bg_preserve else None,
                rg_handoff=rg_handoff,
                bg_fp=_file_fingerprint(bg_path or bundle_path) if use_bg_preserve else None,
                edit_lambda=edit_lambda,
                region_lambdas=region_lambdas,
                ids_frames=ids_frames,
                checkpoint_steps=checkpoint_steps,
                checkpoint_branch=checkpoint_branch,
                fork_branch=fork_branch,
                reentry_step=reentry_step,
                memory_bank=memory_bank,
                memory_write=memory_write,
                memory_strength=memory_strength,
                keep_homotopy=keep_homotopy,
                report=report,
                stopped=stopped,
            )
            stats["bg_preserve"] = use_bg_preserve
            if lighting is not None:
                stats["lighting"] = lighting
            _last_stats = stats
        finally:
            if hook_handle is not None:
                hook_handle.remove()
            if spectral_ctrl is not None:
                spectral_ctrl.remove()
    else:
        stitched = np.zeros((count, height, width, 3), dtype=np.float32)
        hero_ref = None
        ot_ref_frames = None
        ot_ref_occ = None
        ot_ref_bg_luma = None
        ot_metrics = []
        prev_eps_vid = None
        seam_metrics = []
        win_stats_list = []
        base_bg_fp = _file_fingerprint(bg_path or bundle_path) if use_bg_preserve else None

        def _slice_list(seq, s_i, e_i):
            if not seq:
                return None
            return [seq[min(k, len(seq) - 1)] for k in range(s_i, e_i)]

        for w_idx, (s_i, e_i, ov) in enumerate(windows):
            if stopped():
                raise Stopped()
            w_cnt = e_i - s_i
            w_video = _slice_list(video, s_i, e_i)
            w_mask = _slice_list(mask, s_i, e_i)
            w_bg = _slice_list(bg_frames, s_i, e_i) if use_bg_preserve else None
            w_soft = _slice_list(soft_masks, s_i, e_i) if use_bg_preserve else None
            w_motion = _slice_list(motion_frames, s_i, e_i)
            w_depth = _slice_list(depth_frames, s_i, e_i)
            w_normals = _slice_list(normal_frames, s_i, e_i)
            w_ids = _slice_list(ids_frames, s_i, e_i)
            w_trust = _slice_list(trust_frames, s_i, e_i)
            w_bw = _slice_list(bandwidth_frames, s_i, e_i)

            w_refs = list(references)
            w_ref_fps = list(ref_fps)
            w_eps_override = None
            if w_idx > 0 and ov > 0:
                # Feed previous window's generated tail directly into VACE's causal `inact` stream
                # (`mask[0:ov] = 0`) so temporal attention inherits exact appearance + velocity.
                prev_tail_pil = [
                    Image.fromarray((np.clip(stitched[s_i + t], 0.0, 1.0) * 255).round().astype(np.uint8), mode="RGB")
                    for t in range(ov)
                ]
                zero_mask = Image.new("L", (width, height), 0)
                for t in range(ov):
                    w_mask[t] = zero_mask
                    if use_bg_preserve and w_bg is not None:
                        w_bg[t] = prev_tail_pil[t]
                    else:
                        w_video[t] = prev_tail_pil[t]
                # In full-frame (non-bg_preserve) mode, pin Window 0's middle frame as a global
                # appearance anchor. In `bg_preserve` mode the `ov`-frame locked causal `inact`
                # prefix already locks exact subject + lighting + background without a conflicting
                # cutout reference token.
                if (not use_bg_preserve) and hero_ref is not None and len(w_refs) < 3:
                    w_refs.append(hero_ref)
                    w_ref_fps.append(None)
                # Transport overlap CRN noise + 3D-motion-advected next slice across the boundary.
                if prev_eps_vid is not None:
                    t_ov_lat = 1 + max(0, (ov - 1) // 4)
                    t_win_lat = 1 + max(0, (w_cnt - 1) // 4)
                    if prev_eps_vid.shape[2] >= t_ov_lat:
                        w_eps_override = advect_latent_noise_tail(
                            prev_eps_vid[:, :, -t_ov_lat:],
                            w_motion,
                            t_win_lat,
                            int(prev_eps_vid.shape[3]),
                            int(prev_eps_vid.shape[4]),
                        )

            w_report = lambda frac, msg, wi=w_idx, wn=len(windows): report(
                (wi + frac) / max(1, wn), f"window {wi + 1}/{wn}: {msg}"
            )
            cap_eps = {}
            w_eff_refs, w_eff_ref_fps = _augment_refs_with_memory(
                memory_bank, w_ids, w_refs, w_ref_fps, max_total=3
            )
            win_lock_slices = (
                1 + max(0, (ov - 1) // 4)
                if (w_idx > 0 and ov > 0)
                else (1 if has_first else 0)
            )
            hook_handle, spectral_ctrl = _install_controller(
                w_cnt,
                len(w_eff_refs),
                w_trust,
                w_bw,
                has_first or (w_idx > 0 and ov > 0),
                win_lock_slices=win_lock_slices,
            )
            keep_win_homotopy = bool(
                explicit_session or edit_lambda > 0.0 or region_lambdas or checkpoint_steps or fork_branch
            )
            win_session_key = (
                (*session_key, memory_bank, len(w_eff_refs), "w", w_idx)
                if keep_win_homotopy
                else None
            )
            win_ckpt_branch = checkpoint_branch if w_idx == 0 else f"{checkpoint_branch}:w{w_idx}"
            win_fork_branch = (
                (fork_branch if w_idx == 0 else f"{fork_branch}:w{w_idx}") if fork_branch else ""
            )
            try:
                made_w, st_w = _run_vace_cached(
                    pipe,
                    video=w_video,
                    mask=w_mask,
                    references=w_eff_refs,
                    first_fp=first_fp if w_idx == 0 else None,
                    ref_fps=w_eff_ref_fps,
                    prompt_embeds=prompt_embeds,
                    negative_prompt_embeds=negative_prompt_embeds if use_cfg else None,
                    height=height,
                    width=width,
                    count=w_cnt,
                    steps=steps,
                    guidance=guidance,
                    strength=strength,
                    seed=int(seed) + w_idx * 9973,
                    preview=False,
                    warm_start=False,
                    warm_steps=warm_steps,
                    warm_sigma_override=None,
                    decode_mode="vae",
                    session_key=win_session_key,
                    motion_frames=w_motion,
                    depth_frames=w_depth,
                    normal_frames=w_normals,
                    cfg_min_sigma=cfg_min_sigma,
                    bg_frames=w_bg,
                    soft_masks=None,  # applied cleanly against real original `bg_frames` below
                    rg_handoff=rg_handoff,
                    bg_fp=(base_bg_fp, w_idx, s_i, e_i) if (w_idx == 0 and base_bg_fp) else None,
                    eps_head_override=w_eps_override,
                    capture_eps=cap_eps,
                    prefix_lock_frames=ov if w_idx > 0 else 0,
                    edit_lambda=edit_lambda,
                    region_lambdas=region_lambdas,
                    ids_frames=w_ids,
                    checkpoint_steps=checkpoint_steps,
                    checkpoint_branch=win_ckpt_branch,
                    fork_branch=win_fork_branch,
                    reentry_step=reentry_step,
                    memory_bank=memory_bank,
                    memory_write=memory_write,
                    memory_strength=memory_strength,
                    keep_homotopy=keep_win_homotopy,
                    report=w_report,
                    stopped=stopped,
                )
            finally:
                if hook_handle is not None:
                    hook_handle.remove()
                if spectral_ctrl is not None:
                    spectral_ctrl.remove()

            # Re-apply exact real-plate background lock so untouched background stays >45 dB PSNR
            # across every window (using true original `bg_frames[s_i:e_i]`, not overwritten prefix).
            orig_bg_np = None
            alpha_w = None
            if use_bg_preserve and w_soft is not None:
                orig_bg_np = np.stack(
                    [
                        np.asarray(bg_frames[min(k, len(bg_frames) - 1)].convert("RGB").resize((width, height)), dtype=np.float32)
                        / 255.0
                        for k in range(s_i, e_i)
                    ],
                    axis=0,
                )
                alpha_w = np.stack(w_soft[: made_w.shape[0]], axis=0).astype(np.float32)
                made_w = np.clip(alpha_w[..., None] * made_w + (1.0 - alpha_w[..., None]) * orig_bg_np[: made_w.shape[0]], 0.0, 1.0)

            w_occ_arr = None
            if use_bg_preserve and occ_list:
                w_occ_arr = np.stack(
                    [occ_list[min(k, len(occ_list) - 1)] for k in range(s_i, s_i + made_w.shape[0])],
                    axis=0,
                )

            if w_idx == 0:
                stitched[s_i:e_i] = made_w[:w_cnt]
                # Capture Window 0's global Oklab color-manifold anchor for Track 12A OT color lock.
                if color_lock and color_lock_strength > 1e-6:
                    a0 = min(made_w.shape[0] - 1, max(1, made_w.shape[0] // 4))
                    a1 = max(a0 + 1, min(made_w.shape[0], (3 * made_w.shape[0]) // 4 + 1))
                    ot_ref_frames = made_w[a0:a1].copy()
                    ot_ref_occ = w_occ_arr[a0:a1].copy() if w_occ_arr is not None else None
                    if orig_bg_np is not None and alpha_w is not None:
                        ext0 = alpha_w[a0:a1] < 0.05
                        if ext0.any():
                            ot_ref_bg_luma = float(_srgb_to_oklab(orig_bg_np[a0:a1])[..., 0][ext0].mean())
                hero_idx = min(w_cnt - 1, w_cnt // 2)
                hero_np = np.clip(made_w[hero_idx], 0.0, 1.0)
                if use_bg_preserve and w_soft is not None:
                    # Isolate foreground subject on clean white background so VACE's reference
                    # stream never copy-pastes background forest/clutter into the 3D mask region.
                    hm = np.clip(w_soft[hero_idx][..., None] * 1.35, 0.0, 1.0)
                    hero_np = hm * hero_np + (1.0 - hm) * 1.0
                hero_ref = Image.fromarray((hero_np * 255.0).round().astype(np.uint8), mode="RGB")
            else:
                # Track 12A closed-loop Monge-Kantorovich W2 Optimal-Transport color-drift lock:
                # gently pulls Window w's foreground Oklab distribution back toward Window 0 BEFORE
                # saving `stitched[s_i:e_i]`, keeping color drift O(1) bounded across 5+ windows.
                if color_lock and color_lock_strength > 1e-6 and ot_ref_frames is not None:
                    bg_dl = 0.0
                    if ot_ref_bg_luma is not None and orig_bg_np is not None and alpha_w is not None:
                        ext_w = alpha_w < 0.05
                        if ext_w.any():
                            cur_bg_luma = float(_srgb_to_oklab(orig_bg_np[: made_w.shape[0]])[..., 0][ext_w].mean())
                            bg_dl = cur_bg_luma - ot_ref_bg_luma
                    # Feather strictly around the 3D subject occupancy (`w_occ_arr`, radius 2 px)
                    # rather than the full shadow/halo apron (`alpha_w`) so foreground color
                    # transport never tints surrounding snow/ground inside the shadow halo.
                    ot_blend = None
                    if use_bg_preserve and w_occ_arr is not None:
                        from PIL import ImageFilter
                        ot_blend = np.stack(
                            [
                                np.asarray(
                                    Image.fromarray((m.astype(np.uint8) * 255), mode="L").filter(
                                        ImageFilter.GaussianBlur(radius=2.0)
                                    ),
                                    dtype=np.float32,
                                )
                                / 255.0
                                for m in w_occ_arr
                            ],
                            axis=0,
                        )
                        if alpha_w is not None:
                            ot_blend = np.minimum(ot_blend, alpha_w)
                    made_w, ot_m = optimal_transport_color_match(
                        made_w,
                        ot_ref_frames,
                        src_occ=w_occ_arr,
                        ref_occ=ot_ref_occ,
                        blend_masks=ot_blend,
                        strength=color_lock_strength,
                        ramp_frames=ov,
                        bg_luma_delta=bg_dl,
                    )
                    ot_m["window"] = w_idx
                    ot_metrics.append(ot_m)
                if ov > 0:
                    prev_tail = stitched[s_i : s_i + ov]
                    cur_head = made_w[:ov]
                    seam_mse = float(np.mean((prev_tail - cur_head) ** 2))
                    seam_l1 = float(np.mean(np.abs(prev_tail - cur_head)))
                    seam_psnr = 10.0 * math.log10(1.0 / max(seam_mse, 1e-10))
                    seam_metrics.append(
                        {"window": w_idx, "start": s_i, "overlap": ov, "l1": round(seam_l1, 5), "psnr": round(seam_psnr, 2)}
                    )
                    stitched[s_i : s_i + ov] = partition_of_unity_blend(prev_tail, cur_head)
                stitched[s_i + ov : e_i] = made_w[ov:w_cnt]

            prev_eps_vid = cap_eps.get("eps_vid")
            win_stats_list.append(st_w)

        made = stitched
        _last_stats = {
            "long_video": {
                "num_windows": len(windows),
                "windows": windows,
                "seams": seam_metrics,
                "color_lock": ot_metrics,
                "dit_ms_total": round(sum(float(s.get("dit_ms", 0.0)) for s in win_stats_list), 1),
                "encode_ms_total": round(sum(float(s.get("encode_ms", 0.0)) for s in win_stats_list), 1),
                "decode_ms_total": round(sum(float(s.get("decode_ms", 0.0)) for s in win_stats_list), 1),
            },
            "bg_preserve": use_bg_preserve,
            "lighting": lighting,
        }
    if stopped():
        raise Stopped()
    report(1.0, "writing what it made")
    frames = (np.clip(made, 0.0, 1.0) * 255).round().astype(np.uint8)
    _write_output(frames, out, width, height, still, preview)
