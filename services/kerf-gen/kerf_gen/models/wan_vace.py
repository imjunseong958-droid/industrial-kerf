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
    "about": "Wan 2.1 VACE 1.3B: a shot that follows its guide, from a first frame or like its references",
    "size": [WIDTH, HEIGHT],
    "rate": RATE,
    "seconds": SECONDS,
    "reads": ["guide", "guide_trust", "first", "ref", "regions"],
    "more": {
        "steps": STEPS,
        "guidance": GUIDANCE,
        "strength": 1.0,
        "trust_floor": 0.35,
        "trust_mode": "latent",
        "coarse_cutoff": 0.0,
        "coarse_tail": 1.0,
        "preview": False,
        "negative": "",
    },
}

STILLS = (".png", ".jpg", ".jpeg", ".webp")

_pipe = None
_loading = threading.Lock()
_prompt_cache = {}
_PROMPT_CACHE_MAX = 8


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
    if len(_prompt_cache) >= _PROMPT_CACHE_MAX:
        _prompt_cache.pop(next(iter(_prompt_cache)))
    _prompt_cache[key] = (pos, neg)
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


def read_frames(path, width, height, count):
    """The first `count` frames of the video at `path`, filling `width` x `height` at the
    model's rate; the last is held where it is shorter."""
    import numpy as np
    from PIL import Image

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


def _flag(more, name, default=False):
    val = more.get(name, default)
    if isinstance(val, bool):
        return val
    if isinstance(val, str):
        return val.strip().lower() in ("1", "true", "yes", "on")
    return bool(val)


def generate(request, out, report, stopped):
    """Make what `request` asks, every file in it a path here, at `out`."""
    import numpy as np
    import torch
    from PIL import Image

    pipe = prepare()
    more = request.get("more") or {}
    preview = _flag(more, "preview", False)
    still = os.path.splitext(out)[1].lower() in STILLS

    if preview and not request.get("size"):
        # Interactive neural preview defaults: 416x240 (~16x faster quadratic DiT attention).
        width, height = 416, 240
    else:
        width, height = size_of(request)
    count = 1 if still else frames_for(request.get("seconds"))
    default_steps = 6 if preview else STEPS
    default_guidance = 1.0 if preview else GUIDANCE
    steps = max(1, int(number(more, "steps", default_steps)))
    guidance = number(more, "guidance", default_guidance)
    strength = number(more, "strength", 1.0)
    trust_floor = number(more, "trust_floor", 0.35)
    trust_mode = str(more.get("trust_mode") or "latent").strip().lower()
    coarse_cutoff = number(more, "coarse_cutoff", 0.45 if preview else 0.0)
    coarse_tail = number(more, "coarse_tail", 0.30 if preview else 1.0)

    guide = request.get("guide")
    report(0.0, "reading what it is handed")
    if guide:
        video = read_frames(guide, width, height, count)
    else:
        # Grey, the colour VACE reads as no guide.
        video = [Image.new("RGB", (width, height), (127, 127, 127)) for _ in range(count)]
    # White where it makes the picture; black where it keeps what it is handed.
    mask = [Image.new("L", (width, height), 255) for _ in range(count)]
    guides = request.get("guides") or {}
    has_first = bool(request.get("first"))
    if has_first:
        video[0] = fit(Image.open(request["first"]), width, height)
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

    references = [fit(Image.open(path), width, height) for path in request.get("references") or []]
    seed = request.get("seed")
    if seed is None:
        seed = random.randrange(2**32)

    def step_ended(pipeline, step, timestep, tensors):
        if stopped():
            raise Stopped()
        report((step + 1) / steps, f"step {step + 1} of {steps}")
        return tensors

    # Install latent DiT precision controller when using latent epistemic trust or coarse-to-fine
    # spectral timestep gating (zero pixel distortion before the causal 3D VAE!).
    use_latent_ctrl = guide and (
        (trust_frames is not None and trust_mode != "pixel")
        or (coarse_cutoff > 1e-6 and coarse_tail < 1.0 - 1e-6)
    )
    hook_handle = None
    if use_latent_ctrl:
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

    try:
        made = pipe(
            video=video,
            mask=mask,
            reference_images=references or None,
            prompt_embeds=prompt_embeds,
            negative_prompt_embeds=negative_prompt_embeds if use_cfg else None,
            height=height,
            width=width,
            num_frames=count,
            num_inference_steps=steps,
            guidance_scale=guidance,
            conditioning_scale=strength,
            generator=torch.Generator("cuda").manual_seed(int(seed) % 2**63),
            callback_on_step_end=step_ended,
            output_type="np",
        ).frames[0]
    finally:
        if hook_handle is not None:
            hook_handle.remove()
    if stopped():
        raise Stopped()
    report(1.0, "writing what it made")
    frames = (np.clip(made, 0.0, 1.0) * 255).round().astype(np.uint8)
    command = [ffmpeg(), "-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo",
               "-pix_fmt", "rgb24", "-s", f"{width}x{height}", "-r", str(RATE), "-i", "-"]
    if still:
        command += ["-frames:v", "1"]
    else:
        command += ["-c:v", "libx264", "-preset", "medium", "-crf", "16", "-pix_fmt", "yuv420p"]
    command.append(out)
    written = subprocess.run(command, input=frames.tobytes(), capture_output=True)
    if written.returncode != 0:
        raise RuntimeError(f"ffmpeg failed: {written.stderr.decode(errors='replace').strip()}")
