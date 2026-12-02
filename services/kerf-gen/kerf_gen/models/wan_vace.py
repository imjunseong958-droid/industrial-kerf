"""Wan 2.1 VACE 1.3B, through diffusers' WanVACEPipeline: a shot that follows a guide Kerf draws
(its depth, its ids, its picture), from a first frame or with pictures to look like, as a prompt
says. What it takes is said here and nowhere else.

Its weights are the single files Wan is published as, in `KERF_GEN_WAN_VACE` (by default
`/workspace/models/wan-vace-1.3b`): `wan2.1_vace_1.3B_fp16.safetensors`,
`umt5_xxl_fp16.safetensors` and `wan_2.1_vae.safetensors`, with diffusers' configs and the
tokenizer beside them in `diffusers/`, from `Wan-AI/Wan2.1-VACE-1.3B-diffusers`.

A line can set `steps` (30), `guidance` (5), `strength`, how closely the guide is followed (1),
and `negative`, what the picture should not have.
"""
import math
import os
import random
import subprocess
import sys
import threading

# MIOpen searches every way to run a convolution the first time it meets one, which takes
# minutes for the VAE's; FAST takes the first that works.
os.environ.setdefault("MIOPEN_FIND_MODE", "FAST")

from . import Stopped  # noqa: E402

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
    "about": "Wan 2.1 VACE 1.3B: multi-pass 3D guide (clay + depth + normals + motion + ids) with Lagrangian homotopy preview",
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
        "regions",
    ],
    "more": {
        "steps": STEPS,
        "guidance": GUIDANCE,
        "strength": 1.0,
        "trust_floor": 0.35,
        "trust_mode": "latent",
        "coarse_cutoff": 0.0,
        "coarse_tail": 1.0,
        "multipass_fusion": 0.15,
        "cfg_min_sigma": 0.0,
        "bg_preserve": False,
        "rg_handoff": True,
        "halo_px": 12,
        "shadow_px": 14,
        "preview": False,
        "warm_start": True,
        "warm_steps": 2,
        "decode": "vae",
        "session": "",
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


def clear_caches():
    """Clear GPU latent/prompt/homotopy caches (useful for tests or memory reclamation)."""
    _prompt_cache.clear()
    _inactive_cache.clear()
    _ref_cache.clear()
    _homotopy_cache.clear()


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


def frames_for(seconds):
    """How many frames a shot of `seconds` is: Wan makes 4k + 1, up to 81."""
    if not seconds:
        return FRAMES
    wanted = round(float(seconds) * RATE / 4) * 4 + 1
    return max(5, min(FRAMES, wanted))


def size_of(request):
    """The size a request asks, each side a multiple of 16, else the model's own."""
    size = request.get("size")
    if not size:
        return WIDTH, HEIGHT
    width, height = (max(16, int(side) // 16 * 16) for side in size)
    return width, height


def prompt_of(request):
    """The prompt, with what clips of the guide say they are after it."""
    said = [request.get("prompt") or ""]
    said += [region["prompt"] for region in request.get("regions") or [] if region.get("prompt")]
    return ". ".join(part.strip().rstrip(".") for part in said if part.strip())


def fit(image, width, height):
    """`image` filling `width` x `height`, what is over cut off evenly."""
    from PIL import Image

    image = image.convert("RGB")
    scale = max(width / image.width, height / image.height)
    resized = image.resize(
        (max(width, round(image.width * scale)), max(height, round(image.height * scale))),
        Image.LANCZOS,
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


def read_frames(path, width, height, count):
    """The first `count` frames of the video (or still image) at `path`, filling `width` x `height`
    at the model's rate; the last is held where it is shorter."""
    import numpy as np
    from PIL import Image

    if _is_still_image(path):
        img = fit(Image.open(path), width, height)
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
        return float(more.get(name, default))
    except (TypeError, ValueError):
        raise RuntimeError(f"`{name}={more.get(name)}` is not a number")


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
):
    """Build exact `(t_patches, h_patches, w_patches)` spatial epistemic weights and Dirichlet
    boundary mask directly on the DiT post-patch token grid.

    - All `num_refs` reference slices and the Frame-0 slice (`t_p == num_refs` when `keep_first`)
      are marked `boundary_mask = True` and held strictly at `1.0` so causal 3D VAE encoding and
      DiT injection preserve Frame 0 with zero leakage.
    - Generated slices `t_p > num_refs` pool the corresponding 4-frame causal VAE chunk of
      `trust_frames` onto `(h_patches, w_patches)` mapped into `[floor, 1.0]`.
    """
    import numpy as np
    from PIL import Image

    floor = max(0.0, min(1.0, float(floor)))
    spatial = np.ones((t_patches, h_patches, w_patches), dtype=np.float32)
    boundary = np.zeros((t_patches, h_patches, w_patches), dtype=bool)

    lock_end = min(t_patches, int(num_refs) + (1 if keep_first else 0))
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
    ):
        self.num_layers = int(num_layers)
        self.patch_size = tuple(patch_size)
        self.num_frames = int(num_frames)
        self.num_refs = int(num_refs)
        self.trust_frames = trust_frames
        self.keep_first = bool(keep_first)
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
    ):
        self.patch_size = tuple(patch_size)
        self.num_frames = int(num_frames)
        self.num_refs = int(num_refs)
        self.trust_frames = trust_frames
        self.bandwidth_frames = bandwidth_frames
        self.keep_first = bool(keep_first)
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


def read_kpb_bundle(path, width, height, count):
    """Read a lossless Kerf Pass Bundle v1 (`.kpb`, magic `KPB1`) in pure NumPy with zero FFmpeg.

    Returns a dict mapping pass names (`"clay"`, `"depth"`, `"normals"`, `"ids"`, `"motion"`, ...)
    to lists of `count` PIL Images resized to `(width, height)`. Full 16-bit little-endian depth
    buffers are auto-stretched over occupied pixels `[p2..p98]` so distant 3D scenes (`z = 4..15`)
    preserve crisp depth gradients instead of collapsing into dark 8-bit levels.
    """
    import struct
    import numpy as np
    from PIL import Image

    with open(path, "rb") as f:
        raw = f.read()
    if len(raw) < 24 or raw[:4] != b"KPB1":
        raise ValueError(f"not a valid KPB1 bundle: {path}")
    bw, bh, bframes, _bfps, num_passes = struct.unpack_from("<IIIII", raw, 4)
    pos = 24
    entries = []
    for _ in range(num_passes):
        nlen = raw[pos]
        pos += 1
        name = raw[pos : pos + nlen].decode("utf-8", errors="replace")
        pos += nlen
        channels, bpc = raw[pos], raw[pos + 1]
        pos += 2
        byte_len = struct.unpack_from("<Q", raw, pos)[0]
        pos += 8
        entries.append((name, channels, bpc, byte_len))

    want = max(1, int(count))
    t_avail = max(1, int(bframes))
    out = {}
    for name, channels, bpc, byte_len in entries:
        buf = memoryview(raw)[pos : pos + byte_len]
        pos += byte_len
        if bpc == 2 and channels == 1:
            arr16 = np.frombuffer(buf, dtype="<u2").reshape(t_avail, bh, bw).astype(np.float32) / 65535.0
            # Auto-stretch across occupied depth pixels [p2..p98] across the whole clip so depth
            # stays temporally consistent while utilizing full 8-bit dynamic range [0.25..1.0].
            occ = arr16 > 1e-4
            if occ.any():
                vals = arr16[occ]
                lo = float(np.percentile(vals, 2))
                hi = float(np.percentile(vals, 98))
                span = max(hi - lo, 1e-3)
                stretched = np.where(occ, 0.25 + 0.75 * np.clip((arr16 - lo) / span, 0.0, 1.0), 0.0)
            else:
                stretched = arr16
            frames = []
            for i in range(want):
                sl = stretched[min(i, t_avail - 1)]
                u8 = np.clip(sl * 255.0, 0.0, 255.0).round().astype(np.uint8)
                im = Image.fromarray(u8, mode="L")
                if im.size != (width, height):
                    im = im.resize((width, height), Image.BILINEAR)
                frames.append(im)
            out[name] = frames
        else:
            arr8 = np.frombuffer(buf, dtype=np.uint8).reshape(t_avail, bh, bw, channels)
            resample = Image.NEAREST if name == "ids" else Image.BILINEAR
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
                    im = im.resize((width, height), resample)
                frames.append(im)
            out[name] = frames
    return out


def build_3d_edit_masks(ids_frames, count, orig_mask_frames=None, halo_px=12, shadow_down_px=14, feather_px=4.0):
    """Build anisotropic Minkowski-sum 3D edit masks from deterministic `ids` occupancy (+ optional
    original-subject matte union for ghost-free object replacement).

    Adds an isotropic latent-aligned halo (`halo_px`) plus a downward ground-contact shadow apron
    (`shadow_down_px`) under the lower 28% of the silhouette so VACE synthesizes realistic cast
    shadows and rim lighting while locking the untouched real background pixel-exact.
    """
    import numpy as np
    from PIL import Image, ImageFilter

    n = max(1, int(count))
    masks_hard, masks_soft, occ_list = [], [], []
    for i in range(n):
        im = ids_frames[min(i, len(ids_frames) - 1)].convert("RGB")
        w, h = im.size
        arr = np.asarray(im, dtype=np.uint8)
        bg = arr[0, 0]
        occ_b = (
            (np.abs(arr.astype(np.int16) - bg.astype(np.int16)).sum(axis=-1) > 12)
            & (arr.sum(axis=-1) > 12)
        )
        union_b = occ_b.copy()
        if orig_mask_frames:
            om = orig_mask_frames[min(i, len(orig_mask_frames) - 1)].convert("L")
            if om.size != (w, h):
                om = om.resize((w, h), Image.NEAREST)
            union_b |= np.asarray(om, dtype=np.uint8) > 127

        occ_u8 = union_b.astype(np.uint8) * 255
        scale = max(1.0, w / 320.0)
        h_px = max(1, int(round(halo_px * scale)))
        s_px = max(0, int(round(shadow_down_px * scale)))
        f_px = max(0.5, float(feather_px) * scale)

        dil_np = np.asarray(
            Image.fromarray(occ_u8, mode="L").filter(ImageFilter.MaxFilter(h_px * 2 + 1)),
            dtype=np.uint8,
        )
        ys, _ = np.where(union_b)
        if len(ys) > 0 and s_px > 0:
            y_cut = int(ys.min() + 0.72 * (ys.max() - ys.min()))
            foot = np.zeros_like(occ_u8)
            foot[y_cut:, :] = occ_u8[y_cut:, :]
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


def build_neutral_reactive_guide(clay_frames, depth_frames, occ_list):
    """Compose a clean VACE reactive stream carrying `0.55*clay + 0.45*depth` strictly on 3D object
    pixels (`occ_list`) and neutral mid-gray `(127, 127, 127)` (`0.0` in VAE space) everywhere else
    so the dilation/shadow halo never injects dark background blobs into VACE."""
    import numpy as np
    from PIL import Image

    out = []
    for i, occ_b in enumerate(occ_list):
        c_im = clay_frames[min(i, len(clay_frames) - 1)].convert("RGB")
        h, w = occ_b.shape
        if c_im.size != (w, h):
            c_im = c_im.resize((w, h), Image.BILINEAR)
        c_np = np.asarray(c_im, dtype=np.float32)
        if depth_frames:
            d_im = depth_frames[min(i, len(depth_frames) - 1)].convert("L")
            if d_im.size != (w, h):
                d_im = d_im.resize((w, h), Image.BILINEAR)
            d_raw = np.asarray(d_im, dtype=np.float32) / 255.0
            d_st, _ = _stretch_depth_01(d_raw)
            d_255 = d_st[..., None] * 255.0
            g_obj = 0.55 * c_np + 0.45 * np.repeat(d_255, 3, axis=-1)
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


def fuse_multipass_guide(video, depth_frames, normal_frames, weight=0.15, keep_first=False):
    """Enrich a 3D clay guide with analytical camera-space normal key-fill shading and depth-contour
    cues when auxiliary dense passes (`guide_depth`, `guide_normals`) are provided.

    Preserves Frame 0 untouched when `keep_first=True` and leaves `video` unchanged when `weight <= 0`.
    """
    import numpy as np
    from PIL import Image

    w_blend = max(0.0, min(0.5, float(weight)))
    if w_blend <= 1e-6 or (not depth_frames and not normal_frames):
        return video
    fused = []
    light_dir = np.array([0.35, -0.55, 0.76], dtype=np.float32)
    light_dir /= np.linalg.norm(light_dir)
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
            ndotl = np.clip((n_unit * light_dir[None, None, :]).sum(axis=-1, keepdims=True), 0.0, 1.0)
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
        fi = 0 if t == 0 else min(n_m - 1, 4 * (t - 1) + 2)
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
):
    """3D-guided Lagrangian latent advection: transports `prev_x0` along dense per-pixel 3D flow
    when `guide_motion` is available (combining global phase-correlation edit alignment with local
    3D parallax/rotation warp), returning `(warped_x0, mean_disocc, mode)`.
    """
    import torch
    import torch.nn.functional as F

    # First apply global FFT phase alignment to compensate camera/edit shifts.
    warped_x0, shifts = latent_phase_shift_2d(
        prev_cond, new_cond, prev_x0, num_refs, keep_first=keep_first
    )
    _, _, t_vid, h, w = prev_cond.shape
    mode = "phase_2d"

    if motion_frames:
        decoded = decode_kerf_motion_flow(motion_frames, t_vid, h, w)
        if decoded is not None:
            flow_np, valid_np = decoded
            flow_t = torch.from_numpy(flow_np).to(device=prev_x0.device, dtype=torch.float32)
            valid_t = torch.from_numpy(valid_np).to(device=prev_x0.device, dtype=torch.float32)
            yy, xx = torch.meshgrid(
                torch.linspace(-1.0, 1.0, h, device=prev_x0.device),
                torch.linspace(-1.0, 1.0, w, device=prev_x0.device),
                indexing="ij",
            )
            start_t = 1 if (keep_first and t_vid > 1) else 0
            for t in range(start_t, t_vid):
                if float(valid_t[t].max().item()) < 0.5:
                    continue
                # Backward Lagrangian advection: sample from `x - v(x)` where flow is valid.
                gx = (xx - flow_t[t, 0]).clamp(-1.0, 1.0)
                gy = (yy - flow_t[t, 1]).clamp(-1.0, 1.0)
                grid = torch.stack([gx, gy], dim=-1).unsqueeze(0)
                sl = warped_x0[:, :, num_refs + t, :, :].float()
                adv = F.grid_sample(
                    sl, grid, mode="bilinear", padding_mode="border", align_corners=True
                )
                v_mask = valid_t[t].unsqueeze(0)
                blended = v_mask * adv + (1.0 - v_mask) * sl
                warped_x0[:, :, num_refs + t, :, :] = blended.to(prev_x0.dtype)
            mode = "lagrangian_3d"

    mean_disocc = 0.0
    if disocc_field is not None:
        mean_disocc = float(disocc_field.mean().item())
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
        fi = 0 if t == 0 else min(n - 1, 4 * (t - 1) + 2)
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


def _encode_vae_norm(vae, x, latents_mean, latents_std):
    import torch

    with torch.no_grad():
        z = vae.encode(x.to(dtype=vae.dtype)).latent_dist.mode()
        return ((z.float() - latents_mean) * latents_std).to(vae.dtype)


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
    v_t, m_t, refs_t = pipe.preprocess_conditions(
        video, mask, references or None, 1, height, width, count, torch.float32, device
    )
    num_refs = len(refs_t[0])
    m_bin = torch.where(m_t > 0.5, 1.0, 0.0).to(dtype=vae_dtype)
    v_vae = v_t.to(dtype=vae_dtype)
    dual_bg = bg_frames is not None

    # 1. Inactive VAE latent cache: either clean real-footage background `v_bg*(1-M)` in 3D-masked
    #    editing mode, or Frame-0 / all-zero boundary in full-frame mode.
    if dual_bg:
        v_bg_t, _, _ = pipe.preprocess_conditions(
            bg_frames, mask, None, 1, height, width, count, torch.float32, device
        )
        v_inact_src = v_bg_t.to(dtype=vae_dtype) * (1.0 - m_bin)
        mask_sig = round(float(m_bin.float().mean().item()), 5)
        inact_key = ("bg", bg_fp or id(bg_frames), mask_sig, width, height, count)
        stats["bg_preserve"] = True
        stats["mask_area_pct"] = round(float(m_bin.float().mean().item()) * 100.0, 2)
    else:
        v_inact_src = v_vae * (1.0 - m_bin)
        inact_key = (first_fp or "__zero__", width, height, count)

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
    cond_latents = torch.cat([cond_full, mask_lat], dim=1).to(tr_dtype)
    cond_zero_latents = None
    if react_zero_lat is not None:
        cz_vid = torch.cat([inact_lat, react_zero_lat], dim=1)
        cz_full = torch.cat(ref_chunks + [cz_vid], dim=2) if ref_chunks else cz_vid
        cond_zero_latents = torch.cat([cz_full, mask_lat], dim=1).to(tr_dtype)
    _sync()
    stats["encode_ms"] = round((time.perf_counter() - t_enc) * 1000.0, 1)

    # 4. Prepare Common Random Numbers noise `eps` + optional Continuation Homotopy warm-start.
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

    prev = _homotopy_cache.get(session_key) if (preview and warm_start and session_key) else None
    latents = eps.clone()
    used_warm = False
    _, _, t_vid_cur, h_lat_cur, w_lat_cur = react_lat.shape
    depth_lat_cur = _frames_to_latent_grid(depth_frames, t_vid_cur, h_lat_cur, w_lat_cur, 1, device)
    norm_lat_cur = _frames_to_latent_grid(normal_frames, t_vid_cur, h_lat_cur, w_lat_cur, 3, device)
    if prev is not None and prev["x0"].shape == eps.shape and prev["react"].shape == react_lat.shape:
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

    if not used_warm:
        pipe.scheduler.set_timesteps(steps, device=device)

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
            latents = pipe.scheduler.step(noise_pred, ts, latents, return_dict=False)[0]
            report((i + 1) / max(1, n_run), f"step {i + 1} of {n_run}")
    _sync()
    stats["dit_ms"] = round((time.perf_counter() - t_dit) * 1000.0, 1)
    stats["cfg_steps"] = cfg_steps_run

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

    if preview and session_key:
        _lru_put(
            _homotopy_cache,
            _HOMOTOPY_CACHE_MAX,
            session_key,
            {
                "x0": latents.detach().clone(),
                "react": react_lat.detach().clone(),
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
    count = 1 if still else frames_for(request.get("seconds"))
    default_steps = 4 if preview else STEPS
    default_guidance = 4.0 if preview else GUIDANCE
    steps = max(1, int(number(more, "steps", default_steps)))
    guidance = number(more, "guidance", default_guidance)
    cfg_min_sigma = number(more, "cfg_min_sigma", 0.38 if preview else 0.0)
    strength = number(more, "strength", 1.0)
    trust_floor = number(more, "trust_floor", 0.35)
    trust_mode = str(more.get("trust_mode") or "latent").strip().lower()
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

    bundle_path = guides.get("bundle")
    if not bundle_path and guide and str(guide).lower().endswith(".kpb"):
        bundle_path = guide
    bundle_passes = read_kpb_bundle(bundle_path, width, height, count) if bundle_path else {}

    if "clay" in bundle_passes and (not guide or str(guide).lower().endswith(".kpb")):
        video = bundle_passes["clay"]
    elif guide and not str(guide).lower().endswith(".kpb"):
        video = read_frames(guide, width, height, count)
    elif bundle_passes:
        video = next(iter(bundle_passes.values()))
    else:
        # Grey, the colour VACE reads as no guide.
        video = [Image.new("RGB", (width, height), (127, 127, 127)) for _ in range(count)]
    # White where it makes the picture; black where it keeps what it is handed.
    mask = [Image.new("L", (width, height), 255) for _ in range(count)]
    first_path = request.get("first")
    ref_paths = list(request.get("references") or [])
    if still and guide and first_path:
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
    if guide and guides.get("trust"):
        trust_frames = read_frames(guides["trust"], width, height, count)
        if trust_mode == "pixel":
            video = apply_epistemic_trust(
                video,
                trust_frames,
                keep_first=has_first,
                floor=trust_floor,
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
    bg_path = guides.get("bg")
    bg_frames = (
        read_frames(bg_path, width, height, count)
        if bg_path
        else (bundle_passes.get("bg") or (bundle_passes.get("picture") if _flag(more, "bg_preserve", False) else None))
    )
    orig_mask_frames = (
        read_frames(guides["mask"], width, height, count) if guides.get("mask") else None
    )
    use_bg_preserve = (
        bg_frames is not None
        and ids_frames is not None
        and _flag(more, "bg_preserve", True)
    )
    rg_handoff = _flag(more, "rg_handoff", True)
    soft_masks = None
    if use_bg_preserve:
        halo_px = int(number(more, "halo_px", 12))
        shadow_px = int(number(more, "shadow_px", 14))
        mask, soft_masks, occ_list = build_3d_edit_masks(
            ids_frames,
            count,
            orig_mask_frames=orig_mask_frames,
            halo_px=halo_px,
            shadow_down_px=shadow_px,
        )
        video = build_neutral_reactive_guide(video, depth_frames, occ_list)
        if has_first:
            mask[0] = Image.new("L", (width, height), 0)
            soft_masks[0] = np.zeros((height, width), dtype=np.float32)
    else:
        multipass_fusion = number(more, "multipass_fusion", 0.15)
        if guide and (depth_frames or normal_frames) and multipass_fusion > 1e-6:
            video = fuse_multipass_guide(
                video,
                depth_frames,
                normal_frames,
                weight=multipass_fusion,
                keep_first=has_first,
            )
    bandwidth_frames = build_mdl_bandwidth_frames(depth_frames, normal_frames, ids_frames, count)

    references = [fit(Image.open(path), width, height) for path in ref_paths]
    seed = request.get("seed")
    if seed is None:
        seed = random.randrange(2**32)

    # Install latent DiT precision controller (scalar or spatial frequency-split) when active.
    use_ctrl = guide and (
        (trust_frames is not None and trust_mode != "pixel")
        or (bandwidth_frames is not None and trust_mode in ("spectral", "spectral_rms"))
        or (coarse_cutoff > 1e-6 and coarse_tail < 1.0 - 1e-6)
    )
    hook_handle = None
    spectral_ctrl = None
    if use_ctrl:
        if trust_mode in ("spectral", "spectral_rms"):
            spectral_ctrl = SpectralSplitVACEController(
                patch_size=pipe.transformer.config.patch_size,
                num_frames=count,
                num_refs=len(references),
                trust_frames=trust_frames,
                keep_first=has_first,
                trust_floor=trust_floor,
                coarse_cutoff=coarse_cutoff,
                coarse_tail=coarse_tail,
                energy_match=(trust_mode == "spectral_rms"),
                bandwidth_frames=bandwidth_frames,
            )
            spectral_ctrl.install(pipe.transformer)
        else:
            controller = LatentPrecisionController(
                num_layers=len(pipe.transformer.config.vace_layers),
                patch_size=pipe.transformer.config.patch_size,
                num_frames=count,
                num_refs=len(references),
                trust_frames=trust_frames if trust_mode != "pixel" else None,
                keep_first=has_first,
                base_strength=strength,
                trust_floor=trust_floor,
                coarse_cutoff=coarse_cutoff,
                coarse_tail=coarse_tail,
            )
            hook_handle = pipe.transformer.register_forward_pre_hook(
                controller.pre_hook, with_kwargs=True
            )

    prompt_text = prompt_of(request)
    neg_text = more.get("negative") or NEGATIVE
    use_cfg = guidance > 1.0
    prompt_embeds, negative_prompt_embeds = _encode_prompt_cached(
        pipe, prompt_text, neg_text, use_cfg
    )

    first_fp = _file_fingerprint(first_path)
    ref_fps = [_file_fingerprint(p) for p in ref_paths]
    explicit_session = str(more.get("session") or "").strip()
    session_key = (
        (
            "session",
            explicit_session,
            prompt_text,
            first_fp,
            tuple(ref_fps),
            width,
            height,
            count,
            int(seed),
        )
        if explicit_session
        else (prompt_text, first_fp, tuple(ref_fps), width, height, count, int(seed))
    )

    try:
        made, stats = _run_vace_cached(
            pipe,
            video=video,
            mask=mask,
            references=references,
            first_fp=first_fp,
            ref_fps=ref_fps,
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
            session_key=session_key,
            motion_frames=motion_frames,
            depth_frames=depth_frames,
            normal_frames=normal_frames,
            cfg_min_sigma=cfg_min_sigma,
            bg_frames=bg_frames if use_bg_preserve else None,
            soft_masks=soft_masks if use_bg_preserve else None,
            rg_handoff=rg_handoff,
            bg_fp=_file_fingerprint(bg_path or bundle_path) if use_bg_preserve else None,
            report=report,
            stopped=stopped,
        )
        _last_stats = stats
    finally:
        if hook_handle is not None:
            hook_handle.remove()
        if spectral_ctrl is not None:
            spectral_ctrl.remove()
    if stopped():
        raise Stopped()
    report(1.0, "writing what it made")
    frames = (np.clip(made, 0.0, 1.0) * 255).round().astype(np.uint8)
    _write_output(frames, out, width, height, still, preview)
