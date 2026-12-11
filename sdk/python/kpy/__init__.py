"""`kpy` — Kerf Python authoring SDK for Industrial Kerf.

Author timelines, procedural PBR `.glb` 3D scenes (`Scene3D`), 4D worlds (`World`),
E-Graph-fused programmable kernels & transitions (`Kernel`, `Transition`), zero-model
Rust solvers (`kpy.solve`), and Posterior v2 packets (`kpy.posterior`) in standard
Python, compiling deterministically into canonical `.kerf` IR executed by Kerf's native
Rust/WGPU engine.
"""

from . import posterior, solve
from .contract import CLI_CONTRACT, ContractMismatch, KerfError, __version__, engine_contract
from .glb import (
    GlbDocument,
    Material,
    ProjectedTextures,
    Scene3D,
    VdtmRender,
    gltf_to_world,
    project_mesh_textures,
    read_glb,
    render_vdtm_view,
    tex_checker,
    tex_concrete,
    tex_gradient,
    tex_image,
    tex_stripes,
    tex_water,
    tex_wood,
    world_to_gltf,
)
from .kernel import (
    BLEND_MODES,
    KERNEL_OPS,
    STDLIB_ALL,
    STDLIB_EFFECTS,
    STDLIB_FX,
    STDLIB_OPTICS,
    STDLIB_SURFACE,
    STDLIB_TRANSITIONS,
    Kernel,
    Transition,
    compile_check,
)
from .project import ClipRef, DocumentError, EngineUnavailable, Project, Sequence, look, read_project
from .vision import (
    analyze_video_beats_and_cuts,
    extract_foreground_mask,
    extract_instance_crop,
    show_image,
)
from .world import (
    SE3,
    CameraKey,
    World,
    WorldCamera,
    WorldLight,
    WorldObject,
)

__all__ = [
    "__version__",
    "engine_contract",
    "BLEND_MODES",
    "CameraKey",
    "CLI_CONTRACT",
    "ClipRef",
    "ContractMismatch",
    "DocumentError",
    "EngineUnavailable",
    "GlbDocument",
    "KERNEL_OPS",
    "Kernel",
    "KerfError",
    "Material",
    "Project",
    "ProjectedTextures",
    "SE3",
    "STDLIB_ALL",
    "STDLIB_EFFECTS",
    "STDLIB_FX",
    "STDLIB_OPTICS",
    "STDLIB_SURFACE",
    "STDLIB_TRANSITIONS",
    "Scene3D",
    "Sequence",
    "Transition",
    "VdtmRender",
    "World",
    "WorldCamera",
    "WorldLight",
    "WorldObject",
    "analyze_video_beats_and_cuts",
    "compile_check",
    "extract_foreground_mask",
    "extract_instance_crop",
    "gltf_to_world",
    "look",
    "posterior",
    "project_mesh_textures",
    "read_glb",
    "read_project",
    "render_vdtm_view",
    "show_image",
    "solve",
    "tex_checker",
    "tex_concrete",
    "tex_gradient",
    "tex_image",
    "tex_stripes",
    "tex_water",
    "tex_wood",
    "world_to_gltf",
]
