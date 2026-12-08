"""Standard Python authoring SDK for Industrial Kerf.

Write normal Python (`for` loops, `numpy`, `PIL`, procedural PBR `.glb` 3D scenes,
1:1 textured 2.5D/3D video relief molds, audio beat/cut detection, and DriveBlox
Instance Memory) and compile deterministically to canonical `.kerf` IR rendered
by Kerf's native `wgpu` engine.
"""

from .glb import (
    GlbDocument,
    Material,
    Scene3D,
    read_glb,
    tex_checker,
    tex_concrete,
    tex_gradient,
    tex_image,
    tex_stripes,
    tex_water,
    tex_wood,
)
from .contract import CLI_CONTRACT, ContractMismatch, KerfError, __version__, engine_contract
from .kernel import (
    KERNEL_OPS,
    STDLIB_ALL,
    STDLIB_EFFECTS,
    STDLIB_FX,
    STDLIB_OPTICS,
    STDLIB_TRANSITIONS,
    Kernel,
    Transition,
    compile_check,
)
from .project import ClipRef, DocumentError, EngineUnavailable, Project, Sequence, look, read_project
from .vision import (
    analyze_video_beats_and_cuts,
    estimate_depth_proxy,
    extract_foreground_mask,
    extract_instance_crop,
    mold_frame_to_glb,
)
from .world import (
    SE3,
    CageHandleInfo,
    CameraKey,
    HandleRef,
    World,
    WorldCamera,
    WorldLight,
    WorldObject,
)

__all__ = [
    "__version__",
    "engine_contract",
    "CageHandleInfo",
    "CameraKey",
    "CLI_CONTRACT",
    "ClipRef",
    "ContractMismatch",
    "DocumentError",
    "EngineUnavailable",
    "GlbDocument",
    "HandleRef",
    "KERNEL_OPS",
    "Kernel",
    "KerfError",
    "Material",
    "Project",
    "SE3",
    "STDLIB_ALL",
    "STDLIB_EFFECTS",
    "STDLIB_FX",
    "STDLIB_OPTICS",
    "STDLIB_TRANSITIONS",
    "Scene3D",
    "Sequence",
    "Transition",
    "World",
    "WorldCamera",
    "WorldLight",
    "WorldObject",
    "analyze_video_beats_and_cuts",
    "compile_check",
    "estimate_depth_proxy",
    "extract_foreground_mask",
    "extract_instance_crop",
    "look",
    "mold_frame_to_glb",
    "read_glb",
    "read_project",
    "tex_checker",
    "tex_concrete",
    "tex_gradient",
    "tex_image",
    "tex_stripes",
    "tex_water",
    "tex_wood",
]
